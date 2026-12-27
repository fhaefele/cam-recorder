// The live images. An image that is not live says so.

import {Card, Stage} from '/shared/stage.js';

/** An older image is not live any more. */
const STALE_MS = 1000;
/** Before that no rate is shown. */
const LEAST_SPAN_MS = 250;
/** The recorder makes no larger parts. */
const MAX_PART = [3840, 2160];
/** Parts start and end on such a line, so that a small movement changes nothing. */
const PART_STEP = 16;

export class LiveStage extends Stage {
  constructor(element) {
    super(element, LiveCard, () => {});
  }

  draw(images) {
    const cards = images.map(({name}) => this.cards.find(({camera}) => camera.name === name));
    const ready = cards.map((card, index) => card.prepareImage(images[index]));
    for (const show of ready) show();
  }

  /** `reason` says why no new images come, if that is known. */
  showAges(target, reason) {
    for (const card of this.cards) card.showAge(target, reason);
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
    this.say('Waiting for images');
  }

  /** Returns what puts the image on the screen. */
  prepareImage({taken, bitmap, region}) {
    const {width, height} = this.camera;
    const isPart = region.width !== width || region.height !== height;
    // An image of a part is always there with all its pixels.
    const show = this.prepare(bitmap, isPart ? {x: region.x, y: region.y, width, height} : {});
    return () => {
      show();
      this.count();
      this.taken = taken;
      this.showAge(this.target, null);
    };
  }

  /** A few images right after each other are no rate. */
  measuredRate() {
    const rate = super.measuredRate();
    return this.times.at(-1) - this.times[0] >= LEAST_SPAN_MS ? rate : 0;
  }

  showAge(target, reason) {
    this.target = target;
    const age = this.taken === null ? null : performance.now() - this.taken;
    const isStale = age === null ? reason !== null : age > STALE_MS || reason !== null;
    this.element.toggleAttribute('data-stale', isStale);
    const seconds = age === null ? '' : ` · last image ${(age / 1000).toFixed(1)} s old`;
    this.say(age === null ? reason ?? 'Waiting for images'
      : isStale ? `Not live · ${reason ?? 'no new images'}${seconds}` : '');
    const shownAge = age === null ? '—' : `${age.toFixed(0)} ms`;
    this.rate.textContent = `Target ${target ?? '—'} fps · Viewing ${this.measuredRate().toFixed(1)} fps · Age ${shownAge}`;
  }

  /** In pixels of the stored image: left, top, width, height. */
  visiblePart() {
    const {scrollLeft, scrollTop, clientWidth, clientHeight} = this.view;
    const scale = window.devicePixelRatio;
    const [left, width] = lines(scrollLeft * scale, clientWidth * scale, this.width, MAX_PART[0]);
    const [top, height] = lines(scrollTop * scale, clientHeight * scale, this.height, MAX_PART[1]);
    // The way back from the upright image.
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
function lines(start, count, all, most) {
  const first = Math.max(0, Math.floor(start / PART_STEP) * PART_STEP);
  const end = Math.min(all, Math.ceil((start + count) / PART_STEP) * PART_STEP);
  return [first, Math.max(1, Math.min(end - first, most))];
}
