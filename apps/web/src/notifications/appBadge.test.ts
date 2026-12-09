// FILE: appBadge.test.ts
// Purpose: Unit tests for cross-OS app icon notification badge tracking across
//          local and remote completed threads, window focus clearing, and opt-out.
// Layer: Notification runtime unit tests

import { describe, expect, it, vi } from "vitest";

import { createAppBadgeController } from "./appBadge";

describe("createAppBadgeController", () => {
  it("deduplicates repeated completions per thread and updates count on add/clear", () => {
    const applyCount = vi.fn();
    const controller = createAppBadgeController({ applyCount });

    controller.markUnread("thread-a");
    controller.markUnread("thread-a");
    expect(controller.getCount()).toBe(1);
    expect(applyCount).toHaveBeenCalledTimes(1);
    expect(applyCount).toHaveBeenLastCalledWith(1);

    controller.markUnread("ssh:a1b2c3d4/thread-b");
    expect(controller.getCount()).toBe(2);
    expect(applyCount).toHaveBeenLastCalledWith(2);

    controller.clearThreads(["thread-a"]);
    expect(controller.getCount()).toBe(1);
    expect(applyCount).toHaveBeenLastCalledWith(1);

    // Clearing an already-read thread does not emit redundant IPC calls.
    controller.clearThreads(["thread-a"]);
    expect(applyCount).toHaveBeenCalledTimes(3);

    controller.clearThreads(["ssh:a1b2c3d4/thread-b"]);
    expect(controller.getCount()).toBe(0);
    expect(applyCount).toHaveBeenLastCalledWith(0);
  });

  it("clears the badge and suppresses increments when disabled", () => {
    const applyCount = vi.fn();
    const controller = createAppBadgeController({ applyCount });

    controller.markUnread("thread-1");
    expect(applyCount).toHaveBeenLastCalledWith(1);

    controller.setEnabled(false);
    expect(controller.getCount()).toBe(0);
    expect(applyCount).toHaveBeenLastCalledWith(0);

    controller.markUnread("thread-2");
    expect(controller.getCount()).toBe(0);
    expect(applyCount).toHaveBeenCalledTimes(2);

    controller.setEnabled(true);
    controller.markUnread("thread-3");
    expect(controller.getCount()).toBe(1);
    expect(applyCount).toHaveBeenLastCalledWith(1);
  });
});
