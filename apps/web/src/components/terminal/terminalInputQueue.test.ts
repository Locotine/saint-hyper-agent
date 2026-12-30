// FILE: terminalInputQueue.test.ts
// Purpose: Covers ordered, coalesced terminal input writes.
// Layer: Web terminal unit tests

import { describe, expect, it } from "vitest";

import { createTerminalInputQueue } from "./terminalInputQueue";

function deferred() {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function settle() {
  for (let index = 0; index < 5; index += 1) await Promise.resolve();
}

describe("createTerminalInputQueue", () => {
  it("keeps one write in flight and sends later input in order, concatenated", async () => {
    const writes: Array<{ data: string; done: ReturnType<typeof deferred> }> = [];
    const queue = createTerminalInputQueue({
      write: (data) => {
        const done = deferred();
        writes.push({ data, done });
        return done.promise;
      },
      onError: () => undefined,
    });

    queue.enqueue("a", "write failed");
    queue.enqueue("\u007f", "write failed");
    queue.enqueue("á", "write failed");
    expect(writes.map((write) => write.data)).toEqual(["a"]);

    writes[0]!.done.resolve();
    await settle();
    expect(writes.map((write) => write.data)).toEqual(["a", "\u007fá"]);
  });

  it("holds what is typed behind a reserved place until that is known", async () => {
    const writes: string[] = [];
    const queue = createTerminalInputQueue({
      write: async (data) => void writes.push(data),
      onError: () => undefined,
    });
    const fill = queue.reserve("write failed");
    const leaveEmpty = queue.reserve("write failed");
    queue.enqueue("j", "write failed");
    await settle();
    expect(writes).toEqual([]);
    leaveEmpty("");
    fill("\u0016");
    await settle();
    await settle();
    expect(writes.join("")).toBe("\u0016j");
  });

  it("reports a failed write and keeps sending the rest in order", async () => {
    const writes: Array<{ data: string; done: ReturnType<typeof deferred> }> = [];
    const errors: string[] = [];
    const queue = createTerminalInputQueue({
      write: (data) => {
        const done = deferred();
        writes.push({ data, done });
        return done.promise;
      },
      onError: (_error, fallbackError) => errors.push(fallbackError),
    });

    queue.enqueue("\u007f", "write failed");
    queue.enqueue("\u000c", "clear failed");
    queue.enqueue("x", "write failed");
    writes[0]!.done.reject(new Error("boom"));
    await settle();
    expect(errors).toEqual(["write failed"]);
    expect(writes.map((write) => write.data)).toEqual(["\u007f", "\u000c"]);

    writes[1]!.done.resolve();
    await settle();
    expect(writes.map((write) => write.data)).toEqual(["\u007f", "\u000c", "x"]);
  });

  it("drops queued input after dispose", async () => {
    const writes: string[] = [];
    const first = deferred();
    const queue = createTerminalInputQueue({
      write: (data) => {
        writes.push(data);
        return first.promise;
      },
      onError: () => undefined,
    });
    queue.enqueue("a", "write failed");
    queue.enqueue("b", "write failed");
    queue.dispose();
    first.resolve();
    await settle();
    queue.enqueue("c", "write failed");
    expect(writes).toEqual(["a"]);
  });
});
