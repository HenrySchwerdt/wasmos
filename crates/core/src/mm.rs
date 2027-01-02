//! Virtual memory of one process: mappings, page table, software TLB.

use crate::frames::{pool, FrameId, PAGE, ZERO};
use crate::fs::{InodeRef, PageErr};
use crate::jit::jit;
use crate::insn::{decode, fuse, CodePage, Insn, Op, PAGE_END, SLOTS, UNDECODED};
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

pub const TLB_SIZE: usize = 2048;
pub const TLB_MASK: u64 = TLB_SIZE as u64 - 1;
pub const CTLB_SIZE: usize = 1024;
pub const CTLB_MASK: u64 = CTLB_SIZE as u64 - 1;
const PM: u64 = PAGE as u64 - 1;
/// Top of user space with Sv39.
pub const TASK_SIZE: u64 = 0x40_0000_0000;
const MMAP_TOP: u64 = 0x3f_0000_0000;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;

/// Why a memory access could not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    /// Invalid access: SIGSEGV at this address.
    Segv(u64),
    /// Access past the end of a mapped file: SIGBUS.
    Bus(u64),
    /// The base image chunk is not loaded yet. Retry after it arrives.
    Chunk(u32),
    /// The VM is at its memory limit. Retry after the kernel made room.
    Oom,
    /// Illegal instruction.
    Ill,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct TlbEntry {
    /// Page address, or 1 if the entry is empty.
    pub tag: u64,
    /// host address = add + guest address (wrapping)
    pub add: usize,
}
const EMPTY: TlbEntry = TlbEntry { tag: 1, add: 0 };

#[derive(Clone, Copy)]
#[repr(C)]
pub struct CTlbEntry {
    pub tag: u64,
    pub base: *const Insn,
}
const CEMPTY: CTlbEntry = CTlbEntry { tag: 1, base: core::ptr::null() };

#[derive(Default, Clone, Copy)]
pub struct VpnHash(u64);
impl Hasher for VpnHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!()
    }
    fn write_u64(&mut self, v: u64) {
        let h = v.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = h ^ (h >> 32);
    }
}

#[derive(Clone, Copy)]
struct Pte {
    frame: FrameId,
    /// May be written without a copy.
    w: bool,
    /// The mapping allows reads.
    r: bool,
    /// The mapping allows writes, and nobody else sees them: no copy is
    /// needed, and there is no decoded code.
    direct: bool,
    /// Its decoded code, if the first is the same as `flushes`
    code: (u32, *const Insn),
}

#[derive(Clone)]
pub struct Vma {
    pub end: u64,
    pub prot: u32,
    pub shared: bool,
    pub file: Option<(InodeRef, u64)>,
    pub name: &'static str,
}

/// Compiled code finds the TLBs at fixed offsets.
pub struct Mm {
    pub tlb_r: [TlbEntry; TLB_SIZE],
    pub tlb_w: [TlbEntry; TLB_SIZE],
    pub ctlb: [CTlbEntry; CTLB_SIZE],
    pt: HashMap<u64, Pte, BuildHasherDefault<VpnHash>>,
    pub vmas: BTreeMap<u64, Vma>,
    pub brk_start: u64,
    pub brk: u64,
    /// A page got a new frame; compiled code must not use old translations.
    pub stale: bool,
    /// Decoded code went away through a write of this program.
    pub dropped: bool,
    /// It runs without the lock.
    pub free: bool,
    /// Has shared memory that can be written.
    pub shared: bool,
    /// Who ran here last
    pub last_tid: i32,
    flushes: u32,
}

/// The lock while it exists, see `Mm::guard`.
pub struct Guard(Option<*mut Mm>);
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(mm) = self.0 {
            // SAFETY: made from the address space that this CPU runs.
            unsafe { (*mm).free = true };
            crate::smp::unlock();
        }
    }
}

impl Mm {
    pub fn new() -> Mm {
        pool().extra += size_of::<Mm>() / PAGE;
        Mm {
            tlb_r: [EMPTY; TLB_SIZE],
            tlb_w: [EMPTY; TLB_SIZE],
            ctlb: [CEMPTY; CTLB_SIZE],
            pt: HashMap::default(),
            vmas: BTreeMap::new(),
            brk_start: 0,
            brk: 0,
            stale: false,
            dropped: false,
            free: false,
            shared: false,
            last_tid: 0,
            flushes: 0,
        }
    }

