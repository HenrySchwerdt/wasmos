#!/usr/bin/env node
// Node front end: `node host/node.mjs [--tty] [--put guest=host] PROGRAM [ARG...]`
import { readFile } from 'node:fs/promises';
import { existsSync, readFileSync, statSync } from 'node:fs';
import { availableParallelism } from 'node:os';
import { promisify } from 'node:util';
import { gunzip } from 'node:zlib';
import { Worker } from 'node:worker_threads';
import net from 'node:net';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { Hypervisor } from './hypervisor.mjs';
import { VM } from './vm.mjs';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');

/** TCP through node:net; port 443 goes through HTTPS_PROXY if it is set. */
export function connect({ hostname, port, onopen, ondata, onclose }) {
  const proxy = process.env.HTTPS_PROXY || process.env.https_proxy;
  const url = proxy && port === 443 ? new URL(proxy) : null;
  const s = url ? net.connect(Number(url.port || 80), url.hostname) : net.connect(port, hostname);
  s.setNoDelay(true);
  if (url) {
    const auth = url.username ? `Proxy-Authorization: Basic ${Buffer.from(decodeURIComponent(`${url.username}:${url.password}`)).toString('base64')}\r\n` : '';
    s.on('connect', () => s.write(`CONNECT ${hostname}:${port} HTTP/1.1\r\nHost: ${hostname}:${port}\r\n${auth}\r\n`));
    let head = Buffer.alloc(0);
    const first = (d) => {
      head = Buffer.concat([head, d]);
      const end = head.indexOf('\r\n\r\n');
      if (end < 0) return;
      s.off('data', first);
      if (!/^HTTP\/1\.\d 200/.test(head.toString('latin1'))) return void s.destroy();
      onopen();
      s.on('data', ondata);
      if (head.length > end + 4) ondata(head.subarray(end + 4));
    };
    s.on('data', first);
  } else {
    s.on('connect', onopen);
    s.on('data', ondata);
  }
  s.on('error', () => {});
  let closed = false;
  const close = () => {
    if (!closed) onclose();
    closed = true;
  };
  s.on('end', close);
  s.on('close', close);
  return { write: (d) => s.write(d), end: () => s.end(), destroy: () => s.destroy(), pause: () => s.pause(), resume: () => s.resume() };
}

/** Modules by file, because all VMs should share their machine code. */
const modules = new Map();
function compiled(file) {
  const key = `${file} ${statSync(file).mtimeMs}`;
  if (!modules.has(key)) modules.set(key, new WebAssembly.Module(readFileSync(file)));
  return modules.get(key);
}

/** `code`: file that scripts/precompile.mjs made, or null. */
export function nodeOptions({ image = path.join(root, 'image'), wasm = path.join(root, 'target/wasm32-unknown-unknown/release/wasmos.wasm'), code = path.join(path.dirname(wasm), 'code.wasm') } = {}) {
  return {
    module: compiled(wasm),
    ...(code && existsSync(code) && { code: compiled(code) }),
    load: (name) => readFile(path.join(image, `${name}.gz`)),
    unpack: promisify(gunzip),
    connect,
  };
}
export const createVM = async (options = {}) => {
  const own = nodeOptions(options);
  return VM.create({ ...own, ...options, code: own.code });
};

/** Many VMs on several threads. Options: threads, and see `Hypervisor.create`. */
export function createHypervisor({ threads = availableParallelism(), image, wasm, code, jit, ...options } = {}) {
  const ports = Array.from({ length: threads }, () => {
    const w = new Worker(new URL('./node-thread.mjs', import.meta.url));
    // Same shape as a browser Worker.
    const port = { postMessage: (m, t) => w.postMessage(m, t), terminate: () => w.terminate() };
    w.on('message', (data) => port.onmessage({ data }));
    w.on('error', (error) => port.onerror({ error }));
    return port;
  });
  return Hypervisor.create({ ...options, ports, data: { image, wasm, code, jit } });
}

async function main() {
  const args = process.argv.slice(2);
  const puts = [];
  let tty = false;
  while (args[0]?.startsWith('--')) {
    const a = args.shift();
    if (a === '--tty') tty = true;
    else if (a === '--put') puts.push(args.shift().split('='));
    else throw new Error(`unknown option ${a}`);
  }
  if (!args.length) {
    args.push('/bin/bash', '-l');
    tty = process.stdin.isTTY;
  }
  const vm = await createVM(process.env.WASMOS_JIT ? { jit: Number(process.env.WASMOS_JIT), code: null, strict: true } : {});
  for (const [guest, host] of puts) vm.writeFile(guest, readFileSync(host), 0o755);
  const size = () => ({ rows: process.stdout.rows || 24, cols: process.stdout.columns || 80 });
  const p = vm.spawn(args, { tty: tty ? size() : undefined });
  p.onoutput = (d, stream) => (stream === 2 ? process.stderr : process.stdout).write(d);
  if (tty && process.stdin.isTTY) process.stdin.setRawMode(true);
  process.stdin.on('data', (d) => p.write(d));
  process.stdin.on('end', () => p.write(null));
  process.stdout.on('resize', () => p.resize(size().rows, size().cols));
  const code = await p.exit;
  if (process.env.WASMOS_STATS) console.error(vm.stats());
  // Large writes to a pipe are asynchronous.
  process.stdout.write('', () => process.exit(code));
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  main().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}
