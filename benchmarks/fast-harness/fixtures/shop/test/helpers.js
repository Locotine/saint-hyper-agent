import { manualClock } from "../src/clock.js";
import { createShop } from "../src/shop.js";

/** A shop with three products in stock and one customer in Germany. */
export function testShop(options = {}) {
  const clock = manualClock();
  const shop = createShop({
    clock,
    send: async () => ({ approved: true, reference: "ok" }),
    ...options,
  });
  shop.catalog.add({ sku: "mug", name: "Blue mug", price: 1200, grams: 400, tags: ["kitchen"] });
  shop.catalog.add({ sku: "tea", name: "Green tea", price: 800, grams: 250, taxClass: "reduced" });
  shop.catalog.add({ sku: "gift", name: "Gift card", price: 2500, taxClass: "none" });
  for (const sku of ["mug", "tea", "gift"]) shop.inventory.receive(sku, 10);
  const customer = shop.customers.register({
    name: "Ada",
    email: "ada@example.com",
    country: "DE",
  });
  const order = (items, more = {}) => {
    const cart = shop.newCart();
    for (const [sku, quantity] of Object.entries(items)) cart.add(sku, quantity);
    return shop.orders.place({ customerId: customer.id, cart, ...more });
  };
  return { ...shop, clock, customer, order };
}
