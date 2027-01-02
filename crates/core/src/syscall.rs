//! Linux system calls.

use crate::abi::*;
use crate::file::*;
use crate::frames::{pool, PAGE};
use crate::fs::{dir_path, Inode, InodeRef, Kind};
use crate::kernel::*;
use crate::lock;
use crate::mm::{Vma, PROT_WRITE, TASK_SIZE};
use crate::net::{pair, Addr, Sock, SockState, AF_INET, AF_NETLINK, AF_UNIX, SOCK_DGRAM, SOCK_STREAM};
use crate::prelink;
use crate::procfs::ProcNode;
use crate::signal::Action;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Result of a path lookup.
pub struct Found {
    pub dir: InodeRef,
    pub name: Vec<u8>,
    pub node: Option<InodeRef>,
    /// The path ended with a slash.
    pub slash: bool,
}
impl Found {
    pub fn node(&self) -> Res<InodeRef> {
        self.node.clone().ok_or(Stop::Err(ENOENT))
    }
}

const AT_FDCWD: i32 = -100;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_EMPTY_PATH: u64 = 0x1000;
// Limits for openat2
const RESOLVE_NO_XDEV: u32 = 1;
const RESOLVE_NO_MAGICLINKS: u32 = 2;
const RESOLVE_NO_SYMLINKS: u32 = 4;
const RESOLVE_BENEATH: u32 = 8;
const RESOLVE_IN_ROOT: u32 = 16;
const MAX_IO: usize = 1 << 20;

fn page_up(v: u64) -> u64 {
    v.wrapping_add(4095) & !4095
}

impl Kernel {
    // --- paths ---------------------------------------------------------------

    pub fn walk(&self, t: &Task, at: Option<InodeRef>, path: &[u8], follow: bool) -> Res<Found> {
        self.walk_limited(t, at, path, follow, 0)
    }

    /// `limits` are the RESOLVE flags of openat2.
    fn walk_limited(&self, t: &Task, at: Option<InodeRef>, path: &[u8], follow: bool, limits: u32) -> Res<Found> {
        if path.is_empty() {
            return Err(ENOENT.into());
        }
        if path.len() > 4096 {
            return Err(ENAMETOOLONG.into());
        }
        let mut root = t.fs.borrow().root.clone();
        let at = at.unwrap_or_else(|| t.fs.borrow().cwd.clone());
        let beneath = limits & RESOLVE_BENEATH != 0;
        if beneath && path[0] == b'/' {
            return Err(EXDEV.into());
        }
        if limits & RESOLVE_IN_ROOT != 0 {
            root = at.clone();
        }
        let start = at.clone();
        let mut dir = if path[0] == b'/' { root.clone() } else { at };
        let mut rest: Vec<Vec<u8>> = path.split(|b| *b == b'/').filter(|p| !p.is_empty()).rev().map(|p| p.to_vec()).collect();
        let slash = path.ends_with(b"/");
        let mut links = 0;
        loop {
            let Some(name) = rest.pop() else {
                return Ok(Found { dir: dir.clone(), name: Vec::new(), node: Some(dir), slash });
            };
            let last = rest.is_empty();
            if !dir.is_dir() {
                return Err(ENOTDIR.into());
            }
            let node = match &name[..] {
                b"." => Some(dir.clone()),
                b".." => {
                    if beneath && Rc::ptr_eq(&dir, &start) {
                        return Err(EXDEV.into());
                    }
                    if Rc::ptr_eq(&dir, &root) {
                        Some(dir.clone())
                    } else if let Kind::Proc(n) = &dir.kind {
                        // Rebuild the parent from the path.
                        let p = n.path();
                        let up = p.iter().rposition(|b| *b == b'/').map_or(&b""[..], |i| &p[..i]);
                        Some(self.walk(t, None, &[b"/", up].concat(), true)?.node()?)
                    } else {
                        Some(dir.parent.borrow().upgrade().unwrap_or_else(|| root.clone()))
                    }
                }
                n if n.len() > 255 => return Err(ENAMETOOLONG.into()),
                n => match &dir.kind {
                    Kind::Dir(d) => d.borrow().get(n).cloned(),
                    Kind::Proc(p) => self.proc_lookup(*p, n),
                    _ => None,
                },
            };
            let Some(node) = node else {
                if last {
                    return Ok(Found { dir, name, node: None, slash });
                }
                return Err(ENOENT.into());
            };
            let proc = |n: &InodeRef| matches!(n.kind, Kind::Proc(_));
            if limits & RESOLVE_NO_XDEV != 0 && proc(&node) != proc(&dir) {
                return Err(EXDEV.into());
            }
            let want = !last || follow || slash;
            if limits != 0 && want {
                let magic = matches!(node.kind, Kind::Proc(ProcNode::Fd(..)));
                let link = magic || node.mode.get() & S_IFMT == S_IFLNK;
                if link && limits & RESOLVE_NO_SYMLINKS != 0 || magic && limits & RESOLVE_NO_MAGICLINKS != 0 {
                    return Err(ELOOP.into());
                }
                if magic && limits & (RESOLVE_BENEATH | RESOLVE_IN_ROOT) != 0 {
                    return Err(EXDEV.into());
                }
            }
            let target = match &node.kind {
                Kind::Symlink(s) if want => Some(s.clone()),
                Kind::Proc(ProcNode::Fd(p, fd)) if want => {
                    let f = self.proc_fd(t, *p, *fd).ok_or(ENOENT)?;
                    match f.inode() {
                        Some(i) if !last => {
                            dir = i.clone();
                            continue;
                        }
                        Some(i) if f.flags.get() & O_PATH != 0 => return Ok(Found { dir, name, node: Some(i.clone()), slash }),
                        // openat and stat look through to the open file
                        _ => return Ok(Found { dir, name, node: Some(node.clone()), slash }),
                    }
                }
                Kind::Proc(n) if want && node.mode.get() & S_IFMT == S_IFLNK => Some(self.proc_readlink(t, *n).ok_or(ENOENT)?),
                _ => None,
            };
            if let Some(s) = target {
                links += 1;
                if links > 40 {
                    return Err(ELOOP.into());
                }
                if s.first() == Some(&b'/') {
                    if beneath {
                        return Err(EXDEV.into());
                    }
                    dir = root.clone();
                }
                rest.extend(s.split(|b| *b == b'/').filter(|p| !p.is_empty()).rev().map(|p| p.to_vec()));
                continue;
            }
            if last {
                if slash && !node.is_dir() {
                    return Err(ENOTDIR.into());
                }
                return Ok(Found { dir, name, node: Some(node), slash });
            }
            dir = node;
        }
    }

    fn dirfd(&self, t: &Task, fd: i32, path: &[u8]) -> Res<Option<InodeRef>> {
        if fd == AT_FDCWD || path.first() == Some(&b'/') {
            return Ok(None);
        }
        let f = t.files.borrow().get(fd)?;
        let i = f.inode().cloned().ok_or(ENOTDIR)?;
        Ok(Some(i))
    }

    fn at(&self, t: &Task, fd: u64, path: u64, follow: bool) -> Res<Found> {
        let p = t.mm.get().cstr(path)?;
        let d = self.dirfd(t, fd as i32, &p)?;
        self.walk(t, d, &p, follow)
    }

    /// Absolute path of a name for display purposes.
    pub fn abs_path(&self, t: &Task, path: &[u8]) -> Vec<u8> {
        match self.walk(t, None, path, true) {
            Ok(f) => found_path(&f),
            Err(_) => path.to_vec(),
        }
    }

    // --- dispatcher ------------------------------------------------------------

    pub fn syscall(&mut self, t: &mut Task) -> Res<i64> {
        let nr = t.cpu.x[17];
        let a: [u64; 6] = core::array::from_fn(|i| t.cpu.x[10 + i]);
        let r = self.dispatch(t, nr, a);
        if self.trace {
            let v = match &r {
                Ok(v) => format!("{v:#x}"),
                Err(Stop::Err(e)) => format!("-E{e}"),
                Err(Stop::Block) => "...".into(),
                Err(Stop::Jump) => "jump".into(),
            };
            let s = match nr {
                35 | 48 | 56 | 78 | 79 | 291 | 439 | 34 => String::from_utf8_lossy(&t.mm.get().cstr(a[1]).unwrap_or_default()).into_owned(),
                221 | 49 => String::from_utf8_lossy(&t.mm.get().cstr(a[0]).unwrap_or_default()).into_owned(),
                _ => String::new(),
            };
            eprintln!("[{}] {nr}({:x}, {:x}, {:x}, {:x}) {s} = {v}", t.tid, a[0], a[1], a[2], a[3]);
        }
        r
    }

