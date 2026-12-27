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
  const step = Math.max(1, Math.round(range.step ?? 1));
  const last = Math.floor((Math.min(range.highest, end) - range.lowest) / step);
  const index = Math.round((value - range.lowest) / step);
  return last < 0 ? NaN : range.lowest + Math.max(0, Math.min(last, index)) * step;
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

export class Region {
  constructor(canvas, hint, edit, refresh) {
    this.canvas = canvas;
    this.hint = hint;
    this.edit = edit;
    canvas.addEventListener('pointerdown', event => {
      refresh();
      if (!this.enabled || event.button !== 0 || !event.isPrimary) return;
      canvas.setPointerCapture(event.pointerId);
      this.drag = {id: event.pointerId, start: this.point(event)};
    });
    canvas.addEventListener('pointermove', event => {
      if (this.drag?.id !== event.pointerId) return;
      this.drag.rect = this.rectangle(event);
      this.paint();
    });
    canvas.addEventListener('pointerup', event => {
      // The selected card, generation, lease or view can change mid-drag.
      refresh();
      if (this.drag?.id !== event.pointerId) return;
      const rect = this.rectangle(event);
      this.drag = null;
      if (rect) this.edit(rect);
      this.paint();
    });
    canvas.addEventListener('lostpointercapture', () => {
      this.drag = null;
      if (!canvas.hidden) this.paint();
    });
  }

  point(event) {
    const box = this.canvas.getBoundingClientRect();
    const scale = (offset, side, count) => Math.round(Math.max(0, Math.min(offset / side, 1)) * count);
    return [scale(event.clientX - box.left, box.width, this.columns),
      scale(event.clientY - box.top, box.height, this.rows)];
  }

  rectangle(event) {
    const [x, y] = this.drag.start;
    const [a, b] = this.point(event);
    if (a === x || b === y) return null;
    const shown = [Math.min(x, a), Math.min(y, b), Math.abs(x - a), Math.abs(y - b)];
    const stored = upright(shown, this.columns, this.rows, (360 - this.turn) % 360);
    const rect = fit(stored, this.limits);
    return rect.every(Number.isFinite) ? rect : null;
  }

  update(card, status, fields, editable, confirmedAt) {
    const {canvas} = this;
    const name = fields.selected;
    const limits = status.limits.cameras[name];
    const applied = status.applied.cameras[name];
    if (card !== this.card || !editable || this.version !== status.version.number) this.drag = null;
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
      && card.taken > confirmedAt && !card.isMissing && !card.element.hasAttribute('data-stale');
    canvas.hidden = !known;
    if (!known) {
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
    Object.assign(this, {width, height, turn, columns, rows, roi, draft: fields.region});
    const scale = Math.min(640 / columns, 400 / rows);
    const w = Math.max(1, Math.round(columns * scale));
    const h = Math.max(1, Math.round(rows * scale));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
    this.enabled = editable;
    canvas.toggleAttribute('data-editable', this.enabled);
    this.note(`Sensor ${width} × ${height} · current view ${turn}° clockwise. `
      + (previewing ? '' : 'Hatching is outside the live image. ')
      + 'Yellow marks the edit in the current camera coordinates.'
      + (editable ? ' Drag to fit the nearest camera steps.' : ''));
    this.paint();
  }

  note(text) {
    if (this.hint.textContent !== text) this.hint.textContent = text;
  }

  paint() {
    const {canvas, columns, rows} = this;
    const ctx = canvas.getContext('2d');
    const onScreen = region => upright(region, this.width, this.height, this.turn)
      .map((value, index) => value * (index % 2 ? canvas.height / rows : canvas.width / columns));
    ctx.fillStyle = '#273241';
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.strokeStyle = '#435166';
    ctx.lineWidth = 2;
    ctx.beginPath();
    for (let x = -canvas.height; x < canvas.width; x += 16) {
      ctx.moveTo(x, canvas.height);
      ctx.lineTo(x + canvas.height, 0);
    }
    ctx.stroke();
    ctx.drawImage(this.card.canvas, ...onScreen(this.roi));
    const region = this.drag?.rect ?? this.draft;
    if (!region.every(Number.isFinite) || region[2] <= 0 || region[3] <= 0) return;
    const box = onScreen(region);
    ctx.strokeStyle = '#1b2029';
    ctx.lineWidth = 7;
    ctx.strokeRect(...box);
    ctx.strokeStyle = '#ffd24a';
    ctx.lineWidth = 4;
    ctx.strokeRect(...box);
  }
}
