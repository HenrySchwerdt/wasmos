import { Terminal } from './vendor/xterm.mjs';
import { FitAddon } from './vendor/addon-fit.mjs';
import { connectDesktop } from './desktop.mjs';

const $ = (id) => document.getElementById(id);
const term = new Terminal({
  cursorBlink: true,
  fontFamily: 'ui-monospace, "Cascadia Mono", Menlo, Consolas, monospace',
  fontSize: 14,
  theme: { background: '#16130f', foreground: '#ece4d8', cursor: '#f0743e' },
});
const fit = new FitAddon();
term.loadAddon(fit);
term.open($('terminal'));
fit.fit();
term.focus();

const proxy = () => ({ url: localStorage.proxy || '', token: localStorage.token || '' });
const worker = new Worker('vm-worker.mjs', { type: 'module' });
const send = (type, rest = {}) => worker.postMessage({ type, ...rest });
const size = () => ({ rows: term.rows, cols: term.cols });

send('start', { size: size(), proxy: proxy() });
term.onData((data) => send('input', { data }));
term.onResize(() => send('resize', size()));
new ResizeObserver(() => $('terminal').hidden || fit.fit()).observe($('terminal'));

const desktop = connectDesktop($('desktop'), send, (text) => say(text));
$('switch').onclick = () => {
  const on = $('desktop').hidden;
  $('desktop').hidden = !on;
  $('terminal').hidden = on;
  $('switch').textContent = on ? 'Terminal' : 'Desktop';
  if (on) desktop.show();
  else term.focus();
};

let note = 0;
function say(text) {
  $('status').textContent = text;
  note = Date.now();
}
worker.onmessage = ({ data: m }) => {
  if (m.type === 'output') term.write(m.data);
  else if (m.type === 'screen') desktop.data(m.data);
  else if (m.type === 'screen-end') desktop.ended(m.text);
  else if (m.type === 'status') say(m.text);
  else if (m.type === 'saved') {
    $('save').disabled = false;
    say(m.text);
  } else if (m.type === 'stats' && Date.now() - note > 4000) {
    $('status').textContent = `${(m.wasmMemory / 2 ** 20).toFixed(0)} MB, ${m.processes} ${m.processes === 1 ? 'process' : 'processes'}`;
  } else if (m.type === 'error') {
    say('Stopped');
    term.write(`\r\n\x1b[31m${m.text}\x1b[0m\r\nReload the page to start again.\r\n`);
  }
};
worker.onerror = (e) => say(`Error: ${e.message}`);

$('save').onclick = () => {
  $('save').disabled = true;
  say('Saving');
  send('save');
};
$('reset').onclick = () => {
  if (confirm('Delete the saved machine and start with a fresh Ubuntu?')) send('reset');
};
worker.addEventListener('message', ({ data: m }) => m.type === 'reload' && location.reload());
$('upload').onclick = () => $('file').click();
$('file').onchange = async () => {
  for (const f of $('file').files) send('file', { name: f.name, data: new Uint8Array(await f.arrayBuffer()) });
  $('file').value = '';
  term.focus();
};
$('network').onclick = () => {
  $('proxy').value = proxy().url;
  $('token').value = proxy().token;
  $('dialog').showModal();
};
$('dialog').onclose = () => {
  if ($('dialog').returnValue === 'ok') {
    localStorage.proxy = $('proxy').value.trim().replace(/\/+$/, '');
    localStorage.token = $('token').value;
    send('proxy', { proxy: proxy() });
    say(localStorage.proxy ? 'Network on' : 'Network off');
  }
  term.focus();
};
