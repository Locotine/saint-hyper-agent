import { LIMITS } from "./config.js";
import { conflict, invalid } from "./errors.js";
import { requireCount } from "./validation.js";

export class Cart {
  #items = new Map();
  #catalog;

  constructor(catalog) {
    this.#catalog = catalog;
  }

  add(sku, quantity = 1) {
    if (!this.#catalog.get(sku).active) throw invalid("sku", `${sku} is no longer sold`);
    if (!this.#items.has(sku) && this.#items.size >= LIMITS.linesPerOrder) {
      throw conflict("The cart is full.", { lines: LIMITS.linesPerOrder });
    }
    this.#items.set(sku, requireCount("quantity", (this.#items.get(sku) ?? 0) + quantity));
    return this;
  }

  remove(sku) {
    this.#items.delete(sku);
    return this;
  }

  setQuantity(sku, quantity) {
    if (quantity === 0) return this.remove(sku);
    if (!this.#items.has(sku)) return this.add(sku, quantity);
    this.#items.set(sku, requireCount("quantity", quantity));
    return this;
  }

  get items() {
    return [...this.#items].map(([sku, quantity]) => ({ sku, quantity }));
  }

  get isEmpty() {
    return this.#items.size === 0;
  }
}
