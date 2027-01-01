// Shares one thread between virtual machines.
//
// Each VM gets CPU time in proportion to its weight while several want to run,
// and at most `cpus` of the thread if a limit is set. Time is measured, so a
// busy VM cannot take more than its share from the others.

/** Limited VMs may use up to this many milliseconds of their quota at once. */
const BURST = 50;

export class Scheduler {
  constructor() {
    this.ready = new Set();
    this.active = false;
    /** Virtual time of the VM that ran last: milliseconds divided by weight. */
    this.now = 0;
  }

  /**
   * `vm.step()` runs one slice and returns "again", "wait", or the milliseconds
   * after which it wants to run again.
   */
  wake(vm) {
    clearTimeout(vm.timer);
    vm.timer = null;
    if (!this.ready.has(vm)) {
      // Waiting does not save up time, but those who waited run first.
      const e = (vm.share ??= { time: 0, used: 0, tokens: BURST, at: performance.now() });
      e.time = Math.max(e.time, this.now - 1);
      this.ready.add(vm);
    }
    this.signal?.();
    if (!this.active) void this.loop();
  }

  remove(vm) {
    clearTimeout(vm.timer);
    this.ready.delete(vm);
  }

  /** Milliseconds until the VM may run under its CPU limit. */
  delay(vm, now) {
    const { cpus } = vm.options;
    const e = vm.share;
    if (!(cpus < 1)) return 0;
    e.tokens = Math.min(BURST, e.tokens + (now - e.at) * cpus);
    e.at = now;
    return e.tokens > 0 ? 0 : -e.tokens / cpus + 0.1;
  }

  async loop() {
    this.active = true;
    while (this.ready.size) {
      const now = performance.now();
      let next = null;
      let soonest = Infinity;
      for (const vm of this.ready) {
        const d = this.delay(vm, now);
        if (d > 0) soonest = Math.min(soonest, d);
        else if (!next || vm.share.time < next.share.time) next = vm;
      }
      if (!next) {
        // All that want to run are over their limit.
        await new Promise((resolve) => {
          const t = setTimeout(resolve, soonest);
          this.signal = () => {
            clearTimeout(t);
            resolve();
          };
        });
        this.signal = null;
        continue;
      }
      this.now = Math.max(this.now, next.share.time);
      // Let others set it again while it runs.
      this.ready.delete(next);
      const r = next.step();
      const ms = performance.now() - now;
      const e = next.share;
      e.used += ms;
      e.tokens -= ms;
      // Some platforms stop the clock while code runs.
      e.time += Math.max(ms, 0.01) / (next.options.weight ?? 1);
      if (r === 'again') this.ready.add(next);
      else if (typeof r === 'number' && !this.ready.has(next)) {
        next.timer = setTimeout(() => this.wake(next), Math.min(r + 0.5, 2 ** 31 - 1));
      }
      await yieldNow();
    }
    this.active = false;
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
