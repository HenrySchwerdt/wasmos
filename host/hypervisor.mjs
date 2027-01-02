// Runs many VMs on a few threads.
//
// A VM only takes memory and CPU time while something happens in it. When all
// its programs wait, it is put to sleep: what differs from its template is
// packed (often less than 1 MB) and the WebAssembly instance goes away. The next
// call, or a timer of a program, wakes it up again on the thread with the least
// work. Programs do not notice, except that time has passed.
import { collect } from './vm.mjs';

const MB = 1 << 20;
const LIMITS = { memory: 512 * MB, cpus: 1, weight: 1 };
/** How often load is measured and balanced, in milliseconds. */
const TICK = 500;

const copyOf = (d) => (typeof d === 'string' ? new TextEncoder().encode(d) : d === null ? null : new Uint8Array(d));
const inner = ({ memory, cpus, weight }) => ({ memoryLimit: memory, cpus, weight });

class Thread {
  constructor(port, onevent) {
    this.port = port;
    this.calls = new Map();
    this.next = 1;
    /** VMs that are awake here. */
    this.vms = new Set();
    port.onmessage = ({ data: m }) => {
      if (m.event) return onevent(m);
      const c = this.calls.get(m.reply);
      this.calls.delete(m.reply);
      if (m.error === undefined) c.ok(m.result);
      else c.no(Object.assign(new Error(m.error), { errno: m.errno }));
    };
    port.onerror = (e) => {
      this.dead = e.error ?? new Error(e.message ?? 'a thread ended');
      for (const c of this.calls.values()) c.no(this.dead);
      this.calls.clear();
      onevent({ event: 'dead', thread: this, error: this.dead });
    };
  }
  call(call, args = {}) {
    if (this.dead) return Promise.reject(this.dead);
    return new Promise((ok, no) => {
      const id = this.next++;
      this.calls.set(id, { ok, no });
      this.port.postMessage({ ...args, call, id });
    });
  }
  /** VMs that want to run all the time. */
  get busy() {
    let n = 0;
    for (const vm of this.vms) n += vm.load;
    return n;
  }
}

/** A program in a VM. Same interface as the `Process` of a single VM. */
class Program {
  constructor(vm, pid) {
    this.vm = vm;
    this.pid = pid;
    this.onoutput = null;
    this.buffered = [];
    this.exit = new Promise((ok, no) => Object.assign(this, { ok, no }));
    this.exit.catch(() => {});
  }
  send(call, args) {
    // The VM may be gone by the time this is its turn.
    this.vm.call(call, { pid: this.pid, ...args }).catch(() => {});
  }
  write(data, eof = false) {
    this.send('write', { data: copyOf(data), eof });
  }
  resize(rows, cols) {
    this.send('resize', { rows, cols });
  }
  kill(signal = 15) {
    this.send('kill', { signal });
  }
}

export class Machine {
  constructor(hv, { name, template, limits, snapshot }) {
    Object.assign(this, { hv, name, template, limits, snapshot });
    this.programs = new Map();
    this.thread = null;
    /** Calls and moves happen one after the other. */
    this.queue = Promise.resolve();
    this.waiting = 0;
    this.load = 0;
    this.cpu = 0;
    this.earlier = 0;
    this.used = Date.now();
    this.state = 'asleep';
    this.stats = {};
  }

  // --- API ---

  /** Start a program; options as for a single VM. */
  async spawn(argv, { input, ...options } = {}) {
    return await this.run(async () => {
      const pid = await this.thread.call('spawn', { vm: this.name, argv, options, input: input && copyOf(input), eof: input !== undefined });
      const p = this.program(pid);
      p.fed = input !== undefined;
      return p;
    });
  }
  exec(cmd, options) {
    return collect((argv, o) => this.spawn(argv, o), cmd, options);
  }
  writeFile(path, data, mode) {
    return this.call('writeFile', { path, data: copyOf(data), mode });
  }
  readFile(path) {
    return this.call('readFile', { path });
  }

  /** Change memory (bytes), cpus (up to 1) or weight while it runs. */
  async setLimits(limits) {
    this.limits = check({ ...this.limits, ...limits });
    await this.enqueue(async () => {
      if (this.thread) await this.thread.call('limits', { vm: this.name, limits: inner(this.limits) });
    });
  }

