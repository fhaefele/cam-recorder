// Requests to the viewer.

const LONGEST_WAIT_MS = 10_000;
/** Why a camera can have no image. */
const GAPS = ['missing', 'uncertain', 'unreadable'];

/** The answer as JSON. */
export async function getJson(path, fields = {}, {method, signal} = {}) {
  const response = await request(path, fields, {method, signal: limited(signal)});
  return response.json();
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
  const response = await request('/api/frame', {...fields, reduction: reductions.join()}, {signal});
  const {header, parts} = unpack(await response.arrayBuffer());
  for (const name of ['collection_id', 'recording_id', 'position', 'alignment']) {
    if (header[name] !== fields[name]) throw Error('the answer is about another image');
  }
  if (header.trigger_relative !== triggerRelative) {
    throw Error('the trigger has moved since the recording was opened. Reload this page');
  }
  const answered = inOrder(header.cameras, cameras);
  const decoding = Promise.allSettled(answered.map(({state, image}, index) => (
    state === 'image' ? decode(parts[image], cameras[index], reductions[index]) : null)));
  try {
    const decoded = await unlessAborted(decoding, signal);
    const failed = decoded.find(({status}) => status === 'rejected');
    if (failed) throw failed.reason;
    return {
      position: header.position,
      reductions,
      cameras: answered.map(({state}, index) => ({state, bitmap: decoded[index].value})),
      problem: answered.filter(({error}) => error).map(({name, error}) => `${name}: ${error}`).join('; '),
    };
  } catch (error) {
    // A decoder that is stuck keeps its memory, but nobody has to wait for it.
    decoding.then(decoded => decoded.forEach(({value}) => value?.close()));
    throw explained(error, signal);
  }
}

/** What the answer says about each of the cameras, whatever its order is. */
function inOrder(answered, cameras) {
  const byName = new Map(answered.map(camera => [camera.name, camera]));
  const isComplete = byName.size === answered.length && byName.size === cameras.length
    && cameras.every(({name}) => ['image', ...GAPS].includes(byName.get(name)?.state));
  if (!isComplete) throw Error('the answer is about other cameras');
  const images = answered.filter(({state}) => state === 'image').map(({image}) => image);
  if (new Set(images).size !== images.length) throw Error('two cameras have the same image');
  return cameras.map(({name}) => byName.get(name));
}

async function decode(part, {width, height}, reduction) {
  if (!part) throw Error('an image is missing in the answer');
  // As they are in the file, without a colour profile.
  const bitmap = await createImageBitmap(new Blob([part], {type: 'image/png'}), {colorSpaceConversion: 'none'});
  if (bitmap.width === Math.ceil(width / reduction) && bitmap.height === Math.ceil(height / reduction)) return bitmap;
  bitmap.close();
  throw Error('an image does not have the size of its camera');
}

/** Gives back the memory of images that are drawn or not wanted any more. */
export function release(frame) {
  for (const {bitmap} of frame.cameras) bitmap?.close();
}

/** Four bytes with the length of the header, the header, and the files. */
function unpack(buffer) {
  const start = 4 + new DataView(buffer).getUint32(0);
  const header = JSON.parse(new TextDecoder().decode(new Uint8Array(buffer, 4, start - 4)));
  let next = start;
  const parts = header.parts.map(length => {
    const part = new Uint8Array(buffer, next, length);
    next += length;
    return part;
  });
  return {header, parts};
}

/** Ends also if everything together takes too long. */
function limited(signal) {
  const timeout = AbortSignal.timeout(LONGEST_WAIT_MS);
  return signal ? AbortSignal.any([signal, timeout]) : timeout;
}

function unlessAborted(promise, signal) {
  return new Promise((resolve, reject) => {
    signal.addEventListener('abort', () => reject(signal.reason), {once: true});
    if (signal.aborted) reject(signal.reason);
    promise.then(resolve, reject);
  });
}

/** Asks again for a while if the viewer is busy, for example with another tab. */
async function request(path, fields, {method = 'GET', signal}) {
  const url = `${path}?${new URLSearchParams(fields)}`;
  for (let pause = 40; ; pause = Math.min(2 * pause, 500)) {
    let response;
    try {
      response = await fetch(url, {method, signal});
    } catch (error) {
      throw explained(error, signal);
    }
    if (response.ok) return whole(response, signal);
    if (response.status !== 503 || signal.aborted) {
      const {error} = await response.json().catch(() => ({}));
      throw Error(error ?? `the viewer answered with ${response.status}`);
    }
    await new Promise(resolve => setTimeout(resolve, pause));
  }
}

/** The time limit also ends an answer that stops in the middle. */
function whole(response, signal) {
  const read = name => () => response[name]().catch(error => { throw explained(error, signal); });
  return {json: read('json'), arrayBuffer: read('arrayBuffer')};
}

function explained(error, signal) {
  if (signal.reason?.name === 'TimeoutError') return Error('no answer within 10 seconds');
  if (signal.aborted) return signal.reason;
  if (error instanceof TypeError) return Error('the viewer does not answer, it may have been stopped');
  return error;
}
