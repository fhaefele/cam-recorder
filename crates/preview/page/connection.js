// The images and the state of the recorder, for as long as the page is open.

import {byName, decodeAll, unpack} from '/shared/packet.js';

/** After this silence, the connection counts as lost. */
export const LOST_MS = 1800;
/** Longer than the recorder waits before it answers without new images. */
const LONGEST_SILENCE_MS = 3000;
/** Images that take longer to arrive are of no use. */
const LONGEST_ANSWER_MS = 10_000;
/** More than all images of one answer can have. */
const LARGEST_ANSWER = 150 * 2 ** 20;
/** Matches the gateway's per-packet limit. Larger grids use HTTPS. */
const MAX_STREAM_PACKET = 4 * 2 ** 20;
const LONGEST_DRAWING_MS = 3000;
/** How long new images wait for the ones before. Then they are left out. */
const LONGEST_TURN_MS = 500;
const PAUSE_MS = 200;
/** A new session can start at the same address. */
const PAUSE_AFTER_END_MS = 1000;

export class Connection {
  /**
   * `wish()` returns the fields that say what to show. `changed(state, made)` gives
   * the state and a conservative time for its readings.
   * `draw(images, displayVersion, captureRateHz, viewport, hold)` gives new images,
   * the version of their display settings and the source rate of their group.
   */
  constructor({wish, changed, draw}) {
    Object.assign(this, {wish, changed, draw});
    this.client = crypto.randomUUID();
    this.remote = location.protocol === 'https:'
      && ['viewer', 'operator'].includes(document.documentElement.dataset.remote);
    this.stream = null;
    this.largeGrid = null;
    this.retry = 0;
    this.quality = new Quality();
    this.session = '';
    this.generation = '0';
    this.version = 0;
    this.seen = 0;
    this.cameras = [];
    /** When the last answer was complete, or `null` before the first one. */
    this.answered = null;
    /** When something came of the answer that is on its way, or `null`. */
    this.arriving = null;
    /** Why the recorder does not answer with images, if it said so. */
    this.problem = null;
    /** Why the newest images are not shown, or `null`. */
    this.imageProblem = null;
    this.isDrawing = false;
    this.isStuck = false;
    this.isOver = false;
    this.imagesPaused = false;
    this.imageTurn = 0;
    // A tab in the background asks for nothing, and that is no silence. But a
    // connection that was lost before stays lost.
    let left = null;
    document.addEventListener('visibilitychange', () => {
      const now = performance.now();
      if (document.hidden) {
        left = now;
        this.disconnect();
        this.quality.reset();
      } else if (left !== null && this.answered !== null) this.answered += now - Math.max(left, this.answered);
    });
  }

  /** When there was the last sign of the recorder, or `null` before the first. */
  get heard() {
    // Before the first answer it can be any program.
    return this.answered === null ? null : Math.max(this.answered, this.arriving ?? 0);
  }

  // Keep the poll in flight for status and the final outcome. Retire its
  // images and any unfinished decode, even if the user resumes immediately.
  pauseImages(paused) {
    this.imagesPaused = paused;
    this.imageTurn++;
    if (!this.isStuck) this.imageProblem = null;
  }

  async run() {
    let drawing = null;
    for (;;) {
      if (document.hidden) await change();
      try {
        const answer = await this.ask();
        this.viewportRevision = answer.header.viewport?.revision;
        if (answer.header.state) this.take(answer.header.state, answer.made);
        if (answer.header.number !== null && !this.isStuck) {
          // The next images are on their way while these are drawn, but no more.
          // A drawing that is stuck holds up neither the state nor the requests.
          await Promise.race([drawing, pause(LONGEST_TURN_MS)]);
          if (!this.isDrawing && !this.imagesPaused && answer.imageTurn === this.imageTurn) {
            drawing = this.show(answer);
          }
        }
      } catch (error) {
        if (this.stream) this.retry = performance.now() + 10_000;
        this.disconnect();
        this.problem = error.fromRecorder ?? null;
        await pause(this.isOver ? PAUSE_AFTER_END_MS : PAUSE_MS);
        continue;
      }
      if (this.isOver) await pause(PAUSE_AFTER_END_MS);
      else if (!this.imagesPaused && this.imageProblem !== null) await pause(PAUSE_MS);
    }
  }

