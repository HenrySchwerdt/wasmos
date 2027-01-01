// Platform-neutral host for the wasmos VM. Works in Node, browsers and
// Cloudflare Workers; the platform supplies image loading and TCP.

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

export async function gunzip(data) {
  // Some servers already unpack .gz files.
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

export class VM {
  /**
   * options:
   *   module       WebAssembly.Module of wasmos.wasm
   *   load(name)   returns gzip data of an image file: "index" or a chunk number
   *   connect({hostname, port, onopen, ondata, onclose}) opens TCP and returns
   *                {write(bytes), end(), destroy(), pause(), resume()}; optional
   *   memoryLimit  bytes above which cached image pages are dropped
   *   slice        milliseconds of guest work before the event loop runs
   *   jit          jumps to a place before it is compiled; 0 interprets only,
   *                for platforms that cannot compile at run time
   *   turns        scheduler turns per slice, for platforms with a frozen clock
   */
  static async create(options) {
    const vm = new VM(options);
    const index = gunzip(await options.load('index'));
    vm.instantiate();
    const d = await index;
    const r = vm.pass(d, (p, n) => vm.x.boot(p, n, vm.options.memoryLimit));
    if (r !== 0) throw new Error('invalid image index');
    vm.startJit();
    return vm;
  }

  /** Continue from a snapshot; much cheaper than `create`. */
  static async restore(options, snapshot) {
    const vm = new VM(options);
    vm.clock = snapshot.clock - performance.now();
    vm.instantiate();
    const data = snapshot.gzip ? await gunzip(snapshot.memory) : snapshot.memory;
    const mem = vm.x.memory;
    const missing = snapshot.size - mem.buffer.byteLength;
    if (missing > 0) mem.grow(missing / 65536);
    // Pages that are all zero were left out.
    const all = new Uint8Array(mem.buffer);
    const map = snapshot.pages;
    all.fill(0);
    for (let i = 0; i < map.length; i++) all.set(data.subarray(i * 4096, (i + 1) * 4096), map[i] * 4096);
    // The snapshot refers to compiled code of its own instance.
    vm.startJit();
    for (const pid of snapshot.pids) vm.processes.set(pid, new Process(vm, pid));
    for (const id of snapshot.sockets) vm.x.net_eof(id);
    return vm;
  }

  constructor(options) {
    this.options = { memoryLimit: 1024 * 1024 * 1024, slice: 10, jit: 1500, turns: 0xffffffff, ...options };
    this.processes = new Map();
    this.sockets = new Map();
    this.pending = new Map();
    this.clock = 1000;
    this.running = false;
  }

  instantiate() {
    const mem = (p, n) => new Uint8Array(this.x.memory.buffer, p, n);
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
    this.x = new WebAssembly.Instance(this.options.module, { host }).exports;
  }

  startJit() {
    const { memory, __indirect_function_table: table, jit_fill: fill, jit_slow: slow, jit_code: code } = this.x;
    this.jitImports = { e: { memory, table, fill, slow, code } };
    this.x.jit_enable(this.options.jit, TAIL_CALLS ? 1 : 0, FMA ? 1 : 0, table.length);
  }

  /** Copy data into the VM and hand it to `f(pointer, length)`. */
  pass(data, f) {
    const p = this.x.alloc(data.length);
    new Uint8Array(this.x.memory.buffer, p, data.length).set(data);
    return f(p, data.length);
  }

  async loadChunk(id) {
    const job = (async () => {
      for (let attempt = 0; ; attempt++) {
        try {
          return await gunzip(await this.options.load(String(id)));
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
      this.wake();
    } catch (e) {
      this.fail(new Error(`image chunk ${id} cannot be loaded: ${e.message}`));
    } finally {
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
    this.signalled = true;
    if (this.kick) {
      const k = this.kick;
      this.kick = null;
      k();
    }
    if (!this.running) void this.pump();
  }

  fail(error) {
    this.error = error;
    for (const p of this.processes.values()) p.done(Promise.reject(error));
    this.processes.clear();
  }

  async pump() {
    this.running = true;
    try {
      for (;;) {
        this.signalled = false;
        const r = this.x.run(this.options.slice, this.options.turns);
        if (r === -2) return;
        if (this.paused) {
          this.paused = false;
          for (const s of this.sockets.values()) s.resume?.();
        }
        if (r === -1) {
          await yieldNow();
          continue;
        }
        if (this.signalled) continue;
        await new Promise((resolve) => {
          this.kick = resolve;
          if (r >= 0) this.timer = setTimeout(resolve, Math.min(r + 0.5, 2 ** 31 - 1));
        });
        clearTimeout(this.timer);
        this.kick = null;
      }
    } catch (e) {
      // A trap in the emulator; the VM cannot go on.
      this.fail(e);
    } finally {
      this.running = false;
    }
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

  /** Run a shell command (or argv) to its end and collect the output. */
  async exec(cmd, { stdin, timeout, ...options } = {}) {
    const proc = this.spawn(typeof cmd === 'string' ? ['/bin/bash', '-c', cmd] : cmd, options);
    const out = { 1: [], 2: [] };
    proc.onoutput = (d, stream) => out[stream].push(d);
    proc.write(stdin ?? null, true);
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
      if (n >= 0) return new Uint8Array(this.x.memory.buffer, this.x.out_ptr(), n).slice();
      if (n !== -11) throw Object.assign(new Error(`cannot read ${path}: errno ${-n}`), { errno: -n });
      await Promise.all(this.pending.values());
    }
  }

  /**
   * Copy the whole state of the VM. Running programs are part of it; open TCP
   * connections are not and look closed after `restore`.
   */
  async snapshot({ compress = true } = {}) {
    while (this.pending.size) await Promise.all(this.pending.values());
    this.x.evict();
    const all = new Uint8Array(this.x.memory.buffer);
    const words = new BigUint64Array(all.buffer);
    const pages = [];
    for (let p = 0; p < all.length / 4096; p++) {
      for (let i = p * 512, e = i + 512; i < e; i++) {
        if (words[i] !== 0n) {
          pages.push(p);
          break;
        }
      }
    }
    const memory = new Uint8Array(pages.length * 4096);
    pages.forEach((p, i) => memory.set(all.subarray(p * 4096, (p + 1) * 4096), i * 4096));
    return {
      size: all.length,
      pages: Uint32Array.from(pages),
      clock: this.clock + performance.now(),
      pids: [...this.processes.keys()],
      sockets: [...this.sockets.keys()],
      gzip: compress,
      memory: compress ? await gzip(memory) : memory,
    };
  }

  stats() {
    return {
      syscalls: this.x.stat(0),
      guestMemory: this.x.stat(1) * 4096,
      processes: this.x.stat(2),
      chunks: this.x.stat(3),
      regions: this.x.stat(4),
      modules: this.x.stat(5),
      wasmMemory: this.x.memory.buffer.byteLength,
    };
  }
}

/** Let I/O callbacks run without the delay of nested timers. */
const yieldNow = (() => {
  if (typeof setImmediate === 'function') return () => new Promise((r) => setImmediate(r));
  if (typeof MessageChannel === 'function') {
    return () =>
      new Promise((r) => {
        const c = new MessageChannel();
        c.port1.onmessage = () => {
          c.port1.close();
          r();
        };
        c.port2.postMessage(0);
      });
  }
  return () => new Promise((r) => setTimeout(r, 0));
})();
