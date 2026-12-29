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
    // A tab in the background asks for nothing, and that is no silence. But a
    // connection that was lost before stays lost.
    let left = null;
    document.addEventListener('visibilitychange', () => {
      const now = performance.now();
      if (document.hidden) left = now;
      else if (left !== null && this.answered !== null) this.answered += now - Math.max(left, this.answered);
    });
  }

  /** When there was the last sign of the recorder, or `null` before the first. */
  get heard() {
    // Before the first answer it can be any program.
    return this.answered === null ? null : Math.max(this.answered, this.arriving ?? 0);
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
          if (!this.isDrawing) drawing = this.show(answer);
        }
      } catch (error) {
        this.problem = error.fromRecorder ?? null;
        await pause(this.isOver ? PAUSE_AFTER_END_MS : PAUSE_MS);
        continue;
      }
      if (this.isOver) await pause(PAUSE_AFTER_END_MS);
      else if (this.imageProblem !== null) await pause(PAUSE_MS);
    }
  }

  async ask() {
    const {client, session, generation, seen, version} = this;
    // A hold identifies this particular press, even if the same camera is
    // selected again by the time decoding finishes. Only send its name.
    const {hold, ...wish} = this.wish();
    if (hold) wish.compare = hold.camera;
    const fields = new URLSearchParams({client, session, generation, seen, version, ...wish});
    const asked = performance.now();
    const {header, parts} = unpack(await this.receive(`/api/live?${fields}`));
    if (typeof header.session !== 'string' || !isTime(header.waited_ms)) throw Error('the answer is incomplete');
    if (session && header.session !== session) {
      // Nothing of the old session may stay, and the recorder can be a newer one.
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
    // How long the answer was on its way is not known, only how long at most.
    const onItsWay = this.answered - asked - header.waited_ms;
    return {header, parts, wish, hold, made: this.answered - Math.max(0, onItsWay)};
  }

  /** The whole answer. Ends if nothing comes any more, or no end. */
  async receive(url) {
    const end = new AbortController();
    const limit = setTimeout(() => end.abort(), LONGEST_ANSWER_MS);
    let silence = null;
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
      let length = 0;
      const reader = response.body.getReader();
      for (;;) {
        const {done, value} = await reader.read();
        if (done) return await new Blob(chunks).arrayBuffer();
        chunks.push(value);
        length += value.length;
        if (length > LARGEST_ANSWER) throw Error('the answer has no end');
        hear();
        // On a slow connection one answer can take a while. After a loss, only a
        // whole answer tells whether it is still the same session.
        const now = performance.now();
        if (now - this.heard <= LOST_MS) this.arriving = now;
      }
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
    this.generation = state.generation;
    this.changed(state, made);
    this.cameras = state.cameras;
    this.focus = state.focus;
    this.isOver = state.is_over;
    this.version = state.version;
  }

  /** Draws the images of an answer, all or none. */
  async show({header, parts, wish, hold, made}) {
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
      if (this.isStuck || header.generation !== this.generation
          || header.viewport?.revision !== this.viewportRevision) return;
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
      if (header.generation === this.generation && header.viewport?.revision === this.viewportRevision) {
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
