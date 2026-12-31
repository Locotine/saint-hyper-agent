import assert from "node:assert/strict";
import { test } from "node:test";
import { deliveryDays, shippingPrice } from "../src/shipping.js";

test("counts every started kilogram", () => {
  assert.equal(shippingPrice({ country: "DE", grams: 1001, discountedSum: 0 }), 510);
  assert.equal(shippingPrice({ country: "AT", grams: 500, discountedSum: 0 }), 910);
});

test("is free from the limit of the zone", () => {
  assert.equal(shippingPrice({ country: "DE", grams: 100, discountedSum: 5000 }), 0);
  assert.equal(shippingPrice({ country: "CH", grams: 100, discountedSum: 99999 }), 1740);
});

test("express costs double, or once when free", () => {
  assert.equal(shippingPrice({ country: "DE", grams: 100, discountedSum: 0, express: true }), 900);
  const free = { country: "DE", grams: 100, discountedSum: 5000, express: true };
  assert.equal(shippingPrice(free), 450);
  assert.equal(deliveryDays("FR", true), 2);
});
