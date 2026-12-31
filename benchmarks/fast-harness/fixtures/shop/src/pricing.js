import { bestDiscount } from "./discounts.js";
import { sum } from "./money.js";
import { shippingPrice } from "./shipping.js";
import { taxOf } from "./tax.js";

/** What an order would cost now. Nothing is reserved or stored. */
export function quote({ catalog, items, country, coupon = null, tier = null, express = false }) {
  const lines = items.map(({ sku, quantity }) => {
    const product = catalog.get(sku);
    return {
      sku,
      name: product.name,
      quantity,
      unitPrice: product.price,
      total: product.price * quantity,
      grams: product.grams * quantity,
      taxClass: product.taxClass,
    };
  });
  const subtotal = sum(lines.map((line) => line.total));
  const discount = bestDiscount(subtotal, { coupon, tier });
  const discountedSum = subtotal - discount.cents;
  const shipping = shippingPrice({
    country,
    grams: sum(lines.map((line) => line.grams)),
    discountedSum,
    express,
  });
  const tax = taxOf(lines, discount.cents, shipping, country);
  return {
    lines,
    subtotal,
    discount,
    discountedSum,
    shipping,
    tax,
    total: discountedSum + shipping + tax.total,
  };
}
