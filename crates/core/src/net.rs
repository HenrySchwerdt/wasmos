//! Sockets: unix and loopback connections inside the VM, TCP to the outside
//! through the host, and a built-in name server.
//!
//! The name server never asks anyone. It hands out addresses from 198.18/15
//! and remembers the name, so the host connects by name. That works behind
//! proxies and on platforms without UDP.

use crate::abi::*;
use crate::file::*;
use crate::fs::{Inode, Kind};
use crate::kernel::{bump, gen, host, Kernel, Res, Stop, Task};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};

pub const AF_UNIX: u32 = 1;
pub const AF_INET: u32 = 2;
pub const AF_NETLINK: u32 = 16;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Addr {
    None,
    /// Path or abstract name (leading zero).
    Unix(Vec<u8>),
    Inet([u8; 4], u16),
    /// Port and groups of a netlink socket
    Netlink(u32, u32),
}

#[derive(Default)]
pub struct Conn {
    /// 0 connecting, 1 connected, 2 failed
    pub state: u32,
    pub rx: VecDeque<u8>,
    pub eof: bool,
}

pub enum SockState {
    New,
    Listen(VecDeque<(End, End, Addr, Cred)>),
    /// Receiving and sending side.
    Stream(Option<End>, Option<End>),
    Host(u32, Rc<RefCell<Conn>>),
    Dgram(VecDeque<(Vec<u8>, Addr)>),
}

/// Process, user and group
pub type Cred = (i32, u32, u32);

pub struct Sock {
    pub domain: u32,
    pub ty: u32,
    pub state: RefCell<SockState>,
    pub local: RefCell<Addr>,
    pub peer: RefCell<Addr>,
    pub err: Cell<i32>,
    pub peer_cred: Cell<Cred>,
}

impl Drop for Sock {
    fn drop(&mut self) {
        if let SockState::Host(id, _) = &*self.state.borrow() {
            host().net_close(*id, true);
        }
        bump();
    }
}

#[derive(Default)]
pub struct Net {
    next_id: u32,
    next_port: u16,
    pub conns: HashMap<u32, Weak<RefCell<Conn>>>,
    listeners: HashMap<Addr, Weak<Sock>>,
    names: Vec<String>,
    /// Who wants to know about devices, and how many events there were
    monitors: Vec<Weak<Sock>>,
    pub events: u32,
}

impl Sock {
    pub fn new(domain: u32, ty: u32) -> Rc<Sock> {
        Rc::new(Sock {
            domain,
            ty,
            state: RefCell::new(if ty == SOCK_DGRAM { SockState::Dgram(VecDeque::new()) } else { SockState::New }),
            local: RefCell::new(Addr::None),
            peer: RefCell::new(Addr::None),
            err: Cell::new(0),
            peer_cred: Cell::new((0, 0, 0)),
        })
    }

    /// Data, its sender, and open files that came along
    pub fn recv(&self, max: usize, peek: bool) -> Result<(Vec<u8>, Addr, Vec<FileRef>), i32> {
        let from = self.peer.borrow().clone();
        match &mut *self.state.borrow_mut() {
            SockState::Stream(Some(r), _) => {
                if peek {
                    let p = r.pipe.borrow();
                    if p.buf.is_empty() && p.writers > 0 {
                        return Err(EAGAIN);
                    }
                    return Ok((p.buf.iter().take(max).copied().collect(), from, Vec::new()));
                }
                let (d, files) = r.receive(max)?;
                Ok((d, from, files))
            }
            SockState::Stream(None, _) => Ok((Vec::new(), from, Vec::new())),
            SockState::Host(_, c) => {
                let mut c = c.borrow_mut();
                if c.state == 2 && c.rx.is_empty() {
                    return Ok((Vec::new(), from, Vec::new()));
                }
                if c.rx.is_empty() {
                    return if c.eof { Ok((Vec::new(), from, Vec::new())) } else { Err(EAGAIN) };
                }
                let n = max.min(c.rx.len());
                let v = if peek { c.rx.iter().take(n).copied().collect() } else { c.rx.drain(..n).collect() };
                Ok((v, from, Vec::new()))
            }
            SockState::Dgram(q) => {
                let (mut d, a) = (if peek { q.front().cloned() } else { q.pop_front() }).ok_or(EAGAIN)?;
                d.truncate(max);
                Ok((d, a, Vec::new()))
            }
            _ => Err(ENOTCONN),
        }
    }

