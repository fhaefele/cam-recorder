// The camera has already reflected its readout coordinates. Only the display
// rotation remains, as in tuning::region. All rectangles are half-open.
function upright([x, y, w, h], width, height, turn) {
  const right = width - x - w;
  const below = height - y - h;
  return {
    0: [x, y, w, h],
    90: [below, x, h, w],
    180: [right, below, w, h],
    270: [y, right, h, w],
  }[turn];
}

function nearest(value, range, end = range.highest) {
  const increment = step(range);
  const last = Math.floor((Math.min(range.highest, end) - range.lowest) / increment);
  const index = Math.round((value - range.lowest) / increment);
  return last < 0 ? NaN : range.lowest + Math.max(0, Math.min(last, index)) * increment;
}

function fit([x, y, w, h], limits) {
  const width = nearest(w, limits.width);
  const height = nearest(h, limits.height);
  const left = nearest(x, limits.offset_x, limits.width.highest - width);
  const top = nearest(y, limits.offset_y, limits.height.highest - height);
  return [left, top, width, height];
}

function matches(camera, applied, roi) {
  return camera.turn_clockwise === applied.orientation_degrees
    && camera.settings.reverse_horizontal === applied.reverse_horizontal
    && camera.settings.reverse_vertical === applied.reverse_vertical
    && camera.width === roi[2] && camera.height === roi[3]
    && roi.every((value, i) => value === camera.settings.roi[i]);
}

const $ = id => document.getElementById(id);
const same = (left, right) => left.every((value, i) => Object.is(value, right[i]));
const clamp = (value, high) => Math.max(0, Math.min(high, value));
const step = range => Math.max(1, Math.round(range.step ?? 1));

function inside([x, y, w, h], [a, b]) {
  return a >= x && a < x + w && b >= y && b < y + h;
}

function corners([x, y, w, h]) {
  return [[x, y], [x + w, y], [x, y + h], [x + w, y + h]];
}

// The display is a window onto the existing overview. Never allocate a
// sensor-sized image or ask the recorder for a new view to magnify it.
class View {
  constructor(canvas, repaint) {
    this.canvas = canvas;
    this.frame = $('region-frame');
    this.dialog = $('region-dialog');
    this.repaint = repaint;
    this.reset();
    $('expand-region').addEventListener('click', () => this.expand(!this.dialog.open));
    this.dialog.addEventListener('cancel', event => {
      event.preventDefault();
      this.expand(false);
    });
    $('region-fit').addEventListener('click', () => this.zoom(1));
    $('region-pixels').addEventListener('click', () => this.zoom(1 / this.fit));
    $('region-in').addEventListener('click', () => this.zoom(this.factor * 2));
    $('region-out').addEventListener('click', () => this.zoom(this.factor / 2));
    // Disabling a focused control can send the next key to the document
    // body. Keep Live shortcuts out of the modal even after that happens.
    document.addEventListener('keydown', event => {
      if (this.dialog.open) {
        event.stopPropagation();
        if (event.key === 'Escape') {
          event.preventDefault();
          this.expand(false);
          return;
        }
      }
      if (event.key !== '+' && event.key !== '-') return;
      if (event.altKey || event.ctrlKey || event.metaKey || event.defaultPrevented) return;
      if (!this.dialog.open && !$('region-editor').contains(event.target)) return;
      event.preventDefault();
      this.zoom(this.factor * (event.key === '+' ? 2 : 0.5));
    });
    canvas.addEventListener('wheel', event => {
      if (event.ctrlKey || (!this.dialog.open && document.activeElement !== canvas)) return;
      event.preventDefault();
      this.zoom(this.factor * (event.deltaY < 0 ? 2 : 0.5), event);
    }, {passive: false});
    new ResizeObserver(repaint).observe(this.frame);
  }

  reset() {
    this.factor = 1;
    this.x = this.y = 0;
  }

  expand(open) {
    if (open) {
      this.dialog.append($('region-editor'));
      this.dialog.showModal();
    } else {
      this.dialog.close();
      this.dialog.before($('region-editor'));
    }
    $('expand-region').textContent = open ? 'Done' : 'Expand';
    this.reset();
    this.repaint();
    this.canvas.focus({preventScroll: true});
  }

