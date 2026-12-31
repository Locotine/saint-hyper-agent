import assert from "node:assert/strict";
import { test } from "node:test";
import { quote } from "../src/pricing.js";
import { testShop } from "./helpers.js";

test("adds shipping and tax by class", () => {
  const { catalog } = testShop();
  const items = [
    { sku: "mug", quantity: 2 },
    { sku: "tea", quantity: 1 },
  ];
  const priced = quote({ catalog, items, country: "DE" });
  assert.equal(priced.subtotal, 3200);
  assert.equal(priced.shipping, 390 + 2 * 60);
  assert.deepEqual(priced.tax.byClass, { standard: 553, reduced: 56, none: 0 });
  assert.equal(priced.total, 3200 + 510 + 609);
});

test("takes the best single discount", () => {
  const { catalog } = testShop();
  const tier = { name: "gold", discount: 700 };
  const items = [{ sku: "mug", quantity: 5 }];
  const coupon = { code: "ten", kind: "percent", value: 1000, minimum: 0 };
  assert.equal(quote({ catalog, items, country: "DE", tier, coupon }).discount.cents, 600);
  assert.equal(quote({ catalog, items, country: "DE", tier }).discount.label, "Tier gold");
});

test("spreads the discount before tax", () => {
  const { catalog } = testShop();
  const items = [
    { sku: "mug", quantity: 1 },
    { sku: "gift", quantity: 2 },
  ];
  const coupon = { code: "half", kind: "percent", value: 5000, minimum: 0 };
  const priced = quote({ catalog, items, country: "DE", coupon });
  assert.equal(priced.tax.byClass.standard, 200);
});
