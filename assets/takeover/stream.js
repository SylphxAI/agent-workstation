import { Raster } from './raster.js';

// The binary transport carries raster updates and their ordered sequence
// acknowledgments. Viewer input travels in separately typed messages.
export class DesktopStream extends EventTarget {
  #ws;
  #canvas;
  #since;
  #live = false;
  #pressed = new Map();
  viewOnly = true;

  constructor(frame, url, since) {
    super();
    this.#since = since;
    const canvas = this.#canvas = document.createElement('canvas');
    canvas.width = canvas.height = 0;
    canvas.tabIndex = 0;
    canvas.setAttribute('aria-label', 'Remote desktop');
    frame.replaceChildren(canvas);
    canvas.addEventListener('keydown', e => {
      if (this.viewOnly || e.isComposing || !remoteKey(e.key)) return;
      e.preventDefault();
      if (e.repeat || this.#pressed.has(e.code)) return;
      this.#pressed.set(e.code, e.key);
      this.sendKey(e.key, true);
    });
    canvas.addEventListener('keyup', e => {
      const key = this.#pressed.get(e.code);
      if (key === undefined) return;
      e.preventDefault();
      this.#pressed.delete(e.code);
      this.sendKey(key, false);
    });
    canvas.addEventListener('blur', () => this.reset());
    const context = canvas.getContext('2d', { alpha: false });
    const ws = this.#ws = new WebSocket(url, 'waystream.v1');
    ws.binaryType = 'arraybuffer';
    const raster = new Raster();
    let queued = Promise.resolve();
    ws.onmessage = ({ data }) => {
      queued = queued.then(async () => {
        if (ws.readyState !== WebSocket.OPEN) return;
        const { image, l, t, w, h } = await raster.apply(data);
        if (ws.readyState !== WebSocket.OPEN) return;
        if (canvas.width !== image.width || canvas.height !== image.height) {
          canvas.width = image.width; canvas.height = image.height;
          this.dispatchEvent(new Event('resize'));
        }
        context.putImageData(image, 0, 0, l, t, w, h);
        ws.send(data.slice(0, 4));
        if (!this.#live) {
          this.#live = true;
          this.dispatchEvent(new Event('connect'));
        }
      }).catch(() => this.disconnect());
    };
    ws.onclose = () => this.dispatchEvent(new Event('disconnect'));
    ws.onerror = () => this.disconnect();
  }

  #send(type, fields) {
    const since = this.#since();
    if (!this.viewOnly && since && this.#ws.readyState === WebSocket.OPEN) {
      this.#ws.send(JSON.stringify({ type, since, ...fields }));
    }
  }

  reset() {
    this.#pressed.clear();
    this.#send('reset', {});
  }
  sendPointer(x, y, mask) { this.#send('pointer', { x: Math.floor(x), y: Math.floor(y), mask }); }
  sendKey(name, down) {
    if (typeof down === 'boolean') this.#send('key', { name, down });
    else { this.sendKey(name, true); this.sendKey(name, false); }
  }
  focus(options) { this.#canvas.focus(options); }
  disconnect() { this.#ws.close(); }
}

function remoteKey(key) {
  return key && key !== 'Unidentified' && key !== 'Dead' && key !== 'Process' && key !== 'CapsLock';
}