  disconnect() {
    this.stream?.close();
    this.stream = null;
  }

  // A change that needs other images must not consume any answers already
  // on the way. Use ordinary requests for individual controls and native pixels.
  grid({hold, crop, histogram, independent, quality}, generation = this.generation) {
    if (!this.remote || hold || crop || histogram || this.native || this.focus?.camera
        || this.isOver || this.isStuck || this.imageProblem || document.hidden) return null;
    return [this.client, this.session, generation, independent, quality].join(':');
  }

  async ask() {
    const {client, session, generation, seen, version, imageTurn} = this;
    // A hold identifies this particular press, even if the same camera is
    // selected again by the time decoding finishes. Only send its name.
    const request = this.imagesPaused ? {status_only: 1} : this.wish();
    const {hold, quality, ...wish} = request;
    if (hold) wish.compare = hold.camera;
    const grid = this.imagesPaused ? null : this.grid(request);
    // Slow sources don't need queued packets. Avoid charging their long
    // pauses to the browser or buffering several seconds of older groups.
    const slow = this.targetRate < 10 || this.captureRate < 10;
    if (grid && quality === 'auto') {
      // Even after a retry or a hidden tab, establish the session at
      // original quality before accepting any reduced images.
      // Slow cameras keep full detail unless an image itself timed out.
      if (!session || (slow && performance.now() >= this.quality.retry)) this.quality.reset(1);
      wish.quality = this.quality.factor;
    } else {
      // Original and inspection requests carry no factor. Start small
      // when the next request returns to Auto.
      this.quality.reset(session ? 4 : 1);
    }
    const fields = new URLSearchParams({client, session, generation, seen, version, ...wish});
    let asked = performance.now();
    let data, factor = wish.quality;
    const key = session && !slow && grid !== this.largeGrid && grid;
    if (this.stream && this.stream.key !== key) {
      this.disconnect();
      // The previous loopback request can still own the page until it finishes.
      this.retry = asked + 500;
    }
    if (key && asked >= this.retry && typeof WebSocket === 'function') {
      try {
        this.stream ??= new Stream(key, fields, factor);
        ({data, asked, factor} = await this.stream.next(factor));
      } catch {
        // Retry over HTTPS, using only the last state the browser accepted.
        this.disconnect();
        this.retry = performance.now() + 10_000;
        this.quality.restartMeasurement();
        throw Error('the live stream ended');
      }
      if (grid !== this.grid(this.wish())) {
        this.disconnect();
        throw Error('the view changed');
      }
    } else {
      data = await this.receive(`/api/live?${fields}`, wish.quality && grid);
    }
    const {header, parts} = unpack(data);
    if (typeof header.session !== 'string' || !isTime(header.waited_ms)) throw Error('the answer is incomplete');
    if (session && header.session !== session) {
      // Nothing of the old session may stay, and the recorder can be a newer one.
      this.disconnect();
      this.generation = null;
      location.reload();
      await new Promise(() => {});
    }
    // A generation is a decimal string. Never roll back, even for an answer
    // that carries a complete set of old descriptions.
    const next = header.generation;
    if (typeof next !== 'string' || !/^[1-9]\d{0,19}$/.test(next) || BigInt(next) < BigInt(generation)
        || (header.state ? header.state.generation !== next : next !== generation)) {
      throw Error('the camera configuration is missing or out of date');
    }
    this.session = header.session;
    this.answered = performance.now();
    this.problem = null;
    this.native = header.viewport?.mode === 'native';
    // Wait for a smaller group from the same grid. A status packet or a
    // different view says nothing about whether this one fits the stream.
    if (!this.stream && grid && Number.isSafeInteger(header.number)) {
      const shown = this.grid(request, next);
      if (shown && data.byteLength > MAX_STREAM_PACKET) this.largeGrid = shown;
      else if (shown === this.largeGrid) this.largeGrid = null;
    }
    if (next !== generation) {
      this.captureRate = undefined;
      this.quality.reset();
    }
    if (Number.isFinite(header.capture_rate_hz)) this.captureRate = header.capture_rate_hz;
    if (factor && !slow) {
      // A status-only reply breaks the interval between consecutive images.
      if (header.number === null) this.quality.restartMeasurement();
      else if (factor === this.quality.factor) {
        this.quality.observe(this.answered, header.waited_ms, this.targetRate, this.captureRate);
      }
    }
    // Each loopback request starts after the preceding packet was made.
    // Use only that lower bound, never its arrival time, so that previous
    // recorder waits don't count as time in transit for the next image.
    const earliest = Math.max(asked, this.stream?.made ?? asked);
    const made = Math.min(this.answered, earliest + header.waited_ms);
    if (this.stream) this.stream.made = made;
    // A reduced HTTPS image can also arrive after leaving Auto. The first
    // request uses the original size and establishes the grid's identity.
    const checkGrid = this.stream || (wish.quality && session);
    return {header, parts, wish, hold, made, imageTurn, grid: checkGrid ? grid : null};
  }

