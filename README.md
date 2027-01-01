# wasmos

Ubuntu 26.04 Server userland in WebAssembly, written in Rust. Runs unmodified
Ubuntu packages (`riscv64`) in Node, in the browser and on Cloudflare Workers.

There is no hypervisor and no boot: a RISC-V RVA23 interpreter starts the
programs, a JIT compiles their hot code to WebAssembly modules, and the Linux
system calls are implemented in Rust. Each VM is one
WebAssembly instance with its own in-memory disk.

## Use

Needs Rust with the `wasm32-unknown-unknown` target and Node 22 or later.

```bash
npm ci && npm run build   # also downloads Ubuntu Base and builds image/
npm start                 # a shell
npm start -- /bin/bash -c 'apt-get update && apt-get install -y jq'
npm test
```

From JavaScript:

```js
import { createVM } from './host/node.mjs';
const vm = await createVM();
const { code, stdout } = await vm.exec('uname -a', { timeout: 10000 });
```

`vm.snapshot()` copies a VM with its running programs; `VM.restore()` starts
any number of copies from it.

## Browser

`npm run build` writes a static site to `dist/`. The workflow in
`.github/workflows/pages.yml` publishes it to GitHub Pages. Browsers cannot open
TCP connections, so `apt`, `curl` and `git` need the Worker below; enter its
address and token under "Network".

## Cloudflare Worker

```bash
npx wrangler secret put WASMOS_TOKEN --config worker/wrangler.jsonc
npm run deploy
curl https://wasmos.EXAMPLE.workers.dev/run -H "Authorization: Bearer $TOKEN" \
  -d '{"cmd": "sort /in", "files": {"/in": "b\na\n"}}'
```

Requires the Workers Paid plan: the free plan allows 10 ms of CPU time per
request. An isolate has 128 MB of memory, enough for shell tools and scripts
but not for `apt-get update` with all of Ubuntu's package lists. Whoever holds
the token can open TCP connections through the Worker.

## Limits

- CPU-bound code runs about as fast as in QEMU's user mode: 3 to 5 times slower
  than native x86 in `tests/bench` and gzip, 10 to 30 times slower in perl and
  bash, and more where native programs use special CPU instructions (sha256).
- No JIT on Cloudflare Workers, which cannot compile WebAssembly at run time.
  The interpreter there is 2 to 6 times slower. `jit: 0` turns the JIT off
  elsewhere.
- One CPU core per VM. No kernel modules, containers, GPU or systemd services.
- Outgoing TCP and DNS only.
- Files live in memory; use snapshots to keep them.

## Layout

| Path | Content |
| --- | --- |
| `crates/core` | CPU, memory, file system, processes, system calls |
| `crates/cli` | Image builder and a native runner for development (no network) |
| `crates/wasm` | WebAssembly interface |
| `host` | JavaScript host (`vm.mjs`) and Node front end |
| `web`, `worker` | Browser page, Cloudflare Worker |
| `tests/isa` | Compares about 3900 instruction cases with QEMU; `WASMOS_JIT=1` compiles everything |
