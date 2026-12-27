// The Player: one recording at a time, shown in one order.

import {getFrame, getJson, release} from './api.js';
import {Collection} from './collection.js';
import {Latest} from './latest.js';
import {Playhead} from './playhead.js';
import {Stage} from './stage.js';

const $ = id => document.getElementById(id);

const EXPLANATIONS = {
  timestamps: 'The Player estimates which frames belong together from their transfer timestamps. '
    + 'Exposure alignment was not measured. A camera that stays late by exactly one period looks as if it '
    + 'had skipped a trigger pulse. A wrong exposure or readout time can also move a camera by one frame.',
  recorded: 'Recorded positions relative to the trigger. Exposure alignment was not measured.',
};
const DIFFERENT_PULSES = ' The same position can show different pulses.';
const LAYOUTS = {grid: false, large: true};
const PANELS = {adjustments: $('adjust'), session: $('about')};

/** What the viewer said about the open recording, or `null`. */
let recording = null;
/** The order that comes next, until its images are on the screen, or `null`. */
let change = null;
const changes = new Latest();
/** Attempts to open the recording of this tab again. */
const attempts = new Latest();
/** The reductions of the images that were asked for last. */
let requested = [];

const stage = new Stage($('stage'), () => {
  // Images that are on their way can have the details already. If they fail, only
  // what is on the screen counts.
  const given = playhead.isLoading || change !== null ? requested : stage.shownReductions;
  if (given && stage.reductions().some((needed, camera) => needed < given[camera])) refresh();
});
const playhead = new Playhead({
  draw: (frame, {order}) => stage.draw(frame, order),
  changed: showPosition,
  // Often the file was replaced, and then the list has a new entry for it.
  failed: () => collection.refresh(),
});
const collection = new Collection({
  previous: $('previous-recording'),
  next: $('next-recording'),
  list: $('recordings'),
  error: $('collection-error'),
  watch: $('watch-status'),
}, {open: openRecording, rename: showLabel});

// ---- The recording ----

function openRecording(opened) {
  attempts.end();
  changes.end();
  change = null;
  recording = opened;
  playhead.close();
  stage.open(opened.cameras);
  showLabel(opened.label);
  const {collection_id, recording_id} = opened;
  history.replaceState({...history.state, recording: {collection_id, recording_id}}, '');
  if (opened.alignment) playhead.open(source(opened.alignment));
  showRecording();
}

/** The name of the file, with its directory if there are several of this name. */
function showLabel(label) {
  document.title = `${label ?? 'Recording'} · Player`;
  $('file').textContent = label ?? 'unknown';
}

/** Shows the same position with other adjustments or in another size. */
function refresh() {
  if (change === null) {
    playhead.refresh();
  } else {
    change.isOldOutdated = true;
    loadNext();
  }
}

/** The positions of the recording in one order, for the playhead. */
function source(order) {
  const {collection_id, recording_id, cameras, [order]: positions} = recording;
  const first = positions.first_trigger_relative;
  return {
    order,
    count: positions.position_count,
    first,
    load(position, signal) {
      const reductions = requested = stage.reductions();
      const settings = JSON.stringify(adjustments());
      const fields = {collection_id, recording_id, position, alignment: order, settings};
      const triggerRelative = first === null ? null : first + position;
      return getFrame(fields, {cameras, reductions, triggerRelative}, signal);
    },
  };
}

/**
 * Goes to the same distance from the trigger, or to the same position if one of
 * the orders does not know the trigger. If that fails, nothing changes.
 */
function changeOrder(order) {
  attempts.end();
  const [old, next] = [playhead.source, source(order)];
  if (!old) {
    playhead.open(next);
    showRecording();
    return;
  }
  playhead.pause();
  const isTriggerKnown = old.first !== null && next.first !== null;
  const position = playhead.wanted + (isTriggerKnown ? old.first - next.first : 0);
  change = {next, position: Math.max(0, Math.min(next.count - 1, position)), isOldOutdated: false};
  showRecording();
  loadNext();
}

/** Loads the first images of the next order, as they have to look by now. */
async function loadNext() {
  const {next, position} = change;
  const signal = changes.start();
  let problem = null;
  try {
    const frame = await next.load(position, signal);
    try {
      if (!signal.aborted) playhead.open(next, frame);
    } finally {
      release(frame);
    }
  } catch (error) {
    problem = error;
  }
  if (signal.aborted) return;
  const {isOldOutdated} = change;
  change = null;
  showRecording();
  if (!problem) return;
  if (isOldOutdated) playhead.refresh();
  complain(`Cannot change playback alignment: ${problem.message}`);
}

/**
 * Opens the recording of this tab once more. It can be back, or the log of its
 * session can have been copied since.
 */
