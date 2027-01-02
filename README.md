# wasmos

Ubuntu 26.04 Server userland in WebAssembly, written in Rust. Runs unmodified
Ubuntu packages (`riscv64`) in Node, in the browser and on Cloudflare Workers.

There is no virtual hardware and no boot: a RISC-V RVA23 interpreter starts the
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

### Code compiled in advance

The build records what common Ubuntu programs run, as one WebAssembly module
(`code.wasm`). VMs then start with fast code, and all VMs of a process share it.
It knows code pages by a hash of their contents, so it also fits the same
programs in other images; where a program stays for long, the JIT still makes
its own. For other programs, record them with a script that runs them:

```bash
node scripts/precompile.mjs image my-code.wasm my-commands.sh
```

```js
const vm = await createVM({ code: 'my-code.wasm' });
```

It belongs to one build of `wasmos.wasm`; others refuse it or ignore it.

`vm.snapshot()` copies a VM with its running programs; `VM.restore()` starts
any number of copies from it.

## Many VMs

```js
import { createHypervisor } from './host/node.mjs';
const hv = await createHypervisor({ memory: 4 * 2 ** 30 });
const vm = await hv.create({ name: 'agent-1', memory: 512 * 2 ** 20, cpus: 0.5 });
await vm.exec('echo hello > file');
const copy = await vm.clone('agent-2');
await vm.setLimits({ cpus: 1, weight: 2 });
```

The hypervisor spreads VMs over threads. They share CPU time by `weight`, and
`cpus` caps one VM. In the Rust hypervisor a VM with more than one, such as
`cpus: 4.0`, runs several of its programs at the same time, and only takes more
threads while it has work for them. Threads of one program still share one
core. The Rust hypervisor also compiles hot code on another thread while the
program goes on; the VM pays for that time too. `memory` is a hard limit that includes the VM's files:
writes fail above it, or the largest process is killed. `apt-get install` needs
about 512 MB.

A VM whose programs all wait for 2 seconds is put to sleep: only its difference
to the template stays, compressed, and the next call or timer wakes it up. VMs
with open TCP connections stay awake. Everything is in the memory of one
process; nothing is stored on disk.

Copies of a VM get different random numbers from the kernel (`/dev/urandom`), but
a shell that was already running continues with the same `$RANDOM` sequence.

### On servers, without JavaScript

`crates/hypervisor` does the same in Rust with wasmtime. Templates are mapped
copy-on-write, so new VMs start faster and share memory.

```bash
npm run build   # makes wasmos.wasm and image/
cargo build --profile server -p wasmos-hypervisor
target/server/wasmos-hypervisor --cache cache --code dist/code.wasm run uname -a
cargo test --profile server -p wasmos-hypervisor
```

The first start with `--code` compiles it all, which takes some seconds; the
cache keeps the machine code (60 MB) for later.

A template can learn: `Hypervisor::learn` (or `--learn FILE`) runs typical
commands in a VM that is thrown away, and gives all VMs of the template the code
that these run, compiled in advance. That works for any program. A Python script
that took 1.3 s in a new VM then takes 0.4 s.

VMs share what is the same for all: their template, the code that was compiled in
advance, and the files of the image, which each of them maps from one unpacked
copy in the cache (or in memory without one). What a VM writes stays its own.

`Vm::export` turns a VM with its running programs into bytes, and
`Hypervisor::import` continues it, also on another machine that has the same
version, image and template (`export_template`).

`scripts/compare.sh` runs the same tasks natively in Docker and here. On 4 cores
of a cloud server, with the second of two runs in the same VM:

| | Docker | wasmos |
| --- | --- | --- |
| start and `echo` | 270 to 290 ms | 5 to 7 ms |
| `grep`, `find`, `tar`, `dpkg -l` | 5 to 15 ms | 3 to 7 times longer |
| start 50 programs | 180 to 200 ms | 2 times longer |
| `perl` and `awk` over 9000 lines | 10 to 30 ms | 5 to 16 times longer |

Perl and awk take up to 48 times longer when they run for the first time in a
VM. Programs as large as `rustc` need code compiled in advance: a small program
takes 5.5 s with it and 12.2 s without, natively 0.3 s on several cores.

By default, guests can connect to everything that the host reaches, internal
networks included. Before you run programs of strangers, pass a `connect`
function that checks addresses. `--cache` directories contain machine code:
nobody else may be able to write there.

## Browser

`npm run build` writes a static site to `dist/`. The workflow in
`.github/workflows/pages.yml` publishes it to GitHub Pages. Browsers cannot open
TCP connections, so `apt`, `curl` and `git` need the Worker below; enter its
address and token under "Network".

The button "Desktop" shows X11 programs: a VNC server runs in the VM, and its
bytes go through a program's output to `web/screen.mjs`, without any network.
`scripts/desktop.mjs` makes the image for it by installing the packages in a VM.
An untouched machine is exchanged for a prepared one where the desktop runs
already (`desktop.bin`, 14 MB); otherwise the desktop is started in yours.

## Graphics

`vm.display()` plugs a screen, a keyboard and a pointer into a VM. Programs see
`/dev/dri/card0` and `renderD128` with the interface of the `virtio_gpu` driver,
and `/dev/input/event*`, so unmodified libdrm, libinput and Wayland compositors
work. Without that call a VM has none of it.

```bash
node scripts/desktop.mjs image-weston weston   # an image with Weston
```

```js
import { Picture, png } from './host/display.mjs';
const vm = await createVM({ image: 'image-weston', memoryLimit: 2 ** 31 });
const picture = new Picture();
const display = vm.display(picture, { width: 1280, height: 720 });
vm.spawn(['/usr/local/bin/weston-desktop']);
display.pointer(16, 16, 1);
display.type('ls\n');
await writeFile('screen.png', await png(picture));
```

`Picture` keeps the picture in memory. In a browser, pass an object that puts
pixels on a canvas instead; `host/display.mjs` describes its methods. The host
only gets the parts that changed. `display.resize()` offers another size to the
guest; whether it is used depends on the compositor (Weston keeps its own).

There is one screen with 60 pictures per second and no 3D: the guest's
processor draws everything. No udevd or logind is needed: the files that udevd
would write are there, and `seatd` gives compositors access to the devices.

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

- CPU-bound code is 3 to 5 times slower than native x86 in `tests/bench` and
  gzip, 8 to 20 times slower in perl, bash and rustc, and more where native
  programs use special CPU instructions (sha256).
- No JIT on Cloudflare Workers, which cannot compile WebAssembly at run time.
  Only code compiled in advance is fast there; the interpreter is 2 to 6 times
  slower. `jit: 0` turns the JIT off elsewhere.
- One CPU core per VM in Node.js, the browser and Workers; in the Rust
  hypervisor one per program. No kernel modules, containers, 3D graphics or
  systemd services.
- Outgoing TCP and DNS only.
- Files live in memory; use snapshots to keep them.

## Layout

| Path | Content |
| --- | --- |
| `crates/core` | CPU, memory, file system, processes, system calls |
| `crates/cli` | Image builder and a native runner for development (no network) |
| `crates/wasm` | WebAssembly interface |
| `crates/hypervisor` | Hypervisor for servers, with wasmtime |
| `host` | JavaScript host (`vm.mjs`), hypervisor and Node front end |
| `web`, `worker` | Browser page, Cloudflare Worker |
| `tests/isa` | Compares about 3900 instruction cases with QEMU; `WASMOS_JIT=1` compiles everything |
