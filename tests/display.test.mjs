import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { Picture } from '../host/display.mjs';
import { createVM, nodeOptions } from '../host/node.mjs';
import { VM } from '../host/vm.mjs';

const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, what) => {
  for (const end = Date.now() + 30000; !(await f()); await wait(20)) if (Date.now() > end) assert.fail(`no ${what}`);
};
const pixel = (p, x, y) => Buffer.from(p.rgba.subarray((y * p.width + x) * 4, (y * p.width + x + 1) * 4)).toString('hex');

test('a program uses the display, keyboard and pointer directly', { timeout: 60000 }, async (t) => {
  const vm = await createVM();
  t.after(() => vm.stop());
  assert.equal((await vm.exec('ls /dev/dri /dev/input /sys/class')).stdout, '');
  const picture = new Picture();
  const display = vm.display(picture, { width: 640, height: 480 });
  vm.writeFile('/tmp/display.pl', readFileSync(new URL('display.pl', import.meta.url)));
  const p = vm.spawn(['/usr/bin/perl', '/tmp/display.pl']);
  let out = '';
  let seen = 0;
  p.onoutput = (d) => (out += Buffer.from(d));
  // The next line must be this one.
  const line = async (text) => {
    await until(() => out.indexOf('\n', seen) >= 0, `${text} in ${out}`);
    const end = out.indexOf('\n', seen);
    assert.equal(out.slice(seen, end), text, out);
    seen = end + 1;
  };
  await line('driver virtio_gpu');
  await line('dumb 1');
  await line('mode 640x480');
  await line('shown');
  await until(() => picture.width, 'picture');
  assert.deepEqual([picture.width, picture.height], [640, 480]);
  assert.deepEqual([pixel(picture, 0, 0), pixel(picture, 639, 479)], ['112233ff', '112233ff']);
  p.write('\n');
  await line('flip 2 32 4711');
  assert.deepEqual([pixel(picture, 0, 0), pixel(picture, 1, 0)], ['abcdefff', '000000ff']);
  const parts = [];
  const { put } = picture;
  picture.put = (...a) => {
    parts.push(a.slice(0, 4));
    put.apply(picture, a);
  };
  p.write('\n');
  await line('dirty');
  await until(() => parts.length, 'damage');
  assert.deepEqual(parts, [[20, 10, 4, 2]]);
  assert.equal(pixel(picture, 20, 10), '00ff00ff');
  p.write('\n');
  await line('pointer');
  await until(() => picture.pointer.width, 'mouse pointer');
  const { width, height, x, y, rgba } = picture.pointer;
  assert.deepEqual([width, height, x, y], [64, 64, -3, 70]);
  // Half transparent red; programs give colors multiplied with that.
  assert.deepEqual([...rgba.subarray(0, 8)], [255, 0, 0, 128, 0, 0, 0, 0]);
  p.write('\n');
  await line('shared same');
  await line('atomic 2 32 4712');
  assert.equal(pixel(picture, 0, 0), '112233ff');
  await line('listening');
  display.resize(800, 600);
  await line('change ACTION=change HOTPLUG=1 DEVNAME=dri/card0');
  await line('mode 800x600');
  await line('input wasmos keyboard');
  await line('types 0 1 17');
  await wait(50);
  display.key('KeyA', true);
  await line('events 1:30:1 0:0:0');
  await line('input wasmos pointer');
  await line('types 0 1 2 3');
  await wait(50);
  display.pointer(320, 120, 1);
  await line('events 3:0:16384 3:1:8192 1:272:1 0:0:0');
  await line('passed hello wasmos');
  await line('end');
  await until(() => !picture.width, 'end of the picture');
  p.write(null);
  assert.equal(await p.exit, 0);
});

const image = new URL('../image-weston', import.meta.url).pathname;

test('a Wayland desktop with a terminal', { skip: !existsSync(`${image}/index.gz`) && 'no image-weston', timeout: 120000 }, async (t) => {
  const vm = await createVM({ image, memoryLimit: 2 ** 31 });
  t.after(() => vm.stop());
  const picture = new Picture();
  const display = vm.display(picture, { width: 800, height: 600 });
  const p = vm.spawn(['/usr/local/bin/weston-desktop', '--log=/tmp/weston.log']);
  void p.exit.then((code) => vm.stopped || assert.fail(`weston ended with ${code}`));
  let last = Date.now();
  const { done } = picture;
  picture.done = () => {
    last = Date.now();
    done.call(picture);
  };
  const quiet = () => (last = Date.now(), until(() => Date.now() - last > 800, 'rest'));
  // Background and panel are there.
  await until(() => picture.width && pixel(picture, 400, 300) !== '000000ff' && pixel(picture, 400, 4) !== pixel(picture, 400, 300), 'desktop');
  await quiet();
  assert.deepEqual([picture.width, picture.height], [800, 600]);
  // The first launcher starts a terminal.
  display.pointer(16, 16);
  await wait(200);
  display.pointer(16, 16, 1);
  display.pointer(16, 16, 0);
  await until(async () => (await vm.exec('ps -o comm= --ppid $(pidof weston-terminal) | grep sh')).code === 0, 'terminal');
  await quiet();
  const typed = async (v, d, text) => {
    d.type(`echo '${text}' > /tmp/typed\n`);
    await until(async () => (await v.exec('cat /tmp/typed')).stdout === `${text}\n`, text);
  };
  await typed(vm, display, 'Hello, World!');
  await quiet();
  const before = Buffer.from(picture.flat());

  // A copy shows the same picture to somebody else and goes on.
  const snapshot = await vm.snapshot();
  vm.stop();
  const copy = await VM.restore(nodeOptions({ image }), snapshot);
  t.after(() => copy.stop());
  const second = new Picture();
  const again = copy.display(second, { width: 800, height: 600 });
  copy.step();
  assert.ok(before.equals(Buffer.from(second.flat())));
  await typed(copy, again, 'again');
});
