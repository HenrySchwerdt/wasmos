// Build an image with a desktop from image/: a VM installs the packages, and
// its file system becomes the new image.
// Usage: node scripts/desktop.mjs OUTPUT
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createVM } from '../host/node.mjs';

const [output] = process.argv.slice(2);
if (!output) throw new Error('usage: desktop.mjs OUTPUT');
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
  apt-get install -y --no-install-recommends tigervnc-standalone-server jwm xterm x11-apps fontconfig fonts-dejavu-core
  fc-cache -f
  apt-get clean
  rm -rf /var/lib/apt/lists/* /var/log/apt/* /var/log/dpkg.log`);
vm.writeFile('/usr/local/bin/desktop', own('desktop.sh'), 0o755);
vm.writeFile('/etc/jwm/system.jwmrc', own('jwmrc'));
console.log('Packing');
await run("tar -C / -cf /tmp/root.tar --exclude='./proc/*' --exclude='./sys/*' --exclude='./dev/*' --exclude='./tmp/*' --exclude='./run/*' . && gzip -1 /tmp/root.tar");
mkdirSync('target/download', { recursive: true });
writeFileSync('target/download/desktop.tar.gz', await vm.readFile('/tmp/root.tar.gz'));
vm.stop();
execFileSync('cargo', ['run', '--release', '-p', 'wasmos-cli', '--', 'mkimage', 'target/download/desktop.tar.gz', output], { stdio: 'inherit' });
process.exit();
