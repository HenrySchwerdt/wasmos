// Cloudflare Worker: runs tasks in a fresh Ubuntu, and carries TCP for the
// browser version. Everything except the static page needs WASMOS_TOKEN.
import { connect } from 'cloudflare:sockets';
import code from '../dist/code.wasm';
import module from '../dist/wasmos.wasm';
import { VM } from '../host/vm.mjs';

const te = new TextEncoder();
const json = (v, status = 200) => Response.json(v, { status });

async function allowed(given, env) {
  if (!env.WASMOS_TOKEN || !given) return false;
  const [a, b] = await Promise.all([given, env.WASMOS_TOKEN].map((s) => crypto.subtle.digest('SHA-256', te.encode(s))));
  return crypto.subtle.timingSafeEqual(a, b);
}

/** Connection for the guest over cloudflare:sockets. */
function tcp({ hostname, port, onopen, ondata, onclose }) {
  let socket;
  let writer;
  let queue = Promise.resolve();
  const quiet = () => {};
  const then = (f) => (queue = queue.then(f).catch(quiet));
  (async () => {
    try {
      socket = connect({ hostname, port }, { allowHalfOpen: true });
      socket.closed.catch(quiet);
      writer = socket.writable.getWriter();
      writer.closed.catch(quiet);
      await socket.opened;
      onopen();
      for await (const d of socket.readable) ondata(d);
    } catch {
      // refused or reset: the guest sees a closed connection
    }
    onclose();
  })();
  return {
    write: (d) => then(() => writer.write(d)),
    end: () => then(() => writer.close()),
    destroy: () => then(() => socket?.close()),
  };
}

const MB = 1 << 20;
const options = (env) => ({
  module,
  code,
  connect: tcp,
  // Workers must not compile code at run time, only use what is in `code`.
  jit: 0,
  // An isolate has 128 MB in total.
  memoryLimit: 48 * MB,
  // The clock stands still while code runs, so count turns instead.
  turns: 64,
  load: async (name) => {
    const r = await env.ASSETS.fetch(`https://assets/image/${name}.gz`);
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.arrayBuffer();
  },
});

/** {cmd, stdin, env, cwd, timeout, files: {path: text}, read: [path]} */
async function run(request, env) {
  let t;
  try {
    t = await request.json();
  } catch {
    return json({ error: 'the body must be JSON' }, 400);
  }
  if (typeof t.cmd !== 'string' && !Array.isArray(t.cmd)) return json({ error: 'cmd is missing' }, 400);
  const began = Date.now();
  const vm = await VM.create(options(env));
  for (const [path, text] of Object.entries(t.files ?? {})) vm.writeFile(path, text, 0o755);
  const { cmd, stdin, cwd, timeout = 60000 } = t;
  const result = await vm.exec(cmd, { stdin, env: t.env, cwd, timeout });
  const files = {};
  for (const path of t.read ?? []) {
    files[path] = await vm.readFile(path).then((d) => new TextDecoder().decode(d), () => null);
  }
  return json({ ...result, files, ms: Date.now() - began, memory: vm.stats().wasmMemory });
}

/** Protocol: see web/tcp.mjs. */
function carry(hostname, port) {
  const [client, server] = Object.values(new WebSocketPair());
  server.binaryType = 'arraybuffer';
  server.accept();
  let open = true;
  const s = tcp({
    hostname,
    port,
    onopen: () => open && server.send('open'),
    ondata: (d) => open && server.send(d),
    onclose: () => open && server.send('end'),
  });
  server.addEventListener('message', ({ data }) => {
    if (data === 'end') s.end();
    else if (typeof data !== 'string') s.write(new Uint8Array(data));
  });
  server.addEventListener('close', () => {
    open = false;
    s.destroy();
  });
  return new Response(null, { status: 101, webSocket: client, headers: { 'Sec-WebSocket-Protocol': 'wasmos' } });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === '/run') {
      if (request.method !== 'POST') return json({ error: 'use POST' }, 405);
      const given = request.headers.get('Authorization')?.replace(/^Bearer /, '');
      if (!(await allowed(given, env))) return json({ error: 'wrong or missing token' }, 401);
      try {
        return await run(request, env);
      } catch (e) {
        return json({ error: e.message }, 500);
      }
    }
    if (url.pathname === '/tcp') {
      if (request.headers.get('Upgrade') !== 'websocket') return json({ error: 'use a WebSocket' }, 426);
      const hex = request.headers.get('Sec-WebSocket-Protocol')?.split(/, */).find((p) => /^t([0-9a-f]{2})+$/.test(p));
      const given = hex && new TextDecoder().decode(Uint8Array.from(hex.slice(1).match(/../g), (h) => parseInt(h, 16)));
      if (!(await allowed(given, env))) return json({ error: 'wrong or missing token' }, 401);
      const port = Number(url.searchParams.get('port'));
      const host = url.searchParams.get('host');
      if (!host || !(port > 0 && port < 65536)) return json({ error: 'host or port is missing' }, 400);
      return carry(host, port);
    }
    return env.ASSETS.fetch(request);
  },
};
