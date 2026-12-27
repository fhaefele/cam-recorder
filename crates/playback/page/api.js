// Requests to the viewer.

const LONGEST_WAIT_MS = 10_000;

/** The answer as JSON. */
export async function getJson(path, fields = {}, options = {}) {
  const response = await request(path, fields, options);
  return response.json();
}

/**
 * All images of one position, decoded, and which ones could not be read. Fails
 * unless the answer is about exactly what was asked for.
 */
export async function getFrame(fields, signal) {
  const response = await request('/api/frame', fields, {signal});
  const {header, parts} = unpack(await response.arrayBuffer());
  for (const name of ['collection_id', 'recording_id', 'position', 'alignment']) {
    if (header[name] !== fields[name]) throw Error('the answer is about another image');
  }
  const decoded = await Promise.allSettled(header.cameras.map(async ({state, image}) => {
    if (state !== 'image') return null;
    if (!parts[image]) throw Error('an image is missing in the answer');
    // As they are in the file, without a colour profile.
    return createImageBitmap(new Blob([parts[image]], {type: 'image/png'}), {colorSpaceConversion: 'none'});
  }));
  const frame = {
    position: header.position,
    triggerRelative: header.trigger_relative,
    cameras: header.cameras.map(({state}, index) => ({state, bitmap: decoded[index].value ?? null})),
    problem: header.cameras.filter(({error}) => error).map(({name, error}) => `${name}: ${error}`).join('; '),
  };
  const failed = decoded.find(({status}) => status === 'rejected');
  if (failed || signal?.aborted) {
    release(frame);
    throw failed?.reason ?? signal.reason;
  }
  return frame;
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

/** Asks again for a while if the viewer is busy, for example with another tab. */
async function request(path, fields, {method = 'GET', signal} = {}) {
  const timeout = AbortSignal.timeout(LONGEST_WAIT_MS);
  const either = signal ? AbortSignal.any([signal, timeout]) : timeout;
  const url = `${path}?${new URLSearchParams(fields)}`;
  for (let pause = 40; ; pause = Math.min(2 * pause, 500)) {
    let response;
    try {
      response = await fetch(url, {method, signal: either});
    } catch (error) {
      throw explained(error, signal);
    }
    if (response.ok) return whole(response, signal);
    if (response.status !== 503 || either.aborted) {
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
  if (signal?.aborted) return signal.reason;
  if (error.name === 'TimeoutError') return Error('no answer within 10 seconds');
  if (error instanceof TypeError) return Error('the viewer does not answer, it may have been stopped');
  return error;
}
