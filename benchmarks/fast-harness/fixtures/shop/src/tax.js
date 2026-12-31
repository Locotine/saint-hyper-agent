import { TAX_RATES } from "./config.js";
import { allocate, share, sum } from "./money.js";

/**
 * Tax by class. The discount is spread over the lines first, so that a reduced line does not
 * carry the discount of a standard one.
 */
export function taxOf(lines, discountCents, shippingCents, country) {
  const rates = TAX_RATES[country];
  const parts = allocate(
    discountCents,
    lines.map((line) => line.total),
  );
  const net = { standard: shippingCents, reduced: 0, none: 0 };
  lines.forEach((line, index) => {
    net[line.taxClass] += line.total - parts[index];
  });
  const byClass = Object.fromEntries(
    Object.entries(net).map(([taxClass, cents]) => [taxClass, share(cents, rates[taxClass])]),
  );
  return { byClass, total: sum(Object.values(byClass)) };
}
