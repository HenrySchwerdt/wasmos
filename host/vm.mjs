// Platform-neutral host for the wasmos VM. Works in Node, browsers and
// Cloudflare Workers; the platform supplies image loading and TCP.

import { Display } from './display.mjs';
import { Scheduler } from './scheduler.mjs';

const te = new TextEncoder();
// (func (return_call 0))
const TAIL_CALLS = WebAssembly.validate(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 6, 1, 4, 0, 18, 0, 11));
// f64x2.relaxed_madd may round once or twice; only once is a real FMA.
const FMA = (() => {
  // prettier-ignore
  const code = Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 1, 96, 3, 124, 124, 124, 1, 124, 3, 2, 1, 0, 7, 5, 1, 1, 102, 0, 0,
    10, 22, 1, 20, 0, 32, 0, 253, 20, 32, 1, 253, 20, 32, 2, 253, 20, 253, 135, 2, 253, 33, 0, 11);
  if (!WebAssembly.validate(code)) return false;
  const { f } = new WebAssembly.Instance(new WebAssembly.Module(code)).exports;
  const e = 2 ** -30;
  return f(1 + e, 1 + e, -1 - 2 * e) === e * e;
})();
const bytes = (d) => (typeof d === 'string' ? te.encode(d) : d);

/** Bytes of an unpacked image chunk, except the last */
const CHUNK = 256 * 1024;

export async function gunzip(data) {
  // Some servers already unpack .gz files. There can be such files inside.
  if (data.byteLength === CHUNK) return new Uint8Array(data);
  const head = new Uint8Array(data.buffer ?? data, data.byteOffset ?? 0, 2);
  if (head[0] !== 0x1f || head[1] !== 0x8b) return new Uint8Array(data);
  const s = new Blob([data]).stream().pipeThrough(new DecompressionStream('gzip'));
  return new Uint8Array(await new Response(s).arrayBuffer());
}
async function gzip(data) {
  const s = new Blob([data]).stream().pipeThrough(new CompressionStream('gzip'));
  return new Uint8Array(await new Response(s).arrayBuffer());
}

const ENV = {
  PATH: '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
  HOME: '/root',
  USER: 'root',
  LANG: 'C.UTF-8',
  TERM: 'xterm-256color',
};

/** A process started from the host. */
export class Process {
  constructor(vm, pid) {
    this.vm = vm;
    this.pid = pid;
    this.onoutput = null;
    this.buffered = [];
    this.exit = new Promise((r) => (this.done = r));
  }
  /** `data` null means end of input. */
  write(data, eof = false) {
    const d = data === null ? new Uint8Array() : bytes(data);
    this.vm.pass(d, (p, n) => this.vm.x.input(this.pid, p, n, eof || data === null ? 1 : 0));
    this.vm.wake();
  }
  resize(rows, cols) {
    this.vm.x.resize(this.pid, rows, cols);
    this.vm.wake();
  }
  kill(signal = 15) {
    this.vm.x.kill(this.pid, signal);
    this.vm.wake();
  }
}

/** Start a command with `spawn` and wait for its end. */
export async function collect(spawn, cmd, { stdin, timeout, ...options } = {}) {
  const input = stdin ?? null;
  const proc = await spawn(typeof cmd === 'string' ? ['/bin/bash', '-c', cmd] : cmd, { ...options, input });
  const out = { 1: [], 2: [] };
  for (const [d, stream] of proc.buffered.splice(0)) out[stream].push(d);
  proc.onoutput = (d, stream) => out[stream].push(d);
  // `spawn` may have sent it already.
  if (!proc.fed) proc.write(input, true);
  let timer;
  let timedOut = false;
  if (timeout) {
    timer = setTimeout(() => {
      timedOut = true;
      proc.kill(9);
    }, timeout);
  }
  const code = await proc.exit;
  clearTimeout(timer);
  const text = async (l) => await new Blob(l).text();
  return { code, stdout: await text(out[1]), stderr: await text(out[2]), timedOut };
}

/** Numbers of the 4 KiB pages that are not zero, or differ from a template. */
function changedPages(all, template) {
  const words = new Int32Array(all.buffer);
  const base = template && new Int32Array(template.memory.buffer, template.memory.byteOffset, template.memory.length / 4);
  const pages = [];
  let k = 0;
  for (let p = 0; p < all.length / 4096; p++) {
    const at = p * 1024;
    let differs = false;
    if (base && k < template.pages.length && template.pages[k] === p) {
      const b = k++ * 1024;
      for (let i = 0; i < 1024 && !differs; i++) differs = words[at + i] !== base[b + i];
    } else {
      for (let i = 0; i < 1024 && !differs; i++) differs = words[at + i] !== 0;
    }
    if (differs) pages.push(p);
  }
  return Uint32Array.from(pages);
}

