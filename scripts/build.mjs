// Assemble dist/: the web page, the VM and the Ubuntu image.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';

process.chdir(new URL('..', import.meta.url).pathname);
execFileSync('cargo', ['build', '--release', '--target', 'wasm32-unknown-unknown', '-p', 'wasmos-wasm'], { stdio: 'inherit' });
if (!existsSync('image/index.gz')) execFileSync('scripts/image.sh', { stdio: 'inherit' });

mkdirSync('dist/vendor', { recursive: true });
cpSync('web', 'dist', { recursive: true });
cpSync('host/vm.mjs', 'dist/vm.mjs');
cpSync('image', 'dist/image', { recursive: true });
cpSync('target/wasm32-unknown-unknown/release/wasmos.wasm', 'dist/wasmos.wasm');
cpSync('node_modules/@xterm/xterm/lib/xterm.mjs', 'dist/vendor/xterm.mjs');
cpSync('node_modules/@xterm/xterm/css/xterm.css', 'dist/vendor/xterm.css');
cpSync('node_modules/@xterm/addon-fit/lib/addon-fit.mjs', 'dist/vendor/addon-fit.mjs');
// A saved machine only fits the exact build that saved it.
const hash = createHash('sha256').update(readFileSync('dist/wasmos.wasm')).update(readFileSync('dist/image/index.gz'));
writeFileSync('dist/version.json', JSON.stringify({ version: hash.digest('hex').slice(0, 16) }));
