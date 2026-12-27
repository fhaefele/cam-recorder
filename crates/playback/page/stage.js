// The images of a recording at one position.

import {Card, Stage, valuesLine} from '/shared/stage.js';

const GAPS = {
  recorded: {missing: 'known missing position'},
  timestamps: {missing: 'no frame at this timestamp', uncertain: 'timestamp alignment uncertain'},
};

export class PlayerStage extends Stage {
  constructor(element, changed) {
    super(element, PlayerCard, changed);
    /** How much smaller the images on the screen are, or `null` without any. */
    this.shownReductions = null;
    this.shownPlace = null;
  }

  open(cameras) {
    this.shownReductions = this.shownPlace = null;
    super.open(cameras);
  }

  /** How much smaller each image can be without losing detail on the screen. */
  reductions() {
    return this.cards.map(card => [4, 2].find(factor => card.isEnough(factor)) ?? 1);
  }

  /** Puts all images on the screen at once, or none if one cannot be drawn. */
  draw(frame, alignment) {
    const ready = this.cards.map((card, index) => card.prepareCell(frame.cameras[index], GAPS[alignment]));
    for (const show of ready) show();
    this.shownReductions = frame.reductions;
    // The same images in another way are no progress.
    const place = `${alignment} ${frame.position}`;
    if (place !== this.shownPlace) for (const card of this.cards) card.count();
    this.shownPlace = place;
  }

  showRates(target, isPlaying) {
    for (const card of this.cards) card.showRate(target, isPlaying);
  }
}

class PlayerCard extends Card {
  /** Also the timing of the camera. */
  details() {
    const {timing} = this.camera;
    const measured = [
      ['Observed', 'observed_rate_hz', ' Hz', 1], ['Receive', 'receive_rate_hz', ' Hz', 1],
      ['Segment', 'segment_rate_hz', ' Hz', 1], ['Clock', 'clock_source'],
    ].filter(([, name]) => (timing?.[name] ?? null) !== null);
    if (timing?.sustained_drift) measured.push(['Sustained drift', 'drift_ppm', ' ppm', 1]);
    return [...super.details(), valuesLine(timing, [
      ['Configured', 'configured_rate_hz', ' Hz'], ...measured, ['Observed frames', 'observed_frames'],
      ['Gaps', 'frame_id_gaps'], ['Stalls', 'stall_count'],
      ['Longest interval', 'longest_interval_ns', ' ms', 1e-6],
      ['Interval jitter', 'interval_stddev_ns', ' ms', 1e-6], ['Drift', 'drift_ns', ' ms', 1e-6],
    ])];
  }

  isEnough(factor) {
    if (this.isNative) return false;
    const {clientWidth, clientHeight} = this.view;
    const scale = Math.min(clientWidth / this.width, clientHeight / this.height) * window.devicePixelRatio;
    return scale * factor <= 1;
  }

  /** Returns what puts the image, or why there is none, on the screen. */
  prepareCell({state, bitmap}, gaps) {
    const show = bitmap ? this.prepare(bitmap) : () => this.hideImage();
    return () => {
      // First, because the line takes room from the view.
      this.say(bitmap ? '' : `Frame unavailable · ${gaps[state] ?? state}`);
      show();
    };
  }

  showRate(target, isPlaying) {
    if (!isPlaying) this.times = [];
    this.rate.textContent = `Target ${target.toFixed(1)} fps · Viewing ${this.measuredRate().toFixed(1)} fps`;
  }
}
