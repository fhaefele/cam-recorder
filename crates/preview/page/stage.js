// The live images. An image that is not live says so.

import {Card, Stage} from '/shared/stage.js';

/** An older image is not live any more. */
const STALE_MS = 1000;
/** Before that no rate is shown. */
const LEAST_SPAN_MS = 250;
/** After that, the page says that the pixels for 1:1 are not there yet. */
const LONGEST_CHANGE_MS = 500;
/** The recorder limits the area, whatever the shape of the screen. */
const MAX_PART_PIXELS = 3840 * 2160;
/** Parts start and end on such a line, so that a small movement changes nothing. */
const PART_STEP = 16;

export class LiveStage extends Stage {
  constructor(element, changed) {
    super(element, LiveCard, changed);
  }

  /**
   * Puts all images on the screen at once, or none if one cannot be drawn. Images
   * for a view that was left since are not shown either, because the next ones
   * are on their way. Returns whether they are on the screen.
   */
  draw(images) {
    const cards = images.map(({name}) => this.cards.find(({camera}) => camera.name === name));
    if (!cards.every((card, index) => card.isFor(images[index]))) return false;
    const ready = cards.map((card, index) => card.prepareImage(images[index]));
    for (const card of this.cards) {
      card.isMissing = !cards.includes(card);
      if (card.isMissing) card.showAge(card.target, card.reason, null);
    }
    for (const show of ready) show();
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
  discard() {
    for (const card of this.cards) {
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

  /** The part of the selected camera that is visible at 1:1, or `null`. */
  part() {
    const card = this.selectedCard;
    return card?.isNative ? `${card.camera.name}:${card.visiblePart().join()}` : null;
  }
}

class LiveCard extends Card {
  constructor(camera, select) {
    super(camera, select);
    this.taken = null;
    this.reason = null;
    this.isMissing = false;
    /** Of the image on the screen, every so many pixels. */
    this.step = null;
    this.showsWholeImage = false;
    this.nativeSince = null;
    this.say('Waiting for images');
  }

  arrange(view) {
    if (!view.isNative) this.nativeSince = null;
    else this.nativeSince ??= performance.now();
    super.arrange(view);
  }

  /** Whether an image is what this view needs by now. */
  isFor(image) {
    return this.isNative ? image.step === 1 : !this.isPart(image);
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
    this.element.toggleAttribute('data-stale', !live);
    if (!live) this.times.length = 0;
    const seconds = age === null ? '' : ` · last image ${(age / 1000).toFixed(1)} s old`;
    const enlarged = isEnlarged ? ' · enlarged, not 1:1' : '';
    this.say(age === null ? reason ?? problem ?? 'Waiting for images'
      : isStale ? `Not live · ${reason ?? problem ?? 'no new images'}${seconds}${enlarged}`
      : isEnlarged ? 'Enlarged, not 1:1 · waiting for the pixels' : '');
    const shownAge = age === null ? '—' : `${age.toFixed(0)} ms`;
    this.rate.textContent = `Target ${target ?? '—'} fps · Viewing ${this.measuredRate().toFixed(1)} fps · Age ${shownAge}`;
    return live;
  }

  /** Visible part in stored pixels, rounded out to the request grid. */
  visiblePart(step = PART_STEP) {
    const {scrollLeft, scrollTop, clientWidth, clientHeight} = this.view;
    const scale = window.devicePixelRatio;
    const part = step => {
      const [left, width] = lines(scrollLeft * scale, clientWidth * scale, this.width, step);
      const [top, height] = lines(scrollTop * scale, clientHeight * scale, this.height, step);
      return [left, top, width, height];
    };
    let [left, top, width, height] = part(step);
    if (width * height > MAX_PART_PIXELS) {
      // Give up the extra lines first, before cutting into the visible ones.
      [left, top, width, height] = part(1);
      height = Math.min(height, Math.floor(MAX_PART_PIXELS / width));
    }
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
