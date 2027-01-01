// Runs the VM off the main thread.
import { VM } from './vm.mjs';
import { unpack } from './start.mjs';
import { tcpOver } from './tcp.mjs';

let vm;
let shell;
/** Program that carries the picture of the desktop. */
let desktop;
let proxy;
let size;
/** Nobody has used the machine yet. */
let fresh = false;
let get;
let options;
const post = (type, rest = {}) => postMessage({ type, ...rest });

/** One record: the saved machine. */
async function store(mode, f) {
  const db = await new Promise((ok, no) => {
    const r = indexedDB.open('wasmos', 1);
    r.onupgradeneeded = () => r.result.createObjectStore('machine');
    r.onsuccess = () => ok(r.result);
    r.onerror = () => no(r.error);
  });
  try {
    return await new Promise((ok, no) => {
      const t = db.transaction('machine', mode);
      const r = f(t.objectStore('machine'));
      t.oncomplete = () => ok(r.result);
      t.onerror = t.onabort = () => no(t.error);
    });
  } finally {
    db.close();
  }
}

function attach(p) {
  shell = p;
  p.onoutput = (data) => post('output', { data });
  for (const [data] of p.buffered.splice(0)) post('output', { data });
  p.exit.then(
    () => {
      post('output', { data: '\r\n[shell ended, starting a new one]\r\n' });
      login();
    },
    (e) => post('error', { text: `The machine crashed: ${e.message}` }),
  );
}
/** Continue from a prepared or saved machine. */
async function run(machine) {
  const next = await VM.restore(options, machine);
  vm?.stop();
  vm = next;
  const p = vm.processes.get(machine.shell);
  // The page that they talked to is gone.
  for (const old of vm.processes.values()) if (old !== p) old.kill();
  if (p) {
    attach(p);
    p.resize(size.rows, size.cols);
    // Draws the prompt again.
    p.write('\f');
  } else login();
}
const prepared = async (name) => unpack(await (await get(name)).arrayBuffer());

async function showDesktop(geometry) {
  // Starting one takes long, so take a machine where it runs already. What
  // somebody did in this one must not get lost, though.
  if (fresh) {
    fresh = false;
    await prepared('desktop.bin').then(run, () => {});
  }
  const p = vm.spawn(['/usr/local/bin/desktop', geometry]);
  desktop = p;
  let errors = '';
  p.onoutput = (data, stream) => {
    if (stream === 2) errors += new TextDecoder().decode(data);
    else if (p === desktop) postMessage({ type: 'screen', data }, [data.buffer]);
  };
  p.exit.then(
    (code) => p === desktop && post('screen-end', { text: errors.trim().split('\n').pop() || `The desktop ended (${code})` }),
    () => {},
  );
}
const login = () => attach(vm.spawn(['/bin/bash', '-l'], { tty: size }));

/** Files of this version stay in the browser, if it lets us store them. */
async function fetcher(version) {
  const name = `wasmos-${version}`;
  let cache = null;
  try {
    cache = await caches.open(name);
    for (const k of await caches.keys()) if (k.startsWith('wasmos-') && k !== name) void caches.delete(k).catch(() => {});
  } catch {
    // Private window, or not a secure address.
  }
  return async (path, options) => {
    // Other caches on the way may still have files of an older version.
    const url = `${path}?v=${version}`;
    const hit = await cache?.match(url).catch(() => null);
    if (hit) return hit;
    const r = await fetch(url, options);
    if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
    // A full disk must not stop the machine.
    void cache?.put(url, r.clone()).catch(() => {});
    return r;
  };
}

/** Load files that will probably be needed, one after the other. */
async function prefetch(get, names) {
  await new Promise((r) => setTimeout(r, 1000));
  try {
    // The body must be read, or it does not get into the cache.
    for (const n of names) await (await get(`image/${n}.gz`, { priority: 'low' })).arrayBuffer();
  } catch {
    // Loaded again when it is needed.
  }
}

async function start() {
  const began = performance.now();
  const [{ version, files, next }, saved] = await Promise.all([
    fetch('version.json', { cache: 'no-cache' }).then((r) => r.json()),
    store('readonly', (s) => s.get('current')).catch(() => null),
  ]);
  get = await fetcher(files);
  const mine = saved?.version === version;
  const machine = mine ? saved : prepared('start.bin');
  // Reported below, when it is awaited.
  if (!mine) machine.catch(() => {});
  options = {
    module: await WebAssembly.compileStreaming(get('wasmos.wasm')),
    load: async (name) => (await get(`image/${name}.gz`)).arrayBuffer(),
    // Browsers take long to compile; short commands are faster without.
    jit: 40000,
    connect: (c) => {
      if (proxy.url) return tcpOver(proxy, c);
      setTimeout(c.onclose);
      return { write() {}, end() {}, destroy() {} };
    },
  };
  const m = await machine;
  await run(mine ? { ...m.snapshot, shell: m.shell } : m);
  fresh = !mine;
  post('status', { text: mine ? 'Restored the saved machine' : `Started in ${Math.round(performance.now() - began)} ms` });
  // The machine can be used meanwhile.
  void WebAssembly.compileStreaming(get('code.wasm')).then((code) => {
    options.code = code;
    vm.addCode(code);
  }, () => {});
  void prefetch(get, next);
  setInterval(() => post('stats', vm.stats()), 2000);
}

onmessage = async ({ data: m }) => {
  try {
    switch (m.type) {
      case 'start':
        ({ size, proxy } = m);
        await start();
        break;
      case 'input':
        fresh = false;
        shell?.write(m.data);
        break;
      case 'resize':
        size = { rows: m.rows, cols: m.cols };
        shell?.resize(m.rows, m.cols);
        break;
      case 'desktop':
        await showDesktop(m.geometry);
        break;
      case 'screen':
        desktop?.write(m.data);
        break;
      case 'proxy':
        proxy = m.proxy;
        break;
      case 'file':
        fresh = false;
        vm.writeFile(`/root/${m.name}`, m.data);
        post('status', { text: `Saved as /root/${m.name}` });
        break;
      case 'save': {
        const snapshot = await vm.snapshot();
        const { version } = await (await fetch('version.json', { cache: 'no-cache' })).json();
        await store('readwrite', (s) => s.put({ version, snapshot, shell: shell.pid }, 'current'));
        post('saved', { text: `Saved ${(snapshot.memory.length / 2 ** 20).toFixed(1)} MB in this browser` });
        break;
      }
      case 'reset':
        await store('readwrite', (s) => s.delete('current'));
        post('reload');
        break;
    }
  } catch (e) {
    if (m.type === 'save') post('saved', { text: `Not saved: ${e.message}` });
    else post('error', { text: String(e.message ?? e) });
  }
};