/** Copy 4 KiB pages to their places; neighbours in one go. */
function putPages(all, pages, data) {
  for (let i = 0; i < pages.length; ) {
    let n = 1;
    while (i + n < pages.length && pages[i + n] === pages[i] + n) n++;
    all.set(data.subarray(i * 4096, (i + n) * 4096), pages[i] * 4096);
    i += n;
  }
}

export class VM {
  /**
   * options:
   *   module       WebAssembly.Module of wasmos.wasm
   *   load(name)   returns gzip data of an image file: "index" or a chunk number
   *   connect({hostname, port, onopen, ondata, onclose}) opens TCP and returns
   *                {write(bytes), end(), destroy(), pause(), resume()}; optional
   *   memoryLimit  bytes that the guest may use, including its files. Above it
   *                writes fail, or the largest process is killed.
   *   scheduler    shared by VMs that run on the same thread; optional
   *   weight, cpus share of the CPU time, and upper limit (1 is a full core)
   *   slice        milliseconds of guest work before the event loop runs
   *   jit          jumps to a place before it is compiled; 0 interprets only,
   *                for platforms that cannot compile at run time
   *   code         WebAssembly.Module with code that was compiled in advance,
   *                see `exportCode`; also works where `jit` must be 0
   *   onidle(ms)   all programs wait, for an event or at most `ms`; optional
   *   unpack       turns what `load` returns into the contents; gunzip
   *   readAhead    most image chunks to load before they are needed
   *   turns        scheduler turns per slice, for platforms with a frozen clock
   */
  static async create(options) {
    const vm = new VM(options);
    const index = vm.options.unpack(await options.load('index'));
    vm.instantiate();
    vm.x.read_ahead(vm.options.readAhead);
    const d = await index;
    const r = vm.pass(d, (p, n) => vm.x.boot(p, n, vm.options.memoryLimit));
    if (r !== 0) throw new Error('invalid image index');
    vm.startJit();
    return vm;
  }

  /**
   * Continue from a snapshot; much cheaper than `create`. One that was made
   * with a template needs the same template here.
   */
  static async restore(options, snapshot, template) {
    const vm = new VM(options);
    // For the guest, time stood still; `elapsed` makes it notice the pause.
    const elapsed = options.elapsed ? Date.now() - snapshot.date : 0;
    vm.clock = snapshot.clock + elapsed - performance.now();
    vm.instantiate();
    const data = snapshot.gzip ? await gunzip(snapshot.memory) : snapshot.memory;
    const mem = vm.x.memory;
    // Initial data of the module; what is added now is zero.
    new Uint8Array(mem.buffer).fill(0);
    const missing = snapshot.size - mem.buffer.byteLength;
    if (missing > 0) mem.grow(missing / 65536);
    const all = new Uint8Array(mem.buffer);
    if (template) putPages(all, template.pages, template.memory);
    putPages(all, snapshot.pages, data);
    // The snapshot refers to compiled code of its own instance.
    vm.startJit();
    vm.x.read_ahead(vm.options.readAhead);
    vm.x.set_memory(vm.options.memoryLimit);
    for (const pid of snapshot.pids) vm.processes.set(pid, new Process(vm, pid));
    for (const id of snapshot.sockets) vm.x.net_eof(id);
    return vm;
  }

  constructor(options) {
    // With code from the start, only what runs long is worth compiling.
    this.options = { memoryLimit: 1024 * 1024 * 1024, slice: 10, jit: options.code ? 40000 : 4000, turns: 0xffffffff, unpack: gunzip, readAhead: 16, ...options };
    this.processes = new Map();
    this.sockets = new Map();
    this.pending = new Map();
    this.clock = 1000;
    this.scheduler = this.options.scheduler ?? new Scheduler();
  }

  instantiate() {
    const mem = (p, n) => new Uint8Array(this.x.memory.buffer, p >>> 0, n);
    const str = (p, n) => new TextDecoder().decode(mem(p, n).slice());
    const host = {
      real_ms: () => Date.now(),
      mono_ms: () => this.clock + performance.now(),
      random: (p, n) => {
        for (let i = 0; i < n; i += 65536) crypto.getRandomValues(mem(p + i, Math.min(65536, n - i)));
      },
      output: (id, stream, p, n) => {
        const proc = this.processes.get(id);
        const d = mem(p, n).slice();
        if (proc?.onoutput) proc.onoutput(d, stream);
        else proc?.buffered.push([d, stream]);
      },
      exited: (id, code) => {
        this.processes.get(id)?.done(code);
        this.processes.delete(id);
      },
      chunk: (id) => void this.loadChunk(id),
      net_connect: (id, p, n, port) => this.netConnect(id, str(p, n), port),
      net_send: (id, p, n) => this.sockets.get(id)?.write(mem(p, n).slice()),
      net_close: (id, close) => {
        const s = this.sockets.get(id);
        if (close) this.sockets.delete(id);
        close ? s?.destroy() : s?.end();
      },
      jit: (p, n, size) => {
        try {
          const table = this.x.__indirect_function_table;
          if (table.length < size) table.grow(Math.max(size - table.length, 256));
          // Linking fills in the table entries.
          new WebAssembly.Instance(new WebAssembly.Module(mem(p, n)), this.jitImports);
          return 1;
        } catch (e) {
          if (this.options.strict) throw e;
          return 0;
        }
      },
    };
    // For several CPUs, which only crates/hypervisor has.
    Object.assign(host, { lock: () => 0, unlock() {}, wake() {} });
    this.x = new WebAssembly.Instance(this.options.module, { host }).exports;
  }