    fn dispatch(&mut self, t: &mut Task, nr: u64, a: [u64; 6]) -> Res<i64> {
        let mmr = t.mm.clone();
        let mm = mmr.get();
        let fd = |n: u64| t.files.borrow().get(n as i32);
        match nr {
            // --- files
            5..=7 => Err(EOPNOTSUPP.into()),
            8..=10 => Err(ENODATA.into()),
            11..=13 => Ok(0),
            14..=16 => Err(ENODATA.into()),
            17 => {
                let mut p = dir_path(&t.fs.borrow().cwd.clone());
                p.push(0);
                if p.len() > a[1] as usize {
                    return Err(ERANGE.into());
                }
                mm.write(a[0], &p)?;
                Ok(p.len() as i64)
            }
            19 => self.new_fd(t, FileKind::Event(Cell::new(a[0]), a[1] & 1 != 0), a[1], b"anon_inode:[eventfd]"),
            20 => self.new_fd(t, FileKind::Epoll(Default::default()), a[0], b"anon_inode:[eventpoll]"),
            21 => self.epoll_ctl(t, a),
            22 | 441 => self.epoll_wait(t, a, nr == 441),
            23 => {
                let f = fd(a[0])?;
                Ok(t.files.borrow_mut().add(f, 0, false)? as i64)
            }
            24 => {
                let f = fd(a[0])?;
                if a[0] == a[1] {
                    return Err(EINVAL.into());
                }
                if a[1] >= 65536 {
                    return Err(EBADF.into());
                }
                let old = t.files.borrow_mut().set(a[1] as usize, f, a[2] as u32 & O_CLOEXEC != 0);
                if let Some((f, _)) = &old {
                    lock::closed(t.pid, f);
                }
                drop(old);
                Ok(a[1] as i64)
            }
            25 => self.fcntl(t, a),
            26 => self.new_fd(t, FileKind::Idle, a[0], b"anon_inode:inotify"),
            27 => Ok(1),
            28 => Ok(0),
            29 => self.ioctl(t, a),
            30 | 31 => Ok(0),
            32 => match lock::flock(&fd(a[0])?, a[1] as u32 & !4)? {
                true => Ok(0),
                false if a[1] & 4 != 0 => Err(EAGAIN.into()),
                false => Err(Stop::Block),
            },
            33 => {
                let r = self.at(t, a[0], a[1], false)?;
                if r.node.is_some() {
                    return Err(EEXIST.into());
                }
                let perm = a[2] as u32 & 0o7777 & !t.fs.borrow().umask;
                let n = match a[2] as u32 & S_IFMT {
                    S_IFIFO => Inode::new(S_IFIFO | perm, 0, Kind::Fifo(Default::default())),
                    S_IFCHR | S_IFBLK => Inode::new(a[2] as u32 & S_IFMT | perm, a[3], Kind::Dev),
                    S_IFSOCK => Inode::new(S_IFSOCK | perm, 0, Kind::Sock),
                    _ => Inode::file(perm),
                };
                r.dir.link(&r.name, &n)?;
                Ok(0)
            }
            34 => {
                let r = self.at(t, a[0], a[1], false)?;
                if r.node.is_some() {
                    return Err(EEXIST.into());
                }
                let n = Inode::dir(a[2] as u32 & !t.fs.borrow().umask);
                self.own(t, &n);
                r.dir.link(&r.name, &n)?;
                Ok(0)
            }
            35 => {
                let r = self.at(t, a[0], a[1], false)?;
                let n = r.node()?;
                if a[2] & 0x200 != 0 {
                    let Some(e) = n.entries() else { return Err(ENOTDIR.into()) };
                    if r.name.is_empty() || r.name == b"." {
                        return Err(EINVAL.into());
                    }
                    if !e.borrow().is_empty() {
                        return Err(ENOTEMPTY.into());
                    }
                } else if n.is_dir() {
                    return Err(EISDIR.into());
                }
                if r.dir.unlink(&r.name).is_none() {
                    return Err(EPERM.into());
                }
                n.nlink.set(n.nlink.get().saturating_sub(1));
                n.ctime.set(real_ns());
                Ok(0)
            }
            36 => {
                let target = mm.cstr(a[0])?;
                let r = self.at(t, a[1], a[2], false)?;
                if r.node.is_some() {
                    return Err(EEXIST.into());
                }
                let n = Inode::symlink(&target);
                self.own(t, &n);
                r.dir.link(&r.name, &n)?;
                Ok(0)
            }
            37 => {
                let p = mm.cstr(a[1])?;
                let n = if p.is_empty() && a[4] & AT_EMPTY_PATH != 0 {
                    fd(a[0])?.inode().cloned().ok_or(EINVAL)?
                } else {
                    self.at(t, a[0], a[1], a[4] & 0x400 != 0)?.node()?
                };
                // An O_TMPFILE file may be named through /proc/self/fd.
                let n = match &n.kind {
                    Kind::Proc(ProcNode::Fd(p, f)) => self.proc_fd(t, *p, *f).and_then(|f| f.inode().cloned()).ok_or(EXDEV)?,
                    _ => n,
                };
                if n.is_dir() {
                    return Err(EPERM.into());
                }
                let r = self.at(t, a[2], a[3], false)?;
                if r.node.is_some() {
                    return Err(EEXIST.into());
                }
                r.dir.link(&r.name, &n)?;
                n.nlink.set(n.nlink.get() + 1);
                Ok(0)
            }
            38 | 276 => self.rename(t, a, if nr == 276 { a[4] } else { 0 }),
            39 | 40 => Ok(0),
            43 | 44 => {
                let (n, path) = if nr == 43 {
                    let r = self.at(t, AT_FDCWD as u64, a[0], true)?;
                    (r.node()?, found_path(&r))
                } else {
                    let f = fd(a[0])?;
                    (f.inode().cloned().unwrap_or(self.root.clone()), f.path.clone())
                };
                let ty: u64 = match &n.kind {
                    Kind::Proc(_) => 0x9fa0,
                    _ if path == b"/sys" || path.starts_with(b"/sys/") => 0x6265_6572,
                    _ => 0xef53,
                };
                let s: [u64; 15] = [ty, 4096, 4 << 20, 3 << 20, 3 << 20, 1 << 20, 900_000, 0, 255, 4096, 0, 0, 0, 0, 0];
                let b: Vec<u8> = s.iter().flat_map(|v| v.to_le_bytes()).collect();
                mm.write(a[1], &b)?;
                Ok(0)
            }
            45 => {
                let n = self.at(t, AT_FDCWD as u64, a[0], true)?.node()?;
                n.truncate(a[1])?;
                Ok(0)
            }
            46 => {
                let f = fd(a[0])?;
                if !f.writable() || a[1] as i64 > 1 << 40 || (a[1] as i64) < 0 {
                    return Err(EINVAL.into());
                }
                f.inode().ok_or(EINVAL)?.truncate(a[1])?;
                Ok(0)
            }
            47 => {
                let f = fd(a[0])?;
                let n = f.inode().ok_or(ESPIPE)?;
                if a[1] & !1 != 0 {
                    return Err(EOPNOTSUPP.into());
                }
                if a[1] & 1 == 0 && a[2] + a[3] > n.size.get() {
                    n.truncate(a[2] + a[3])?;
                }
                Ok(0)
            }
            48 | 439 => {
                let p = mm.cstr(a[1])?;
                if p.is_empty() && nr == 439 && a[3] & AT_EMPTY_PATH != 0 {
                    fd(a[0])?;
                    return Ok(0);
                }
                let n = self.at(t, a[0], a[1], nr != 439 || a[3] & AT_SYMLINK_NOFOLLOW == 0)?.node()?;
                if a[2] & 1 != 0 && !n.is_dir() && n.mode.get() & 0o111 == 0 {
                    return Err(EACCES.into());
                }
                Ok(0)
            }
            49 | 51 => {
                let n = self.at(t, AT_FDCWD as u64, a[0], true)?.node()?;
                if !n.is_dir() {
                    return Err(ENOTDIR.into());
                }
                let mut f = t.fs.borrow_mut();
                if nr == 49 { f.cwd = n } else { f.root = n }
                Ok(0)
            }
            50 => {
                let n = fd(a[0])?.inode().cloned().ok_or(ENOTDIR)?;
                if !n.is_dir() {
                    return Err(ENOTDIR.into());
                }
                t.fs.borrow_mut().cwd = n;
                Ok(0)
            }
            52 | 53 | 452 => {
                let (n, m) = if nr == 52 {
                    (fd(a[0])?.inode().cloned(), a[1])
                } else if nr == 452 && a[3] & AT_EMPTY_PATH != 0 {
                    (fd(a[0])?.inode().cloned(), a[2])
                } else {
                    (Some(self.at(t, a[0], a[1], nr == 53 || a[3] & AT_SYMLINK_NOFOLLOW == 0)?.node()?), a[2])
                };
                if let Some(n) = n {
                    if n.mode.get() & S_IFMT == S_IFLNK {
                        return Err(EOPNOTSUPP.into());
                    }
                    n.mode.set(n.mode.get() & S_IFMT | m as u32 & 0o7777);
                    n.ctime.set(real_ns());
                }
                Ok(0)
            }
            54 | 55 => {
                let (n, u, g) = if nr == 55 {
                    (fd(a[0])?.inode().cloned(), a[1], a[2])
                } else {
                    let p = mm.cstr(a[1])?;
                    let n = if p.is_empty() && a[4] & AT_EMPTY_PATH != 0 {
                        fd(a[0])?.inode().cloned()
                    } else {
                        Some(self.at(t, a[0], a[1], a[4] & AT_SYMLINK_NOFOLLOW == 0)?.node()?)
                    };
                    (n, a[2], a[3])
                };
                if let Some(n) = n {
                    if u as u32 != !0 {
                        n.uid.set(u as u32);
                    }
                    if g as u32 != !0 {
                        n.gid.set(g as u32);
                    }
                    n.ctime.set(real_ns());
                }
                Ok(0)
            }
            56 => self.openat(t, a[0], a[1], a[2] as u32, a[3] as u32, 0),
            // openat2
            437 => {
                let mut how = [0u8; 24];
                if a[3] < 24 {
                    return Err(EINVAL.into());
                }
                t.mm.get().read(a[2], &mut how)?;
                // Newer fields must not be in use.
                for i in 24..a[3].min(4096) {
                    let mut b = [0];
                    t.mm.get().read(a[2] + i, &mut b)?;
                    if b != [0] {
                        return Err(E2BIG.into());
                    }
                }
                let v = |i: usize| u64::from_le_bytes(how[i..i + 8].try_into().unwrap());
                let (flags, mode, limits) = (v(0), v(8), v(16));
                let creates = flags as u32 & O_CREAT != 0 || flags as u32 & O_TMPFILE == O_TMPFILE;
                if flags >> 32 != 0 || mode & !0o7777 != 0 || mode != 0 && !creates || limits & !0x3f != 0 || limits & 0x18 == 0x18 {
                    return Err(EINVAL.into());
                }
                // Nothing is ever cached in the sense of this flag.
                if limits & 0x20 != 0 {
                    return Err(EAGAIN.into());
                }
                self.openat(t, a[0], a[1], flags as u32, mode as u32, limits as u32)
            }
            57 => {
                let f = t.files.borrow_mut().fds.get_mut(a[0] as u32 as usize).and_then(|f| f.take()).ok_or(EBADF)?;
                self.epoll_forget(t, a[0] as i32);
                lock::closed(t.pid, &f.0);
                drop(f);
                Ok(0)
            }
            436 => {
                let mut dropped = Vec::new();
                let mut fds = t.files.borrow_mut();
                let n = fds.fds.len();
                for i in (a[0] as u32 as usize).min(n)..(a[1] as u32 as usize).saturating_add(1).min(n) {
                    if a[2] & 4 != 0 {
                        if let Some(f) = &mut fds.fds[i] {
                            f.1 = true;
                        }
                    } else {
                        dropped.push(fds.fds[i].take());
                    }
                }
                drop(fds);
                for (f, _) in dropped.iter().flatten() {
                    lock::closed(t.pid, f);
                }
                Ok(0)
            }
            59 => {
                mm.prepare_write(a[0], 8)?;
                let p = PipeRef::default();
                let (r, w) = (End::new(&p, false), End::new(&p, true));
                let fl = a[1] as u32 & O_NONBLOCK;
                let name = format!("pipe:[{}]", Rc::as_ptr(&p) as usize as u32);
                let ce = a[1] as u32 & O_CLOEXEC != 0;
                let mut fds = t.files.borrow_mut();
                let x = fds.add(File::new(FileKind::Pipe(r), fl, name.as_bytes()), 0, ce)?;
                let y = fds.add(File::new(FileKind::Pipe(w), fl | O_WRONLY, name.as_bytes()), 0, ce)?;
                mm.w32(a[0], x as u32)?;
                mm.w32(a[0] + 4, y as u32)?;
                Ok(0)
            }
            61 => self.getdents(t, a),
            62 => {
                let f = fd(a[0])?;
                let size = match &f.kind {
                    FileKind::Inode(i) => i.size.get(),
                    FileKind::Bytes(b, _) => b.len() as u64,
                    FileKind::Null | FileKind::Zero | FileKind::Full | FileKind::Random => return Ok(0),
                    _ => return Err(ESPIPE.into()),
                } as i64;
                let o = a[1] as i64;
                let n = match a[2] {
                    0 => o,
                    1 => f.pos.get() as i64 + o,
                    2 => size + o,
                    3 if o < size => o,
                    4 if o < size => size,
                    3 | 4 => return Err(ENXIO.into()),
                    _ => return Err(EINVAL.into()),
                };
                if n < 0 {
                    return Err(EINVAL.into());
                }
                f.pos.set(n as u64);
                *f.dirents.borrow_mut() = None;
                Ok(n)
            }
            63 => self.read(t, &fd(a[0])?, &[(a[1], a[2] as usize)], None),
            64 => self.write(t, &fd(a[0])?, &[(a[1], a[2] as usize)], None),
            65 | 66 | 69 | 70 | 286 | 287 => {
                let iov = self.iovec(t, a[1], a[2])?;
                let off = (nr >= 69 && a[3] as i64 != -1).then_some(a[3]);
                let f = fd(a[0])?;
                if matches!(nr, 65 | 69 | 286) { self.read(t, &f, &iov, off) } else { self.write(t, &f, &iov, off) }
            }
            67 => self.read(t, &fd(a[0])?, &[(a[1], a[2] as usize)], Some(a[3])),
            68 => self.write(t, &fd(a[0])?, &[(a[1], a[2] as usize)], Some(a[3])),
            71 => {
                let (out, inp) = (fd(a[0])?, fd(a[1])?);
                let Some(i) = inp.inode().filter(|i| matches!(i.kind, Kind::File(_))) else { return Err(EINVAL.into()) };
                let off = if a[2] != 0 { mm.r64(a[2])? } else { inp.pos.get() };
                let mut b = vec![0; (a[3] as usize).min(65536)];
                let n = i.read_at(off, &mut b)?;
                if n == 0 {
                    return Ok(0);
                }
                let w = self.write_bytes(t, &out, &b[..n], None, true)?;
                if a[2] != 0 { mm.w64(a[2], off + w as u64)? } else { inp.pos.set(off + w as u64) }
                Ok(w as i64)
            }
            76 | 77 | 75 => Err(EINVAL.into()),
            285 => {
                let (inp, out) = (fd(a[0])?, fd(a[2])?);
                let (Some(i), Some(o)) = (inp.inode(), out.inode()) else { return Err(EINVAL.into()) };
                if !matches!((&i.kind, &o.kind), (Kind::File(_), Kind::File(_))) {
                    return Err(EINVAL.into());
                }
                let io = if a[1] != 0 { mm.r64(a[1])? } else { inp.pos.get() };
                let oo = if a[3] != 0 { mm.r64(a[3])? } else { out.pos.get() };
                let mut b = vec![0; (a[4] as usize).min(MAX_IO)];
                let n = i.read_at(io, &mut b)?;
                let n = write_inode(o, oo, &b[..n])? as u64;
                if a[1] != 0 { mm.w64(a[1], io + n)? } else { inp.pos.set(io + n) }
                if a[3] != 0 { mm.w64(a[3], oo + n)? } else { out.pos.set(oo + n) }
                Ok(n as i64)
            }
            72 => self.pselect(t, a),
            73 => self.ppoll(t, a),
            74 => {
                let set = mm.r64(a[1])?;
                if a[0] as i32 == -1 {
                    return self.new_fd(t, FileKind::Signals(Cell::new(set)), a[3], b"anon_inode:[signalfd]");
                }
                let f = t.files.borrow().get(a[0] as i32)?;
                let FileKind::Signals(s) = &f.kind else { return Err(EINVAL.into()) };
                s.set(set);
                bump();
                Ok(a[0] as i64)
            }
            78 => {
                let p = mm.cstr(a[1])?;
                let n = if p.is_empty() { fd(a[0])?.inode().cloned().ok_or(ENOENT)? } else { self.at(t, a[0], a[1], false)?.node()? };
                let s = match &n.kind {
                    Kind::Symlink(s) => s.clone(),
                    Kind::Proc(p) => self.proc_readlink(t, *p).ok_or(EINVAL)?,
                    _ => return Err(EINVAL.into()),
                };
                let n = s.len().min(a[3] as usize);
                mm.write(a[2], &s[..n])?;
                Ok(n as i64)
            }
            79 => {
                let p = mm.cstr(a[1])?;
                let s = self.stat_at(t, a[0], &p, a[3])?;
                mm.write(a[2], &s.pack())?;
                Ok(0)
            }
            80 => {
                let s = self.stat_file(&*fd(a[0])?);
                mm.write(a[1], &s.pack())?;
                Ok(0)
            }
            291 => {
                let p = if a[1] == 0 { Vec::new() } else { mm.cstr(a[1])? };
                let s = self.stat_at(t, a[0], &p, a[2] | if a[1] == 0 { AT_EMPTY_PATH } else { 0 })?;
                mm.write(a[4], &s.pack_x())?;
                Ok(0)
            }
            81..=84 | 267 | 213 | 223 => Ok(0),
            85 => self.new_fd(t, FileKind::Timer(Cell::new(0), Cell::new(0)), a[1], b"anon_inode:[timerfd]"),
            86 | 87 => {
                let f = fd(a[0])?;
                let FileKind::Timer(exp, int) = &f.kind else { return Err(EINVAL.into()) };
                let cur = (int.get(), if exp.get() == 0 { 0 } else { exp.get().saturating_sub(mono_ns()).max(1) });
                let out = if nr == 86 { a[3] } else { a[1] };
                if out != 0 {
                    self.put_ts(t, out, cur.0)?;
                    self.put_ts(t, out + 16, cur.1)?;
                }
                if nr == 86 {
                    let (i, v) = (self.get_ts(t, a[2])?, self.get_ts(t, a[2] + 16)?);
                    int.set(i);
                    exp.set(if v == 0 {
                        0
                    } else if a[1] & 1 != 0 {
                        // absolute: accept either clock
                        let (m, r) = (mono_ns(), real_ns());
                        if v > r / 2 { m + v.saturating_sub(r) } else { v }.max(1)
                    } else {
                        mono_ns() + v
                    });
                    bump();
                }
                Ok(0)
            }
            88 => {
                let n = if a[1] == 0 { fd(a[0])?.inode().cloned().ok_or(EINVAL)? } else {
                    let p = mm.cstr(a[1])?;
                    if p.is_empty() && a[3] & AT_EMPTY_PATH != 0 { fd(a[0])?.inode().cloned().ok_or(EINVAL)? } else { self.at(t, a[0], a[1], a[3] & AT_SYMLINK_NOFOLLOW == 0)?.node()? }
                };
                let now = real_ns();
                for (i, c) in [&n.atime, &n.mtime].into_iter().enumerate() {
                    if a[2] == 0 {
                        c.set(now);
                        continue;
                    }
                    let (s, ns) = (mm.r64(a[2] + i as u64 * 16)?, mm.r64(a[2] + i as u64 * 16 + 8)?);
                    match ns {
                        0x3fff_ffff => c.set(now),
                        0x3fff_fffe => {}
                        _ => c.set(s.wrapping_mul(1_000_000_000).wrapping_add(ns)),
                    }
                }
                n.ctime.set(now);
                Ok(0)
            }

            // --- processes
            90 => {
                let version = mm.r32(a[0])?;
                if !matches!(version, 0x1998_0330 | 0x2007_1026 | 0x2008_0522) {
                    // That is how programs ask for the version.
                    mm.w32(a[0], 0x2008_0522)?;
                    return if a[1] == 0 { Ok(0) } else { Err(EINVAL.into()) };
                }
                if a[1] != 0 {
                    mm.write(a[1], &[0xff; 24][..if version == 0x1998_0330 { 12 } else { 24 }])?;
                }
                Ok(0)
            }
            91 | 92 => Ok(0),
            93 => {
                let last = self.proc(t).threads == 1;
                t.state = State::Dead;
                if last {
                    self.kill_proc(t, (a[0] as i32 & 255) << 8);
                }
                Err(Stop::Jump)
            }
            94 => {
                self.kill_proc(t, (a[0] as i32 & 255) << 8);
                Err(Stop::Jump)
            }
            95 => self.waitid(t, a),
            260 => self.wait4(t, a),
            96 => {
                t.clear_tid = a[0];
                Ok(t.tid as i64)
            }
            97 => Ok(0),
            98 => self.futex(t, a),
            99 => Ok(0),
            100 => Err(ENOSYS.into()),
            101 => {
                let d = self.get_ts(t, a[0])?;
                if self.timed_out(t, Some(d))? { Ok(0) } else { Err(Stop::Block) }
            }
            115 => {
                let v = self.get_ts(t, a[2])?;
                if a[1] & 1 != 0 {
                    let now = if a[0] == 0 { real_ns() } else { mono_ns() };
                    if t.deadline.is_none() {
                        t.deadline = Some(mono_ns() + v.saturating_sub(now));
                    }
                }
                if self.timed_out(t, Some(v))? { Ok(0) } else { Err(Stop::Block) }
            }
            102 | 103 => {
                if a[0] != 0 {
                    return if nr == 103 { Ok(0) } else { Err(EINVAL.into()) };
                }
                let (exp, int) = self.proc(t).alarm;
                let out = if nr == 103 { a[2] } else { a[1] };
                let tv = |v: u64| [(v / 1_000_000_000).to_le_bytes(), (v % 1_000_000_000 / 1000).to_le_bytes()].concat();
                if out != 0 {
                    let left = if exp == 0 { 0 } else { exp.saturating_sub(mono_ns()).max(1000) };
                    mm.write(out, &[tv(int), tv(left)].concat())?;
                }
                if nr == 103 {
                    let mut us = |o: u64| -> Res<u64> { Ok(mm.r64(a[1] + o)? * 1_000_000_000 + mm.r64(a[1] + o + 8)? * 1000) };
                    let (i, v) = (us(0)?, us(16)?);
                    self.proc(t).alarm = (if v == 0 { 0 } else { mono_ns() + v }, i);
                }
                Ok(0)
            }
            107..=111 => Err(ENOSYS.into()),
            112 => Err(EPERM.into()),
            113 => {
                let v = match a[0] {
                    0 | 5 => real_ns(),
                    2 | 3 => self.proc(t).cpu_ns + 1,
                    _ => mono_ns(),
                };
                self.put_ts(t, a[1], v)?;
                Ok(0)
            }
            114 => {
                if a[1] != 0 {
                    self.put_ts(t, a[1], 1)?;
                }
                Ok(0)
            }
            169 => {
                let n = real_ns();
                if a[0] != 0 {
                    mm.w64(a[0], n / 1_000_000_000)?;
                    mm.w64(a[0] + 8, n % 1_000_000_000 / 1000)?;
                }
                Ok(0)
            }
            118 | 119 | 120 | 125 | 126 => Ok(0),
            121 => {
                mm.w32(a[1], 0)?;
                Ok(0)
            }
            122 => Ok(0),
            123 => {
                if a[1] < 8 {
                    return Err(EINVAL.into());
                }
                mm.w64(a[2], (1 << crate::smp::smp().count) - 1)?;
                Ok(8)
            }
            124 => {
                // `step` ends the turn.
                bump();
                Ok(0)
            }
            129 => {
                let (pid, sig) = (a[0] as i32, a[1] as u32);
                if sig > 64 {
                    return Err(EINVAL.into());
                }
                let info = (t.pid, 0, 0);
                match pid {
                    0 | i32::MIN..=-2 => {
                        let g = if pid == 0 { self.proc(t).pgid } else { -pid };
                        if !self.signal_group(g, sig, info) {
                            return Err(ESRCH.into());
                        }
                    }
                    -1 => {
                        let all: Vec<i32> = self.procs.keys().copied().filter(|p| *p != t.pid).collect();
                        for p in all {
                            self.signal_proc(p, sig, info);
                        }
                    }
                    _ => {
                        if !self.procs.contains_key(&pid) {
                            return Err(ESRCH.into());
                        }
                        self.signal_proc(pid, sig, info);
                    }
                }
                Ok(0)
            }
            130 | 131 => {
                let (tid, sig) = if nr == 130 { (a[0] as i32, a[1]) } else { (a[1] as i32, a[2]) };
                if sig > 64 {
                    return Err(EINVAL.into());
                }
                let bit = if sig == 0 { 0 } else { 1u64 << (sig - 1) };
                let pid = if tid == t.tid {
                    t.pending |= bit;
                    t.pid
                } else {
                    self.post(tid, bit).ok_or(ESRCH)?
                };
                if let Some(p) = self.procs.get_mut(&pid) {
                    p.info.insert(sig as u32, (t.pid, -6, 0));
                }
                bump();
                Ok(0)
            }
            132 => {
                let (sp, fl, sz) = t.altstack;
                if a[1] != 0 {
                    mm.w64(a[1], sp)?;
                    mm.w64(a[1] + 8, fl as u64)?;
                    mm.w64(a[1] + 16, sz)?;
                }
                if a[0] != 0 {
                    t.altstack = (mm.r64(a[0])?, mm.r32(a[0] + 8)? & 2, mm.r64(a[0] + 16)?);
                }
                Ok(0)
            }
            133 => {
                if t.saved_mask.is_none() {
                    let m = mm.r64(a[0])?;
                    t.saved_mask = Some(t.mask);
                    t.mask = m & !UNBLOCKABLE;
                }
                Err(Stop::Block)
            }
            134 => {
                let s = a[0] as usize;
                if s == 0 || s > 64 {
                    return Err(EINVAL.into());
                }
                let old = self.proc(t).actions[s];
                if a[1] != 0 {
                    if s as u32 == SIGKILL || s as u32 == SIGSTOP {
                        return Err(EINVAL.into());
                    }
                    let n = Action { handler: mm.r64(a[1])?, flags: mm.r64(a[1] + 8)?, mask: mm.r64(a[1] + 16)? & !UNBLOCKABLE };
                    self.proc(t).actions[s] = n;
                }
                if a[2] != 0 {
                    mm.w64(a[2], old.handler)?;
                    mm.w64(a[2] + 8, old.flags)?;
                    mm.w64(a[2] + 16, old.mask)?;
                }
                Ok(0)
            }
            135 => {
                let old = t.mask;
                if a[1] != 0 {
                    let m = mm.r64(a[1])?;
                    t.mask = match a[0] {
                        0 => old | m,
                        1 => old & !m,
                        2 => m,
                        _ => return Err(EINVAL.into()),
                    } & !UNBLOCKABLE;
                }
                if a[2] != 0 {
                    mm.w64(a[2], old)?;
                }
                Ok(0)
            }
            136 => {
                let p = self.proc(t).pending | t.pending;
                mm.w64(a[0], p)?;
                Ok(0)
            }
            137 => {
                let set = mm.r64(a[0])?;
                if let Some((sig, i)) = self.take_signal(t, set) {
                    if a[1] != 0 {
                        let mut b = [0u8; 128];
                        for (o, v) in [(0, sig as i32), (8, i.1), (16, i.0), (24, i.2)] {
                            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
                        }
                        mm.write(a[1], &b)?;
                    }
                    return Ok(sig as i64);
                }
                let d = if a[2] != 0 { Some(self.get_ts(t, a[2])?) } else { None };
                if self.timed_out(t, d)? { Err(EAGAIN.into()) } else { Err(Stop::Block) }
            }
            139 => self.sigreturn(t),
            140 => Ok(0),
            141 => Ok(20),
            143 => self.set_ids(t, true, [a[0], a[1], !0]),
            145 => self.set_ids(t, false, [a[0], a[1], !0]),
            144 | 146 => {
                let gid = nr == 144;
                let p = self.proc(t);
                let root = p.uid[1] == 0;
                self.set_ids(t, gid, if root { [a[0]; 3] } else { [!0, a[0], !0] })
            }
            147 => self.set_ids(t, false, [a[0], a[1], a[2]]),
            149 => self.set_ids(t, true, [a[0], a[1], a[2]]),
            148 | 150 => {
                let p = self.proc(t);
                let v = if nr == 148 { p.uid } else { p.gid };
                for i in 0..3 {
                    mm.w32(a[i], v[i])?;
                }
                Ok(0)
            }
            151 => Ok(self.proc(t).uid[1] as i64),
            152 => Ok(self.proc(t).gid[1] as i64),
            153 => {
                let (c, cc) = (self.proc(t).cpu_ns, self.proc(t).child_cpu_ns);
                if a[0] != 0 {
                    for (i, v) in [c, 0, cc, 0].iter().enumerate() {
                        mm.w64(a[0] + i as u64 * 8, v / 10_000_000)?;
                    }
                }
                Ok((mono_ns() / 10_000_000) as i64)
            }
            154 => {
                let pid = if a[0] == 0 { t.pid } else { a[0] as i32 };
                let pg = if a[1] == 0 { pid } else { a[1] as i32 };
                self.procs.get_mut(&pid).ok_or(ESRCH)?.pgid = pg;
                Ok(0)
            }
            155 | 156 => {
                let pid = if a[0] == 0 { t.pid } else { a[0] as i32 };
                let p = self.procs.get(&pid).ok_or(ESRCH)?;
                Ok(if nr == 155 { p.pgid } else { p.sid } as i64)
            }
            157 => {
                let pid = t.pid;
                let p = self.proc(t);
                if p.pgid == pid && p.sid == pid {
                    return Err(EPERM.into());
                }
                p.pgid = pid;
                p.sid = pid;
                p.console = None;
                Ok(pid as i64)
            }
            158 => {
                let g = self.proc(t).groups.clone();
                if a[0] != 0 {
                    if (a[0] as usize) < g.len() {
                        return Err(EINVAL.into());
                    }
                    for (i, v) in g.iter().enumerate() {
                        mm.w32(a[1] + i as u64 * 4, *v)?;
                    }
                }
                Ok(g.len() as i64)
            }
            159 => {
                if a[0] > 65536 {
                    return Err(EINVAL.into());
                }
                let g = (0..a[0]).map(|i| mm.r32(a[1] + i * 4)).collect::<Result<Vec<_>, _>>()?;
                self.proc(t).groups = g;
                Ok(0)
            }
            160 => {
                let mut b = [0u8; 390];
                let host = self.hostname.clone();
                for (i, s) in [&b"Linux"[..], &host, b"6.17.0-wasmos", b"#1 SMP wasmos", b"riscv64", b"(none)"].iter().enumerate() {
                    let n = s.len().min(64);
                    b[i * 65..i * 65 + n].copy_from_slice(&s[..n]);
                }
                mm.write(a[0], &b)?;
                Ok(0)
            }
            161 => {
                self.hostname = mm.bytes(a[0], (a[1] as usize).min(64))?;
                Ok(0)
            }
            162 => Ok(0),
            163 | 164 | 261 => {
                let (res, out) = match nr {
                    163 => (a[0], a[1]),
                    164 => (a[0], 0),
                    _ => (a[1], a[3]),
                };
                if out != 0 {
                    let (s, h) = match res {
                        3 => (8 << 20, !0),
                        4 => (0, !0),
                        6 => (4096, 4096),
                        7 => (1024, 65536),
                        _ => (!0, !0),
                    };
                    mm.w64(out, s)?;
                    mm.w64(out + 8, h)?;
                }
                Ok(0)
            }
            165 => {
                let p = self.proc(t);
                let v = if a[0] as i32 == -1 { p.child_cpu_ns } else { p.cpu_ns };
                let rss = mm.rss_pages() as u64 * 4;
                mm.write(a[1], &rusage(v, rss))?;
                Ok(0)
            }
            166 => {
                let mut f = t.fs.borrow_mut();
                let o = f.umask;
                f.umask = a[0] as u32 & 0o777;
                Ok(o as i64)
            }
            167 => match a[0] {
                15 => {
                    let n = mm.cstr(a[1])?;
                    t.name = [0; 16];
                    let l = n.len().min(15);
                    t.name[..l].copy_from_slice(&n[..l]);
                    Ok(0)
                }
                16 => {
                    mm.write(a[1], &t.name)?;
                    Ok(0)
                }
                3 => Ok(1),
                // capability bounding set: everything is there
                23 => if a[1] <= 40 { Ok(1) } else { Err(EINVAL.into()) },
                1 | 4 | 8 | 24 | 36 | 38 | 47 | 0x59616d61 => Ok(0),
                2 | 37 => {
                    mm.w32(a[1], 0)?;
                    Ok(0)
                }
                // PR_GET_AUXV
                0x4155_5856 => {
                    let v = self.proc(t).auxv.clone();
                    let n = v.len().min(a[2] as usize);
                    mm.write(a[1], &v[..n])?;
                    Ok(v.len() as i64)
                }
                7 | 21 | 27 | 39 => Ok(0),
                _ => Err(EINVAL.into()),
            },
            168 => {
                for p in [a[0], a[1]] {
                    if p != 0 {
                        mm.w32(p, 0)?;
                    }
                }
                Ok(0)
            }
            172 => Ok(t.pid as i64),
            173 => Ok(self.proc(t).ppid as i64),
            174 => Ok(self.proc(t).uid[0] as i64),
            175 => Ok(self.proc(t).uid[1] as i64),
            176 => Ok(self.proc(t).gid[0] as i64),
            177 => Ok(self.proc(t).gid[1] as i64),
            178 => Ok(t.tid as i64),
            179 => {
                let mut b = [0u8; 112];
                let total = (pool().limit.min(1 << 20) * PAGE) as u64;
                let free = total.saturating_sub(((pool().used() + pool().extra) * PAGE) as u64);
                for (o, v) in [(0, (mono_ns() - self.boot_ns) / 1_000_000_000), (32, total), (40, free)] {
                    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
                }
                b[80..82].copy_from_slice(&(self.procs.len() as u16).to_le_bytes());
                b[104..108].copy_from_slice(&1u32.to_le_bytes());
                mm.write(a[0], &b)?;
                Ok(0)
            }

            // --- sockets
            198 => {
                let ty = a[1] as u32 & 0xf;
                match (a[0] as u32, ty) {
                    (AF_UNIX, 1 | 2 | 5) | (AF_INET, 1 | 2) => {}
                    // Only news about devices
                    (AF_NETLINK, 2 | 3) if a[2] == 15 => {
                        return self.new_fd(t, FileKind::Sock(Sock::new(AF_NETLINK, SOCK_DGRAM)), a[1], b"socket:[4]");
                    }
                    (AF_INET, _) => return Err(EPROTONOSUPPORT.into()),
                    _ => return Err(EAFNOSUPPORT.into()),
                }
                let s = Sock::new(a[0] as u32, if ty == 5 { SOCK_STREAM } else { ty });
                self.new_fd(t, FileKind::Sock(s), a[1], b"socket:[1]")
            }
            199 => {
                if a[0] as u32 != AF_UNIX {
                    return Err(EAFNOSUPPORT.into());
                }
                mm.prepare_write(a[3], 8)?;
                let (x, y) = pair();
                let fds = [x, y].map(|(r, w)| {
                    let s = Sock::new(AF_UNIX, SOCK_STREAM);
                    *s.state.borrow_mut() = SockState::Stream(Some(r), Some(w));
                    s.peer_cred.set(self.cred(t));
                    self.new_fd(t, FileKind::Sock(s), a[1], b"socket:[2]")
                });
                for (i, f) in fds.into_iter().enumerate() {
                    mm.w32(a[3] + i as u64 * 4, f? as u32)?;
                }
                Ok(0)
            }
            200 => {
                let s = sock(&fd(a[0])?)?;
                let ad = self.read_addr(t, a[1], a[2])?;
                self.sock_bind(t, &s, ad)
            }
            201 => {
                let s = sock(&fd(a[0])?)?;
                self.sock_listen(t, &s)
            }
            202 | 242 => {
                let f = fd(a[0])?;
                let s = sock(&f)?;
                match self.sock_accept(&s) {
                    Ok(n) => {
                        let peer = n.peer.borrow().clone();
                        self.write_addr(t, &peer, s.domain, a[1], a[2])?;
                        self.new_fd(t, FileKind::Sock(n), if nr == 242 { a[3] } else { 0 }, b"socket:[3]")
                    }
                    Err(EAGAIN) if !f.nonblock() => Err(Stop::Block),
                    Err(e) => Err(e.into()),
                }
            }
            203 => {
                let f = fd(a[0])?;
                let s = sock(&f)?;
                let ad = self.read_addr(t, a[1], a[2])?;
                self.sock_connect(t, &s, ad, f.nonblock())
            }
            204 | 205 => {
                let s = sock(&fd(a[0])?)?;
                let ad = if nr == 204 { s.local.borrow().clone() } else { s.peer.borrow().clone() };
                if nr == 205 && matches!(&*s.state.borrow(), SockState::New | SockState::Listen(_)) {
                    return Err(ENOTCONN.into());
                }
                self.write_addr(t, &ad, s.domain, a[1], a[2])?;
                Ok(0)
            }
            206 => {
                let f = fd(a[0])?;
                sock(&f)?;
                let to = if a[4] != 0 { Some(self.read_addr(t, a[4], a[5])?) } else { None };
                let d = mm.bytes(a[1], (a[2] as usize).min(MAX_IO))?;
                self.send(t, &f, &d, to, a[3], Vec::new())
            }
            207 => {
                let f = fd(a[0])?;
                let (d, from, _) = self.recv(t, &f, a[2] as usize, a[3])?;
                mm.write(a[1], &d)?;
                let dom = sock(&f)?.domain;
                self.write_addr(t, &from, dom, a[4], a[5])?;
                Ok(d.len() as i64)
            }
            208 => sock(&fd(a[0])?).map(|_| 0),
            209 => {
                let s = sock(&fd(a[0])?)?;
                let v = match (a[1], a[2]) {
                    (1, 3) => s.ty,
                    (1, 4) => {
                        let st = s.state.borrow();
                        if let SockState::Host(_, c) = &*st {
                            if c.borrow().state == 2 && s.err.get() == 0 { ECONNREFUSED as u32 } else { s.err.take() as u32 }
                        } else {
                            s.err.take() as u32
                        }
                    }
                    (1, 7 | 8) => 212992,
                    (1, 39) => s.domain,
                    (1, 30) => matches!(&*s.state.borrow(), SockState::Listen(_)) as u32,
                    (1, 17) => {
                        let (pid, uid, gid) = s.peer_cred.get();
                        let b: Vec<u8> = [pid as u32, uid, gid].iter().flat_map(|v| v.to_le_bytes()).collect();
                        let n = (mm.r32(a[4])? as usize).min(12);
                        mm.write(a[3], &b[..n])?;
                        mm.w32(a[4], n as u32)?;
                        return Ok(0);
                    }
                    // A file for the other process
                    (1, 77) => match s.peer_cred.get().0 {
                        0 => return Err(ENODATA.into()),
                        pid => self.new_fd(t, FileKind::PidFd(pid), O_CLOEXEC as u64, b"anon_inode:[pidfd]")? as u32,
                    },
                    // Security label, groups, and what is newer
                    (1, 31 | 59 | 78..) => return Err(ENOPROTOOPT.into()),
                    _ => 0,
                };
                let n = (mm.r32(a[4])? as usize).min(4);
                mm.write(a[3], &v.to_le_bytes()[..n])?;
                mm.w32(a[4], n as u32)?;
                Ok(0)
            }
            210 => {
                sock(&fd(a[0])?)?.shutdown(a[1] as u32)?;
                Ok(0)
            }
            211 => self.sendmsg(t, a[0], a[1], a[2]),
            212 => self.recvmsg(t, a[0], a[1], a[2]),
            269 | 243 => {
                // One message per call; callers loop.
                let n = if nr == 269 { self.sendmsg(t, a[0], a[1], a[3])? } else { self.recvmsg(t, a[0], a[1], a[3])? };
                mm.w32(a[1] + 56, n as u32)?;
                Ok(1)
            }

            // --- memory
            214 => {
                let (start, cur) = (mm.brk_start, mm.brk);
                if a[0] < start || a[0] > start + (1 << 34) {
                    return Ok(cur as i64);
                }
                let (o, n) = (page_up(cur), page_up(a[0]));
                if n > o {
                    if !mm.is_free(o, n) {
                        return Ok(cur as i64);
                    }
                    mm.map(o, n - o, Vma { end: 0, prot: 3, shared: false, file: None, name: "[heap]" });
                } else if n < o {
                    mm.unmap(n, o);
                }
                mm.brk = a[0];
                Ok(a[0] as i64)
            }
            215 => {
                if a[0] & 4095 != 0 || a[1] == 0 || a[0] >= TASK_SIZE || a[1] > TASK_SIZE {
                    return Err(EINVAL.into());
                }
                mm.unmap(a[0], a[0] + page_up(a[1]));
                Ok(0)
            }
            216 => self.mremap(t, a),
            222 => self.mmap(t, a),
            226 => {
                if a[0] & 4095 != 0 {
                    return Err(EINVAL.into());
                }
                let len = page_up(a[1]);
                if len == 0 || mm.protect(a[0], a[0] + len, a[2] as u32 & 7) { Ok(0) } else { Err(ENOMEM.into()) }
            }
            233 => {
                // MADV_DONTNEED on private memory; the rest is advice
                if a[2] == 4 {
                    mm.discard(a[0], a[0] + page_up(a[1]));
                }
                Ok(0)
            }
            227..=231 | 284 => Ok(0),
            232 => {
                mm.write(a[2], &vec![1; page_up(a[1]) as usize / PAGE])?;
                Ok(0)
            }
            279 => {
                let n = Inode::file(0o777);
                let name = [&b"/memfd:"[..], &mm.cstr(a[0])?].concat();
                let f = File::new(FileKind::Inode(n), O_RDWR, &name);
                Ok(t.files.borrow_mut().add(f, 0, a[1] & 1 != 0)? as i64)
            }

            // --- process creation
            220 => self.clone_task(t, a[0] & !255, a[0] as u32 & 255, a[1], a[2], a[3], a[4], 0),
            435 => {
                let f: [u64; 8] = {
                    let mut f = [0; 8];
                    for (i, v) in f.iter_mut().enumerate() {
                        *v = mm.r64(a[0] + i as u64 * 8)?;
                    }
                    f
                };
                let sp = if f[5] != 0 { f[5] + f[6] } else { 0 };
                self.clone_task(t, f[0], f[4] as u32, sp, f[3], f[7], f[2], f[1])
            }
            221 | 281 => {
                let (p, av, ev) = if nr == 221 { (a[0], a[1], a[2]) } else { (a[1], a[2], a[3]) };
                let path = mm.cstr(p)?;
                let mut lists = [Vec::new(), Vec::new()];
                for (l, mut at) in lists.iter_mut().zip([av, ev]) {
                    while at != 0 {
                        let s = mm.r64(at)?;
                        if s == 0 {
                            break;
                        }
                        l.push(mm.cstr(s)?);
                        at += 8;
                    }
                }
                let [mut argv, env] = lists;
                if argv.is_empty() {
                    argv.push(Vec::new());
                }
                let mut path = path;
                let mut node = None;
                if nr == 281 {
                    let d = self.dirfd(t, a[0] as i32, &path)?;
                    if path.is_empty() {
                        node = d;
                    } else if let Some(d) = d {
                        path = [&dir_path(&d)[..], b"/", &path].concat();
                    }
                }
                self.execve(t, path, argv, env, node)
            }
            258 => self.hwprobe(t, a),
            259 => Ok(0),
            277 => Err(EINVAL.into()),
            278 => {
                let mut b = vec![0; (a[1] as usize).min(MAX_IO)];
                host().random(&mut b);
                mm.write(a[0], &b)?;
                Ok(b.len() as i64)
            }
            283 => Ok(0),
            293 => Err(ENOSYS.into()),
            434 => {
                if !self.procs.contains_key(&(a[0] as i32)) {
                    return Err(ESRCH.into());
                }
                self.new_fd(t, FileKind::PidFd(a[0] as i32), a[1] | O_CLOEXEC as u64, b"anon_inode:[pidfd]")
            }
            424 => {
                let f = fd(a[0])?;
                let FileKind::PidFd(p) = f.kind else { return Err(EBADF.into()) };
                if !self.procs.contains_key(&p) {
                    return Err(ESRCH.into());
                }
                self.signal_proc(p, a[1] as u32, (t.pid, 0, 0));
                Ok(0)
            }
            116 | 117 => Err(EPERM.into()),
            _ => {
                if self.trace {
                    eprintln!("[{}] unknown system call {nr}", t.tid);
                }
                Err(ENOSYS.into())
            }
        }
    }

