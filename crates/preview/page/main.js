// The live page: the newest images of all cameras and the state of the recorder.

import {Connection, LOST_MS} from './connection.js';
import {DisplayPanel} from './display.js';
import {FocusPanel} from './focus.js';
import {LiveStage, SharedView} from './stage.js';
import {WarningsPanel} from './warnings.js';
import {setUpView} from '/shared/view.js';

/** The recorder answers at least twice per second. */
const LATE_MS = 1000;

const $ = id => document.getElementById(id);

/** What the recorder said last, or `null`. */
let state = null;

const remote = document.documentElement.dataset.remote;
const viewer = remote === 'viewer';
$('read-only').hidden = !viewer;
$('remote-display').hidden = !remote;
$('focus-edit-help').hidden = viewer;

const bandwidth = $('low-bandwidth');
let encodingVersion = 0;
let changingBandwidth = false;
let comparison = null;
const stage = new LiveStage($('stage'), () => {
  if (comparison && stage.selectedCard !== comparison.card) endComparison();
  focus.place();
});
const focus = new FocusPanel(stage, (fields, owner) => post('focus', fields, owner));
let authority = null;
let viewProblem = '';
const sharedView = new SharedView(stage, async (fields, owner) => {
  try {
    const reply = await post('viewport', fields, owner);
    if (authority !== owner) throw Error('Control changed.');
    viewProblem = '';
    return reply;
  } catch (error) {
    if (authority === owner) viewProblem = 'View change unconfirmed. ' + error.message;
    throw error;
  }
});
const warnings = new WarningsPanel({
  list: $('warning-list'), none: $('no-warnings'), omitted: $('omitted-warnings'), badge: $('warning-count'),
});
const display = new DisplayPanel({
  form: $('display-settings'), camera: $('adjusted-camera'), histogram: $('histogram'),
  problem: $('display-problem'), progress: $('display-progress'),
  autoHdr: $('auto-hdr'), autoClahe: $('auto-clahe'), reset: $('reset-display'),
}, sendDisplay);

// The gateway enforces the role. Here a viewer can inspect the operator's
// adjustments and focus readings without ever requesting control.
if (viewer) {
  display.authorize(null);
  focus.authorize(null);
}

function copyPath(button, path, what) {
  $(button).addEventListener('click', async () => {
    const result = $('copy-result');
    result.textContent = '';
    try {
      await navigator.clipboard.writeText($(path).textContent);
      result.textContent = what + ' copied.';
    } catch {
      window.getSelection()?.selectAllChildren($(path));
      result.textContent = 'Clipboard unavailable. Use the browser’s Copy command on the selected path.';
    }
  });
}
copyPath('copy-directory', 'run-directory', 'Run directory');
copyPath('copy-session', 'session-file', 'Session path');

function endComparison() {
  // A slow connection may leave this image on screen well past keyup.
  const held = comparison;
  comparison = null;
  if (!held) return;
  if (held.shown) {
    stage.discard([held.card]);
    $('capture-rate').textContent = '—';
    display.source(null);
    focus.render();
  }
  showHeadline(connectionState());
}

window.addEventListener('keydown', event => {
  if (event.key.toLowerCase() !== 'p' || event.repeat || event.defaultPrevented || event.isComposing
      || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey
      || event.target.closest?.('input:not([type=checkbox]), select, textarea, [contenteditable]')) return;
  const camera = stage.selected;
  if (comparison || connection.imagesPaused || document.hidden || !display.known[camera]?.edges) return;
  event.preventDefault();
  comparison = {camera, card: stage.selectedCard, shown: false};
  showHeadline(connectionState());
});
window.addEventListener('keyup', event => {
  if (event.key.toLowerCase() === 'p') endComparison();
});
window.addEventListener('blur', endComparison);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) endComparison();
});

