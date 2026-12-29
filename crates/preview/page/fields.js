// Fields are keyed like the session file. Reset and Copy are recorder
// commands so that two tabs always see the same draft.
const common = {
  'camera.pixel_format': 'Pixel format',
  'hardware.frame_rate_hz': 'Frame rate (Hz)',
  'recording.pre_trigger_frames': 'Pre-trigger frames',
  'recording.post_trigger_frames': 'Post-trigger frames',
};
const individual = {
  exposure_time_us: 'Exposure (µs)',
  gain_db: 'Gain (dB)',
  black_level: 'Black level',
  gamma: 'Gamma',
  reverse_horizontal: 'Reverse horizontally',
  reverse_vertical: 'Reverse vertically',
  orientation_degrees: 'Orientation (°)',
};
const axes = ['offset_x', 'offset_y', 'width', 'height'];
const components = ['x', 'y', 'width', 'height'];
const labels = ['X offset', 'Y offset', 'Width', 'Height'];
const guidance = {
  pixel_format: 'Recorded bit depth for every camera. Higher bit depths can limit the frame rate.',
  frame_rate_hz: 'Exposure, readout and transfer can lower the board limit.',
  pre_trigger_frames: 'Whole frames before the Trigger Frame. Zero is allowed.',
  post_trigger_frames: 'At least one whole frame, including the Trigger Frame.',
  exposure_time_us: 'Leave time before the next Frame Trigger.',
  gain_db: 'Increasing gain can amplify noise.',
  black_level: 'Offset in camera levels. The range can change with pixel format.',
  gamma: 'A value of 1 keeps the camera response linear.',
  reverse_horizontal: 'Mirror the stored pixels left to right.',
  reverse_vertical: 'Flip the stored pixels top to bottom.',
  orientation_degrees: 'Rotate the display clockwise. Stored pixels stay unchanged.',
  roi: 'Each offset plus its size must fit the sensor. Use whole pixels on the indicated steps.',
};

function node(tag, properties = {}) {
  return Object.assign(document.createElement(tag), properties);
}

function control(key, value, formats) {
  const name = key.split('.').at(-1);
  if (name === 'orientation_degrees' || name === 'pixel_format') {
    const choices = name === 'pixel_format' ? formats : [0, 90, 180, 270];
    const select = node('select', {name: key});
    for (const choice of choices) select.add(new Option(choice, choice));
    return select;
  }
  if (typeof value === 'boolean') return node('input', {type: 'checkbox', name: key});
  // Only region steps are mandatory. The recorder can accept rounded readbacks.
  return node('input', {type: 'number', name: key, step: 'any', required: true});
}

function read(input) {
  if (input.type === 'checkbox') return input.checked;
  if (input.name === 'camera.pixel_format') return input.value;
  return input.value === '' ? NaN : Number(input.value);
}

function write(input, value) {
  if (input.type === 'checkbox') input.checked = value;
  else {
    // A reloaded file can name a format outside the common list.
    if (input.tagName === 'SELECT' && ![...input.options].some(o => o.value === String(value))) {
      input.add(new Option(value, value));
    }
    input.value = value;
  }
}

function show(value) {
  if (Array.isArray(value)) return value.join(', ');
  if (typeof value === 'boolean') return value ? 'on' : 'off';
  return String(value);
}

class Field {
  constructor(parent, title, camera, key, status, send) {
    this.camera = camera;
    this.name = key.split('.').at(-1);
    const limits = camera ? status.limits.cameras[camera] : status.limits;
    const value = this.values(status.draft)[this.name];
    const values = Array.isArray(value) ? value : [value];
    const block = node('div', {className: 'field'});
    const row = node('div', {className: Array.isArray(value) ? 'coordinates' : 'value'});
    const help = node('p', {className: 'note', id: key + '-help', textContent: guidance[this.name]});
    if (this.name === 'roi') block.append(node('h3', {textContent: title}));
    this.inputs = values.map((value, i) => {
      const isPart = this.name === 'roi';
      const range = limits?.[isPart ? axes[i] : this.name];
      const input = control(isPart ? `${key}.${components[i]}` : key, value,
        this.name === 'pixel_format' ? formats(status.limits.cameras) : null);
      const label = node('label');
      label.append(isPart ? labels[i] : title, input);
      const cell = node('div');
      cell.append(label);
      input.setAttribute('aria-describedby', help.id);
      if (range) {
        const source = isPart ? '' : camera ? 'Camera ' : 'Board ';
        const step = range.step ? ` · step ${range.step}` : '';
        const text = `${source}${range.lowest}–${range.highest}${step}`;
        const hint = node('div', {className: 'note', id: input.name + '-range', textContent: text});
        cell.append(hint);
        input.title = text;
        input.setAttribute('aria-describedby', hint.id + ' ' + help.id);
      }
      row.append(cell);
      return input;
    });
    this.note = node('span', {className: 'note'});
    const tools = node('div', {className: 'tools'});
    tools.append(this.note);
    this.actions = [];
    const action = (verb, name, description) => {
      const button = node('button', {textContent: name, title: description, ariaLabel: description});
      button.addEventListener('click', () => send({[verb]: key}));
      this.actions.push(button);
      tools.append(button);
    };
    if (camera) action('copy', 'Copy', `Copy ${title} from ${camera} to all cameras`);
    action('reset', 'Reset', `Reset ${title} to the saved value`);
    block.append(row, help, tools);
    parent.append(block);
  }

