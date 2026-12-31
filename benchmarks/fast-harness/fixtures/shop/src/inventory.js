import { conflict } from "./errors.js";

/** Stock by product: `onHand` lies in the warehouse, `reserved` of it belongs to open orders. */
export class Inventory {
  #stock = new Map();

  #entry(sku) {
    if (!this.#stock.has(sku)) this.#stock.set(sku, { onHand: 0, reserved: 0 });
    return this.#stock.get(sku);
  }

  receive(sku, count) {
    this.#entry(sku).onHand += count;
  }

  available(sku) {
    const { onHand, reserved } = this.#entry(sku);
    return onHand - reserved;
  }

  onHand(sku) {
    return this.#entry(sku).onHand;
  }

  /** Reserves every line or none. */
  reserve(lines) {
    const short = lines.filter((line) => this.available(line.sku) < line.quantity);
    if (short.length > 0) {
      throw conflict("Some products are out of stock.", { skus: short.map((line) => line.sku) });
    }
    for (const line of lines) this.#entry(line.sku).reserved += line.quantity;
  }

  release(lines) {
    for (const line of lines) this.#entry(line.sku).reserved -= line.quantity;
  }

  commit(lines) {
    for (const line of lines) {
      const entry = this.#entry(line.sku);
      entry.reserved -= line.quantity;
      entry.onHand -= line.quantity;
    }
  }

  lowStock(threshold) {
    return [...this.#stock.keys()].filter((sku) => this.available(sku) < threshold).sort();
  }
}