    /// Hold the lock, if the program runs without it.
    #[inline(always)]
    pub fn guard(&mut self) -> Guard {
        if !self.free {
            return Guard(None);
        }
        crate::smp::lock();
        self.free = false;
        Guard(Some(self))
    }

    /// A program is about to run here.
    pub fn begin(&mut self) {
        if self.flushes != pool().flushes {
            self.flushes = pool().flushes;
            self.flush_tlb();
        }
        self.dropped = false;
    }

    pub fn flush_tlb(&mut self) {
        self.tlb_r.fill(EMPTY);
        self.tlb_w.fill(EMPTY);
        self.ctlb.fill(CEMPTY);
    }

    fn flush_range(&mut self, start: u64, end: u64) {
        if (end - start) >> 12 > 128 {
            return self.flush_tlb();
        }
        for va in (start..end).step_by(PAGE) {
            self.flush_page(va);
        }
    }

    /// Copy-on-write duplicate for fork.
    pub fn fork(&mut self) -> Mm {
        let p = pool();
        let mut n = Mm::new();
        n.vmas = self.vmas.clone();
        n.brk_start = self.brk_start;
        n.brk = self.brk;
        n.shared = self.shared;
        n.pt.reserve(self.pt.len());
        // Shared mappings keep their write permission.
        let shared: Vec<(u64, u64)> = self.vmas.iter().filter(|(_, v)| v.shared).map(|(s, v)| (s >> 12, v.end >> 12)).collect();
        for (vpn, pte) in self.pt.iter_mut() {
            p.inc(pte.frame);
            pte.direct = false;
            if pte.w && !shared.iter().any(|(s, e)| vpn >= s && vpn < e) {
                pte.w = false;
            }
            n.pt.insert(*vpn, *pte);
        }
        self.tlb_w.fill(EMPTY);
        // The same pages are there, so what is known about them stays right.
        n.tlb_r = self.tlb_r;
        n.ctlb = self.ctlb;
        n.flushes = self.flushes;
        n
    }

    pub fn vma_at(&self, va: u64) -> Option<(u64, &Vma)> {
        let (s, v) = self.vmas.range(..=va).next_back()?;
        (va < v.end).then_some((*s, v))
    }

    /// Frames that only this address space uses.
    pub fn own_pages(&self) -> usize {
        let p = pool();
        self.pt.values().filter(|e| p.meta(e.frame).rc == 1).count()
    }

    pub fn rss_pages(&self) -> usize {
        self.pt.len()
    }

    // --- mapping -----------------------------------------------------------

    /// Split mappings so that `at` is a boundary.
    fn split(&mut self, at: u64) {
        let Some((s, v)) = self.vma_at(at) else { return };
        if s == at {
            return;
        }
        let mut hi = v.clone();
        if let Some((_, off)) = &mut hi.file {
            *off += at - s;
        }
        self.vmas.get_mut(&s).unwrap().end = at;
        self.vmas.insert(at, hi);
    }

    fn drop_pages(&mut self, start: u64, end: u64) {
        let (s, e) = (start >> 12, end >> 12);
        let p = pool();
        if (e - s) as usize <= self.pt.len() {
            for vpn in s..e {
                if let Some(pte) = self.pt.remove(&vpn) {
                    p.dec(pte.frame);
                }
            }
        } else {
            self.pt.retain(|vpn, pte| {
                let gone = *vpn >= s && *vpn < e;
                if gone {
                    p.dec(pte.frame);
                }
                !gone
            });
        }
        self.flush_range(start, end);
    }

    pub fn unmap(&mut self, start: u64, end: u64) {
        self.split(start);
        self.split(end);
        let keys: Vec<u64> = self.vmas.range(start..end).map(|(k, _)| *k).collect();
        for k in &keys {
            self.vmas.remove(k);
        }
        if !keys.is_empty() {
            self.drop_pages(start, end);
        }
    }

    /// Discard the contents of private pages (MADV_DONTNEED).
    pub fn discard(&mut self, start: u64, end: u64) {
        self.drop_pages(start, end);
    }

    pub fn find_free(&self, len: u64) -> Option<u64> {
        let mut top = MMAP_TOP;
        for (s, v) in self.vmas.range(..MMAP_TOP).rev() {
            if v.end <= top && top - v.end >= len {
                return Some(top - len);
            }
            top = top.min(*s);
        }
        (top >= len + 0x10000).then(|| top - len)
    }

