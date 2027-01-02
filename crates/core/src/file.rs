//! Open files: regular files, pipes, consoles and the small event objects.

use crate::abi::*;
use crate::fs::InodeRef;
use crate::kernel::{bump, host};
use crate::net::Sock;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::{Rc, Weak};

pub const PIPE_CAP: usize = 65536;

#[derive(Default)]
pub struct Pipe {
    pub buf: VecDeque<u8>,
    pub readers: u32,
    pub writers: u32,
    /// A FIFO reader only sees end-of-file after a writer was there.
    pub had_writer: bool,
    /// Bytes that were read so far
    read: u64,
    /// Open files that somebody sent through a socket, with first byte and
    /// length of the message
    files: VecDeque<(u64, usize, Vec<FileRef>)>,
}
pub type PipeRef = Rc<RefCell<Pipe>>;

/// One end of a pipe; counts itself in and out.
pub struct End {
    pub pipe: PipeRef,
    pub write: bool,
}
impl End {
    pub fn new(pipe: &PipeRef, write: bool) -> End {
        let mut p = pipe.borrow_mut();
        if write {
            p.writers += 1;
            p.had_writer = true;
        } else {
            p.readers += 1;
        }
        drop(p);
        bump();
        End { pipe: pipe.clone(), write }
    }
    pub fn read(&self, max: usize) -> Result<Vec<u8>, i32> {
        self.receive(max).map(|r| r.0)
    }
    /// Read with the files that came along. One call does not go beyond a
    /// message with files, or into the next one.
    pub fn receive(&self, max: usize) -> Result<(Vec<u8>, Vec<FileRef>), i32> {
        let mut p = self.pipe.borrow_mut();
        if p.buf.is_empty() {
            return if p.writers == 0 && p.had_writer { Ok(Default::default()) } else { Err(EAGAIN) };
        }
        let at = p.read;
        let (len, files) = match p.files.pop_front_if(|f| f.0 == at) {
            Some((_, len, files)) => (len, files),
            None => (p.files.front().map_or(usize::MAX, |f| (f.0 - at) as usize), Vec::new()),
        };
        let n = max.min(p.buf.len()).min(len);
        p.read += n as u64;
        bump();
        Ok((p.buf.drain(..n).collect(), files))
    }
    /// Write with files for the one who reads the first byte.
    pub fn send(&self, data: &[u8], files: &mut Vec<FileRef>) -> Result<usize, i32> {
        let at = {
            let p = self.pipe.borrow();
            p.read + p.buf.len() as u64
        };
        let n = self.write(data)?;
        if !files.is_empty() && n > 0 {
            self.pipe.borrow_mut().files.push_back((at, n, core::mem::take(files)));
        }
        Ok(n)
    }
    pub fn write(&self, data: &[u8]) -> Result<usize, i32> {
        let mut p = self.pipe.borrow_mut();
        if p.readers == 0 {
            return Err(EPIPE);
        }
        let room = PIPE_CAP.saturating_sub(p.buf.len());
        // Small writes are atomic.
        if room == 0 || (data.len() <= 4096 && data.len() > room) {
            return Err(EAGAIN);
        }
        let n = room.min(data.len());
        p.buf.extend(&data[..n]);
        bump();
        Ok(n)
    }
    pub fn poll(&self) -> u32 {
        let p = self.pipe.borrow();
        if self.write {
            if p.readers == 0 {
                POLLOUT | POLLERR
            } else if p.buf.len() + 4096 <= PIPE_CAP {
                POLLOUT
            } else {
                0
            }
        } else {
            let mut e = 0;
            if !p.buf.is_empty() {
                e |= POLLIN;
            }
            if p.writers == 0 && p.had_writer {
                e |= POLLHUP;
            }
            e
        }
    }
}
impl Drop for End {
    fn drop(&mut self) {
        let mut p = self.pipe.borrow_mut();
        if self.write {
            p.writers -= 1;
        } else {
            p.readers -= 1;
            // Closing them may come back here.
            let files = core::mem::take(&mut p.files);
            drop(p);
            drop(files);
        }
        bump();
    }
}

