import { Cart } from "./cart.js";
import { Catalog } from "./catalog.js";
import { systemClock } from "./clock.js";
import { Customers } from "./customers.js";
import { Coupons } from "./discounts.js";
import { Events } from "./events.js";
import { Gateway } from "./gateway.js";
import { Inventory } from "./inventory.js";
import { connectLoyalty } from "./loyalty.js";
import { Orders } from "./orders.js";
import { Refunds } from "./refunds.js";

/** Builds a shop. `send` talks to the card company. */
export function createShop({ send, clock = systemClock, gatewayOptions } = {}) {
  const services = {
    clock,
    events: new Events(),
    catalog: new Catalog(),
    customers: new Customers(),
    coupons: new Coupons(),
    inventory: new Inventory(),
    gateway: new Gateway(send, gatewayOptions),
  };
  services.orders = new Orders(services);
  services.refunds = new Refunds(services);
  connectLoyalty(services);
  return { ...services, newCart: () => new Cart(services.catalog) };
}
