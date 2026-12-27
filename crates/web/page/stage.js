// The cameras side by side, or one of them large.

/** Over which time the shown rate is measured. */
const RATE_SPAN_MS = 2000;
/** A few images right after each other are no rate. */
const LEAST_SPAN_MS = 250;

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
    new ResizeObserver(changed).observe(element);
  }

  open(cameras) {
    this.cards = cameras.map(camera => new this.CardType(camera, () => this.select(camera.name)));
    this.element.replaceChildren(...this.cards.map(card => card.element));
    this.element.style.setProperty('--others', Math.max(1, cameras.length - 1));
    this.element.dataset.count = cameras.length;
    this.select(cameras[0]?.name ?? null);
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
    this.offset = null;
    this.times = [];

    this.canvas = create('canvas');
    this.context = this.canvas.getContext('2d', {alpha: false});
    this.canvas.hidden = true;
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
      if (event.button !== 0) return;
      select();
      if (this.isNative && event.target === this.canvas) this.drag(event);
    });
    this.view.addEventListener('click', select);
    this.view.addEventListener('keydown', event => {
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
    this.canvas.setPointerCapture(start.pointerId);
    this.canvas.addEventListener('pointermove', move, end);
    for (const name of ['pointerup', 'pointercancel']) {
      this.canvas.addEventListener(name, () => end.abort(), end);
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
   * Draws a stored image upright. It can be the part at `x` and `y` of an image
   * with `width` and `height`. The rest is then dark.
   */
  paint(bitmap, {x = 0, y = 0, width = bitmap.width, height = bitmap.height} = {}) {
    const returns = this.canvas.hidden;
    this.canvas.hidden = false;
    const {canvas, context} = this;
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
    if (returns && this.isNative) this.place();
    this.times.push(performance.now());
  }

  /** How many images per second were drawn lately. */
  measuredRate() {
    const now = performance.now();
    this.times = this.times.filter(time => now - time <= RATE_SPAN_MS);
    const span = this.times.at(-1) - this.times[0];
    return span >= LEAST_SPAN_MS ? (this.times.length - 1) * 1000 / span : 0;
  }
}

function create(tag, properties = {}) {
  return Object.assign(document.createElement(tag), properties);
}

/** Values with their labels and units, one after the other. */
export function valuesLine(values, entries) {
  return entries.map(([label, name, unit = '', scale = 1]) => {
    const value = values?.[name] ?? null;
    if (value === null) return `${label} unavailable`;
    if (Array.isArray(value)) return `${label} [${value.join(', ')}]`;
    return `${label} ${scale === 1 ? value : Number((Number(value) * scale).toPrecision(4))}${unit}`;
  }).join(' · ');
}

function settingsLine({settings, pixel_format: format}) {
  const flag = value => ({true: 'on', false: 'off'})[value] ?? 'unavailable';
  return `${format} · ` + valuesLine(settings, [
    ['Exposure', 'exposure_time_us', ' µs'], ['Gain', 'gain_db', ' dB'], ['ROI', 'roi'],
    ['Black', 'black_level'], ['Gamma', 'gamma'],
  ]) + ` · Reverse H/V ${flag(settings?.reverse_horizontal)}/${flag(settings?.reverse_vertical)}`;
}