  zoom(factor, event) {
    if (!this.fit) return;
    const box = this.canvas.getBoundingClientRect();
    const x = event ? event.clientX - box.left : box.width / 2;
    const y = event ? event.clientY - box.top : box.height / 2;
    const previous = this.factor;
    this.factor = Math.min(this.maximum, Math.max(this.minimum, factor));
    // Keep the pixel under the pointer in the same place.
    this.x = (this.x + x) * this.factor / previous - x;
    this.y = (this.y + y) * this.factor / previous - y;
    this.repaint();
  }

  layout(columns, rows) {
    const {canvas, frame} = this;
    this.fit = Math.min(frame.clientWidth / columns, frame.clientHeight / rows);
    if (!this.fit) return false;
    // A small sensor can fit at more than one screen pixel per sensor pixel.
    this.minimum = Math.min(1, 1 / this.fit);
    this.maximum = Math.max(1, 16 / this.fit);
    this.factor = Math.min(this.maximum, Math.max(this.minimum, this.factor));
    const focused = document.activeElement;
    const more = $('region-in'), less = $('region-out');
    more.disabled = this.factor >= this.maximum;
    less.disabled = this.factor <= this.minimum;
    // Keep subsequent zoom keys local in the inline editor too.
    if ((focused === more || focused === less) && focused.disabled) {
      canvas.focus({preventScroll: true});
    }
    this.scale = this.fit * this.factor;
    this.width = Math.min(this.fit, this.scale) * columns;
    this.height = Math.min(this.fit, this.scale) * rows;
    canvas.style.width = this.width + 'px';
    canvas.style.height = this.height + 'px';
    this.x = clamp(this.x, this.scale * columns - this.width);
    this.y = clamp(this.y, this.scale * rows - this.height);
    const density = Math.min(devicePixelRatio, 2048 / this.width, 1536 / this.height);
    const width = Math.max(1, Math.round(this.width * density));
    const height = Math.max(1, Math.round(this.height * density));
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    return true;
  }
}

export class Region {
  constructor(canvas, hint, edit, refresh) {
    this.canvas = canvas;
    this.hint = hint;
    this.edit = edit;
    this.refresh = refresh;
    this.view = new View(canvas, () => {
      this.drag = null;
      if (!canvas.hidden) this.paint();
    });
    for (const [id, source] of [['cancel-region', 'staged'], ['applied-region', 'applied']]) {
      $(id).addEventListener('click', () => {
        refresh();
        if (!$(id).disabled) this.edit(this[source]);
      });
    }
    canvas.addEventListener('pointerdown', event => this.start(event));
    canvas.addEventListener('pointermove', event => {
      if (!this.drag) {
        canvas.style.cursor = this.enabled ? this.hit(event).cursor : '';
        return;
      }
      if (this.drag.id !== event.pointerId) return;
      this.drag.rect = this.rectangle(event);
      this.paint();
    });
    canvas.addEventListener('pointerup', event => {
      // The selected card, generation, lease or view can change mid-drag.
      refresh();
      if (this.drag?.id !== event.pointerId) return;
      const rect = this.rectangle(event);
      this.drag = null;
      if (rect && !same(rect, this.draft)) this.edit(rect);
      this.paint();
    });
    const cancel = () => {
      this.drag = null;
      if (!canvas.hidden) this.paint();
    };
    canvas.addEventListener('lostpointercapture', cancel);
    canvas.addEventListener('pointercancel', cancel);
    canvas.addEventListener('keydown', event => this.key(event));
    canvas.addEventListener('keyup', event => {
      if (event.code === 'Space') this.space = false;
    });
    canvas.addEventListener('blur', () => {
      this.space = false;
      cancel();
    });
  }

  // Both edits and limits use sensor coordinates. Only display and pointer
  // positions are rotated, even when a camera reverses one or both axes.
  point(event) {
    const box = this.canvas.getBoundingClientRect();
    const {x, y, scale} = this.view;
    const a = clamp(Math.round((event.clientX - box.left + x) / scale), this.columns);
    const b = clamp(Math.round((event.clientY - box.top + y) / scale), this.rows);
    return upright([a, b, 0, 0], this.columns, this.rows, (360 - this.turn) % 360);
  }

  screen(region) {
    const {x, y, scale} = this.view;
    const [left, top, w, h] = upright(region, this.width, this.height, this.turn);
    return [left * scale - x, top * scale - y, w * scale, h * scale];
  }