    // --- helpers -----------------------------------------------------------------

    fn own(&mut self, t: &Task, n: &InodeRef) {
        let p = self.proc(t);
        n.uid.set(p.uid[1]);
        n.gid.set(p.gid[1]);
    }

    fn new_fd(&mut self, t: &Task, kind: FileKind, flags: u64, path: &[u8]) -> Res<i64> {
        let fl = flags as u32;
        let f = File::new(kind, O_RDWR | fl & O_NONBLOCK, path);
        Ok(t.files.borrow_mut().add(f, 0, fl & O_CLOEXEC != 0)? as i64)
    }

    fn get_ts(&self, t: &Task, a: u64) -> Res<u64> {
        let mm = t.mm.get();
        let (s, n) = (mm.r64(a)?, mm.r64(a + 8)?);
        if s as i64 > i64::MAX / 2_000_000_000 {
            return Ok(1 << 62);
        }
        if (s as i64) < 0 || n >= 1_000_000_000 {
            return Err(EINVAL.into());
        }
        Ok(s * 1_000_000_000 + n)
    }
    fn put_ts(&self, t: &Task, a: u64, v: u64) -> Res<()> {
        t.mm.get().w64(a, v / 1_000_000_000)?;
        t.mm.get().w64(a + 8, v % 1_000_000_000)?;
        Ok(())
    }

