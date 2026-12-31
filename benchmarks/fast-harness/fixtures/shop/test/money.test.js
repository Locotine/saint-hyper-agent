import assert from "node:assert/strict";
import { test } from "node:test";
import { allocate, format, share, toCents } from "../src/money.js";

test("reads and prints amounts", () => {
  assert.equal(toCents("12.5"), 1250);
  assert.equal(toCents("3,07"), 307);
  assert.throws(() => toCents("1.234"));
  assert.equal(format(-1205), "-12.05 €");
});

test("rounds half up", () => {
  assert.equal(share(50, 100), 1);
  assert.equal(share(49, 100), 0);
});

test("allocates every cent", () => {
  assert.deepEqual(allocate(100, [1, 1, 1]), [34, 33, 33]);
  assert.deepEqual(allocate(5, [0, 0]), [0, 0]);
});
