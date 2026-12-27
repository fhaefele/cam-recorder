// Whether an answer is still wanted.

/**
 * Of all requests for the same purpose, only the newest counts. Everybody who
 * waited for an answer looks at the signal before using it.
 */
export class Latest {
  constructor() {
    this.running = null;
  }

  /** The signal of what starts now. Nobody wants what was started before. */
  start() {
    this.end();
    this.running = new AbortController();
    return this.running.signal;
  }

  end() {
    this.running?.abort();
    this.running = null;
  }
}
