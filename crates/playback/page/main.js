// The Player: one recording at a time, shown in one order.

import {about, bindCollection, getFrame, getJson, release, remote} from './api.js';
import {Collection} from './collection.js';
import {Latest} from './latest.js';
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
// A Wi-Fi loss can outlast the request deadline without an online event.
const FRAME_RETRY_MS = [1000, 2000];
let frameRetry;

/** What the viewer said about the open recording, or `null`. */
let recording = null;
/** The order that comes next, until its images are on the screen, or `null`. */
let change = null;
const changes = new Latest();
/** Attempts to open the recording of this tab again. */
const attempts = new Latest();
const retryButtons = [$('try-again'), $('align-again')];
/** The reductions of the images that were asked for last. */
let requested = [];
/** The marks on the images actually drawn, even if a refresh fails. */
let shownPeaking = null;

const stage = new PlayerStage($('stage'), () => {
  // Images that are on their way can have the details already. If they fail, only
  // what is on the screen counts.
  const given = playhead.isLoading || change !== null ? requested : stage.shownReductions;
  if (needsDetail(given)) refresh();
});
const playhead = new Playhead({
  draw(frame, {order}) {
    stage.draw(frame, order);
    shownPeaking = frame.cameras.some(({bitmap}) => bitmap) ? frame.peaking : null;
  },
  changed: showPosition,
  failed() {
    // Often the file was replaced, and then the list has a new entry for it.
    collection.refresh();
    const {failure} = playhead;
    clearTimeout(frameRetry);
    if (remote && failure.temporary && failure.retry < FRAME_RETRY_MS.length) {
      frameRetry = setTimeout(retryFrame, FRAME_RETRY_MS[failure.retry], failure);
    }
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
  if (remote) bindCollection(opened.collection_id);
  comparing = false;
  shownPeaking = null;
  endRetry();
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
  if (embedded) showVerdict(opened, opened.invalidation);
}

/** The name of the file, with its directory if there are several of this name. */
function showLabel(label) {
  document.title = `${label ?? 'Recording'} · Player`;
  $('file').textContent = label ?? 'unknown';
}

function needsDetail(given) {
  return given && stage.reductions().some((needed, camera) => needed < given[camera]);
}

/** Shows the same position with other adjustments or in another size. */
function refresh() {
  if (change === null) {
    playhead.refresh();
  } else {
    // Pausing an already paused player leaves the old order's requests
    // running. None may draw with the previous adjustments now.
    playhead.restart();
    change.isOldOutdated = true;
    showPosition();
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
    needsDetail: () => needsDetail(stage.shownReductions),
    async load(position, signal) {
      // Marked PNGs always have sensor dimensions. Keep those dimensions
      // during comparison so that holding P changes only the marks.
      const native = $('edges').checked || $('clipping').checked;
      const reductions = requested = native ? cameras.map(() => 1) : stage.reductions();
      const display = adjustments();
      const settings = JSON.stringify(display);
      const fields = {collection_id, recording_id, position, alignment: order, settings};
      const triggerRelative = first === null ? null : first + position;
      const frame = await getFrame(fields, {cameras, reductions, triggerRelative}, signal);
      frame.peaking = display.edges;
      return frame;
    },
  };
}

/**
 * Goes to the same distance from the trigger, or to the same position if one of
 * the orders does not know the trigger. If that fails, nothing changes.
 */
function changeOrder(order) {
  endRetry();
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
  alignmentFailed(`Cannot change playback alignment: ${problem.message}`);
}

/** Playback updates the status with every frame. Keep the reason beside the control. */
function alignmentFailed(reason) {
  $('alignment-error').textContent = reason;
  complain(reason);
}

function endRetry() {
  attempts.end();
  for (const button of retryButtons) button.disabled = false;
}

/**
 * Opens the recording of this tab once more. It can be back, or the log of its
 * session can have been copied since.
 */
async function tryAgain() {
  const {recording: bound} = history.state;
  const signal = attempts.start();
  for (const button of retryButtons) button.disabled = true;
  try {
    const again = about(bound, await getJson('/api/recording', bound, {signal}));
    if (signal.aborted) return;
    // The publication poll can learn about a fault while this answer is
    // in flight. A retry of the same recording cannot undo that verdict.
    if (embedded && recording?.invalidation) {
      again.invalidation = recording.invalidation;
      again.valid = false;
    }
    if (playhead.source === null) {
      openRecording(again);
      collection.opened(again);
    } else {
      // The recorded positions stay as they are until there is something better.
      recording = again;
      showRecording();
      if (embedded) showVerdict(again, again.invalidation);
      if (again.timestamps.error) alignmentFailed(`Timestamp alignment unavailable: ${again.timestamps.error}`);
      else changeOrder('timestamps');
    }
  } catch (problem) {
    if (signal.aborted) return;
    if (recording === null) showMissing(problem);
    else alignmentFailed(`Cannot open recording: ${problem.message}`);
    collection.refresh();
  } finally {
    // A cancelled retry may outlive a new one.
    if (!signal.aborted) endRetry();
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
  $('alignment-error').textContent = '';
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
  $('timeline').title = first === null ? '' : `Trigger frame: position ${1 - first}`;
  if (first !== null) {
    $('trigger').style.setProperty('--place', count > 1 ? -first / (count - 1) : 0);
    $('trigger').ariaLabel = $('timeline').title;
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
  // A step and the start of playback can fall between two rate readings.
  if (!isPlaying) stage.showRates(playhead.rate, false);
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
  const unfinished = recording.unfinished ? ' · Unfinished recording' : '';
  const validity = {true: '', false: ' · Invalid recording'}[recording.valid] ?? ' · Validity unknown';
  (problem ? complain : say)((source === null ? 'Nothing is shown'
    : shown === null ? 'Opening recording…'
    : `${isPlaying ? 'Playing' : 'Paused'} · position ${shown + 1} · trigger-relative ${source.first === null ? 'unknown' : source.first + shown}`)
    + (problem && ` · ${problem}`) + progress + unfinished + validity);
}

function say(text) {
  if (shownPeaking !== null && shownPeaking !== $('edges').checked) {
    text = `Peaking ${shownPeaking ? 'on' : 'off'} in displayed images · ${text}`;
  }
  $('status').textContent = $('status').title = text;
  $('status').removeAttribute('data-problem');
}

function complain(text) {
  say(text);
  $('status').dataset.problem = '';
}

// ---- Controls ----

let comparing = false;

function adjustments() {
  return {
    hdrEnabled: $('hdr').checked,
    hdrLevel: Number($('hdr-level').value),
    claheEnabled: $('clahe').checked,
    clipping: $('clipping').checked,
    edges: $('edges').checked && !comparing,
    edgeSensitivity: $('edgeSensitivity').value,
    edgeColor: $('edgeColor').value,
    edgeMode: $('edgeMode').value,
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
for (const button of retryButtons) button.addEventListener('click', tryAgain);
$('show-recorded').addEventListener('click', () => changeOrder('recorded'));
$('align').addEventListener('change', event => changeOrder(event.target.checked ? 'timestamps' : 'recorded'));
$('hdr-level').addEventListener('input', () => { $('hdr').checked = true; });
$('adjustments').addEventListener('input', event => {
  if (event.target.matches('select')) $('edges').checked = true;
  comparing = false;
  refresh();
});

function endComparison() {
  if (!comparing) return;
  comparing = false;
  refresh();
}

addEventListener('keyup', event => {
  if (event.key.toLowerCase() === 'p') endComparison();
});
addEventListener('blur', endComparison);
addEventListener('pagehide', event => {
  clearTimeout(frameRetry);
  if (!event.persisted) return endComparison();
  // A retry can still be waiting for the log before any images are requested.
  endRetry();
  if (!change && !playhead.isLoading && !playhead.isPlaying && !comparing) return;
  // A paused seek and the first images of another order can arrive late too.
  playhead.stopAtShown({outdated: comparing || change?.isOldOutdated});
  comparing = false;
  if (change) {
    changes.end();
    change = null;
    showRecording();
  } else {
    showPosition();
  }
});
addEventListener('pageshow', event => {
  // Replace only a missing first frame or outdated images. Keep any failure
  // visible until the operator retries or moves on.
  if (event.persisted && playhead.source && !playhead.failure) playhead.request();
});
addEventListener('offline', endComparison);
if (remote) addEventListener('online', () => retryFrame(playhead.failure));

function retryFrame(failure) {
  // A new seek, recording or adjustment retires the old failure.
  if (!failure?.temporary || failure !== playhead.failure || change || collection.isOpening) return;
  playhead.seek(failure.position, failure.retry + 1);
}

document.addEventListener('visibilitychange', () => {
  if (document.hidden) endComparison();
});

addEventListener('keydown', event => {
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return;
  if (event.key === 'Escape') return showPanel(null);
  // The keys can do no more than the buttons.
  if (event.key.toLowerCase() === 'p' && $('edges').checked && playhead.source
      && !event.target.closest('input:not([type=checkbox]), select')) {
    if (!event.repeat && !comparing) {
      comparing = true;
      refresh();
    }
    event.preventDefault();
    return;
  }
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

// A fault can invalidate a recording after the writer finished. This check
// is independent of Live and of the busy response that carries the images.
function showVerdict(opened, invalidation) {
  if (recording !== opened) return;
  if (invalidation) {
    opened.invalidation = invalidation;
    opened.valid = false;
    $('validity').textContent = invalidation;
    showPosition();
  }
  const verdict = $('session-verdict');
  verdict.hidden = !opened.invalidation;
  verdict.textContent = opened.invalidation ?? '';
}

async function checkPublication(refused = null) {
  const opened = recording;
  if (opened && opened !== refused && !opened.invalidation) {
    const {collection_id, recording_id} = opened;
    try {
      const result = await getJson('/api/publication', {collection_id, recording_id},
        {signal: AbortSignal.timeout(1500)});
      showVerdict(opened, about(opened, result).invalidation);
    } catch (problem) {
      if (recording === opened) {
        if (remote && !problem.temporary) refused = opened;
        $('session-verdict').hidden = false;
        $('session-verdict').textContent = `Cannot verify recording. ${problem.message}`;
      }
    }
  }
  setTimeout(checkPublication, 500, refused);
}

// A stalled frame or selection must never hide a lost connection.
const embedded = location.pathname === '/player';
let initialCollection;
if (embedded) {
  const recorder = $('recorder-status');
  recorder.hidden = false;
  recorder.textContent = 'Checking recorder…';
  const refreshStatus = async () => {
    try {
      const options = remote && !initialCollection ? {} : {signal: AbortSignal.timeout(1500)};
      const state = await getJson('/api/state', {}, options);
      if (!state.player_id || (initialCollection && state.player_id !== initialCollection)) {
        recorder.textContent = 'Recorder restarted. Reload the Player.';
        return;
      }
      initialCollection = state.player_id;
      bindCollection(initialCollection);
      const {status} = state;
      if (state.is_over) {
        recorder.textContent = state.outcome?.title ?? 'Recording stopped';
        return;
      }
      if (state.failure || !status) {
        recorder.textContent = 'Recorder status unavailable';
      } else {
        const notes = [`Recorder · ${status.state}`];
        if (status.in_flight || status.publishing) notes.push('Playback paused while recording');
        if (status.warnings.length || status.omitted_warnings) notes.push('Check warnings in Live');
        recorder.textContent = notes.join(' · ');
      }
    } catch (problem) {
      recorder.textContent = 'Recorder status unavailable';
      if (remote && !problem.temporary) return;
    }
    if (initialCollection) setTimeout(refreshStatus, 500);
  };
  await refreshStatus();
  checkPublication();
}

// ---- Start ----

for (const control of document.querySelectorAll('.transport button, #timeline, #align')) control.disabled = true;
say('Waiting for completed recordings');
// A reload stays with its recording, a new tab takes the one selected last.
const previous = history.state?.recording;
const bound = !embedded || previous?.collection_id === initialCollection ? previous : null;
let isNoneSelected = false;
if (embedded && !initialCollection) {
  complain('Cannot identify the recorder. Reload the Player.');
} else {
  try {
    const first = await getJson('/api/recording', bound);
    if (bound) about(bound, first);
    isNoneSelected = first === null;
    if (first) openRecording(first);
  } catch (problem) {
    if (bound) showMissing(problem);
    else complain(`Cannot display recording: ${problem.message}`);
  }
  await collection.start(recording, {opensFirst: isNoneSelected});
}
$('startup').remove();
