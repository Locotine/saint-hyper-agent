// FILE: uiSyncQueuedTurns.browser.ts
// Purpose: A queued message shows on other devices only while its owner is connected, so no
//          "Queued · Other device" row outlives the message or the device.

import {
  DEFAULT_UI_SYNC_STATE,
  type NativeApi,
  type UiSyncClientPresence,
  type UiSyncStreamEvent,
} from "@saint/contracts";
import { afterEach, expect, it, vi } from "vitest";

import { startUiSyncCoordinator } from "~/uiSync/uiSyncCoordinator";
import { useUiSyncPresenceStore } from "~/uiSync/uiSyncPresenceStore";

const at = "2027-01-01T10:00:00.000Z";
const presence = (clientId: string): UiSyncClientPresence => ({
  clientId,
  deviceLabel: clientId,
  deviceType: "iPhone",
  isPwa: true,
  activeThreadId: null,
  activeRoute: "/",
  typingInThreadId: null,
  updatedAt: at,
});
const turn = (ownerClientId: string) => ({ id: "m1", text: "Hi", createdAt: at, ownerClientId });
const shown = () => useUiSyncPresenceStore.getState().remoteQueuedTurnsByThreadId;

let stop = () => {};
afterEach(() => {
  stop();
  Reflect.deleteProperty(window, "nativeApi");
});

it("drops another device's queued message when that device is gone", () => {
  let emit: (event: UiSyncStreamEvent) => void = () => {};
  const applyOps = vi.fn(async () => ({ revision: 1, updatedAt: at }));
  Object.defineProperty(window, "nativeApi", {
    configurable: true,
    value: {
      uiSync: {
        applyOps,
        updatePresence: async () => null,
        onEvent: (listener: typeof emit) => {
          emit = listener;
          return () => {};
        },
      },
    } as unknown as NativeApi,
  });
  stop = startUiSyncCoordinator().stop;
  const queue = (originClientId: string, ownerClientId: string) =>
    emit({
      type: "opsApplied",
      revision: 2,
      updatedAt: at,
      originClientId,
      ops: [{ kind: "drafts.setQueuedTurns", scopedThreadId: "t", turns: [turn(ownerClientId)] }],
    });

  emit({ type: "snapshot", state: DEFAULT_UI_SYNC_STATE, presences: [presence("web-phone")] });
  queue("web-phone", "web-phone");
  expect(shown()).toEqual({ t: [turn("web-phone")] });

  emit({ type: "presenceUpdated", presences: [] });
  expect(shown()).toEqual({});
  // Back with the message still waiting: it shows again.
  emit({ type: "presenceUpdated", presences: [presence("web-phone")] });
  expect(shown()).toEqual({ t: [turn("web-phone")] });

  // This device's own message, which another device echoes, is never another device's.
  const { selfClientId } = useUiSyncPresenceStore.getState();
  queue("web-phone", selfClientId);
  expect(shown()).toEqual({});
  expect(applyOps).toHaveBeenLastCalledWith({
    clientId: selfClientId,
    ops: [{ kind: "drafts.setQueuedTurns", scopedThreadId: "t", turns: [] }],
  });
});