const connection = new Connection({
  wish() {
    const crop = state?.viewport ? null : stage.part();
    return {
      hold: comparison,
      ...(remote && {quality: $('remote-quality').value}),
      ...(viewer && {independent: 1}),
      ...(crop && {crop}),
      ...(!$('adjustments').hidden && stage.selected && {histogram: stage.selected}),
    };
  },
  changed(newState, made) {
    if (!state) {
      $('run-directory').textContent = newState.run_directory;
      $('filename-template').textContent = newState.filename_template;
      $('writer-workers').textContent = newState.writer_workers;
      $('run-files').hidden = false;
    }
    if (state?.generation !== newState.generation) {
      endComparison();
      const selected = stage.selected;
      stage.open(newState.cameras);
      if (newState.cameras.some(camera => camera.name === selected)) stage.select(selected);
      display.clear();
      queueMicrotask(updateSettings);
    }
    state = newState;
    for (const card of stage.cards) {
      const camera = state.cameras.find(camera => camera.name === card.camera.name);
      card.measurement(state.frame_rate_hz, camera?.timing, made);
    }
    updatePresentation();
    focus.update(state);
    applyEncoding(state);
    display.update(state.display, state.version);
    warnings.update(state.status?.warnings ?? [], state.status?.omitted_warnings ?? 0);
    showState();
  },
  draw(images, displayVersion, captureRateHz, viewport, hold) {
    if (hold !== comparison || (hold && displayVersion < display.accepted)) return;
    if (displayVersion < encodingVersion || !stage.draw(images, viewport)) return;
    if (hold) {
      const image = images.find(({name}) => name === hold.camera);
      const shown = Boolean(image?.compared);
      // During a gap the card retains its previous pixels, including
      // any comparison we still need to discard on release.
      if (image && hold.shown !== shown) {
        hold.shown = shown;
        showHeadline(connectionState());
      }
    }
    $('capture-rate').textContent = hasLiveGroup() && Number.isFinite(captureRateHz) && captureRateHz > 0
      ? captureRateHz.toFixed(1) : '—';
    focus.render();
    display.drawn(displayVersion);
    display.source(stage.selectedCard?.isFresh ? images.find(({name}) => name === stage.selected) : null);
  },
});

const pauseImages = $('pause-images');
if (!remote) {
  pauseImages.hidden = false;
  pauseImages.addEventListener('click', () => {
    const paused = !connection.imagesPaused;
    connection.pauseImages(paused);
    pauseImages.textContent = paused ? 'Resume images' : 'Pause images';
    pauseImages.toggleAttribute('data-paused', paused);
    $('display-progress').hidden = paused;
    updatePresentation();
    if (paused) stage.discard();
    showState();
    updateSettings();
  });
}

// Object identity fences queued edits and replies, including a return to
// the same lease after a period when the page could not verify control.
function updatePresentation() {
  if (!state || viewer) return;
  const {session, generation} = connection;
  const proof = state.viewport ? settings?.commands.presentation(generation) : {};
  const next = proof && !connection.imagesPaused && !state.is_over && !state.failure
    ? {session, generation, ...proof} : null;
  if (next !== authority && (!next || !authority
      || next.session !== authority.session || next.generation !== authority.generation
      || next.run !== authority.run || next.client !== authority.client
      || next.lease !== authority.lease || next.unclaimed_epoch !== authority.unclaimed_epoch)) {
    authority = next;
    viewProblem = '';
    $('bandwidth-problem').textContent = '';
  }
  display.authorize(authority);
  focus.authorize(authority);
  bandwidth.disabled = !authority || changingBandwidth;
  sharedView.update(state.viewport, authority);
}

// Both the POST and the Live stream can bring the new mode first. A group
// already decoding in another turn must never replace it with an older one.
function applyEncoding({encoding_version: version, low_bandwidth: enabled}) {
  if (version <= encodingVersion) return;
  encodingVersion = version;
  $('bandwidth-problem').textContent = '';
  bandwidth.checked = enabled;
  $('bandwidth-status').hidden = !enabled;
  stage.discard();
  $('capture-rate').textContent = '—';
  display.source(null);
  focus.render();
}