    /// Start or check the timeout of a blocking call.
    fn timed_out(&self, t: &mut Task, timeout: Option<u64>) -> Res<bool> {
        let Some(d) = timeout else { return Ok(false) };
        if d == 0 {
            return Ok(true);
        }
        let now = mono_ns();
        let end = *t.deadline.get_or_insert(now.saturating_add(d));
        Ok(now >= end)
    }

    fn set_ids(&mut self, t: &Task, gid: bool, v: [u64; 3]) -> Res<i64> {
        let p = self.proc(t);
        let root = p.uid[1] == 0;
        let cur = if gid { p.gid } else { p.uid };
        let mut n = cur;
        for i in 0..3 {
            let x = v[i] as u32;
            if x != !0 {
                if !root && !cur.contains(&x) {
                    return Err(EPERM.into());
                }
                n[i] = x;
            }
        }
        if gid { p.gid = n } else { p.uid = n }
        Ok(0)
    }

    fn iovec(&self, t: &Task, a: u64, n: u64) -> Res<Vec<(u64, usize)>> {
        if n > 1024 {
            return Err(EINVAL.into());
        }
        let mm = t.mm.get();
        (0..n).map(|i| Ok((mm.r64(a + i * 16)?, mm.r64(a + i * 16 + 8)? as usize))).collect()
    }

    // --- open, read, write -----------------------------------------------------------

