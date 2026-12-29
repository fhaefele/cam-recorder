// Which position is shown, and which one comes next.

import {release} from './api.js';
import {Latest} from './latest.js';

/** More requests at a time do not make playback faster. */
const MAX_LOADING = 3;

/**
 * Moves through a source: `{count, load(position, signal)}`. A frame has its
 * `position` and a `problem`, which is empty if nothing is wrong with it. All
 * positions that were asked for are drawn in this order, so that nothing older
 * follows something newer. While all requests are in use, only the newest wish
 * is kept. Starting and stopping playback and another look of the images end
 * everything that is on its way.
 */
export class Playhead {
  /**
   * `draw(frame, source)` puts a frame on the screen or throws and changes
   * nothing. `failed()` is called when a frame could not be shown.
   */
  constructor({draw, changed, failed}) {
    this.draw = draw;
    this.changed = changed;
    this.failed = failed;
    this.rate = 30;
    this.wishes = new Latest();
    this.close();
  }

  /** Forgets the source and everything that is on its way. */
  close() {
    cancelAnimationFrame(this.clock?.timer);
    this.source = null;
    this.shown = null;
    /** What is wrong with the frame that is shown. */
    this.problem = '';
    /** `{position, message, temporary, retry}` if the wanted position could not be shown. */
    this.failure = null;
    this.wanted = 0;
    this.look = 0;
    this.shownLook = null;
    this.clock = null;
    this.restart();
  }

  /**
   * Starts with a source. `frame` is a frame of it that is loaded already. If it
   * cannot be drawn, everything stays as it was.
   */
  open(source, frame = null) {
    if (frame) this.draw(frame, source);
    this.close();
    this.source = source;
    if (frame) {
      this.wanted = this.requested = frame.position;
      this.note(frame, this.look);
    } else {
      this.request();
    }
  }

  get isPlaying() {
    return this.clock !== null;
  }

  get isLoading() {
    return this.loading > 0;
  }

  /** Whether the images on the screen look as they should by now. */
  get isCurrent() {
    return this.shown !== null && this.shownLook === this.look;
  }

  seek(position, retry = 0) {
    if (!this.source) return;
    this.pause();
    this.wanted = this.clamp(position);
    // Asking for it once more is a new attempt.
    if (this.failure?.position === this.wanted) this.requested = null;
    this.request(retry);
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
    this.restart();
    this.request();
    this.changed();
  }

  /** Drop pending images. History waits until the page returns to reload. */
  stopAtShown({outdated = false} = {}) {
    cancelAnimationFrame(this.clock?.timer);
    this.clock = null;
    if (outdated) this.look += 1;
    this.restart();
    if (!this.failure) this.wanted = this.shown ?? this.wanted;
  }

  pause() {
    if (!this.isPlaying) return;
    this.stopAtShown();
    this.request();
    this.changed();
  }

  play() {
    if (!this.source || this.isPlaying || this.source.count < 2) return;
    const last = this.source.count - 1;
    let from = this.wanted + (this.failure ? 1 : 0);
    if (from > last || (from === last && this.shown === last)) from = 0;
    this.restart();
    this.failure = null;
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
    this.signal = this.wishes.start();
    this.loading = 0;
    this.drawn = Promise.resolve();
    // The cancelled request may have been the first at a larger size.
    if (this.isCurrent && this.source.needsDetail()) this.shownLook = null;
    this.requested = this.isCurrent ? this.shown : null;
    this.newest = null;
  }

  request(retry = 0) {
    if (this.requested === this.wanted || this.loading === MAX_LOADING) return;
    const {look, signal, wanted: position} = this;
    const request = this.newest = {position, look, signal, retry};
    this.requested = position;
    this.failure = null;
    this.loading += 1;
    const frame = this.source.load(position, signal);
    // Whoever comes first may have to wait, and that is no unhandled failure.
    frame.catch(() => {});
    this.drawn = this.drawn.then(() => this.finish(request, frame));
  }

  async finish(request, loading) {
    const {position, look, signal} = request;
    let frame = null;
    try {
      frame = await loading;
      await new Promise(requestAnimationFrame);
      signal.throwIfAborted();
      this.draw(frame, this.source);
      this.note(frame, look);
      this.loading -= 1;
      if (this.isPlaying && (frame.problem || position === this.source.count - 1)) this.pause();
    } catch (problem) {
      if (signal.aborted) return;
      this.loading -= 1;
      // Only the last wish of somebody who moves the handle matters.
      const isWanted = request === this.newest && position === this.wanted;
      if (this.isPlaying || isWanted) this.fail(request, problem);
    } finally {
      if (frame) release(frame);
    }
    if (!signal.aborted) this.request();
  }

  /** The images before it stay, but the next step starts from here. */
  fail({position, retry}, problem) {
    this.pause();
    // There are no images to go back to, and no later ones take their place.
    if (this.shown === null) this.restart();
    this.wanted = this.requested = position;
    this.failure = {position, message: problem.message, temporary: problem.temporary, retry};
    this.changed();
    this.failed();
  }

  /** The frame is on the screen. */
  note(frame, look) {
    this.shown = frame.position;
    this.problem = frame.problem;
    this.shownLook = look;
    this.changed();
  }
}
