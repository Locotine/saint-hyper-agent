import assert from "node:assert/strict";
import { test } from "node:test";
import { Gateway, NetworkError } from "../src/gateway.js";

// These wait for the real delays on purpose: a shorter one once hid a retry storm.

test("tries a network error again until it works", async () => {
  let calls = 0;
  const gateway = new Gateway(async () => {
    calls += 1;
    if (calls < 4) throw new NetworkError("down");
    return { approved: true, reference: "r1" };
  });
  assert.deepEqual(await gateway.charge({ amount: 1 }), { reference: "r1", attempts: 4 });
});

test("gives up after the last attempt and doubles the wait", async () => {
  const at = [];
  const gateway = new Gateway(async () => {
    at.push(Date.now());
    throw new NetworkError("down");
  });
  await assert.rejects(gateway.charge({ amount: 1 }), { code: "unavailable" });
  assert.equal(at.length, 4);
  assert.ok(at[3] - at[2] >= 1900);
});

test("never repeats a declined card", async () => {
  let calls = 0;
  const gateway = new Gateway(async () => {
    calls += 1;
    return { approved: false };
  });
  await assert.rejects(gateway.charge({ amount: 1 }), { code: "declined" });
  assert.equal(calls, 1);
});

test("waits a full outage out", async () => {
  const started = Date.now();
  const gateway = new Gateway(async () => {
    if (Date.now() - started < 3000) throw new NetworkError("down");
    return { approved: true, reference: "late" };
  });
  assert.equal((await gateway.charge({ amount: 1 })).reference, "late");
});
