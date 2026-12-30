// One focus measurement shared by the live pages. Only the box moves while
// dragging. The recorder gets the final region in the stored image.

const MIN_SIDE = 8;
const $ = id => document.getElementById(id);
const clamp = (n, low, high) => Math.min(high, Math.max(low, n));
const value = n => Number.isFinite(n) ? String(Number(n.toPrecision(5))) : '—';
const quality = {
  reliable: 'Reliable',
  dark: 'Too dark',
  clipped: 'Clipped highlights',
  'low-detail': 'Too little detail',
  noisy: 'Too noisy',
};

function initial(card) {
  const {width, height} = card.camera;
  const [x, y, w, h] = card.isNative ? card.visiblePart(1) : [0, 0, width, height];
  const side = clamp(Math.floor(Math.min(w, h) / 2), MIN_SIDE, 512);
  return [
    clamp(x + Math.floor((w - side) / 2), 0, width - side),
    clamp(y + Math.floor((h - side) / 2), 0, height - side), side, side,
  ];
}

/** Turn a stored rectangle the same way as the image. */
function upright({width, height, turn_clockwise: turn}, [x, y, w, h]) {
  const right = width - x - w;
  const bottom = height - y - h;
  return {
    0: [x, y, w, h],
    90: [bottom, x, h, w],
    180: [right, bottom, w, h],
    270: [y, right, h, w],
  }[turn];
}

/** Move a whole interval or either of its ends in upright pixels. */
function adjust(start, length, limit, delta, edge) {
  const end = start + length;
  if (edge < 0) {
    const moved = clamp(start + delta, 0, end - MIN_SIDE);
    return [moved, end - moved];
  }
  if (edge > 0) return [start, clamp(length + delta, MIN_SIDE, limit - start)];
  return [clamp(start + delta, 0, limit - length), length];
}

function move(card, region, corner, dx, dy) {
  const [x, y, w, h] = upright(card.camera, region);
  const horizontal = corner.endsWith('w') ? -1 : corner.endsWith('e') ? 1 : 0;
  const vertical = corner.startsWith('n') ? -1 : corner.startsWith('s') ? 1 : 0;
  const [left, width] = adjust(x, w, card.width, dx, horizontal);
  const [top, height] = adjust(y, h, card.height, dy, vertical);
  return card.stored([left, top, width, height]);
}

const guidance = {
  seeking: 'Turn the lens slowly through the sharpest point.',
  rising: 'Keep turning until the score falls.',
  confirmed: 'Return towards 100% and check the detail above.',
  unstable: 'Hold the scene and lighting steady.',
};

/** Only source time determines spacing. A delayed or repeated draw cannot add a point. */
class FocusHistory {
  canvas = $('focus-history');
  points = [];

  reset() {
    this.points.length = 0;
    this.canvas.getContext('2d').clearRect(0, 0, this.canvas.width, this.canvas.height);
    $('focus-rate').textContent = '';
  }

  update(sample, target) {
    const time = sample?.time_ms;
    if (!Number.isSafeInteger(time)) {
      this.interrupted = true;
      this.canvas.hidden = true;
      $('focus-rate').textContent = '';
      return;
    }
    this.canvas.hidden = false;
    const last = this.points.at(-1);
    if (last && time <= last.time) return;
    const points = this.points;
    points.push({time, score: sample.score, gap: this.interrupted});
    this.interrupted = false;
    while (time - points[0].time > 10000 || points.length > 600) points.shift();

    const recent = points.filter(point => time - point.time <= 2000);
    const span = time - recent[0].time;
    $('focus-rate').textContent = span < 500 ? '' :
      `${((recent.length - 1) * 1000 / span).toFixed(1)} samples/s`;

    const {width, height} = this.canvas;
    const ctx = this.canvas.getContext('2d');
    ctx.clearRect(0, 0, width, height);
    ctx.fillStyle = '#314453';
    ctx.lineWidth = 1;
    for (let x = 0; x < width; x += width / 10) ctx.fillRect(x, 0, 1, height);
    const top = Math.max(sample.peak ?? 0, ...points.map(p => p.score ?? 0));
    if (!(top > 0)) return;
    const y = score => height - 8 - (height - 16) * score / top;
    if (sample.peak > 0) {
      ctx.setLineDash([9, 6]);
      ctx.strokeStyle = '#f5bc63';
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.moveTo(0, y(sample.peak));
      ctx.lineTo(width, y(sample.peak));
      ctx.stroke();
      ctx.setLineDash([]);
    }
    ctx.lineWidth = 3;
    ctx.strokeStyle = ctx.fillStyle = '#69e8cb';
    ctx.beginPath();
    let previous = null;
    for (const point of points) {
      if (!Number.isFinite(point.score)) {
        previous = null;
        continue;
      }
      const x = width - 5 - (time - point.time) * (width - 10) / 10000;
      const row = y(point.score);
      // Leave holes across missing samples, including at a one-Hz preview rate.
      const joined = !point.gap && previous !== null && point.time - previous <= Math.max(175, 1500 / target);
      if (joined) ctx.lineTo(x, row);
      else ctx.moveTo(x, row);
      if (!joined || target <= 5 || point.time === time) ctx.fillRect(x - 3, row - 3, 6, 6);
      previous = point.time;
    }
    ctx.stroke();
  }
}

