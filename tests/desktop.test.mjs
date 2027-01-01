import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { test } from 'node:test';
import { createVM } from '../host/node.mjs';
import { Screen } from '../web/screen.mjs';

const image = new URL('../image-desktop', import.meta.url).pathname;

test('the desktop shows what is typed', { skip: !existsSync(`${image}/index.gz`) && 'no image-desktop', timeout: 50000 }, async () => {
  const vm = await createVM({ image });
  const p = vm.spawn(['/usr/local/bin/desktop', '640x480']);
  let size;
  let drawn = Date.now();
  const screen = new Screen((d) => p.write(d), { size: (...s) => (size = s), put: () => (drawn = Date.now()), copy() {} });
  let errors = '';
  p.onoutput = (d, stream) => (stream === 2 ? (errors += Buffer.from(d)) : screen.data(d));
  await Promise.race([screen.open(), p.exit.then((code) => assert.fail(`ended with ${code}: ${errors}`))]);
  assert.deepEqual(size, [640, 480]);
  const until = async (command) => {
    while ((await vm.exec(command)).code) await new Promise((r) => setTimeout(r, 100));
  };
  await until('ps -o comm= --ppid $(pidof xterm) | grep bash');
  // Keys go nowhere until the window is there.
  while (Date.now() - drawn < 1500) await new Promise((r) => setTimeout(r, 50));
  const before = drawn;
  screen.pointer(200, 200, 0);
  screen.pointer(200, 200, 1);
  screen.pointer(200, 200, 0);
  for (const c of 'echo ok > /tmp/typed\n') {
    const k = c === '\n' ? 0xff0d : c.charCodeAt(0);
    screen.key(k, true);
    screen.key(k, false);
  }
  await until('grep ok /tmp/typed');
  assert.ok(drawn > before);
  screen.resize(800, 600);
  while (size[0] !== 800) await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(size, [800, 600]);
  vm.stop();
});