async function tryAgain() {
  const {collection_id, recording_id} = history.state.recording;
  const signal = attempts.start();
  const buttons = [$('try-again'), $('align-again')];
  for (const button of buttons) button.disabled = true;
  try {
    const again = await getJson('/api/recording', {collection_id, recording_id}, {signal});
    if (signal.aborted) return;
    if (playhead.source === null) {
      openRecording(again);
      collection.opened(again);
    } else {
      // The recorded positions stay as they are until there is something better.
      recording = again;
      showRecording();
      if (again.timestamps.error) complain(`Timestamp alignment unavailable: ${again.timestamps.error}`);
      else changeOrder('timestamps');
    }
  } catch (problem) {
    if (signal.aborted) return;
    if (recording === null) showMissing(problem);
    else complain(`Cannot open recording: ${problem.message}`);
    collection.refresh();
  } finally {
    for (const button of buttons) button.disabled = false;
  }
}

/** The recording of this tab cannot be opened, and no other one takes its place. */
function showMissing(problem) {
  $('notice').hidden = false;
  $('notice-text').textContent = `Cannot open the recording of this tab: ${problem.message}. `
    + 'Try again, or choose a recording from the list.';
  $('show-recorded').hidden = $('notice-warning').hidden = true;
  complain('Nothing is shown');
}

/** Everything about the recording but the position. */
function showRecording() {
  const order = playhead.source?.order ?? null;
  const {timestamps, recorded} = recording;
  const isDiagnostic = order === 'recorded' && recording.cameras.length > 1;
  $('alignment').textContent = order === null ? 'Alignment unknown'
    : order === 'timestamps' ? 'Timestamp estimate'
    : isDiagnostic ? 'Recorded positions · diagnostic' : 'Recorded positions';

  $('notice').hidden = order !== null;
  $('stage').inert = order === null;
  $('notice-text').textContent = order !== null ? ''
    : recorded.error ? `Cannot display recording: ${recorded.error}`
    : `Timestamp alignment unavailable: ${timestamps.error}`;
  $('show-recorded').hidden = $('notice-warning').hidden = Boolean(recorded.error);

  $('recorded-rate').textContent = recording.configured_rate_hz === null ? 'unknown'
    : `${recording.configured_rate_hz} fps`;
  $('position-count').textContent = playhead.source?.count ?? '—';
  $('align').checked = order === 'timestamps';
  $('align').disabled = order === null || change !== null || Boolean(timestamps.error ?? recorded.error);
  $('align-label').title = timestamps.error ?? recorded.error ?? '';
  $('align-again').hidden = !(isDiagnostic && timestamps.error);
  $('alignment-text').textContent = order === null ? $('notice-text').textContent
    : EXPLANATIONS[order] + (isDiagnostic ? DIFFERENT_PULSES : '');
  $('validity').textContent = {true: '', false: 'Recording marked invalid.'}[recording.valid]
    ?? 'The file does not say whether the recording is valid.';
  showList($('losses'), recording.losses);
  showList($('problems'), recording.problems);
  $('file-problems').hidden = !recording.problems.length;

  const isUsable = order !== null && change === null;
  for (const control of document.querySelectorAll('.transport button, #timeline')) control.disabled = !isUsable;
  $('timeline').max = Math.max(0, (playhead.source?.count ?? 0) - 1);
  const {first = null, count} = playhead.source ?? {};
  $('trigger').hidden = first === null;
  if (first !== null) {
    $('trigger').style.setProperty('--place', count > 1 ? -first / (count - 1) : 0);
    $('trigger').title = `Trigger frame: position ${1 - first}`;
  }
  showPosition();
}

function showList(list, texts) {
  list.replaceChildren(...(texts ?? []).map(text => {
    const item = document.createElement('li');
    item.textContent = text;
    return item;
  }));
}

function showPosition() {
  const {source, shown, problem, failure, isPlaying} = playhead;
  $('play').ariaLabel = isPlaying ? 'Pause' : 'Play';
  // Nobody wants to hear thirty numbers per second.
  $('status').ariaLive = isPlaying ? 'off' : 'polite';
  $('counter').textContent = shown === null ? '' : `${shown + 1} / ${source.count}`;
  // Images on their way must not pull the handle back while somebody moves it.
  $('timeline').value = isPlaying || failure ? shown ?? 0 : playhead.wanted;
  if (change !== null) {
    say('Changing playback alignment…');
    return;
  }
  if (failure) {
    complain(`Cannot display position ${failure.position + 1}: ${failure.message}`);
    return;
  }
  const progress = shown === null || playhead.isCurrent ? '' : ' · updating the images…';
  const validity = {true: '', false: ' · Invalid recording'}[recording.valid] ?? ' · Validity unknown';
  (problem ? complain : say)((source === null ? 'Nothing is shown'
    : shown === null ? 'Opening recording…'
    : `${isPlaying ? 'Playing' : 'Paused'} · position ${shown + 1} · trigger-relative ${source.first === null ? 'unknown' : source.first + shown}`)
    + (problem && ` · ${problem}`) + progress + validity);
}

