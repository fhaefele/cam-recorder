// The images and the state of the recorder, for as long as the page is open.

import {decodeAll, unpack} from '/shared/packet.js';

/** Longer than the recorder waits before it answers without new images. */
const LONGEST_ANSWER_MS = 3000;
const PAUSE_MS = 200;
/** A new session can start at the same address. */
const PAUSE_AFTER_END_MS = 1000;

export class Connection {
  /**
   * `wish()` returns the fields that say what to show. `changed(state)` is called
   * when the state of the recorder changes, and `draw(images)` with new images.
   */
  constructor({wish, changed, draw}) {
    Object.assign(this, {wish, changed, draw});
    this.client = crypto.randomUUID();
    this.session = '';
    this.version = 0;
    this.seen = 0;
    /** When the last answer came, or `null`. */
    this.answered = null;
    /** Why the recorder does not answer with images, if it said so. */
    this.problem = null;
    this.isOver = false;
    this.dropped = 0;
  }

  async run() {
    let drawing = null;
    for (;;) {
      if (document.hidden) await seen();
      try {
        const update = await this.ask();
        // The next images are on their way while these are drawn, but no more.
        await drawing;
        // Images that cannot be decoded are not drawn, and the page says how old
        // the last ones are.
        drawing = this.show(update).catch(error => console.warn(error));
      } catch (error) {
        this.problem = error.fromRecorder ?? null;
        await pause(this.isOver ? PAUSE_AFTER_END_MS : PAUSE_MS);
        continue;
      }
      if (this.isOver) await pause(PAUSE_AFTER_END_MS);
    }
  }

  async ask() {
    const {client, session, seen, version} = this;
    const fields = new URLSearchParams({client, session, seen, version, ...this.wish()});
    const asked = performance.now();
    const response = await fetch(`/api/live?${fields}`, {signal: AbortSignal.timeout(LONGEST_ANSWER_MS)});
    if (!response.ok) {
      const {error} = await response.json();
      throw Object.assign(Error(error), {fromRecorder: error});
    }
    const {header, parts} = unpack(await response.arrayBuffer());
    if (session && header.session !== session) {
      // Nothing of the old session may stay, and the recorder can be a newer one.
      location.reload();
      await new Promise(() => {});
    }
    this.answered = performance.now();
    this.problem = null;
    this.session = header.session;
    this.dropped = header.dropped;
    // How long the answer was on its way is not known, only how long at most.
    const onItsWay = this.answered - asked - header.waited_ms;
    return {header, parts, made: this.answered - Math.max(0, onItsWay)};
  }

  async show({header, parts, made}) {
    if (header.state) {
      this.version = header.state.version;
      this.isOver = header.state.is_over;
      this.changed(header.state);
    }
    if (header.number === null) return;
    this.seen = header.number;
    const files = header.cameras.map(({part, region, step}) => (
      {part: parts[part], width: Math.ceil(region.width / step), height: Math.ceil(region.height / step)}));
    const bitmaps = await decodeAll(files, AbortSignal.timeout(LONGEST_ANSWER_MS));
    try {
      this.draw(header.cameras.map((camera, index) => (
        {...camera, taken: made - camera.age_ms, bitmap: bitmaps[index]})));
    } finally {
      for (const bitmap of bitmaps) bitmap.close();
    }
  }
}

const pause = time => new Promise(resolve => setTimeout(resolve, time));

const seen = () => new Promise(resolve =>
  document.addEventListener('visibilitychange', resolve, {once: true}));