    pub fn send(&self, data: &[u8], files: &mut Vec<FileRef>) -> Result<usize, i32> {
        match &mut *self.state.borrow_mut() {
            SockState::Stream(_, Some(w)) => w.send(data, files),
            SockState::Stream(_, None) => Err(EPIPE),
            SockState::Host(id, c) => match c.borrow().state {
                0 => Err(EAGAIN),
                1 => {
                    host().net_send(*id, data);
                    Ok(data.len())
                }
                _ => Err(EPIPE),
            },
            _ => Err(ENOTCONN),
        }
    }

    pub fn poll(&self) -> u32 {
        let e = match &*self.state.borrow() {
            SockState::New => POLLOUT | POLLHUP,
            SockState::Listen(q) => if q.is_empty() { 0 } else { POLLIN },
            SockState::Stream(r, w) => {
                let mut e = 0;
                match r {
                    Some(r) => {
                        let p = r.poll();
                        e |= p & POLLIN;
                        if p & POLLHUP != 0 {
                            e |= POLLIN | POLLRDHUP;
                            if w.as_ref().is_none_or(|w| w.poll() & POLLERR != 0) {
                                e |= POLLHUP;
                            }
                        }
                    }
                    None => e |= POLLIN | POLLRDHUP,
                }
                if let Some(w) = w {
                    e |= w.poll() & POLLOUT;
                }
                e
            }
            SockState::Host(_, c) => {
                let c = c.borrow();
                match c.state {
                    0 => 0,
                    1 => POLLOUT | if !c.rx.is_empty() || c.eof { POLLIN } else { 0 } | if c.eof { POLLRDHUP } else { 0 },
                    _ => POLLIN | POLLOUT | POLLERR | POLLHUP,
                }
            }
            SockState::Dgram(q) => POLLOUT | if q.is_empty() { 0 } else { POLLIN },
        };
        e | if self.err.get() != 0 { POLLERR } else { 0 }
    }

    pub fn shutdown(&self, how: u32) -> Result<(), i32> {
        match &mut *self.state.borrow_mut() {
            SockState::Stream(r, w) => {
                if how != 1 {
                    *r = None;
                }
                if how != 0 {
                    *w = None;
                }
            }
            SockState::Host(id, _) if how != 0 => host().net_close(*id, false),
            SockState::Host(..) => {}
            _ => return Err(ENOTCONN),
        }
        bump();
        Ok(())
    }
}

/// Two connected stream ends: (receive, send) for each side.
pub fn pair() -> ((End, End), (End, End)) {
    let (a, b) = (PipeRef::default(), PipeRef::default());
    let x = (End::new(&a, false), End::new(&b, true));
    let y = (End::new(&b, false), End::new(&a, true));
    (x, y)
}

impl Net {
    /// Tell everybody who listens about a device: group 1 as the kernel does,
    /// group 2 as udevd.
    pub fn uevent(&mut self, title: &str, properties: &str) {
        let plain = [title.as_bytes(), b"\0", properties.as_bytes()].concat();
        let mut full = b"libudev\0\xfe\xed\xca\xfe".to_vec();
        // Size of this header, place and size of the properties; the rest is
        // for filters.
        for v in [40, 40, properties.len() as u32, 0, 0, 0, 0] {
            full.extend(v.to_le_bytes());
        }
        full.extend(properties.as_bytes());
        for m in self.monitors.iter().filter_map(|m| m.upgrade()) {
            let Addr::Netlink(_, groups) = *m.local.borrow() else { continue };
            if let SockState::Dgram(q) = &mut *m.state.borrow_mut() {
                for (group, d) in [(1, &plain), (2, &full)] {
                    if groups & group != 0 && q.len() < 64 {
                        q.push_back((d.clone(), Addr::Netlink(0, group)));
                    }
                }
            }
        }
        bump();
    }
}