  startJit() {
    const { memory, __indirect_function_table: table, jit_slow: slow } = this.x;
    this.jitImports = { e: { memory, table, slow } };
    const ready = this.options.code;
    const list = ready && new Uint8Array(WebAssembly.Module.customSections(ready, 'regions')[0]);
    let base = -1;
    if (ready && TAIL_CALLS) {
      base = table.length;
      table.grow((list.length - 8) / 10);
      try {
        new WebAssembly.Instance(ready, { e: { ...this.jitImports.e, base } });
      } catch (e) {
        if (this.options.strict) throw e;
        base = -1;
      }
    }
    this.x.jit_enable(this.options.jit, TAIL_CALLS ? 1 : 0, this.options.portable || !FMA ? 0 : 1, table.length);
    if (base >= 0 && !this.pass(list, (p, n) => this.x.jit_ready(p, n, base)) && this.options.strict) throw new Error('the code is from another version');
  }

  /** Use code from `exportCode` from now on. */
  addCode(module) {
    this.options.code = module;
    if (!this.stopped) this.startJit();
  }

  /** Keep what is compiled from now on for `exportCode`. */
  recordCode(jit) {
    Object.assign(this.options, { jit, portable: true });
    this.startJit();
    this.x.jit_record();
  }
  /** Bytes of a module for the option `code` of any VM of the same version. */
  exportCode() {
    const n = this.x.jit_export();
    return new Uint8Array(this.x.memory.buffer, this.x.out_ptr() >>> 0, n).slice();
  }

  /** Copy data into the VM and hand it to `f(pointer, length)`. */
  pass(data, f) {
    const p = this.x.alloc(data.length);
    new Uint8Array(this.x.memory.buffer, p >>> 0, data.length).set(data);
    return f(p, data.length);
  }

  async loadChunk(id) {
    const job = (async () => {
      for (let attempt = 0; ; attempt++) {
        try {
          return await this.options.unpack(await this.options.load(String(id)));
        } catch (e) {
          if (attempt === 3) throw e;
          await new Promise((r) => setTimeout(r, 100 << attempt));
        }
      }
    })();
    this.pending.set(id, job);
    try {
      const d = await job;
      this.pass(d, (p, n) => this.x.chunk_ready(id, p, n));
      // First, because the guest may run at once and find nothing more to do.
      this.pending.delete(id);
      this.wake();
    } catch (e) {
      this.fail(new Error(`image chunk ${id} cannot be loaded: ${e.message}`));
      this.pending.delete(id);
    }
  }

  netConnect(id, hostname, port) {
    if (!this.options.connect) {
      queueMicrotask(() => {
        this.x.net_connected(id, 0);
        this.wake();
      });
      return;
    }
    let open = false;
    const s = this.options.connect({
      hostname,
      port,
      onopen: () => {
        open = true;
        this.x.net_connected(id, 1);
        this.wake();
      },
      ondata: (d) => {
        const waiting = this.pass(d, (p, n) => this.x.net_data(id, p, n));
        if (waiting > 1 << 20 && s.pause) {
          s.pause();
          this.paused = true;
        }
        this.wake();
      },
      onclose: () => {
        if (open) this.x.net_eof(id);
        else this.x.net_connected(id, 0);
        this.wake();
      },
    });
    this.sockets.set(id, s);
  }

  /** Something changed: run the guest soon. */
  wake() {
    if (!this.error && !this.stopped) this.scheduler.wake(this);
  }

  fail(error) {
    this.error = error;
    for (const p of this.processes.values()) p.done(Promise.reject(error));
    this.processes.clear();
  }

  /** Called by the scheduler: run one slice. */
  step() {
    if (this.error || this.stopped) return 'wait';
    let r;
    try {
      r = this.x.run(this.options.slice, this.options.turns);
    } catch (e) {
      // A trap in the emulator; the VM cannot go on.
      this.fail(e);
      return 'wait';
    }
    this.screen?.update();
    if (this.paused) {
      this.paused = false;
      for (const s of this.sockets.values()) s.resume?.();
    }
    if (r === -1) return 'again';
    const ms = r < 0 ? Infinity : r;
    this.options.onidle?.(ms);
    return ms === Infinity ? 'wait' : ms;
  }

