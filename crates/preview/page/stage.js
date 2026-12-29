// The live images. An image that is not live says so.

import {Card, Stage, valuesLine} from '/shared/stage.js';

/** An older image is not live any more. */
const STALE_MS = 1000;
/** The recorder measures about once per second. Allow for one missed update. */
const TIMING_LIFETIME_MS = 2000;
/** Before that no rate is shown. */
const LEAST_SPAN_MS = 250;
/** After that, the page says that the native pixels are not there yet. */
const LONGEST_CHANGE_MS = 500;
/** The recorder limits the area, whatever the shape of the screen. */
const MAX_PART_PIXELS = 3840 * 2160;
/** Parts start and end on such a line, so that a small movement changes nothing. */
const PART_STEP = 16;
const MIN_SCALE = 0.125;
const MAX_SCALE = 16;
const ZOOM_STEP = 1.25;
const $ = id => document.getElementById(id);

export class LiveStage extends Stage {
  constructor(element, changed) {
    super(element, LiveCard, () => {
      changed();
      this.shared?.changed();
    });
    $('zoom-in').addEventListener('click', () => this.zoom(ZOOM_STEP));
    $('zoom-out').addEventListener('click', () => this.zoom(1 / ZOOM_STEP));
    window.addEventListener('keydown', event => {
      if (event.altKey || event.ctrlKey || event.metaKey || event.defaultPrevented
          || event.target.closest?.('input, select, textarea, [contenteditable]')) return;
      if (event.key === '+' || event.key === '-') {
        event.preventDefault();
        $(event.key === '+' ? 'zoom-in' : 'zoom-out').click();
      }
    });
  }

  zoom(factor) {
    const scale = Math.max(MIN_SCALE, Math.min(MAX_SCALE, this.scale * factor));
    this.setLayout({isNative: true, scale: Number(scale.toPrecision(12))});
  }

  setLayout(layout) {
    // Fit and 1:1 explicitly reset the scale. Grid and Large preserve it.
    if (layout.isNative !== undefined) {
      this.scale = layout.scale ?? 1;
      this.zoomProblem = '';
    }
    super.setLayout(layout);
    this.controls();
  }

  controls() {
    const following = Boolean(this.shared?.following);
    this.element.toggleAttribute('data-following', following);
    for (const card of this.cards) card.view.inert = following;
    $('native').disabled = $('fit').disabled = $('settings-camera').disabled = following;
    $('native').ariaPressed = String(this.isNative && this.scale === 1);
    $('fit').ariaPressed = String(!this.isNative);
    $('zoom-in').disabled = following || this.scale >= MAX_SCALE;
    $('zoom-out').disabled = following || this.scale <= MIN_SCALE;
    $('zoom-scale').textContent = this.isNative ? `${Math.round(this.scale * 1000) / 10}%` : 'Fit';
  }

  tooLarge() {
    // Let the layout or resize finish before changing the view again.
    queueMicrotask(() => {
      if (this.shared?.following || !this.selectedCard?.isNative || this.selectedCard.crop()) return;
      this.setLayout({isNative: false});
      this.zoomProblem = 'Too many visible pixels for a native crop. Returned to Fit. Zoom in or use a smaller window.';
    });
  }

  select(name) {
    if (this.shared?.following && name !== this.shared.current.camera) return;
    super.select(name);
  }

  /**
   * Puts all images on the screen at once, or none if one cannot be drawn. Images
   * for a view that was left since are not shown either, because the next ones
   * are on their way. Returns whether they are on the screen.
   */
  draw(images, viewport) {
    // Both a POST and a later Live answer can overtake a slow decoder.
    if (this.shared && !this.shared.matches(viewport)) return false;
    const cards = images.map(({name}) => this.cards.find(({camera}) => camera.name === name));
    if (!cards.every((card, index) => card.isFor(images[index], viewport))) return false;
    const ready = cards.map((card, index) => card.prepareImage(images[index]));
    for (const card of this.cards) {
      card.isMissing = !cards.includes(card);
      if (card.isMissing) card.showAge(card.target, card.reason, null);
    }
    for (const show of ready) show();
    this.shared?.shown();
    return true;
  }

  /**
   * `reason` says why no images come any more, and `problem` why the newest ones
   * are not shown, or they are `null`.
   */
  showAges(target, reason, problem) {
    for (const card of this.cards) card.showAge(target, reason, problem);
  }