impl Kernel {
    // --- host side -------------------------------------------------------------

    fn conn(&mut self, id: u32) -> Option<Rc<RefCell<Conn>>> {
        let c = self.net.conns.get(&id)?.upgrade();
        if c.is_none() {
            self.net.conns.remove(&id);
        }
        c
    }
    pub fn net_connected(&mut self, id: u32, ok: bool) {
        if let Some(c) = self.conn(id) {
            c.borrow_mut().state = if ok { 1 } else { 2 };
            bump();
        }
    }
    /// Returns the number of bytes waiting, so that the host can slow down.
    pub fn net_data(&mut self, id: u32, data: &[u8]) -> usize {
        let Some(c) = self.conn(id) else { return 0 };
        let mut c = c.borrow_mut();
        c.rx.extend(data);
        bump();
        c.rx.len()
    }
    pub fn net_eof(&mut self, id: u32) {
        if let Some(c) = self.conn(id) {
            c.borrow_mut().eof = true;
            bump();
        }
    }

    // --- system calls ------------------------------------------------------------

    pub fn read_addr(&mut self, t: &Task, a: u64, len: u64) -> Res<Addr> {
        if len < 2 || len > 128 {
            return Err(EINVAL.into());
        }
        let b = t.mm.get().bytes(a, len as usize)?;
        match u16::from_le_bytes([b[0], b[1]]) as u32 {
            AF_UNIX => {
                let p = &b[2..];
                if p.first() == Some(&0) {
                    return Ok(Addr::Unix(p.to_vec()));
                }
                let p = p.split(|c| *c == 0).next().unwrap_or(b"");
                Ok(if p.is_empty() { Addr::None } else { Addr::Unix(p.to_vec()) })
            }
            AF_INET if len >= 8 => Ok(Addr::Inet([b[4], b[5], b[6], b[7]], u16::from_be_bytes([b[2], b[3]]))),
            AF_NETLINK if len >= 12 => {
                let v = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
                Ok(Addr::Netlink(v(4), v(8)))
            }
            0 => Ok(Addr::None),
            _ => Err(EAFNOSUPPORT.into()),
        }
    }

    pub fn write_addr(&mut self, t: &Task, addr: &Addr, domain: u32, a: u64, lenp: u64) -> Res<()> {
        if a == 0 || lenp == 0 {
            return Ok(());
        }
        let mut b = (domain as u16).to_le_bytes().to_vec();
        match addr {
            Addr::Unix(p) => {
                b.extend(p);
                if p.first() != Some(&0) {
                    b.push(0);
                }
            }
            Addr::Inet(ip, port) => {
                b.extend(port.to_be_bytes());
                b.extend(ip);
                b.extend([0; 8]);
            }
            Addr::Netlink(port, groups) => b.extend([0, *port, *groups].iter().flat_map(|v| v.to_le_bytes()).skip(2)),
            Addr::None if domain == AF_INET => b.extend([0; 14]),
            Addr::None => {}
        }
        let mm = t.mm.get();
        let max = mm.r32(lenp)? as usize;
        mm.write(a, &b[..b.len().min(max)])?;
        mm.w32(lenp, b.len() as u32)?;
        Ok(())
    }

    /// Key under which a listener is found.
    fn listen_key(&mut self, t: &Task, a: &Addr) -> Res<Addr> {
        Ok(match a {
            Addr::Unix(p) if p[0] != 0 => {
                let n = self.walk(t, None, p, true)?.node()?;
                Addr::Unix([&b"\0\0ino"[..], &n.ino.to_le_bytes()].concat())
            }
            Addr::Inet(_, port) => Addr::Inet([127, 0, 0, 1], *port),
            a => a.clone(),
        })
    }

