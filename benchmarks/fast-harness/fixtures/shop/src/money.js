import { CURRENCY } from "./config.js";
import { invalid } from "./errors.js";

/** "12.5" or "12,50" to 1250. */
export function toCents(text) {
  const match = /^(\d+)(?:[.,](\d{1,2}))?$/.exec(String(text).trim());
  if (!match) throw invalid("amount", `"${text}" is not an amount`);
  return Number(match[1]) * 100 + Number((match[2] ?? "").padEnd(2, "0"));
}

export function format(cents) {
  const sign = cents < 0 ? "-" : "";
  const whole = Math.floor(Math.abs(cents) / 100);
  const rest = String(Math.abs(cents) % 100).padStart(2, "0");
  return `${sign}${whole}.${rest} ${CURRENCY.symbol}`;
}

/** A share in basis points, rounded half up. */
export function share(cents, basisPoints) {
  return Math.floor((cents * basisPoints + 5000) / 10000);
}

export const sum = (values) => values.reduce((total, value) => total + value, 0);

/**
 * Splits `total` in proportion to `weights` without losing a cent: the largest remainders get
 * the cents that rounding down left over.
 */
export function allocate(total, weights) {
  const all = sum(weights);
  if (all === 0) return weights.map(() => 0);
  const exact = weights.map((weight) => (total * weight) / all);
  const parts = exact.map(Math.floor);
  const order = exact
    .map((value, index) => ({ index, rest: value - parts[index] }))
    .sort((a, b) => b.rest - a.rest || a.index - b.index);
  const left = total - sum(parts);
  for (let at = 0; at < left; at += 1) parts[order[at].index] += 1;
  return parts;
}