bandwidth.addEventListener('change', async () => {
  const revision = encodingVersion;
  const owner = authority;
  changingBandwidth = bandwidth.disabled = true;
  $('bandwidth-problem').textContent = '';
  try {
    await sendChange('bandwidth', {revision, enabled: bandwidth.checked}, owner);
  } catch (error) {
    // The recorder can apply a change even if the POST reply is lost. A
    // newer Live revision already describes the mode that actually won.
    if (owner === authority && revision === encodingVersion) {
      $('bandwidth-problem').textContent = `Bandwidth change unconfirmed. ${error.message}`;
    }
  } finally {
    bandwidth.checked = !$('bandwidth-status').hidden;
    changingBandwidth = false;
    bandwidth.disabled = !authority;
  }
});

function sendDisplay(camera, settings, owner) {
  return sendChange('display', {camera, settings: JSON.stringify(settings)}, owner);
}

async function sendChange(path, change, owner) {
  const answer = await post(path, change, owner);
  if (owner !== authority) throw Error('Control changed.');
  if (!Number.isSafeInteger(answer.encoding_version)
      || typeof answer.low_bandwidth !== 'boolean') throw Error('the answer is incomplete');
  applyEncoding(answer);
  return answer.version;
}

async function post(path, change, owner) {
  if (!owner || authority !== owner) throw Error('Control changed.');
  const fields = new URLSearchParams({...owner, ...change});
  const options = {method: 'POST', signal: AbortSignal.timeout(5000)};
  let response;
  let answer;
  try {
    response = await fetch(`/api/${path}?${fields}`, options);
    answer = await response.json();
  } catch {
    throw Error('the recorder does not answer');
  }
  if (owner !== authority) throw Error('Control changed.');
  if (!response.ok) throw Object.assign(Error(answer.error), {refused: response.status === 422});
  if (!Number.isSafeInteger(answer.version)) throw Error('the answer is incomplete');
  return answer;
}

// ---- The state ----

/** What the page knows about its connection to the recorder. */
function connectionState() {
  if (state?.is_over) return 'over';
  if (connection.heard === null) return connection.problem ? 'lost' : 'connecting';
  const silence = performance.now() - connection.heard;
  return silence > LOST_MS ? 'lost' : silence > LATE_MS ? 'late' : 'connected';
}

// A group count cannot describe cameras missing from the current view.
function hasLiveGroup() {
  return stage.cards.length > 0 && stage.cards.every(card => card.isFresh);
}

function showState() {
  const link = connectionState();
  if (stage.selected) display.select(stage.selected);
  $('connection').dataset.state = link;
  pauseImages.disabled = Boolean(state?.is_over || state?.failure);
  const reason = link === 'over' ? 'the session is over'
    : link === 'lost' ? 'disconnected'
    : state?.failure ? 'the preview has stopped'
    : connection.imagesPaused ? 'images paused in this tab' : null;
  if (comparison && (reason || !display.known[comparison.camera]?.edges)) endComparison();
  stage.showAges(state?.target_rate_hz, reason, connection.imageProblem);
  if (reason || connection.imageProblem || !hasLiveGroup()) $('capture-rate').textContent = '—';
  $('local-time').textContent = new Date().toTimeString().slice(0, 8);
  if (!stage.selectedCard?.isFresh) display.source(null);
  focus.select(reason);
  showHeadline(link);
}

function showHeadline(link) {
  const {items, isProblem} = headline(link);
  $('status').toggleAttribute('data-problem', isProblem);
  const text = items.map(({text}) => text).join(' · ');
  // Screen readers read only what changes.
  if ($('status').title === text) return;
  $('status').title = text;
  $('status').replaceChildren(...items.map(({text, isStrong}) => {
    const item = document.createElement('span');
    const holder = isStrong ? item.appendChild(document.createElement('strong')) : item;
    holder.textContent = text;
    return item;
  }));
}

