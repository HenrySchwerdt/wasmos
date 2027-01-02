//! In-memory file system on top of a read-only base image.
//!
//! The image has an index that is loaded at boot, and file contents in chunks
//! that are loaded on first use. Everything that changes lives in memory.

use crate::abi::*;
use crate::frames::{pool, FrameId, PAGE, ZERO};
use crate::kernel::{bump, host, real_ns};
use crate::procfs::ProcNode;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::rc::{Rc, Weak};

/// Data is not available: the chunk must be loaded first, or there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageErr {
    Chunk(u32),
    Eof,
}

// --- base image --------------------------------------------------------------

pub struct Image {
    /// Frame for each image page, 0 if not loaded.
    frames: Vec<FrameId>,
    pub chunk_pages: u32,
    requested: HashSet<u32>,
    pub loaded: u32,
    /// Pages that somebody used.
    touched: Vec<bool>,
    /// What somebody waited for last.
    recent: [u32; RECENT],
    /// Most chunks to load before somebody needs them. Only useful if the host
    /// loads several at once.
    pub ahead: u32,
    /// Places that are read in order, last used first
    streams: [Stream; 8],
    /// Pages that are part of a template: copies of a VM share them, so
    /// freeing them before a snapshot saves nothing.
    pinned: HashSet<u32>,
}
#[derive(Clone, Copy)]
struct Stream {
    /// The chunk after the loaded ones
    end: u32,
    /// How many were loaded ahead the last time
    window: u32,
}

/// Chunks that are not evicted, because somebody waits for them
const RECENT: usize = 4;
static mut IMAGE: Option<Image> = None;

pub fn image() -> &'static mut Image {
    // SAFETY: single threaded.
    unsafe {
        (*core::ptr::addr_of_mut!(IMAGE)).get_or_insert_with(|| Image {
            frames: Vec::new(),
            chunk_pages: 64,
            requested: HashSet::new(),
            loaded: 0,
            touched: Vec::new(),
            recent: [u32::MAX; RECENT],
            ahead: 0,
            streams: [Stream { end: 0, window: 0 }; 8],
            pinned: HashSet::new(),
        })
    }
}

impl Image {
    fn page(&mut self, p: u32) -> Result<FrameId, PageErr> {
        let f = self.frames[p as usize];
        if f == 0 {
            return Err(PageErr::Chunk(p / self.chunk_pages));
        }
        if self.touched.len() != self.frames.len() {
            self.touched.resize(self.frames.len(), false);
        }
        self.touched[p as usize] = true;
        // The part that was loaded ahead is in use now.
        let chunk = p / self.chunk_pages;
        if let Some(i) = self.streams.iter().position(|s| s.window > 0 && s.end - s.window == chunk) {
            self.advance(i);
        }
        Ok(f)
    }

    /// Somebody waits for a chunk.
    pub fn request(&mut self, chunk: u32) {
        if !self.recent.contains(&chunk) {
            self.recent.rotate_right(1);
            self.recent[0] = chunk;
        }
        self.load(chunk);
        self.read_ahead(chunk);
    }

    fn load(&mut self, chunk: u32) {
        if self.requested.insert(chunk) {
            host().chunk(chunk);
        }
    }

    /// Whoever needs chunks in order gets more and more of them in advance.
    fn read_ahead(&mut self, chunk: u32) {
        if self.ahead == 0 {
            return;
        }
        // Programs skip parts of their files.
        let near = |s: &Stream| chunk + 1 >= s.end && chunk <= s.end + 1 + s.window / 2;
        match self.streams.iter().position(near) {
            Some(i) => {
                self.streams[i].end = chunk + 1;
                self.advance(i);
            }
            None => {
                self.streams.rotate_right(1);
                self.streams[0] = Stream { end: chunk + 1, window: 0 };
            }
        }
    }

    /// Load the next part of a stream.
    fn advance(&mut self, i: usize) {
        self.streams[..=i].rotate_right(1);
        let Stream { end, window } = self.streams[0];
        // Not at the cost of what is in use.
        let p = pool();
        let room = p.limit.saturating_sub(p.used() + p.extra) / 2 / self.chunk_pages as usize;
        let window = (window * 2).clamp(1, self.ahead).min(room.saturating_sub(self.requested.len()) as u32);
        for c in end..end + window {
            // Parts of a chunk may be gone; that only matters to who needs them.
            if self.frames.get((c * self.chunk_pages) as usize).is_some_and(|f| *f == 0) {
                self.load(c);
            }
        }
        self.streams[0] = Stream { end: end + window, window };
    }

