//! Physical memory: a pool of reference-counted 4 KiB frames.
//!
//! The pool is one global, which the lock in `smp` protects. Each frame can
//! carry a table of decoded instructions. Since it hangs off the *physical*
//! frame, all processes that map the same library share the decoded code.

use crate::insn::CodePage;
use crate::smp::smp;

pub const PAGE: usize = 4096;
const CHUNK: usize = 256;
/// All that fits into 4 GB
const MAX_CHUNKS: usize = (1 << 20) / CHUNK;

pub type FrameId = u32;
/// Frame 0 is the shared, always-zero frame.
pub const ZERO: FrameId = 0;

pub struct Meta {
    pub rc: u32,
    pub code: Option<Box<CodePage>>,
}

pub struct Pool {
    chunks: Vec<*mut u8>,
    meta: Vec<Meta>,
    free: Vec<FrameId>,
    /// Dropped code tables, with a stamp of `Smp::retire`. Programs may still
    /// run from one.
    dead_code: Vec<(u64, Box<CodePage>)>,
    /// Goes up when address spaces have to forget all translations.
    pub flushes: u32,
    /// Memory that is not in frames, in units of frames.
    pub extra: usize,
    /// Frames that the VM may use in total.
    pub limit: usize,
    /// An allocation failed since the kernel looked last.
    pub oom: bool,
}

static mut POOL: Pool = Pool { chunks: Vec::new(), meta: Vec::new(), free: Vec::new(), dead_code: Vec::new(), flushes: 0, extra: 0, limit: usize::MAX, oom: false };

#[inline(always)]
pub fn pool() -> &'static mut Pool {
    // SAFETY: only used with the lock.
    unsafe { &mut *core::ptr::addr_of_mut!(POOL) }
}

impl Pool {
    pub fn code_pages(&mut self) -> impl Iterator<Item = &mut CodePage> {
        self.meta.iter_mut().filter_map(|m| m.code.as_deref_mut())
    }

    fn grow(&mut self) {
        let layout = std::alloc::Layout::from_size_align(CHUNK * PAGE, PAGE).unwrap();
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        if p.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        let first = (self.chunks.len() * CHUNK) as u32;
        self.chunks.push(p);
        for i in 0..CHUNK as u32 {
            self.meta.push(Meta { rc: 0, code: None });
            let id = first + CHUNK as u32 - 1 - i;
            if id != ZERO {
                self.free.push(id);
            }
        }
        if first == 0 {
            self.meta[0].rc = 1;
        }
    }

    /// New frame with undefined contents and a reference count of one.
    pub fn alloc_raw(&mut self) -> FrameId {
        if self.free.is_empty() {
            self.grow();
        }
        let id = self.free.pop().unwrap();
        self.meta[id as usize].rc = 1;
        id
    }

    /// `n` free frames in a row, at a multiple of `n`. Their contents stay
    /// undefined. Only takes new memory while there is less than the limit.
    pub fn alloc_run(&mut self, n: usize) -> Option<FrameId> {
        if n == 0 || CHUNK % n != 0 {
            return None;
        }
        let free = |m: &[Meta]| m.iter().all(|m| m.rc == 0);
        // Single frames come from the other end.
        let first = match self.meta.chunks_exact(n).rposition(free) {
            Some(i) => i * n,
            None if self.meta.len() + CHUNK <= self.limit => {
                self.grow();
                self.meta.len() - n
            }
            None => return None,
        };
        let run = first..first + n;
        self.free.retain(|f| !run.contains(&(*f as usize)));
        self.meta[run].iter_mut().for_each(|m| m.rc = 1);
        Some(first as u32)
    }

    pub fn alloc_zeroed(&mut self) -> FrameId {
        let id = self.alloc_raw();
        unsafe { core::ptr::write_bytes(self.ptr(id), 0, PAGE) };
        id
    }

    pub fn alloc_copy(&mut self, from: FrameId) -> FrameId {
        let id = self.alloc_raw();
        unsafe { core::ptr::copy_nonoverlapping(self.ptr(from), self.ptr(id), PAGE) };
        id
    }

    #[inline(always)]
    pub fn ptr(&self, id: FrameId) -> *mut u8 {
        unsafe { self.chunks.get_unchecked(id as usize / CHUNK).add((id as usize % CHUNK) * PAGE) }
    }

    pub fn slice(&self, id: FrameId) -> &'static mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr(id), PAGE) }
    }

    #[inline]
    pub fn meta(&mut self, id: FrameId) -> &mut Meta {
        &mut self.meta[id as usize]
    }

    #[inline]
    pub fn inc(&mut self, id: FrameId) {
        self.meta[id as usize].rc += 1;
    }

    #[inline]
    pub fn dec(&mut self, id: FrameId) {
        if id == ZERO {
            self.meta[0].rc = self.meta[0].rc.saturating_sub(1).max(1);
            return;
        }
        let m = &mut self.meta[id as usize];
        debug_assert!(m.rc > 0);
        m.rc -= 1;
        if m.rc == 0 {
            m.code = None;
            self.free.push(id);
        }
    }

    /// Forget the decoded code of a frame. Returns true if there was any.
    pub fn drop_code(&mut self, id: FrameId) -> bool {
        match self.meta[id as usize].code.take() {
            Some(c) => {
                self.dead_code.push((smp().retire(), c));
                true
            }
            None => false,
        }
    }

    /// Frames' worth of memory that is free once all others have come back
    pub fn coming(&self) -> usize {
        self.dead_code.len() * (size_of::<CodePage>() / PAGE)
    }

    /// Free what nobody can use any more.
    pub fn reap(&mut self) {
        if !self.dead_code.is_empty() {
            let safe = smp().safe();
            self.dead_code.retain(|(stamp, _)| *stamp >= safe);
        }
    }

    pub fn init(&mut self) {
        if self.chunks.is_empty() {
            // Programs look there without the lock, so it must never move.
            self.chunks.reserve(MAX_CHUNKS);
            self.grow();
        }
    }

    /// Free decoded code; it is made again when it runs. No pointers to it may
    /// be left in code TLBs.
    /// `pinned` keeps the code that was there at the last `pin_code`.
    pub fn drop_all_code(&mut self, pinned: bool) {
        for m in &mut self.meta {
            if m.code.as_ref().is_some_and(|c| !(pinned && c.pinned)) {
                if let (true, Some(c)) = (pinned, &mut m.code) {
                    // Zeros take no space in a snapshot.
                    c.slots.fill(crate::insn::UNDECODED);
                }
                if let Some(c) = m.code.take() {
                    self.dead_code.push((smp().retire(), c));
                }
            }
        }
        self.reap();
    }

    pub fn pin_code(&mut self) {
        for c in self.meta.iter_mut().filter_map(|m| m.code.as_mut()) {
            c.pinned = true;
        }
    }

    /// Clear free frames so that a snapshot can leave them out.
    pub fn scrub(&mut self) {
        for id in &self.free {
            let page = self.slice(*id);
            // A look at it costs no memory of its own.
            // SAFETY: all bits are valid.
            if unsafe { page.align_to::<u128>().1 }.iter().any(|v| *v != 0) {
                page.fill(0);
            }
        }
    }

    /// Is there no memory left for the guest?
    #[inline]
    pub fn full(&self) -> bool {
        self.used() + self.extra >= self.limit
    }

    pub fn used(&self) -> usize {
        self.meta.len() - self.free.len()
    }
    pub fn total(&self) -> usize {
        self.meta.len()
    }
}