function say(text) {
  $('status').textContent = $('status').title = text;
  $('status').removeAttribute('data-problem');
}

function complain(text) {
  say(text);
  $('status').dataset.problem = '';
}

// ---- Controls ----

function adjustments() {
  return {
    hdrEnabled: $('hdr').checked,
    hdrLevel: Number($('hdr-level').value),
    claheEnabled: $('clahe').checked,
    clipping: $('clipping').checked,
    edges: $('edges').checked,
  };
}

const togglePlayback = () => (playhead.isPlaying ? playhead.pause() : playhead.play());

$('play').addEventListener('click', togglePlayback);
for (const button of document.querySelectorAll('[data-step]')) {
  button.addEventListener('click', () => playhead.step(Number(button.dataset.step)));
}
$('timeline').addEventListener('input', event => playhead.seek(event.target.valueAsNumber));
$('fps').addEventListener('input', event => {
  const rate = event.target.valueAsNumber;
  if (event.target.validity.valid && rate) playhead.setRate(rate);
});
for (const name of ['try-again', 'align-again']) $(name).addEventListener('click', tryAgain);
$('show-recorded').addEventListener('click', () => changeOrder('recorded'));
$('align').addEventListener('change', event => changeOrder(event.target.checked ? 'timestamps' : 'recorded'));
$('hdr-level').addEventListener('input', () => { $('hdr').checked = true; });
$('adjustments').addEventListener('input', refresh);

addEventListener('keydown', event => {
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return;
  if (event.key === 'Escape') return showPanel(null);
  // The keys can do no more than the buttons.
  if ($('play').disabled || event.target.closest('input, select')) return;
  if (event.key === ' ') {
    // Here the space bar has a meaning already.
    if (event.target.closest('a, button, summary')) return;
    togglePlayback();
  } else if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
    playhead.step((event.key === 'ArrowLeft' ? -1 : 1) * (event.shiftKey ? 10 : 1));
  } else {
    return;
  }
  event.preventDefault();
});

// ---- The view ----

function remember(name, value) {
  const url = new URL(location.href);
  if (value) url.searchParams.set(name, value);
  else url.searchParams.delete(name);
  history.replaceState(history.state, '', url);
}

function setLayout(layout) {
  stage.setLayout({isLarge: LAYOUTS[layout]});
  for (const name of Object.keys(LAYOUTS)) $(name).ariaPressed = String(name === layout);
  remember('layout', layout);
}

function setNative(isNative) {
  stage.setLayout({isNative});
  $('native').ariaPressed = String(isNative);
  $('fit').ariaPressed = String(!isNative);
}

/** One panel at a time, or none. */
function showPanel(shown) {
  for (const [name, button] of Object.entries(PANELS)) {
    if ($(name).contains(document.activeElement) && name !== shown) button.focus();
    $(name).hidden = name !== shown;
    button.ariaExpanded = String(name === shown);
  }
  remember('panel', shown);
}

for (const layout of Object.keys(LAYOUTS)) $(layout).addEventListener('click', () => setLayout(layout));
$('fit').addEventListener('click', () => setNative(false));
$('native').addEventListener('click', () => setNative(true));
for (const [name, button] of Object.entries(PANELS)) {
  button.addEventListener('click', () => showPanel($(name).hidden ? name : null));
  $(name).querySelector('.close').addEventListener('click', () => showPanel(null));
}
$('theme').addEventListener('click', () => {
  const page = document.documentElement;
  const current = page.dataset.theme ?? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light');
  page.dataset.theme = current === 'dark' ? 'light' : 'dark';
  try {
    localStorage.setItem('cam-recorder-theme', page.dataset.theme);
  } catch {
    // Without storage the choice lasts until the page is closed.
  }
});
setInterval(() => stage.showRates(playhead.rate, playhead.isPlaying), 200);

// ---- Start ----

const wish = new URL(location.href).searchParams;
setLayout(wish.get('layout') in LAYOUTS ? wish.get('layout') : 'grid');
setNative(false);
showPanel(wish.get('panel') in PANELS ? wish.get('panel') : null);
for (const control of document.querySelectorAll('.transport button, #timeline, #align')) control.disabled = true;
say('Waiting for completed recordings');
// A reload stays with its recording, a new tab takes the one selected last.
const {collection_id, recording_id} = history.state?.recording ?? {};
const isBound = recording_id !== undefined;
let isNoneSelected = false;
try {
  const first = await getJson('/api/recording', isBound ? {collection_id, recording_id} : {});
  isNoneSelected = first === null;
  if (first) openRecording(first);
} catch (problem) {
  if (isBound) showMissing(problem);
  else complain(`Cannot display recording: ${problem.message}`);
}
await collection.start(recording, {opensFirst: isNoneSelected});
$('startup').remove();