    /// Contents of a chunk arrived. Empty data means that loading failed; the
    /// next access will ask for it again.
    pub fn supply(&mut self, chunk: u32, data: &[u8]) {
        let p = pool();
        let first = (chunk * self.chunk_pages) as usize;
        for (i, d) in data.chunks(PAGE).enumerate() {
            if let Some(slot) = self.frames.get_mut(first + i) {
                if *slot == 0 {
                    let f = p.alloc_zeroed();
                    p.slice(f)[..d.len()].copy_from_slice(d);
                    *slot = f;
                }
            }
        }
        self.arrived(chunk);
    }
    fn arrived(&mut self, chunk: u32) {
        self.requested.remove(&chunk);
        self.loaded += 1;
        bump();
    }

    /// Frames in a row for a chunk that the host will put there itself. `None`
    /// if that is not possible; `supply` always is.
    pub fn place(&mut self, chunk: u32) -> Option<FrameId> {
        let all = self.chunk(chunk);
        if all.is_empty() || self.frames[all].iter().any(|f| *f != 0) {
            return None;
        }
        pool().alloc_run(self.chunk_pages as usize)
    }
    /// The chunk is at `first`, where `place` wanted it.
    pub fn placed(&mut self, chunk: u32, first: FrameId, ok: bool) {
        let all = self.chunk(chunk);
        let used = if ok { all.len() as u32 } else { 0 };
        (first + used..first + self.chunk_pages).for_each(|f| pool().dec(f));
        if ok {
            self.frames[all].iter_mut().zip(first..).for_each(|(slot, f)| *slot = f);
            self.arrived(chunk);
        }
    }
    /// Its pages
    fn chunk(&self, chunk: u32) -> std::ops::Range<usize> {
        let n = self.frames.len();
        let first = (chunk as usize * self.chunk_pages as usize).min(n);
        first..(first + self.chunk_pages as usize).min(n)
    }
    /// Which of the 64 pages from `page` on are in the memory from `at` on
    pub fn same(&self, page: u32, at: *const u8) -> u64 {
        let pages = self.frames.iter().skip(page as usize).take(64);
        pages.zip(0..).filter(|(f, i)| **f != 0 && std::ptr::eq(pool().ptr(**f), at.wrapping_add(i * PAGE))).fold(0, |m, (_, i)| m | 1 << i)
    }

    /// Free cached pages that no process maps, except those that somebody
    /// waited for a moment ago. They can be loaded again.
    pub fn evict(&mut self) -> usize {
        self.evict_except(false)
    }

    /// Free pages that came along with others but were never used.
    pub fn evict_untouched(&mut self) {
        for (i, f) in self.frames.iter_mut().enumerate() {
            if *f != 0 && !self.touched.get(i).is_some_and(|t| *t) {
                pool().dec(*f);
                *f = 0;
            }
        }
    }

    pub fn pin(&mut self) {
        self.pinned = (0..self.frames.len() as u32).filter(|i| self.frames[*i as usize] != 0).collect();
    }

    /// Before a snapshot of a VM that is not in the middle of loading.
    pub fn evict_unpinned(&mut self) {
        self.recent = [u32::MAX; RECENT];
        self.evict_except(true);
    }

    fn evict_except(&mut self, pinned: bool) -> usize {
        let p = pool();
        let mut n = 0;
        for (i, f) in self.frames.iter_mut().enumerate() {
            if *f != 0 && !self.recent.contains(&(i as u32 / self.chunk_pages)) && !(pinned && self.pinned.contains(&(i as u32))) && p.meta(*f).rc == 1 {
                p.dec(*f);
                *f = 0;
                n += 1;
            }
        }
        n
    }
}

// --- inodes ------------------------------------------------------------------

pub type InodeRef = Rc<Inode>;
pub type Name = Box<[u8]>;

