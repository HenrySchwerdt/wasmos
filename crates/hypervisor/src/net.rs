//! Sockets of the guest, as tasks that copy data.

use crate::core::{Core, Credit};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

pub type Connecting = Pin<Box<dyn Future<Output = io::Result<Box<dyn Stream>>> + Send>>;
/// Opens a connection to a host name or address, and port. Also the place to
/// decide where guests may connect to.
pub type Connect = Arc<dyn Fn(String, u16) -> Connecting + Send + Sync>;

/// The VM that sockets belong to, as long as it is awake.
pub type Attach = Weak<Core>;
/// Tells a reader to go on.
pub type Ack = oneshot::Sender<()>;

/// TCP to anywhere that this machine reaches, its own network included. Port
/// 443 goes through HTTPS_PROXY if it is set.
pub fn tcp() -> Connect {
    Arc::new(|host, port| {
        Box::pin(async move {
            let proxy = std::env::var("HTTPS_PROXY").or_else(|_| std::env::var("https_proxy")).ok();
            let s = match proxy.filter(|p| port == 443 && !p.is_empty()) {
                Some(p) => tunnel(&p, &host, port).await?,
                None => TcpStream::connect((host.as_str(), port)).await?,
            };
            s.set_nodelay(true)?;
            Ok(Box::new(s) as Box<dyn Stream>)
        })
    })
}

async fn tunnel(proxy: &str, host: &str, port: u16) -> io::Result<TcpStream> {
    let bad = |m: &str| io::Error::other(format!("proxy: {m}"));
    let rest = proxy.split_once("://").map_or(proxy, |p| p.1).split('/').next().unwrap_or("");
    let (login, at) = rest.rsplit_once('@').map_or((None, rest), |(l, a)| (Some(l), a));
    let at = if at.rsplit_once(':').is_some_and(|p| p.1.parse::<u16>().is_ok()) { at.to_string() } else { format!("{at}:80") };
    let mut s = TcpStream::connect(at).await?;
    let login = login.map_or(String::new(), |l| format!("Proxy-Authorization: Basic {}\r\n", base64(&percent_decode(l))));
    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{login}\r\n").as_bytes()).await?;
    // Byte by byte, to leave what follows the answer to the guest.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 1 << 14 {
            return Err(bad("long answer"));
        }
        head.push(s.read_u8().await?);
    }
    match head.split(|b| *b == b' ').nth(1) {
        Some(b"200") => Ok(s),
        _ => Err(bad("refused")),
    }
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).filter(|_| b[i] == b'%');
        if let Some(v) = hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}
fn base64(d: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in d.chunks(3) {
        let v = c.iter().fold(0u32, |v, b| v << 8 | *b as u32) << (8 * (3 - c.len()));
        for i in 0..4 {
            out.push(if i > c.len() { '=' } else { ABC[(v >> (18 - 6 * i) & 63) as usize] as char });
        }
    }
    out
}

/// A VM stops while too much that it sent is waiting. If the other side takes
/// nothing for this long, the connection ends so that the VM can go on: it may
/// be waiting for the VM to read.
const STALL: Duration = Duration::from_secs(10);

enum Out {
    Data(Vec<u8>, Credit),
    End,
}

/// The side of the VM. Dropping it ends the connection at once.
pub struct Socket {
    vm: Attach,
    send: mpsc::UnboundedSender<Out>,
    read: JoinHandle<()>,
    write: Option<JoinHandle<()>>,
}

impl Socket {
    pub fn open(runtime: &tokio::runtime::Handle, connect: Option<Connect>, vm: Attach, id: u32, host: String, port: u16) -> Self {
        let (send, mut queue) = mpsc::unbounded_channel();
        let (opened, writer) = oneshot::channel();
        let at = vm.clone();
        let read = runtime.spawn(async move {
            let s = match connect {
                Some(c) => c(host, port).await.ok(),
                None => None,
            };
            let ok = s.is_some();
            post(&at, move |vm| vm.net_connected(id, ok));
            let Some(s) = s else { return };
            let (mut r, w) = tokio::io::split(s);
            let _ = opened.send(w);
            let mut buf = vec![0; 1 << 16];
            while let Ok(n @ 1..) = r.read(&mut buf).await {
                let (ack, more) = oneshot::channel();
                let d = buf[..n].to_vec();
                post(&at, move |vm| vm.net_data(id, &d, ack));
                if more.await.is_err() {
                    return;
                }
            }
            post(&at, move |vm| vm.net_eof(id));
        });
        let (at, reader) = (vm.clone(), read.abort_handle());
        let write = runtime.spawn(async move {
            let Ok(mut w) = writer.await else { return };
            while let Some(m) = queue.recv().await {
                let Out::Data(d, _credit) = m else {
                    let _ = w.shutdown().await;
                    continue;
                };
                let mut rest = &d[..];
                while !rest.is_empty() {
                    match tokio::time::timeout(STALL, w.write(rest)).await {
                        Ok(Ok(n @ 1..)) => rest = &rest[n..],
                        Ok(_) => return,
                        Err(_) if at.upgrade().is_some_and(|vm| vm.stopped()) => {
                            reader.abort();
                            return post(&at, move |vm| vm.net_eof(id));
                        }
                        Err(_) => {}
                    }
                }
            }
            let _ = w.shutdown().await;
        });
        Self { vm, send, read, write: Some(write) }
    }

    pub fn send(&self, data: Vec<u8>) {
        if let Some(vm) = self.vm.upgrade() {
            let credit = vm.owe(data.len());
            let _ = self.send.send(Out::Data(data, credit));
        }
    }
    /// The guest sends nothing more.
    pub fn end(&self) {
        let _ = self.send.send(Out::End);
    }
    /// The guest has closed it; what it sent still goes out.
    pub fn close(mut self) {
        self.write = None;
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.read.abort();
        if let Some(w) = &self.write {
            w.abort();
        }
    }
}

fn post(vm: &Attach, f: impl FnOnce(&mut crate::vm::Vm) -> crate::Result<()> + Send + 'static) {
    if let Some(vm) = vm.upgrade() {
        vm.post(f);
    }
}