    fn openat(&mut self, t: &mut Task, dfd: u64, path: u64, flags: u32, mode: u32, limits: u32) -> Res<i64> {
        let p = t.mm.get().cstr(path)?;
        // With limits, it matters where an absolute path starts.
        let d = self.dirfd(t, dfd as i32, if limits != 0 { b"." } else { &p })?;
        let cloexec = flags & O_CLOEXEC != 0;
        let fl = flags & !(O_CLOEXEC | O_CREAT | O_EXCL | O_TRUNC);
        if flags & O_TMPFILE == O_TMPFILE {
            self.walk_limited(t, d, &p, true, limits)?.node()?;
            let n = Inode::file(mode & !t.fs.borrow().umask);
            n.nlink.set(0);
            let f = File::new(FileKind::Inode(n), fl & !O_DIRECTORY, b"/tmp/#deleted");
            return Ok(t.files.borrow_mut().add(f, 0, cloexec)? as i64);
        }
        let follow = flags & O_NOFOLLOW == 0 && flags & (O_CREAT | O_EXCL) != O_CREAT | O_EXCL;
        let mut r = self.walk_limited(t, d.clone(), &p, follow, limits)?;
        if r.node.is_none() {
            if flags & O_CREAT == 0 {
                return Err(ENOENT.into());
            }
            if r.slash {
                return Err(EISDIR.into());
            }
            let n = Inode::file(mode & !t.fs.borrow().umask);
            self.own(t, &n);
            r.dir.link(&r.name, &n)?;
            r.node = Some(n);
        } else if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
            return Err(EEXIST.into());
        }
        let n = r.node()?;
        let wr = flags & O_ACCMODE != 0;
        if n.is_dir() {
            if wr || flags & O_CREAT != 0 {
                return Err(EISDIR.into());
            }
        } else if flags & O_DIRECTORY != 0 {
            return Err(ENOTDIR.into());
        }
        let name = found_path(&r);
        let add = |f: FileRef| Ok(t.files.borrow_mut().add(f, 0, cloexec)? as i64);
        if flags & O_PATH != 0 {
            return add(File::new(FileKind::Inode(n), fl, &name));
        }
        let kind = match &n.kind {
            Kind::Symlink(_) => return Err(ELOOP.into()),
            Kind::Sock => return Err(ENXIO.into()),
            Kind::Proc(ProcNode::Fd(p, fd)) => {
                let f = self.proc_fd(t, *p, *fd).ok_or(ENOENT)?;
                let Some(i) = f.inode().filter(|i| !matches!(i.kind, Kind::Proc(_))) else { return add(f) };
                if flags & O_TRUNC != 0 {
                    i.truncate(0)?;
                }
                return add(File::new(FileKind::Inode(i.clone()), fl, &f.path));
            }
            Kind::Proc(ProcNode::File(name, pid)) => return add(self.proc_open(t, &n, name, *pid, fl)?),
            Kind::Dev => match n.rdev {
                0x103 => FileKind::Null,
                0x105 => FileKind::Zero,
                0x107 => FileKind::Full,
                0x108 | 0x109 => FileKind::Random,
                0x500 | 0x501 => match &self.proc(t).console {
                    Some(c) if c.tty => FileKind::Console(Slave::new(c), 1),
                    _ => return Err(ENXIO.into()),
                },
                0x502 => {
                    let c = Rc::new(Console::new(true, true));
                    self.add_terminal(&c);
                    FileKind::Master(Master(c))
                }
                0x8800..=0x88ff => {
                    let c = self.terminals.get(&(n.rdev as i32 & 255)).and_then(|c| c.upgrade()).filter(|c| !c.hung.get()).ok_or(EIO)?;
                    if flags & O_NOCTTY == 0 {
                        self.control(t, &c);
                    }
                    FileKind::Console(Slave::new(&c), 1)
                }
                _ => self.open_device(t, &n)?,
            },
            Kind::Fifo(p) => {
                let acc = flags & O_ACCMODE;
                if acc == O_RDWR {
                    FileKind::PipeBoth(End::new(p, false), End::new(p, true))
                } else {
                    // Blocking opens do not wait for the other side.
                    if acc == O_WRONLY && flags & O_NONBLOCK != 0 && p.borrow().readers == 0 {
                        return Err(ENXIO.into());
                    }
                    FileKind::Pipe(End::new(p, acc == O_WRONLY))
                }
            }
            _ => {
                if flags & O_TRUNC != 0 && wr {
                    n.truncate(0)?;
                }
                FileKind::Inode(n.clone())
            }
        };
        add(File::new(kind, fl, &name))
    }

    /// Take input from a file that is not a plain file.
    fn read_stream(&mut self, t: &mut Task, f: &FileRef, max: usize) -> Result<Vec<u8>, i32> {
        match &f.kind {
            FileKind::Pipe(p) | FileKind::PipeBoth(p, _) => p.read(max),
            FileKind::Console(c, _) => c.read(max),
            FileKind::Master(m) => m.0.take_output(max),
            FileKind::Null => Ok(Vec::new()),
            FileKind::Zero | FileKind::Full => Ok(vec![0; max]),
            FileKind::Random => {
                let mut b = vec![0; max];
                host().random(&mut b);
                Ok(b)
            }
            FileKind::Sock(s) => s.recv(max, false).map(|r| r.0),
            FileKind::Event(v, sem) => {
                if max < 8 {
                    return Err(EINVAL);
                }
                let c = v.get();
                if c == 0 {
                    return Err(EAGAIN);
                }
                let r = if *sem { 1 } else { c };
                v.set(c - r);
                bump();
                Ok(r.to_le_bytes().to_vec())
            }
            FileKind::Timer(e, i) => {
                let now = mono_ns();
                if e.get() == 0 || e.get() > now {
                    return Err(EAGAIN);
                }
                let mut n = 1;
                if i.get() == 0 {
                    e.set(0);
                } else {
                    n += (now - e.get()) / i.get();
                    e.set(e.get() + n * i.get());
                }
                Ok(n.to_le_bytes().to_vec())
            }
            FileKind::Signals(set) => {
                let mut out = Vec::new();
                while out.len() + 128 <= max {
                    let Some((sig, i)) = self.take_signal(t, set.get()) else { break };
                    let mut b = [0u8; 128];
                    for (o, v) in [(0, sig as i32), (8, i.1), (12, i.0), (40, i.2)] {
                        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
                    }
                    out.extend(b);
                }
                match (out.is_empty(), max < 128) {
                    (_, true) => Err(EINVAL),
                    (true, _) => Err(EAGAIN),
                    _ => Ok(out),
                }
            }
            FileKind::Idle => Err(EAGAIN),
            FileKind::Card(c) => c.read(max),
            FileKind::Input(c) => c.read(max),
            _ => Err(EINVAL),
        }
    }

    fn read(&mut self, t: &mut Task, f: &FileRef, iov: &[(u64, usize)], off: Option<u64>) -> Res<i64> {
        if !f.readable() {
            return Err(EBADF.into());
        }
        let mm = t.mm.clone();
        let mm = mm.get();
        let mut total = 0usize;
        match &f.kind {
            FileKind::Inode(i) => {
                if i.is_dir() {
                    return Err(EISDIR.into());
                }
                let mut pos = off.unwrap_or(f.pos.get());
                'out: for &(va, len) in iov {
                    let (mut va, mut left) = (va, len);
                    while left > 0 && pos < i.size.get() {
                        let o = pos as usize % PAGE;
                        let n = left.min(PAGE - o).min((i.size.get() - pos) as usize);
                        let r = i.page_for_read((pos / PAGE as u64) as usize).map_err(Stop::from).and_then(|p| {
                            mm.write(va, &pool().slice(p)[o..o + n]).map_err(Stop::from)
                        });
                        if let Err(e) = r {
                            if total > 0 {
                                break 'out;
                            }
                            return Err(e);
                        }
                        va += n as u64;
                        pos += n as u64;
                        left -= n;
                        total += n;
                    }
                }
                if off.is_none() {
                    f.pos.set(pos);
                }
            }
            FileKind::Bytes(b, _) => {
                let mut pos = off.unwrap_or(f.pos.get()) as usize;
                for &(va, len) in iov {
                    let s = &b[pos.min(b.len())..];
                    let n = len.min(s.len());
                    mm.write(va, &s[..n])?;
                    pos += n;
                    total += n;
                }
                if off.is_none() {
                    f.pos.set(pos as u64);
                }
            }
            _ => {
                if off.is_some() && !matches!(f.kind, FileKind::Zero | FileKind::Null) {
                    return Err(ESPIPE.into());
                }
                let want = iov.iter().map(|v| v.1).sum::<usize>().min(MAX_IO);
                if want == 0 {
                    return Ok(0);
                }
                // Nothing may fail once data was taken. The kernel buffer
                // never holds more than this.
                let want = if matches!(f.kind, FileKind::Zero | FileKind::Random) { want } else { want.min(4 * PIPE_CAP) };
                let mut left = want;
                for &(va, len) in iov {
                    let n = len.min(left);
                    mm.prepare_write(va, n)?;
                    left -= n;
                }
                let d = match self.read_stream(t, f, want) {
                    Ok(d) => d,
                    Err(EAGAIN) if !f.nonblock() => return Err(Stop::Block),
                    Err(e) => return Err(e.into()),
                };
                let mut s = &d[..];
                for &(va, len) in iov {
                    let n = len.min(s.len());
                    mm.write(va, &s[..n])?;
                    s = &s[n..];
                }
                total = d.len();
            }
        }
        Ok(total as i64)
    }

    fn write(&mut self, t: &mut Task, f: &FileRef, iov: &[(u64, usize)], off: Option<u64>) -> Res<i64> {
        if !f.writable() {
            return Err(EBADF.into());
        }
        let mm = t.mm.clone();
        let mm = mm.get();
        let total: usize = iov.iter().map(|v| v.1).sum();
        if let ([(va, len)], true) = (iov, total <= 65536) {
            let d = mm.bytes(*va, *len)?;
            return Ok(self.write_bytes(t, f, &d, off, false)? as i64);
        }
        let mut d = Vec::with_capacity(total.min(MAX_IO));
        for &(va, len) in iov {
            let n = len.min(MAX_IO - d.len());
            d.extend(mm.bytes(va, n)?);
        }
        Ok(self.write_bytes(t, f, &d, off, false)? as i64)
    }

    /// `partial`: return after the first part instead of waiting for the rest.
    fn write_bytes(&mut self, t: &mut Task, f: &FileRef, d: &[u8], off: Option<u64>, partial: bool) -> Res<usize> {
        let r = match &f.kind {
            FileKind::Inode(i) => {
                if !matches!(i.kind, Kind::File(_)) {
                    return Err(EINVAL.into());
                }
                let pos = if f.flags.get() & O_APPEND != 0 { i.size.get() } else { off.unwrap_or(f.pos.get()) };
                let n = write_inode(i, pos, d)?;
                if off.is_none() {
                    f.pos.set(pos + n as u64);
                }
                return Ok(n);
            }
            FileKind::Console(c, _) if c.hung.get() => return Err(EIO.into()),
            FileKind::Console(c, _) if c.full() => if f.nonblock() { Err(EAGAIN) } else { return Err(Stop::Block) },
            FileKind::Console(c, s) => {
                c.write(d, *s);
                return Ok(d.len());
            }
            FileKind::Master(m) => {
                if let Some(s) = m.0.feed(d) {
                    self.signal_group(m.0.pgrp.get(), s, (0, 0x80, 0));
                }
                return Ok(d.len());
            }
            FileKind::Null | FileKind::Zero | FileKind::Random | FileKind::Bytes(..) | FileKind::Input(_) => return Ok(d.len()),
            FileKind::Full => return Err(ENOSPC.into()),
            FileKind::Event(v, _) => {
                if d.len() < 8 {
                    return Err(EINVAL.into());
                }
                v.set(v.get().saturating_add(u64::from_le_bytes(d[..8].try_into().unwrap())));
                bump();
                return Ok(8);
            }
            FileKind::Pipe(p) | FileKind::PipeBoth(_, p) => {
                if d.is_empty() {
                    return Ok(0);
                }
                let mut done = t.progress;
                loop {
                    match p.write(&d[done..]) {
                        Ok(n) => {
                            done += n;
                            if done == d.len() || partial || f.nonblock() {
                                break Ok(done);
                            }
                        }
                        Err(EAGAIN) if f.nonblock() && done > 0 => break Ok(done),
                        Err(EAGAIN) if !f.nonblock() => {
                            t.progress = done;
                            return Err(Stop::Block);
                        }
                        Err(e) => break Err(e),
                    }
                }
            }
            FileKind::Sock(s) => {
                let mut done = t.progress;
                loop {
                    match self.sock_sendto(s, &d[done..], None, &mut Vec::new()) {
                        Ok(n) => {
                            done += n;
                            if done >= d.len() || partial || f.nonblock() {
                                break Ok(done);
                            }
                        }
                        Err(EAGAIN) if !f.nonblock() => {
                            t.progress = done;
                            return Err(Stop::Block);
                        }
                        Err(e) => break Err(e),
                    }
                }
            }
            _ => return Err(EINVAL.into()),
        };
        if let Err(EPIPE) = r {
            t.pending |= 1 << (SIGPIPE - 1);
        }
        Ok(r?)
    }

    fn getdents(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        let f = t.files.borrow().get(a[0] as i32)?;
        let dir = f.inode().filter(|i| i.is_dir()).cloned().ok_or(ENOTDIR)?;
        let mut cache = f.dirents.borrow_mut();
        if cache.is_none() {
            let parent = dir.parent.borrow().upgrade().map_or(1, |p| p.ino);
            let mut v = vec![(b".".to_vec(), dir.ino, 4u8), (b"..".to_vec(), parent, 4)];
            match &dir.kind {
                Kind::Dir(d) => v.extend(d.borrow().iter().map(|(n, i)| (n.to_vec(), i.ino, (i.mode.get() >> 12) as u8))),
                Kind::Proc(p) => v.extend(self.proc_list(t, *p).into_iter().filter_map(|n| {
                    let i = self.proc_lookup(*p, &n)?;
                    Some((n, i.ino, (i.mode.get() >> 12) as u8))
                })),
                _ => {}
            }
            *cache = Some(v);
        }
        let list = cache.as_ref().unwrap();
        let mut out = Vec::new();
        let mut pos = f.pos.get() as usize;
        while let Some((name, ino, ty)) = list.get(pos) {
            let len = (19 + name.len() + 1 + 7) & !7;
            if out.len() + len > a[2] as usize {
                if out.is_empty() {
                    return Err(EINVAL.into());
                }
                break;
            }
            let end = out.len() + len;
            pos += 1;
            out.extend(ino.to_le_bytes());
            out.extend((pos as u64).to_le_bytes());
            out.extend((len as u16).to_le_bytes());
            out.push(*ty);
            out.extend(name);
            out.resize(end, 0);
        }
        t.mm.get().write(a[1], &out)?;
        f.pos.set(pos as u64);
        Ok(out.len() as i64)
    }

    fn rename(&mut self, t: &Task, a: [u64; 6], flags: u64) -> Res<i64> {
        let from = self.at(t, a[0], a[1], false)?;
        let to = self.at(t, a[2], a[3], false)?;
        let n = from.node()?;
        if from.name.is_empty() || to.name.is_empty() {
            return Err(EBUSY.into());
        }
        if flags & 2 != 0 {
            // exchange
            let m = to.node()?;
            from.dir.link(&from.name, &m)?;
            to.dir.link(&to.name, &n)?;
            return Ok(0);
        }
        if let Some(o) = &to.node {
            if flags & 1 != 0 {
                return Err(EEXIST.into());
            }
            if Rc::ptr_eq(o, &n) {
                return Ok(0);
            }
            match (n.is_dir(), o.entries()) {
                (true, None) => return Err(ENOTDIR.into()),
                (false, Some(_)) => return Err(EISDIR.into()),
                (true, Some(e)) if !e.borrow().is_empty() => return Err(ENOTEMPTY.into()),
                _ => {}
            }
        }
        // A directory must not move below itself.
        if n.is_dir() {
            let mut d = Some(to.dir.clone());
            while let Some(x) = d {
                if Rc::ptr_eq(&x, &n) {
                    return Err(EINVAL.into());
                }
                let p = x.parent.borrow().upgrade();
                d = p.filter(|p| !Rc::ptr_eq(p, &x));
            }
        }
        to.dir.link(&to.name, &n).map(|old| {
            if let Some(o) = old {
                o.nlink.set(o.nlink.get().saturating_sub(1));
            }
        })?;
        from.dir.unlink(&from.name);
        n.ctime.set(real_ns());
        Ok(0)
    }

    // --- stat ---------------------------------------------------------------------

    fn stat_at(&self, t: &Task, fd: u64, path: &[u8], flags: u64) -> Res<Stat> {
        if path.is_empty() {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(ENOENT.into());
            }
            if fd as i32 == AT_FDCWD {
                return Ok(stat_inode(&t.fs.borrow().cwd));
            }
            return Ok(self.stat_file(&*t.files.borrow().get(fd as i32)?));
        }
        let d = self.dirfd(t, fd as i32, path)?;
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        let n = self.walk(t, d, path, follow)?.node()?;
        if let (Kind::Proc(ProcNode::Fd(p, f)), true) = (&n.kind, follow) {
            return Ok(self.stat_file(&*self.proc_fd(t, *p, *f).ok_or(ENOENT)?));
        }
        Ok(stat_inode(&n))
    }

    fn stat_file(&self, f: &File) -> Stat {
        if let Some(i) = f.inode() {
            return stat_inode(i);
        }
        let (mode, rdev, ino) = match &f.kind {
            FileKind::Console(c, _) if c.tty => return c.node.borrow().as_ref().map_or_else(Stat::default, |n| stat_inode(n)),
            FileKind::Master(_) => (S_IFCHR | 0o666, 0x502, 11),
            FileKind::Console(c, s) => (S_IFIFO | 0o600, 0, 20 + c.id.get() as u64 * 4 + *s as u64),
            FileKind::Pipe(p) | FileKind::PipeBoth(p, _) => (S_IFIFO | 0o600, 0, Rc::as_ptr(&p.pipe) as *const u8 as u64),
            FileKind::Sock(s) => (S_IFSOCK | 0o777, 0, Rc::as_ptr(s) as u64),
            FileKind::Null => (S_IFCHR | 0o666, 0x103, 5),
            FileKind::Zero => (S_IFCHR | 0o666, 0x105, 6),
            FileKind::Full => (S_IFCHR | 0o666, 0x107, 7),
            FileKind::Random => (S_IFCHR | 0o666, 0x109, 8),
            _ => (0o600, 0, 10),
        };
        Stat { ino, mode, nlink: 1, rdev, ..Stat::default() }
    }

    // --- control -------------------------------------------------------------------

    fn fcntl(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        let f = t.files.borrow().get(a[0] as i32)?;
        let mm = t.mm.get();
        let mut fds = t.files.borrow_mut();
        match a[1] {
            0 | 1030 => Ok(fds.add(f, a[2] as usize, a[1] == 1030)? as i64),
            1 => Ok(fds.fds[a[0] as usize].as_ref().unwrap().1 as i64),
            2 => {
                fds.fds[a[0] as usize].as_mut().unwrap().1 = a[2] & 1 != 0;
                Ok(0)
            }
            3 => Ok((f.flags.get() | 0o100000) as i64),
            4 => {
                let m = O_APPEND | O_NONBLOCK;
                f.flags.set(f.flags.get() & !m | a[2] as u32 & m);
                Ok(0)
            }
            5..=7 | 36..=38 => {
                drop(fds);
                let mut b: [u8; 32] = mm.bytes(a[2], 32)?.try_into().unwrap();
                let n = |i: usize| i64::from_le_bytes(b[i..i + 8].try_into().unwrap());
                let from = match b[2] {
                    0 => 0,
                    1 => f.pos.get() as i64,
                    2 => f.inode().map_or(0, |i| i.size.get() as i64),
                    _ => return Err(EINVAL.into()),
                };
                let (at, len) = (from + n(8), n(16));
                let (start, end) = if len < 0 { (at + len, at) } else { (at, at.saturating_add(len)) };
                if start < 0 {
                    return Err(EINVAL.into());
                }
                let end = if len == 0 { u64::MAX } else { end as u64 };
                let r = lock::Range { kind: u16::from_le_bytes([b[0], b[1]]), start: start as u64, end };
                let pid = (a[1] < 36).then_some(t.pid);
                if a[1] == 5 || a[1] == 36 {
                    match lock::get(&f, pid, &r) {
                        None => b[..2].copy_from_slice(&2u16.to_le_bytes()),
                        Some((l, pid)) => {
                            b[..2].copy_from_slice(&l.kind.to_le_bytes());
                            b[2..4].fill(0);
                            b[8..16].copy_from_slice(&l.start.to_le_bytes());
                            let len = if l.end == u64::MAX { 0 } else { l.end - l.start };
                            b[16..24].copy_from_slice(&len.to_le_bytes());
                            b[24..28].copy_from_slice(&pid.to_le_bytes());
                        }
                    }
                    mm.write(a[2], &b)?;
                    return Ok(0);
                }
                match lock::set(&f, pid, &r)? {
                    true => Ok(0),
                    false if a[1] == 6 || a[1] == 37 => Err(EAGAIN.into()),
                    false => Err(Stop::Block),
                }
            }
            8 | 10 | 15 | 1033 => Ok(0),
            9 | 11 | 1034 => Ok(0),
            1031 | 1032 => Ok(PIPE_CAP as i64),
            _ => Err(EINVAL.into()),
        }
    }

    fn ioctl(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let f = t.files.borrow().get(a[0] as i32)?;
        let mm = t.mm.clone();
        let mm = mm.get();
        match a[1] as u32 {
            0x5421 => {
                let on = mm.r32(a[2])? != 0;
                f.flags.set(f.flags.get() & !O_NONBLOCK | if on { O_NONBLOCK } else { 0 });
                return Ok(0);
            }
            0x5451 | 0x5450 => {
                if let Some(Some(x)) = t.files.borrow_mut().fds.get_mut(a[0] as usize) {
                    x.1 = a[1] as u32 == 0x5451;
                }
                return Ok(0);
            }
            0x541b => {
                let n = match &f.kind {
                    FileKind::Pipe(p) | FileKind::PipeBoth(p, _) => p.pipe.borrow().buf.len(),
                    FileKind::Console(c, _) => c.input.borrow().len(),
                    FileKind::Master(m) => m.0.out.as_ref().map_or(0, |o| o.borrow().len()),
                    FileKind::Inode(i) => i.size.get().saturating_sub(f.pos.get()) as usize,
                    FileKind::Sock(s) => match &*s.state.borrow() {
                        SockState::Stream(Some(r), _) => r.pipe.borrow().buf.len(),
                        SockState::Host(_, c) => c.borrow().rx.len(),
                        SockState::Dgram(q) => q.front().map_or(0, |d| d.0.len()),
                        _ => 0,
                    },
                    _ => 0,
                };
                mm.w32(a[2], n as u32)?;
                return Ok(0);
            }
            // DMA_BUF_IOCTL_SYNC
            0x4008_6200 if f.inode().is_some_and(crate::drm::is_buffer) => return Ok(0),
            _ => {}
        }
        let (c, master) = match &f.kind {
            FileKind::Card(c) => return c.ioctl(t, a[1] as u32, a[2]),
            FileKind::Input(c) => return c.ioctl(t, a[1] as u32, a[2]),
            FileKind::Console(c, _) if c.tty => (c.console(), false),
            FileKind::Master(m) => (&m.0, true),
            _ => return Err(ENOTTY.into()),
        };
        match a[1] as u32 {
            0x80045430 if master => mm.w32(a[2], c.number.get() as u32)?,
            // Locks have no effect.
            0x40045431 if master => {}
            0x80045439 if master => mm.w32(a[2], 0)?,
            0x5441 if master => {
                let fl = a[2] as u32;
                let name = format!("/dev/pts/{}", c.number.get());
                let n = File::new(FileKind::Console(Slave::new(c), 1), fl & !O_CLOEXEC, name.as_bytes());
                return Ok(t.files.borrow_mut().add(n, 0, fl & O_CLOEXEC != 0)? as i64);
            }
            0x5401 => mm.write(a[2], &c.termios.borrow()[..36])?,
            0x5402..=0x5404 => {
                let b = mm.bytes(a[2], 36)?;
                c.termios.borrow_mut()[..36].copy_from_slice(&b);
            }
            0x802c542a => mm.write(a[2], &*c.termios.borrow())?,
            0x402c542b..=0x402c542d => {
                let b = mm.bytes(a[2], 44)?;
                c.termios.borrow_mut().copy_from_slice(&b);
            }
            0x540f => mm.w32(a[2], c.pgrp.get() as u32)?,
            0x5410 => c.pgrp.set(mm.r32(a[2])? as i32),
            0x5413 => {
                let (r, w) = c.size.get();
                mm.write(a[2], &[r.to_le_bytes(), w.to_le_bytes(), [0; 2], [0; 2]].concat())?;
            }
            0x5414 => {
                let b = mm.r32(a[2])?;
                let new = (b as u16, (b >> 16) as u16);
                if c.size.replace(new) != new {
                    self.signal_group(c.pgrp.get(), SIGWINCH, (0, 0x80, 0));
                }
            }
            0x540e => self.control(t, c),
            0x5422 => self.procs.get_mut(&t.pid).unwrap().console = None,
            0x5429 => {
                let s = self.proc(t).sid;
                mm.w32(a[2], s as u32)?;
            }
            0x5409 | 0x540a | 0x540b => {}
            _ => return Err(ENOTTY.into()),
        }
        Ok(0)
    }

    /// Take a pending signal of a set, with its details.
    fn take_signal(&mut self, t: &mut Task, set: u64) -> Option<(u32, (i32, i32, i32))> {
        let p = self.proc(t);
        let hit = (p.pending | t.pending) & set;
        if hit == 0 {
            return None;
        }
        let bit = hit & hit.wrapping_neg();
        p.pending &= !bit;
        t.pending &= !bit;
        let sig = bit.trailing_zeros() + 1;
        Some((sig, p.info.get(&sig).copied().unwrap_or_default()))
    }

    /// Make a terminal the one of this session, if it has none.
    fn control(&mut self, t: &Task, c: &Rc<Console>) {
        let p = self.procs.get_mut(&t.pid).unwrap();
        if p.sid == t.pid && p.console.is_none() {
            p.console = Some(c.clone());
            c.pgrp.set(p.pgid);
        }
    }

    // --- waiting for events ------------------------------------------------------------

    fn poll_file(&self, t: &Task, f: &File) -> u32 {
        match &f.kind {
            FileKind::Pipe(p) => p.poll(),
            FileKind::PipeBoth(r, w) => (r.poll() | w.poll()) & !POLLHUP,
            FileKind::Console(c, _) => c.poll(),
            FileKind::Master(m) => m.0.poll_master(),
            FileKind::Sock(s) => s.poll(),
            FileKind::Event(v, _) => POLLOUT | if v.get() > 0 { POLLIN } else { 0 },
            FileKind::Timer(e, _) => if e.get() != 0 && e.get() <= mono_ns() { POLLIN } else { 0 },
            FileKind::Epoll(items) => {
                let any = items.borrow().values().any(|i| i.file.upgrade().is_some_and(|f| self.poll_file(t, &f) & (i.events | POLLERR | POLLHUP) != 0));
                if any { POLLIN } else { 0 }
            }
            FileKind::PidFd(p) => match self.procs.get(p) {
                Some(p) if p.threads > 0 => 0,
                _ => POLLIN,
            },
            FileKind::Signals(set) => {
                let pending = t.pending | self.procs.get(&t.pid).map_or(0, |p| p.pending);
                if pending & set.get() != 0 { POLLIN } else { 0 }
            }
            FileKind::Idle => 0,
            FileKind::Card(c) => c.poll(),
            FileKind::Input(c) => c.poll(),
            _ => POLLIN | POLLOUT,
        }
    }

    fn swap_mask(&self, t: &mut Task, ptr: u64) -> Res<()> {
        if ptr != 0 && t.saved_mask.is_none() {
            let m = t.mm.get().r64(ptr)?;
            t.saved_mask = Some(t.mask);
            t.mask = m & !UNBLOCKABLE;
        }
        Ok(())
    }

    fn ppoll(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let mm = t.mm.clone();
        let mm = mm.get();
        let n = a[1];
        if n > 65536 {
            return Err(EINVAL.into());
        }
        let timeout = if a[2] != 0 { Some(self.get_ts(t, a[2])?) } else { None };
        self.swap_mask(t, a[3])?;
        let mut b = mm.bytes(a[0], n as usize * 8)?;
        let mut hits = 0;
        for e in b.chunks_mut(8) {
            let fd = i32::from_le_bytes(e[..4].try_into().unwrap());
            let ev = u16::from_le_bytes([e[4], e[5]]) as u32;
            let r = if fd < 0 {
                0
            } else {
                match t.files.borrow().get(fd) {
                    Ok(f) => self.poll_file(t, &f) & (ev | if ev & 0x40 != 0 { POLLIN } else { 0 } | POLLERR | POLLHUP),
                    Err(_) => POLLNVAL,
                }
            };
            e[6..].copy_from_slice(&(r as u16).to_le_bytes());
            hits += (r != 0) as i64;
        }
        if hits == 0 && !self.timed_out(t, timeout)? {
            return Err(Stop::Block);
        }
        mm.write(a[0], &b)?;
        Ok(hits)
    }

    fn pselect(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let mm = t.mm.clone();
        let mm = mm.get();
        let n = (a[0] as usize).min(65536);
        let bytes = n.div_ceil(64) * 8;
        let timeout = if a[4] != 0 { Some(self.get_ts(t, a[4])?) } else { None };
        if a[5] != 0 {
            let p = mm.r64(a[5])?;
            self.swap_mask(t, p)?;
        }
        let mut sets = Vec::new();
        for p in &a[1..4] {
            sets.push(if *p != 0 { mm.bytes(*p, bytes)? } else { vec![0; bytes] });
        }
        let mut out = vec![vec![0u8; bytes]; 3];
        let mut hits = 0;
        for i in 0..n {
            let want: Vec<bool> = sets.iter().map(|s| s[i / 8] >> (i % 8) & 1 == 1).collect();
            if !want.contains(&true) {
                continue;
            }
            let f = t.files.borrow().get(i as i32)?;
            let e = self.poll_file(t, &f);
            for (k, m) in [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLERR, POLLPRI].into_iter().enumerate() {
                if want[k] && e & m != 0 {
                    out[k][i / 8] |= 1 << (i % 8);
                    hits += 1;
                }
            }
        }
        if hits == 0 && !self.timed_out(t, timeout)? {
            return Err(Stop::Block);
        }
        for (p, o) in a[1..4].iter().zip(&out) {
            if *p != 0 {
                mm.write(*p, o)?;
            }
        }
        Ok(hits)
    }

    fn epoll_ctl(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        let (ep, f) = (t.files.borrow().get(a[0] as i32)?, t.files.borrow().get(a[2] as i32)?);
        let FileKind::Epoll(items) = &ep.kind else { return Err(EINVAL.into()) };
        if matches!(f.kind, FileKind::Inode(_) | FileKind::Bytes(..)) {
            return Err(EPERM.into());
        }
        let mut items = items.borrow_mut();
        let fd = a[2] as i32;
        let live = items.get(&fd).is_some_and(|i| i.file.upgrade().is_some_and(|x| Rc::ptr_eq(&x, &f)));
        if a[1] == 2 {
            return if live && items.remove(&fd).is_some() { Ok(0) } else { Err(ENOENT.into()) };
        }
        let mm = t.mm.get();
        // riscv64 does not pack epoll_event: events, padding, data
        let (events, data) = (mm.r32(a[3])?, mm.r64(a[3] + 8)?);
        match (a[1], live) {
            (1, true) => return Err(EEXIST.into()),
            (3, false) => return Err(ENOENT.into()),
            _ => {}
        }
        items.insert(fd, EpollItem { file: Rc::downgrade(&f), events, data, last: 0, gen: 0 });
        bump();
        Ok(0)
    }

    fn epoll_forget(&self, t: &Task, fd: i32) {
        for (f, _) in t.files.borrow().fds.iter().flatten() {
            if let FileKind::Epoll(i) = &f.kind {
                // Only if that was the last reference to the open file.
                let mut i = i.borrow_mut();
                if i.get(&fd).is_some_and(|i| i.file.strong_count() <= 1) {
                    i.remove(&fd);
                }
            }
        }
    }

    fn epoll_wait(&mut self, t: &mut Task, a: [u64; 6], ts: bool) -> Res<i64> {
        let ep = t.files.borrow().get(a[0] as i32)?;
        let FileKind::Epoll(items) = &ep.kind else { return Err(EINVAL.into()) };
        let timeout = if ts {
            if a[3] != 0 { Some(self.get_ts(t, a[3])?) } else { None }
        } else {
            (a[3] as i32 >= 0).then_some(a[3] as u32 as u64 * 1_000_000)
        };
        self.swap_mask(t, a[4])?;
        let mm = t.mm.clone();
        let mm = mm.get();
        let max = a[2] as usize;
        let g = gen();
        let mut out = Vec::new();
        let mut n = 0;
        mm.prepare_write(a[1], 16)?;
        for i in items.borrow_mut().values_mut() {
            if n == max {
                break;
            }
            let Some(f) = i.file.upgrade() else { continue };
            let e = self.poll_file(t, &f) & (i.events | POLLERR | POLLHUP);
            let (et, oneshot) = (i.events >> 31 == 1, i.events >> 30 & 1 == 1);
            if e == 0 || (oneshot && i.events & 0xffff == 0) {
                i.last = 0;
                continue;
            }
            // Edge triggered: report again only after something happened.
            if et && i.last == e && i.gen == g {
                continue;
            }
            i.last = e;
            i.gen = g;
            if oneshot {
                i.events &= !0xffff;
            }
            out.extend((e as u64).to_le_bytes());
            out.extend(i.data.to_le_bytes());
            n += 1;
        }
        if n == 0 && !self.timed_out(t, timeout)? {
            return Err(Stop::Block);
        }
        mm.write(a[1], &out)?;
        Ok(n as i64)
    }

    // --- sockets ---------------------------------------------------------------------

    fn send(&mut self, t: &mut Task, f: &FileRef, d: &[u8], to: Option<Addr>, flags: u64, mut files: Vec<FileRef>) -> Res<i64> {
        let s = sock(f)?;
        let nb = f.nonblock() || flags & 0x40 != 0;
        let mut done = t.progress;
        if done > 0 {
            // They went with the first part.
            files.clear();
        }
        let r = loop {
            match self.sock_sendto(&s, &d[done..], to.clone(), &mut files) {
                Ok(n) => {
                    done += n;
                    if done >= d.len() || nb {
                        break Ok(done);
                    }
                }
                Err(EAGAIN) if !nb => {
                    t.progress = done;
                    return Err(Stop::Block);
                }
                Err(EAGAIN) if done > 0 => break Ok(done),
                Err(e) => break Err(e),
            }
        };
        if r == Err(EPIPE) && flags & 0x4000 == 0 {
            t.pending |= 1 << (SIGPIPE - 1);
        }
        Ok(r? as i64)
    }

    fn recv(&mut self, t: &mut Task, f: &FileRef, max: usize, flags: u64) -> Res<(Vec<u8>, Addr, Vec<FileRef>)> {
        let s = sock(f)?;
        match s.recv(max.min(MAX_IO), flags & 2 != 0) {
            Ok(r) => {
                bump();
                Ok(r)
            }
            Err(EAGAIN) if !f.nonblock() && flags & 0x40 == 0 => {
                let _ = t;
                Err(Stop::Block)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn sendmsg(&mut self, t: &mut Task, fd: u64, msg: u64, flags: u64) -> Res<i64> {
        let f = t.files.borrow().get(fd as i32)?;
        let mmr = t.mm.clone();
        let mm = mmr.get();
        let (name, nlen, iov, n) = (mm.r64(msg)?, mm.r32(msg + 8)?, mm.r64(msg + 16)?, mm.r64(msg + 24)?);
        let to = if name != 0 { Some(self.read_addr(t, name, nlen as u64)?) } else { None };
        let mut d = Vec::new();
        for (va, len) in self.iovec(t, iov, n)? {
            d.extend(mm.bytes(va, len.min(MAX_IO))?);
        }
        let mut files = Vec::new();
        let (mut at, end) = (mm.r64(msg + 32)?, mm.r64(msg + 32)? + mm.r64(msg + 40)?.min(MAX_IO as u64));
        while at != 0 && at + 16 <= end {
            let len = mm.r64(at)?.min(end - at);
            if len < 16 {
                return Err(EINVAL.into());
            }
            // SCM_RIGHTS
            if (mm.r32(at + 8)?, mm.r32(at + 12)?) == (1, 1) {
                for i in 0..(len - 16) / 4 {
                    files.push(t.files.borrow().get(mm.r32(at + 16 + i * 4)? as i32)?);
                }
            }
            at += len.next_multiple_of(8);
        }
        self.send(t, &f, &d, to, flags, files)
    }

    fn recvmsg(&mut self, t: &mut Task, fd: u64, msg: u64, flags: u64) -> Res<i64> {
        let f = t.files.borrow().get(fd as i32)?;
        let mmr = t.mm.clone();
        let mm = mmr.get();
        let (name, iov, n) = (mm.r64(msg)?, mm.r64(msg + 16)?, mm.r64(msg + 24)?);
        let iov = self.iovec(t, iov, n)?;
        let (d, from, files) = self.recv(t, &f, iov.iter().map(|v| v.1).sum(), flags)?;
        let mut s = &d[..];
        for (va, len) in iov {
            let n = len.min(s.len());
            mm.write(va, &s[..n])?;
            s = &s[n..];
        }
        let dom = sock(&f)?.domain;
        if name != 0 {
            self.write_addr(t, &from, dom, name, msg + 8)?;
        }
        let (control, room) = (mm.r64(msg + 32)?, mm.r64(msg + 40)? as usize);
        let (mut used, mut out) = (0, 0);
        if !files.is_empty() {
            let fit = room.saturating_sub(16) / 4;
            let n = files.len().min(fit);
            // MSG_CTRUNC
            out = if n < files.len() { 8 } else { 0 };
            if n > 0 {
                used = 16 + n * 4;
                mm.write(control, &[(used as u64).to_le_bytes(), 0x1_0000_0001u64.to_le_bytes()].concat())?;
            }
            for (i, f) in files.into_iter().take(n).enumerate() {
                let fd = t.files.borrow_mut().add(f, 0, flags & 0x4000_0000 != 0)?;
                mm.w32(control + 16 + i as u64 * 4, fd as u32)?;
            }
        }
        if dom == AF_NETLINK && room >= 28 {
            // SCM_CREDENTIALS: from the kernel
            let b = [28u64.to_le_bytes(), 0x2_0000_0001u64.to_le_bytes(), [0; 8]].concat();
            mm.write(control, &[&b[..], &[0; 4]].concat())?;
            used = 28;
        }
        mm.w64(msg + 40, used.next_multiple_of(8).min(room) as u64)?;
        mm.w32(msg + 48, out)?;
        Ok(d.len() as i64)
    }

    // --- memory ------------------------------------------------------------------------

    fn mmap(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        let mm = t.mm.get();
        let (addr, len, prot, flags) = (a[0], page_up(a[1]), a[2] as u32 & 7, a[3]);
        if len == 0 || len > TASK_SIZE || a[5] & 4095 != 0 {
            return Err(EINVAL.into());
        }
        let shared = flags & 1 != 0;
        let file = if flags & 0x20 == 0 {
            let f = t.files.borrow().get(a[4] as i32)?;
            match &f.kind {
                FileKind::Inode(i) if matches!(i.kind, Kind::File(_)) => Some((i.clone(), a[5])),
                FileKind::Zero => None,
                FileKind::Card(c) => Some(c.map(a[5])?),
                _ => return Err(ENODEV.into()),
            }
        } else if shared {
            let n = Inode::file(0o600);
            n.size.set(len);
            Some((n, 0))
        } else {
            None
        };
        let fixed = flags & 0x10 != 0 || flags & 0x10_0000 != 0;
        let at = if fixed {
            if addr & 4095 != 0 || addr == 0 || addr + len > TASK_SIZE {
                return Err(EINVAL.into());
            }
            if flags & 0x10_0000 != 0 && !mm.is_free(addr, addr + len) {
                return Err(EEXIST.into());
            }
            addr
        } else {
            let hint = page_up(addr);
            if addr != 0 && hint + len < TASK_SIZE && mm.is_free(hint, hint + len) { hint } else { mm.find_free(len).ok_or(ENOMEM)? }
        };
        let file = file.map(|(f, off)| match fixed && !shared && prot & PROT_WRITE != 0 {
            true => (prelink::data(mm, &f, at, off).unwrap_or(f), off),
            false => (f, off),
        });
        mm.map(at, len, Vma { end: 0, prot, shared, file, name: "" });
        Ok(at as i64)
    }

    fn mremap(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        let mm = t.mm.get();
        let (old, ol, nl, flags) = (a[0], page_up(a[1]), page_up(a[2]), a[3]);
        if old & 4095 != 0 || nl == 0 {
            return Err(EINVAL.into());
        }
        let v = mm.vma_at(old).map(|(_, v)| v.clone()).ok_or(EFAULT)?;
        if flags & 2 == 0 {
            if nl <= ol {
                mm.unmap(old + nl, old + ol);
                return Ok(old as i64);
            }
            if v.end == old + ol && mm.is_free(old + ol, old + nl) {
                let (s, _) = mm.vma_at(old).unwrap();
                mm.vmas.get_mut(&s).unwrap().end = old + nl;
                return Ok(old as i64);
            }
            if flags & 1 == 0 {
                return Err(ENOMEM.into());
            }
        }
        let new = if flags & 2 != 0 { a[4] } else { mm.find_free(nl).ok_or(ENOMEM)? };
        mm.relocate(old, ol, new, nl);
        Ok(new as i64)
    }

    // --- processes ------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn clone_task(&mut self, t: &mut Task, flags: u64, sig: u32, sp: u64, ptid: u64, tls: u64, ctid: u64, pidfd: u64) -> Res<i64> {
        let _ = sig;
        let thread = flags & CLONE_THREAD != 0;
        let mm = t.mm.get();
        if flags & CLONE_PARENT_SETTID != 0 {
            mm.prepare_write(ptid, 4)?;
        }
        if flags & CLONE_CHILD_SETTID != 0 {
            mm.prepare_write(ctid, 4)?;
        }
        let pidfd = if pidfd == 0 { ptid } else { pidfd };
        if flags & CLONE_PIDFD != 0 {
            mm.prepare_write(pidfd, 4)?;
        }
        if flags & CLONE_VM == 0 && pool().full() {
            // Try again once after caches were dropped.
            if self.fork_retry == t.tid {
                self.fork_retry = 0;
                return Err(ENOMEM.into());
            }
            self.fork_retry = t.tid;
            self.fork_waits = true;
            pool().oom = true;
            return Err(Stop::Block);
        }
        self.fork_retry = 0;
        let tid = self.new_pid();
        if flags & CLONE_PARENT_SETTID != 0 {
            mm.w32(ptid, tid as u32)?;
        }
        let nmm = if flags & CLONE_VM != 0 { t.mm.clone() } else { MmRef::new(mm.fork()) };
        if flags & CLONE_CHILD_SETTID != 0 {
            nmm.get().w32(ctid, tid as u32)?;
        }
        let mut cpu = t.cpu.clone();
        cpu.x[10] = 0;
        cpu.pc += 4;
        cpu.resv.2 = 0;
        if sp != 0 {
            cpu.x[2] = sp;
        }
        if flags & CLONE_SETTLS != 0 {
            cpu.x[4] = tls;
        }
        let files = if flags & CLONE_FILES != 0 { t.files.clone() } else { Rc::new(RefCell::new(t.files.borrow().clone())) };
        let fs = if flags & CLONE_FS != 0 { t.fs.clone() } else { Rc::new(RefCell::new(t.fs.borrow().clone())) };
        let n = Task {
            tid,
            pid: if thread { t.pid } else { tid },
            cpu,
            mm: nmm,
            files,
            fs,
            mask: t.mask,
            pending: 0,
            saved_mask: None,
            altstack: if flags & CLONE_VM != 0 && flags & CLONE_VFORK == 0 { (0, 2, 0) } else { t.altstack },
            state: State::Ready,
            deadline: None,
            clear_tid: if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
            vfork_parent: (flags & CLONE_VFORK != 0).then_some(t.tid),
            vfork_wait: false,
            futex: None,
            woken: false,
            progress: 0,
            ran: 0,
            name: t.name,
        };
        if flags & CLONE_VFORK != 0 {
            t.vfork_wait = true;
        }
        let pid = t.pid;
        let p = self.proc(t);
        if thread {
            p.threads += 1;
        } else {
            let np = Proc {
                ppid: if flags & CLONE_PARENT != 0 { p.ppid } else { pid },
                pgid: p.pgid,
                sid: p.sid,
                threads: 1,
                exit: None,
                actions: p.actions.clone(),
                pending: 0,
                info: Default::default(),
                uid: p.uid,
                gid: p.gid,
                groups: p.groups.clone(),
                exe: p.exe.clone(),
                cmdline: p.cmdline.clone(),
                environ: p.environ.clone(),
                auxv: p.auxv.clone(),
                alarm: (0, 0),
                console: p.console.clone(),
                top: false,
                start: mono_ns(),
                cpu_ns: 0,
                child_cpu_ns: 0,
            };
            self.procs.insert(tid, np);
        }
        self.tasks.insert(tid, Box::new(n));
        bump();
        if flags & CLONE_PIDFD != 0 {
            let f = self.new_fd(t, FileKind::PidFd(tid), O_CLOEXEC as u64, b"anon_inode:[pidfd]")?;
            t.mm.get().w32(pidfd, f as u32)?;
        }
        Ok(tid as i64)
    }

    /// Find a child: Ok(None) if one may still end.
    fn find_child(&mut self, t: &Task, which: i32) -> Res<Option<i32>> {
        let pg = self.proc(t).pgid;
        let mut any = false;
        for (pid, p) in &self.procs {
            if p.ppid != t.pid || *pid == t.pid {
                continue;
            }
            let hit = match which {
                -1 => true,
                0 => p.pgid == pg,
                w if w < -1 => p.pgid == -w,
                w => *pid == w,
            };
            if hit {
                any = true;
                if p.exit.is_some() && p.threads == 0 {
                    return Ok(Some(*pid));
                }
            }
        }
        if any { Ok(None) } else { Err(ECHILD.into()) }
    }

    fn reap(&mut self, t: &Task, pid: i32) {
        let c = self.procs.remove(&pid).unwrap();
        self.proc(t).child_cpu_ns += c.cpu_ns + c.child_cpu_ns;
    }

    fn wait4(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let mm = t.mm.clone();
        let mm = mm.get();
        match self.find_child(t, a[0] as i32)? {
            Some(pid) => {
                let c = &self.procs[&pid];
                let (st, cpu) = (c.exit.unwrap(), c.cpu_ns);
                if a[1] != 0 {
                    mm.w32(a[1], st as u32)?;
                }
                if a[3] != 0 {
                    mm.write(a[3], &rusage(cpu, 0))?;
                }
                self.reap(t, pid);
                Ok(pid as i64)
            }
            None if a[2] & 1 != 0 => Ok(0),
            None => Err(Stop::Block),
        }
    }

    fn waitid(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let which = match a[0] {
            0 => -1,
            1 => a[1] as i32,
            2 => if a[1] == 0 { 0 } else { -(a[1] as i32) },
            3 => match t.files.borrow().get(a[1] as i32)?.kind {
                FileKind::PidFd(p) => p,
                _ => return Err(EBADF.into()),
            },
            _ => return Err(EINVAL.into()),
        };
        let mm = t.mm.clone();
        let mm = mm.get();
        let mut b = [0u8; 128];
        match self.find_child(t, which)? {
            Some(pid) => {
                let st = self.procs[&pid].exit.unwrap();
                let (code, v) = if st & 127 == 0 { (1, st >> 8) } else { (2, st & 127) };
                for (o, v) in [(0, SIGCHLD as i32), (8, code), (16, pid), (24, v)] {
                    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
                }
                if a[2] != 0 {
                    mm.write(a[2], &b)?;
                }
                // WNOWAIT
                if a[3] & 0x100_0000 == 0 {
                    self.reap(t, pid);
                }
                Ok(0)
            }
            None if a[3] & 1 != 0 => {
                if a[2] != 0 {
                    mm.write(a[2], &b)?;
                }
                Ok(0)
            }
            None => Err(Stop::Block),
        }
    }

    // --- futex -------------------------------------------------------------------------------

    fn futex_key(&self, t: &Task, va: u64) -> Res<(usize, u64)> {
        let mm = t.mm.get();
        if mm.vma_at(va).is_some_and(|(_, v)| v.shared) {
            // Same physical word in every process.
            return Ok((0, mm.wptr(va)? as usize as u64));
        }
        Ok((t.mm.id(), va))
    }

    pub fn futex_wake(&mut self, t: &Task, va: u64, n: u32, bits: u32) -> i64 {
        let Ok(k) = self.futex_key(t, va) else { return 0 };
        let mut c = 0;
        for o in self.tasks.values_mut() {
            if c == n as i64 {
                break;
            }
            if let Some((fk, b)) = o.futex {
                if fk == k && b & bits != 0 && !o.woken {
                    o.woken = true;
                    c += 1;
                }
            }
        }
        if c > 0 {
            bump();
        }
        c
    }

    fn futex(&mut self, t: &mut Task, a: [u64; 6]) -> Res<i64> {
        let op = a[1] & 127;
        match op {
            0 | 9 => {
                if t.futex.is_some() {
                    if t.woken {
                        return Ok(0);
                    }
                    if t.deadline.is_some_and(|d| d <= mono_ns()) {
                        return Err(ETIMEDOUT.into());
                    }
                    return Err(Stop::Block);
                }
                let k = self.futex_key(t, a[0])?;
                if t.mm.get().r32(a[0])? != a[2] as u32 {
                    return Err(EAGAIN.into());
                }
                if a[3] != 0 {
                    let v = self.get_ts(t, a[3])?;
                    let d = if op == 0 {
                        v
                    } else {
                        v.saturating_sub(if a[1] & 256 != 0 { real_ns() } else { mono_ns() })
                    };
                    if d == 0 {
                        return Err(ETIMEDOUT.into());
                    }
                    t.deadline = Some(mono_ns().saturating_add(d));
                }
                t.futex = Some((k, if op == 9 { a[5] as u32 } else { !0 }));
                t.woken = false;
                Err(Stop::Block)
            }
            1 | 10 => Ok(self.futex_wake(t, a[0], a[2] as u32, if op == 10 { a[5] as u32 } else { !0 })),
            3 | 4 => {
                if op == 4 && t.mm.get().r32(a[0])? != a[5] as u32 {
                    return Err(EAGAIN.into());
                }
                let n = self.futex_wake(t, a[0], a[2] as u32, !0);
                let (k, k2) = (self.futex_key(t, a[0])?, self.futex_key(t, a[4])?);
                let mut moved = 0;
                for o in self.tasks.values_mut() {
                    if moved < a[3] as i64 && !o.woken && o.futex.is_some_and(|f| f.0 == k) {
                        o.futex.as_mut().unwrap().0 = k2;
                        moved += 1;
                    }
                }
                Ok(n + moved)
            }
            5 => {
                // FUTEX_WAKE_OP
                let old = t.mm.get().r32(a[4])?;
                let e = a[5] as u32;
                let arg = ((e << 8) as i32 >> 20) as u32;
                let arg = if e >> 31 == 1 { 1 << (arg & 31) } else { arg };
                let new = match e >> 28 & 7 {
                    0 => arg,
                    1 => old.wrapping_add(arg),
                    2 => old | arg,
                    3 => old & !arg,
                    _ => old ^ arg,
                };
                t.mm.get().w32(a[4], new)?;
                let c = (e << 20) as i32 >> 20;
                let o = old as i32;
                let hit = match e >> 24 & 15 {
                    0 => o == c,
                    1 => o != c,
                    2 => o < c,
                    3 => o <= c,
                    4 => o > c,
                    _ => o >= c,
                };
                let mut n = self.futex_wake(t, a[0], a[2] as u32, !0);
                if hit {
                    n += self.futex_wake(t, a[4], a[3] as u32, !0);
                }
                Ok(n)
            }
            _ => Err(ENOSYS.into()),
        }
    }

    fn hwprobe(&mut self, t: &Task, a: [u64; 6]) -> Res<i64> {
        if a[4] != 0 {
            return Err(EINVAL.into());
        }
        let mm = t.mm.get();
        for i in 0..a[1] {
            let p = a[0] + i * 16;
            let v = match mm.r64(p)? {
                0..=2 => 0,
                3 => 1,
                // FD, C, V, Zba, Zbb, Zbs, Zicboz, Zicond
                4 => 0x7f | 1 << 35,
                5 | 9 | 10 => 3,
                6 => 64,
                7 => TASK_SIZE - 1,
                _ => {
                    mm.w64(p, !0)?;
                    0
                }
            };
            mm.w64(p + 8, v)?;
        }
        Ok(0)
    }
}

pub const UNBLOCKABLE: u64 = 1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1);

