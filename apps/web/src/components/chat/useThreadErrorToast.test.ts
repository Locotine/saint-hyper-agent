// FILE: useThreadErrorToast.test.ts
// Purpose: Guards the thread error toast payload and its quarantine recovery action.
// Layer: Chat status presentation tests
// Depends on: the toast option builder and the provider-delivery block format.

import { ThreadId } from "@saint/contracts";
import { formatProviderDeliveryBlockDetail } from "@saint/shared/providerDeliveryBlock";
import { describe, expect, it, vi } from "vitest";

import type { ThreadShell } from "../../types";
import {
  buildThreadErrorToastOptions,
  decideThreadErrorToastAction,
  reconcileThreadErrorShells,
  threadErrorToastId,
  type ThreadErrorToastReconcileState,
} from "./useThreadErrorToast";

const threadId = ThreadId.makeUnsafe("11111111-1111-4111-8111-111111111111");

const blockedError = formatProviderDeliveryBlockDetail(
  "External provider command claim expired without a durable acceptance result; execution was not replayed.",
);

function build(error: string, unblocking = false) {
  return buildThreadErrorToastOptions({
    error,
    threadId,
    unblocking,
    onClose: () => {},
    onUnblock: () => {},
  });
}

describe("buildThreadErrorToastOptions", () => {
  it("renders a persistent error toast scoped to its thread", () => {
    const options = build("The provider rejected the prompt.");

    expect(options.id).toBe(threadErrorToastId(threadId));
    expect(options.type).toBe("error");
    expect(options.title).toBe("The provider rejected the prompt.");
    expect(options.timeout).toBe(0);
    expect(options.data).toMatchObject({
      copyText: "The provider rejected the prompt.",
      threadId,
    });
  });

  it("offers the unblock action for a provider-delivery quarantine", () => {
    expect(build(blockedError).actionProps).toMatchObject({ children: "Unblock thread" });
  });

  it("disables the action while unblocking", () => {
    expect(build(blockedError, true).actionProps).toMatchObject({
      children: "Unblocking…",
      disabled: true,
    });
  });

  it("hides the action for unrelated thread errors", () => {
    expect(build("The provider rejected the prompt.").actionProps).toBeUndefined();
  });
});

describe("decideThreadErrorToastAction", () => {
  const error = "Provider adapter request failed (grok): connect ETIMEDOUT";

  it("keeps the hydrated stored error off the toast surface", () => {
    expect(
      decideThreadErrorToastAction({
        previous: undefined,
        error,
        liveToastOpen: false,
        threadVisible: false,
      }),
    ).toBe("none");
  });

  it("toasts when a live error lands on a thread that is not visible", () => {
    expect(
      decideThreadErrorToastAction({
        previous: "an earlier failure",
        error,
        liveToastOpen: false,
        threadVisible: false,
      }),
    ).toBe("toast");
    expect(
      decideThreadErrorToastAction({
        previous: null,
        error,
        liveToastOpen: false,
        threadVisible: false,
      }),
    ).toBe("toast");
  });

  it("never toasts a live error while the thread is on screen", () => {
    // The transcript's inline banner already reports it — a toast would show
    // the same failure twice.
    expect(
      decideThreadErrorToastAction({
        previous: "an earlier failure",
        error,
        liveToastOpen: false,
        threadVisible: true,
      }),
    ).toBe("none");
    expect(
      decideThreadErrorToastAction({
        previous: null,
        error,
        liveToastOpen: false,
        threadVisible: true,
      }),
    ).toBe("none");
    expect(
      decideThreadErrorToastAction({
        previous: error,
        error,
        liveToastOpen: true,
        threadVisible: true,
      }),
    ).toBe("none");
  });

  it("does not re-toast the same stored value on re-render", () => {
    expect(
      decideThreadErrorToastAction({
        previous: error,
        error,
        liveToastOpen: false,
        threadVisible: false,
      }),
    ).toBe("none");
  });

  it("refreshes in place while a live toast is already open", () => {
    expect(
      decideThreadErrorToastAction({
        previous: error,
        error,
        liveToastOpen: true,
        threadVisible: false,
      }),
    ).toBe("refresh");
  });
});

describe("reconcileThreadErrorShells", () => {
  const threadA = ThreadId.makeUnsafe("22222222-2222-4222-8222-222222222222");
  const threadB = ThreadId.makeUnsafe("33333333-3333-4333-8333-333333333333");
  const makeShell = (id: ThreadId, error: string | null, updatedAt: string): ThreadShell =>
    ({ id, error, updatedAt }) as unknown as ThreadShell;

  it("skips unchanged shells and updatedAt-only bumps without calling close or add", () => {
    const state: ThreadErrorToastReconcileState = {
      previousShells: undefined,
      lastErrorByThread: new Map(),
      liveToastThreads: new Set(),
    };
    const onAddToast = vi.fn();
    const onCloseToastSilently = vi.fn();
    const run = (shells: Record<ThreadId, ThreadShell>) =>
      reconcileThreadErrorShells({
        shells,
        state,
        isVisible: () => false,
        isUnblocking: () => false,
        onAddToast,
        onCloseToastSilently,
      });

    const shellA = makeShell(threadA, null, "2026-04-05T10:00:00.000Z");
    const shellB = makeShell(threadB, "hydrated error", "2026-04-05T10:00:00.000Z");

    // Hydration records baseline without toasting or closing error-free threads.
    run({ [threadA]: shellA, [threadB]: shellB });
    expect(onAddToast).not.toHaveBeenCalled();
    expect(onCloseToastSilently).not.toHaveBeenCalled();

    // Streaming updatedAt bumps on an error-free thread emit zero toast operations.
    run({
      [threadA]: makeShell(threadA, null, "2026-04-05T10:00:01.000Z"),
      [threadB]: shellB,
    });
    expect(onAddToast).not.toHaveBeenCalled();
    expect(onCloseToastSilently).not.toHaveBeenCalled();

    // A live error on an off-screen thread opens one toast.
    const liveErrorShellA = makeShell(threadA, "Provider timeout", "2026-04-05T10:00:02.000Z");
    run({ [threadA]: liveErrorShellA, [threadB]: shellB });
    expect(onAddToast).toHaveBeenCalledTimes(1);
    expect(onAddToast).toHaveBeenCalledWith(threadA, "Provider timeout", false);
    expect(onCloseToastSilently).not.toHaveBeenCalled();

    // Clearing the error closes ONLY the thread with an active live toast.
    run({
      [threadA]: makeShell(threadA, null, "2026-04-05T10:00:03.000Z"),
      [threadB]: shellB,
    });
    expect(onCloseToastSilently).toHaveBeenCalledTimes(1);
    expect(onCloseToastSilently).toHaveBeenCalledWith(threadA);

    // A new live error on threadB followed by deletion closes its live toast silently.
    run({
      [threadA]: makeShell(threadA, null, "2026-04-05T10:00:03.000Z"),
      [threadB]: makeShell(threadB, "Fresh error", "2026-04-05T10:00:04.000Z"),
    });
    expect(onAddToast).toHaveBeenCalledTimes(2);
    run({
      [threadA]: makeShell(threadA, null, "2026-04-05T10:00:03.000Z"),
    });
    expect(onCloseToastSilently).toHaveBeenCalledTimes(2);
    expect(onCloseToastSilently).toHaveBeenLastCalledWith(threadB);
  });
});
