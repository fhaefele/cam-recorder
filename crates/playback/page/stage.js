// The cameras side by side, or one of them large.

const GAPS = {
  recorded: {missing: 'known missing position'},
  timestamps: {missing: 'no frame at this timestamp', uncertain: 'timestamp alignment uncertain'},
};
/** Over which time the shown rate is measured. */
const RATE_SPAN_MS = 2000;
/** Keys that move an image that is larger than its view. The arrows are taken. */
const PAN_KEYS = {KeyA: [-1, 0], KeyD: [1, 0], KeyW: [0, -1], KeyS: [0, 1]};
/** How much of the view one key press moves the image. */
const PAN_STEP = 0.25;

export class Stage {
  /** `changed()` is called when other images may be needed for the same view. */
  constructor(element, changed) {
    this.element = element;
    this.changed = changed;
    this.cards = [];
    this.selected = null;
    this.isLarge = false;
    this.isNative = false;
    /** How much smaller the images on the screen are, or `null` without any. */
    this.shownReductions = null;
    this.shownPlace = null;
    this.sizes = new ResizeObserver(changed);
    this.watchScale();
  }

  open(cameras) {
    this.shownReductions = this.shownPlace = null;
    this.cards = cameras.map(camera => new Card(camera, () => this.select(camera.name)));
    this.element.replaceChildren(...this.cards.map(card => card.element));
    this.sizes.disconnect();
    for (const card of this.cards) this.sizes.observe(card.view);
    this.element.style.setProperty('--others', Math.max(1, cameras.length - 1));
    this.element.dataset.count = cameras.length;
    this.select(cameras[0]?.name ?? null);
  }

  /** Zooming the page changes how many pixels of the screen an image has. */
  watchScale() {
    const scale = matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
    scale.addEventListener('change', () => {
      this.arrange();
      this.watchScale();
    }, {once: true});
  }

  select(name) {
    const isOther = this.selected !== name;
    this.selected = name;
    this.arrange();
    if (isOther && this.isLarge) this.element.parentElement.scrollTo({top: 0});
  }

  setLayout({isLarge = this.isLarge, isNative = this.isNative}) {
    Object.assign(this, {isLarge, isNative});
    this.arrange();
  }

  arrange() {
    this.element.dataset.layout = this.isLarge ? 'large' : 'grid';
    for (const card of this.cards) {
      const isSelected = card.camera.name === this.selected;
      card.arrange({isSelected, isNative: isSelected && this.isNative});
    }
    this.changed();
  }

  /** How much smaller each image can be without losing detail on the screen. */
  reductions() {
    return this.cards.map(card => [4, 2].find(factor => card.isEnough(factor)) ?? 1);
  }

