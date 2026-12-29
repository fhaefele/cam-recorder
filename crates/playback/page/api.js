// Requests to the viewer.

import {byName, decodeAll, unpack} from '/shared/packet.js';

const LONGEST_WAIT_MS = 10_000;
export const remote = document.documentElement.hasAttribute('data-remote');

// Embedded and remote tabs keep their first collection even when a new recorder
// takes over the same port. Reloading the tab starts a new binding.
let bound = null;
export function bindCollection(id) {
  if (!id || (bound && id !== bound)) throw Error('Reload the Player for the new session.');
  bound = id;
}
/** Why a camera can have no image. */
const GAPS = ['missing', 'uncertain', 'unreadable'];

/** The answer as JSON. */
export async function getJson(path, fields = {}, {method, signal} = {}) {
  const answer = await request(path, fields, {method, signal: limited(signal)});
  if (bound && answer?.collection_id && answer.collection_id !== bound) {
    throw Error('Recorder restarted. Reload the Player.');
  }
  return answer;
}

/** What the viewer says about one recording. Fails if that is another one. */
export function about({collection_id, recording_id}, answer) {
  if (answer?.collection_id === collection_id && answer.recording_id === recording_id) return answer;
  throw Error('the answer is about another recording');
}

/**
 * All images of one position, decoded, and which ones could not be read.
 * `expected` says what has to come: the `cameras` with their names and sizes, the
 * `reductions` of their images, and the place `triggerRelative` to the trigger.
 * Fails unless all of the answer is about exactly what was asked for.
 */
export async function getFrame(fields, {cameras, reductions, triggerRelative}, wanted) {
  const signal = limited(wanted);
  const body = await request('/api/frame', {...fields, reduction: reductions.join()}, {signal, read: 'arrayBuffer'});
  const {header, parts} = unpack(body);
  for (const name of ['collection_id', 'recording_id', 'position', 'alignment']) {
    if (header[name] !== fields[name]) throw Error('the answer is about another image');
  }
  if (header.trigger_relative !== triggerRelative) {
    throw Error('the trigger has moved since the recording was opened. Reload this page');
  }
  const answered = inOrder(header.cameras, cameras);
  const images = answered.map(({state, image}, index) => {
    const [{width, height}, reduction] = [cameras[index], reductions[index]];
    return state !== 'image' ? null
      : {part: parts[image], width: Math.ceil(width / reduction), height: Math.ceil(height / reduction)};
  });
  const bitmaps = await decodeAll(images, signal).catch(error => { throw explained(error, signal); });
  return {
    position: header.position,
    reductions,
    cameras: answered.map(({state}, index) => ({state, bitmap: bitmaps[index]})),
    problem: answered.filter(({error}) => error).map(({name, error}) => `${name}: ${error}`).join('; '),
  };
}

/** What the answer says about each of the cameras, whatever its order is. */
function inOrder(answered, cameras) {
  const found = byName(answered, cameras);
  const isComplete = cameras.every(({name}) => ['image', ...GAPS].includes(found.get(name)?.state));
  if (!isComplete) throw Error('the answer is about other cameras');
  return cameras.map(({name}) => found.get(name));
}

/** Gives back the memory of images that are drawn or not wanted any more. */
export function release(frame) {
  for (const {bitmap} of frame.cameras) bitmap?.close();
}

/** Ends also if everything together takes too long. */
function limited(signal) {
  const timeout = AbortSignal.timeout(LONGEST_WAIT_MS);
  return signal ? AbortSignal.any([signal, timeout]) : timeout;
}

/** Retry busy responses and interrupted remote reads within one deadline.
 * The URL, including any recording and position, stays fixed across retries.
 */
async function request(path, fields, {method = 'GET', signal, read = 'json'}) {
  if (bound && path !== '/api/state') {
    if (fields?.collection_id && fields.collection_id !== bound) {
      throw Error('Recorder restarted. Reload the Player.');
    }
    fields = {...fields, collection_id: bound};
  }
  const url = `${path}?${new URLSearchParams(fields)}`;
  const reconnect = remote && method === 'GET';
  for (let pause = 40; ; pause = Math.min(2 * pause, 500)) {
    if (signal.aborted) throw explained(signal.reason, signal);
    let response;
    try {
      response = await fetch(url, {method, signal});
      // An interruption can also come after the response headers.
      if (response.ok) return await response[read]();
    } catch (error) {
      if (!reconnect || signal.aborted || !(error instanceof TypeError)) throw explained(error, signal);
      response = null;
    }
    if (response && response.status !== 503 && !(reconnect && [502, 504].includes(response.status))) {
      const {error} = await response.json().catch(() => ({}));
      const problem = Error(error ?? `the viewer answered with ${response.status}`);
      problem.status = response.status;
      throw problem;
    }
    if (response?.body) await response.body.cancel().catch(() => {});
    await new Promise(resolve => setTimeout(resolve, pause));
  }
}

function explained(error, signal) {
  if (signal.reason?.name === 'TimeoutError') {
    return Object.assign(Error('no answer before the time limit'), {temporary: true});
  }
  if (signal.aborted) return signal.reason;
  if (error instanceof TypeError) return Error('the viewer does not answer, it may have been stopped');
  return error;
}