  /** Never run again. The VM can still be read and copied. */
  stop() {
    this.stopped = true;
    this.scheduler.remove(this);
    for (const s of this.sockets.values()) s.destroy();
    this.sockets.clear();
  }

  // --- API -----------------------------------------------------------------

  /** Start a program. options: env, cwd, tty: {rows, cols} */
  spawn(argv, { env = {}, cwd = '/root', tty } = {}) {
    if (this.error) throw this.error;
    const e = Object.entries({ ...ENV, ...env }).map(([k, v]) => `${k}=${v}`);
    const parts = [cwd, ...argv, ...e].map(bytes);
    const buf = new Uint8Array(8 + parts.reduce((n, p) => n + 4 + p.length, 0));
    const v = new DataView(buf.buffer);
    v.setUint32(0, argv.length, true);
    v.setUint32(4, e.length, true);
    let at = 8;
    for (const p of parts) {
      v.setUint32(at, p.length, true);
      buf.set(p, at + 4);
      at += 4 + p.length;
    }
    const pid = this.pass(buf, (p, n) => this.x.spawn(p, n, tty?.rows ?? 0, tty?.cols ?? 0));
    if (pid < 0) throw Object.assign(new Error(`cannot start ${argv[0]}: errno ${-pid}`), { errno: -pid });
    const proc = new Process(this, pid);
    this.processes.set(pid, proc);
    this.wake();
    return proc;
  }

  /**
   * Plug in a display with keyboard and pointer: /dev/dri and /dev/input in the
   * guest. See `Display` for `surface`. Another call shows it somewhere else.
   */
  display(surface, size = { width: 1280, height: 720 }) {
    return (this.screen = new Display(this, surface, size));
  }

  /** Run a shell command (or argv) to its end and collect the output. */
  async exec(cmd, options) {
    return collect((argv, o) => this.spawn(argv, o), cmd, options);
  }

  writeFile(path, data, mode = 0o644) {
    const p = bytes(path);
    const d = bytes(data);
    const b = new Uint8Array(p.length + d.length);
    b.set(p);
    b.set(d, p.length);
    if (!this.pass(b, (q, n) => this.x.put_file(q, n, p.length, mode))) throw new Error(`cannot write ${path}`);
  }

  async readFile(path) {
    for (;;) {
      const n = this.pass(bytes(path), (p, l) => this.x.get_file(p, l));
      if (n >= 0) return new Uint8Array(this.x.memory.buffer, this.x.out_ptr() >>> 0, n).slice();
      if (n !== -11) throw Object.assign(new Error(`cannot read ${path}: errno ${-n}`), { errno: -n });
      await Promise.all(this.pending.values());
    }
  }

  /**
   * Copy the whole state of the VM. Running programs are part of it; open TCP
   * connections are not and look closed after `restore`. With `template`, only
   * pages that differ from it are kept. `asTemplate` makes such a
   * template; "small" leaves out decoded code, for sending it over a network.
   */
  async snapshot({ compress = true, template, asTemplate = false } = {}) {
    while (this.pending.size) await Promise.all(this.pending.values());
    // Puts back the code that compiled code had replaced.
    this.x.jit_enable(0, 0, 0, 0);
    this.x.trim(asTemplate === 'small' ? 2 : asTemplate ? 1 : 0);
    const all = new Uint8Array(this.x.memory.buffer);
    const pages = changedPages(all, template);
    const memory = new Uint8Array(pages.length * 4096);
    for (let i = 0; i < pages.length; i++) memory.set(all.subarray(pages[i] * 4096, (pages[i] + 1) * 4096), i * 4096);
    const snapshot = {
      size: all.length,
      pages,
      clock: this.clock + performance.now(),
      date: Date.now(),
      pids: [...this.processes.keys()],
      sockets: [...this.sockets.keys()],
      gzip: compress,
    };
    if (!this.stopped) this.startJit();
    snapshot.memory = compress ? await gzip(memory) : memory;
    return snapshot;
  }

  stats() {
    return {
      syscalls: this.x.stat(0),
      guestMemory: this.x.stat(1) * 4096,
      processes: this.x.stat(2),
      sockets: this.sockets.size,
      chunks: this.x.stat(3),
      regions: this.x.stat(4),
      modules: this.x.stat(5),
      memory: this.x.stat(6) * 4096,
      oomKills: this.x.stat(7),
      wasmMemory: this.x.memory.buffer.byteLength,
      cpu: this.share?.used ?? 0,
    };
  }
}
