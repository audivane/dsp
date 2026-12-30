/** SHA-256 helpers for the demo's pins and passage keys. */

export function bytesToHex(bytes: Uint8Array): string {
  let text = "";
  for (const byte of bytes) text += byte.toString(16).padStart(2, "0");
  return text;
}

export async function sha256Hex(data: Uint8Array | ArrayBuffer): Promise<string> {
  const bytes = data instanceof Uint8Array
    ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
    : new Uint8Array(data);
  const digest = await globalThis.crypto.subtle.digest("SHA-256", bytes as BufferSource);
  return bytesToHex(new Uint8Array(digest));
}

/** Concatenate planar channel bytes as little-endian Float64 (raw f64 memory). */
export async function planarSha256(channels: readonly Float64Array[]): Promise<string> {
  let total = 0;
  for (const channel of channels) total += channel.byteLength;
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const channel of channels) {
    bytes.set(new Uint8Array(channel.buffer, channel.byteOffset, channel.byteLength), offset);
    offset += channel.byteLength;
  }
  return sha256Hex(bytes);
}
