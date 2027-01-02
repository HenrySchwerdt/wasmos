// Assemble dist/: the web page, the VM and the Ubuntu image.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';

process.chdir(new URL('..', import.meta.url).pathname);
execFileSync('cargo', ['build', '--release', '--target', 'wasm32-unknown-unknown', '-p', 'wasmos-wasm'], { stdio: 'inherit' });
if (!existsSync('image/index.gz')) execFileSync('scripts/image.sh', { stdio: 'inherit' });
const image = 'image-desktop';
if (!existsSync(`${image}/index.gz`)) execFileSync(process.execPath, ['scripts/desktop.mjs', image], { stdio: 'inherit' });

mkdirSync('dist/vendor', { recursive: true });
cpSync('web', 'dist', { recursive: true });
for (const f of ['vm.mjs', 'display.mjs', 'scheduler.mjs', 'start.mjs']) cpSync(`host/${f}`, `dist/${f}`);
rmSync('dist/image', { recursive: true, force: true });
cpSync(image, 'dist/image', { recursive: true });
cpSync('target/wasm32-unknown-unknown/release/wasmos.wasm', 'dist/wasmos.wasm');
cpSync('node_modules/@xterm/xterm/lib/xterm.mjs', 'dist/vendor/xterm.mjs');
cpSync('node_modules/@xterm/xterm/css/xterm.css', 'dist/vendor/xterm.css');
cpSync('node_modules/@xterm/addon-fit/lib/addon-fit.mjs', 'dist/vendor/addon-fit.mjs');
// What common programs run, compiled in advance.
const release = 'target/wasm32-unknown-unknown/release';
execFileSync(process.execPath, ['scripts/precompile.mjs', 'image', `${release}/code.wasm`], { stdio: 'inherit' });
cpSync(`${release}/code.wasm`, 'dist/code.wasm');
// A machine that has run common programs and waits at a prompt: one download
// instead of many, and no start of the shell.
const { createVM } = await import('../host/node.mjs');
const { VM } = await import('../host/vm.mjs');
const { pack } = await import('../host/start.mjs');
const load = (name) => readFileSync(`${image}/${name}.gz`);
const warm = await createVM({ image, jit: 0 });
// ls reads all colors at every start, which takes longer than all the rest
// with the 130 entries that are the default.
const colors = (color, names) => names.split(' ').map((n) => `.${n} ${color}\n`).join('');
warm.writeFile('/root/.dircolors', `# Short, because ls reads this at every start. "dircolors -p" prints the full list.
${colors('01;31', 'tar tgz zip gz bz2 xz zst 7z deb')}${colors('01;35', 'jpg jpeg png gif svg webp mp4 mkv webm')}${colors('00;36', 'mp3 ogg flac wav')}`);
const tty = { rows: 24, cols: 80 };
const first = warm.spawn(['/bin/bash', '-l'], { tty });
first.write(`ls; ls --color /; ls -la /etc; cat /etc/os-release | grep NAME | sort | head -3; pwd; id; ps; ps aux; df -h; free -m
uname -a; date; mkdir -p /tmp/x; cp /etc/hosts /tmp/x; mv /tmp/x/hosts /tmp/x/h; sed s/a/b/ /tmp/x/h; wc /tmp/x/h; find /tmp; rm -r /tmp/x
which perl; echo a | tr a b; awk 1 /etc/hosts; clear; ls /nowhere; nowhere; sleep 0; true; rm -f ~/.bash_history; HISTFILE= exit\n`);
if (await first.exit === 139) throw new Error('the shell crashed');
const shell = warm.spawn(['/bin/bash', '-l'], { tty });
await new Promise((ready, failed) => {
  let text = '';
  shell.onoutput = (d) => (text += Buffer.from(d)).endsWith('# ') && ready();
  setTimeout(() => failed(new Error(`no prompt: ${text}`)), 20000).unref();
});
const snapshot = await warm.snapshot({ compress: false, asTemplate: 'small' });
writeFileSync('dist/start.bin', await pack({ ...snapshot, shell: shell.pid }));
// The same machine with a desktop that waits for somebody to look at it.
const { Screen } = await import('../web/screen.mjs');
const viewer = warm.spawn(['/usr/local/bin/desktop', '1024x700']);
let errors = '';
let drawn = Date.now();
const nothing = () => void (drawn = Date.now());
const screen = new Screen((d) => viewer.write(d), { size() {}, put: nothing, copy: nothing });
viewer.onoutput = (d, stream) => (stream === 2 ? (errors += Buffer.from(d)) : screen.data(d));
viewer.exit.then((code) => {
  if (code !== 137) throw new Error(`the desktop ended with ${code}: ${errors}`);
});
await screen.open();
const started = Date.now();
const complete = async () => Date.now() - drawn > 3000 && (await warm.exec('pidof jwm && ps -o comm= --ppid $(pidof xterm) | grep bash')).code === 0;
while (!(await complete())) {
  if (Date.now() - started > 120000) throw new Error(`the desktop is not ready: ${errors}`);
  await new Promise((r) => setTimeout(r, 250));
}
viewer.kill(9);
await viewer.exit;
writeFileSync('dist/desktop.bin', await pack({ ...(await warm.snapshot({ compress: false, asTemplate: 'small' })), shell: shell.pid }));
warm.stop();
// What other common commands need; the page loads it while nothing happens.
const next = [];
const vm = await VM.restore({ ...warm.options, load: (name) => (next.push(name), load(name)) }, snapshot);
await vm.exec('dpkg -l; env; top -bn1; stat /; diff /etc/passwd /etc/group; grep root /etc/passwd; tar --version');
vm.stop();
// A saved machine only fits the exact build that saved it.
const hash = (...files) => files.reduce((h, f) => h.update(readFileSync(f)), createHash('sha256')).digest('hex').slice(0, 16);
const parts = ['dist/wasmos.wasm', 'dist/image/index.gz'];
writeFileSync('dist/version.json', JSON.stringify({ version: hash(...parts), files: hash(...parts, 'scripts/build.mjs', 'scripts/desktop.sh', 'scripts/jwmrc', 'scripts/precompile.mjs', 'host/start.mjs'), next }));
