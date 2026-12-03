// Run the shipping JS decoder and compare every reconstructed pixel to Wayland.
import { readFileSync, openSync, readSync } from 'node:fs';
import { performance } from 'node:perf_hooks';
import { createHash } from 'node:crypto';
const module = readFileSync(new URL('../../assets/takeover/raster.js', import.meta.url)).toString('base64');
const { Raster } = await import('data:text/javascript;base64,' + module);
globalThis.ImageData = class {
  constructor(width, height) {
    Object.assign(this, { width, height, data: new Uint8ClampedArray(width * height * 4) });
  }
};
const file = openSync(`${process.argv[2]}/frames.bgrx`, 'r');
const input = readFileSync(`${process.argv[2]}/waystream.bin`);
const raster = new Raster();
const raw = Buffer.alloc(1920 * 1080 * 4), expected = Buffer.alloc(raw.length);
let i = 0, at = 0, sequence = 0, image;
while (at < input.length) {
  if (readSync(file, raw) !== raw.length) throw Error('truncated original raster');
  const n = input.readUInt32LE(at);
  at += 4;
  let decode_ms = 0;
  if (n) {
    const packet = new Uint8Array(4 + n);
    new DataView(packet.buffer).setUint32(0, sequence++, true);
    packet.set(input.subarray(at, at + n), 4);
    const start = performance.now();
    ({ image } = await raster.apply(packet.buffer));
    decode_ms = performance.now() - start;
  }
  at += n;
  for (let p = 0; p < raw.length; p += 4) {
    expected[p] = raw[p + 2]; expected[p + 1] = raw[p + 1]; expected[p + 2] = raw[p]; expected[p + 3] = 255;
  }
  const digest = b => createHash('sha256').update(b).digest('hex');
  if (digest(image.data) !== digest(expected)) throw Error(`changed RGB pixels on frame ${i}`);
  console.log(JSON.stringify({ index: i++, decode_ms, exact_rgb: true }));
}