  hit(event) {
    if (event.button === 1 || this.space) return {pan: true, cursor: 'grab'};
    if (!event.shiftKey && this.draft.every(Number.isFinite)) {
      const box = this.canvas.getBoundingClientRect();
      const a = event.clientX - box.left;
      const b = event.clientY - box.top;
      // A small region can put several handles within reach of the pointer.
      let nearest = Infinity, corner;
      for (const [i, [x, y]] of corners(this.draft).entries()) {
        const [u, v] = this.screen([x, y, 0, 0]);
        if (Math.abs(u - a) > 8 || Math.abs(v - b) > 8) continue;
        const distance = Math.hypot(u - a, v - b);
        if (distance < nearest) {
          nearest = distance;
          corner = i;
        }
      }
      if (corner !== undefined) {
        const diagonal = (corner === 0 || corner === 3) === (this.turn % 180 === 0);
        return {corner, cursor: diagonal ? 'nwse-resize' : 'nesw-resize'};
      }
      // A full sensor cannot move. Dragging inside it starts a new region.
      if ((this.draft[2] < this.width || this.draft[3] < this.height)
          && inside(this.draft, this.point(event))) return {move: true, cursor: 'move'};
    }
    return {cursor: 'crosshair'};
  }

  start(event) {
    this.refresh();
    if (!this.enabled || this.drag || ![0, 1].includes(event.button) || !event.isPrimary) return;
    event.preventDefault();
    this.canvas.focus({preventScroll: true});
    this.canvas.setPointerCapture(event.pointerId);
    this.drag = {id: event.pointerId, start: this.point(event), ...this.hit(event),
      x: event.clientX + this.view.x, y: event.clientY + this.view.y};
  }

  rectangle(event) {
    const {start: [x, y], pan, corner, move} = this.drag;
    if (pan) {
      this.view.x = this.drag.x - event.clientX;
      this.view.y = this.drag.y - event.clientY;
      return null;
    }
    const [a, b] = this.point(event);
    const dx = a - x, dy = b - y;
    let [left, top, w, h] = this.draft;
    if (!dx && !dy) return null;
    if (move) {
      left += dx;
      top += dy;
    } else if (corner !== undefined) {
      if (corner % 2) w += dx;
      else {
        const shift = Math.min(dx, w - this.limits.width.lowest);
        left += shift;
        w -= shift;
      }
      if (corner >= 2) h += dy;
      else {
        const shift = Math.min(dy, h - this.limits.height.lowest);
        top += shift;
        h -= shift;
      }
    } else {
      if (!dx || !dy) return null;
      [left, top, w, h] = [Math.min(x, a), Math.min(y, b), Math.abs(dx), Math.abs(dy)];
    }
    const rect = fit([left, top, w, h], this.limits);
    return rect.every(Number.isFinite) ? rect : null;
  }

