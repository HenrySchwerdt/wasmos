// The display of a VM (see crates/core/src/drm.rs and input.rs): pictures of
// the guest go to a surface, keys and pointer movements to the guest.

/** Keys by place, as in `KeyboardEvent.code`, to numbers of Linux. */
const KEYS = { ArrowUp: 103, ArrowLeft: 105, ArrowRight: 106, ArrowDown: 108, Home: 102, PageUp: 104, End: 107, PageDown: 109, Insert: 110, Delete: 111,
  NumpadEnter: 96, ControlRight: 97, NumpadDivide: 98, PrintScreen: 99, AltRight: 100, Pause: 119, MetaLeft: 125, MetaRight: 126, ContextMenu: 127,
  NumLock: 69, ScrollLock: 70, IntlBackslash: 86, F11: 87, F12: 88, IntlRo: 89, IntlYen: 124, NumpadEqual: 117, AudioVolumeMute: 113, AudioVolumeDown: 114, AudioVolumeUp: 115 };
const row = (first, names) => names.forEach((n, i) => (KEYS[n] = first + i));
const letters = (s) => [...s].map((c) => `Key${c}`);
row(1, ['Escape', ...[...'1234567890'].map((c) => `Digit${c}`), 'Minus', 'Equal', 'Backspace', 'Tab', ...letters('QWERTYUIOP'), 'BracketLeft', 'BracketRight', 'Enter', 'ControlLeft',
  ...letters('ASDFGHJKL'), 'Semicolon', 'Quote', 'Backquote', 'ShiftLeft', 'Backslash', ...letters('ZXCVBNM'), 'Comma', 'Period', 'Slash', 'ShiftRight', 'NumpadMultiply', 'AltLeft', 'Space', 'CapsLock',
  ...Array.from({ length: 10 }, (_, i) => `F${i + 1}`)]);
row(71, ['Numpad7', 'Numpad8', 'Numpad9', 'NumpadSubtract', 'Numpad4', 'Numpad5', 'Numpad6', 'NumpadAdd', 'Numpad1', 'Numpad2', 'Numpad3', 'Numpad0', 'NumpadDecimal']);
export const keycode = (code) => KEYS[code] ?? 0;

const PLAIN = "`1234567890-=[]\\;',./ \n\t";
const SHIFTED = '~!@#$%^&*()_+{}|:"<>?';
const PLACES = ['Backquote', ...[...'1234567890'].map((c) => `Digit${c}`), 'Minus', 'Equal', 'BracketLeft', 'BracketRight', 'Backslash', 'Semicolon', 'Quote', 'Comma', 'Period', 'Slash', 'Space', 'Enter', 'Tab'];
/** Place of a character on a US keyboard, and if it needs Shift. */
function placeOf(c) {
  if (/[a-z]/i.test(c)) return [`Key${c.toUpperCase()}`, c !== c.toLowerCase()];
  const i = PLAIN.indexOf(c);
  const k = i >= 0 ? i : SHIFTED.indexOf(c);
  return [PLACES[k], i < 0];
}

const [KEY, REL, ABS] = [1, 2, 3];
const [KEYBOARD, POINTER] = [0, 1];
/** Largest value of a pointer axis */
const AXIS = 32767;

export class Display {
  /**
   * `surface` shows the picture:
   *   size(width, height)         0 by 0 if the guest turned it off
   *   put(x, y, width, height, rgba)   the bytes are only valid during the call
   *   cursor(width, height, rgba) image of the mouse pointer, 0 by 0 for none
   *   move(x, y)                  left upper corner of that image
   *   done()                      all changes are there; optional
   */
  constructor(vm, surface, { width, height }) {
    this.vm = vm;
    this.surface = surface;
    this.width = 0;
    this.height = 0;
    this.buttons = 0;
    this.fresh = true;
    this.resize(width, height);
  }

  /** Ask for another size; the guest decides. */
  resize(width, height) {
    this.vm.x.display(width, height);
    this.vm.wake();
  }

  /** Called by the VM after the guest ran. */
  update() {
    let changed = false;
    for (;;) {
      const at = this.vm.x.display_update(this.fresh ? 1 : 0) >>> 0;
      this.fresh = false;
      // Making a copy can have moved the memory.
      const { buffer } = this.vm.x.memory;
      const [kind, x, y, width, height, data] = new Int32Array(buffer, at, 6);
      if (!kind) break;
      changed = true;
      const rgba = new Uint8ClampedArray(buffer, data >>> 0, kind === 2 || kind === 3 ? width * height * 4 : 0);
      if (kind === 1) {
        Object.assign(this, { width, height });
        this.surface.size(width, height);
      } else if (kind === 2) this.surface.put(x, y, width, height, rgba);
      else if (kind === 3) this.surface.cursor(width, height, rgba);
      else this.surface.move(x, y);
    }
    if (changed) this.surface.done?.();
  }