  /** The whole answer. Ends if nothing comes any more, or no end. */
  async receive(url, adaptiveGrid) {
    const end = new AbortController();
    const limit = setTimeout(() => end.abort(), LONGEST_ANSWER_MS);
    let silence = null;
    const prefix = adaptiveGrid && new Uint8Array(4);
    let length = 0;
    const hear = () => {
      clearTimeout(silence);
      silence = setTimeout(() => end.abort(), LONGEST_SILENCE_MS);
    };
    try {
      hear();
      const response = await fetch(url, {signal: end.signal});
      if (!response.ok) {
        const {error} = await response.json();
        throw Object.assign(Error(error), {fromRecorder: error});
      }
      const chunks = [];
      const reader = response.body.getReader();
      for (;;) {
        const {done, value} = await reader.read();
        if (done) return await new Blob(chunks).arrayBuffer();
        chunks.push(value);
        if (prefix && length < 4) prefix.set(value.subarray(0, 4 - length), length);
        length += value.length;
        if (length > LARGEST_ANSWER) throw Error('the answer has no end');
        hear();
        // On a slow connection one answer can take a while. After a loss, only a
        // whole answer tells whether it is still the same session.
        const now = performance.now();
        if (now - this.heard <= LOST_MS) this.arriving = now;
      }
    } catch (error) {
      // Reduce only after our timeout interrupted actual image bytes.
      // An offline page or a partial status header says nothing about size.
      this.quality.restartMeasurement();
      if (prefix && end.signal.aborted && navigator.onLine
          && length > 4 + new DataView(prefix.buffer).getUint32(0)
          && adaptiveGrid === this.grid(this.wish())) this.quality.reduce();
      throw error;
    } finally {
      end.abort();
      // An answer that breaks off or makes no sense was no sign of the recorder.
      this.arriving = null;
      clearTimeout(limit);
      clearTimeout(silence);
    }
  }

  take(state, made) {
    if (!Number.isSafeInteger(state.version)) throw Error('the state has no version');
    if (state.generation !== this.generation) {
      this.seen = 0;
      // A stalled decoder still blocks images from the new cameras.
      if (!this.isStuck) this.imageProblem = null;
    }
    this.targetRate = Math.min(state.target_rate_hz, state.frame_rate_hz);
    this.generation = state.generation;
    this.changed(state, made);
    this.cameras = state.cameras;
    this.focus = state.focus;
    this.isOver = state.is_over;
    this.version = state.version;
  }

