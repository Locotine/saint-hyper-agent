import { createHash } from "node:crypto";

import {
  ThreadId,
  type BrowserAnnotationEvent,
  type BrowserAnnotationTheme,
} from "@saint/contracts";
import {
  browserAnnotationDocumentIdentityUrl,
  sanitizeBrowserAnnotationUrl,
} from "@saint/shared/browserAnnotations";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserAnnotationCoordinator } from "./coordinator";
import type { AnnotationGuestCommand } from "./protocol";

const TAB = { threadId: ThreadId.makeUnsafe("thread-annotations"), tabId: "tab-1" };
const FINGERPRINT = "fnv1a64:0123456789abcdef";
const THEME: BrowserAnnotationTheme = {
  mode: "light",
  accent: "rgb(82, 111, 255)",
  surface: "rgb(255, 255, 255)",
  text: "rgb(23, 23, 23)",
  mutedText: "rgb(113, 113, 122)",
  border: "rgb(212, 212, 216)",
  focusBorder: "rgb(82, 111, 255)",
  primary: "rgb(23, 23, 23)",
  primaryText: "rgb(255, 255, 255)",
};

function hash(url: string): string {
  return `sha256:${createHash("sha256").update(url).digest("hex")}`;
}

/** A tab whose page answers like the guest script. */
function createHarness(initialUrl = "https://example.test/app") {
  const page = { url: initialUrl, token: "document-a", alive: true };
  const outbox: Record<string, unknown>[] = [];
  const sent: AnnotationGuestCommand[] = [];
  const events: BrowserAnnotationEvent[] = [];
  const remember = vi.fn(async () => {});
  const coordinator = new BrowserAnnotationCoordinator({
    exchange: async ({ commands }) => {
      if (!page.alive) return null;
      sent.push(...commands);
      const source = { url: sanitizeBrowserAnnotationUrl(page.url), pageTitle: "Page" };
      return {
        liveUrl: page.url,
        identityKey: hash(browserAnnotationDocumentIdentityUrl(page.url)),
        liveKey: hash(page.url),
        messages: [
          { version: 1, kind: "ready", documentToken: page.token, source },
          ...outbox.splice(0),
        ],
      };
    },
    remember,
  });
  coordinator.onEvent((event) => events.push(event));
  const commit = (sessionId: string, id: string, documentToken = page.token) =>
    outbox.push({
      version: 1,
      kind: "committed",
      documentToken,
      sessionId,
      annotation: {
        id,
        source: { url: sanitizeBrowserAnnotationUrl(page.url), pageTitle: "Page" },
        selector: "#target",
        tagName: "BUTTON",
        role: "button",
        name: "Save",
        text: "Save",
        fingerprint: FINGERPRINT,
        comment: "Make it bigger",
        capturedAt: "2026-07-23T10:00:00.000Z",
      },
    });
  return { commit, coordinator, events, outbox, page, remember, sent };
}

function marker(liveUrl = "https://example.test/app") {
  return {
    id: "annotation-1",
    ordinal: 1,
    documentKey: hash(liveUrl),
    source: { url: sanitizeBrowserAnnotationUrl(liveUrl), pageTitle: "Page" },
    selector: "#target",
    fingerprint: FINGERPRINT,
  };
}

const kinds = (events: readonly BrowserAnnotationEvent[]) => events.map((event) => event.kind);