    /// Map a range and replace whatever was there.
    pub fn map(&mut self, start: u64, len: u64, vma: Vma) {
        let end = start + len;
        self.unmap(start, end);
        self.shared |= vma.shared && vma.prot & PROT_WRITE != 0;
        // Merge with an adjacent anonymous mapping to keep the tree small.
        if vma.file.is_none() && !vma.shared {
            if let Some((_, prev)) = self.vmas.range_mut(..start).next_back() {
                if prev.end == start && prev.file.is_none() && !prev.shared && prev.prot == vma.prot && prev.name == vma.name {
                    prev.end = end;
                    return;
                }
            }
        }
        self.vmas.insert(start, Vma { end, ..vma });
    }

    pub fn is_free(&self, start: u64, end: u64) -> bool {
        !self.vmas.range(..end).next_back().is_some_and(|(_, v)| v.end > start)
    }

    /// Returns false if part of the range is not mapped.
    pub fn protect(&mut self, start: u64, end: u64, prot: u32) -> bool {
        self.split(start);
        self.split(end);
        let mut at = start;
        for (s, v) in self.vmas.range_mut(start..end) {
            if *s != at {
                break;
            }
            v.prot = prot;
            self.shared |= v.shared && prot & PROT_WRITE != 0;
            at = v.end;
        }
        let (s, e) = (start >> 12, at.min(end) >> 12);
        if (e - s) as usize <= self.pt.len() {
            for vpn in s..e {
                if let Some(pte) = self.pt.get_mut(&vpn) {
                    pte.r = prot & 7 != 0;
                    (pte.direct, pte.code.1) = (false, core::ptr::null());
                }
            }
        } else {
            for (vpn, pte) in self.pt.iter_mut() {
                if (s..e).contains(vpn) {
                    pte.r = prot & 7 != 0;
                    (pte.direct, pte.code.1) = (false, core::ptr::null());
                }
            }
        }
        self.flush_range(start, end);
        at >= end
    }

    /// Move a mapping to another address (mremap).
    pub fn relocate(&mut self, old: u64, old_len: u64, new: u64, new_len: u64) {
        self.split(old);
        self.split(old + old_len);
        let Some(v) = self.vmas.get(&old).cloned() else { return };
        self.unmap(new, new + new_len);
        let keys: Vec<u64> = self.vmas.range(old..old + old_len).map(|(k, _)| *k).collect();
        for k in keys {
            self.vmas.remove(&k);
        }
        self.vmas.insert(new, Vma { end: new + new_len, ..v });
        for i in 0..(old_len.min(new_len) >> 12) {
            if let Some(p) = self.pt.remove(&((old >> 12) + i)) {
                self.pt.insert((new >> 12) + i, p);
            }
        }
        self.drop_pages(old, old + old_len);
    }

    // --- faults ------------------------------------------------------------

