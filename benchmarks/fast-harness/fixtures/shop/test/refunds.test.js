import assert from "node:assert/strict";
import { test } from "node:test";
import { testShop } from "./helpers.js";

test("refunds in parts, never more than was paid", async () => {
  const shop = testShop();
  const order = await shop.order({ mug: 1 });
  shop.orders.ship(order.id);
  shop.refunds.refund(order.id, 500);
  assert.throws(() => shop.refunds.refund(order.id, order.total), { code: "conflict" });
  const done = shop.refunds.refund(order.id);
  assert.equal(done.status, "refunded");
  assert.equal(done.refunded, order.total);
});

test("refuses a late return", async () => {
  const shop = testShop();
  const order = await shop.order({ mug: 1 });
  shop.orders.ship(order.id);
  shop.clock.advanceDays(31);
  assert.throws(() => shop.refunds.refund(order.id), { code: "conflict" });
});

test("earns points on shipping and loses them on a full refund", async () => {
  const shop = testShop();
  const order = await shop.order({ gift: 2 });
  assert.equal(shop.customers.get(shop.customer.id).pointsEarned, 0);
  shop.orders.ship(order.id);
  assert.equal(shop.customers.get(shop.customer.id).pointsEarned, 50);
  shop.refunds.refund(order.id);
  assert.equal(shop.customers.get(shop.customer.id).pointsEarned, 0);
});
