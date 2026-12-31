import { SHIPPING_ZONES } from "./config.js";
import { invalid } from "./errors.js";

export function zoneOf(country) {
  const found = Object.entries(SHIPPING_ZONES).find(([, zone]) => zone.countries.includes(country));
  if (!found) throw invalid("country", `no shipping zone for ${country}`);
  return { name: found[0], ...found[1] };
}

export function shippingPrice({ country, grams, discountedSum, express = false }) {
  const zone = zoneOf(country);
  const normal = zone.base + Math.ceil(grams / 1000) * zone.perKilo;
  const free = zone.freeFrom !== null && discountedSum >= zone.freeFrom;
  if (express) return free ? normal : normal * 2;
  return free ? 0 : normal;
}

export function deliveryDays(country, express = false) {
  const { days } = zoneOf(country);
  return express ? Math.max(1, Math.ceil(days / 2)) : days;
}