    /// Make a page present and return its frame.
    fn fault(&mut self, va: u64, need: u32) -> Result<FrameId, Trap> {
        let vpn = va >> 12;
        let write = need == PROT_WRITE;
        if need == PROT_READ {
            if let Some(pte) = self.pt.get(&vpn).filter(|p| p.r) {
                return Ok(pte.frame);
            }
        }
        let Some((start, vma)) = self.vma_at(va) else { return Err(Trap::Segv(va)) };
        // Readable, executable and writable imply readable, like on hardware
        // without execute-only pages.
        let ok = match need {
            PROT_READ => vma.prot & 7 != 0,
            n => vma.prot & n != 0,
        };
        if !ok {
            return Err(Trap::Segv(va));
        }
        let p = pool();
        let (shared, can_write) = (vma.shared, vma.prot & PROT_WRITE != 0);
        let file = vma.file.clone();
        if let Some(pte) = self.pt.get(&vpn).copied() {
            if !write || pte.w {
                return Ok(pte.frame);
            }
            if p.meta(pte.frame).rc == 1 && pte.frame != ZERO {
                self.pt.get_mut(&vpn).unwrap().w = true;
                return Ok(pte.frame);
            }
            if !shared {
                if p.full() {
                    p.oom = true;
                    return Err(Trap::Oom);
                }
                let n = if pte.frame == ZERO { p.alloc_zeroed() } else { p.alloc_copy(pte.frame) };
                p.dec(pte.frame);
                self.pt.insert(vpn, Pte { frame: n, w: true, r: true, direct: false, code: (0, core::ptr::null()) });
                self.flush_page(va);
                self.stale = true;
                return Ok(n);
            }
            // Shared and not writable yet: fall through to get the file page.
            self.pt.remove(&vpn);
            p.dec(pte.frame);
            self.stale = true;
        }
        if (write || shared) && p.full() {
            p.oom = true;
            return Err(Trap::Oom);
        }
        let pte = match &file {
            Some((ino, off)) => {
                let idx = ((va & !PM) - start + off) >> 12;
                if shared {
                    let f = match ino.page_for_write(idx as usize, can_write) {
                        Ok(f) => f,
                        Err(PageErr::Chunk(c)) => return Err(Trap::Chunk(c)),
                        Err(PageErr::Eof) => return Err(Trap::Bus(va)),
                    };
                    p.inc(f);
                    Pte { frame: f, w: can_write, r: true, direct: false, code: (0, core::ptr::null()) }
                } else {
                    let f = match ino.page_for_read(idx as usize) {
                        Ok(f) => f,
                        Err(PageErr::Chunk(c)) => return Err(Trap::Chunk(c)),
                        Err(PageErr::Eof) => return Err(Trap::Bus(va)),
                    };
                    if write {
                        Pte { frame: p.alloc_copy(f), w: true, r: true, direct: false, code: (0, core::ptr::null()) }
                    } else {
                        p.inc(f);
                        Pte { frame: f, w: false, r: true, direct: false, code: (0, core::ptr::null()) }
                    }
                }
            }
            None if write || shared => Pte { frame: p.alloc_zeroed(), w: true, r: true, direct: false, code: (0, core::ptr::null()) },
            None => {
                p.inc(ZERO);
                Pte { frame: ZERO, w: false, r: true, direct: false, code: (0, core::ptr::null()) }
            }
        };
        self.pt.insert(vpn, pte);
        self.flush_page(va);
        Ok(pte.frame)
    }

    fn flush_page(&mut self, va: u64) {
        let i = ((va >> 12) & TLB_MASK) as usize;
        self.tlb_r[i] = EMPTY;
        self.tlb_w[i] = EMPTY;
        self.ctlb[((va >> 12) & CTLB_MASK) as usize] = CEMPTY;
    }

    /// Host pointer for a byte that will be read.
    #[inline]
    pub fn rptr(&mut self, va: u64) -> Result<*mut u8, Trap> {
        let page = va & !PM;
        let i = ((va >> 12) & TLB_MASK) as usize;
        if self.tlb_r[i].tag != page {
            // Pages that are there need no lock: others do not change them.
            let f = match self.pt.get(&(va >> 12)) {
                Some(pte) if pte.r => pte.frame,
                _ => {
                    let _g = self.guard();
                    self.fault(va, PROT_READ)?
                }
            };
            self.tlb_r[i] = TlbEntry { tag: page, add: (pool().ptr(f) as usize).wrapping_sub(page as usize) };
        }
        Ok(self.tlb_r[i].add.wrapping_add(va as usize) as *mut u8)
    }

    /// Host pointer for a byte that will be written.
    #[inline]
    pub fn wptr(&mut self, va: u64) -> Result<*mut u8, Trap> {
        let page = va & !PM;
        let i = ((va >> 12) & TLB_MASK) as usize;
        if self.tlb_w[i].tag != page {
            let f = match self.pt.get(&(va >> 12)) {
                Some(pte) if pte.direct => pte.frame,
                _ => self.first_write(va)?,
            };
            self.tlb_w[i] = TlbEntry { tag: page, add: (pool().ptr(f) as usize).wrapping_sub(page as usize) };
            // The frame may have changed under a read entry (copy on write).
            self.tlb_r[i] = self.tlb_w[i];
        }
        Ok(self.tlb_w[i].add.wrapping_add(va as usize) as *mut u8)
    }

    #[cold]
    #[inline(never)]
    fn first_write(&mut self, va: u64) -> Result<FrameId, Trap> {
        let _g = self.guard();
        let f = self.fault(va, PROT_WRITE)?;
        if pool().drop_code(f) {
            self.dropped = true;
            self.ctlb.fill(CEMPTY);
            if self.shared {
                // The page may be at other places, too.
                pool().flushes += 1;
            }
        }
        let pte = self.pt.get_mut(&(va >> 12)).unwrap();
        pte.code.1 = core::ptr::null();
        pte.direct = !self.shared;
        Ok(f)
    }