  /** Puts all images on the screen at once, or none if one cannot be drawn. */
  draw(frame, alignment) {
    const ready = this.cards.map((card, index) => card.prepare(frame.cameras[index], GAPS[alignment]));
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

/** A camera with its image and what is known about it. */
class Card {
  constructor(camera, select) {
    this.camera = camera;
    const isTurned = camera.turn_clockwise % 180 !== 0;
    this.width = isTurned ? camera.height : camera.width;
    this.height = isTurned ? camera.width : camera.height;
    this.isNative = false;
    this.offset = null;
    this.times = [];

    this.canvas = create('canvas', {hidden: true});
    /** Takes the next image, and then the place of the other one. */
    this.spare = create('canvas');
    this.view = create('div', {className: 'view', tabIndex: 0, role: 'button', ariaLabel: `Select ${camera.name}`});
    this.view.append(this.canvas);
    this.gap = create('p', {className: 'gap', hidden: true});
    this.rate = create('span', {className: 'rate'});
    this.element = create('section', {className: 'card', ariaLabel: camera.name});
    this.element.append(this.view, this.gap, this.caption());
    this.listen(select);
  }

  caption() {
    const {name, hardware_id: id, turn_clockwise: turn} = this.camera;
    const known = [id === name ? null : id, `${this.width} × ${this.height}`, `orientation ${turn}°`];
    const summary = create('summary', {title: 'Camera information'});
    const title = create('span');
    title.append(create('strong', {textContent: name}), known.filter(Boolean).map(text => ` · ${text}`).join(''));
    summary.append(title, this.rate);
    const caption = create('details', {className: 'caption'});
    caption.append(summary, ...details(this.camera).map(textContent => create('p', {textContent})));
    return caption;
  }

  listen(select) {
    this.view.addEventListener('pointerdown', event => {
      if (event.button !== 0) return;
      select();
      if (this.isNative && event.target === this.canvas) this.drag(event);
    });
    this.view.addEventListener('click', select);
    this.view.addEventListener('keydown', event => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      const direction = PAN_KEYS[event.code];
      if (direction && this.isNative) {
        event.preventDefault();
        const {clientWidth, clientHeight} = this.view;
        this.view.scrollBy(direction[0] * clientWidth * PAN_STEP, direction[1] * clientHeight * PAN_STEP);
        return;
      }
      const isSelected = this.view.ariaPressed === 'true';
      // On the selected camera the space bar plays, as everywhere else.
      if (event.key !== 'Enter' && (event.key !== ' ' || isSelected)) return;
      event.preventDefault();
      select();
    });
    this.view.addEventListener('scroll', () => {
      // Without its image, the view jumps to the corner.
      if (this.isNative && !this.canvas.hidden) this.offset = [this.view.scrollLeft, this.view.scrollTop];
    });
  }

  drag(start) {
    const {scrollLeft, scrollTop} = this.view;
    const move = event => this.view.scrollTo(
      scrollLeft + start.clientX - event.clientX, scrollTop + start.clientY - event.clientY);
    const end = new AbortController();
    this.view.setPointerCapture(start.pointerId);
    this.view.addEventListener('pointermove', move, end);
    for (const name of ['pointerup', 'pointercancel']) {
      this.view.addEventListener(name, () => end.abort(), end);
    }
  }

  arrange({isSelected, isNative}) {
    this.element.toggleAttribute('data-selected', isSelected);
    this.view.ariaPressed = String(isSelected);
    const starts = isNative && !this.isNative;
    this.isNative = isNative;
    this.view.toggleAttribute('data-native', isNative);
    // One sensor pixel on one pixel of the screen, whatever the system scales.
    const scale = window.devicePixelRatio;
    this.canvas.style.width = isNative ? `${this.width / scale}px` : '';
    this.canvas.style.height = isNative ? `${this.height / scale}px` : '';
    if (starts) this.place();
  }

  /** Shows the same part of the image as before, or at first its middle. */
  place() {
    const {scrollWidth, clientWidth, scrollHeight, clientHeight} = this.view;
    const [left, top] = this.offset ?? [(scrollWidth - clientWidth) / 2, (scrollHeight - clientHeight) / 2];
    this.view.scrollTo(left, top);
  }

  isEnough(factor) {
    if (this.isNative) return false;
    const {clientWidth, clientHeight} = this.view;
    const scale = Math.min(clientWidth / this.width, clientHeight / this.height) * window.devicePixelRatio;
    return scale * factor <= 1;
  }

  /**
   * Draws out of sight, where it can fail, and returns what puts the result on the
   * screen.
   */
  prepare({state, bitmap}, gaps) {
    if (!bitmap) {
      return () => {
        this.canvas.hidden = true;
        this.gap.hidden = false;
        this.gap.textContent = `Frame unavailable · ${gaps[state] ?? state}`;
      };
    }
    const canvas = this.spare;
    const context = canvas.getContext('2d', {alpha: false});
    const turn = this.camera.turn_clockwise;
    const [width, height] = turn % 180 ? [bitmap.height, bitmap.width] : [bitmap.width, bitmap.height];
    if (canvas.width !== width || canvas.height !== height) Object.assign(canvas, {width, height});
    // Clockwise around the origin, and then back into the canvas.
    const [a, b, c, d, x, y] = {
      0: [1, 0, 0, 1, 0, 0],
      90: [0, 1, -1, 0, width, 0],
      180: [-1, 0, 0, -1, width, height],
      270: [0, -1, 1, 0, 0, height],
    }[turn];
    context.imageSmoothingEnabled = false;
    context.setTransform(a, b, c, d, x, y);
    context.drawImage(bitmap, 0, 0);
    return () => this.show(canvas);
  }

  show(canvas) {
    const old = this.canvas;
    canvas.hidden = false;
    canvas.style.cssText = old.style.cssText;
    old.replaceWith(canvas);
    [this.canvas, this.spare] = [canvas, old];
    this.gap.hidden = true;
    if (old.hidden && this.isNative) this.place();
  }

  /** Another image is on the screen. */
  count() {
    if (!this.canvas.hidden) this.times.push(performance.now());
  }

  showRate(target, isPlaying) {
    const now = performance.now();
    this.times = isPlaying ? this.times.filter(time => now - time <= RATE_SPAN_MS) : [];
    const span = this.times.at(-1) - this.times[0];
    const rate = span > 0 ? (this.times.length - 1) * 1000 / span : 0;
    this.rate.textContent = `Target ${target.toFixed(1)} fps · Viewing ${rate.toFixed(1)} fps`;
  }
}

function create(tag, properties = {}) {
  return Object.assign(document.createElement(tag), properties);
}

/** The settings and the timing of a camera, in two lines. */
function details({settings, timing, pixel_format: format}) {
  const flag = value => ({true: 'on', false: 'off'})[value] ?? 'unavailable';
  const measured = [
    ['Observed', 'observed_rate_hz', ' Hz', 1], ['Receive', 'receive_rate_hz', ' Hz', 1],
    ['Segment', 'segment_rate_hz', ' Hz', 1], ['Clock', 'clock_source'],
  ].filter(([, name]) => (timing?.[name] ?? null) !== null);
  if (timing?.sustained_drift) measured.push(['Sustained drift', 'drift_ppm', ' ppm', 1]);
  const line = (values, entries) => entries.map(([label, name, unit = '', scale = null]) => {
    const value = values?.[name] ?? null;
    if (value === null) return `${label} unavailable`;
    if (Array.isArray(value)) return `${label} [${value.join(', ')}]`;
    return `${label} ${scale === null ? value : Number((Number(value) * scale).toPrecision(5))}${unit}`;
  }).join(' · ');
  return [
    `${format} · ` + line(settings, [
      ['Exposure', 'exposure_time_us', ' µs'], ['Gain', 'gain_db', ' dB'], ['ROI', 'roi'],
      ['Black', 'black_level'], ['Gamma', 'gamma'],
    ]) + ` · Reverse H/V ${flag(settings?.reverse_horizontal)}/${flag(settings?.reverse_vertical)}`,
    line(timing, [
      ['Configured', 'configured_rate_hz', ' Hz'], ...measured, ['Observed frames', 'observed_frames'],
      ['Gaps', 'frame_id_gaps'], ['Stalls', 'stall_count'],
      ['Longest interval', 'longest_interval_ns', ' ms', 1e-6],
      ['Interval jitter', 'interval_stddev_ns', ' ms', 1e-6], ['Drift', 'drift_ns', ' ms', 1e-6],
    ]),
  ];
}
