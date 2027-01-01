// Shows the screen of a VNC server (RFB 3.8) that runs in the guest. Bytes come
// from a program's output and go to its input, so no network is involved and
// pixels need no compression.

const RAW = 0;
const COPY = 1;
const RESIZE = -223;
/** Also says that the client may ask for a size. */
const SCREENS = -308;

/** X11 key codes of keys that are not characters. */
const KEYS = {
  Backspace: 0xff08, Tab: 0xff09, Enter: 0xff0d, Escape: 0xff1b, Delete: 0xffff, Insert: 0xff63,
  Home: 0xff50, ArrowLeft: 0xff51, ArrowUp: 0xff52, ArrowRight: 0xff53, ArrowDown: 0xff54,
  PageUp: 0xff55, PageDown: 0xff56, End: 0xff57, CapsLock: 0xffe5,
};
for (let i = 1; i <= 12; i++) KEYS[`F${i}`] = 0xffbd + i;
/** By place, because left and right have the same name. */
const CODES = { ShiftLeft: 0xffe1, ShiftRight: 0xffe2, ControlLeft: 0xffe3, ControlRight: 0xffe4, AltLeft: 0xffe9, AltRight: 0xfe03, MetaLeft: 0xffeb, MetaRight: 0xffec };

export function keysym({ key, code }) {
  const k = CODES[code] ?? KEYS[key];
  if (k) return k;
  const c = key.codePointAt(0);
  if (key.length !== String.fromCodePoint(c).length) return 0;
  return c < 0x100 ? c : 0x1000000 + c;
}

/** Turns a stream of chunks into reads of a wanted length. */
class Reader {
  chunks = [];
  size = 0;
  push(d) {
    this.chunks.push(d);
    this.size += d.length;
    this.check();
  }
  check() {
    if (!this.want || this.size < this.want.n) return;
    const { n, ok } = this.want;
    this.want = null;
    ok(this.take(n));
  }
  take(n) {
    const first = this.chunks[0];
    this.size -= n;
    if (first?.length > n) {
      this.chunks[0] = first.subarray(n);
      return first.subarray(0, n);
    }
    const out = new Uint8Array(n);
    for (let at = 0; at < n; ) {
      const d = this.chunks[0];
      const k = Math.min(d.length, n - at);
      out.set(d.subarray(0, k), at);
      at += k;
      if (k === d.length) this.chunks.shift();
      else this.chunks[0] = d.subarray(k);
    }
    return out;
  }
  read(n) {
    return new Promise((ok) => {
      this.want = { n, ok };
      this.check();
    });
  }
}

const view = (d) => new DataView(d.buffer, d.byteOffset, d.length);

export class Screen {
  /**
   * `send(bytes)` writes to the server. `surface` draws:
   * size(width, height), put(x, y, width, height, rgba), copy(x, y, width, height, fromX, fromY)
   */
  constructor(send, surface) {
    this.send = send;
    this.surface = surface;
    this.reader = new Reader();
  }
  data(d) {
    this.reader.push(d);
  }

  /** Resolves when the server can be used; `this.done` ends with an error. */
  async open() {
    const r = this.reader;
    await r.read(12);
    this.send(new TextEncoder().encode('RFB 003.008\n'));
    const kinds = await r.read((await r.read(1))[0]);
    if (!kinds.includes(1)) throw new Error('the screen needs a password');
    this.send(Uint8Array.of(1));
    if (view(await r.read(4)).getUint32(0)) throw new Error('the screen refused the connection');
    this.send(Uint8Array.of(1));
    const init = view(await r.read(24));
    await r.read(init.getUint32(20));
    this.size(init.getUint16(0), init.getUint16(2));
    // 32 bits per pixel in the order that a canvas has.
    this.send(Uint8Array.of(0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0));
    const kinds2 = [COPY, RAW, SCREENS, RESIZE];
    const b = new DataView(new ArrayBuffer(4 + kinds2.length * 4));
    b.setUint8(0, 2);
    b.setUint16(2, kinds2.length);
    kinds2.forEach((k, i) => b.setInt32(4 + i * 4, k));
    this.send(new Uint8Array(b.buffer));
    this.request(false);
    this.done = this.loop();
  }

  size(width, height) {
    this.width = width;
    this.height = height;
    this.surface.size(width, height);
  }
  request(changes) {
    const b = new DataView(new ArrayBuffer(10));
    b.setUint8(0, 3);
    b.setUint8(1, changes ? 1 : 0);
    b.setUint16(6, this.width);
    b.setUint16(8, this.height);
    this.send(new Uint8Array(b.buffer));
  }

  async loop() {
    const r = this.reader;
    for (;;) {
      const [type] = await r.read(1);
      if (type === 0) await this.update();
      else if (type === 1) await r.read(view(await r.read(5)).getUint16(3) * 6);
      else if (type === 3) await r.read(view(await r.read(7)).getUint32(3));
      else if (type !== 2) throw new Error(`unknown message ${type} from the screen`);
    }
  }
  async update() {
    const r = this.reader;
    const n = view(await r.read(3)).getUint16(1);
    // Ask now, so that the guest draws the next picture meanwhile.
    this.request(true);
    for (let i = 0; i < n; i++) {
      const h = view(await r.read(12));
      const [x, y, w, height] = [0, 2, 4, 6].map((o) => h.getUint16(o));
      const kind = h.getInt32(8);
      if (kind === RAW) {
        if (!w || !height) continue;
        const d = await r.read(w * height * 4);
        for (let p = 3; p < d.length; p += 4) d[p] = 255;
        this.surface.put(x, y, w, height, d);
      } else if (kind === COPY) {
        const from = view(await r.read(4));
        this.surface.copy(x, y, w, height, from.getUint16(0), from.getUint16(2));
      } else if (kind === RESIZE || kind === SCREENS) {
        if (kind === SCREENS) {
          this.screens = (await r.read(view(await r.read(4)).getUint8(0) * 16)).slice();
          if (!this.sizable) {
            this.sizable = true;
            if (this.wanted) this.resize(...this.wanted);
          }
        }
        if (w !== this.width || height !== this.height) {
          this.size(w, height);
          this.request(false);
        }
      } else throw new Error(`unknown encoding ${kind} from the screen`);
    }
  }

  /** Ask for a size. The server may refuse, or not know how. */
  resize(width, height) {
    this.wanted = [width, height];
    if (!this.sizable || (width === this.width && height === this.height)) return;
    const b = new DataView(new ArrayBuffer(24));
    b.setUint8(0, 251);
    b.setUint16(2, width);
    b.setUint16(4, height);
    b.setUint8(6, 1);
    // Keep the number of the first screen.
    new Uint8Array(b.buffer).set(this.screens.subarray(0, 4), 8);
    b.setUint16(16, width);
    b.setUint16(18, height);
    this.send(new Uint8Array(b.buffer));
  }

  key(sym, down) {
    const b = new DataView(new ArrayBuffer(8));
    b.setUint8(0, 4);
    b.setUint8(1, down ? 1 : 0);
    b.setUint32(4, sym);
    this.send(new Uint8Array(b.buffer));
  }
  /** `buttons`: 1 left, 2 middle, 4 right, 8 wheel up, 16 wheel down. */
  pointer(x, y, buttons) {
    const clamp = (v, max) => Math.max(0, Math.min(max - 1, Math.round(v)));
    const b = new DataView(new ArrayBuffer(6));
    b.setUint8(0, 5);
    b.setUint8(1, buttons);
    b.setUint16(2, clamp(x, this.width));
    b.setUint16(4, clamp(y, this.height));
    this.send(new Uint8Array(b.buffer));
  }
}