/// Terminal or plain streams that connect a spawned process with the host, or
/// with a program in the guest that holds the master of a pseudo terminal.
pub struct Console {
    pub id: Cell<i32>,
    pub tty: bool,
    pub input: RefCell<VecDeque<u8>>,
    line: RefCell<Vec<u8>>,
    pub eof: Cell<bool>,
    pub termios: RefCell<[u8; 44]>,
    pub size: Cell<(u16, u16)>,
    pub pgrp: Cell<i32>,
    /// Number N of /dev/pts/N, and that file.
    pub number: Cell<i32>,
    pub node: RefCell<Option<InodeRef>>,
    /// Output for the master; without one it goes to the host.
    pub out: Option<RefCell<VecDeque<u8>>>,
    /// Open files of the terminal side, and if there ever was one.
    users: Cell<u32>,
    used: Cell<bool>,
    /// The master is closed.
    pub hung: Cell<bool>,
}

/// An open file of a console.
pub struct Slave(Rc<Console>);
impl Slave {
    pub fn new(c: &Rc<Console>) -> Slave {
        c.users.set(c.users.get() + 1);
        c.used.set(true);
        Slave(c.clone())
    }
    pub fn console(&self) -> &Rc<Console> {
        &self.0
    }
}
impl std::ops::Deref for Slave {
    type Target = Console;
    fn deref(&self) -> &Console {
        &self.0
    }
}
impl Drop for Slave {
    fn drop(&mut self) {
        self.users.set(self.users.get() - 1);
        bump();
    }
}

/// The side of a pseudo terminal that a terminal program holds.
pub struct Master(pub Rc<Console>);
static mut HUNG_UP: Vec<Rc<Console>> = Vec::new();
impl Drop for Master {
    fn drop(&mut self) {
        self.0.hung.set(true);
        // SAFETY: single threaded, and nobody keeps a reference.
        unsafe { (*core::ptr::addr_of_mut!(HUNG_UP)).push(self.0.clone()) };
        bump();
    }
}
/// Terminals whose master was closed since the last call.
pub fn hung_up() -> Vec<Rc<Console>> {
    // SAFETY: see above.
    unsafe { core::mem::take(&mut *core::ptr::addr_of_mut!(HUNG_UP)) }
}

const ICRNL: u32 = 0o400;
const OPOST: u32 = 1;
const ONLCR: u32 = 4;
const ISIG: u32 = 1;
const ICANON: u32 = 2;
const ECHO: u32 = 8;

impl Console {
    pub fn new(tty: bool, pseudo: bool) -> Console {
        let mut t = [0u8; 44];
        let flags = [ICRNL | 0o2000, OPOST | ONLCR, 0o2277, ISIG | ICANON | ECHO | 0o60 | 0o100000];
        for (i, f) in flags.iter().enumerate() {
            t[i * 4..i * 4 + 4].copy_from_slice(&u32::to_le_bytes(*f));
        }
        // VINTR VQUIT VERASE VKILL VEOF VTIME VMIN VSWTC VSTART VSTOP VSUSP
        t[17..28].copy_from_slice(&[3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26]);
        Console {
            id: Cell::new(0),
            tty,
            input: Default::default(),
            line: Default::default(),
            eof: Cell::new(false),
            termios: RefCell::new(t),
            size: Cell::new(if pseudo { (0, 0) } else { (24, 80) }),
            pgrp: Cell::new(0),
            number: Cell::new(-1),
            node: RefCell::new(None),
            out: pseudo.then(Default::default),
            users: Cell::new(0),
            used: Cell::new(false),
            hung: Cell::new(false),
        }
    }
    /// Key for a function such as VINTR; 0 means none.
    fn cc(&self, i: usize) -> u8 {
        self.termios.borrow()[17 + i]
    }