/** What the header says, and whether something is wrong. */
function headline(link) {
  const strong = text => ({text, isStrong: true});
  const plain = text => ({text});
  if (link === 'connecting') return {items: [plain('Connecting…')], isProblem: false};
  const log = state ? `${state.run_directory}/runtime.jsonl` : 'runtime.jsonl in the run directory';
  if (link === 'over') {
    const {outcome} = state;
    if (outcome === null) {
      return {items: [strong('Session ended · Recording outcome unknown'), plain(`Check the recorder terminal or ${log}`)], isProblem: true};
    }
    const items = [strong(outcome.title), outcome.cause && plain(outcome.cause), plain(counts(outcome)), plain(state.run_directory)];
    return {items: items.filter(Boolean), isProblem: outcome.is_failure};
  }
  if (link === 'lost' && connection.problem) {
    return {items: [strong(connection.problem)], isProblem: true};
  }
  if (link === 'lost') {
    return {
      items: [strong('Preview disconnected · Recording outcome unknown'), plain(`Reconnecting… Check the recorder terminal or ${log}`)],
      isProblem: true,
    };
  }
  const {status, failure} = state;
  const items = [plain('Mode: Record')];
  if (comparison) items.push(plain(comparison.shown
    ? `Peaking hidden here on ${comparison.camera}` : 'Waiting for comparison…'));
  if (settingsProblem) {
    items.push(strong(settingsProblem));
  } else if (state.viewport && !authority && !connection.imagesPaused) {
    items.push(plain(settings?.commands.status?.controller && !settings.commands.mine
      ? 'Following the controlling tab' : 'Checking view control…'));
  }
  if (viewProblem) items.push(strong(viewProblem));
  if (stage.zoomProblem) items.push(strong(stage.zoomProblem));
  if (failure) items.unshift(strong(`${failure}. The recorder goes on without it`));
  if (status) {
    items.push(
      strong(`State: ${status.state.replaceAll(/[-_]/g, ' ')}`),
      plain(`Publishing: ${status.publishing}`),
      plain(`Capacity: ${status.in_flight}/${status.capacity} in flight`),
    );
    if (status.last_decline) items.push(plain(`Last decline: ${status.last_decline}`));
  }
  return {items, isProblem: Boolean(failure || stage.zoomProblem || settingsProblem)};
}

function counts({accepted, saved_valid, saved_invalid, incomplete, publication_failures, rejected}) {
  const failures = `${publication_failures} publication ${publication_failures === 1 ? 'failure' : 'failures'}`;
  return `${accepted} accepted · ${saved_valid} saved valid · ${saved_invalid} saved invalid · `
    + `${incomplete} incomplete · ${failures} · ${rejected} rejected`;
}

// ---- Start ----

// The sidebar is optional. A failed Settings load must leave Live usable.
let settings = null;
let settingsProblem = '';
const updateSettings = () => settings?.update(
  connectionState() === 'connected' ? connection.session : null, connection.generation, Boolean(state?.viewport));
const linked = !viewer && location.hash === '#settings';
const showPanel = setUpView(stage, {
  adjustments: $('display'), focus: $('show-focus'),
  ...(!viewer && {settings: $('show-settings')}),
  run: $('show-run'), warnings: $('show-warnings'),
}, name => {
  focus.render();
  if (name !== 'settings' && location.hash === '#settings') {
    const url = new URL(location.href);
    url.hash = '';
    history.replaceState(history.state, '', url);
  }
  updateSettings();
});
if (linked) showPanel('settings');
addEventListener('hashchange', () => {
  if (!viewer && location.hash === '#settings') showPanel('settings');
});
addEventListener('keydown', event => {
  if (event.key === 'Escape') showPanel(null);
});
for (const event of ['pointerdown', 'click', 'keydown']) stage.element.addEventListener(event, showState);
document.addEventListener('visibilitychange', showState);
setInterval(showState, 200);
connection.run();
$('startup').remove();

if (!viewer) import('./settings.js').then(({SettingsPanel}) => {
  settings = new SettingsPanel(stage, updatePresentation);
  document.addEventListener('visibilitychange', updateSettings);
  setInterval(updateSettings, 200);
  updateSettings();
}).catch(() => {
  settingsProblem = 'Settings could not be loaded. Reload the page.';
  $('settings-link').textContent = settingsProblem;
  showState();
});
