import { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, sshHostId } from "@saint/shared/hostId";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createThreadPrewarmIntent, THREAD_PREWARM_HOVER_MS } from "./threadPrewarmIntent";

const one = ThreadId.makeUnsafe("thread-1");
const two = ThreadId.makeUnsafe("thread-2");
const host = sshHostId("a1b2c3d4");
const mouse = { pointerType: "mouse" };

function setup() {
  const log: string[] = [];
  const intent = createThreadPrewarmIntent((hostId, threadId) => {
    log.push(`load ${hostId} ${threadId}`);
    return () => log.push(`drop ${hostId} ${threadId}`);
  });
  return { log, intent };
}

describe("createThreadPrewarmIntent", () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  it("loads the thread the pointer rests on, on this computer or a host", () => {
    const { log, intent } = setup();
    intent.onPointerEnter(mouse, host, one);
    vi.advanceTimersByTime(THREAD_PREWARM_HOVER_MS - 1);
    expect(log).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(log).toEqual([`load ${host} thread-1`]);
  });

  it("loads nothing while the pointer only crosses the rows, or for a finger", () => {
    const { log, intent } = setup();
    for (const threadId of [one, two]) {
      intent.onPointerEnter(mouse, LOCAL_HOST_ID, threadId);
      vi.advanceTimersByTime(20);
      intent.onPointerLeave();
    }
    intent.onPointerEnter({ pointerType: "touch" }, LOCAL_HOST_ID, one);
    vi.advanceTimersByTime(1_000);
    expect(log).toEqual([]);
  });

  it("keeps one thread at a time", () => {
    const { log, intent } = setup();
    intent.prewarm(LOCAL_HOST_ID, one);
    intent.prewarm(LOCAL_HOST_ID, one);
    intent.prewarm(host, two);
    expect(log).toEqual(["load local thread-1", `load ${host} thread-2`, "drop local thread-1"]);
  });
});
