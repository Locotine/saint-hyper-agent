import { ThreadId } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import { mergeSidebarThreadOrder } from "./remoteThreadNavigation";

const id = ThreadId.makeUnsafe;

describe("mergeSidebarThreadOrder", () => {
  it("walks each section top to bottom, this computer's rows before the hosts'", () => {
    expect(
      mergeSidebarThreadOrder({
        localIds: [id("pin"), id("a"), id("b"), id("later")],
        localPinnedIds: new Set([id("pin")]),
        localSnoozedIds: new Set([id("later")]),
        remote: {
          pinned: [id("ssh:h~pin")],
          project: [id("ssh:h~a"), id("ssh:h~pin")],
          snoozed: [id("ssh:h~later")],
        },
      }),
    ).toEqual(["pin", "ssh:h~pin", "a", "b", "ssh:h~a", "later", "ssh:h~later"]);
  });

  it("walks the Activity view's Snoozed section before the hosts' chats below it", () => {
    expect(
      mergeSidebarThreadOrder({
        localIds: [id("a"), id("later")],
        localPinnedIds: new Set(),
        localSnoozedIds: new Set(),
        remote: { pinned: [], project: [id("ssh:h~a")], snoozed: [id("ssh:h~later")] },
        snoozedBeforeRemoteProjects: true,
      }),
    ).toEqual(["a", "later", "ssh:h~later", "ssh:h~a"]);
  });

  it("leaves this computer's order alone without hosts", () => {
    const localIds = [id("pin"), id("a"), id("later")];
    expect(
      mergeSidebarThreadOrder({
        localIds,
        localPinnedIds: new Set([id("pin")]),
        localSnoozedIds: new Set([id("later")]),
        remote: { pinned: [], project: [], snoozed: [] },
      }),
    ).toEqual(localIds);
  });
});