/// Where a file page lives: 0 is a hole, with the top bit an image page,
/// otherwise a frame.
#[derive(Clone, Copy)]
struct PageRef(u32);
const IMG: u32 = 1 << 31;

pub struct Pages(Vec<PageRef>);
impl Drop for Pages {
    fn drop(&mut self) {
        for p in &self.0 {
            if p.0 != 0 && p.0 & IMG == 0 {
                pool().dec(p.0);
            }
        }
    }
}

pub enum Kind {
    File(RefCell<Pages>),
    Dir(RefCell<BTreeMap<Name, InodeRef>>),
    Symlink(Vec<u8>),
    Dev,
    Fifo(crate::file::PipeRef),
    Sock,
    Proc(ProcNode),
}

pub struct Inode {
    pub ino: u64,
    pub mode: Cell<u32>,
    pub uid: Cell<u32>,
    pub gid: Cell<u32>,
    pub nlink: Cell<u32>,
    pub size: Cell<u64>,
    pub atime: Cell<u64>,
    pub mtime: Cell<u64>,
    pub ctime: Cell<u64>,
    pub rdev: u64,
    pub parent: RefCell<Weak<Inode>>,
    pub kind: Kind,
}

static mut NEXT_INO: u64 = 2;

impl Inode {
    pub fn new(mode: u32, rdev: u64, kind: Kind) -> InodeRef {
        let ino = unsafe {
            NEXT_INO += 1;
            NEXT_INO
        };
        let now = real_ns();
        Rc::new(Inode {
            ino,
            mode: Cell::new(mode),
            uid: Cell::new(0),
            gid: Cell::new(0),
            nlink: Cell::new(1),
            size: Cell::new(0),
            atime: Cell::new(now),
            mtime: Cell::new(now),
            ctime: Cell::new(now),
            rdev,
            parent: RefCell::new(Weak::new()),
            kind,
        })
    }
    pub fn file(perm: u32) -> InodeRef {
        Inode::new(S_IFREG | perm & 0o7777, 0, Kind::File(RefCell::new(Pages(Vec::new()))))
    }
    /// A file without a name that has the same contents from `start` to `end`,
    /// and nothing before.
    pub fn part(&self, start: u64, end: u64) -> InodeRef {
        let (from, to) = ((start / PAGE as u64) as usize, end.div_ceil(PAGE as u64) as usize);
        let mut pages = vec![PageRef(0); from];
        if let Some(p) = self.pages() {
            pages.extend(p.borrow().0.iter().take(to).skip(from));
        }
        for r in pages.iter_mut().filter(|r| r.0 != 0 && r.0 & IMG == 0) {
            r.0 = pool().alloc_copy(r.0);
        }
        let n = Inode::new(self.mode.get(), 0, Kind::File(RefCell::new(Pages(pages))));
        let mut n = Rc::into_inner(n).unwrap();
        n.ino = self.ino;
        n.size.set(self.size.get());
        Rc::new(n)
    }
    pub fn dir(perm: u32) -> InodeRef {
        let d = Inode::new(S_IFDIR | perm & 0o7777, 0, Kind::Dir(RefCell::new(BTreeMap::new())));
        d.nlink.set(2);
        d
    }
    pub fn symlink(target: &[u8]) -> InodeRef {
        let l = Inode::new(S_IFLNK | 0o777, 0, Kind::Symlink(target.to_vec()));
        l.size.set(target.len() as u64);
        l
    }
    pub fn is_dir(&self) -> bool {
        self.mode.get() & S_IFMT == S_IFDIR
    }
    pub fn touch(&self) {
        let n = real_ns();
        self.mtime.set(n);
        self.ctime.set(n);
    }

    // --- directories ---

    pub fn entries(&self) -> Option<&RefCell<BTreeMap<Name, InodeRef>>> {
        match &self.kind {
            Kind::Dir(d) => Some(d),
            _ => None,
        }
    }
    /// Put an entry in a directory, replacing an existing one.
    pub fn link(self: &Rc<Self>, name: &[u8], node: &InodeRef) -> Result<Option<InodeRef>, i32> {
        let d = self.entries().ok_or(EPERM)?;
        if node.is_dir() {
            *node.parent.borrow_mut() = Rc::downgrade(self);
        }
        self.touch();
        Ok(d.borrow_mut().insert(name.into(), node.clone()))
    }
    pub fn unlink(&self, name: &[u8]) -> Option<InodeRef> {
        let r = self.entries()?.borrow_mut().remove(name);
        self.touch();
        r
    }

