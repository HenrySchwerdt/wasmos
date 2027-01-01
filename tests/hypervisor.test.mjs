import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { createHypervisor, createVM } from '../host/node.mjs';

const MB = 1 << 20;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let hv;
before(async () => (hv = await createHypervisor({ threads: 2, idle: 200 })));
after(() => hv.close());

const until = async (f, what) => {
  const end = Date.now() + 15000;
  while (!f()) {
    if (Date.now() > end) assert.fail(what);
    await sleep(20);
  }
};

test('VMs are separate and share nothing', async () => {
  const [a, b] = await Promise.all([hv.create(), hv.create()]);
  await a.writeFile('/root/f', 'a');
  const r = await Promise.all([a.exec('cat f'), b.exec('cat f')]);
  assert.deepEqual(r.map((x) => [x.code, x.stdout]), [[0, 'a'], [1, '']]);
});
test('an idle VM sleeps in little memory and wakes up with its programs', async () => {
  const vm = await hv.create({ name: 'idle' });
  const p = await vm.spawn(['/bin/bash', '-c', 'x=42; while read y; do echo $x$y; done']);
  let out = '';
  p.onoutput = (d) => (out += new TextDecoder().decode(d));
  for (const word of ['a', 'b']) {
    await until(() => vm.state === 'asleep', 'does not sleep');
    assert.ok(vm.info().hostMemory < 2 * MB, `${vm.info().hostMemory} bytes`);
    p.write(`${word}\n`);
    await until(() => out.includes(`42${word}`), 'no answer');
  }
  p.write(null);
  assert.equal(await p.exit, 0);
});
test('a timer wakes a sleeping VM on time', async () => {
  const vm = await hv.create();
  const began = Date.now();
  const p = vm.exec('a=$(date +%s%N); sleep 2; b=$(date +%s%N); echo $(((b - a) / 1000000))');
  await until(() => vm.state === 'asleep', 'does not sleep');
  const r = await p;
  const ms = Date.now() - began;
  assert.ok(ms >= 2000 && ms < 3000, `${ms} ms outside`);
  assert.ok(r.stdout >= 2000 && r.stdout < 3000, `${r.stdout} ms inside`);
});
test('clones continue independently', async () => {
  const vm = await hv.create({ name: 'first' });
  await vm.exec('echo 1 > f');
  const copy = await vm.clone('second');
  await Promise.all([vm.exec('echo 2 >> f'), copy.exec('echo 3 >> f')]);
  assert.equal((await vm.exec('cat f')).stdout, '1\n2\n');
  assert.equal((await copy.exec('cat f')).stdout, '1\n3\n');
  await assert.rejects(vm.clone('second'), /there is a VM/);
});
test('memory limit', async () => {
  const vm = await hv.create({ memory: 64 * MB });
  const r = await vm.exec('head -c 200M /dev/zero > f; echo $?; rm f; x=$(head -c 200M /dev/zero | tr "\\0" a)');
  assert.equal(r.stdout, '1\n');
  assert.equal(r.code, 137);
  assert.equal((await vm.exec('echo ok')).stdout, 'ok\n');
});
test('CPU time follows weights and limits', async () => {
  const one = await createHypervisor({ threads: 1 });
  try {
    const vms = await Promise.all([{ weight: 1 }, { weight: 3 }, { cpus: 0.1 }].map((l) => one.create(l)));
    await Promise.all(vms.map((v) => v.spawn(['/bin/bash', '-c', 'while :; do :; done'])));
    await sleep(1500);
    const at = vms.map((v) => v.cpu);
    await sleep(3000);
    const [a, b, c] = vms.map((v, i) => v.cpu - at[i]);
    assert.ok(b / a > 2.3 && b / a < 3.9, `weights: ${a} ${b}`);
    assert.ok(c > 150 && c < 450, `limit: ${c}`);
  } finally {
    await one.close();
  }
});
test('busy VMs spread over the threads', async () => {
  const vms = await Promise.all([1, 2].map(() => hv.create()));
  const [a, b] = vms;
  const spin = ['/bin/bash', '-c', 'while :; do :; done'];
  await Promise.all(vms.map((v) => v.spawn(spin)));
  await until(() => a.thread && b.thread && a.thread !== b.thread && a.load > 0.5 && b.load > 0.5, 'not spread');
  await Promise.all(vms.map((v) => v.remove()));
});
test('more VMs than memory', async () => {
  const small = await createHypervisor({ threads: 2, memory: 100 * MB, idle: 60000 });
  try {
    const vms = await Promise.all(Array.from({ length: 20 }, () => small.create()));
    const r = await Promise.all(vms.map((v, i) => v.exec(`echo ${i} > f; cat f`)));
    assert.deepEqual(r.map((x) => x.stdout), vms.map((_, i) => `${i}\n`));
    const again = await Promise.all(vms.map((v) => v.exec('cat f')));
    assert.deepEqual(again.map((x) => x.stdout), vms.map((_, i) => `${i}\n`));
    assert.ok(small.awake() <= 130 * MB, `${small.awake()}`);
  } finally {
    await small.close();
  }
});
test('programs go on after sleep and clone', async () => {
  const vm = await hv.create();
  const run = vm.exec('for i in {1..60000}; do :; done; echo done');
  await until(() => vm.thread, 'does not start');
  const copy = await vm.clone('busy-copy');
  await vm.sleep();
  assert.equal(copy.programs.size, 1);
  assert.equal((await vm.exec('echo hi')).stdout, 'hi\n');
  assert.equal((await run).stdout, 'done\n');
  await until(() => copy.programs.size === 0, 'the copy stopped');
});
test('compressed files in the image stay as they are', async () => {
  const hv = await createHypervisor({ threads: 1 });
  const vm = await hv.create();
  const r = await vm.exec("find /usr/share -type f -name '*.gz' | xargs gzip -t && echo good", { timeout: 20000 });
  assert.equal(r.stdout, 'good\n', r.stderr);
  await hv.close();
});
test('image chunks only when they are needed', async () => {
  const vm = await createVM({ readAhead: 0 });
  assert.equal((await vm.exec('cat /usr/bin/* | wc -c; exit 3', { timeout: 20000 })).code, 3);
});
