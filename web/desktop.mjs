// The desktop of the guest on a canvas, with mouse and keyboard.
import { keysym, Screen } from './screen.mjs';

/** Buttons of mouse events to those of the screen protocol. */
const buttons = (b) => (b & 1) | (b & 4 ? 2 : 0) | (b & 2 ? 4 : 0);

/** `send(type, data)` talks to the worker that runs the machine. */
export function connectDesktop(element, send, say) {
  const canvas = element.querySelector('canvas');
  const ctx = canvas.getContext('2d', { alpha: false });
  const surface = {
    size(width, height) {
      Object.assign(canvas, { width, height });
    },
    put(x, y, w, h, d) {
      ctx.putImageData(new ImageData(new Uint8ClampedArray(d.buffer, d.byteOffset, d.length), w, h), x, y);
    },
    copy: (x, y, w, h, fromX, fromY) => ctx.drawImage(canvas, fromX, fromY, w, h, x, y, w, h),
  };
  let screen = null;
  let ready = false;
  /** Keys that are down, by place. */
  const down = new Map();
  const release = () => {
    if (ready) for (const k of down.values()) screen.key(k, false);
    down.clear();
  };

  element.addEventListener('keydown', (e) => {
    const k = keysym(e);
    if (!ready || !k || e.isComposing) return;
    e.preventDefault();
    down.set(e.code, k);
    screen.key(k, true);
  });
  element.addEventListener('keyup', (e) => {
    const k = down.get(e.code);
    if (!k) return;
    e.preventDefault();
    down.delete(e.code);
    if (ready) screen.key(k, false);
  });
  element.addEventListener('blur', release);

  const at = (e) => {
    const r = canvas.getBoundingClientRect();
    return [((e.clientX - r.left) * canvas.width) / r.width, ((e.clientY - r.top) * canvas.height) / r.height];
  };
  let moved = null;
  canvas.addEventListener('pointermove', (e) => {
    // The guest needs one position per picture, not all of them.
    if (!moved && ready) requestAnimationFrame(() => {
      if (ready && moved) screen.pointer(...at(moved), buttons(moved.buttons));
      moved = null;
    });
    moved = e;
  });
  for (const type of ['pointerdown', 'pointerup', 'pointercancel']) {
    canvas.addEventListener(type, (e) => {
      if (!ready) return;
      moved = null;
      if (type === 'pointerdown') {
        element.focus();
        canvas.setPointerCapture(e.pointerId);
      }
      screen.pointer(...at(e), buttons(e.buttons));
    });
  }
  canvas.addEventListener('contextmenu', (e) => e.preventDefault());
  canvas.addEventListener(
    'wheel',
    (e) => {
      e.preventDefault();
      if (!ready || !e.deltaY) return;
      screen.pointer(...at(e), e.deltaY < 0 ? 8 : 16);
      screen.pointer(...at(e), 0);
    },
    { passive: false },
  );

  const size = () => {
    const { width, height } = element.getBoundingClientRect();
    return [Math.max(480, Math.min(1920, Math.floor(width / 4) * 4)), Math.max(320, Math.min(1200, Math.floor(height)))];
  };
  let timer;
  new ResizeObserver(() => {
    clearTimeout(timer);
    timer = setTimeout(() => ready && !element.hidden && screen.resize(...size()), 200);
  }).observe(element);

  return {
    async show() {
      element.focus();
      if (screen) return;
      const began = performance.now();
      say('Starting the desktop');
      screen = new Screen((data) => send('screen', { data }), surface);
      screen.resize(...size());
      send('desktop', { geometry: size().join('x') });
      const mine = screen;
      try {
        await mine.open();
        ready = true;
        say(`Desktop started in ${Math.round(performance.now() - began)} ms`);
        await mine.done;
      } catch (e) {
        if (mine === screen) this.ended(e.message);
      }
    },
    data: (d) => screen?.data(d),
    ended(text) {
      say(text);
      down.clear();
      screen = null;
      ready = false;
    },
  };
}