    /// Output for the master side.
    pub fn take_output(&self, max: usize) -> Result<Vec<u8>, i32> {
        let Some(o) = &self.out else { return Err(EIO) };
        let mut o = o.borrow_mut();
        if o.is_empty() {
            return Err(if self.used.get() && self.users.get() == 0 { EIO } else { EAGAIN });
        }
        bump();
        let n = max.min(o.len());
        Ok(o.drain(..n).collect())
    }
    pub fn poll_master(&self) -> u32 {
        let waiting = self.out.as_ref().is_some_and(|o| !o.borrow().is_empty());
        POLLOUT | if waiting { POLLIN } else { 0 } | if self.used.get() && self.users.get() == 0 { POLLHUP } else { 0 }
    }
    pub fn poll(&self) -> u32 {
        if self.hung.get() {
            return POLLIN | POLLOUT | POLLHUP;
        }
        let out = if self.full() { 0 } else { POLLOUT };
        out | if !self.input.borrow().is_empty() || self.eof.get() { POLLIN } else { 0 }
    }
    /// The master should read first.
    pub fn full(&self) -> bool {
        self.out.as_ref().is_some_and(|o| o.borrow().len() >= PIPE_CAP)
    }
    fn flag(&self, i: usize, bit: u32) -> bool {
        let t = self.termios.borrow();
        u32::from_le_bytes(t[i * 4..i * 4 + 4].try_into().unwrap()) & bit != 0
    }

    /// Bytes from the host. Returns a signal for the foreground group.
    pub fn feed(&self, data: &[u8]) -> Option<u32> {
        bump();
        if !self.tty {
            self.input.borrow_mut().extend(data);
            return None;
        }
        let mut sig = None;
        for &b in data {
            let b = if b == b'\r' && self.flag(0, ICRNL) { b'\n' } else { b };
            let echo = self.flag(3, ECHO);
            if self.flag(3, ISIG) && b != 0 && (b == self.cc(0) || b == self.cc(1)) {
                sig = Some(if b == self.cc(0) { SIGINT } else { SIGQUIT });
                self.line.borrow_mut().clear();
                if echo {
                    self.write(&[b'^', b ^ 64], 1);
                }
                continue;
            }
            if !self.flag(3, ICANON) {
                self.input.borrow_mut().push_back(b);
                if echo {
                    self.write(&[b], 1);
                }
                continue;
            }
            let mut l = self.line.borrow_mut();
            match b {
                8 | 127 => {
                    while l.pop().is_some_and(|c| c & 0xc0 == 0x80) {}
                    if echo {
                        self.write(b"\x08 \x08", 1);
                    }
                }
                b if b != 0 && b == self.cc(3) => l.clear(),
                b if b != 0 && b == self.cc(4) => {
                    if l.is_empty() {
                        self.eof.set(true);
                    }
                    self.input.borrow_mut().extend(l.drain(..));
                }
                _ => {
                    l.push(b);
                    if echo {
                        self.write(&[b], 1);
                    }
                    if b == b'\n' {
                        self.input.borrow_mut().extend(l.drain(..));
                    }
                }
            }
        }
        sig
    }

    pub fn read(&self, max: usize) -> Result<Vec<u8>, i32> {
        let mut i = self.input.borrow_mut();
        if i.is_empty() {
            if self.hung.get() {
                return Ok(Vec::new());
            }
            if self.eof.get() {
                if self.tty {
                    self.eof.set(false);
                }
                return Ok(Vec::new());
            }
            return Err(EAGAIN);
        }
        let mut n = max.min(i.len());
        if self.tty && self.flag(3, ICANON) {
            if let Some(p) = i.iter().take(n).position(|b| *b == b'\n') {
                n = p + 1;
            }
        }
        Ok(i.drain(..n).collect())
    }

    pub fn write(&self, data: &[u8], stream: u32) {
        if self.tty && self.flag(1, OPOST) && self.flag(1, ONLCR) && data.contains(&b'\n') {
            let mut v = Vec::with_capacity(data.len() + 16);
            for b in data {
                if *b == b'\n' {
                    v.push(b'\r');
                }
                v.push(*b);
            }
            self.emit(&v, stream);
        } else {
            self.emit(data, stream);
        }
    }
    fn emit(&self, data: &[u8], stream: u32) {
        match &self.out {
            Some(o) => {
                o.borrow_mut().extend(data);
                bump();
            }
            None => host().output(self.id.get(), stream, data),
        }
    }
}

