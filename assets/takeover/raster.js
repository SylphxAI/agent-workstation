// Ordered raster reconstruction is independent of the transport. Every copy
// reads the immutable previous raster, including overlapping scroll moves.
export class Raster {
  #old;
  #next;
  #sequence = 0;
  width = 0;
  height = 0;

  apply(buffer) {
    const bytes = new Uint8Array(buffer);
    const view = new DataView(buffer);
    const sequence = view.getUint32(0, true);
    const w = view.getUint16(4, true), h = view.getUint16(6, true);
    const count = view.getUint32(8, true), head = 12 + count * 10;
    if (sequence !== this.#sequence || !w || w > 8192 || !h || h > 8192 || !count || head > bytes.length) throw Error('Invalid desktop frame');
    const key = !this.#old || this.width !== w || this.height !== h;
    if (key && (count !== 1 || view.getUint16(12, true) !== 0 || view.getUint16(14, true) !== 0 ||
      view.getUint16(16, true) !== w || view.getUint16(18, true) !== h || view.getUint16(20, true) !== 65535)) throw Error('Missing desktop keyframe');
    let size = 0, l = w, t = h, r = 0, b = 0;
    const runs = [];
    for (let i = 12; i < head; i += 10) {
      const x = view.getUint16(i, true), y = view.getUint16(i + 2, true);
      const rw = view.getUint16(i + 4, true), rh = view.getUint16(i + 6, true), from = view.getUint16(i + 8, true);
      if (!rw || !rh || x + rw > w || y + rh > h || (from !== 65535 && from + rh > h)) throw Error('Invalid desktop strip');
      if (from === 65535) size += 3 * rw * rh;
      runs.push({ x, y, rw, rh, from });
      l = Math.min(l, x); t = Math.min(t, y); r = Math.max(r, x + rw); b = Math.max(b, y + rh);
    }
    if (size > 3 * w * h || (!size && head !== bytes.length)) throw Error('Invalid RGB data');
    const literals = size ? inflate(bytes.subarray(head), size) : null;
    if (key) {
      this.#next = new ImageData(w, h);
      this.#old = undefined;
      this.width = w; this.height = h;
    } else {
      this.#next ??= new ImageData(w, h);
      this.#next.data.set(this.#old.data);
    }
    const next = new Uint32Array(this.#next.data.buffer);
    const old = this.#old && new Uint32Array(this.#old.data.buffer);
    let q = 0;
    for (const { x, y, rw, rh, from } of runs) {
      for (let j = 0; j < rh; j++) {
        let at = (y + j) * w + x;
        if (from === 65535) {
          for (let k = 0; k < rw; k++, q += 3) next[at++] = 0xff000000 | literals[q] << 16 | literals[q + 1] << 8 | literals[q + 2];
        } else {
          const src = (from + j) * w + x;
          next.set(old.subarray(src, src + rw), at);
        }
      }
    }
    [this.#old, this.#next] = [this.#next, this.#old];
    this.#sequence = (sequence + 1) >>> 0;
    return { image: this.#old, l, t, w: r - l, h: b - t };
  }
}

// LZ4 block format (no frame headers; geometry supplies the decoded size).
// Match copies may overlap. Expand in powers of two to use native bulk copies.
function inflate(bytes, size) {
  const out = new Uint8Array(size);
  let src = 0, dest = 0;
  function extended(n) {
    if (n !== 15) return n;
    let x;
    do {
      if (src >= bytes.length) throw Error('Truncated desktop block');
      x = bytes[src++];
      n += x;
    } while (x === 255);
    return n;
  }
  while (src < bytes.length) {
    const token = bytes[src++];
    const literals = extended(token >>> 4);
    if (src + literals > bytes.length || dest + literals > size) throw Error('Invalid desktop literals');
    if (literals <= 12) {
      for (let i = 0; i < literals; i++) out[dest++] = bytes[src++];
    } else {
      out.set(bytes.subarray(src, src + literals), dest);
      src += literals; dest += literals;
    }
    if (src === bytes.length) break;
    if (src + 2 > bytes.length) throw Error('Truncated desktop match');
    const offset = bytes[src] | bytes[src + 1] << 8;
    src += 2;
    let match = extended(token & 15) + 4;
    if (!offset || offset > dest || dest + match > size) throw Error('Invalid desktop match');
    const start = dest - offset;
    if (match <= 16) {
      for (let i = 0; i < match; i++) out[dest++] = out[start + i];
    } else if (offset === 1) {
      out.fill(out[start], dest, dest + match);
      dest += match;
    } else if (offset >= match) {
      out.copyWithin(dest, start, start + match);
      dest += match;
    } else {
      let available = offset;
      while (match > 0) {
        const n = Math.min(available, match);
        out.copyWithin(dest, start, start + n);
        dest += n; match -= n; available += n;
      }
    }
  }
  if (dest !== size) throw Error('Truncated RGB data');
  return out;
}