  /** Put the VM to sleep now, even while it works. The next call wakes it up. */
  sleep() {
    return this.enqueue(async () => {
      await this.suspend();
      if (this.wakeIn === 0) clearTimeout(this.timer);
    });
  }

  /** A second VM in the same state, running programs included. */
  async clone(name) {
    await this.hv.free(name);
    await this.sleep();
    const { template, limits, snapshot } = this;
    const vm = new Machine(this.hv, { name, template, limits, snapshot });
    for (const pid of snapshot.pids) vm.program(pid);
    this.hv.vms.set(name, vm);
    vm.plan(this.wakeIn);
    return vm;
  }

  /** End all programs and forget the VM. */
  async remove() {
    clearTimeout(this.timer);
    this.hv.vms.delete(this.name);
    await this.enqueue(async () => {
      const { thread } = this;
      this.fail(new Error(`${this.name} was removed`));
      if (thread && !thread.dead) await thread.call('stop', { vm: this.name, discard: true });
      this.hv.changed();
    });
  }

  info() {
    const { name, state, limits, template } = this;
    const awake = this.thread !== null;
    return {
      name,
      state,
      template,
      limits,
      thread: awake ? this.hv.threads.indexOf(this.thread) : null,
      /** CPU time in milliseconds, and how much of a core it uses now. */
      cpu: this.cpu,
      load: this.load,
      /** Bytes that the guest uses, and that the VM costs the host. */
      memory: this.stats.memory ?? 0,
      hostMemory: this.cost(),
      processes: this.stats.processes ?? 0,
    };
  }

  // --- the rest is for the hypervisor ---

  cost() {
    return this.thread ? this.stats.wasmMemory : (this.snapshot?.memory.length ?? 0);
  }

  program(pid) {
    const p = new Program(this, pid);
    for (const e of this.early?.get(pid) ?? []) deliver(p, e);
    this.early?.delete(pid);
    if (!p.ended) this.programs.set(pid, p);
    return p;
  }

  enqueue(f) {
    this.waiting++;
    const r = this.queue.then(f).finally(() => {
      this.waiting--;
      this.hv.changed();
    });
    this.queue = r.catch(() => {});
    return r;
  }
  /** Do something with the VM awake. */
  run(f) {
    return this.enqueue(async () => {
      if (this.failed) throw this.failed;
      await this.wake();
      this.quiet = false;
      this.used = Date.now();
      return await f();
    });
  }
  call(call, args) {
    return this.run(() => this.thread.call(call, { vm: this.name, ...args }));
  }

  async wake() {
    if (this.thread) return;
    clearTimeout(this.timer);
    const thread = await this.hv.place(this);
    this.state = 'awake';
    try {
      const { snapshot, template, limits } = this;
      this.stats = await thread.call('start', { vm: this.name, snapshot, template, limits: inner(limits) });
      this.snapshot = null;
    } catch (e) {
      thread.vms.delete(this);
      this.thread = null;
      this.state = 'asleep';
      throw e;
    }
  }

  async suspend(idle = false) {
    const { thread } = this;
    if (!thread) return;
    const r = await thread.call('stop', { vm: this.name, template: this.template, idle });
    if (!r) {
      this.quiet = false;
      return;
    }
    clearTimeout(this.timer);
    this.wakeIn = r.wait;
    this.count(r.stats);
    this.earlier = this.cpu;
    this.snapshot = r.snapshot;
    thread.vms.delete(this);
    this.thread = null;
    this.load = 0;
    this.state = 'asleep';
    this.plan(this.wakeIn);
    this.hv.changed();
  }

  /** Wake up when the next timer of a program is due. */
  plan(ms) {
    this.wakeIn = ms;
    if (!(ms < Infinity)) return;
    const left = Math.max(0, ms - (Date.now() - this.snapshot.date));
    this.timer = setTimeout(() => void this.run(() => {}).catch(() => {}), Math.min(left, 2 ** 31 - 1));
  }

  count(stats) {
    this.stats = stats;
    this.cpu = this.earlier + stats.cpu;
  }