  send(device, ...events) {
    for (const [kind, code, value] of events) this.vm.x.device_event(device, kind, code, value);
    this.vm.x.device_event(device, 0, 0, 0);
    this.vm.wake();
  }
  /** `code` as in `KeyboardEvent.code` */
  key(code, down) {
    const k = keycode(code);
    if (k) this.send(KEYBOARD, [KEY, k, down ? 1 : 0]);
  }
  /** Type with a US keyboard. */
  type(text) {
    for (const c of text) {
      const [place, shift] = placeOf(c);
      if (shift) this.key('ShiftLeft', true);
      this.key(place, true);
      this.key(place, false);
      if (shift) this.key('ShiftLeft', false);
    }
  }
  /** Place in pixels; `buttons` as in `MouseEvent.buttons` */
  pointer(x, y, buttons = 0) {
    const axis = (v, size) => Math.max(0, Math.min(AXIS, Math.round((v * (AXIS + 1)) / (size || 1))));
    const events = [[ABS, 0, axis(x, this.width)], [ABS, 1, axis(y, this.height)]];
    // Left, right, middle, back, forward
    for (let i = 0; i < 5; i++) if ((buttons ^ this.buttons) >> i & 1) events.push([KEY, 0x110 + i, buttons >> i & 1]);
    this.buttons = buttons;
    this.send(POINTER, ...events);
  }
  /** Turn the wheel; 1 is a notch down or to the right. */
  wheel(down, right = 0) {
    const events = [];
    for (const [v, code, fine] of [[-down, 8, 11], [right, 6, 12]]) {
      if (v) events.push([REL, fine, Math.round(v * 120)]);
      if (Math.trunc(v)) events.push([REL, code, Math.trunc(v)]);
    }
    if (events.length) this.send(POINTER, ...events);
  }
}

/** A surface in memory, for programs without a screen. */
export class Picture {
  width = 0;
  height = 0;
  rgba = new Uint8ClampedArray();
  pointer = { width: 0, height: 0, rgba: new Uint8ClampedArray(), x: 0, y: 0 };
  /** How many times it changed */
  changes = 0;
  size(width, height) {
    Object.assign(this, { width, height, rgba: new Uint8ClampedArray(width * height * 4) });
  }
  put(x, y, w, h, rgba) {
    for (let i = 0; i < h; i++) this.rgba.set(rgba.subarray(i * w * 4, (i + 1) * w * 4), ((y + i) * this.width + x) * 4);
  }
  cursor(width, height, rgba) {
    Object.assign(this.pointer, { width, height, rgba: rgba.slice() });
  }
  move(x, y) {
    Object.assign(this.pointer, { x, y });
  }
  done() {
    this.changes++;
  }
  /** Picture with the mouse pointer on it */
  flat() {
    const out = this.rgba.slice();
    const p = this.pointer;
    for (let y = Math.max(0, -p.y); y < p.height && y + p.y < this.height; y++) {
      for (let x = Math.max(0, -p.x); x < p.width && x + p.x < this.width; x++) {
        const [from, to] = [(y * p.width + x) * 4, ((y + p.y) * this.width + x + p.x) * 4];
        const a = p.rgba[from + 3] / 255;
        for (let c = 0; c < 3; c++) out[to + c] = p.rgba[from + c] * a + out[to + c] * (1 - a);
      }
    }
    return out;
  }
}

/** A PNG file of a picture */
export async function png(picture) {
  const { width, height } = picture;
  const rgba = picture.flat();
  const raw = new Uint8Array((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) raw.set(rgba.subarray(y * width * 4, (y + 1) * width * 4), y * (width * 4 + 1) + 1);
  const packed = new Uint8Array(await new Response(new Blob([raw]).stream().pipeThrough(new CompressionStream('deflate'))).arrayBuffer());
  const table = Uint32Array.from({ length: 256 }, (_, n) => {
    for (let k = 0; k < 8; k++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1;
    return n;
  });
  const chunk = (name, data) => {
    const b = new Uint8Array(data.length + 12);
    const v = new DataView(b.buffer);
    v.setUint32(0, data.length);
    b.set(new TextEncoder().encode(name), 4);
    b.set(data, 8);
    let c = -1;
    for (const x of b.subarray(4, data.length + 8)) c = table[(c ^ x) & 255] ^ (c >>> 8);
    v.setUint32(data.length + 8, ~c);
    return b;
  };
  const head = new Uint8Array([0, 0, 0, 0, 0, 0, 0, 0, 8, 6, 0, 0, 0]);
  const v = new DataView(head.buffer);
  v.setUint32(0, width);
  v.setUint32(4, height);
  return new Uint8Array(await new Blob([Uint8Array.of(137, 80, 78, 71, 13, 10, 26, 10), chunk('IHDR', head), chunk('IDAT', packed), chunk('IEND', new Uint8Array())]).arrayBuffer());
}
