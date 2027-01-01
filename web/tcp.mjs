// TCP over a WebSocket to the wasmos Worker. Binary messages are data, the
// texts "open" and "end" tell about the connection.
export function tcpOver({ url, token }, { hostname, port, onopen, ondata, onclose }) {
  const u = new URL(`/tcp?host=${encodeURIComponent(hostname)}&port=${port}`, url);
  u.protocol = u.protocol === 'http:' ? 'ws:' : 'wss:';
  // Browsers cannot set headers here; the token travels as a subprotocol.
  const hex = [...new TextEncoder().encode(token)].map((b) => b.toString(16).padStart(2, '0')).join('');
  const ws = new WebSocket(u, ['wasmos', `t${hex}`]);
  ws.binaryType = 'arraybuffer';
  let closed = false;
  const close = () => {
    if (!closed) onclose();
    closed = true;
  };
  ws.onmessage = ({ data }) => {
    if (data === 'open') onopen();
    else if (data === 'end') close();
    else ondata(new Uint8Array(data));
  };
  ws.onclose = close;
  return {
    write: (d) => ws.readyState === 1 && ws.send(d),
    end: () => ws.readyState === 1 && ws.send('end'),
    destroy: () => ws.close(),
  };
}
