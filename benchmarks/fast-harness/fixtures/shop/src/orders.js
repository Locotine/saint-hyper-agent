import { conflict, invalid } from "./errors.js";
import { quote } from "./pricing.js";
import { deliveryDays } from "./shipping.js";
import { Table } from "./store.js";

/** placed → shipped → refunded, or placed → cancelled. */
export class Orders {
  #orders = new Table("order");
  #services;

  constructor(services) {
    this.#services = services;
  }

  async place({ customerId, cart, couponCode = null, express = false }) {
    const { catalog, coupons, customers, inventory, gateway, clock, events } = this.#services;
    if (cart.isEmpty) throw invalid("cart", "is empty");
    const customer = customers.get(customerId);
    const priced = quote({
      catalog,
      items: cart.items,
      country: customer.country,
      coupon: couponCode ? coupons.find(couponCode, clock.now()) : null,
      tier: customers.tier(customerId),
      express,
    });
    inventory.reserve(priced.lines);
    let payment;
    try {
      payment = await gateway.charge({ amount: priced.total, customerId });
    } catch (error) {
      inventory.release(priced.lines);
      throw error;
    }
    const order = this.#orders.insert({
      ...priced,
      customerId,
      country: customer.country,
      express,
      status: "placed",
      payment,
      refunded: 0,
      placedAt: clock.now(),
      shippedAt: null,
    });
    events.emit("order.placed", order);
    return order;
  }

  ship(id) {
    const { inventory, clock, events } = this.#services;
    const order = this.#expect(id, "placed");
    inventory.commit(order.lines);
    const shipped = this.#orders.update({ ...order, status: "shipped", shippedAt: clock.now() });
    events.emit("order.shipped", shipped);
    return { ...shipped, arrivesInDays: deliveryDays(order.country, order.express) };
  }

  cancel(id) {
    const { inventory, events } = this.#services;
    const order = this.#expect(id, "placed");
    inventory.release(order.lines);
    const cancelled = this.#orders.update({
      ...order,
      status: "cancelled",
      refunded: order.total,
    });
    events.emit("order.cancelled", cancelled);
    return cancelled;
  }

  recordRefund(id, cents) {
    const order = this.#orders.get(id);
    const refunded = order.refunded + cents;
    const status = refunded === order.total ? "refunded" : order.status;
    return this.#orders.update({ ...order, refunded, status });
  }

  #expect(id, status) {
    const order = this.#orders.get(id);
    if (order.status !== status) {
      throw conflict(`Order ${id} is ${order.status}, not ${status}.`, { id });
    }
    return order;
  }

  get(id) {
    return this.#orders.get(id);
  }

  ofCustomer(customerId) {
    return this.#orders.where((order) => order.customerId === customerId);
  }

  all() {
    return this.#orders.all();
  }
}
