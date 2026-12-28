// Images of several cameras in one answer.

/** Four bytes with the length of the header, the header, and the files. */
export function unpack(buffer) {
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

/**
 * What an answer says about its cameras, by their names. `image` is the number of
 * a part, if there is one. Fails unless every camera is one of `cameras`, comes
 * once and has an image of its own.
 */
export function byName(answered, cameras) {
  const found = new Map(answered.map(camera => [camera.name, camera]));
  const known = new Set(cameras.map(({name}) => name));
  if (found.size !== answered.length || answered.some(({name}) => !known.has(name))) {
    throw Error('the answer is about other cameras');
  }
  const images = answered.map(({image}) => image).filter(image => (image ?? null) !== null);
  if (new Set(images).size !== images.length) throw Error('two cameras have the same image');
  return found;
}

/**
 * Decodes images that are shown together, all or none. Each is `{part, width,
 * height}` with the size that it must have, or `null`. Ends at the latest with the
 * signal, if given.
 */
export async function decodeAll(images, signal) {
  const decoding = Promise.allSettled(images.map(image => image && decode(image)));
  try {
    const decoded = await (signal ? unlessAborted(decoding, signal) : decoding);
    const failed = decoded.find(({status}) => status === 'rejected');
    if (failed) throw failed.reason;
    return decoded.map(({value}) => value);
  } catch (error) {
    // A decoder that is stuck keeps its memory, but nobody has to wait for it.
    decoding.then(decoded => decoded.forEach(({value}) => value?.close()));
    throw error;
  }
}

async function decode({part, width, height}) {
  if (!part) throw Error('an image is missing in the answer');
  // As they are in the file, without a colour profile.
  const type = part[0] === 0xff && part[1] === 0xd8 ? 'image/jpeg' : 'image/png';
  const bitmap = await createImageBitmap(new Blob([part], {type}), {colorSpaceConversion: 'none'});
  if (bitmap.width === width && bitmap.height === height) return bitmap;
  bitmap.close();
  throw Error('an image does not have the size of its camera');
}

function unlessAborted(promise, signal) {
  return new Promise((resolve, reject) => {
    signal.addEventListener('abort', () => reject(signal.reason), {once: true});
    if (signal.aborted) reject(signal.reason);
    promise.then(resolve, reject);
  });
}
