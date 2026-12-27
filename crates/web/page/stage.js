// The cameras side by side, or one of them large.

/** Over which time the shown rate is measured. */
const RATE_SPAN_MS = 2000;
/** Keys that move an image that is larger than its view. The arrows are taken. */
const PAN_KEYS = {KeyA: [-1, 0], KeyD: [1, 0], KeyW: [0, -1], KeyS: [0, 1]};
/** How much of the view one key press moves the image. */
const PAN_STEP = 0.25;

export class Stage {
  /**
   * Shows each camera in a `CardType`. `changed()` is called when other images
   * may be needed for the same view.
   */
  constructor(element, CardType, changed) {
    this.element = element;
    this.CardType = CardType;
    this.changed = changed;
    this.cards = [];
    this.selected = null;
    this.isLarge = false;
    this.isNative = false;
    this.scale = 1;
    this.sizes = new ResizeObserver(changed);
    this.watchScale();
  }

  open(cameras) {
    this.selectedCard?.stopPan();
    this.cards = cameras.map(camera => new this.CardType(camera, () => this.select(camera.name)));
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
      this.selectedCard?.stopPan();
      this.arrange();
      this.watchScale();
    }, {once: true});
  }

  select(name) {
    const isOther = this.selected !== name;
    if (isOther) this.selectedCard?.stopPan();
    this.selected = name;
    this.arrange();
    if (isOther && this.isLarge) this.element.parentElement.scrollTo({top: 0});
  }

  setLayout({isLarge = this.isLarge, isNative = this.isNative}) {
    if (isLarge !== this.isLarge || isNative !== this.isNative) this.selectedCard?.stopPan();
    Object.assign(this, {isLarge, isNative});
    this.arrange();
  }

  arrange() {
    this.element.dataset.layout = this.isLarge ? 'large' : 'grid';
    for (const card of this.cards) {
      const isSelected = card.camera.name === this.selected;
      card.arrange({isSelected, isNative: isSelected && this.isNative, scale: this.scale});
    }
    this.changed();
  }

  get selectedCard() {
    return this.cards.find(card => card.camera.name === this.selected);
  }
}

/**
 * A camera with its image and what is known about it. A page adds what it says
 * about the camera in `details()`.
 */
export class Card {
  constructor(camera, select) {
    this.camera = camera;
    const isTurned = camera.turn_clockwise % 180 !== 0;
    this.width = isTurned ? camera.height : camera.width;
    this.height = isTurned ? camera.width : camera.height;
    this.isNative = false;
    this.canPan = true;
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
    caption.append(summary, ...this.details().map(textContent => create('p', {textContent})));
    return caption;
  }