  /** Draws the images of an answer, all or none. */
  async show({header, parts, wish, hold, grid, made, imageTurn}) {
    this.isDrawing = true;
    // createImageBitmap cannot be cancelled. Stop waiting for the group, but
    // don't start another until the decoder has actually freed this one.
    const timeout = setTimeout(() => {
      this.isStuck = true;
      this.imageProblem = 'the browser does not decode the images';
    }, LONGEST_DRAWING_MS);
    let bitmaps = [];
    try {
      const {number, cameras} = header;
      this.check(header, wish);
      this.seen = number;
      const files = cameras.map(({image, region, step}) => (
        {part: parts[image], width: Math.ceil(region.width / step), height: Math.ceil(region.height / step)}));
      const measured = cameras.find(camera => camera.name === this.focus?.camera
        && camera.focus?.revision === this.focus.revision);
      const focus = measured?.focus;
      if (focus?.loupe != null) {
        const part = parts[focus.loupe];
        if (focus.loupe !== cameras.length || cameras.some(camera => camera.image === focus.loupe)
            || part?.[0] !== 0x89 || !matchesArea(focus.region, this.focus.region)) {
          throw Error('the loupe does not match the focus area');
        }
        files.push({part, width: focus.region.width, height: focus.region.height});
      }
      bitmaps = await decodeAll(files);
      // A newer selection or camera generation can arrive during decoding.
      if (this.isStuck || imageTurn !== this.imageTurn || header.generation !== this.generation
          || header.viewport?.revision !== this.viewportRevision
          || (grid && grid !== this.grid(this.wish()))) return;
      // Like the camera bitmaps, the loupe is valid only during draw().
      const reading = focus && focus.revision === this.focus?.revision
        ? {...focus, loupe: bitmaps[cameras.length] ?? null} : null;
      const images = cameras.map((camera, index) => ({
        ...camera, taken: made - camera.age_ms, bitmap: bitmaps[index],
        focus: camera === measured ? reading : null,
      }));
      this.draw(images, header.display_version, header.capture_rate_hz, header.viewport, hold);
      this.imageProblem = null;
    } catch (error) {
      if (imageTurn === this.imageTurn && header.generation === this.generation
          && header.viewport?.revision === this.viewportRevision) {
        this.imageProblem = error.message;
      }
    } finally {
      clearTimeout(timeout);
      for (const bitmap of bitmaps) bitmap.close();
      this.isDrawing = this.isStuck = false;
    }
  }

  /** Fails unless the images are new, and exactly what was asked for. */
  check({number, display_version: version, cameras, viewport}, {crop, compare}) {
    if (!Number.isSafeInteger(number) || number <= this.seen) throw Error('the answer has old images');
    if (!Number.isSafeInteger(version)) throw Error('the display settings of the images are unknown');
    const answered = byName(cameras, this.cameras);
    if (viewport) {
      // Shared crops are chosen by the recorder. Another viewer may have
      // changed the selection since this request left the browser.
      const {camera, region} = viewport;
      crop = viewport.mode === 'native'
        ? `${camera}:${[region.x, region.y, region.width, region.height]}` : null;
    }
    for (const {name, width, height} of this.cameras) {
      const image = answered.get(name);
      if (!image) continue;
      if (image.compared && name !== compare) throw Error('unexpected peaking comparison');
      if (!isTime(image.age_ms)) throw Error('the age of an image is unknown');
      const {x, y, width: columns, height: rows} = image.region;
      const isWhole = x === 0 && y === 0 && columns === width && rows === height;
      const isWanted = crop?.startsWith(`${name}:`)
        ? crop === `${name}:${[x, y, columns, rows]}` && image.step === 1
        : isWhole && Number.isSafeInteger(image.step) && image.step > 0;
      if (!isWanted) throw Error('the answer has another part of an image');
    }
  }
}

// Only remote Auto overviews are reduced. Start with a small copy, then
// try one step more detail at a time while delivery keeps up.
class Quality {
  constructor() {
    this.intervals = [];
    // The first request establishes the session and generation.
    this.reset(1);
  }

  reset(factor = 4) {
    this.factor = factor;
    this.restartMeasurement();
    this.retry = 0;
  }

  restartMeasurement() {
    this.last = null;
    this.intervals.length = 0;
    this.slowWindows = 0;
  }

