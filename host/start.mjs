// File format of a prepared machine: header length, JSON header, page numbers,
// gzip data of the pages.

/** `snapshot` was made without `compress`. */
export async function pack(snapshot) {
  const { gzipSync } = await import('node:zlib');
  const { memory, pages, ...rest } = snapshot;
  let head = JSON.stringify({ ...rest, pages: pages.length });
  // Page numbers must start at a multiple of four.
  head = head.padEnd(Math.ceil(head.length / 4) * 4);
  const size = Uint32Array.of(head.length);
  return Buffer.concat([new Uint8Array(size.buffer), Buffer.from(head), new Uint8Array(pages.buffer, pages.byteOffset, pages.byteLength), gzipSync(memory, { level: 9 })]);
}

/** Returns a snapshot for `VM.restore`. */
export function unpack(buffer) {
  const n = new Uint32Array(buffer, 0, 1)[0];
  const head = JSON.parse(new TextDecoder().decode(new Uint8Array(buffer, 4, n)));
  const pages = new Uint32Array(buffer, 4 + n, head.pages);
  return { ...head, pages, gzip: true, memory: new Uint8Array(buffer, 4 + n + pages.byteLength) };
}