fn sock(f: &FileRef) -> Res<Rc<Sock>> {
    match &f.kind {
        FileKind::Sock(s) => Ok(s.clone()),
        _ => Err(ENOTSOCK.into()),
    }
}

fn found_path(f: &Found) -> Vec<u8> {
    let d = dir_path(&f.dir);
    match &f.name[..] {
        b"" | b"." => d,
        b".." => f.node.as_ref().map_or(d, dir_path),
        n if d == b"/" => [b"/", n].concat(),
        n => [&d[..], b"/", n].concat(),
    }
}

fn write_inode(i: &InodeRef, mut pos: u64, mut d: &[u8]) -> Res<usize> {
    let mut n = 0;
    while !d.is_empty() {
        if pool().full() && crate::fs::image().evict() == 0 {
            if n > 0 {
                break;
            }
            return Err(ENOSPC.into());
        }
        let k = d.len().min(PAGE - pos as usize % PAGE);
        match i.write_page(pos, &d[..k]) {
            Ok(()) => {}
            Err(_) if n > 0 => break,
            Err(e) => return Err(e.into()),
        }
        d = &d[k..];
        pos += k as u64;
        n += k;
    }
    i.touch();
    Ok(n)
}

fn rusage(cpu: u64, rss_kb: u64) -> [u8; 144] {
    let mut b = [0; 144];
    b[..8].copy_from_slice(&(cpu / 1_000_000_000).to_le_bytes());
    b[8..16].copy_from_slice(&(cpu % 1_000_000_000 / 1000).to_le_bytes());
    b[32..40].copy_from_slice(&rss_kb.to_le_bytes());
    b
}