  /** Clear all pictures together when their encoding has changed. */
  discard(cards = this.cards) {
    for (const card of cards) {
      // Hiding a native canvas collapses the scroll area. The next crop
      // would come from the corner instead of the operator's viewport.
      if (card.isNative && !card.canvas.hidden) {
        const context = card.canvas.getContext('2d');
        context.resetTransform();
        context.clearRect(0, 0, card.canvas.width, card.canvas.height);
      } else {
        card.hideImage();
      }
      card.times = [];
      card.taken = card.step = card.focus = null;
      card.showsWholeImage = false;
      card.isMissing = false;
      card.showAge(card.target, card.reason, null);
    }
  }

  /** The part of the selected camera that needs native pixels, or `null`. */
  part() {
    const card = this.selectedCard;
    if (!card?.isNative) return null;
    const crop = card.crop();
    if (!crop) this.tooLarge();
    return crop ? `${card.camera.name}:${crop}` : null;
  }
}

// On a controlled Live page the recorder chooses the crop for every viewer.
// The controller alone translates its local scroll position to stored pixels.
export class SharedView {
  constructor(stage, send) {
    this.stage = stage;
    this.send = send;
    stage.shared = this;
    stage.element.addEventListener('scroll', event => {
      if (event.target === stage.selectedCard?.view && stage.isNative) this.changed();
    }, true);
  }

  // Starting a full-sensor preview restarts the cameras and retires
  // pending edits. The server must already know which camera to keep.
  get selectionConfirmed() {
    return !this.current || (this.cards === this.stage.cards
      && this.current.camera === this.stage.selected && !this.sent && !this.pending);
  }

  get following() {
    return this.cards === this.stage.cards && this.current && !this.authority;
  }

  update(viewport, authority) {
    const replaced = this.cards !== this.stage.cards;
    if (!viewport && !this.current) return;
    const reset = replaced || !viewport || !this.current || authority !== this.authority;
    if (replaced || !viewport) this.current = null;
    this.cards = this.stage.cards;
    this.authority = authority;
    const previous = this.current;
    if (viewport && (!this.current || viewport.revision > this.current.revision)) {
      this.current = viewFields(viewport);
      // The stream can confirm our edit while its answer is still in flight.
      // Keep any subsequent pan instead of jumping to the previous position.
      if (!reset && sameView(this.current, this.sent)) return;
    } else if (!reset) return;
    this.restore(!sameView(this.current, previous));
  }

  restore(discard = false) {
    clearTimeout(this.timer);
    this.timer = this.sent = this.pending = null;
    this.placing = false;
    // A held pointer belongs to the controller that pressed it. A follower
    // must not start a pan that could become active on taking control.
    for (const card of this.cards) {
      card.stopPan();
      card.canPan = !this.following;
    }
    this.stage.controls();
    if (!this.current) return;

    const {stage, current} = this;
    this.applying = true;
    try {
      if (stage.selected !== current.camera) stage.select(current.camera);
      const isNative = current.mode === 'native';
      if (stage.isNative !== isNative || stage.scale !== current.scale) {
        stage.setLayout({isNative, scale: current.scale});
      }
      // Don't leave the old crop on either camera while awaiting new pixels.
      if (discard) {
        stage.discard(stage.cards.filter(card => card.taken !== null && (card.isNative || !card.showsWholeImage)));
      }
      if (isNative) {
        this.placing = stage.selectedCard.taken === null;
        this.center();
      }
      this.local = this.read();
    } finally {
      this.applying = false;
    }
  }

  shown() {
    // Until the first native image arrives the canvas can be hidden and the
    // "Waiting" message takes up part of the view. Neither is a user pan.
    if (this.placing && this.stage.selectedCard.isFresh) {
      this.placing = false;
      this.center();
      this.local = this.read();
    }
  }

  center() {
    // The viewer may have a different window, zoom or display pixel ratio.
    const card = this.stage.selectedCard;
    const {width, height, turn_clockwise: turn} = card.camera;
    const [x, y, w, h] = this.current.region.split(',').map(Number);
    const [cx, cy] = [x + w / 2, y + h / 2];
    const [left, top] = {
      0: [cx, cy], 90: [height - cy, cx], 180: [width - cx, height - cy], 270: [cy, width - cx],
    }[turn];
    card.center(left, top);
  }

