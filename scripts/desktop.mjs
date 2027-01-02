// Build an image with a desktop from image/: a VM installs the packages, and
// its file system becomes the new image.
// Usage: node scripts/desktop.mjs OUTPUT [x11|weston]
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createVM } from '../host/node.mjs';

const KINDS = {
  // An X server that is seen through VNC
  x11: {
    packages: 'tigervnc-standalone-server jwm xterm x11-apps fontconfig fonts-dejavu-core',
    files: { '/usr/local/bin/desktop': 'desktop.sh', '/etc/jwm/system.jwmrc': 'jwmrc' },
  },
  // A Wayland compositor for the display of the machine, see host/display.mjs
  weston: {
    packages: 'weston seatd fontconfig fonts-dejavu-core',
    files: { '/usr/local/bin/weston-desktop': 'weston.sh', '/etc/xdg/weston/weston.ini': 'weston.ini' },
  },
};
const [output, name = 'x11'] = process.argv.slice(2);
const kind = KINDS[name];
if (!output || !kind) throw new Error('usage: desktop.mjs OUTPUT [x11|weston]');
const vm = await createVM({ memoryLimit: 3 * 2 ** 30 });
const run = async (command) => {
  const r = await vm.exec(`set -e; ${command}`, { timeout: 1_200_000 });
  if (r.code) throw new Error(`${command}: exit code ${r.code}\n${r.stdout.slice(-2000)}\n${r.stderr.slice(-2000)}`);
  return r.stdout;
};
const own = (path) => readFileSync(new URL(path, import.meta.url));

console.log('Installing the desktop');
await run('apt-get update');
await run(`export DEBIAN_FRONTEND=noninteractive
  apt-get install -y --no-install-recommends ${kind.packages}
  fc-cache -f
  apt-get clean
  rm -rf /var/lib/apt/lists/* /var/log/apt/* /var/log/dpkg.log`);
for (const [path, file] of Object.entries(kind.files)) vm.writeFile(path, own(file), file.endsWith('.sh') ? 0o755 : 0o644);
console.log('Packing');
await run("tar -C / -cf /tmp/root.tar --exclude='./proc/*' --exclude='./sys/*' --exclude='./dev/*' --exclude='./tmp/*' --exclude='./run/*' . && gzip -1 /tmp/root.tar");
mkdirSync('target/download', { recursive: true });
const tar = `target/download/${name}.tar.gz`;
writeFileSync(tar, await vm.readFile('/tmp/root.tar.gz'));
vm.stop();
execFileSync('cargo', ['run', '--release', '-p', 'wasmos-cli', '--', 'mkimage', tar, output], { stdio: 'inherit' });
process.exit();
