import assert from "node:assert/strict";
import { test } from "node:test";
import { invoice } from "../src/invoices.js";
import { averageOrder, bestSellers, revenueByMonth, revenueCsv } from "../src/reports.js";
import { search } from "../src/search.js";
import { testShop } from "./helpers.js";

test("reports leave cancelled orders out", async () => {
  const shop = testShop();
  const kept = await shop.order({ mug: 1 });
  const cancelled = await shop.order({ tea: 4 });
  shop.orders.cancel(cancelled.id);
  shop.clock.advanceDays(40);
  const later = await shop.order({ mug: 2, tea: 1 });
  const orders = shop.orders.all();
  assert.deepEqual(revenueByMonth(orders), [
    { month: "2026-01", orders: 1, revenue: kept.total },
    { month: "2026-02", orders: 1, revenue: later.total },
  ]);
  assert.deepEqual(
    bestSellers(orders).map((entry) => [entry.sku, entry.quantity]),
    [
      ["mug", 3],
      ["tea", 1],
    ],
  );
  assert.equal(averageOrder(orders), Math.round((kept.total + later.total) / 2));
  assert.match(revenueCsv(orders), /^month,orders,revenue\n2026-01,1,\d+\n/);
});

test("prints an invoice", async () => {
  const shop = testShop();
  const text = invoice(await shop.order({ mug: 1 }), shop.customer);
  assert.match(text, /1 x Blue mug +12\.00 €/);
  assert.match(text, /Tax \(standard\)/);
  assert.doesNotMatch(text, /Refunded/);
});

test("finds products by every word", () => {
  const { catalog } = testShop();
  assert.deepEqual(
    search(catalog, "blu mug").map((product) => product.id),
    ["mug"],
  );
  assert.deepEqual(search(catalog, "blue tea"), []);
});