  key(event) {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    if (event.code === 'Space') {
      event.preventDefault();
      this.space = true;
      return;
    }
    const direction = {ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1]}[event.key];
    if (!direction) return;
    event.preventDefault();
    this.refresh();
    if (!this.enabled || this.drag || !this.draft.every(Number.isFinite)) return;
    const [dx, dy] = upright([...direction, 0, 0], 0, 0, (360 - this.turn) % 360);
    const index = (event.shiftKey ? 2 : 0) + (dx ? 0 : 1);
    const range = this.limits[['offset_x', 'offset_y', 'width', 'height'][index]];
    const rect = [...this.draft];
    rect[index] += (dx || dy) * step(range);
    const fitted = fit(rect, this.limits);
    if (fitted.every(Number.isFinite) && !same(fitted, this.draft)) this.edit(fitted);
  }

  update(card, status, fields, editable, confirmedAt) {
    const {canvas} = this;
    const name = fields.selected;
    const limits = status.limits.cameras[name];
    const applied = status.applied.cameras[name];
    const changedCamera = card !== this.card;
    const draft = fields.region;
    if (changedCamera || !editable || this.version !== status.version.number
        || (this.drag && !same(this.draft, draft))) this.drag = null;
    if (changedCamera) this.view.reset();
    this.staged = status.draft.cameras[name].roi;
    this.applied = applied.roi;
    $('cancel-region').disabled = !editable || same(draft, this.staged);
    $('applied-region').disabled = !editable || same(draft, this.applied);
    this.version = status.version.number;
    this.card = card;
    this.limits = limits;
    // Fit can still be showing a padded 1:1 crop while a new image arrives.
    // A changed reversal moves the sensor coordinates with the image.
    // Old pixels can no longer locate a draft in that coordinate system.
    const changed = fields.reversalChanged(applied);
    const previewing = status.cameras.state === 'Previewing';
    const target = status.cameras.camera;
    const available = previewing ? target === name && editable : status.cameras.state === 'Verified';
    const roi = previewing && limits ? [0, 0, limits.width.highest, limits.height.highest] : applied.roi;
    const known = limits && !changed && available && card?.camera.name === name
      && matches(card.camera, applied, roi) && !card.isNative && card.showsWholeImage && !card.canvas.hidden
      && card.taken > confirmedAt && card.isFresh;
    canvas.hidden = this.view.frame.hidden = $('region-tools').hidden = !known;
    if (!known) {
      if (this.view.dialog.open) this.view.expand(false);
      $('region-size').textContent = '';
      this.enabled = false;
      canvas.removeAttribute('data-editable');
      this.drag = null;
      const reason = previewing && target !== name ? `Select ${target} to frame the full sensor.`
        : previewing && !editable ? 'Full sensor editing requires control and current settings.'
        : changed ? 'Apply or undo the reversal before drawing.'
        : !limits ? 'Sensor size unknown.' : card?.isNative
        ? 'Use Fit to draw a region.' : 'Waiting for a live image with verified settings.';
      this.note(reason + ' You can enter the region in sensor pixels.');
      return;
    }
    const width = limits.width.highest;
    const height = limits.height.highest;
    const turn = applied.orientation_degrees;
    const [columns, rows] = turn % 180 ? [height, width] : [width, height];
    if (this.width !== width || this.height !== height || this.turn !== turn) {
      this.view.reset();
      this.drag = null;
    }
    Object.assign(this, {width, height, turn, columns, rows, roi, draft});
    this.enabled = editable;
    canvas.toggleAttribute('data-editable', this.enabled);
    canvas.tabIndex = editable ? 0 : -1;
    this.note(`Sensor ${width} × ${height} · current view ${turn}° clockwise. `
      + (previewing ? '' : 'Hatching is outside the live image. ')
      + 'Zoom scales the preview. '
      + (editable ? 'Drag the yellow box or a corner. Shift+drag draws a new box. '
        + 'Arrows move, Shift+arrows resize. Space+drag pans.' : 'Yellow marks the draft.'));
    this.paint();
  }

  note(text) {
    if (this.hint.textContent !== text) this.hint.textContent = text;
  }

  paint() {
    const {canvas, view} = this;
    if (!view.layout(this.columns, this.rows)) return;
    const ctx = canvas.getContext('2d');
    ctx.setTransform(canvas.width / view.width, 0, 0, canvas.height / view.height, 0, 0);
    ctx.fillStyle = '#273241';
    ctx.fillRect(0, 0, view.width, view.height);
    ctx.strokeStyle = '#435166';
    ctx.lineWidth = 2;
    ctx.beginPath();
    for (let x = -view.height; x < view.width; x += 16) {
      ctx.moveTo(x, view.height);
      ctx.lineTo(x + view.height, 0);
    }
    ctx.stroke();
    ctx.drawImage(this.card.canvas, ...this.screen(this.roi));
    const region = this.drag?.rect ?? this.draft;
    const [x, y, w, h] = region;
    const valid = region.every(Number.isFinite) && w > 0 && h > 0;
    const size = valid ? `${w} × ${h} at (${x}, ${y}) · ${this.card.camera.name}` : '';
    if ($('region-size').textContent !== size) $('region-size').textContent = size;
    if (!valid) return;
    const box = this.screen(region);
    ctx.strokeStyle = '#1b2029';
    ctx.lineWidth = 4;
    ctx.strokeRect(...box);
    ctx.strokeStyle = '#ffd24a';
    ctx.lineWidth = 2;
    ctx.strokeRect(...box);
    if (!this.enabled) return;
    ctx.fillStyle = '#1b2029';
    for (const [a, b] of corners(box)) {
      ctx.fillRect(a - 5, b - 5, 10, 10);
      ctx.strokeRect(a - 5, b - 5, 10, 10);
    }
  }
}