describe("BrowserAnnotationCoordinator", () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  it("starts on the live page and publishes each comment once until cancelled", async () => {
    const harness = createHarness();
    const session = await harness.coordinator.start({ ...TAB, theme: THEME });
    expect(session.document.key).toBe(hash("https://example.test/app"));
    expect(harness.sent).toMatchObject([{ kind: "start", documentToken: "document-a" }]);
    expect(await harness.coordinator.start({ ...TAB, theme: THEME })).toEqual(session);

    harness.commit(session.sessionId, "annotation-1");
    harness.commit(session.sessionId, "annotation-1");
    harness.commit("another-session", "annotation-2");
    harness.commit(session.sessionId, "annotation-3", "another-document");
    await vi.advanceTimersByTimeAsync(200);
    expect(kinds(harness.events)).toEqual(["document-changed", "started", "committed"]);
    expect(harness.events.at(-1)).toMatchObject({ annotation: { comment: "Make it bigger" } });
    expect(harness.remember).toHaveBeenCalledWith({
      ...TAB,
      liveUrl: "https://example.test/app",
      annotationIds: ["annotation-1"],
    });

    await harness.coordinator.cancel(TAB);
    expect(harness.events.at(-1)).toMatchObject({ kind: "cancelled", reason: "user" });
    expect(harness.sent.at(-1)).toMatchObject({ kind: "cancel", sessionId: session.sessionId });
    expect(vi.getTimerCount()).toBeLessThanOrEqual(1);
    await vi.advanceTimersByTimeAsync(500);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("refuses a tab without a page and a theme that is not plain colors", async () => {
    const harness = createHarness();
    harness.page.alive = false;
    await expect(harness.coordinator.start({ ...TAB, theme: THEME })).rejects.toThrow(/not ready/);
    await expect(
      harness.coordinator.start({ ...TAB, theme: { ...THEME, accent: "url(x)" } }),
    ).rejects.toThrow(/theme/);
    harness.page.alive = true;
    harness.page.url = "about:blank";
    await expect(harness.coordinator.start({ ...TAB, theme: THEME })).rejects.toThrow(/not ready/);
  });

  it("ends the session when the page moves on, is closed by the user, or falls silent", async () => {
    const harness = createHarness();
    await harness.coordinator.start({ ...TAB, theme: THEME });
    harness.page.url = "https://example.test/docs";
    await vi.advanceTimersByTimeAsync(200);
    expect(harness.events.at(-2)).toMatchObject({ kind: "cancelled", reason: "navigation" });
    expect(harness.events.at(-1)).toMatchObject({ kind: "document-changed" });

    const second = await harness.coordinator.start({ ...TAB, theme: THEME });
    harness.outbox.push({
      version: 1,
      kind: "cancelled",
      documentToken: "document-a",
      sessionId: second.sessionId,
    });
    await vi.advanceTimersByTimeAsync(200);
    expect(harness.events.at(-1)).toMatchObject({ kind: "cancelled", reason: "user" });

    await harness.coordinator.start({ ...TAB, theme: THEME });
    harness.page.alive = false;
    await vi.advanceTimersByTimeAsync(6_000);
    expect(harness.events.at(-1)).toMatchObject({ kind: "cancelled", reason: "detached" });
    expect(vi.getTimerCount()).toBe(0);
  });

  it("gives markers only to the document they belong to, once per document and version", async () => {
    const privateUrl = "https://example.test/app?token=first#part";
    const harness = createHarness(privateUrl);
    const sync = (version: number) =>
      harness.coordinator.syncMarkers({ ...TAB, version, markers: [marker(privateUrl)] });
    await sync(2);
    expect(harness.sent).toMatchObject([
      { kind: "sync-markers", projectionVersion: 2, markers: [{ id: "annotation-1" }] },
    ]);
    await sync(1);
    await vi.advanceTimersByTimeAsync(3_000);
    expect(harness.sent).toHaveLength(1);

    harness.page.url = "https://example.test/app?token=second";
    await vi.advanceTimersByTimeAsync(1_200);
    expect(harness.sent.at(-1)).toMatchObject({ projectionVersion: 2, markers: [] });
    expect(JSON.stringify(harness.events)).not.toContain("token=");

    harness.page.url = privateUrl;
    harness.outbox.push({
      version: 1,
      kind: "markers-projected",
      documentToken: "document-a",
      projectionVersion: 2,
      projectedMarkerIds: ["annotation-1"],
    });
    await vi.advanceTimersByTimeAsync(1_200);
    expect(harness.events.at(-1)).toMatchObject({
      kind: "markers-synced",
      projectedMarkerIds: ["annotation-1"],
    });
    expect(harness.remember).toHaveBeenCalledWith(
      expect.objectContaining({ liveUrl: privateUrl, annotationIds: ["annotation-1"] }),
    );
    await expect(
      harness.coordinator.syncMarkers({ ...TAB, version: 3, markers: [{ ...marker(), id: "" }] }),
    ).rejects.toThrow(/Invalid/);
    await harness.coordinator.syncMarkers({ ...TAB, version: 4, markers: [] });
    await vi.advanceTimersByTimeAsync(500);
    expect(vi.getTimerCount()).toBe(0);
  });
});