export class FocusPanel {
  history = new FocusHistory();
  detail = $('focus-loupe');
  authority = {};

  constructor(stage, send) {
    this.stage = stage;
    this.send = send;
    this.boxes = new Map();
    this.panel = $('focus');
    this.enable = $('focus-enabled');
    this.reset = $('focus-reset');
    this.problem = $('focus-problem');
    $('focus-zoom').addEventListener('change', () => this.magnify());
    stage.element.addEventListener('pointerdown', event => {
      this.tap = null;
      if (event.button !== 0 || this.panel.hidden || event.target !== this.card?.canvas
          || !this.box.isConnected || this.pending || !this.authority || this.reason) return;
      this.tap = {id: event.pointerId, x: event.clientX, y: event.clientY,
        card: this.card, target: this.active, authority: this.authority};
    }, true);
    stage.element.addEventListener('pointerup', event => this.centre(event));
    this.enable.addEventListener('change', () => {
      this.change(this.enable.checked ? this.preferred() : null);
    });
    this.reset.addEventListener('click', () => this.change(this.active.region, true));

    const box = document.createElement('div');
    box.className = 'focus-box';
    box.tabIndex = 0;
    box.ariaLabel = 'Focus region. Arrow keys move, Shift and arrow keys resize.';
    for (const corner of ['nw', 'ne', 'sw', 'se']) {
      const handle = document.createElement('span');
      handle.dataset.corner = corner;
      box.append(handle);
    }
    this.box = box;
    box.addEventListener('pointerdown', event => this.start(event));
    box.addEventListener('pointermove', event => this.move(event));
    box.addEventListener('pointerup', event => this.end(event));
    box.addEventListener('lostpointercapture', event => this.cancel(event));
    box.addEventListener('click', event => event.stopPropagation());
    box.addEventListener('keydown', event => this.key(event));
  }

  centre(event) {
    const tap = this.tap;
    this.tap = null;
    if (!tap || tap.id !== event.pointerId || this.panel.hidden || tap.card !== this.card
        || !this.card.isFresh || tap.target !== this.active || tap.authority !== this.authority
        || this.pending || this.reason || !this.box.isConnected
        || Math.hypot(event.clientX - tap.x, event.clientY - tap.y) > 3) return;
    this.place();
    const rect = this.box.getBoundingClientRect();
    const dx = Math.round((tap.x - rect.left - rect.width / 2) / this.sx);
    const dy = Math.round((tap.y - rect.top - rect.height / 2) / this.sy);
    const [x, y, w, h] = upright(this.card.camera, this.region);
    const centreX = x + w / 2 + dx;
    const centreY = y + h / 2 + dy;
    if (centreX < 0 || centreX >= this.card.width || centreY < 0 || centreY >= this.card.height) return;
    this.change(move(this.card, this.region, '', dx, dy));
  }

  magnify() {
    this.detail.style.transform = `scale(${Number($('focus-zoom').value) / devicePixelRatio})`;
  }

  /** Copy while the matching bitmap is live. The connection closes it after draw. */
  showDetail(sample) {
    const canvas = this.detail;
    const bitmap = sample?.loupe;
    if (!bitmap) {
      this.shownSample = null;
      canvas.hidden = true;
      return;
    }
    if (this.shownSample === sample) return;
    canvas.hidden = true;
    if (!bitmap.width || !bitmap.height) return;
    const turn = this.card.camera.turn_clockwise;
    const width = turn % 180 ? bitmap.height : bitmap.width;
    const height = turn % 180 ? bitmap.width : bitmap.height;
    if (canvas.width !== width || canvas.height !== height) Object.assign(canvas, {width, height});
    const ctx = canvas.getContext('2d', {alpha: false});
    ctx.setTransform(1, 0, 0, 1, width / 2, height / 2);
    ctx.rotate(turn * Math.PI / 180);
    ctx.imageSmoothingEnabled = false;
    ctx.drawImage(bitmap, -bitmap.width / 2, -bitmap.height / 2);
    this.shownSample = sample;
    this.magnify();
    canvas.hidden = false;
  }

