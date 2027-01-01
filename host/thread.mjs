// The part of the hypervisor that runs in each thread. It holds the VMs that
// are awake there and does what host/hypervisor.mjs asks for.
import { Scheduler } from './scheduler.mjs';
import { VM } from './vm.mjs';

const CACHE = 64 << 20;

/** `platform(data)` returns VM options; see `VM.create`. */
export function serve(port, platform) {
  const scheduler = new Scheduler();
  const vms = new Map();
  const templates = new Map();
  let options;

  // Unpacked image files, shared by the VMs of this thread.
  const cache = new Map();
  let cached = 0;
  const load = (name) => {
    let p = cache.get(name);
    if (p) cache.delete(name);
    else {
      p = options.load(name);
      p.then(
        (d) => {
          cached += d.byteLength;
          for (const [k, old] of cache) {
            if (cached <= CACHE) break;
            cache.delete(k);
            void old.then((d) => (cached -= d.byteLength));
          }
        },
        () => cache.delete(name),
      );
    }
    cache.set(name, p);
    return p;
  };

  const attach = (id, vm, p) => {
    p.onoutput = (data, stream) => port.postMessage({ event: 'output', vm: id, pid: p.pid, data, stream }, [data.buffer]);
    for (const [d, stream] of p.buffered.splice(0)) p.onoutput(d, stream);
    p.exit.then(
      (code) => port.postMessage({ event: 'exit', vm: id, pid: p.pid, code, stats: vm.stats() }),
      (e) => port.postMessage({ event: 'crash', vm: id, error: e.message }),
    );
  };

  const calls = {
    init: async (data) => void (options = await platform(data)),
    template: ({ name, template }) => void templates.set(name, template),
    /** Boot an Ubuntu, run a command in it and keep the result as template. */
    async build({ setup }) {
      const vm = await VM.create({ ...options, load, scheduler });
      const r = setup ? await vm.exec(setup) : null;
      if (r?.code) throw new Error(`setup ended with ${r.code}: ${r.stderr.slice(-2000)}`);
      vm.stop();
      return await vm.snapshot({ compress: false, asTemplate: true });
    },
    async start({ vm: id, snapshot, template, limits }) {
      const vm = await VM.restore(
        {
          ...options,
          ...limits,
          load,
          scheduler,
          elapsed: true,
          onidle: (ms) => {
            vm.due = performance.now() + ms;
            const quiet = !vm.sockets.size && !vm.pending.size;
            port.postMessage({ event: 'idle', vm: id, ms, quiet, stats: vm.stats() });
          },
        },
        snapshot,
        templates.get(template),
      );
      vms.set(id, vm);
      for (const p of vm.processes.values()) attach(id, vm, p);
      vm.wake();
      return vm.stats();
    },
    /**
     * Take the VM off this thread. With `idle`, only if it has nothing to do:
     * what the other side knows about that may be out of date.
     */
    async stop({ vm: id, template, discard, idle }) {
      const vm = vms.get(id);
      if (idle && (scheduler.ready.has(vm) || vm.sockets.size || vm.pending.size)) return null;
      vms.delete(id);
      // Loads that are under way end before the snapshot.
      if (!discard) while (vm.pending.size) await Promise.all(vm.pending.values());
      if (discard) return vm.stop();
      const stats = vm.stats();
      // Milliseconds until a program wants to run.
      const wait = scheduler.ready.has(vm) ? 0 : Math.max(0, vm.due - performance.now());
      vm.stop();
      return { wait, snapshot: await vm.snapshot({ template: templates.get(template) }), stats };
    },
    spawn({ vm: id, argv, options, input, eof }) {
      const vm = vms.get(id);
      const p = vm.spawn(argv, options);
      attach(id, vm, p);
      if (eof) p.write(input ?? null, true);
      return p.pid;
    },
    write: ({ vm, pid, data, eof }) => vms.get(vm).processes.get(pid)?.write(data, eof),
    resize: ({ vm, pid, rows, cols }) => vms.get(vm).processes.get(pid)?.resize(rows, cols),
    kill: ({ vm, pid, signal }) => vms.get(vm).processes.get(pid)?.kill(signal),
    writeFile: ({ vm, path, data, mode }) => vms.get(vm).writeFile(path, data, mode),
    readFile: ({ vm, path }) => vms.get(vm).readFile(path),
    limits({ vm: id, limits }) {
      const vm = vms.get(id);
      Object.assign(vm.options, limits);
      vm.x.set_memory(vm.options.memoryLimit);
    },
    stats: () => [...vms].map(([id, vm]) => [id, vm.stats()]),
  };

  port.onmessage = async ({ data: m }) => {
    try {
      const result = await calls[m.call](m);
      port.postMessage({ reply: m.id, result });
      // Even if nothing came of the call, tell when the VM is idle again.
      if (m.vm) vms.get(m.vm)?.wake();
    } catch (e) {
      port.postMessage({ reply: m.id, error: e.message, errno: e.errno });
    }
  };
}
