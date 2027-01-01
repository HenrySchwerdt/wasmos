// One thread of the hypervisor in Node.
import { parentPort } from 'node:worker_threads';
import { nodeOptions } from './node.mjs';
import { serve } from './thread.mjs';

const port = { postMessage: (m, t) => parentPort.postMessage(m, t) };
serve(port, ({ image, wasm, code, jit }) => {
  const o = nodeOptions({ image, wasm, code });
  return { ...o, ...(jit !== undefined && { jit }), load: async (name) => o.unpack(await o.load(name)), unpack: (d) => d };
});
parentPort.on('message', (data) => port.onmessage({ data }));
