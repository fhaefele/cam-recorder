// The list of recordings.

import {about, bindCollection, getJson, remote} from './api.js';
import {Latest} from './latest.js';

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
    this.opensFirst = false;
    /** They are not opened again without being asked for. */
    this.refused = new Set();
    this.timer = null;
    /** An older list can have the names of before. */
    this.lists = new Latest();
    list.addEventListener('change', () => this.select(list.value));
    previous.addEventListener('click', () => this.select(this.neighbour(-1).id));
    next.addEventListener('click', () => this.select(this.neighbour(1).id));
  }

  /**
   * `recording` is the open one, or `null`. Then `opensFirst` says whether the
   * first that is ready is opened, or somebody has to choose.
   */
  async start(recording, {opensFirst}) {
    this.selected = recording?.recording_id ?? null;
    this.id = recording?.collection_id ?? null;
    this.opensFirst = opensFirst;
    // Not before the open recording is known, or another one would be opened.
    document.addEventListener('visibilitychange', () => this.refresh());
    await this.refresh();
  }

  /** A recording is on the screen that was not chosen from the list. */
  opened({collection_id, recording_id}) {
    this.id = collection_id;
    this.selected = recording_id;
    this.opensFirst = false;
    this.error.textContent = '';
    this.arrange();
    this.refresh();
  }

  /** The next one in a direction that is not known to be unusable. */
  neighbour(direction) {
    const start = this.entries.findIndex(({id}) => id === this.selected);
    if (start < 0) return null;
    const others = direction > 0 ? this.entries.slice(start + 1) : this.entries.slice(0, start).reverse();
    return others.find(isUsable) ?? null;
  }

  async select(id, {automatic = false} = {}) {
    if (this.isOpening) return;
    // A remote reader's choice takes precedence even if playback is paused
    // long enough for the request to time out.
    if (remote && !automatic) this.opensFirst = false;
    this.isOpening = true;
    this.lists.end();
    this.arrange();
    try {
      const {id: collection_id} = this;
      const requested = {collection_id, recording_id: id};
      const answer = remote ? await getJson('/api/recording', requested)
        : await getJson('/api/selection', {id, collection_id}, {method: 'POST'});
      const recording = about(requested, answer);
      this.selected = recording.recording_id;
      this.opensFirst = false;
      this.error.textContent = '';
      this.open(recording);
    } catch (problem) {
      this.error.textContent = `Cannot open recording: ${problem.message}`;
      if (remote && !problem.temporary) this.opensFirst = false;
      // A writer can outlast the request timeout. Poll again after the
      // usual delay, so an automatic first selection can still succeed.
      if (problem.status === 422) this.refused.add(id);
      else if (this.opensFirst) {
        this.isOpening = false;
        this.arrange();
        this.timer = setTimeout(() => this.refresh(), POLL_MS);
        return;
      }
    }
    this.isOpening = false;
    this.arrange();
    // Often the file was replaced, and then the list has a new entry for it.
    this.refresh();
  }

  /** Asks again as long as something can change and somebody is looking. */
  async refresh() {
    clearTimeout(this.timer);
    if (document.hidden || this.isOpening) return;
    const signal = this.lists.start();
    let goesOn = true;
    try {
      const answer = await getJson('/api/collection', {}, {signal});
      if (signal.aborted) return;
      if (remote) bindCollection(answer.collection_id);
      if (this.id !== null && this.id !== answer.collection_id) {
        // Its numbers mean other recordings. Only a tab still waiting for
        // its first recording can open one without a choice.
        this.selected = null;
        this.refused.clear();
        this.error.textContent = this.opensFirst ? ''
          : 'The viewer was started again. Choose a recording from the list.';
      }
      this.id = answer.collection_id;
      this.show(answer);
      goesOn = answer.watch || answer.entries.some(({state}) => state === 'pending');
    } catch (problem) {
      if (signal.aborted) return;
      if (remote && !problem.temporary) goesOn = false;
      this.watch.textContent = `Cannot load recording collection: ${problem.message}`;
    }
    if (goesOn && !signal.aborted) this.timer = setTimeout(() => this.refresh(), POLL_MS);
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
    const first = entries.find(({id, state}) => state === 'ready' && !this.refused.has(id));
    if (this.opensFirst && this.selected === null && first) this.select(first.id, {automatic: true});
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