  values(draft) {
    return this.camera ? draft.cameras[this.camera] : draft;
  }

  get value() {
    return this.name === 'roi' ? this.inputs.map(read) : read(this.inputs[0]);
  }

  set value(value) {
    if (this.name === 'roi') this.inputs.forEach((input, i) => write(input, value[i]));
    else write(this.inputs[0], value);
  }

  sync(status, keep) {
    const value = source => this.values(source)[this.name];
    if (!keep) this.value = value(status.draft);
    const applied = show(value(status.applied));
    const saved = show(value(status.saved));
    if (status.file.state === 'Unknown') {
      this.note.textContent = `Applied ${applied} · last known file ${saved}`;
    } else {
      this.note.textContent = applied === saved
        ? `Applied & saved ${applied}` : `Applied ${applied} · saved ${saved}`;
    }
  }
}

function formats(cameras) {
  const limits = Object.values(cameras);
  return ['Mono8', 'Mono10', 'Mono12'].filter(name =>
    limits.every(camera => camera.pixel_formats.includes(name)));
}

export class Fields {
  fields = [];
  cameras = new Map();
  editedAt = null;
  selected = null;

  constructor({commonFields, cameraFields, regionFields, choices}, status, send, changed, select) {
    const add = (...args) => {
      const field = new Field(...args, status, send);
      this.fields.push(field);
      return field;
    };
    this.choices = choices;
    this.changed = changed;
    this.common = Object.entries(common).map(([key, title]) => add(commonFields, title, null, key));
    for (const name of Object.keys(status.draft.cameras)) {
      choices.add(new Option(name, name));
      const group = node('div', {hidden: true});
      const region = node('div', {hidden: true});
      cameraFields.append(group);
      regionFields.append(region);
      for (const [key, title] of Object.entries(individual)) add(group, title, name, `${name}.${key}`);
      const roi = add(region, 'Region in sensor pixels', name, name + '.roi');
      this.cameras.set(name, {group, region, roi});
    }
    choices.addEventListener('change', () => select(choices.value));
    for (const container of [commonFields, cameraFields, regionFields]) {
      container.addEventListener('input', () => this.edit());
    }
    this.select(choices.value);
  }

  select(name) {
    if (!this.cameras.has(name)) return;
    // A late change event can move the dropdown after control has passed.
    if (this.choices.value !== name) this.choices.value = name;
    if (name === this.selected) return;
    this.selected = name;
    for (const [camera, {group, region}] of this.cameras) group.hidden = region.hidden = camera !== name;
  }

  reversalChanged(applied) {
    return this.fields.some(field => field.camera === this.selected
      && ['reverse_horizontal', 'reverse_vertical'].includes(field.name)
      && field.value !== applied[field.name]);
  }

  get region() {
    return this.cameras.get(this.selected).roi.value;
  }

  edit(region) {
    if (region) {
      this.cameras.get(this.selected).roi.value = region;
      // Undoing a local region must leave every other edit alone, including
      // incomplete numbers. Only a return to the whole draft clears dirty.
      if (this.fields.every(field => {
        const original = field.values(this.baseline)[field.name];
        return field.name === 'roi'
          ? field.value.every((part, i) => part === original[i]) : field.value === original;
      })) {
        this.editedAt = null;
        this.changed();
        return;
      }
    }
    // Keep an incomplete number in its original field. If anything changes
    // under it the operator must undo and review, never silently rebase.
    this.editedAt ??= this.version;
    this.changed();
  }

  sync(status) {
    if (this.version === status.version.number) return;
    this.version = status.version.number;
    this.baseline = status.draft;
    for (const field of this.fields) field.sync(status, this.dirty);
  }

  get dirty() {
    return this.editedAt !== null;
  }

  get commonValues() {
    return Object.fromEntries(this.common.map(field => [field.name, field.value]));
  }

  get stale() {
    return this.dirty && this.editedAt !== this.version;
  }

  undo() {
    this.editedAt = this.version = null;
    this.changed();
  }

  enable(editable) {
    for (const field of this.fields) {
      for (const input of field.inputs) input.disabled = !editable;
      for (const button of field.actions) button.disabled = !editable || this.dirty;
    }
  }

  draft(status, select) {
    const draft = structuredClone(status.draft);
    for (const field of this.fields) {
      for (const input of field.inputs) {
        if (input.checkValidity()) continue;
        if (field.camera) select(field.camera);
        input.reportValidity();
        return null;
      }
      field.values(draft)[field.name] = field.value;
    }
    return draft;
  }
}
