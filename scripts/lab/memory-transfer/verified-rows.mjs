// The instance belongs to one connection and is cleared when it closes.
export class VerifiedRows {
  #capacity;
  #rows = new Map();

  constructor(capacity) {
    if (!Number.isSafeInteger(capacity) || capacity < 0 || capacity > 512) {
      throw new Error("MT01 fragment cache limit");
    }
    this.#capacity = capacity;
  }

  get(id) {
    const row = this.#rows.get(id);
    if (row !== undefined) {
      this.#rows.delete(id);
      this.#rows.set(id, row);
    }
    return row;
  }

  put(id, row) {
    if (this.#capacity === 0) return;
    if (!/^[a-f0-9]{64}$/.test(id) || !Buffer.isBuffer(row.data) ||
        row.data.length !== 3072 || !/^[a-f0-9]{16}$/.test(row.run) ||
        !Number.isSafeInteger(row.sequence) || row.sequence < 0 || row.sequence >= 65536) {
      throw new Error("unverified MT01 row");
    }
    this.#rows.delete(id);
    this.#rows.set(id, row);
    if (this.#rows.size > this.#capacity) this.#rows.delete(this.#rows.keys().next().value);
  }

  clear() { this.#rows.clear(); }
}
