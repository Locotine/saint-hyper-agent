import { isoDay } from "./clock.js";
import { format } from "./money.js";

const row = (label, cents) => `${label.padEnd(32)}${format(cents).padStart(14)}`;

/** A plain-text invoice. */
export function invoice(order, customer) {
  const lines = [
    `Invoice ${order.id}`,
    `Date: ${isoDay(order.placedAt)}`,
    `Customer: ${customer.name} <${customer.email}>`,
    "",
    ...order.lines.map((line) => row(`${line.quantity} x ${line.name}`, line.total)),
  ];
  if (order.discount.cents > 0) lines.push(row(order.discount.label, -order.discount.cents));
  lines.push(row(order.express ? "Express shipping" : "Shipping", order.shipping));
  for (const [taxClass, cents] of Object.entries(order.tax.byClass)) {
    if (cents > 0) lines.push(row(`Tax (${taxClass})`, cents));
  }
  lines.push(row("Total", order.total));
  if (order.refunded > 0) lines.push(row("Refunded", -order.refunded));
  return `${lines.join("\n")}\n`;
}
