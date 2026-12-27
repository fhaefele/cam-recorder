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

/** The pixels as they are in the file, without a colour profile. */
export function decode(part) {
  return createImageBitmap(new Blob([part], {type: 'image/png'}), {colorSpaceConversion: 'none'});
}