  authorize(authority) {
    if (authority === this.authority) return;
    this.authority = authority;
    this.cancelChanges();
    this.box.inert = !authority;
    this.render();
  }

  cancelChanges() {
    this.stopDrag();
    this.tap = null;
    this.box.blur();
    this.pending = null;
    // Keep requests serial, but ignore the old reply even if control returns.
    if (this.sending) this.sending.cancelled = true;
    this.problem.textContent = '';
  }

  update({generation, version, focus, target_rate_hz}) {
    this.rate = target_rate_hz || 30;
    if (this.generation !== generation) {
      this.generation = generation;
      this.version = 0;
      this.boxes.clear();
      this.history.reset();
      this.showDetail(null);
      this.card = this.active = null;
      this.cancelChanges();
    }
    this.accept(version, focus);
  }

  /** A delayed POST reply must never replace a newer live state. */
  accept(version, focus) {
    if (!focus || version < this.version) return;
    this.version = version;
    const {revision, camera, region} = focus;
    if (this.active && BigInt(revision) <= BigInt(this.active.revision)) return;
    // Only a newer focus revision settles a lost reply. Recorder status and
    // display changes also advance the page version.
    this.problem.textContent = '';
    this.stopDrag();
    const box = region && [region.x, region.y, region.width, region.height];
    this.history.reset();
    this.showDetail(null);
    this.active = {revision, camera, region: box};
    if (box) this.boxes.set(camera, box);
  }

  preferred() {
    return this.boxes.get(this.stage.selected) ?? initial(this.card);
  }

  get target() {
    return this.pending ?? this.active;
  }

  select(reason) {
    this.reason = reason;
    if (reason) this.stopDrag();
    const card = this.stage.selectedCard;
    if (card !== this.card) {
      const follow = this.target?.region && this.target.camera === this.card?.camera.name;
      this.card = card;
      this.stopDrag();
      this.problem.textContent = '';
      if (follow && this.authority && !this.panel.hidden && !reason && this.canMeasure()) {
        this.change(this.preferred());
      }
    }
    this.render();
  }

  canMeasure() {
    return this.card && Math.min(this.card.width, this.card.height) >= MIN_SIDE;
  }

  change(region, reset = false) {
    if (!this.authority) return;
    const camera = this.stage.selected;
    this.pending = {camera, region, reset, authority: this.authority};
    this.problem.textContent = '';
    this.render();
    if (!this.sending) this.sendChanges();
  }

  /** Coalesce repeated keys. Never retry a stale edit on another tab's region. */
  async sendChanges() {
    while (this.pending) {
      const change = this.pending;
      this.sending = change;
      const {camera, region, reset, authority} = change;
      const {revision} = this.active;
      try {
        const {version, focus} = await this.send({
          revision, camera, enabled: Boolean(region), reset,
          ...(region && {region: region.join()}),
        }, authority);
        if (change.cancelled) continue;
        if (!focus) throw Error('the answer is incomplete');
        this.accept(version, focus);
        // A newer change from another viewer also retires any keys queued
        // against the old region. Never replay them on the new selection.
        if (focus.revision !== this.active.revision || this.pending === change) this.pending = null;
      } catch (error) {
        if (change.cancelled) continue;
        if (this.active.revision === revision) {
          const outcome = error.refused ? 'refused' : 'unconfirmed';
          this.problem.textContent = `Focus change ${outcome}. ${error.message}`;
        }
        this.pending = null;
      }
    }
    this.sending = null;
    this.render();
  }