#[derive(Default)]
pub struct Stat {
    /// /proc is another file system, so that `find -xdev` leaves it out.
    proc: bool,
    ino: u64,
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    rdev: u64,
    size: u64,
    blocks: u64,
    times: [u64; 3],
}

fn stat_inode(i: &Inode) -> Stat {
    Stat {
        proc: matches!(i.kind, Kind::Proc(_)),
        ino: i.ino,
        mode: i.mode.get(),
        nlink: i.nlink.get(),
        uid: i.uid.get(),
        gid: i.gid.get(),
        rdev: i.rdev,
        size: if i.is_dir() { 4096 } else { i.size.get() },
        blocks: i.blocks(),
        times: [i.atime.get(), i.mtime.get(), i.ctime.get()],
    }
}

impl Stat {
    fn pack(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(128);
        for v in [1 + self.proc as u64, self.ino, self.mode as u64 | (self.nlink as u64) << 32, self.uid as u64 | (self.gid as u64) << 32, self.rdev, 0, self.size, 4096, self.blocks] {
            b.extend(v.to_le_bytes());
        }
        for t in self.times {
            b.extend((t / 1_000_000_000).to_le_bytes());
            b.extend((t % 1_000_000_000).to_le_bytes());
        }
        b.resize(128, 0);
        b
    }
    fn pack_x(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(256);
        // STATX_BASIC_STATS and MNT_ID
        b.extend(0x17ffu32.to_le_bytes());
        b.extend(4096u32.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        for v in [self.nlink, self.uid, self.gid, self.mode & 0xffff] {
            b.extend(v.to_le_bytes());
        }
        for v in [self.ino, self.size, self.blocks, 0] {
            b.extend(v.to_le_bytes());
        }
        // atime, btime, ctime, mtime
        for t in [self.times[0], self.times[2], self.times[2], self.times[1]] {
            b.extend((t / 1_000_000_000).to_le_bytes());
            b.extend((t % 1_000_000_000).to_le_bytes());
        }
        for v in [(self.rdev >> 8) as u32, self.rdev as u32 & 255, 0, 1 + self.proc as u32] {
            b.extend(v.to_le_bytes());
        }
        // Number of the mount, as in /proc/self/mountinfo
        b.extend((1 + self.proc as u64).to_le_bytes());
        b.resize(256, 0);
        b
    }
}

