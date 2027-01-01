// Runs the VM off the main thread.
import { VM } from './vm.mjs';
import { tcpOver } from './tcp.mjs';

let vm;
let shell;
let proxy;
let size;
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
const login = () => attach(vm.spawn(['/bin/bash', '-l'], { tty: size }));

async function start() {
  const began = performance.now();
  const wasm = fetch('wasmos.wasm');
  const { version } = await (await fetch('version.json', { cache: 'no-cache' })).json();
  const options = {
    module: await WebAssembly.compileStreaming(wasm),
    load: async (name) => {
      const r = await fetch(`image/${name}.gz`);
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      return r.arrayBuffer();
    },
    connect: (c) => {
      if (proxy.url) return tcpOver(proxy, c);
      setTimeout(c.onclose);
      return { write() {}, end() {}, destroy() {} };
    },
  };
  const saved = await store('readonly', (s) => s.get('current')).catch(() => null);
  if (saved?.version === version) {
    vm = await VM.restore(options, saved.snapshot);
    const p = vm.processes.get(saved.shell);
    if (p) {
      attach(p);
      p.resize(size.rows, size.cols);
      p.write('\f');
    } else login();
    post('status', { text: 'Restored the saved machine' });
  } else {
    vm = await VM.create(options);
    login();
    post('status', { text: `Started in ${Math.round(performance.now() - began)} ms` });
  }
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
        shell?.write(m.data);
        break;
      case 'resize':
        size = { rows: m.rows, cols: m.cols };
        shell?.resize(m.rows, m.cols);
        break;
      case 'proxy':
        proxy = m.proxy;
        break;
      case 'file':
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
