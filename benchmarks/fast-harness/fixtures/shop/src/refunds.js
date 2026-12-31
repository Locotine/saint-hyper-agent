import { daysBetween } from "./clock.js";
import { RETURN_DAYS } from "./config.js";
import { conflict } from "./errors.js";
import { requireCents } from "./validation.js";

export class Refunds {
  #services;

  constructor(services) {
    this.#services = services;
  }

  /** Refunds `cents`, or everything that is left. */
  refund(orderId, cents = null) {
    const { orders, clock, events } = this.#services;
    const order = orders.get(orderId);
    if (order.status !== "shipped") {
      throw conflict(`Order ${orderId} cannot be refunded while ${order.status}.`, { orderId });
    }
    if (daysBetween(order.shippedAt, clock.now()) > RETURN_DAYS) {
      throw conflict("The time to return this order is over.", { orderId });
    }
    const left = order.total - order.refunded;
    const amount = cents === null ? left : requireCents("amount", cents);
    if (amount > left) throw conflict("This is more than was paid.", { orderId, left });
    const updated = orders.recordRefund(orderId, amount);
    events.emit("order.refunded", { order: updated, amount });
    return updated;
  }
}
