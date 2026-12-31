/** An error the caller can show to a customer. `code` is stable, the message is not. */
export class ShopError extends Error {
  constructor(code, message, details = {}) {
    super(message);
    this.name = "ShopError";
    this.code = code;
    this.details = details;
  }
}

export const notFound = (kind, id) =>
  new ShopError("not_found", `There is no ${kind} ${id}.`, { kind, id });

export const invalid = (field, message) =>
  new ShopError("invalid", `${field}: ${message}`, { field });

export const conflict = (message, details) => new ShopError("conflict", message, details);
