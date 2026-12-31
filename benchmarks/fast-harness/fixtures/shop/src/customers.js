import { LOYALTY_TIERS } from "./config.js";
import { conflict } from "./errors.js";
import { Table } from "./store.js";
import { requireCountry, requireEmail, requireText } from "./validation.js";

export class Customers {
  #customers = new Table("customer");

  register({ name, email, country }) {
    const address = requireEmail(email);
    if (this.#customers.where((entry) => entry.email === address).length > 0) {
      throw conflict("This address is registered already.", { email: address });
    }
    return this.#customers.insert({
      name: requireText("name", name),
      email: address,
      country: requireCountry(country),
      pointsEarned: 0,
      pointsSpent: 0,
    });
  }

  get(id) {
    return this.#customers.get(id);
  }

  addPoints(id, points) {
    const customer = this.#customers.get(id);
    return this.#customers.update({
      ...customer,
      pointsEarned: Math.max(0, customer.pointsEarned + points),
    });
  }

  spendPoints(id, points) {
    const customer = this.#customers.get(id);
    if (customer.pointsEarned - customer.pointsSpent < points) {
      throw conflict("Not enough points.", { id });
    }
    return this.#customers.update({ ...customer, pointsSpent: customer.pointsSpent + points });
  }

  tier(id) {
    const { pointsEarned } = this.#customers.get(id);
    return LOYALTY_TIERS.findLast((tier) => pointsEarned >= tier.from);
  }

  all() {
    return this.#customers.all();
  }
}