pub struct EpollItem {
    pub file: Weak<File>,
    pub events: u32,
    pub data: u64,
    /// Events reported last, for edge-triggered items.
    pub last: u32,
    pub gen: u64,
}

pub enum FileKind {
    Inode(InodeRef),
    Pipe(End),
    /// FIFO opened for reading and writing.
    PipeBoth(End, End),
    Console(Slave, u32),
    Master(Master),
    Null,
    Zero,
    Full,
    Random,
    Sock(Rc<Sock>),
    Event(Cell<u64>, bool),
    Epoll(RefCell<BTreeMap<i32, EpollItem>>),
    /// Next expiry and interval in monotonic ns; realtime clocks are converted.
    Timer(Cell<u64>, Cell<u64>),
    /// Generated contents (procfs).
    Bytes(Vec<u8>, InodeRef),
    PidFd(i32),
    /// signalfd with its set of signals.
    Signals(Cell<u64>),
    /// Accepted but never ready (inotify).
    Idle,
    /// /dev/dri
    Card(crate::drm::Client),
    /// /dev/input
    Input(crate::input::Client),
}

pub struct File {
    pub kind: FileKind,
    pub flags: Cell<u32>,
    pub pos: Cell<u64>,
    pub path: Vec<u8>,
    /// Directory listing, taken at the first read so that it stays stable.
    pub dirents: RefCell<Option<Vec<(Vec<u8>, u64, u8)>>>,
    /// It may have locks.
    pub locked: Cell<bool>,
}
impl Drop for File {
    fn drop(&mut self) {
        if self.locked.get() {
            crate::lock::file_gone(self);
        }
    }
}
pub type FileRef = Rc<File>;

impl File {
    pub fn new(kind: FileKind, flags: u32, path: &[u8]) -> FileRef {
        Rc::new(File { kind, flags: Cell::new(flags), pos: Cell::new(0), path: path.to_vec(), dirents: RefCell::new(None), locked: Cell::new(false) })
    }
    pub fn nonblock(&self) -> bool {
        self.flags.get() & O_NONBLOCK != 0
    }
    pub fn readable(&self) -> bool {
        self.flags.get() & O_ACCMODE != O_WRONLY && self.flags.get() & O_PATH == 0
    }
    pub fn writable(&self) -> bool {
        self.flags.get() & O_ACCMODE != 0 && self.flags.get() & O_PATH == 0
    }
    pub fn inode(&self) -> Option<&InodeRef> {
        match &self.kind {
            FileKind::Inode(i) | FileKind::Bytes(_, i) => Some(i),
            FileKind::Card(c) => Some(&c.node),
            FileKind::Input(c) => Some(&c.node),
            _ => None,
        }
    }
}

#[derive(Default, Clone)]
pub struct FdTable {
    /// File and close-on-exec flag.
    pub fds: Vec<Option<(FileRef, bool)>>,
}
impl FdTable {
    pub fn get(&self, fd: i32) -> Result<FileRef, i32> {
        self.fds.get(fd as u32 as usize).and_then(|f| f.as_ref()).map(|f| f.0.clone()).ok_or(EBADF)
    }
    pub fn add(&mut self, f: FileRef, min: usize, cloexec: bool) -> Result<i32, i32> {
        let n = (min..).find(|i| self.fds.get(*i).is_none_or(|f| f.is_none())).unwrap();
        if n >= 65536 {
            return Err(EMFILE);
        }
        self.set(n, f, cloexec);
        Ok(n as i32)
    }
    pub fn set(&mut self, n: usize, f: FileRef, cloexec: bool) -> Option<(FileRef, bool)> {
        if self.fds.len() <= n {
            self.fds.resize(n + 1, None);
        }
        self.fds[n].replace((f, cloexec))
    }
}