    pub fn sock_bind(&mut self, t: &Task, s: &Rc<Sock>, a: Addr) -> Res<i64> {
        let a = match a {
            Addr::Unix(p) if p[0] != 0 => {
                let r = self.walk(t, None, &p, false)?;
                if r.node.is_some() {
                    return Err(EADDRINUSE.into());
                }
                r.dir.link(&r.name, &Inode::new(S_IFSOCK | 0o755, 0, Kind::Sock))?;
                Addr::Unix(p)
            }
            Addr::Inet(ip, 0) => Addr::Inet(ip, self.free_port()),
            Addr::Inet(ip, p) => {
                if s.ty == SOCK_STREAM && self.net.listeners.get(&Addr::Inet([127, 0, 0, 1], p)).is_some_and(|l| l.strong_count() > 0) {
                    return Err(EADDRINUSE.into());
                }
                Addr::Inet(ip, p)
            }
            Addr::Netlink(port, groups) => {
                self.net.monitors.retain(|m| m.strong_count() > 0);
                self.net.monitors.push(Rc::downgrade(s));
                Addr::Netlink(if port == 0 { Rc::as_ptr(s) as usize as u32 } else { port }, groups)
            }
            a => a,
        };
        *s.local.borrow_mut() = a;
        Ok(0)
    }

    fn free_port(&mut self) -> u16 {
        self.net.next_port = if self.net.next_port < 32768 { 32768 } else { self.net.next_port.wrapping_add(1).max(32768) };
        self.net.next_port
    }

    pub fn sock_listen(&mut self, t: &Task, s: &Rc<Sock>) -> Res<i64> {
        if matches!(&*s.state.borrow(), SockState::Listen(_)) {
            return Ok(0);
        }
        if *s.local.borrow() == Addr::None && s.domain == AF_INET {
            let p = self.free_port();
            *s.local.borrow_mut() = Addr::Inet([0; 4], p);
        }
        let l = s.local.borrow().clone();
        let key = self.listen_key(t, &l)?;
        self.net.listeners.insert(key, Rc::downgrade(s));
        *s.state.borrow_mut() = SockState::Listen(VecDeque::new());
        s.peer_cred.set(self.cred(t));
        Ok(0)
    }

    pub fn cred(&mut self, t: &Task) -> Cred {
        let p = self.proc(t);
        (t.pid, p.uid[1], p.gid[1])
    }

    pub fn sock_connect(&mut self, t: &mut Task, s: &Rc<Sock>, a: Addr, nonblock: bool) -> Res<i64> {
        if s.ty == SOCK_DGRAM {
            if *s.local.borrow() == Addr::None && s.domain == AF_INET {
                let p = self.free_port();
                *s.local.borrow_mut() = Addr::Inet([10, 0, 2, 15], p);
            }
            *s.peer.borrow_mut() = a;
            return Ok(0);
        }
        let started = match &*s.state.borrow() {
            SockState::Host(_, c) => Some(c.borrow().state),
            SockState::Stream(..) => return Err(EISCONN.into()),
            SockState::New => None,
            _ => return Err(EINVAL.into()),
        };
        match started {
            Some(0) if t.deadline.is_some() => return Err(Stop::Block),
            Some(0) => return Err(EALREADY.into()),
            Some(1) if t.deadline.is_some() => return Ok(0),
            Some(1) => return Err(EISCONN.into()),
            Some(_) => return Err(ECONNREFUSED.into()),
            None => {}
        }
        let remote = match &a {
            Addr::None => return Err(EINVAL.into()),
            Addr::Inet(ip, port) if ip[0] != 127 && *ip != [0; 4] && *ip != [10, 0, 2, 15] => Some((*ip, *port)),
            _ => None,
        };
        *s.peer.borrow_mut() = a.clone();
        if let Some((ip, port)) = remote {
            let name = if ip[0] == 198 && ip[1] & 0xfe == 18 {
                let i = (ip[1] as usize & 1) << 16 | (ip[2] as usize) << 8 | ip[3] as usize;
                self.net.names.get(i.wrapping_sub(1)).cloned().ok_or(ENETUNREACH)?
            } else {
                format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
            };
            self.net.next_id += 1;
            let id = self.net.next_id;
            let c = Rc::new(RefCell::new(Conn::default()));
            self.net.conns.insert(id, Rc::downgrade(&c));
            *s.state.borrow_mut() = SockState::Host(id, c);
            let p = self.free_port();
            *s.local.borrow_mut() = Addr::Inet([10, 0, 2, 15], p);
            host().net_connect(id, &name, port);
            if nonblock {
                return Err(EINPROGRESS.into());
            }
            // Also marks the connection as started by this call.
            t.deadline = Some(crate::kernel::mono_ns() + 120_000_000_000);
            return Err(Stop::Block);
        }
        let key = self.listen_key(t, &a)?;
        let Some(l) = self.net.listeners.get(&key).and_then(|w| w.upgrade()) else {
            return Err(ECONNREFUSED.into());
        };
        if s.domain == AF_INET {
            let p = self.free_port();
            *s.local.borrow_mut() = Addr::Inet([127, 0, 0, 1], p);
        }
        let (x, y) = pair();
        let me = self.cred(t);
        match &mut *l.state.borrow_mut() {
            SockState::Listen(q) => q.push_back((y.0, y.1, s.local.borrow().clone(), me)),
            _ => return Err(ECONNREFUSED.into()),
        }
        *s.state.borrow_mut() = SockState::Stream(Some(x.0), Some(x.1));
        s.peer_cred.set(l.peer_cred.get());
        bump();
        Ok(0)
    }

