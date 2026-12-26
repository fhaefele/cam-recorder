// The list of recordings.

import {getJson} from './api.js';

const POLL_MS = 1000;
const isUsable = ({state}) => state === 'pending' || state === 'ready';

export class Collection {
  /**
   * `open(recording)` shows a recording that the viewer has opened, and
   * `rename(label)` tells it from others that have appeared since.
   */
  constructor({previous, next, list, error, watch}, {open, rename}) {
    Object.assign(this, {previous, next, list, error, watch, open, rename});
    this.id = null;
    this.selected = null;
    this.entries = [];
    this.isOpening = false;
    this.timer = null;
    list.addEventListener('change', () => this.select(list.value));
    previous.addEventListener('click', () => this.select(this.neighbour(-1).id));
    next.addEventListener('click', () => this.select(this.neighbour(1).id));
    document.addEventListener('visibilitychange', () => this.refresh());
  }

  /** `opened` is the recording that is shown already, or `null`. */
  async start(opened) {
    this.selected = opened?.recording_id ?? null;
    this.id = opened?.collection_id ?? null;
    await this.refresh();
  }

  /** The next one in a direction that is not known to be unusable. */
  neighbour(direction) {
    const start = this.entries.findIndex(({id}) => id === this.selected);
    if (start < 0) return null;
    const others = direction > 0 ? this.entries.slice(start + 1) : this.entries.slice(0, start).reverse();
    return others.find(isUsable) ?? null;
  }

  async select(id) {
    if (this.isOpening) return;
    this.isOpening = true;
    this.arrange();
    try {
      const recording = await getJson('/api/selection', {id, collection_id: this.id}, {method: 'POST'});
      this.selected = recording.recording_id;
      this.error.textContent = '';
      this.open(recording);
    } catch (problem) {
      this.error.textContent = `Cannot open recording: ${problem.message}`;
    }
    this.isOpening = false;
    this.arrange();
  }

  /** Asks again as long as something can change and somebody is looking. */
  async refresh() {
    clearTimeout(this.timer);
    if (document.hidden) return;
    let goesOn = true;
    try {
      const fields = this.id === null ? {} : {collection_id: this.id};
      const answer = await getJson('/api/collection', fields);
      this.id = answer.collection_id;
      this.show(answer);
      goesOn = answer.watch || answer.entries.some(({state}) => state === 'pending');
    } catch (problem) {
      this.watch.textContent = `Cannot load recording collection: ${problem.message}`;
    }
    clearTimeout(this.timer);
    if (goesOn) this.timer = setTimeout(() => this.refresh(), POLL_MS);
  }

  show({entries, watch, omitted_failures: omitted, directory_error: problem}) {
    this.entries = entries;
    const texts = [];
    if (problem) texts.push(`Watch: ${problem}`);
    else if (watch) texts.push('Watching for completed recordings');
    if (omitted) texts.push(`${omitted} older failure diagnostics omitted`);
    const text = texts.join(' · ');
    if (this.watch.textContent !== text) this.watch.textContent = text;
    this.arrange();
    const open = entries.find(({id}) => id === this.selected);
    if (open) this.rename(open.label);
    const first = entries.find(({state}) => state === 'ready');
    if (this.selected === null && first) this.select(first.id);
  }

  arrange() {
    const options = this.entries.map(({id, path, label, state, error}) => {
      const note = error ?? (state === 'pending' ? 'checking…' : null);
      return {id, title: path, text: note ? `${label} — ${note}` : label};
    });
    if (!options.some(({id}) => id === this.selected)) {
      options.unshift({id: '', title: '', text: options.length ? 'Choose recording' : 'No recordings'});
    }
    // An open list closes when its options are replaced, so equal ones stay.
    options.forEach(({id, title, text}, index) => {
      const old = this.list.options[index];
      if (old?.value === id && old.title === title && old.text === text) return;
      const option = new Option(text, id);
      option.title = title;
      option.disabled = id === '';
      if (old) old.replaceWith(option);
      else this.list.append(option);
    });
    this.list.length = options.length;
    this.list.value = this.entries.some(({id}) => id === this.selected) ? this.selected : '';
    this.list.title = this.list.selectedOptions[0]?.title ?? '';
    this.list.disabled = this.isOpening || !this.entries.length;
    this.previous.disabled = this.isOpening || !this.neighbour(-1);
    this.next.disabled = this.isOpening || !this.neighbour(1);
  }
}
