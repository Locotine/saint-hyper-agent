import assert from "node:assert/strict";
import { test } from "node:test";
import { testShop } from "./helpers.js";

test("reserves, commits and releases stock", async () => {
  const shop = testShop();
  const first = await shop.order({ mug: 3 });
  assert.equal(shop.inventory.available("mug"), 7);
  assert.equal(shop.inventory.onHand("mug"), 10);
  shop.orders.ship(first.id);
  assert.equal(shop.inventory.onHand("mug"), 7);
  const second = await shop.order({ mug: 2 });
  shop.orders.cancel(second.id);
  assert.equal(shop.inventory.available("mug"), 7);
});

test("reserves nothing when one line is short", async () => {
  const shop = testShop();
  await assert.rejects(shop.order({ mug: 2, tea: 11 }), { code: "conflict" });
  assert.equal(shop.inventory.available("mug"), 10);
});

test("releases the stock of a declined payment", async () => {
  const shop = testShop({ send: async () => ({ approved: false }) });
  await assert.rejects(shop.order({ mug: 1 }), { code: "declined" });
  assert.equal(shop.inventory.available("mug"), 10);
});

test("cannot ship twice", async () => {
  const shop = testShop();
  const order = await shop.order({ tea: 1 });
  assert.equal(shop.orders.ship(order.id).arrivesInDays, 2);
  assert.throws(() => shop.orders.ship(order.id), { code: "conflict" });
});
