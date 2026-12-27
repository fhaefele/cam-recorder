// The images of a recording at one position.

import {Card, Stage, valuesLine} from '/shared/stage.js';

const GAPS = {
  recorded: {missing: 'known missing position'},
  timestamps: {missing: 'no frame at this timestamp', uncertain: 'timestamp alignment uncertain'},
};

export class PlayerStage extends Stage {
  constructor(element, changed) {
    super(element, PlayerCard, changed);
  }

  /** How much smaller each image can be without losing detail on the screen. */
  reductions() {
    return this.cards.map(card => [4, 2].find(factor => card.isEnough(factor)) ?? 1);
  }

  /** Puts all images on the screen at once. */
  draw(frame, alignment) {
    this.cards.forEach((card, index) => card.draw(frame.cameras[index], GAPS[alignment]));
  }

  showRates(target, isPlaying) {
    for (const card of this.cards) card.showRate(target, isPlaying);
  }
}

class PlayerCard extends Card {
  details() {
    return [...super.details(), valuesLine(this.camera.timing, [
      ['Configured', 'configured_rate_hz', ' Hz'], ['Observed frames', 'observed_frames'],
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

  draw({state, bitmap}, gaps) {
    this.say(bitmap ? '' : `Frame unavailable · ${gaps[state] ?? state}`);
    if (bitmap) this.paint(bitmap);
    else this.hideImage();
  }

  showRate(target, isPlaying) {
    if (!isPlaying) this.times = [];
    this.rate.textContent = `Target ${target.toFixed(1)} fps · Viewing ${this.measuredRate().toFixed(1)} fps`;
  }
}