    pub fn sock_accept(&mut self, s: &Rc<Sock>) -> Result<Rc<Sock>, i32> {
        let (r, w, peer, cred) = match &mut *s.state.borrow_mut() {
            SockState::Listen(q) => q.pop_front().ok_or(EAGAIN)?,
            _ => return Err(EINVAL),
        };
        let n = Sock::new(s.domain, s.ty);
        *n.state.borrow_mut() = SockState::Stream(Some(r), Some(w));
        *n.local.borrow_mut() = match &*s.local.borrow() {
            Addr::Inet(_, p) => Addr::Inet([127, 0, 0, 1], *p),
            a => a.clone(),
        };
        *n.peer.borrow_mut() = peer;
        n.peer_cred.set(cred);
        Ok(n)
    }

    pub fn sock_sendto(&mut self, s: &Rc<Sock>, data: &[u8], to: Option<Addr>, files: &mut Vec<FileRef>) -> Result<usize, i32> {
        if s.ty != SOCK_DGRAM || !matches!(&*s.state.borrow(), SockState::Dgram(_)) {
            return s.send(data, files);
        }
        let to = match to {
            Some(a) if a != Addr::None => a,
            _ => s.peer.borrow().clone(),
        };
        match to {
            Addr::None => Err(EDESTADDRREQ),
            Addr::Inet(_, 53) => {
                if let Some(r) = self.dns(data) {
                    if let SockState::Dgram(q) = &mut *s.state.borrow_mut() {
                        q.push_back((r, to));
                    }
                    bump();
                }
                Ok(data.len())
            }
            // Other datagrams have nowhere to go.
            _ => Ok(data.len()),
        }
    }

    fn dns(&mut self, q: &[u8]) -> Option<Vec<u8>> {
        let mut name = String::new();
        let mut i = 12;
        loop {
            let n = *q.get(i)? as usize;
            i += 1;
            if n == 0 {
                break;
            }
            if n > 63 {
                return None;
            }
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(&String::from_utf8_lossy(q.get(i..i + n)?));
            i += n;
        }
        let ty = u16::from_be_bytes([*q.get(i)?, *q.get(i + 1)?]);
        let question = q.get(12..i + 4)?;
        // A single label is never a public name.
        let known = name.contains('.') && !name.starts_with('_') && matches!(ty, 1 | 28);
        let answer = known && ty == 1;
        let mut r = q[..2].to_vec();
        r.extend([0x81, if known { 0x80 } else { 0x83 }, 0, 1, 0, answer as u8, 0, 0, 0, 0]);
        r.extend(question);
        if answer {
            let name = name.to_ascii_lowercase();
            let n = match self.net.names.iter().position(|x| *x == name) {
                Some(p) => p + 1,
                None => {
                    self.net.names.push(name);
                    self.net.names.len()
                }
            };
            r.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 198, 18 | (n >> 16 & 1) as u8, (n >> 8) as u8, n as u8]);
        }
        let _ = gen();
        Some(r)
    }
}