  /** All programs wait, for an event or `ms`. */
  idle({ ms, quiet, stats }) {
    this.count(stats);
    this.quiet = quiet;
    this.used = Date.now();
    clearTimeout(this.timer);
    const { idle } = this.hv;
    // A short nap is cheaper than putting the VM away.
    if (quiet && ms > idle * 2) {
      this.timer = setTimeout(() => {
        if (!this.waiting) void this.enqueue(() => this.nap()).catch(() => {});
      }, idle);
    }
    this.hv.changed();
  }
  /** Sleep if it still has nothing to do. */
  async nap() {
    if (!this.thread || !this.quiet) return;
    await this.suspend(true);
  }

  fail(error) {
    this.failed = error;
    this.state = 'failed';
    this.thread?.vms.delete(this);
    this.thread = null;
    this.snapshot = null;
    this.load = 0;
    clearTimeout(this.timer);
    for (const p of this.programs.values()) p.no(error);
    this.programs.clear();
  }

  event(e) {
    if (e.event === 'idle') return this.idle(e);
    if (e.event === 'crash') return this.fail(new Error(`${this.name} crashed: ${e.error}`));
    if (e.stats) this.count(e.stats);
    const p = this.programs.get(e.pid);
    if (p) {
      deliver(p, e);
      if (p.ended) this.programs.delete(e.pid);
    } else {
      // It ran before the answer to `spawn` arrived.
      const early = (this.early ??= new Map());
      early.set(e.pid, [...(early.get(e.pid) ?? []), e]);
    }
  }
}

function deliver(p, e) {
  if (e.event === 'exit') {
    p.ended = true;
    p.ok(e.code);
  } else if (p.onoutput) p.onoutput(e.data, e.stream);
  else p.buffered.push([e.data, e.stream]);
}

function check(limits) {
  const { memory, cpus, weight } = limits;
  if (!(memory >= 32 * MB && memory <= 4095 * MB)) throw new RangeError('memory must be between 32 MB and 4095 MB');
  if (!(cpus > 0 && cpus <= 1)) throw new RangeError('cpus must be above 0 and at most 1');
  if (!(weight > 0 && weight < Infinity)) throw new RangeError('weight must be above 0');
  return { memory: Math.floor(memory), cpus, weight };
}

export class Hypervisor {
  /**
   * options:
   *   ports    one message port (or Worker) per thread, where host/thread.mjs runs
   *   data     passed to the `platform` function of the threads
   *   memory   bytes for VMs that are awake; idle ones are put to sleep earlier
   *            when it gets tight
   *   idle     milliseconds without work after which a VM is put to sleep
   *   setup    shell command that prepares the default template
   */
  static async create({ ports, data, memory = 4096 * MB, idle = 2000, setup }) {
    const hv = new Hypervisor();
    Object.assign(hv, { memory, idle, vms: new Map(), templates: new Map(), waiters: [] });
    hv.threads = ports.map((p) => new Thread(p, (e) => hv.event(e)));
    await Promise.all(hv.threads.map((t) => t.call('init', data)));
    // What common programs need is then ready in all copies. They have to start
    // twice until the kernel keeps their adjusted data.
    const common = 'ls -l / | sort | grep usr | sed s/a/b/ | head -1 | cat; awk 1 /etc/hostname; perl -e 1; find /etc -maxdepth 1 -name x';
    await hv.template('ubuntu', setup ?? `for i in 1 2; do ${common}; done >/dev/null 2>&1; true`);
    hv.ticker = setInterval(() => void hv.tick().catch(() => {}), TICK);
    hv.ticker.unref?.();
    return hv;
  }

  /** Make a template from a fresh Ubuntu, for example with packages in it. */
  async template(name, setup) {
    if (this.templates.has(name)) throw new Error(`there is a template ${name}`);
    const t = await this.pick().call('build', { setup });
    if (typeof SharedArrayBuffer === 'function') {
      // One copy for all threads.
      const shared = new Uint8Array(new SharedArrayBuffer(t.memory.length));
      shared.set(t.memory);
      t.memory = shared;
    }
    await Promise.all(this.threads.map((h) => h.call('template', { name, template: t })));
    const { memory, ...rest } = t;
    this.templates.set(name, { ...rest, bytes: memory.length });
  }

  async free(name) {
    if (!/^[\w.-]{1,64}$/.test(name)) throw new Error('a name has up to 64 letters, digits, ".", "_" or "-"');
    if (this.vms.has(name)) throw new Error(`there is a VM ${name}`);
  }

