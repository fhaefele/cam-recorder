// Which position is shown, and which one comes next.

import {release} from './api.js';

/** More requests at a time do not make playback faster. */
const MAX_LOADING = 3;

/**
 * Moves through a source: `{count, load(position, signal)}`. A frame has its
 * `position` and a `problem`, which is empty if nothing is wrong with it. All
 * positions that were asked for are drawn in this order, so that nothing older
 * follows something newer. While all requests are in use, only the newest wish
 * is kept.
 */
export class Playhead {
  /**
   * `draw(frame)` puts a frame on the screen, and `failed()` is called when one
   * could not be loaded.
   */
  constructor({draw, changed, failed}) {
    this.draw = draw;
    this.changed = changed;
    this.failed = failed;
    this.rate = 30;
    this.close();
  }

  /** Forgets the source and everything that is on its way. */
  close() {
    cancelAnimationFrame(this.clock?.timer);
    this.stop?.abort();
    this.stop = new AbortController();
    this.source = null;
    this.shown = null;
    /** What is wrong with the frame that is shown. */
    this.problem = '';
    /** `{position, message}` if the wanted position could not be loaded. */
    this.failure = null;
    this.wanted = 0;
    this.requested = null;
    this.look = 0;
    this.shownLook = null;
    this.clock = null;
    this.loading = 0;
    this.drawn = Promise.resolve();
  }

  /** Starts with a source. `frame` is a frame of it that is loaded already. */
  open(source, {position = 0, frame = null} = {}) {
    this.close();
    this.source = source;
    this.wanted = this.clamp(position);
    if (frame) {
      this.wanted = this.requested = frame.position;
      this.commit(frame, this.look);
    } else {
      this.request();
    }
  }

  get isPlaying() {
    return this.clock !== null;
  }

  seek(position) {
    if (!this.source) return;
    this.pause();
    this.wanted = this.clamp(position);
    this.request();
  }

  /** From a position that could not be loaded, the steps go on. */
  step(count) {
    this.pause();
    this.seek(this.wanted + count);
  }

  /** Loads the position again, because it has to look different. */
  refresh() {
    if (!this.source) return;
    this.look += 1;
    if (this.failure && this.shown !== null) this.wanted = this.shown;
    this.requested = null;
    this.request();
  }

  pause() {
    if (!this.isPlaying) return;
    cancelAnimationFrame(this.clock.timer);
    this.clock = null;
    // What is still on its way was only meant for playback.
    this.restart();
    this.wanted = this.shown ?? this.wanted;
    this.requested = this.shownLook === this.look ? this.shown : null;
    this.request();
    this.changed();
  }

  play() {
    if (!this.source || this.isPlaying || this.source.count < 2) return;
    const last = this.source.count - 1;
    let from = this.wanted + (this.failure ? 1 : 0);
    if (from > last || (from === last && this.shown === last)) from = 0;
    this.clock = {from, since: performance.now(), timer: null};
    this.wanted = from;
    this.request();
    this.changed();
    this.tick();
  }

  setRate(rate) {
    this.rate = rate;
    if (this.isPlaying) Object.assign(this.clock, {from: this.wanted, since: performance.now()});
  }

  /** Playback follows the time and skips what the browser is too slow for. */
  tick() {
    this.clock.timer = requestAnimationFrame(now => {
      const {from, since} = this.clock;
      this.wanted = this.clamp(from + Math.floor(Math.max(0, now - since) * this.rate / 1000));
      this.request();
      this.tick();
    });
  }

  clamp(position) {
    return Math.max(0, Math.min(this.source.count - 1, position));
  }

  /** Drops what is on its way, but not the source. */
  restart() {
    this.stop.abort();
    this.stop = new AbortController();
    this.loading = 0;
    this.drawn = Promise.resolve();
  }

  request() {
    if (this.requested === this.wanted || this.loading === MAX_LOADING) return;
    const {look, stop: {signal}} = this;
    const position = this.requested = this.wanted;
    this.failure = null;
    this.loading += 1;
    const frame = this.source.load(position, signal);
    // Whoever comes first may have to wait, and that is no unhandled failure.
    frame.catch(() => {});
    this.drawn = this.drawn.then(() => this.finish({position, look, signal}, frame));
  }

  async finish({position, look, signal}, loading) {
    let frame = null;
    try {
      frame = await loading;
      await new Promise(requestAnimationFrame);
      signal.throwIfAborted();
      this.commit(frame, look);
      this.loading -= 1;
      if (this.isPlaying && (frame.problem || position === this.source.count - 1)) this.pause();
    } catch (problem) {
      if (signal.aborted) return;
      this.loading -= 1;
      if (this.isPlaying || this.wanted === position) this.fail(position, problem);
    } finally {
      if (frame) release(frame);
    }
    if (!signal.aborted) this.request();
  }

  /** The images before it stay, but the next step starts from here. */
  fail(position, problem) {
    this.pause();
    this.wanted = this.requested = position;
    this.failure = {position, message: problem.message};
    this.changed();
    this.failed();
  }

  commit(frame, look) {
    this.draw(frame);
    this.shown = frame.position;
    this.problem = frame.problem;
    this.shownLook = look;
    this.changed();
  }
}
