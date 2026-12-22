// FILE: coordinator.ts
// Purpose: Owns annotation sessions and marker projections for the in-app browser's tabs.
// Layer: Desktop bridge (trusted app window)
// Depends on: the native host, which carries commands to a tab's page and its messages back.

import type {
  BrowserAnnotationCancelInput,
  BrowserAnnotationCancelReason,
  BrowserAnnotationDocument,
  BrowserAnnotationEvent,
  BrowserAnnotationMarker,
  BrowserAnnotationMethods,
  BrowserAnnotationSession,
  BrowserAnnotationSource,
  BrowserAnnotationStartInput,
  BrowserAnnotationSyncMarkersInput,
  ThreadId,
} from "@saint/contracts";
import { sanitizeBrowserAnnotationUrl } from "@saint/shared/browserAnnotations";

import {
  BROWSER_ANNOTATION_PROTOCOL_VERSION,
  parseAnnotationGuestMessage,
  parseBrowserAnnotationMarkers,
  parseBrowserAnnotationTheme,
  type AnnotationGuestCommand,
  type AnnotationGuestMessage,
} from "./protocol";

/** How often the page is asked for what the user did while the picker is open. */
const SESSION_POLL_MS = 150;
/** How often a page that shows markers is asked whether it is still the same document. */
const MARKERS_POLL_MS = 1_000;
/** A page that has not answered for this long while the picker was open is gone. */
const SILENT_PAGE_MS = 5_000;
const MAX_REMEMBERED_COMMITS = 1_024;

interface AnnotationTab {
  readonly threadId: ThreadId;
  readonly tabId: string;
}

/** What the native host answers. Only `messages` comes from the page. */
export interface AnnotationGuestReply {
  readonly liveUrl: string;
  /** Hash of the live URL without its fragment: the document's identity. */
  readonly identityKey: string;
  /** Hash of the whole live URL, as older annotations keep it. */
  readonly liveKey: string;
  readonly messages: readonly unknown[];
}

export interface AnnotationHost {
  /** Hands commands to the tab's page; `null` when the tab has no page to ask. */
  readonly exchange: (
    input: AnnotationTab & {
      readonly commands: readonly AnnotationGuestCommand[];
      readonly interactive: boolean;
    },
  ) => Promise<AnnotationGuestReply | null>;
  /** Lets `browser_navigate` return to the exact page an annotation was made on. */
  readonly remember: (
    input: AnnotationTab & { readonly liveUrl: string; readonly annotationIds: readonly string[] },
  ) => Promise<void>;
}

interface PageDocument {
  readonly liveUrl: string;
  readonly keys: ReadonlySet<string>;
  readonly document: BrowserAnnotationDocument;
  readonly source: BrowserAnnotationSource;
}

interface ActiveSession extends AnnotationTab {
  readonly sessionId: string;
  readonly page: PageDocument;
}

interface Projection {
  readonly version: number;
  readonly markers: readonly BrowserAnnotationMarker[];
}

function keyOf(tab: AnnotationTab): string {
  return `${tab.threadId}:${tab.tabId}`;
}

function publicSession(session: ActiveSession): BrowserAnnotationSession {
  return {
    sessionId: session.sessionId,
    threadId: session.threadId,
    tabId: session.tabId,
    document: session.page.document,
    source: session.page.source,
  };
}

export class BrowserAnnotationCoordinator implements BrowserAnnotationMethods {
  private readonly pages = new Map<string, PageDocument>();
  private readonly sessions = new Map<string, ActiveSession>();
  private readonly projections = new Map<string, Projection>();
  /** Which projection each page was last given. */
  private readonly delivered = new Map<string, string>();
  private readonly turns = new Map<string, Promise<unknown>>();
  private readonly watched = new Set<string>();
  private readonly committedIds = new Set<string>();
  private readonly listeners = new Set<(event: BrowserAnnotationEvent) => void>();

  constructor(private readonly host: AnnotationHost) {}