  /** New VM. It takes no memory until it is used. */
  async create({ name = `vm${(this.count = (this.count ?? 0) + 1)}`, template = 'ubuntu', ...limits } = {}) {
    await this.free(name);
    const t = this.templates.get(template);
    if (!t) throw new Error(`no template ${template}`);
    const snapshot = { ...t, pages: new Uint32Array(), memory: new Uint8Array(), gzip: false, date: Date.now() };
    const vm = new Machine(this, { name, template, limits: check({ ...LIMITS, ...limits }), snapshot });
    this.vms.set(name, vm);
    return vm;
  }

  info() {
    const vms = [...this.vms.values()].map((v) => v.info());
    return {
      threads: this.threads.map((t) => ({ vms: t.vms.size, load: t.busy })),
      memory: { limit: this.memory, awake: this.awake() },
      vms,
    };
  }

  async close() {
    clearInterval(this.ticker);
    for (const vm of this.vms.values()) vm.fail(new Error('the hypervisor was closed'));
    this.vms.clear();
    await Promise.all(this.threads.map((t) => t.port.terminate?.()));
  }

  // --- placement ---

  awake() {
    let n = 0;
    for (const t of this.threads) for (const vm of t.vms) n += vm.stats.wasmMemory ?? 0;
    return n;
  }

  pick() {
    const alive = this.threads.filter((t) => !t.dead);
    if (!alive.length) throw new Error('all threads have ended');
    return alive.reduce((a, b) => (b.busy - a.busy || b.vms.size - a.vms.size) < 0 ? b : a);
  }

  /**
   * Assign a thread. Puts idle VMs to sleep until `vm` fits in memory, and
   * waits if all are busy.
   */
  async place(vm) {
    for (;;) {
      // One VM may always run, or nothing would ever get done.
      if (this.awake() + vm.snapshot.size <= this.memory || !this.threads.some((t) => t.vms.size)) {
        // Without a pause after the check, so that two cannot take the same room.
        const thread = this.pick();
        vm.stats = { ...vm.stats, wasmMemory: vm.snapshot.size };
        vm.thread = thread;
        vm.quiet = false;
        thread.vms.add(vm);
        return thread;
      }
      const idle = this.threads.flatMap((t) => [...t.vms]).filter((v) => v.quiet && !v.waiting && v !== vm);
      if (idle.length) {
        const oldest = idle.reduce((a, b) => (b.used < a.used ? b : a));
        await oldest.enqueue(() => oldest.nap());
        // It could have started to work again.
        if (!oldest.thread) continue;
      }
      await new Promise((r) => this.waiters.push(r));
    }
  }
  changed() {
    for (const r of this.waiters.splice(0)) r();
  }

  event(e) {
    if (e.event === 'dead') {
      for (const vm of [...e.thread.vms]) vm.fail(e.error);
      return this.changed();
    }
    this.vms.get(e.vm)?.event(e);
  }

  /** Measure load, and move a busy VM if that gives it a core of its own. */
  async tick() {
    const now = performance.now();
    const ms = now - (this.last ?? now);
    this.last = now;
    const all = await Promise.all(this.threads.filter((t) => !t.dead).map((t) => t.call('stats')));
    for (const [name, stats] of all.flat()) {
      const vm = this.vms.get(name);
      if (!vm?.thread) continue;
      const before = vm.cpu;
      vm.count(stats);
      vm.load = ms ? Math.min(1, (vm.cpu - before) / ms) : 0;
      vm.demand = vm.limits.cpus > 0.5 && vm.load > 0.05 && Date.now() - vm.used > 1000;
    }
    this.changed();
    const wants = (t) => [...t.vms].filter((v) => v.demand && !v.waiting);
    const sorted = this.threads.filter((t) => !t.dead).sort((a, b) => wants(a).length - wants(b).length);
    const [from, to] = [sorted.at(-1), sorted[0]];
    if (!from || wants(from).length - wants(to).length < 2) return;
    // Only one without connections can move.
    const vm = wants(from).find((v) => !(v.moved > Date.now() - 5000) && !v.stats.sockets);
    if (!vm) return;
    vm.moved = Date.now();
    await vm.enqueue(async () => {
      await vm.suspend();
      await vm.wake();
    });
  }
}
