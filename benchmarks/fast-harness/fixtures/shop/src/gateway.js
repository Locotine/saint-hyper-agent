import { GATEWAY } from "./config.js";
import { ShopError } from "./errors.js";

export class NetworkError extends Error {}

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Charges through `send`, which resolves to `{ approved, reference }` or throws. */
export class Gateway {
  #send;
  #options;

  constructor(send, options = {}) {
    this.#send = send;
    this.#options = { ...GATEWAY, ...options };
  }

  async charge(request) {
    const { attempts, firstWaitMs } = this.#options;
    for (let attempt = 1; ; attempt += 1) {
      try {
        const answer = await this.#send(request);
        if (!answer.approved) throw new ShopError("declined", "The card was declined.");
        return { reference: answer.reference, attempts: attempt };
      } catch (error) {
        if (!(error instanceof NetworkError)) throw error;
        if (attempt >= attempts) {
          throw new ShopError("unavailable", "The payment service does not answer.", { attempts });
        }
        await wait(firstWaitMs * 2 ** (attempt - 1));
      }
    }
  }
}