  readonly onEvent = (listener: (event: BrowserAnnotationEvent) => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  readonly start = async (
    input: BrowserAnnotationStartInput,
  ): Promise<BrowserAnnotationSession> => {
    const theme = parseBrowserAnnotationTheme(input.theme);
    if (!theme) throw new Error("Invalid browser annotation theme.");
    const tab = { threadId: input.threadId, tabId: input.tabId };
    const key = keyOf(tab);
    const page = (await this.exchange(tab)) ? this.pages.get(key) : undefined;
    if (!page) throw new Error("The browser page is not ready for annotation.");
    const existing = this.sessions.get(key);
    if (existing) return publicSession(existing);

    const session: ActiveSession = { ...tab, sessionId: globalThis.crypto.randomUUID(), page };
    this.sessions.set(key, session);
    const started = await this.exchange(tab, [
      {
        version: BROWSER_ANNOTATION_PROTOCOL_VERSION,
        kind: "start",
        documentToken: page.document.token,
        sessionId: session.sessionId,
        theme,
      },
    ]);
    if (!started || this.sessions.get(key) !== session) {
      this.sessions.delete(key);
      throw new Error("The browser page changed before annotation could start.");
    }
    this.emit({ kind: "started", ...publicSession(session) });
    this.watch(tab);
    return publicSession(session);
  };

  readonly cancel = async (input: BrowserAnnotationCancelInput): Promise<void> => {
    const session = this.sessions.get(keyOf(input));
    if (!session) return;
    this.finish(session, "user");
    await this.exchange(session, [
      {
        version: BROWSER_ANNOTATION_PROTOCOL_VERSION,
        kind: "cancel",
        documentToken: session.page.document.token,
        sessionId: session.sessionId,
      },
    ]);
  };

  readonly syncMarkers = async (input: BrowserAnnotationSyncMarkersInput): Promise<void> => {
    const markers = parseBrowserAnnotationMarkers(input.markers);
    if (!Number.isSafeInteger(input.version) || input.version < 0 || markers === null) {
      throw new Error("Invalid browser annotation marker projection.");
    }
    const tab = { threadId: input.threadId, tabId: input.tabId };
    const key = keyOf(tab);
    const previous = this.projections.get(key);
    if (previous && input.version <= previous.version) return;
    this.projections.set(key, { version: input.version, markers });
    // A tab that never had markers has none to take away.
    if (markers.length === 0 && !previous?.markers.length) return;
    await this.exchange(tab);
    this.watch(tab);
  };

  private isWatchable(key: string): boolean {
    return this.sessions.has(key) || (this.projections.get(key)?.markers.length ?? 0) > 0;
  }

  /** Keeps asking the page while the picker is open or markers are shown. */
  private watch(tab: AnnotationTab): void {
    const key = keyOf(tab);
    if (this.watched.has(key)) return;
    this.watched.add(key);
    void (async () => {
      let asked = Date.now();
      let answered = asked;
      while (this.isWatchable(key)) {
        await new Promise((resolve) => setTimeout(resolve, SESSION_POLL_MS));
        const session = this.sessions.get(key);
        if (!session && Date.now() - asked < MARKERS_POLL_MS) continue;
        asked = Date.now();
        if (await this.exchange(tab)) {
          answered = Date.now();
        } else if (!session) {
          // The browser panel sends the markers again when the page is back.
          return;
        } else if (Date.now() - answered >= SILENT_PAGE_MS) {
          this.finish(session, "detached");
        }
      }
    })().finally(() => this.watched.delete(key));
  }

  /**
   * One round trip with the page, in order with the others of its tab. Afterwards the page has
   * the current markers, and everything it reported has been handled.
   */
  private exchange(
    tab: AnnotationTab,
    commands: readonly AnnotationGuestCommand[] = [],
  ): Promise<boolean> {
    const key = keyOf(tab);
    const turn = (this.turns.get(key) ?? Promise.resolve()).then(async () => {
      if (!(await this.ask(tab, commands))) return false;
      const projection = this.pendingProjection(key);
      if (projection) await this.ask(tab, [projection]);
      return true;
    });
    const settled = turn.catch(() => {});
    this.turns.set(key, settled);
    void settled.then(() => {
      if (this.turns.get(key) === settled) this.turns.delete(key);
    });
    return turn;
  }

  private async ask(
    tab: AnnotationTab,
    commands: readonly AnnotationGuestCommand[],
  ): Promise<boolean> {
    const interactive = this.sessions.has(keyOf(tab));
    const reply = await this.host
      .exchange({ threadId: tab.threadId, tabId: tab.tabId, commands, interactive })
      .catch(() => null);
    if (!reply) return false;
    let ready = false;
    for (const message of reply.messages) {
      ready = this.handleGuestMessage(tab, reply, message) || ready;
    }
    return ready;
  }

  private pendingProjection(key: string): AnnotationGuestCommand | null {
    const projection = this.projections.get(key);
    const page = this.pages.get(key);
    if (!projection || !page) return null;
    const delivery = `${page.document.token} ${projection.version} ${page.liveUrl}`;
    if (this.delivered.get(key) === delivery) return null;
    this.delivered.set(key, delivery);
    return {
      version: BROWSER_ANNOTATION_PROTOCOL_VERSION,
      kind: "sync-markers",
      documentToken: page.document.token,
      projectionVersion: projection.version,
      markers: this.markersFor(page, projection),
    };
  }

  private markersFor(
    page: PageDocument,
    projection: Projection,
  ): readonly BrowserAnnotationMarker[] {
    return projection.markers.filter(
      (marker) => marker.source.url === page.source.url && page.keys.has(marker.documentKey),
    );
  }

  /** Whether the message shows that the page can be annotated. */
  private handleGuestMessage(
    tab: AnnotationTab,
    reply: AnnotationGuestReply,
    rawMessage: unknown,
  ): boolean {
    const message = parseAnnotationGuestMessage(rawMessage);
    if (!message) return false;
    if (message.kind === "ready") {
      // The page may have moved on between its answer and the host's look at its address.
      if (sanitizeBrowserAnnotationUrl(reply.liveUrl) !== message.source.url) return false;
      this.handleReady(tab, reply, message.documentToken, message.source);
      return true;
    }
    this.handleReport(tab, message);
    return false;
  }

  private handleReport(
    tab: AnnotationTab,
    message: Exclude<AnnotationGuestMessage, { kind: "ready" }>,
  ): void {
    const key = keyOf(tab);
    const page = this.pages.get(key);
    if (!page || page.document.token !== message.documentToken) return;
    if (message.kind === "markers-projected") {
      const projection = this.projections.get(key);
      if (!projection || projection.version !== message.projectionVersion) return;
      const allowed = new Set(this.markersFor(page, projection).map((marker) => marker.id));
      if (message.projectedMarkerIds.some((id) => !allowed.has(id))) return;
      this.remember(tab, page, [...allowed]);
      this.emit({
        kind: "markers-synced",
        sessionId: null,
        ...tab,
        document: page.document,
        source: page.source,
        version: projection.version,
        projectedMarkerIds: message.projectedMarkerIds,
      });
      return;
    }
    const session = this.sessions.get(key);
    if (!session || session.sessionId !== message.sessionId) return;
    if (message.kind === "cancelled") {
      this.finish(session, "user");
      return;
    }
    const { annotation } = message;
    if (annotation.source.url !== session.page.source.url || this.committedIds.has(annotation.id)) {
      return;
    }
    this.committedIds.add(annotation.id);
    if (this.committedIds.size > MAX_REMEMBERED_COMMITS) {
      const [oldest] = this.committedIds;
      if (oldest) this.committedIds.delete(oldest);
    }
    this.remember(tab, session.page, [annotation.id]);
    this.emit({
      kind: "committed",
      ...publicSession(session),
      source: annotation.source,
      annotation,
    });
  }

  private handleReady(
    tab: AnnotationTab,
    reply: AnnotationGuestReply,
    token: string,
    source: BrowserAnnotationSource,
  ): void {
    const key = keyOf(tab);
    const previous = this.pages.get(key);
    if (previous?.document.token === token && previous.liveUrl === reply.liveUrl) return;
    const page: PageDocument = {
      liveUrl: reply.liveUrl,
      keys: new Set([reply.identityKey, reply.liveKey]),
      document: { token, key: reply.identityKey, url: source.url },
      source,
    };
    this.pages.set(key, page);
    const session = this.sessions.get(key);
    if (session) this.finish(session, "navigation");
    this.emit({
      kind: "document-changed",
      sessionId: null,
      ...tab,
      document: page.document,
      source,
    });
  }

  private remember(tab: AnnotationTab, page: PageDocument, annotationIds: readonly string[]): void {
    if (annotationIds.length === 0) return;
    void this.host
      .remember({ threadId: tab.threadId, tabId: tab.tabId, liveUrl: page.liveUrl, annotationIds })
      .catch(() => {});
  }

  private finish(session: ActiveSession, reason: BrowserAnnotationCancelReason): void {
    const key = keyOf(session);
    if (this.sessions.get(key) !== session) return;
    this.sessions.delete(key);
    this.emit({ kind: "cancelled", ...publicSession(session), reason });
  }

  private emit(event: BrowserAnnotationEvent): void {
    for (const listener of [...this.listeners]) {
      try {
        listener(event);
      } catch {
        // A listener must never disrupt the session's own bookkeeping.
      }
    }
  }
}