  reduce() {
    this.reset(Math.min(8, this.factor * 2));
    // A failed upgrade can cost several large packets already in flight.
    this.retry = performance.now() + 20_000;
  }

  observe(now, waited, target, capture) {
    const previous = this.last;
    this.last = now;
    if (previous === null) return;
    // A stream can wait for the next image while the last one travels.
    // Discount only recorder waits beyond a normal preview interval.
    const period = 1000 / Math.min(target || 30, capture || 30, 30);
    const interval = Math.max(0, now - previous - Math.max(0, waited - period));
    const times = this.intervals;
    times.push(interval);
    // React quickly to a collapse in bandwidth, but ignore one stall.
    if (interval > 3 * period && times.at(-2) > 3 * period) return this.reduce();
    if (times.length < 6) return;
    // Leave out one stall and one catch-up packet.
    const total = times.reduce((sum, time) => sum + time, 0);
    const average = (total - Math.max(...times) - Math.min(...times)) / 4;
    times.length = 0;
    // A link just short of the target can keep several full grids in flight.
    // Require three consecutive slow windows before trading detail for rate.
    const keepingUp = period * 1.15;
    this.slowWindows = this.factor < 4 && average > keepingUp ? this.slowWindows + 1 : 0;
    // Keep a useful overview at around 20 fps before resorting to 1/8.
    if (this.slowWindows >= 3 || average > period * (this.factor >= 4 ? 2.4 : 1.4)) this.reduce();
    else if (this.factor > 1 && average < keepingUp && interval < period * 1.4 && now >= this.retry) {
      this.reset(this.factor / 2);
    }
  }
}

// The initial query pays for three packets. Each subsequent acknowledgement
// pays for one more. Keep the corresponding request times in order so that
// time spent in flight or waiting for the decoder counts toward image age.
class Stream {
  constructor(key, fields, factor) {
    this.key = key;
    this.ready = [];
    // Credit also identifies which resolution a queued answer used.
    this.sent = Array(3).fill({asked: performance.now(), factor});
    this.consumed = 0;
    const socket = this.socket = new WebSocket(`wss://${location.host}/api/stream`);
    socket.binaryType = 'arraybuffer';
    socket.onopen = () => socket.send(fields.toString());
    socket.onclose = socket.onerror = () => this.close();
    socket.onmessage = ({data}) => {
      if (this.closed || !(data instanceof ArrayBuffer) || data.byteLength > MAX_STREAM_PACKET || !this.sent.length) {
        this.close();
        return;
      }
      this.ready.push({data, ...this.sent.shift()});
      this.wake?.();
    };
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.ready.length = 0;
    this.socket.close();
    this.wake?.();
  }

  async next(factor) {
    if (!this.closed && this.consumed) {
      this.sent.push({asked: performance.now(), factor});
      // Auto adjusts the next available group. Switching out of Auto
      // changes the grid key and never sends an update on this socket.
      const change = factor !== this.factor ? `:${factor}` : '';
      this.socket.send(`${this.consumed}${change}`);
    }
    this.factor = factor;
    if (!this.closed && !this.ready.length) {
      const timeout = setTimeout(() => this.close(), LONGEST_SILENCE_MS);
      await new Promise(resolve => { this.wake = resolve; });
      clearTimeout(timeout);
      this.wake = null;
    }
    if (this.closed) throw Error('stream closed');
    this.consumed += 1;
    return this.ready.shift();
  }
}

// Both rectangles are in the stored orientation, before the page turns them.
function matchesArea(area, selected) {
  if (!area || !selected) return false;
  const width = Math.min(512, selected.width);
  const height = Math.min(512, selected.height);
  return area.width === width && area.height === height
    && area.x === selected.x + Math.floor((selected.width - width) / 2)
    && area.y === selected.y + Math.floor((selected.height - height) / 2);
}

const isTime = value => Number.isFinite(value) && value >= 0;

const pause = time => new Promise(resolve => setTimeout(resolve, time));

const change = () => new Promise(resolve =>
  document.addEventListener('visibilitychange', resolve, {once: true}));
