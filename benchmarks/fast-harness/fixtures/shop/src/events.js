/** Calls listeners in the order they were added. A failing listener does not stop the others. */
export class Events {
  #listeners = new Map();
  #failures = [];

  on(name, listener) {
    const list = this.#listeners.get(name) ?? [];
    list.push(listener);
    this.#listeners.set(name, list);
    return () => {
      this.#listeners.set(
        name,
        this.#listeners.get(name).filter((entry) => entry !== listener),
      );
    };
  }

  emit(name, payload) {
    for (const listener of this.#listeners.get(name) ?? []) {
      try {
        listener(payload);
      } catch (error) {
        this.#failures.push({ name, error });
      }
    }
  }

  get failures() {
    return [...this.#failures];
  }
}
