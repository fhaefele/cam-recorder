// The Player: one recording at a time, shown in one order.

import {getFrame, getJson, release} from './api.js';
import {Collection} from './collection.js';
import {Playhead} from './playhead.js';
import {PlayerStage} from './stage.js';
import {setUpView} from '/shared/view.js';

const $ = id => document.getElementById(id);

const EXPLANATIONS = {
  timestamps: 'The Player estimates which frames belong together from their transfer timestamps. '
    + 'Exposure alignment was not measured. A camera that stays late by exactly one period looks as if it '
    + 'had skipped a trigger pulse. A wrong exposure or readout time can also move a camera by one frame.',
  recorded: 'Recorded positions relative to the trigger. Exposure alignment was not measured.',
};
const DIFFERENT_PULSES = ' The same position can show different pulses.';

/** What the viewer said about the open recording, or `null`. */
let recording = null;
/** Ends a change of the order that is not finished. */
let change = null;
/** The reductions of the images that were asked for last. */
let reductions = [];
/** Counts how often the same images had to look different. */
let looks = 0;

const stage = new PlayerStage($('stage'), () => {
  if (stage.reductions().some((needed, camera) => needed < reductions[camera])) refresh();
});
const playhead = new Playhead({
  draw: frame => stage.draw(frame, playhead.source.order),
  changed: showPosition,
  failed: (position, problem) => {
    $('timeline').value = playhead.shown ?? 0;
    complain(`Cannot display position ${position + 1}: ${problem.message}`);
  },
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
  change?.abort();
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
  looks += 1;
  // It would only disturb a change of the order, which looks after this itself.
  if (change === null) playhead.refresh();
}

/** The positions of the recording in one order, for the playhead. */
function source(order) {
  const {collection_id, recording_id, [order]: positions} = recording;
  return {
    order,
    count: positions.position_count,
    first: positions.first_trigger_relative,
    load(position, signal) {
      reductions = stage.reductions();
      const [settings, reduction] = [JSON.stringify(adjustments()), reductions.join()];
      return getFrame({collection_id, recording_id, position, alignment: order, reduction, settings}, signal);
    },
  };
}

/**
 * Goes to the same distance from the trigger, or to the same position if one of
 * the orders does not know the trigger. If that fails, nothing changes.
 */
async function changeOrder(order) {
  const old = playhead.source;
  if (!old) {
    playhead.open(source(order));
    showRecording();
    return;
  }
  playhead.pause();
  const next = source(order);
  const isTriggerKnown = old.first !== null && next.first !== null;
  const position = playhead.wanted + (isTriggerKnown ? old.first - next.first : 0);
  const looksBefore = looks;
  const {signal} = change = new AbortController();
  showRecording();
  say('Changing playback alignment…');
  let problem = null;
  try {
    const frame = await next.load(Math.max(0, Math.min(next.count - 1, position)), signal);
    if (!signal.aborted) playhead.open(next, frame);
    release(frame);
  } catch (error) {
    problem = error;
  }
  if (signal.aborted) return;
  change = null;
  showRecording();
  if (looks !== looksBefore) playhead.refresh();
  if (problem) complain(`Cannot change playback alignment: ${problem.message}`);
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
  const {source, shown, isPlaying} = playhead;
  $('play').ariaLabel = isPlaying ? 'Pause' : 'Play';
  // Nobody wants to hear thirty numbers per second.
  $('status').ariaLive = isPlaying ? 'off' : 'polite';
  $('counter').textContent = shown === null ? '' : `${shown + 1} / ${source.count}`;
  // Images on their way must not pull the handle back while somebody moves it.
  $('timeline').value = isPlaying ? shown ?? 0 : playhead.wanted;
  const validity = {true: '', false: ' · Invalid recording'}[recording.valid] ?? ' · Validity unknown';
  say((source === null ? 'Nothing is shown'
    : shown === null ? 'Opening recording…'
    : `${isPlaying ? 'Playing' : 'Paused'} · position ${shown + 1} · trigger-relative ${source.first === null ? 'unknown' : source.first + shown}`)
    + validity);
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

const showPanel = setUpView(stage, {adjustments: $('adjust'), session: $('about')});
setInterval(() => stage.showRates(playhead.rate, playhead.isPlaying), 200);

// ---- Start ----

/** A reload stays with its recording, a new tab takes the one selected last. */
async function firstRecording() {
  const last = history.state?.recording;
  if (last) {
    try {
      return await getJson('/api/recording', last);
    } catch {
      // The viewer was started again, or the file is gone.
    }
  }
  return getJson('/api/recording');
}

for (const control of document.querySelectorAll('.transport button, #timeline, #align')) control.disabled = true;
say('Waiting for completed recordings');
try {
  const first = await firstRecording();
  if (first) openRecording(first);
} catch (problem) {
  complain(`Cannot display recording: ${problem.message}`);
}
await collection.start(recording);
$('startup').remove();
