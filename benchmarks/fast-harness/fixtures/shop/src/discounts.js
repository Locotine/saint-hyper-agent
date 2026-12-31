import { invalid } from "./errors.js";
import { share } from "./money.js";

/**
 * A coupon is `{ code, kind, value, minimum?, validUntil? }`. `percent` takes basis points of the
 * sum, `amount` takes cents.
 */
export class Coupons {
  #coupons = new Map();

  add(coupon) {
    if (!["percent", "amount"].includes(coupon.kind)) throw invalid("kind", "unknown coupon kind");
    this.#coupons.set(coupon.code.toUpperCase(), { minimum: 0, validUntil: Infinity, ...coupon });
  }

  find(code, now) {
    const coupon = this.#coupons.get(code.trim().toUpperCase());
    if (!coupon) throw invalid("coupon", "is unknown");
    if (now > coupon.validUntil) throw invalid("coupon", "has expired");
    return coupon;
  }
}

function worth(offer, subtotal) {
  if (subtotal < offer.minimum) return 0;
  const cents = offer.kind === "percent" ? share(subtotal, offer.value) : offer.value;
  return Math.min(cents, subtotal);
}

/** The best single offer for this sum, or none. */
export function bestDiscount(subtotal, { coupon, tier }) {
  const offers = [];
  if (coupon) offers.push({ ...coupon, label: `Coupon ${coupon.code.toUpperCase()}` });
  if (tier?.discount > 0) {
    offers.push({ kind: "percent", value: tier.discount, minimum: 0, label: `Tier ${tier.name}` });
  }
  let best = { cents: 0, label: null };
  for (const offer of offers) {
    const cents = worth(offer, subtotal);
    if (cents > best.cents) best = { cents, label: offer.label };
  }
  return best;
}
