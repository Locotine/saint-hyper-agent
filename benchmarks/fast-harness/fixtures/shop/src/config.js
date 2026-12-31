export const CURRENCY = { code: "EUR", symbol: "€", decimals: 2 };

/** Basis points by country and tax class. */
export const TAX_RATES = {
  DE: { standard: 1900, reduced: 700, none: 0 },
  AT: { standard: 2000, reduced: 1000, none: 0 },
  FR: { standard: 2000, reduced: 550, none: 0 },
  CH: { standard: 810, reduced: 260, none: 0 },
};

export const SHIPPING_ZONES = {
  domestic: { countries: ["DE"], base: 390, perKilo: 60, freeFrom: 5000, days: 2 },
  neighbours: { countries: ["AT", "FR"], base: 790, perKilo: 120, freeFrom: 10000, days: 4 },
  abroad: { countries: ["CH"], base: 1490, perKilo: 250, freeFrom: null, days: 7 },
};

export const GATEWAY = { attempts: 4, firstWaitMs: 500 };

export const LOYALTY_TIERS = [
  { name: "basic", from: 0, discount: 0 },
  { name: "silver", from: 500, discount: 300 },
  { name: "gold", from: 2000, discount: 700 },
];

export const LIMITS = { linesPerOrder: 50, quantityPerLine: 99, noteLength: 280 };

export const RETURN_DAYS = 30;
