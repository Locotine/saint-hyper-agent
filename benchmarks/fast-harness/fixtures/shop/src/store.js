import { conflict, notFound } from "./errors.js";

/** A table in memory. Rows are copied in and out, so nobody changes one by accident. */
export class Table {
  #rows = new Map();
  #kind;
  #next = 1;

  constructor(kind) {
    this.#kind = kind;
  }

  insert(row) {
    const id = row.id ?? `${this.#kind}-${this.#next++}`;
    if (this.#rows.has(id)) throw conflict(`${this.#kind} ${id} exists already.`, { id });
    this.#rows.set(id, structuredClone({ ...row, id, version: 1 }));
    return this.get(id);
  }

  get(id) {
    const row = this.#rows.get(id);
    if (!row) throw notFound(this.#kind, id);
    return structuredClone(row);
  }

  has(id) {
    return this.#rows.has(id);
  }

  /** Fails when somebody else changed the row since `row` was read. */
  update(row) {
    const current = this.#rows.get(row.id);
    if (!current) throw notFound(this.#kind, row.id);
    if (current.version !== row.version) {
      throw conflict(`${this.#kind} ${row.id} was changed meanwhile.`, { id: row.id });
    }
    this.#rows.set(row.id, structuredClone({ ...row, version: row.version + 1 }));
    return this.get(row.id);
  }

  where(test) {
    return [...this.#rows.values()].filter(test).map((row) => structuredClone(row));
  }

  all() {
    return this.where(() => true);
  }
}
