import { LIMITS, TAX_RATES } from "./config.js";
import { invalid } from "./errors.js";

export function requireText(field, value, max = 200) {
  if (typeof value !== "string" || value.trim() === "") throw invalid(field, "is missing");
  if (value.length > max) throw invalid(field, `is longer than ${max} characters`);
  return value.trim();
}

export function requireCount(field, value, max = LIMITS.quantityPerLine) {
  if (!Number.isInteger(value) || value < 1) throw invalid(field, "must be a whole number above 0");
  if (value > max) throw invalid(field, `must be at most ${max}`);
  return value;
}

export function requireCents(field, value) {
  if (!Number.isInteger(value) || value < 0) throw invalid(field, "must be whole cents");
  return value;
}

export function requireCountry(value) {
  if (!Object.hasOwn(TAX_RATES, value)) throw invalid("country", `we do not deliver to ${value}`);
  return value;
}

export function requireEmail(value) {
  const text = requireText("email", value);
  if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(text)) throw invalid("email", "is not an address");
  return text.toLowerCase();
}