    // --- file contents ---

    fn pages(&self) -> Option<&RefCell<Pages>> {
        match &self.kind {
            Kind::File(p) => Some(p),
            _ => None,
        }
    }

    /// Frame with the contents of page `idx` (reference owned by the file).
    pub fn page_for_read(&self, idx: usize) -> Result<FrameId, PageErr> {
        if (idx * PAGE) as u64 >= self.size.get() {
            return Err(PageErr::Eof);
        }
        let Some(p) = self.pages() else { return Err(PageErr::Eof) };
        match p.borrow().0.get(idx) {
            None | Some(PageRef(0)) => Ok(ZERO),
            Some(PageRef(r)) if r & IMG != 0 => image().page(r & !IMG),
            Some(PageRef(f)) => Ok(*f),
        }
    }

    /// Same for a page that may be changed in place.
    pub fn page_for_write(&self, idx: usize, write: bool) -> Result<FrameId, PageErr> {
        if (idx * PAGE) as u64 >= self.size.get() {
            return Err(PageErr::Eof);
        }
        let _ = write;
        self.own_page(idx)
    }

    /// Make the page a frame of this file.
    fn own_page(&self, idx: usize) -> Result<FrameId, PageErr> {
        let Some(p) = self.pages() else { return Err(PageErr::Eof) };
        let mut p = p.borrow_mut();
        if p.0.len() <= idx {
            p.0.resize(idx + 1, PageRef(0));
        }
        let r = p.0[idx].0;
        let f = if r == 0 {
            pool().alloc_zeroed()
        } else if r & IMG != 0 {
            pool().alloc_copy(image().page(r & !IMG)?)
        } else {
            return Ok(r);
        };
        p.0[idx] = PageRef(f);
        Ok(f)
    }

    /// Read into a buffer; short only at the end of the file.
    pub fn read_at(&self, mut off: u64, buf: &mut [u8]) -> Result<usize, PageErr> {
        let mut n = 0;
        while n < buf.len() && off < self.size.get() {
            let o = off as usize % PAGE;
            let k = (buf.len() - n).min(PAGE - o).min((self.size.get() - off) as usize);
            let f = self.page_for_read((off / PAGE as u64) as usize)?;
            buf[n..n + k].copy_from_slice(&pool().slice(f)[o..o + k]);
            n += k;
            off += k as u64;
        }
        Ok(n)
    }

    pub fn read_all(&self) -> Result<Vec<u8>, PageErr> {
        let mut v = vec![0; self.size.get() as usize];
        self.read_at(0, &mut v)?;
        Ok(v)
    }

    /// Write within one page.
    pub fn write_page(&self, off: u64, data: &[u8]) -> Result<(), PageErr> {
        let (idx, o) = ((off / PAGE as u64) as usize, off as usize % PAGE);
        let f = self.own_page(idx)?;
        if pool().drop_code(f) {
            pool().flushes += 1;
        }
        pool().slice(f)[o..o + data.len()].copy_from_slice(data);
        let end = off + data.len() as u64;
        if end > self.size.get() {
            self.size.set(end);
        }
        Ok(())
    }

    pub fn write_all(&self, data: &[u8]) {
        for (i, d) in data.chunks(PAGE).enumerate() {
            let _ = self.write_page((i * PAGE) as u64, d);
        }
    }

    pub fn truncate(&self, size: u64) -> Result<(), PageErr> {
        let Some(p) = self.pages() else { return Ok(()) };
        if size < self.size.get() {
            let keep = size.div_ceil(PAGE as u64) as usize;
            let tail = size as usize % PAGE;
            if tail != 0 && p.borrow().0.get(keep - 1).is_some_and(|r| r.0 != 0) {
                let f = self.own_page(keep - 1)?;
                pool().slice(f)[tail..].fill(0);
            }
            let mut p = p.borrow_mut();
            if p.0.len() > keep {
                drop(Pages(p.0.split_off(keep)));
            }
        }
        self.size.set(size);
        self.touch();
        Ok(())
    }