  listen(select) {
    this.view.addEventListener('pointerdown', event => {
      if (event.button !== 0 || this.pan) return;
      select();
      if (this.canPan && this.isNative && event.target === this.canvas) this.drag(event);
    });
    this.view.addEventListener('click', event => {
      // A pointer already selected on press. Control may have changed before
      // release. Keep activation without a pointer, e.g. by a screen reader.
      if (event.detail === 0) select();
    });
    this.view.addEventListener('keydown', event => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      const direction = PAN_KEYS[event.code];
      if (direction && this.isNative && this.canPan) {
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
    const {pointerId, clientX, clientY} = start;
    const end = new AbortController();
    this.view.setPointerCapture(pointerId);
    this.pan = {pointerId, end};
    this.view.addEventListener('pointermove', event => {
      if (event.pointerId !== pointerId) return;
      this.view.scrollTo(scrollLeft + clientX - event.clientX, scrollTop + clientY - event.clientY);
    }, end);
    for (const name of ['pointerup', 'pointercancel', 'lostpointercapture']) {
      this.view.addEventListener(name, event => {
        if (event.pointerId !== pointerId) return;
        // A touch can first be captured by the canvas, then by the view.
        if (name !== 'lostpointercapture' || event.target === this.view) this.stopPan();
      }, end);
    }
  }

  stopPan() {
    if (!this.pan) return;
    const {pointerId, end} = this.pan;
    this.pan = null;
    end.abort();
    if (this.view.hasPointerCapture(pointerId)) this.view.releasePointerCapture(pointerId);
  }

  arrange({isSelected, isNative, scale}) {
    this.element.toggleAttribute('data-selected', isSelected);
    this.view.ariaPressed = String(isSelected);
    // Keep the same point in the middle when changing magnification. On
    // an axis that fits, the canvas is centered with automatic margins.
    const ratio = window.devicePixelRatio / scale;
    const zooming = isNative && this.isNative && ratio !== this.ratio;
    if (zooming) this.stopPan();
    const {view} = this;
    const center = zooming && !this.canvas.hidden && [
      Math.min(this.width / 2, view.clientWidth * this.ratio / 2) + view.scrollLeft * this.ratio,
      Math.min(this.height / 2, view.clientHeight * this.ratio / 2) + view.scrollTop * this.ratio,
    ];
    const starts = isNative && !this.isNative;
    this.isNative = isNative;
    this.view.toggleAttribute('data-native', isNative);
    this.canvas.style.width = isNative ? `${this.width / ratio}px` : '';
    this.canvas.style.height = isNative ? `${this.height / ratio}px` : '';
    if (isNative && this.ratio !== ratio) {
      this.ratio = ratio; // Image pixels per CSS pixel, independent of bitmap size.
      this.offset = null;
    }
    if (center) this.center(...center);
    else if (starts || zooming) this.place();
  }

  center(x, y) {
    this.offset = [x / this.ratio - this.view.clientWidth / 2, y / this.ratio - this.view.clientHeight / 2];
    this.place();
  }

  /** Shows the same part of the image as before, or at first its middle. */
  place() {
    const {scrollWidth, clientWidth, scrollHeight, clientHeight} = this.view;
    const [left, top] = this.offset ?? [(scrollWidth - clientWidth) / 2, (scrollHeight - clientHeight) / 2];
    this.view.scrollTo(left, top);
  }

  /** The settings of the camera, one line each. */
  details() {
    return [settingsLine(this.camera)];
  }

  /** Says that there is no image, or something about the one that is shown. */
  say(text) {
    this.gap.hidden = !text;
    this.gap.textContent = text;
  }

  hideImage() {
    this.canvas.hidden = true;
  }

  /**
   * Draws a stored image upright and out of sight, where it can fail, and returns
   * what puts the result on the screen. The image can be the part at `x` and `y`
   * of one with `width` and `height`. The rest is then dark.
   */
  prepare(bitmap, {x = 0, y = 0, width = bitmap.width, height = bitmap.height} = {}) {
    const canvas = this.spare;
    const context = canvas.getContext('2d', {alpha: false});
    const turn = this.camera.turn_clockwise;
    const [shownWidth, shownHeight] = turn % 180 ? [height, width] : [width, height];
    if (canvas.width !== shownWidth || canvas.height !== shownHeight) {
      Object.assign(canvas, {width: shownWidth, height: shownHeight});
    } else if (bitmap.width !== width || bitmap.height !== height) {
      context.resetTransform();
      context.clearRect(0, 0, shownWidth, shownHeight);
    }
    // Clockwise around the origin, and then back into the canvas.
    context.imageSmoothingEnabled = false;
    context.setTransform(...{
      0: [1, 0, 0, 1, 0, 0],
      90: [0, 1, -1, 0, shownWidth, 0],
      180: [-1, 0, 0, -1, shownWidth, shownHeight],
      270: [0, -1, 1, 0, 0, shownHeight],
    }[turn]);
    context.drawImage(bitmap, x, y);
    return () => this.show(canvas);
  }

  show(canvas) {
    const old = this.canvas;
    canvas.hidden = false;
    canvas.style.cssText = old.style.cssText;
    old.replaceWith(canvas);
    [this.canvas, this.spare] = [canvas, old];
    if (old.hidden && this.isNative) this.place();
  }

  /** Another image is on the screen. */
  count() {
    if (!this.canvas.hidden) this.times.push(performance.now());
  }

  /** How many images per second were counted lately. */
  measuredRate() {
    const now = performance.now();
    this.times = this.times.filter(time => now - time <= RATE_SPAN_MS);
    const span = this.times.at(-1) - this.times[0];
    return span > 0 ? (this.times.length - 1) * 1000 / span : 0;
  }
}

function create(tag, properties = {}) {
  return Object.assign(document.createElement(tag), properties);
}

/** Values with their labels and units, one after the other. */
export function valuesLine(values, entries) {
  return entries.map(([label, name, unit = '', scale = null]) => {
    const value = values?.[name] ?? null;
    if (value === null) return `${label} unavailable`;
    if (Array.isArray(value)) return `${label} [${value.join(', ')}]`;
    return `${label} ${scale === null ? value : Number((Number(value) * scale).toPrecision(5))}${unit}`;
  }).join(' · ');
}

function settingsLine({settings, pixel_format: format}) {
  const flag = value => ({true: 'on', false: 'off'})[value] ?? 'unavailable';
  return `${format} · ` + valuesLine(settings, [
    ['Exposure', 'exposure_time_us', ' µs'], ['Gain', 'gain_db', ' dB'], ['ROI', 'roi'],
    ['Black', 'black_level'], ['Gamma', 'gamma'],
  ]) + ` · Reverse H/V ${flag(settings?.reverse_horizontal)}/${flag(settings?.reverse_vertical)}`;
}
