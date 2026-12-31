import { isoMonth } from "./clock.js";
import { toCsv } from "./csv.js";
import { sum } from "./money.js";

const counts = (order) => order.status !== "cancelled";

/** Money kept per month of placing, newest month last. */
export function revenueByMonth(orders) {
  const months = new Map();
  for (const order of orders.filter(counts)) {
    const month = isoMonth(order.placedAt);
    const entry = months.get(month) ?? { month, orders: 0, revenue: 0 };
    entry.orders += 1;
    entry.revenue += order.total - order.refunded;
    months.set(month, entry);
  }
  return [...months.values()].sort((a, b) => a.month.localeCompare(b.month));
}

export function bestSellers(orders, limit = 5) {
  const products = new Map();
  for (const line of orders.filter(counts).flatMap((order) => order.lines)) {
    const entry = products.get(line.sku) ?? { sku: line.sku, name: line.name, quantity: 0 };
    entry.quantity += line.quantity;
    products.set(line.sku, entry);
  }
  return [...products.values()]
    .sort((a, b) => b.quantity - a.quantity || a.sku.localeCompare(b.sku))
    .slice(0, limit);
}

export function averageOrder(orders) {
  const counted = orders.filter(counts);
  if (counted.length === 0) return 0;
  return Math.round(sum(counted.map((order) => order.total)) / counted.length);
}

export const revenueCsv = (orders) => toCsv(revenueByMonth(orders), ["month", "orders", "revenue"]);
