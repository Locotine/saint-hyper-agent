import { invalid } from "./errors.js";
import { Table } from "./store.js";
import { requireCents, requireText } from "./validation.js";

const TAX_CLASSES = ["standard", "reduced", "none"];

export class Catalog {
  #products = new Table("product");

  add({ sku, name, price, grams = 0, taxClass = "standard", tags = [] }) {
    if (!TAX_CLASSES.includes(taxClass)) throw invalid("taxClass", `unknown class ${taxClass}`);
    return this.#products.insert({
      id: requireText("sku", sku, 40),
      name: requireText("name", name),
      price: requireCents("price", price),
      grams,
      taxClass,
      tags: tags.map((tag) => tag.toLowerCase()),
      active: true,
    });
  }

  get(sku) {
    return this.#products.get(sku);
  }

  setPrice(sku, price) {
    const product = this.#products.get(sku);
    return this.#products.update({ ...product, price: requireCents("price", price) });
  }

  retire(sku) {
    return this.#products.update({ ...this.#products.get(sku), active: false });
  }

  active() {
    return this.#products.where((product) => product.active);
  }

  all() {
    return this.#products.all();
  }
}