  render() {
    const camera = this.stage.selected;
    const target = this.target;
    const selected = target?.camera === camera && target?.region;
    const region = this.drag?.region ?? selected;
    const changed = region !== this.region || this.step !== this.card?.step;
    this.region = region;
    this.step = this.card?.step;
    if (this.panel.hidden || !this.region || !this.card || this.card.canvas.hidden || this.card.taken === null) {
      this.stopDrag();
      this.box.remove();
    } else if (changed || this.box.parentNode !== this.card.view) {
      if (this.box.parentNode !== this.card.view) this.card.view.append(this.box);
      this.place();
    }
    this.enable.checked = Boolean(selected);
    this.enable.disabled = Boolean(!this.authority || this.pending || !this.active || this.reason || !this.canMeasure());
    this.reset.disabled = this.enable.disabled || !selected;
    if (this.panel.hidden) return;
    $('focus-camera').textContent = camera ?? '';
    const other = target?.camera;
    const status = $('focus-state');
    const text = this.reason ?? (!this.canMeasure() ? 'Needs at least 8 × 8 pixels'
      : this.pending ? 'Applying…' : !selected && other ? `Measuring ${other}` : '');
    if (status.textContent !== text) status.textContent = text;
    const [x, y, w, h] = this.region || [];
    $('focus-region').textContent = this.region ? `${w} × ${h} at (${x}, ${y})` : '';

    // The sample belongs to the image on this card, never to the last POST.
    const card = this.card;
    const fresh = selected && !this.pending && !this.drag && !this.reason && card?.isFresh
      && card.focus?.revision === this.active.revision;
    const sample = fresh ? card.focus : null;
    this.showDetail(sample);
    this.history.update(sample, this.rate);
    $('focus-sweep').textContent = sample?.quality === 'reliable' ? guidance[sample.sweep] ?? '' : '';
    const score = sample?.score;
    const peak = sample?.peak;
    $('focus-score').textContent = value(score);
    $('focus-peak').textContent = value(peak);
    $('focus-ratio').textContent = Number.isFinite(sample?.relative_percent)
      ? `${sample.relative_percent.toFixed(1)}%` : '—';
    $('focus-age').textContent = sample ? `${Math.round(performance.now() - card.taken)} ms` : '—';
    $('focus-quality').textContent = sample ? quality[sample.quality] ?? 'Unknown quality'
      : selected && !this.reason ? 'Waiting for a fresh sample' : '';
    $('focus-quality').toggleAttribute('data-warning', Boolean(sample && sample.quality !== 'reliable'));
  }

  /** Match the contained bitmap in Fit and the scrolling canvas at 1:1. */
  place() {
    if (!this.box.isConnected) return;
    const {view, canvas, camera, width, height} = this.card;
    const frame = view.getBoundingClientRect();
    const rect = canvas.getBoundingClientRect();
    const scale = Math.min(rect.width / canvas.width, rect.height / canvas.height);
    const w = canvas.width * scale;
    const h = canvas.height * scale;
    const left = rect.left - frame.left + view.scrollLeft + (rect.width - w) / 2;
    const top = rect.top - frame.top + view.scrollTop + (rect.height - h) / 2;
    // Never reinterpret motion that began at another magnification.
    if (this.drag && (this.sx !== w / width || this.sy !== h / height)) {
      this.region = this.drag.original;
      this.stopDrag();
    }
    const [x, y, columns, rows] = upright(camera, this.region);
    this.sx = w / width;
    this.sy = h / height;
    Object.assign(this.box.style, {
      left: `${left + x * this.sx}px`, top: `${top + y * this.sy}px`,
      width: `${columns * this.sx}px`, height: `${rows * this.sy}px`,
    });
  }

  start(event) {
    event.stopPropagation();
    if (!this.authority || event.button !== 0 || this.drag || this.pending || this.reason || !this.sx || !this.sy) return;
    this.box.focus({preventScroll: true});
    this.box.setPointerCapture(event.pointerId);
    this.drag = {event, original: this.region, region: this.region};
    this.render();
  }

  move(event) {
    if (event.pointerId !== this.drag?.event.pointerId) return;
    const {event: start, original} = this.drag;
    const dx = Math.round((event.clientX - start.clientX) / this.sx);
    const dy = Math.round((event.clientY - start.clientY) / this.sy);
    this.drag.region = move(this.card, original, start.target.dataset.corner ?? '', dx, dy);
    this.render();
  }

  end(event) {
    if (event.pointerId !== this.drag?.event.pointerId) return;
    this.move(event);
    if (!this.drag) return; // A resize can cancel the drag during the final move.
    const {original, region} = this.drag;
    this.stopDrag();
    if (region.join() !== original.join()) this.change(region);
    else this.render();
  }

  stopDrag() {
    if (!this.drag) return;
    const {event} = this.drag;
    this.drag = null;
    if (this.box.hasPointerCapture(event.pointerId)) this.box.releasePointerCapture(event.pointerId);
  }

  cancel(event) {
    if (event.pointerId !== this.drag?.event.pointerId) return;
    this.stopDrag();
    this.render();
  }

  key(event) {
    const direction = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[event.key];
    if (!this.authority || !direction || this.drag || this.reason) return;
    event.preventDefault();
    event.stopPropagation();
    const region = move(this.card, this.region, event.shiftKey ? 'se' : '', ...direction);
    if (region.join() !== this.region.join()) this.change(region);
  }
}