    #[cold]
    #[inline(never)]
    pub fn load_slow(&mut self, va: u64, size: usize) -> Result<u64, Trap> {
        let mut b = [0u8; 8];
        self.read(va, &mut b[..size])?;
        Ok(u64::from_le_bytes(b))
    }

    #[cold]
    #[inline(never)]
    pub fn store_slow(&mut self, va: u64, val: u64, size: usize) -> Result<(), Trap> {
        self.write(va, &val.to_le_bytes()[..size])
    }

    pub fn read(&mut self, mut va: u64, mut out: &mut [u8]) -> Result<(), Trap> {
        while !out.is_empty() {
            let n = out.len().min(PAGE - (va & PM) as usize);
            let p = self.rptr(va)?;
            unsafe { core::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), n) };
            out = &mut out[n..];
            va = va.wrapping_add(n as u64);
        }
        Ok(())
    }

    /// Check that a range can be written, so that `write` cannot fail later.
    pub fn prepare_write(&mut self, va: u64, len: usize) -> Result<(), Trap> {
        let mut a = va & !PM;
        while len > 0 && a < va.saturating_add(len as u64) {
            self.wptr(a.max(va))?;
            a += PAGE as u64;
        }
        Ok(())
    }

    pub fn write(&mut self, mut va: u64, mut src: &[u8]) -> Result<(), Trap> {
        if (va & PM) as usize + src.len() > PAGE {
            self.prepare_write(va, src.len())?;
        }
        while !src.is_empty() {
            let n = src.len().min(PAGE - (va & PM) as usize);
            let p = self.wptr(va)?;
            unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), p, n) };
            src = &src[n..];
            va = va.wrapping_add(n as u64);
        }
        Ok(())
    }

    pub fn r64(&mut self, va: u64) -> Result<u64, Trap> {
        let mut b = [0; 8];
        self.read(va, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    pub fn r32(&mut self, va: u64) -> Result<u32, Trap> {
        let mut b = [0; 4];
        self.read(va, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    pub fn w64(&mut self, va: u64, v: u64) -> Result<(), Trap> {
        self.write(va, &v.to_le_bytes())
    }
    pub fn w32(&mut self, va: u64, v: u32) -> Result<(), Trap> {
        self.write(va, &v.to_le_bytes())
    }
    pub fn bytes(&mut self, va: u64, len: usize) -> Result<Vec<u8>, Trap> {
        let mut v = vec![0; len];
        self.read(va, &mut v)?;
        Ok(v)
    }
    pub fn cstr(&mut self, mut va: u64) -> Result<Vec<u8>, Trap> {
        let mut out = Vec::new();
        loop {
            let p = self.rptr(va)?;
            let n = PAGE - (va & PM) as usize;
            let s = unsafe { core::slice::from_raw_parts(p, n) };
            if let Some(i) = s.iter().position(|b| *b == 0) {
                out.extend_from_slice(&s[..i]);
                return Ok(out);
            }
            out.extend_from_slice(s);
            va += n as u64;
        }
    }

    // --- code --------------------------------------------------------------

    /// Slot table of the code page that holds `va`.
    #[cold]
    #[inline(never)]
    pub fn code_page(&mut self, va: u64) -> Result<*const Insn, Trap> {
        let base = match self.pt.get(&(va >> 12)) {
            // Others may drop it, but not free it while this program runs.
            Some(pte) if !pte.code.1.is_null() && pte.code.0 == self.flushes => pte.code.1,
            _ => self.first_fetch(va)?,
        };
        self.ctlb[((va >> 12) & CTLB_MASK) as usize] = CTlbEntry { tag: va & !PM, base };
        Ok(base)
    }

    fn first_fetch(&mut self, va: u64) -> Result<*const Insn, Trap> {
        let _g = self.guard();
        let f = self.fault(va, PROT_EXEC)?;
        let p = pool();
        let raw = p.ptr(f) as *const u8;
        let m = p.meta(f);
        if m.code.is_none() {
            let mut c = Box::new(CodePage { slots: [UNDECODED; SLOTS + 2], raw, hash: hash(raw), jit: Default::default(), pinned: false });
            c.slots[SLOTS] = PAGE_END;
            c.slots[SLOTS + 1] = PAGE_END;
            m.code = Some(c);
            p.extra += size_of::<CodePage>() / PAGE;
            // Later writes must take the slow path to drop the decoded code.
            for e in &mut self.tlb_w {
                if e.add.wrapping_add(e.tag as usize) == raw as usize {
                    *e = EMPTY;
                }
            }
        }
        let page = p.meta(f).code.as_mut().unwrap();
        jit().enter(page);
        let base = page.slots.as_ptr();
        let pte = self.pt.get_mut(&(va >> 12)).unwrap();
        pte.direct = false;
        pte.code = (self.flushes, base);
        Ok(base)
    }

    /// Instruction that crosses into the next page.
    pub fn fetch_cross(&mut self, va: u64) -> Result<Insn, Trap> {
        let mut b = [0u8; 2];
        self.read(va, &mut b)?;
        let lo = u16::from_le_bytes(b) as u32;
        self.code_page(va + 2)?;
        self.read(va + 2, &mut b)?;
        Ok(decode(lo | (u16::from_le_bytes(b) as u32) << 16, None))
    }
}

/// Of the contents of a page.
fn hash(raw: *const u8) -> u64 {
    let mut h = [1u64, 2, 3, 4];
    for i in 0..PAGE / 8 {
        // SAFETY: a frame has that many bytes and is aligned.
        let v = unsafe { (raw as *const u64).add(i).read() };
        h[i & 3] = (h[i & 3] ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(31);
    }
    h.iter().fold(0, |a, v| (a ^ v ^ (v >> 29)).wrapping_mul(0xbf58_476d_1ce4_e5b9).rotate_left(27))
}

/// Decode the slot `i` of a code page, and what is sure to run after it: the
/// JIT takes decoded code for code that ran.
///
/// # Safety
/// As `decode_slot`
#[cold]
#[inline(never)]
pub unsafe fn decode_run(base: *const Insn, mut i: usize) {
    let raw = (*(base as *const CodePage)).raw;
    let len = |i: usize| if (raw.add(i * 2) as *const u16).read() & 3 == 3 { 2 } else { 1 };
    for _ in 0..32 {
        if i >= SLOTS || (*base.add(i)).op != Op::Undecoded {
            return;
        }
        decode_slot(base, i);
        use Op::*;
        match (*base.add(i)).op {
            J | Jal | JalFar | CallFar | Jalr | Ret | Ecall | Ebreak | Illegal | Cross | PageEnd => return,
            Beq | Bne | Blt | Bge | Bltu | Bgeu | BeqFar | BneFar | BltFar | BgeFar | BltuFar | BgeuFar | AddiBne => return,
            PcRel | LdPcRel | SlliSrli => i += len(i),
            _ => {}
        }
        if i < SLOTS {
            i += len(i);
        }
    }
}

/// Decode the slot `i` of a code page in place.
///
/// # Safety
/// `base` must be the slot table of a live `CodePage`.
#[cold]
#[inline(never)]
pub unsafe fn decode_slot(base: *const Insn, i: usize) {
    let page = &mut *(base as *mut CodePage);
    if page.slots[i].op != Op::Undecoded {
        return;
    }
    let raw = page.raw;
    let fetch = |i: usize| -> Option<Insn> {
        if i >= SLOTS {
            return None;
        }
        let lo = (raw.add(i * 2) as *const u16).read() as u32;
        if lo & 3 == 3 {
            if i == SLOTS - 1 {
                return None;
            }
            let hi = (raw.add(i * 2 + 2) as *const u16).read() as u32;
            Some(decode(lo | hi << 16, Some(i as u32 * 2)))
        } else {
            Some(decode(lo, Some(i as u32 * 2)))
        }
    };
    let insn = match fetch(i) {
        None => Insn { op: Op::Cross, ..PAGE_END },
        Some(a) => {
            let len = if (raw.add(i * 2) as *const u16).read() & 3 == 3 { 2 } else { 1 };
            fetch(i + len).and_then(|b| fuse(a, b, (i + len) as u32 * 2)).unwrap_or(a)
        }
    };
    page.slots[i].put(insn);
}

impl Drop for Mm {
    fn drop(&mut self) {
        let p = pool();
        p.extra -= size_of::<Mm>() / PAGE;
        for (_, pte) in self.pt.drain() {
            p.dec(pte.frame);
        }
    }
}