  read() {
    const {selected: camera, isNative, selectedCard, scale} = this.stage;
    if (!isNative) return {camera, mode: 'fit', scale: 1};
    // Followers center on this rectangle. At high zoom even a few
    // extra sensor pixels can put the subject outside their view.
    const region = selectedCard.crop(1);
    return region && {camera, mode: 'native', scale, region};
  }

  changed() {
    if (this.applying || !this.current || this.cards !== this.stage.cards) return;
    if (this.following) {
      if (this.stage.isNative) this.center();
      return;
    }
    const local = this.read();
    if (!local) {
      this.stage.tooLarge();
      return;
    }
    if (sameView(local, this.local)) return;
    this.placing = false;
    this.local = this.pending = local;
    this.schedule();
  }

  schedule() {
    if (this.sent || this.timer || !this.pending) return;
    // Coalesce a drag, scrollbar motion and any intervening camera switches.
    this.timer = setTimeout(() => this.publish(), 60);
  }

  async publish() {
    this.timer = null;
    const edit = this.pending;
    this.pending = null;
    if (sameView(edit, this.current)) return;
    this.sent = edit;
    const {revision} = this.current;
    try {
      const {viewport} = await this.send({revision, ...edit}, this.authority);
      if (this.sent !== edit) return;
      if (!viewport || viewport.revision <= revision) throw Error('unconfirmed view');
      this.update(viewport, this.authority);
    } catch {
      // Never replay a refused edit on a different lease or newer viewport.
      if (this.sent === edit && this.current.revision === revision) this.restore();
    }
    if (this.sent !== edit) return;
    this.sent = null;
    this.schedule();
  }

  matches(viewport) {
    if (!this.current) return !viewport;
    return viewport?.revision === this.current.revision && sameView(viewFields(viewport), this.current)
      && !this.pending && (!this.sent || sameView(this.current, this.sent));
  }
}

function viewFields({revision, camera, scale, mode, region}) {
  return {revision, camera, mode, scale,
    ...(region && {region: [region.x, region.y, region.width, region.height].join()})};
}

function sameView(a, b) {
  return a && b && a.camera === b.camera && a.mode === b.mode && a.scale === b.scale && a.region === b.region;
}

class LiveCard extends Card {
  constructor(camera, select) {
    super(camera, select);
    this.cadence = document.createElement('p');
    this.cadence.className = 'cadence';
    this.element.querySelector('.caption').append(this.cadence);
    this.lastGap = -Infinity;
    this.taken = null;
    this.reason = null;
    this.isMissing = false;
    /** Of the image on the screen, every so many pixels. */
    this.step = null;
    this.showsWholeImage = false;
    this.nativeSince = null;
    this.say('Waiting for images');
  }

  /** Rates use up to 64 available timestamps from each clock. Transfer
   * interval variation accumulates until the transfer clock restarts. */
  measurement(configured, timing, made) {
    this.configured = `Configured ${configured} Hz`;
    this.measured = made - (timing?.age_ms ?? Infinity);
    this.rates = timing && valuesLine(timing, [
      ['Observed', 'observed_rate_hz', ' Hz', 1], ['Clock', 'clock_source'],
      ['Host receive', 'receive_rate_hz', ' Hz', 1],
      ['Transfer interval SD since clock start', 'interval_stddev_ns', ' ms', 1e-6],
    ]) + ' · Measured rates use up to 64 recent timestamps per clock.';
  }

  arrange(view) {
    if (!view.isNative) this.nativeSince = null;
    else this.nativeSince ??= performance.now();
    super.arrange(view);
  }

  /** Whether an image is what this view needs by now. */
  isFor(image, viewport) {
    if (!this.isNative) return !this.isPart(image);
    if (image.step !== 1) return false;
    // A shared crop belongs to the confirmed viewport even when this
    // follower has a larger screen. A standalone page may have moved
    // or zoomed out while the browser was decoding the previous crop.
    if (viewport || !this.isPart(image)) return true;
    const [left, top, columns, rows] = this.visiblePart(1);
    const {x, y, width, height} = image.region;
    return x <= left && y <= top && x + width >= left + columns && y + height >= top + rows;
  }

  isPart({region}) {
    return region.width !== this.camera.width || region.height !== this.camera.height;
  }

