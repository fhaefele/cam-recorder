// How the images of the selected camera are shown. The settings hold for all
// pages, so the recorder keeps them.

const DEFAULTS = {
  hdrEnabled: false, hdrLevel: 5,
  claheEnabled: false, clipLimit: 3, tileGridSize: 8,
  clipping: false, edges: false,
  edgeSensitivity: 'auto', edgeColor: 'green', edgeMode: 'overlay',
};
const HISTOGRAM_COLOUR = '#9ccdf5';

export class DisplayPanel {
  authority = {};

  /** `send(camera, settings, authority)` returns the version of the state that has them. */
  constructor({form, camera, histogram, problem, progress, autoHdr, autoClahe, reset}, send) {
    Object.assign(this, {form, cameraName: camera, histogram, problem, progress, autoHdr, autoClahe, send});
    this.camera = null;
    /** By camera, as the recorder has them. */
    this.known = {};
    this.version = 0;
    /** By camera, what the recorder does not have yet. */
    this.wanted = new Map();
    this.isSending = false;
    /** The state that has the last change, and the one that the images are of. */
    this.accepted = this.shown = 0;
    this.clip = form.elements.clipNumber;
    this.clip.addEventListener('blur', () => this.write());
    form.addEventListener('submit', event => event.preventDefault());
    // A native slider can still be held when a different lease takes effect.
    form.addEventListener('pointerdown', event => {
      if (event.target.type === 'range') this.drag = {control: event.target, id: event.pointerId};
    });
    const release = event => {
      if (event.pointerId === this.drag?.id) this.drag = null;
    };
    for (const name of ['pointerup', 'pointercancel']) window.addEventListener(name, release, true);
    form.addEventListener('input', event => {
      if (!this.authority || (this.drag?.cancelled && this.drag.control === event.target)) {
        this.write();
        return;
      }
      if (event.target === this.clip) {
        const value = this.clip.valueAsNumber;
        if (!Number.isFinite(value)) return;
        // The range control enforces the supported bounds.
        form.elements.clipLimit.value = Math.round(value);
      }
      const {switch: name} = event.target.dataset;
      if (name) form.elements[name].checked = true;
      this.change(this.read());
    });
    autoHdr.addEventListener('click', () => this.setAutoHdr());
    autoClahe.addEventListener('click', () => {
      this.change({...this.read(), claheEnabled: Boolean(this.recommendation), ...this.recommendation});
    });
    reset.addEventListener('click', () => this.change({...DEFAULTS}));
  }

  authorize(authority) {
    if (authority === this.authority) return;
    this.authority = authority;
    this.cancelChanges();
    for (const control of this.form.querySelectorAll('input, select, button')) {
      control.disabled = !authority;
    }
    this.updateAutoButtons();
    this.write();
  }

  cancelChanges() {
    this.wanted.clear();
    if (this.drag) this.drag.cancelled = true;
    if (this.form.contains(document.activeElement)) document.activeElement.blur();
    this.problem.textContent = '';
  }

  clear() {
    this.cancelChanges();
    this.source(null);
    this.accepted = this.shown = 0;
  }

  select(camera) {
    if (this.camera === camera) return;
    // Another viewer can change cameras during a drag without taking control.
    // Keep edits already queued for the original camera.
    if (this.drag) this.drag.cancelled = true;
    this.clip.blur();
    this.camera = camera;
    this.cameraName.textContent = camera;
    this.source(null);
    this.write();
  }

  /** Takes over what this or another page has set. */
  update(display, version) {
    if (version < this.version) return;
    this.version = version;
    if (JSON.stringify(display) !== JSON.stringify(this.known)) this.accepted = version;
    this.known = display;
    this.write();
  }

  change(settings) {
    if (!this.camera || !this.authority) return;
    this.wanted.set(this.camera, {settings, authority: this.authority});
    this.write();
    this.sendAll();
  }

  /** One request at a time, so that the last change wins. */
  async sendAll() {
    if (this.isSending) return;
    this.isSending = true;
    this.problem.textContent = '';
    while (this.wanted.size) {
      const [camera, change] = this.wanted.entries().next().value;
      const {settings, authority} = change;
      try {
        const version = await this.send(camera, settings, authority);
        // A takeover or camera replacement also discards the outstanding reply.
        if (this.wanted.get(camera) !== change) continue;
        // The live answers may already have brought another page's later change.
        this.update({...this.known, [camera]: settings}, version);
      } catch (error) {
        if (this.wanted.get(camera) === change) {
          this.problem.textContent = `The change was not accepted: ${error.message}`;
        }
      }
      if (this.wanted.get(camera) === change) this.wanted.delete(camera);
    }
    this.isSending = false;
    this.write();
  }

  /** Images with the settings of this version of the state are on the screen. */
  drawn(version) {
    this.shown = version;
    this.showProgress();
  }

  /** Until then the images do not look as the settings say. */
  showProgress() {
    this.progress.textContent = this.wanted.size || this.accepted > this.shown ? 'Applying to the images…' : '';
  }

  read() {
    const {elements} = this.form;
    return Object.fromEntries(Object.entries(DEFAULTS).map(([name, value]) => {
      const field = elements[name];
      if (typeof value === 'boolean') return [name, field.checked];
      return [name, typeof value === 'number' ? Number(field.value) : field.value];
    }));
  }

  write() {
    const {elements} = this.form;
    const settings = {...DEFAULTS, ...(this.wanted.get(this.camera)?.settings ?? this.known[this.camera])};
    for (const [name, value] of Object.entries(settings)) {
      if (typeof value === 'boolean') elements[name].checked = value;
      else elements[name].value = value;
    }
    elements.shownLevel.value = settings.hdrLevel;
    if (document.activeElement !== this.clip) this.clip.value = settings.clipLimit;
    this.showProgress();
  }

  updateAutoButtons() {
    this.autoHdr.disabled = this.autoClahe.disabled = !this.authority || !this.counts;
  }

  source(image) {
    const counts = image?.name === this.camera ? image.histogram : null;
    this.recommendation = counts ? image.auto_clahe : null;
    if (!counts && !this.counts) return;
    this.counts = counts;
    this.updateAutoButtons();
    const {width, height} = this.histogram;
    const context = this.histogram.getContext('2d');
    context.clearRect(0, 0, width, height);
    if (!counts) return;
    const most = Math.max(...counts);
    context.fillStyle = HISTOGRAM_COLOUR;
    counts.forEach((count, value) => {
      // The root keeps rare values visible.
      const bar = Math.sqrt(count / most) * height;
      context.fillRect(value, height - bar, 1, bar);
    });
  }

  /** More for a darker image. An image with one value only says nothing. */
  setAutoHdr() {
    if (!this.counts) return;
    if (this.counts.filter(Boolean).length < 2) {
      this.change({...this.read(), hdrEnabled: false});
      return;
    }
    const enough = this.counts.reduce((sum, count) => sum + count) * 0.9;
    let sum = 0;
    const bright = this.counts.findIndex(count => (sum += count) >= enough);
    this.change({...this.read(), hdrEnabled: true, hdrLevel: bright < 16 ? 6 : bright < 64 ? 5 : 3});
  }
}
