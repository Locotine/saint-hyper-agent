import type { UiSyncClientPresence } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import { queuedTurnsKeyChanged, reconcileQueuedTurns } from "./uiSyncQueuedTurns";

const turn = (id: string, ownerClientId: string) => ({
  id,
  text: id,
  createdAt: "2026-12-24T02:18:55.451Z",
  ownerClientId,
});
const presence = (clientId: string): UiSyncClientPresence => ({
  clientId,
  deviceLabel: clientId,
  deviceType: "Desktop",
  isPwa: false,
  activeThreadId: null,
  activeRoute: "/",
  typingInThreadId: null,
  updatedAt: "2026-12-24T02:18:55.451Z",
});
const base = {
  localIdsByThreadId: new Map<string, ReadonlySet<string>>(),
  presences: [],
  selfClientId: "desktop-new",
  isEarlierSelf: (id: string) => id === "desktop-old",
};

describe("reconcileQueuedTurns", () => {
  it("does not show a message of this app from before a restart as another device's", () => {
    const server = { t: [turn("sent", "desktop-old")] };
    expect(reconcileQueuedTurns({ ...base, server })).toEqual({
      foreign: {},
      staleThreadIds: ["t"],
    });
  });

  it("leaves the copy alone while the message still waits here", () => {
    const server = { t: [turn("waiting", "desktop-old")] };
    const localIdsByThreadId = new Map([["t", new Set(["waiting"])]]);
    expect(reconcileQueuedTurns({ ...base, server, localIdsByThreadId })).toEqual({
      foreign: {},
      staleThreadIds: [],
    });
  });

  it("keeps showing what other devices queued", () => {
    const server = { t: [turn("phone", "web-phone")], u: [turn("window", "desktop-old")] };
    const presences = [presence("desktop-old")];
    expect(reconcileQueuedTurns({ ...base, server, presences })).toEqual({
      foreign: server,
      staleThreadIds: [],
    });
  });
});

describe("queuedTurnsKeyChanged", () => {
  it("never publishes an empty queue for a thread this device has not queued in", () => {
    expect(queuedTurnsKeyChanged(undefined, "[]")).toBe(false);
  });

  it("publishes a new queue and one that was emptied here", () => {
    expect(queuedTurnsKeyChanged(undefined, '[["a","hi"]]')).toBe(true);
    expect(queuedTurnsKeyChanged('[["a","hi"]]', "[]")).toBe(true);
    expect(queuedTurnsKeyChanged('[["a","hi"]]', '[["a","hi"]]')).toBe(false);
  });
});