  /** Returns what puts the image on the screen. */
  prepareImage(image) {
    const {taken, bitmap, region, step} = image;
    const {width, height} = this.camera;
    const partial = this.isPart(image);
    const show = this.prepare(bitmap, partial ? {x: region.x, y: region.y, width, height} : {});
    return () => {
      // A suspended tab can get a new image before its next age check.
      if (this.taken !== null && performance.now() - this.taken > STALE_MS) this.times.length = 0;
      Object.assign(this, {taken, step});
      this.focus = image.focus;
      // First, because the line takes room from the view.
      const live = this.showAge(this.target, this.reason, null);
      show();
      this.showsWholeImage = !partial;
      if (live) this.count();
    };
  }

  /** A few images right after each other are no rate. */
  measuredRate() {
    const rate = super.measuredRate();
    return this.times.at(-1) - this.times[0] >= LEAST_SPAN_MS ? rate : 0;
  }

  /** Source measurements are usable only for a currently live image. */
  get isFresh() {
    return this.taken !== null && performance.now() - this.taken <= STALE_MS
      && !this.isMissing && !this.element.hasAttribute('data-stale');
  }

  /** Returns whether the image counts towards the live viewing rate. */
  showAge(target, reason, problem) {
    this.target = target;
    // The last image can finish decoding after the session has ended.
    this.reason = reason;
    if (this.isMissing) reason ??= 'missing from this group';
    const now = performance.now();
    const age = this.taken === null ? null : now - this.taken;
    const isStale = age === null ? (reason ?? problem) !== null : age > STALE_MS || reason !== null;
    // An enlarged image must not pass for the pixels of the camera.
    const isEnlarged = this.nativeSince !== null && this.step > 1 && now - this.nativeSince > LONGEST_CHANGE_MS;
    const live = !isStale && !isEnlarged;
    // Retire old evidence even if an unrelated status update sends it again.
    if (isStale) this.lastGap = now;
    const current = live && age !== null && this.measured > this.lastGap
      && now - this.measured <= TIMING_LIFETIME_MS;
    const timing = current ? this.rates : 'Camera timing unavailable';
    const line = `${this.configured} · ${timing}`;
    if (this.cadence.textContent !== line) this.cadence.textContent = line;
    this.element.toggleAttribute('data-stale', !live);
    if (!live) this.times.length = 0;
    const seconds = age === null ? '' : ` · last image ${(age / 1000).toFixed(1)} s old`;
    const waiting = this.ratio === window.devicePixelRatio ? 'Enlarged, not 1:1' : 'Reduced preview';
    const enlarged = isEnlarged ? ` · ${waiting}` : '';
    this.say(age === null ? reason ?? problem ?? 'Waiting for images'
      : isStale ? `Not live · ${reason ?? problem ?? 'no new images'}${seconds}${enlarged}`
      : isEnlarged ? `${waiting} · waiting for the pixels` : '');
    const shownAge = age === null ? '—' : `${age.toFixed(0)} ms`;
    this.rate.textContent = `Target ${target ?? '—'} fps · Viewing ${this.measuredRate().toFixed(1)} fps · Age ${shownAge}`;
    return live;
  }

  /** Give up the extra grid lines before refusing a crop that is too big. */
  crop(step = PART_STEP) {
    const region = this.visiblePart(step);
    if (region[2] * region[3] <= MAX_PART_PIXELS) return region.join();
    return step === 1 ? null : this.crop(1);
  }

  /** Visible part in stored pixels, rounded out to the request grid. */
  visiblePart(step) {
    const {scrollLeft, scrollTop, clientWidth, clientHeight} = this.view;
    const [left, width] = lines(scrollLeft * this.ratio, clientWidth * this.ratio, this.width, step);
    const [top, height] = lines(scrollTop * this.ratio, clientHeight * this.ratio, this.height, step);
    return this.stored([left, top, width, height]);
  }

  /** From upright pixels back to left, top, width and height in the stored image. */
  stored([left, top, width, height]) {
    const [right, bottom] = [this.width - left - width, this.height - top - height];
    return {
      0: [left, top, width, height],
      90: [top, right, height, width],
      180: [right, bottom, width, height],
      270: [bottom, left, height, width],
    }[this.camera.turn_clockwise];
  }
}

/** The start and the number of lines that cover what is visible. */
function lines(start, count, all, step) {
  const first = Math.min(all - 1, Math.max(0, Math.floor(start / step) * step));
  const end = Math.min(all, Math.ceil((start + count) / step) * step);
  return [first, Math.max(1, end - first)];
}
