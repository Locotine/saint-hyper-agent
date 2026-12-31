/** One point per full euro of the discounted sum. */
export const pointsFor = (order) => Math.floor(order.discountedSum / 100);

export function connectLoyalty({ events, customers }) {
  events.on("order.shipped", (order) => {
    customers.addPoints(order.customerId, pointsFor(order));
  });
  events.on("order.refunded", ({ order }) => {
    if (order.status === "refunded") customers.addPoints(order.customerId, -pointsFor(order));
  });
}