    pub fn blocks(&self) -> u64 {
        self.pages().map_or(0, |p| p.borrow().0.iter().filter(|r| r.0 != 0).count() as u64 * 8)
    }
}

// --- index -------------------------------------------------------------------

pub const MAGIC: &[u8; 8] = b"WASMOS01";

struct Rd<'a>(&'a [u8]);
impl Rd<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        Some(self.take(n)?.to_vec())
    }
}

/// Build the directory tree from an image index (see `wasmos mkimage`).
///
/// Header: magic, pages per chunk, page count, entry count. Entry: mode, uid,
/// gid, first page (u32 each), mtime in seconds, size (u64), path, link target.
/// A regular file with a link target is a hard link.
pub fn load_index(data: &[u8]) -> Option<InodeRef> {
    let mut r = Rd(data);
    if r.take(8)? != MAGIC {
        return None;
    }
    let img = image();
    img.chunk_pages = r.u32()?;
    img.frames = vec![0; r.u32()? as usize];
    let n = r.u32()?;
    let root = Inode::dir(0o755);
    *root.parent.borrow_mut() = Rc::downgrade(&root);
    for _ in 0..n {
        let (mode, uid, gid, first) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        let (mtime, size) = (r.u64()?, r.u64()?);
        let (path, target) = (r.bytes()?, r.bytes()?);
        let (dir, name) = parent_of(&root, &path)?;
        let node = match mode & S_IFMT {
            S_IFDIR => match dir.entries()?.borrow().get(name) {
                Some(d) => d.clone(),
                None => Inode::dir(mode),
            },
            S_IFLNK => Inode::symlink(&target),
            S_IFREG if !target.is_empty() => {
                let (d, n) = parent_of(&root, &target)?;
                let t = d.entries()?.borrow().get(n)?.clone();
                t.nlink.set(t.nlink.get() + 1);
                dir.link(name, &t).ok()?;
                continue;
            }
            S_IFREG => {
                let f = Inode::file(mode);
                let np = size.div_ceil(PAGE as u64) as u32;
                f.pages()?.borrow_mut().0 = (first..first + np).map(|p| PageRef(p | IMG)).collect();
                f.size.set(size);
                f
            }
            _ => continue,
        };
        node.mode.set(mode);
        node.uid.set(uid);
        node.gid.set(gid);
        if name.is_empty() {
            continue;
        }
        dir.link(name, &node).ok()?;
        for t in [&node.mtime, &node.atime, &node.ctime] {
            t.set(mtime * 1_000_000_000);
        }
    }
    Some(root)
}

/// Directory and last component of an absolute path without symlinks.
/// Missing directories are created.
pub fn parent_of<'a>(root: &InodeRef, path: &'a [u8]) -> Option<(InodeRef, &'a [u8])> {
    let parts: Vec<&[u8]> = path.split(|b| *b == b'/').filter(|p| !p.is_empty() && *p != b".").collect();
    let Some((last, dirs)) = parts.split_last() else { return Some((root.clone(), b"")) };
    let mut d = root.clone();
    for p in dirs {
        let next = d.entries()?.borrow().get(*p).cloned();
        d = match next {
            Some(n) => n,
            None => {
                let n = Inode::dir(0o755);
                d.link(p, &n).ok()?;
                n
            }
        };
    }
    Some((d, last))
}

/// Absolute path of a directory.
pub fn dir_path(d: &InodeRef) -> Vec<u8> {
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut at = d.clone();
    loop {
        if let Kind::Proc(n) = &at.kind {
            parts.push(n.path());
            break;
        }
        let Some(p) = at.parent.borrow().upgrade() else { break };
        if Rc::ptr_eq(&p, &at) {
            break;
        }
        let name = p.entries().and_then(|e| e.borrow().iter().find(|(_, v)| Rc::ptr_eq(v, &at)).map(|(k, _)| k.to_vec()));
        match name {
            Some(n) => parts.push(n),
            None => break,
        }
        at = p;
    }
    if parts.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::new();
    for p in parts.iter().rev() {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    out
}
