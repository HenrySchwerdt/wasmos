//! Just-in-time compiler: hot guest code to WebAssembly.
//!
//! The unit is a region: what has been executed so far and is reachable from
//! one entry point by direct jumps and calls, over a few pages. Guest registers
//! are wasm locals while a region runs. Compiled code hangs off the decoded
//! page like the slots do, so processes share it and it dies with the page: the
//! slot of the entry point is replaced by `Op::Jit`, which holds the function's
//! table index. Another process may have something else in the neighbouring
//! pages, so a region checks each of them when it first gets there.
//!
//! Regions know pages by a hash of their contents and by distance only, so they
//! work wherever the same code is mapped, also in other VMs. `export` turns
//! what was recorded into one module, and `ready` makes a VM use it: a page
//! gets its regions as soon as it runs, without any warming up.
//!
//! The control-flow graph is turned into wasm blocks and loops by walking the
//! dominator tree (Ramsey, "Beyond Relooper"). Edges that would make it
//! irreducible leave the region instead.

use crate::frames::{pool, PAGE};
use crate::insn::{decode, CodePage, Insn, Op, SLOTS};
use crate::interp::Cpu;
use crate::mm::{decode_slot, CTlbEntry, Mm, TlbEntry, CTLB_MASK, TLB_MASK};
use crate::smp::smp;
use crate::{fp, vector};
use std::collections::{BTreeMap, BTreeSet};
use std::mem::{offset_of, size_of};

/// Increase it when regions change in a way that `abi` does not notice.
const VERSION: usize = 6;
/// Instructions per region.
const MAX_INSNS: usize = 300;
const MAX_PAGES: usize = 12;
/// Functions up to this many instructions are copied into their callers.
const SHORT: usize = 40;
/// Jump targets with less than this part of the threshold are left out.
const HOT: u16 = 6;
/// Bytes that a group of accesses covers at most.
const GROUP: i64 = 1024;
/// The same when it gets larger for an access that may not happen
const FAR: i64 = 256;
/// Pages that loops remember, by base register.
const MAX_SPOTS: usize = 12;
/// Known return points that a `ret` compares with.
const MAX_SITES: usize = 8;
pub const HEAT: usize = 1 << 13;
const TARGETS: usize = 1 << 11;
/// Regions per module; more per module means less overhead.
const BATCH: usize = 24;
/// Nanoseconds that regions wait for others at most.
const WAIT: u64 = 20_000_000;
/// See `Jit::ready`.
const OWN: u16 = 1 << 15;
/// Marks a slot that is queued or cannot be compiled.
const NO_FUNC: u32 = u32::MAX;

/// Installs a module: its bytes and the table size that it needs.
pub type Install = fn(&[u8], u32) -> Installed;
pub enum Installed {
    Failed,
    /// This CPU can run it.
    Now,
    /// The host compiles it while the guest goes on, see `Smp`.
    Later,
}

/// Why a region ended
#[derive(PartialEq, Eq)]
pub enum Miss {
    None,
    /// It had no translation for memory; now there is one.
    Filled,
    /// It wanted to use memory in two pages at once.
    Crossed,
}

struct Queued {
    page: u64,
    slot: u16,
    index: u32,
    code: Vec<u8>,
}

pub struct Jit {
    install: Option<Install>,
    threshold: u16,
    tail: bool,
    /// relaxed_madd is a fused multiply-add here
    fma: bool,
    pub heat: [u16; HEAT],
    /// Where indirect jumps went last: slot address, target.
    targets: [(usize, u64); TARGETS],
    queue: Vec<Queued>,
    /// When the first one in the queue came; 0 if not known yet.
    since: u64,
    pages: BTreeMap<u64, *mut CodePage>,
    next_page: u64,
    next_index: u32,
    free: Vec<u32>,
    /// Given up, but others may still jump there: stamp of `Smp::retire`, index
    late: Vec<(u64, u32)>,
    /// Linked by this CPU, but not by all yet: number of the module, region
    pending: Vec<(u32, Queued)>,
    pub regions: u32,
    pub modules: u32,
    /// Keep the code of all regions for `export`.
    pub record: bool,
    recorded: BTreeMap<(u64, u16), Vec<u8>>,
    /// Regions that were compiled in advance: page contents, slot, and the
    /// number of the region, counted from table index `ready_base`.
    ready: Vec<(u64, u16, u32)>,
    ready_base: u32,
    /// From this one on, they were made for what runs here.
    ready_own: u32,
    /// What the host calls this list, 0 if there is none
    ready_id: u32,
    /// Changes with `ready`; pages remember which they have seen.
    epoch: u32,
}

/// Turns in a page before its code from elsewhere is replaced
const SAMPLES: u32 = 20;
static mut JIT: Jit = Jit {
    install: None,
    threshold: 0,
    tail: false,
    fma: false,
    heat: [0; HEAT],
    targets: [(0, 0); TARGETS],
    queue: Vec::new(),
    since: 0,
    pages: BTreeMap::new(),
    next_page: 1,
    next_index: 0,
    free: Vec::new(),
    late: Vec::new(),
    pending: Vec::new(),
    regions: 0,
    modules: 0,
    record: false,
    recorded: BTreeMap::new(),
    ready: Vec::new(),
    ready_base: 0,
    ready_own: 0,
    ready_id: 0,
    epoch: 0,
};

#[inline(always)]
pub fn jit() -> &'static mut Jit {
    // SAFETY: used with the lock, except for counters and hints.
    unsafe { &mut *core::ptr::addr_of_mut!(JIT) }
}

/// What a code page remembers about its compiled regions.
#[derive(Default)]
pub struct PageJit {
    id: u64,
    /// slot -> original instruction, table index
    entries: BTreeMap<u16, (Insn, u32)>,
    epoch: u32,
    /// How often time ran out here, while it had code from elsewhere.
    samples: u32,
    /// Accesses whose group kept crossing a page boundary.
    cuts: BTreeMap<u16, Cuts>,
}

#[derive(Default)]
struct Cuts {
    /// Offsets from the base register where groups end.
    at: Vec<i32>,
    last: i32,
    count: u32,
}

impl Drop for PageJit {
    fn drop(&mut self) {
        pool().extra -= size_of::<CodePage>() / PAGE;
        if self.id != 0 {
            let j = jit();
            j.pages.remove(&self.id);
            for (_, f) in self.entries.values() {
                j.release(*f);
            }
        }
    }
}

/// Different if code of one build does not work in another.
fn abi() -> u64 {
    let mut h = 0u64;
    for v in [
        VERSION,
        size_of::<CTlbEntry>(),
        size_of::<TlbEntry>(),
        CTLB_MASK as usize,
        TLB_MASK as usize,
        offset_of!(Mm, ctlb),
        offset_of!(Mm, tlb_r),
        offset_of!(Mm, tlb_w),
        offset_of!(Cpu, pc),
        offset_of!(Cpu, x),
        offset_of!(Cpu, f),
        offset_of!(CodePage, hash),
        offset_of!(Cpu, last),
        offset_of!(Cpu, wanted),
        Op::Jit as usize,
        Op::Fp as usize,
        Op::VArith as usize,
    ] {
        h = (h ^ v as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    }
    h
}

type Region = extern "C" fn(*mut Cpu, i32, u64, *mut Mm) -> i32;

impl Jit {
    #[inline(always)]
    pub fn enabled(&self) -> bool {
        self.install.is_some()
    }

    /// Forget all code that was compiled here, before a snapshot. What was
    /// compiled in advance is the same everywhere, so it stays.
    pub fn suspend(&mut self) {
        let ready = self.ready_base..self.ready_base + self.ready.len() as u32;
        self.pages.retain(|_, p| {
            // SAFETY: `PageJit::drop` removes pages that are gone.
            let p = unsafe { &mut **p };
            let slots = &mut p.slots;
            p.jit.entries.retain(|slot, (insn, f)| {
                let keep = ready.contains(f);
                if !keep && *f != NO_FUNC {
                    slots[*slot as usize].put(*insn);
                }
                keep
            });
            if p.jit.entries.is_empty() {
                p.jit.id = 0;
            }
            p.jit.id != 0
        });
        self.queue.clear();
        self.pending.clear();
        self.late.clear();
        self.free.clear();
        self.install = None;
    }

    /// Start with a function table that is free from `table` on. After
    /// `suspend`, the list `ready` may still be there, for regions from `base`
    /// on; that returns true. Otherwise this forgets all compiled code, so it
    /// makes any snapshot usable.
    pub fn enable(&mut self, install: Option<Install>, tail: bool, fma: bool, threshold: u16, table: u32, ready: u32, base: u32) -> bool {
        let same = ready != 0 && (ready, base) == (self.ready_id, self.ready_base) && self.install.is_none();
        if !same {
            self.reset();
        }
        self.next_index = table;
        self.install = install;
        self.tail = tail;
        self.fma = fma;
        self.threshold = threshold.max(1);
        same
    }

    fn reset(&mut self) {
        for (_, p) in std::mem::take(&mut self.pages) {
            // SAFETY: `PageJit::drop` removes pages that are gone.
            let p = unsafe { &mut *p };
            for (s, (insn, f)) in std::mem::take(&mut p.jit.entries) {
                if f != NO_FUNC {
                    p.slots[s as usize].put(insn);
                }
            }
            p.jit.id = 0;
        }
        self.queue.clear();
        self.pending.clear();
        self.late.clear();
        self.free.clear();
        // Zeros do not end up in snapshots.
        self.ready.fill((0, 0, 0));
        self.ready = Vec::new();
        self.ready_id = 0;
        self.epoch += 1;
    }

    fn release(&mut self, index: u32) {
        let ready = index >= self.ready_base && index - self.ready_base < self.ready.len() as u32;
        if index == NO_FUNC || ready {
            return;
        }
        if smp().safe() == u64::MAX {
            self.free.push(index);
        } else {
            self.late.push((smp().retire(), index));
        }
    }

    /// Use regions that `export` listed and that the host has put into the
    /// function table from `base` on. Those that were recorded for this VM come
    /// last, with `OWN` in their slots. Call it after `enable`. False if they
    /// were made by another version.
    pub fn ready(&mut self, list: &[u8], base: u32, id: u32) -> bool {
        let Some((head, list)) = list.split_at_checked(8) else { return false };
        if head != abi().to_le_bytes() || list.len() % 10 != 0 {
            return false;
        }
        let (hash, slot) = (|d: &[u8]| u64::from_le_bytes(d[..8].try_into().unwrap()), |d: &[u8]| u16::from_le_bytes([d[8], d[9]]));
        self.ready = list.chunks_exact(10).enumerate().map(|(i, d)| (hash(d), slot(d) & !OWN, i as u32)).collect();
        self.ready_own = list.chunks_exact(10).take_while(|d| slot(d) & OWN == 0).count() as u32;
        // Of the same region, the last one counts.
        self.ready.sort_unstable_by_key(|r| (r.0, r.1, std::cmp::Reverse(r.2)));
        (self.ready_base, self.ready_id) = (base, id);
        self.epoch += 1;
        // Those that are in use already; the copies of this VM then share them.
        for page in pool().code_pages() {
            self.enter(page);
        }
        true
    }

    /// A page is about to run: give it the regions that exist for it.
    #[inline(always)]
    pub fn enter(&mut self, page: &mut CodePage) {
        if page.jit.epoch != self.epoch {
            self.attach(page);
        }
    }
    #[cold]
    #[inline(never)]
    fn attach(&mut self, page: &mut CodePage) {
        page.jit.epoch = self.epoch;
        page.jit.samples = 0;
        let from = self.ready.partition_point(|r| r.0 < page.hash);
        for (hash, slot, i) in &self.ready[from..] {
            if *hash != page.hash {
                break;
            }
            if page.jit.entries.contains_key(slot) || *slot as usize >= SLOTS {
                continue;
            }
            if page.slots[*slot as usize].op == Op::Undecoded {
                // SAFETY: the page is alive.
                unsafe { decode_slot(page.slots.as_ptr(), *slot as usize) };
            }
            let index = self.ready_base + i;
            page.jit.entries.insert(*slot, (page.slots[*slot as usize], index));
            page.slots[*slot as usize].put(Insn { op: Op::Jit, rd: 0, rs1: 0, rs2: 0, imm: index as i32 });
        }
        if !page.jit.entries.is_empty() {
            self.id(page);
        }
    }

    /// Time ran out at `pc`. Code that was compiled in advance suits programs
    /// in general; where one of them stays for long, its own does better.
    pub fn sample(&mut self, pc: u64, mm: &mut Mm) {
        if self.ready.is_empty() {
            return;
        }
        let Ok(page) = mm.code_page(pc) else { return };
        // SAFETY: the page is alive.
        let page = unsafe { &mut *(page as *mut CodePage) };
        page.jit.samples += 1;
        if page.jit.samples != SAMPLES {
            return;
        }
        let ready = self.ready_base..self.ready_base + self.ready_own;
        let slots = &mut page.slots;
        page.jit.entries.retain(|slot, (insn, index)| {
            let keep = !ready.contains(index);
            if !keep {
                slots[*slot as usize].put(*insn);
            }
            keep
        });
    }

    /// Everything that was recorded, as one module. It imports the table index
    /// of its first region as `base`; the section "regions" is for `ready`.
    pub fn export(&mut self) -> Vec<u8> {
        self.flush();
        let all = std::mem::take(&mut self.recorded);
        let code: Vec<&[u8]> = all.values().map(|c| &c[..]).collect();
        let mut m = module(&code, None);
        let mut b = vec![7];
        b.extend(b"regions");
        b.extend(abi().to_le_bytes());
        for (hash, slot) in all.keys() {
            b.extend(hash.to_le_bytes());
            b.extend(slot.to_le_bytes());
        }
        section(&mut m, 0, &b);
        m
    }

    #[inline(always)]
    pub fn jumped(&mut self, from: *const Insn, to: u64) {
        self.targets[(from as usize >> 3) & (TARGETS - 1)] = (from as usize, to);
    }

    /// Count an arrival at a jump target.
    #[inline(always)]
    pub fn touch(&mut self, ip: *const Insn) -> bool {
        let h = &mut self.heat[(ip as usize >> 3) & (HEAT - 1)];
        // Several CPUs count without the lock, so some may get lost.
        *h = h.wrapping_add(1);
        let hot = *h >= self.threshold;
        if hot {
            *h = 0;
        }
        hot
    }

    fn request(&mut self, mm: &mut Mm, pva: u64, base: *const Insn, ip: *const Insn) {
        let slot = (ip as usize - base as usize) / 8;
        if slot >= SLOTS {
            return;
        }
        // SAFETY: `base` is the slot table at the start of a live page.
        let page = unsafe { &mut *(base as *mut CodePage) };
        if page.slots[slot].op == Op::Undecoded || page.jit.entries.contains_key(&(slot as u16)) {
            return;
        }
        // A recording can go to another machine.
        let code = Compiler::compile(mm, pva, page, slot, self.tail, self.fma && !self.record);
        let id = self.id(page);
        page.jit.entries.insert(slot as u16, (page.slots[slot], NO_FUNC));
        if let Some(code) = code {
            let index = self.free.pop().unwrap_or_else(|| {
                self.next_index += 1;
                self.next_index - 1
            });
            self.queue.push(Queued { page: id, slot: slot as u16, index, code });
            if self.queue.len() >= BATCH || self.threshold == 1 {
                self.flush();
            }
        }
    }

    fn id(&mut self, page: &mut CodePage) -> u64 {
        if page.jit.id == 0 {
            page.jit.id = self.next_page;
            self.next_page += 1;
            self.pages.insert(page.jit.id, page);
        }
        page.jit.id
    }

    /// Called before guest code runs. Modules cost the host memory, so a few regions
    /// wait for others.
    pub fn tick(&mut self) {
        if !self.late.is_empty() {
            let (safe, free) = (smp().safe(), &mut self.free);
            self.late.retain(|(stamp, index)| {
                let keep = *stamp >= safe;
                if !keep {
                    free.push(*index);
                }
                keep
            });
        }
        if self.queue.is_empty() {
            return;
        }
        let now = crate::kernel::mono_ns();
        if self.since == 0 {
            self.since = now;
        }
        if now - self.since >= WAIT {
            self.flush();
        }
    }

    /// Hand the queued regions to the host.
    pub fn flush(&mut self) {
        self.since = 0;
        let mut q = std::mem::take(&mut self.queue);
        q.retain(|q| {
            let live = self.pages.contains_key(&q.page);
            if !live {
                self.free.push(q.index);
            }
            live
        });
        let Some(install) = self.install else { return };
        if q.is_empty() {
            return;
        }
        let code: Vec<&[u8]> = q.iter().map(|q| &q.code[..]).collect();
        let index: Vec<u32> = q.iter().map(|q| q.index).collect();
        let module = module(&code, Some(&index));
        let installed = install(&module, self.next_index);
        if let Installed::Failed = installed {
            self.install = None;
            return;
        }
        self.modules += 1;
        if let Installed::Now = installed {
            smp().has_linked(0);
        }
        self.pending.extend(q.into_iter().map(|q| (self.modules, q)));
        self.publish();
    }

    /// Put regions in place that all CPUs have linked.
    pub fn publish(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let linked = smp().linked();
        let n = self.pending.iter().take_while(|p| p.0 <= linked).count();
        for (_, q) in self.pending.drain(..n) {
            let Some(p) = self.pages.get(&q.page) else {
                self.free.push(q.index);
                continue;
            };
            self.regions += 1;
            // SAFETY: `PageJit::drop` removes pages that are gone.
            let p = unsafe { &mut **p };
            p.jit.entries.get_mut(&q.slot).unwrap().1 = q.index;
            p.slots[q.slot as usize].put(Insn { op: Op::Jit, rd: 0, rs1: 0, rs2: 0, imm: q.index as i32 });
            if self.record {
                self.recorded.insert((p.hash, q.slot), q.code);
            }
        }
    }

    /// Did the last region stop at a memory access without a translation?
    #[inline(always)]
    pub fn take_miss(&mut self, cpu: &mut Cpu, mm: &mut Mm) -> Miss {
        unsafe {
            let [va, what] = cpu.wanted;
            if what != 0 {
                cpu.wanted[1] = 0;
                if fill(cpu, mm, va, va.wrapping_add((what >> 1) - 1), what & 1 == 1) {
                    return Miss::Filled;
                }
            }
            if cpu.miss == 0 {
                return Miss::None;
            }
            let _g = mm.guard();
            let _ = self.missed(cpu, mm, cpu.miss);
            cpu.miss = 0;
        }
        Miss::Crossed
    }

    /// Learn where groups of accesses cross into another page. If that stays
    /// the same, as in a stack frame, the region is made again without it.
    #[cold]
    #[inline(never)]
    unsafe fn missed(&mut self, cpu: &Cpu, mm: &mut Mm, boundary: u64) -> Option<()> {
        if !self.enabled() {
            return None;
        }
        let page = &mut *(mm.code_page(cpu.pc).ok()? as *mut CodePage);
        let slot = (cpu.pc as usize & (PAGE - 1)) / 2;
        let i = page.jit.entries.get(&(slot as u16)).map_or(page.slots[slot], |e| e.0);
        let (sz, _) = size(i.op)?;
        let cut = i32::try_from(boundary.wrapping_sub(cpu.x[i.rs1 as usize]) as i64).ok()?;
        if (cut as i64 - i.imm as i64).abs() >= GROUP || (i.imm + 1..i.imm + sz).contains(&cut) {
            return None;
        }
        let c = page.jit.cuts.entry(slot as u16).or_default();
        if c.last == cut {
            c.count += 1;
        } else if c.count == 0 {
            (c.last, c.count) = (cut, 1);
        } else {
            c.count -= 1;
        }
        // Making regions again costs more than a few slow accesses.
        if c.count < 4000 {
            return None;
        }
        c.count = 0;
        if !c.at.contains(&cut) {
            if c.at.len() == 4 {
                return None;
            }
            c.at.push(cut);
        }
        let page = &mut *(mm.code_page(cpu.last).ok()? as *mut CodePage);
        let slot = (cpu.last as usize & (PAGE - 1)) / 2;
        if page.slots[slot].op == Op::Jit {
            let (insn, f) = page.jit.entries.remove(&(slot as u16))?;
            page.slots[slot].put(insn);
            self.release(f);
            self.heat[(&page.slots[slot] as *const Insn as usize >> 3) & (HEAT - 1)] = self.threshold - 1;
        }
        None
    }

    /// What was at the slot of a region before it was compiled. None if there
    /// is no region.
    ///
    /// # Safety
    /// `base` must be the table of a live page.
    pub unsafe fn original(base: *const Insn, slot: usize) -> Option<Insn> {
        let page = &*(base as *const CodePage);
        page.jit.entries.get(&(slot as u16)).filter(|_| page.slots[slot].op == Op::Jit).map(|e| e.0)
    }
}

/// Call a compiled region. Returns the remaining budget; `cpu.pc` is set.
///
/// # Safety
/// `index` must come from a live `Op::Jit` slot.
#[inline(always)]
pub unsafe fn call(index: i32, cpu: *mut Cpu, budget: i32, page: u64, mm: *mut Mm) -> i32 {
    let f: Region = core::mem::transmute(index as usize);
    f(cpu, budget, page, mm)
}

// --- what compiled code calls ------------------------------------------------

/// `Jit::touch` says that a jump target is hot.
#[cold]
#[inline(never)]
pub fn request(mm: &mut Mm, pva: u64, base: *const Insn, ip: *const Insn) {
    let _g = mm.guard();
    jit().request(mm, pva, base, ip);
}

/// Get a translation for a range. False if it crosses pages or traps.
unsafe fn fill(cpu: &mut Cpu, mm: &mut Mm, va: u64, last: u64, write: bool) -> bool {
    if (va ^ last) >> 12 != 0 {
        cpu.miss = last & !(PAGE as u64 - 1);
        return false;
    }
    if write { mm.wptr(va) } else { mm.rptr(va) }.is_ok()
}
/// Instructions without a translation. 0: done, 1: trap, 2: done, but the
/// running code or translations may be outdated.
///
/// # Safety
/// Only for compiled code, which passes valid pointers.
pub unsafe extern "C" fn rt_slow(cpu: *mut Cpu, mm: *mut Mm, w: u32, op: u32) -> u32 {
    let (cpu, mm) = (&mut *cpu, &mut *mm);
    let r = match op {
        x if x == Op::Fp as u32 => fp::exec(cpu, mm, w),
        x if x == Op::Amo as u32 => fp::amo(cpu, mm, w),
        x if x == Op::Csr as u32 => fp::csr(cpu, w),
        x if x == Op::Cbo as u32 => fp::cbo(cpu, mm, w),
        x if x == Op::VSet as u32 => vector::vset(cpu, w),
        x if x == Op::VLoad as u32 => vector::load_store(cpu, mm, w, false),
        x if x == Op::VStore as u32 => vector::load_store(cpu, mm, w, true),
        _ => vector::arith(cpu, w),
    };
    match r {
        Ok(()) => 2 * (mm.stale || mm.dropped) as u32,
        Err(t) => {
            cpu.trap = Some(t);
            1
        }
    }
}

// --- wasm encoding -----------------------------------------------------------

#[rustfmt::skip]
mod w {
    pub const UNREACHABLE: u8 = 0x00; pub const BLOCK: u8 = 0x02; pub const LOOP: u8 = 0x03; pub const IF: u8 = 0x04; pub const ELSE: u8 = 0x05;
    pub const END: u8 = 0x0b; pub const BR: u8 = 0x0c; pub const RETURN: u8 = 0x0f;
    pub const CALL: u8 = 0x10; pub const RETURN_CALL_INDIRECT: u8 = 0x13;
    pub const DROP: u8 = 0x1a; pub const SELECT: u8 = 0x1b;
    pub const GET: u8 = 0x20; pub const SET: u8 = 0x21; pub const TEE: u8 = 0x22; pub const GLOBAL_GET: u8 = 0x23;
    pub const I32_LOAD: u8 = 0x28; pub const I64_LOAD: u8 = 0x29;
    pub const I64_LOAD8_S: u8 = 0x30; pub const I64_LOAD8_U: u8 = 0x31; pub const I64_LOAD16_S: u8 = 0x32;
    pub const I64_LOAD16_U: u8 = 0x33; pub const I64_LOAD32_S: u8 = 0x34; pub const I64_LOAD32_U: u8 = 0x35;
    pub const I64_STORE: u8 = 0x37; pub const I64_STORE8: u8 = 0x3c; pub const I64_STORE16: u8 = 0x3d; pub const I64_STORE32: u8 = 0x3e;
    pub const I32_CONST: u8 = 0x41; pub const I64_CONST: u8 = 0x42;
    pub const I32_EQZ: u8 = 0x45; pub const I32_EQ: u8 = 0x46; pub const I32_LT_S: u8 = 0x48;
    pub const I64_EQZ: u8 = 0x50; pub const I64_EQ: u8 = 0x51; pub const I64_NE: u8 = 0x52;
    pub const I64_LT_S: u8 = 0x53; pub const I64_LT_U: u8 = 0x54; pub const I64_LE_U: u8 = 0x58; pub const I64_GE_S: u8 = 0x59; pub const I64_GE_U: u8 = 0x5a;
    pub const F32_EQ: u8 = 0x5b; pub const F64_EQ: u8 = 0x61; pub const F64_LT: u8 = 0x63; pub const F64_LE: u8 = 0x65;
    pub const I32_CLZ: u8 = 0x67; pub const I32_CTZ: u8 = 0x68; pub const I32_POPCNT: u8 = 0x69;
    pub const I32_ADD: u8 = 0x6a; pub const I32_SUB: u8 = 0x6b; pub const I32_AND: u8 = 0x71; pub const I32_OR: u8 = 0x72;
    pub const I32_SHL: u8 = 0x74; pub const I32_SHR_S: u8 = 0x75; pub const I32_SHR_U: u8 = 0x76;
    pub const I32_ROTL: u8 = 0x77; pub const I32_ROTR: u8 = 0x78;
    pub const I64_CLZ: u8 = 0x79; pub const I64_CTZ: u8 = 0x7a; pub const I64_POPCNT: u8 = 0x7b;
    pub const I64_ADD: u8 = 0x7c; pub const I64_SUB: u8 = 0x7d; pub const I64_MUL: u8 = 0x7e;
    pub const I64_DIV_S: u8 = 0x7f; pub const I64_DIV_U: u8 = 0x80; pub const I64_REM_S: u8 = 0x81; pub const I64_REM_U: u8 = 0x82;
    pub const I64_AND: u8 = 0x83; pub const I64_OR: u8 = 0x84; pub const I64_XOR: u8 = 0x85;
    pub const I64_SHL: u8 = 0x86; pub const I64_SHR_S: u8 = 0x87; pub const I64_SHR_U: u8 = 0x88;
    pub const I64_ROTL: u8 = 0x89; pub const I64_ROTR: u8 = 0x8a;
    pub const F32_ADD: u8 = 0x92; pub const F32_SUB: u8 = 0x93; pub const F32_MUL: u8 = 0x94; pub const F32_DIV: u8 = 0x95;
    pub const F64_ADD: u8 = 0xa0; pub const F64_SUB: u8 = 0xa1; pub const F64_MUL: u8 = 0xa2; pub const F64_DIV: u8 = 0xa3;
    pub const F32_NEG: u8 = 0x8c; pub const F64_NEG: u8 = 0x9a; pub const F64_ABS: u8 = 0x99;
    pub const WRAP: u8 = 0xa7; pub const EXT_S: u8 = 0xac; pub const EXT_U: u8 = 0xad;
    pub const F64_CONVERT_I64_S: u8 = 0xb9; pub const F64_CONVERT_I64_U: u8 = 0xba; pub const F64_PROMOTE: u8 = 0xbb;
    pub const I32_REINTERPRET: u8 = 0xbc; pub const I64_REINTERPRET: u8 = 0xbd;
    pub const F32_REINTERPRET: u8 = 0xbe; pub const F64_REINTERPRET: u8 = 0xbf;
    pub const I64_EXT8: u8 = 0xc2; pub const I64_EXT16: u8 = 0xc3; pub const I64_EXT32: u8 = 0xc4;
    pub const I32: u8 = 0x7f; pub const I64: u8 = 0x7e; pub const F32: u8 = 0x7d; pub const F64: u8 = 0x7c; pub const VOID: u8 = 0x40;
}

fn leb(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}
fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = v as u8 & 0x7f;
        v >>= 7;
        if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}
fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    leb(out, body.len() as u32);
    out.extend_from_slice(body);
}

mod vec;

const F_SLOW: u32 = 0;
const F_REGION: u32 = 1;

/// All regions of a batch as one module.
/// `index` tells where they go in the table; without, one after the other from
/// an imported place.
fn module(q: &[&[u8]], index: Option<&[u32]>) -> Vec<u8> {
    use w::{I32, I64};
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let mut b = vec![2];
    for (args, res) in [
        (&[I32, I32, I64, I32][..], I32), // region
        (&[I32, I32, I32, I32], I32),     // slow
    ] {
        b.push(0x60);
        leb(&mut b, args.len() as u32);
        b.extend_from_slice(args);
        b.extend([1, res]);
    }
    section(&mut m, 1, &b);

    b = vec![3 + index.is_none() as u8];
    let import = |b: &mut Vec<u8>, name: &str, desc: &[u8]| {
        b.extend([1, b'e', name.len() as u8]);
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(desc);
    };
    import(&mut b, "memory", &[2, 0, 1]);
    import(&mut b, "table", &[1, 0x70, 0, 0]);
    import(&mut b, "slow", &[0, 1]);
    if index.is_none() {
        import(&mut b, "base", &[3, I32, 0]);
    }
    section(&mut m, 2, &b);

    b.clear();
    leb(&mut b, q.len() as u32);
    b.extend(std::iter::repeat_n(0, q.len()));
    section(&mut m, 3, &b);

    b.clear();
    if let Some(index) = index {
        leb(&mut b, q.len() as u32);
        for (i, to) in index.iter().enumerate() {
            b.extend([0, w::I32_CONST]);
            sleb(&mut b, *to as i64);
            b.extend([w::END, 1]);
            leb(&mut b, F_REGION + i as u32);
        }
    } else {
        b.extend([1, 0, w::GLOBAL_GET, 0, w::END]);
        leb(&mut b, q.len() as u32);
        for i in 0..q.len() {
            leb(&mut b, F_REGION + i as u32);
        }
    }
    section(&mut m, 9, &b);

    b.clear();
    leb(&mut b, q.len() as u32);
    for r in q {
        leb(&mut b, r.len() as u32);
        b.extend_from_slice(r);
    }
    section(&mut m, 10, &b);
    m
}

#[derive(Default)]
struct Code(Vec<u8>);
impl Code {
    fn op(&mut self, o: &[u8]) -> &mut Self {
        self.0.extend_from_slice(o);
        self
    }
    fn n(&mut self, o: u8, v: u32) -> &mut Self {
        self.0.push(o);
        leb(&mut self.0, v);
        self
    }
    fn get(&mut self, l: u32) -> &mut Self {
        self.n(w::GET, l)
    }
    fn set(&mut self, l: u32) -> &mut Self {
        self.n(w::SET, l)
    }
    fn tee(&mut self, l: u32) -> &mut Self {
        self.n(w::TEE, l)
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.0.push(w::I32_CONST);
        sleb(&mut self.0, v as i64);
        self
    }
    fn i64(&mut self, v: i64) -> &mut Self {
        self.0.push(w::I64_CONST);
        sleb(&mut self.0, v);
        self
    }
    fn mem(&mut self, o: u8, offset: usize) -> &mut Self {
        self.op(&[o, 0]);
        leb(&mut self.0, offset as u32);
        self
    }
}

impl Code {
    /// Continue at the address in NPC: jump to its region, or return if it has
    /// none. This is a part of each region, because another function in
    /// between would save and restore all registers of the host once more.
    fn chain(&mut self, tail: bool) {
        use w::*;
        self.get(CPU).get(NPC).mem(I64_STORE, offset_of!(Cpu, pc));
        if tail {
            self.get(BUDGET).i32(1).op(&[I32_SUB]).tee(BUDGET).i32(0).op(&[I32_LT_S, IF, VOID]);
            self.get(BUDGET).op(&[RETURN, END]);
            // code TLB
            let shift = 12 - size_of::<CTlbEntry>().trailing_zeros();
            let mask = (CTLB_MASK as i32) * size_of::<CTlbEntry>() as i32;
            let o = offset_of!(Mm, ctlb);
            self.get(NPC).op(&[WRAP]).i32(shift as i32).op(&[I32_SHR_U]).i32(mask).op(&[I32_AND]).get(MM).op(&[I32_ADD]).tee(T);
            self.mem(I64_LOAD, o + offset_of!(CTlbEntry, tag));
            self.get(NPC).i64(!4095).op(&[I64_AND]).tee(PVA).op(&[I64_EQ, IF, VOID]);
            self.get(T).mem(I32_LOAD, o + offset_of!(CTlbEntry, base));
            self.get(NPC).op(&[WRAP]).i32(4094).op(&[I32_AND]).i32(2).op(&[I32_SHL, I32_ADD]);
            // At once, because others may change it.
            self.mem(I64_LOAD, 0).tee(A).op(&[WRAP]).i32(255).op(&[I32_AND]).i32(Op::Jit as i32).op(&[I32_EQ, IF, VOID]);
            self.get(CPU).get(BUDGET).get(PVA).get(MM);
            self.get(A).i64(8 * offset_of!(Insn, imm) as i64).op(&[I64_SHR_U, WRAP]);
            self.op(&[RETURN_CALL_INDIRECT, 0, 0, END, END]);
        }
        self.get(BUDGET).op(&[RETURN]);
    }
}

// --- regions -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dest {
    Block(usize),
    /// Leave; byte offset from the start of the page.
    Out(i64),
}

enum Term {
    Goto(Dest),
    /// Instruction that decides, taken, not taken.
    If(Insn, Dest, Dest),
    /// Jump to register + imm. The link has been written already.
    /// Known places where it may go, as slot and block.
    Dynamic(Vec<(i64, Dest)>),
    /// The interpreter has to run the instruction at this slot.
    Stop(i64),
}

struct Block {
    /// First slot, counted from the start of the entry's page.
    at: i64,
    insns: Vec<(i64, Insn)>,
    term: Term,
}

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Block(usize),
    Loop(usize),
    /// Shared exit: writes this set of registers back, then goes on at NPC
    /// (true) or returns to the interpreter at OFF.
    Exit(u64, bool),
    Other,
}

/// What a register holds: the result of one instruction or the register at the
/// start of a block, by number, plus an offset. Where two registers have the
/// same number, they differ by these offsets only.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Value {
    root: u32,
    offset: i64,
}
impl Value {
    fn plus(self, n: i64) -> Self {
        Value { offset: self.offset.wrapping_add(n), ..self }
    }
}
/// The root of constants, and that of distances from PVA
const ZERO: u32 = 0;
const HERE: u32 = 1;

/// Accesses that use one translation: the first of them runs before all
/// others, and their addresses have the same root.
struct Group {
    /// Offsets from the root
    min: i64,
    end: i64,
    write: bool,
    /// The block of the first one
    block: usize,
    count: u32,
    local: u32,
}

/// A group that an access belongs to, and where
#[derive(Clone, Copy)]
struct Member {
    group: usize,
    first: bool,
    /// Offset of the access from the root
    at: i64,
}

/// Bring exits in an order in which many are a part of the one before.
fn in_rows(all: BTreeSet<(u64, bool)>) -> Vec<(u64, bool)> {
    let mut rest: Vec<(u64, bool)> = all.into_iter().collect();
    rest.sort_by_key(|(set, _)| std::cmp::Reverse(set.count_ones()));
    let mut rows: Vec<Vec<(u64, bool)>> = Vec::new();
    for e in rest {
        match rows.iter_mut().find(|r| r.last().is_some_and(|l| l.1 == e.1 && e.0 & !l.0 == 0)) {
            Some(r) => r.push(e),
            None => rows.push(vec![e]),
        }
    }
    rows.concat()
}

const CPU: u32 = 0;
const BUDGET: u32 = 1;
const PVA: u32 = 2;
const MM: u32 = 3;
// i64 temporaries, then one i32 and one of each float type
const A: u32 = 4;
const B: u32 = 5;
const C: u32 = 6;
const NPC: u32 = 7;
const T: u32 = 8;
const FD: u32 = 9;
const FS: u32 = 10;
/// Where the interpreter goes on: bytes from PVA, in the lower 48 bits. A
/// region can reach into a library far away. The upper 16 bits say what
/// translation is missing, if any: size * 2 + write.
const OFF: u32 = 11;
/// Three v128
const V: u32 = 12;
const REGS: u32 = 15;
const X0: u8 = 32;

/// OFF for going on without a translation
fn leave(off: i64) -> i64 {
    off & ((1 << 48) - 1)
}

/// Where a loop last found memory: guest page (i64) and host page (i32).
#[derive(Clone, Copy)]
struct Spot {
    page: u32,
    host: u32,
}

struct Compiler<'a> {
    mm: &'a mut Mm,
    pva: u64,
    /// By distance from the entry's page; the entry's page is the first.
    pages: Vec<(i64, *mut CodePage)>,
    fma: bool,
    c: Code,
    tail: bool,
    blocks: Vec<Block>,
    /// Registers by number, x then f (+32): local + 1, or 0.
    local: [u32; 64],
    /// Registers that have their value in the local at the start of a block,
    /// whichever way it was reached. Memory has all others.
    valid_in: Vec<u64>,
    /// Registers that memory has an old value of.
    dirty_in: Vec<u64>,
    dirty_out: Vec<u64>,
    /// The same inside of the current block
    valid: u64,
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    merge: Vec<bool>,
    head: Vec<bool>,
    in_loop: Vec<bool>,
    /// Blocks of each loop, by its first
    loops: BTreeMap<usize, BTreeSet<usize>>,
    groups: Vec<Group>,
    /// By block and instruction
    members: Vec<Vec<Option<Member>>>,
    spots: BTreeMap<(u8, bool), Spot>,
    /// Does the current block use them?
    near: bool,
    /// Registers to load before a loop.
    loads: Vec<u64>,
    /// Exits that are in use.
    exits: BTreeSet<(u64, bool)>,
    /// Registers to write back when the current instruction traps.
    dirty: u64,
    idom: Vec<usize>,
    vt_in: Vec<Option<vec::Vt>>,
    vt: Option<vec::Vt>,
    /// Element size and pieces that the vector masks are valid for.
    vmask: Option<(u32, u32)>,
    page_base: u32,
    labels: Vec<Label>,
    h_base: u32,
    h_used: u32,
}

fn size(op: Op) -> Option<(i32, bool)> {
    use Op::*;
    Some(match op {
        Lb | Lbu => (1, false),
        Lh | Lhu => (2, false),
        Lw | Lwu | Flw => (4, false),
        Ld | Fld => (8, false),
        Sb => (1, true),
        Sh => (2, true),
        Sw | Fsw => (4, true),
        Sd | Fsd => (8, true),
        _ => return None,
    })
}
fn raw(op: Op) -> bool {
    use Op::*;
    matches!(op, Fp | Amo | Csr | Cbo | VSet | VLoad | VStore | VArith)
}
const fn x(r: u8) -> u64 {
    if r == 0 || r == X0 { 0 } else { 1 << r }
}
const fn f(r: u8) -> u64 {
    1 << (32 + r)
}

/// Registers that an instruction reads and writes.
fn effects(i: &Insn) -> (u64, u64) {
    use Op::*;
    let (rd, a, b) = (i.rd, i.rs1, i.rs2);
    match i.op {
        Nop | Fence | FenceI => (0, 0),
        Lui | Auipc | PcRel | LdPcRel | Jal | JalFar | CallFar => (0, x(rd)),
        J => (0, 0),
        Jalr | Ret => (x(a), x(rd)),
        Beq | Bne | Blt | Bge | Bltu | Bgeu | BeqFar | BneFar | BltFar | BgeFar | BltuFar | BgeuFar => (x(a) | x(b), 0),
        AddiBne => (x(rd) | x(b), x(rd)),
        Lb | Lh | Lw | Ld | Lbu | Lhu | Lwu => (x(a), x(rd)),
        Sb | Sh | Sw | Sd => (x(a) | x(b), 0),
        Flw | Fld => (x(a), f(rd)),
        Fsw | Fsd => (x(a) | f(b), 0),
        FaddD | FsubD | FmulD | FdivD | FaddS | FsubS | FmulS | FdivS | FsgnjD => (f(a) | f(b), f(rd)),
        FeqD | FltD | FleD => (f(a) | f(b), x(rd)),
        FmvXD => (f(a), x(rd)),
        FmvDX => (x(a), f(rd)),
        Addi | Slti | Sltiu | Xori | Ori | Andi | Slli | Srli | Srai | Addiw | Slliw | Srliw | Sraiw | SlliUw | Rori
        | Roriw | Clz | Ctz | Cpop | Clzw | Ctzw | Cpopw | SextB | SextH | ZextH | Rev8 | OrcB | Bclri | Bexti | Binvi
        | Bseti | SlliSrli => (x(a), x(rd)),
        Fp | Amo | Csr | Cbo | VSet | VLoad | VStore | VArith => {
            let w = i.imm as u32;
            let (rd, a, b) = ((w >> 7 & 31) as u8, (w >> 15 & 31) as u8, (w >> 20 & 31) as u8);
            match i.op {
                Fp => {
                    let (opc, f7) = (w >> 2 & 31, w >> 27);
                    match opc {
                        0b00001 => (x(a), f(rd)),
                        0b01001 => (x(a) | f(b), 0),
                        0b10000..=0b10011 => (f(a) | f(b) | f((w >> 27) as u8), f(rd)),
                        _ => {
                            let src = if matches!(f7, 0x1a | 0x1e) { x(a) } else { f(a) };
                            (src | f(b), if matches!(f7, 0x14 | 0x18 | 0x1c) { x(rd) } else { f(rd) })
                        }
                    }
                }
                Amo => (x(a) | x(b), x(rd)),
                Csr => (x(a), x(rd)),
                Cbo => (x(a), 0),
                VSet => (x(a) | x(b), x(rd)),
                VLoad | VStore => (x(a) | x(b), 0),
                // Scalars move both ways; the function decides.
                _ => match w >> 12 & 7 {
                    1 => (f(a), if w >> 26 == 0x10 { f(rd) } else { 0 }),
                    2 => (0, if w >> 26 == 0x10 { x(rd) } else { 0 }),
                    5 => (f(a), 0),
                    4 | 6 => (x(a), 0),
                    _ => (0, 0),
                },
            }
        }
        _ => (x(a) | x(b), x(rd)),
    }
}

/// What an instruction does to the values of `Compiler::values`. New ones get
/// numbers from `root` on.
fn step(v: &mut [Value; 33], s: i64, i: &Insn, root: u32) {
    let new = match i.op {
        Op::Addi => Some(v[i.rs1 as usize & 31].plus(i.imm as i64)),
        Op::Lui => Some(Value { root: ZERO, offset: i.imm as i64 }),
        Op::Auipc | Op::PcRel => Some(Value { root: HERE, offset: s * 2 + i.imm as i64 }),
        _ => None,
    };
    let defs = effects(i).1 as u32;
    for (r, v) in v.iter_mut().enumerate().take(32) {
        if defs >> r & 1 == 1 {
            *v = new.unwrap_or(Value { root: root + r as u32, offset: 0 });
        }
    }
    let same = match i.op {
        Op::Fp => !matches!(i.imm as u32 >> 2 & 31, 1 | 9),
        o => !raw(o) || matches!(o, Op::Csr | Op::VSet | Op::VArith),
    };
    if !same {
        v[32] = Value { root: root + 32, offset: 0 };
    }
}

/// Registers that must be in their locals before an instruction. The runtime
/// may leave alone what it could write.
fn needs(i: &Insn) -> u64 {
    let (r, d) = effects(i);
    if raw(i.op) || matches!(i.op, Op::FdivD | Op::FdivS) { r | d } else { r }
}

/// Length in slots.
fn len(i: &Insn) -> i64 {
    use Op::*;
    let bytes = match i.op {
        Lui | Auipc | PcRel | LdPcRel | Jal | J | JalFar | CallFar | AddiBne => i.rs1 as usize,
        Beq | Bne | Blt | Bge | Bltu | Bgeu | BeqFar | BneFar | BltFar | BgeFar | BltuFar | BgeuFar | Sb | Sh | Sw | Sd
        | Fsw | Fsd => i.rd as usize,
        Flw | Fld | Lb | Lh | Lw | Ld | Lbu | Lhu | Lwu | Addi | Slti | Sltiu | Xori | Ori | Andi | Slli | Srli | Srai
        | Addiw | Slliw | Srliw | Sraiw | SlliUw | Rori | Roriw | Clz | Ctz | Cpop | Clzw | Ctzw | Cpopw | SextB | SextH
        | ZextH | Rev8 | OrcB | Bclri | Bexti | Binvi | Bseti | SlliSrli | Jalr | Ret | Nop | Fence | FenceI | Pause => i.rs2 as usize,
        FaddD | FsubD | FmulD | FdivD | FaddS | FsubS | FmulS | FdivS | FeqD | FltD | FleD | FmvXD | FmvDX | FsgnjD => 16,
        o if raw(o) => 16,
        _ => i.imm as usize,
    };
    bytes as i64 / 8
}

enum Flow {
    Next,
    Jump(i64),
    /// target, and the slot after the call
    Call(i64, i64),
    Cond(i64),
    Dynamic,
    Stop,
}
fn flow(s: i64, i: &Insn) -> Flow {
    use Op::*;
    let here = s * 2;
    match i.op {
        Beq | Bne | Blt | Bge | Bltu | Bgeu => Flow::Cond(here + i.imm as i64 / 4),
        BeqFar | BneFar | BltFar | BgeFar | BltuFar | BgeuFar => Flow::Cond(here + i.imm as i64),
        AddiBne => Flow::Cond(here + (i.imm >> 8) as i64 / 4),
        J => Flow::Jump(here + i.imm as i64 / 4),
        Jal => Flow::Call(here + i.imm as i64 / 4, s + len(i)),
        JalFar | CallFar => {
            let t = (here + i.imm as i64) & !1;
            if i.rd == 1 { Flow::Call(t, s + len(i)) } else { Flow::Jump(t) }
        }
        Jalr | Ret => Flow::Dynamic,
        Undecoded | PageEnd | Cross | Illegal | Ecall | Ebreak | Pause | Jit => Flow::Stop,
        _ => Flow::Next,
    }
}

/// Does it end in the next page?
fn page_end(s: i64, i: &Insn) -> bool {
    s.rem_euclid(SLOTS as i64) + len(i) > SLOTS as i64
}

impl Compiler<'_> {
    fn page(&mut self, d: i64) -> Option<*mut CodePage> {
        if let Some(p) = self.pages.iter().find(|p| p.0 == d) {
            return Some(p.1);
        }
        if self.pages.len() >= MAX_PAGES {
            return None;
        }
        let b = self.mm.code_page(self.pva.wrapping_add((d * PAGE as i64) as u64)).ok()?;
        self.pages.push((d, b as *mut CodePage));
        Some(b as *mut CodePage)
    }

    /// The instruction at a slot, if it was executed before.
    fn insn(&mut self, s: i64) -> Option<Insn> {
        let d = s.div_euclid(SLOTS as i64);
        let n = s.rem_euclid(SLOTS as i64) as usize;
        // SAFETY: pages of the address space live while we compile.
        let p = unsafe { &*self.page(d)? };
        let i = p.jit.entries.get(&(n as u16)).map_or(p.slots[n], |e| e.0);
        match i.op {
            Op::Undecoded => None,
            Op::Cross => unsafe {
                let lo = (p.raw.add(4094) as *const u16).read() as u32;
                let next = &*self.page(d + 1)?;
                let hi = (next.raw as *const u16).read() as u32;
                Some(decode(lo | hi << 16, None))
            },
            _ => Some(i),
        }
    }

    /// Is the function at a slot so short that a copy is better than a call?
    fn short(&mut self, s: i64) -> bool {
        let mut seen = BTreeSet::new();
        let mut work = vec![s];
        while let Some(mut s) = work.pop() {
            while seen.insert(s) {
                if seen.len() > SHORT {
                    return false;
                }
                let Some(i) = self.insn(s) else { break };
                let next = s + len(&i);
                match flow(s, &i) {
                    Flow::Next => s = next,
                    Flow::Jump(t) => s = t >> 1,
                    Flow::Cond(t) => {
                        if self.hot(t >> 1) {
                            work.push(t >> 1);
                        }
                        s = next;
                    }
                    Flow::Call(..) => return false,
                    Flow::Dynamic if i.op == Op::Jalr && i.rd == 1 => return false,
                    Flow::Dynamic | Flow::Stop => break,
                }
            }
        }
        true
    }
    /// Does a region start at a slot?
    fn compiled(&mut self, s: i64) -> bool {
        // SAFETY: as in `insn`
        self.page(s.div_euclid(SLOTS as i64)).is_some_and(|p| unsafe { (*p).jit.entries.contains_key(&(s.rem_euclid(SLOTS as i64) as u16)) })
    }
    /// Do jumps go there often?
    fn hot(&mut self, s: i64) -> bool {
        let n = s.rem_euclid(SLOTS as i64) as usize;
        let Some(p) = self.page(s.div_euclid(SLOTS as i64)) else { return false };
        // SAFETY: as in `insn`
        let at = unsafe { &(&(*p).slots)[n] as *const Insn as usize };
        // Counting starts again when a region is made.
        jit().heat[(at >> 3) & (HEAT - 1)] >= jit().threshold / HOT || self.compiled(s)
    }

    /// Where the indirect jump at a slot will probably go.
    fn guess(&mut self, s: i64) -> Option<i64> {
        let p = self.page(s.div_euclid(SLOTS as i64))?;
        let from = p as usize + s.rem_euclid(SLOTS as i64) as usize * 8;
        let (slot, to) = jit().targets[(from >> 3) & (TARGETS - 1)];
        (slot == from).then(|| (to.wrapping_sub(self.pva) as i64) >> 1)
    }

    /// Function body.
    fn compile(
        mm: &mut Mm,
        pva: u64,
        page: &mut CodePage,
        entry: usize,
        tail: bool,
        fma: bool,
    ) -> Option<Vec<u8>> {
        let mut c = Compiler {
            mm,
            pva,
            pages: vec![(0, page)],
            fma,
            c: Code::default(),
            tail,
            blocks: Vec::new(),
            local: [0; 64],
            valid_in: Vec::new(),
            dirty_in: Vec::new(),
            dirty_out: Vec::new(),
            valid: 0,
            order: Vec::new(),
            children: Vec::new(),
            merge: Vec::new(),
            head: Vec::new(),
            in_loop: Vec::new(),
            loops: BTreeMap::new(),
            groups: Vec::new(),
            members: Vec::new(),
            spots: BTreeMap::new(),
            near: false,
            loads: Vec::new(),
            exits: BTreeSet::new(),
            dirty: 0,
            idom: Vec::new(),
            vt_in: Vec::new(),
            vt: None,
            vmask: None,
            page_base: 0,
            labels: Vec::new(),
            h_base: 0,
            h_used: 0,
        };
        let first = c.insn(entry as i64)?;
        // A region cannot check the page that its first instruction ends in.
        if matches!(flow(entry as i64, &first), Flow::Stop) || page_end(entry as i64, &first) {
            return None;
        }
        c.discover(entry as i64);
        c.structure();
        Some(c.generate())
    }

    /// Find the blocks that belong to the region.
    fn discover(&mut self, entry: i64) {
        let mut leaders = BTreeSet::from([entry]);
        let mut work = std::collections::VecDeque::from([entry]);
        let mut code: BTreeMap<i64, Insn> = BTreeMap::new();
        // call target -> slots behind the calls
        let mut calls: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        let mut guesses: BTreeMap<i64, i64> = BTreeMap::new();
        let far = |a: i64, b: i64| a.div_euclid(SLOTS as i64) != b.div_euclid(SLOTS as i64);
        while let Some(mut s) = work.pop_front() {
            while code.len() < MAX_INSNS && !code.contains_key(&s) {
                let Some(i) = self.insn(s) else { break };
                if page_end(s, &i) {
                    leaders.insert(s);
                }
                code.insert(s, i);
                let next = s + len(&i);
                let guess = if i.op == Op::Jalr { self.guess(s) } else { None };
                // What runs rarely would only make the code larger, and so would
                // copies of long functions.
                let include = match flow(s, &i) {
                    Flow::Cond(t) => self.hot(t >> 1),
                    Flow::Call(t, _) => self.hot(t >> 1) && (!self.compiled(t >> 1) || self.short(t >> 1)),
                    _ => true,
                };
                let mut lead = |t: i64| {
                    if leaders.insert(t) {
                        work.push_back(t);
                    }
                };
                match flow(s, &i) {
                    Flow::Next if far(s, next) => {
                        lead(next);
                        break;
                    }
                    Flow::Next => s = next,
                    Flow::Jump(t) => {
                        lead(t >> 1);
                        break;
                    }
                    Flow::Call(t, back) => {
                        lead(back);
                        if include {
                            lead(t >> 1);
                        }
                        calls.entry(t >> 1).or_default().push(back);
                        break;
                    }
                    Flow::Cond(t) => {
                        lead(next);
                        if include {
                            lead(t >> 1);
                        }
                        break;
                    }
                    Flow::Dynamic => {
                        if let Some(t) = guess {
                            guesses.insert(s, t);
                            lead(t);
                            if i.rd == 1 {
                                lead(next);
                                calls.entry(t).or_default().push(next);
                            }
                        }
                        break;
                    }
                    Flow::Stop => break,
                }
            }
        }
        // Where each `ret` may go: behind the calls of its function.
        let mut returns: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (t, sites) in &calls {
            let mut seen = BTreeSet::new();
            let mut work = vec![*t];
            while let Some(mut s) = work.pop() {
                while seen.insert(s) {
                    let Some(i) = code.get(&s) else { break };
                    let next = s + len(i);
                    match flow(s, i) {
                        Flow::Next => s = next,
                        Flow::Jump(t) => s = t >> 1,
                        Flow::Call(_, back) => s = back,
                        Flow::Cond(t) => {
                            work.push(t >> 1);
                            s = next;
                        }
                        Flow::Dynamic if i.op == Op::Ret && i.rs1 == 1 => {
                            returns.entry(s).or_default().extend(sites);
                            break;
                        }
                        Flow::Dynamic if i.op == Op::Jalr && i.rd == 1 => s = next,
                        Flow::Dynamic => match guesses.get(&s) {
                            Some(t) => s = *t,
                            None => break,
                        },
                        Flow::Stop => break,
                    }
                }
            }
        }
        let list: Vec<i64> = std::iter::once(entry)
            .chain(leaders.iter().copied().filter(|l| *l != entry && code.contains_key(l)))
            .collect();
        let index: BTreeMap<i64, usize> = list.iter().enumerate().map(|(i, s)| (*s, i)).collect();
        let dest = |s: i64| index.get(&s).map_or(Dest::Out(s * 2), |b| Dest::Block(*b));
        for l in list {
            let mut insns = Vec::new();
            let mut s = l;
            let term = loop {
                let i = match code.get(&s) {
                    Some(i) if s == l || !index.contains_key(&s) => *i,
                    _ => break Term::Goto(dest(s)),
                };
                let next = s + len(&i);
                match flow(s, &i) {
                    Flow::Next => {
                        insns.push((s, i));
                        s = next;
                    }
                    Flow::Jump(t) | Flow::Call(t, _) => {
                        insns.push((s, i));
                        break Term::Goto(dest(t >> 1));
                    }
                    Flow::Cond(t) => {
                        insns.push((s, i));
                        break Term::If(i, dest(t >> 1), dest(next));
                    }
                    Flow::Dynamic => {
                        insns.push((s, i));
                        let mut known = returns.remove(&s).unwrap_or_default();
                        known.extend(guesses.get(&s));
                        known.sort();
                        known.dedup();
                        known.truncate(MAX_SITES);
                        break Term::Dynamic(known.iter().map(|b| (*b, dest(*b))).filter(|k| matches!(k.1, Dest::Block(_))).collect());
                    }
                    Flow::Stop => break Term::Stop(s),
                }
            };
            self.blocks.push(Block { at: l, insns, term });
        }
    }

    fn succ(&self, b: usize) -> Vec<usize> {
        let d = |d: &Dest| match d {
            Dest::Block(b) => Some(*b),
            Dest::Out(_) => None,
        };
        match &self.blocks[b].term {
            Term::Goto(a) => d(a).into_iter().collect(),
            Term::If(_, a, b) => d(a).into_iter().chain(d(b)).collect(),
            Term::Dynamic(k) => k.iter().filter_map(|k| d(&k.1)).collect(),
            Term::Stop(_) => Vec::new(),
        }
    }

    /// Dominator tree, loop headers and merge points; cuts irreducible edges.
    fn structure(&mut self) {
        let n = self.blocks.len();
        loop {
            // reverse postorder
            let mut state = vec![false; n];
            let mut post = Vec::new();
            let mut stack = vec![(0, self.succ(0))];
            state[0] = true;
            while let Some((b, s)) = stack.last_mut() {
                match s.pop() {
                    Some(t) if !state[t] => {
                        state[t] = true;
                        let s = self.succ(t);
                        stack.push((t, s));
                    }
                    Some(_) => {}
                    None => {
                        post.push(*b);
                        stack.pop();
                    }
                }
            }
            post.reverse();
            let mut rpo = vec![usize::MAX; n];
            for (i, b) in post.iter().enumerate() {
                rpo[*b] = i;
            }
            let mut preds = vec![Vec::new(); n];
            for &b in &post {
                for t in self.succ(b) {
                    preds[t].push(b);
                }
            }
            let mut idom = vec![usize::MAX; n];
            idom[0] = 0;
            let mut changed = true;
            while changed {
                changed = false;
                for &b in &post[1..] {
                    let mut new = usize::MAX;
                    for &p in &preds[b] {
                        if idom[p] == usize::MAX {
                            continue;
                        }
                        if new == usize::MAX {
                            new = p;
                            continue;
                        }
                        let (mut a, mut c) = (new, p);
                        while a != c {
                            while rpo[a] > rpo[c] {
                                a = idom[a];
                            }
                            while rpo[c] > rpo[a] {
                                c = idom[c];
                            }
                        }
                        new = a;
                    }
                    if idom[b] != new {
                        idom[b] = new;
                        changed = true;
                    }
                }
            }
            let dominates = |a: usize, mut b: usize| loop {
                if a == b {
                    return true;
                }
                if b == 0 {
                    return false;
                }
                b = idom[b];
            };
            let mut cut = Vec::new();
            self.head = vec![false; n];
            self.merge = vec![false; n];
            for &b in &post {
                let mut forward = 0;
                for &p in &preds[b] {
                    if rpo[p] < rpo[b] {
                        forward += 1;
                    } else if dominates(b, p) {
                        self.head[b] = true;
                    } else {
                        cut.push((p, b));
                    }
                }
                self.merge[b] = forward > 1;
            }
            if cut.is_empty() {
                self.children = vec![Vec::new(); n];
                // Latest first: that one gets the outermost block.
                for &b in post[1..].iter().rev() {
                    self.children[idom[b]].push(b);
                }
                // Natural loops: what reaches a back edge without the header.
                self.in_loop = vec![false; n];
                for &b in post.iter().filter(|b| self.head[**b]) {
                    self.in_loop[b] = true;
                    let mut seen = BTreeSet::from([b]);
                    let mut work: Vec<usize> = preds[b].iter().copied().filter(|p| rpo[*p] >= rpo[b]).collect();
                    while let Some(p) = work.pop() {
                        if seen.insert(p) {
                            self.in_loop[p] = true;
                            work.extend(&preds[p]);
                        }
                    }
                    self.loops.insert(b, seen);
                }
                self.order = post;
                self.idom = idom;
                return;
            }
            let start: Vec<i64> = self.blocks.iter().map(|b| b.at * 2).collect();
            for (p, b) in cut {
                let fix = |d: &mut Dest| {
                    if *d == Dest::Block(b) {
                        *d = Dest::Out(start[b]);
                    }
                };
                match &mut self.blocks[p].term {
                    Term::Goto(a) => fix(a),
                    Term::If(_, a, b) => {
                        fix(a);
                        fix(b);
                    }
                    Term::Dynamic(k) => k.retain(|k| k.1 != Dest::Block(b)),
                    Term::Stop(_) => {}
                }
            }
        }
    }

    // --- code generation ---

    fn generate(mut self) -> Vec<u8> {
        // Which registers are used, and where their values are.
        let n = self.blocks.len();
        let mut used = 0;
        let mut gen = vec![0; n];
        let mut touched = vec![0; n];
        for &b in &self.order {
            for (_, i) in &self.blocks[b].insns {
                let d = effects(i).1;
                touched[b] |= needs(i) | d;
                gen[b] |= d;
            }
            used |= touched[b];
        }
        self.vector_types();
        // Registers are loaded when they are needed first, but before a loop
        // if it needs them. A register that only some ways to a block have in
        // the local goes back to memory on these.
        let mut rank = vec![0; n];
        for (k, &b) in self.order.iter().enumerate() {
            rank[b] = k;
        }
        self.loads = vec![0; n];
        self.valid_in = vec![u64::MAX; n];
        self.valid_in[0] = 0;
        for &b in &self.order {
            if let Some(l) = self.loops.get(&b) {
                let all = l.iter().fold(0, |a, b| a | touched[*b]);
                self.loads[b] = all & !self.valid_in[b];
                self.valid_in[b] |= all;
            }
            let out = self.valid_in[b] | touched[b];
            for t in self.succ(b) {
                if rank[t] > rank[b] {
                    self.valid_in[t] &= out;
                }
            }
        }
        self.dirty_in = vec![0; n];
        self.dirty_out = gen.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &self.order {
                for t in self.succ(b) {
                    let v = self.dirty_in[t] | self.dirty_out[b] & self.valid_in[t] & !self.loads_from(b, t, &rank);
                    if v != self.dirty_in[t] {
                        self.dirty_in[t] = v;
                        self.dirty_out[t] |= v;
                        changed = true;
                    }
                }
            }
        }
        let mut next = REGS;
        for r in 0..64 {
            if used >> r & 1 == 1 {
                self.local[r] = next + 1;
                next += 1;
            }
        }
        // One spot per base register and direction that loops use.
        for &b in self.order.iter().filter(|b| self.in_loop[**b]) {
            for (_, i) in &self.blocks[b].insns {
                let access = size(i.op).map(|(_, write)| (i.rs1, write)).or(vec::vmem(i));
                if let Some((base, write)) = access {
                    if base != 0 && self.spots.len() < MAX_SPOTS {
                        let k = self.spots.len() as u32;
                        self.spots.entry((base, write)).or_insert(Spot { page: next + k, host: k });
                    }
                }
            }
        }
        let spots = self.spots.len() as u32;
        let regs = next - REGS;
        next += spots;
        for s in self.spots.values_mut() {
            s.host += next;
        }
        next += spots;
        self.page_base = next;
        next += self.pages.len() as u32;
        self.h_base = next;
        self.find_groups();
        for s in self.spots.values() {
            // not within 4096 bytes of any address
            self.c.i64(1 << 62).set(s.page);
        }
        let mut exits = BTreeSet::new();
        for &b in &self.order {
            exits.extend([(self.dirty_in[b], false), (self.dirty_in[b], true), (self.dirty_out[b], true)]);
            let mut dirty = self.dirty_in[b];
            for (_, i) in &self.blocks[b].insns {
                exits.insert((dirty, false));
                dirty |= effects(i).1;
            }
            exits.insert((dirty, false));
        }
        let entry = self.blocks[0].at * 2;
        self.c.op(&[w::BLOCK, w::VOID, w::BLOCK, w::VOID]);
        // Innermost first. Each one goes on in the next if that does a part of
        // the same.
        let mut exits = in_rows(exits);
        exits.reverse();
        for (set, chain) in &exits {
            self.c.op(&[w::BLOCK, w::VOID]);
            self.labels.push(Label::Exit(*set, *chain));
        }
        self.tree(0);
        // Every path branched or returned.
        self.c.op(&[w::UNREACHABLE]);
        let mut open = false;
        while let Some(Label::Exit(set, chain)) = self.labels.pop() {
            self.c.op(&[w::END]);
            if !open && !self.exits.contains(&(set, chain)) {
                self.c.op(&[w::UNREACHABLE]);
                continue;
            }
            if let Some(Label::Exit(next, c)) = self.labels.last() {
                if *c == chain && next & !set == 0 {
                    let next = *next;
                    self.write_back(set & !next);
                    open = true;
                    continue;
                }
            }
            open = false;
            self.write_back(set);
            // To one of the two blocks around all exits
            self.c.n(w::BR, self.labels.len() as u32 + chain as u32);
        }
        self.c.op(&[w::END]);
        // Back to the interpreter
        let at = offset_of!(Cpu, wanted);
        self.c.get(CPU).get(A).mem(w::I64_STORE, at);
        self.c.get(CPU).get(OFF).i64(48).op(&[w::I64_SHR_U]).mem(w::I64_STORE, at + 8);
        self.c.get(CPU).get(CPU).get(PVA).i64(entry).op(&[w::I64_ADD]).mem(w::I64_STORE, offset_of!(Cpu, last));
        self.c.get(PVA).get(OFF).i64(16).op(&[w::I64_SHL]).i64(16).op(&[w::I64_SHR_S, w::I64_ADD]).mem(w::I64_STORE, offset_of!(Cpu, pc));
        self.c.get(BUDGET).op(&[w::RETURN, w::END]);
        self.c.chain(self.tail);
        self.c.op(&[w::END]);

        let mut out = Vec::with_capacity(self.c.0.len() + 32);
        out.push(8);
        let ints = spots + self.pages.len() as u32 + self.h_used;
        for (n, t) in [(4, w::I64), (1, w::I32), (1, w::F64), (1, w::F32), (1, w::I64), (3, 0x7b), (regs + spots, w::I64), (ints, w::I32)] {
            leb(&mut out, n);
            out.push(t);
        }
        out.extend_from_slice(&self.c.0);
        out
    }

    /// The pages of this block must be the ones that were compiled.
    fn guard(&mut self, b: usize) {
        let block = &self.blocks[b];
        let d = block.at.div_euclid(SLOTS as i64);
        let crosses = block.insns.iter().any(|(s, i)| page_end(*s, i));
        self.guard_page(b, d);
        if crosses {
            self.guard_page(b, d + 1);
        }
    }
    fn guard_page(&mut self, b: usize, d: i64) {
        use w::*;
        if d == 0 {
            return;
        }
        let k = self.pages.iter().position(|p| p.0 == d).unwrap();
        let ok = self.page_base + k as u32;
        // SAFETY: as in `insn`
        let hash = unsafe { (*self.pages[k].1).hash };
        self.c.get(ok).op(&[I32_EQZ, IF, VOID]);
        // Its entry in the code TLB says where it is.
        self.pc(d * PAGE as i64);
        let shift = 12 - size_of::<CTlbEntry>().trailing_zeros();
        let mask = (CTLB_MASK as i32) * size_of::<CTlbEntry>() as i32;
        let o = offset_of!(Mm, ctlb);
        self.c.tee(A).op(&[WRAP]).i32(shift as i32).op(&[I32_SHR_U]).i32(mask).op(&[I32_AND]).get(MM).op(&[I32_ADD]).tee(T);
        self.c.mem(I64_LOAD, o + offset_of!(CTlbEntry, tag)).get(A).op(&[I64_EQ, IF, I64]);
        self.c.get(T).mem(I32_LOAD, o + offset_of!(CTlbEntry, base)).mem(I64_LOAD, offset_of!(CodePage, hash));
        self.c.op(&[ELSE]).i64(!hash as i64).op(&[END]);
        self.c.i64(hash as i64).op(&[I64_NE, IF, VOID]);
        self.labels.extend([Label::Other, Label::Other]);
        self.pc(self.blocks[b].at * 2);
        self.c.set(NPC);
        self.exit(self.dirty_in[b], true);
        self.labels.truncate(self.labels.len() - 2);
        self.c.op(&[END]).i32(1).set(ok).op(&[END]);
    }

    fn tree(&mut self, b: usize) {
        self.load(self.loads[b]);
        let merges: Vec<usize> = self.children[b].iter().copied().filter(|c| self.merge[*c]).collect();
        if self.head[b] {
            self.c.op(&[w::LOOP, w::VOID]);
            self.labels.push(Label::Loop(b));
            let start = self.blocks[b].at * 2;
            self.c.get(BUDGET).i32(1).op(&[w::I32_SUB]).tee(BUDGET).i32(0).op(&[w::I32_LT_S, w::IF, w::VOID]);
            self.labels.push(Label::Other);
            self.c.i64(leave(start)).set(OFF);
            self.exit(self.dirty_in[b], false);
            self.labels.pop();
            self.c.op(&[w::END]);
        }
        self.within(b, &merges);
        if self.head[b] {
            self.labels.pop();
            self.c.op(&[w::END]);
        }
    }

    fn within(&mut self, b: usize, merges: &[usize]) {
        let Some((&y, rest)) = merges.split_first() else {
            self.block(b);
            return;
        };
        self.c.op(&[w::BLOCK, w::VOID]);
        self.labels.push(Label::Block(y));
        self.within(b, rest);
        self.labels.pop();
        self.c.op(&[w::END]);
        self.tree(y);
    }

    fn exit(&mut self, set: u64, chain: bool) {
        let d = self.labels.iter().rev().position(|l| *l == Label::Exit(set, chain)).unwrap() as u32;
        self.c.n(w::BR, d);
        self.exits.insert((set, chain));
    }
    /// Return to the interpreter at the page offset in OFF.
    fn trap(&mut self) {
        self.exit(self.dirty, false);
    }

    fn pc(&mut self, off: i64) {
        self.c.get(PVA).i64(off).op(&[w::I64_ADD]);
    }

    /// `b` enters the loop that begins with `t`: what is loaded before it
    fn loads_from(&self, b: usize, t: usize, rank: &[usize]) -> u64 {
        if rank[t] > rank[b] { self.loads[t] } else { 0 }
    }

    fn load(&mut self, set: u64) {
        for r in 0..64 {
            if set >> r & 1 == 1 {
                self.c.get(CPU).mem(w::I64_LOAD, reg_offset(r)).set(self.local[r] - 1);
            }
        }
    }
    fn write_back(&mut self, set: u64) {
        for r in 0..64 {
            if set >> r & 1 == 1 {
                self.c.get(CPU).get(self.local[r] - 1).mem(w::I64_STORE, reg_offset(r));
            }
        }
    }

    /// Go on at the address in NPC, outside the region.
    fn chain(&mut self, b: usize) {
        self.exit(self.dirty_out[b], true);
    }

    fn goto(&mut self, from: usize, d: Dest) {
        match d {
            Dest::Out(off) => {
                self.pc(off);
                self.c.set(NPC);
                self.chain(from);
            }
            Dest::Block(t) => {
                let want = |l: &Label| match l {
                    Label::Block(b) | Label::Loop(b) => *b == t,
                    Label::Exit(..) | Label::Other => false,
                };
                let back = self.dirty_out[from] & !(self.valid_in[t] & !self.loads[t]);
                let at = self.labels.iter().rposition(want);
                if !at.is_some_and(|at| matches!(self.labels[at], Label::Loop(_))) {
                    self.write_back(back);
                }
                match at {
                    Some(at) => {
                        let d = (self.labels.len() - 1 - at) as u32;
                        self.c.n(w::BR, d);
                    }
                    None => self.tree(t),
                }
            }
        }
    }

    fn block(&mut self, b: usize) {
        self.guard(b);
        self.near = self.in_loop[b];
        self.vector_block(b);
        let insns = std::mem::take(&mut self.blocks[b].insns);
        let members = std::mem::take(&mut self.members[b]);
        (self.valid, self.dirty) = (self.valid_in[b], self.dirty_in[b]);
        for (n, (s, i)) in insns.iter().enumerate() {
            let missing = needs(i) & !self.valid;
            self.load(missing);
            self.one(*s, i, members[n]);
            let d = effects(i).1;
            self.valid |= missing | d;
            self.dirty |= d;
        }
        let term = std::mem::replace(&mut self.blocks[b].term, Term::Stop(0));
        match term {
            Term::Goto(d) => self.goto(b, d),
            Term::Stop(s) => {
                self.c.i64(leave(s * 2)).set(OFF);
                self.trap();
            }
            Term::If(i, yes, no) => {
                self.cond(&i);
                self.c.op(&[w::IF, w::VOID]);
                self.labels.push(Label::Other);
                self.goto(b, yes);
                self.labels.pop();
                self.c.op(&[w::END]);
                self.goto(b, no);
            }
            Term::Dynamic(known) => {
                for (s, d) in known {
                    self.c.get(NPC);
                    self.pc(s * 2);
                    self.c.op(&[w::I64_EQ, w::IF, w::VOID]);
                    self.labels.push(Label::Other);
                    self.goto(b, d);
                    self.labels.pop();
                    self.c.op(&[w::END]);
                }
                self.chain(b);
            }
        }
    }

    fn cond(&mut self, i: &Insn) {
        use Op::*;
        if i.op == AddiBne {
            self.x(i.rd);
        } else {
            self.x(i.rs1);
        }
        self.x(i.rs2);
        self.c.op(&[match i.op {
            Beq | BeqFar => w::I64_EQ,
            Bne | BneFar | AddiBne => w::I64_NE,
            Blt | BltFar => w::I64_LT_S,
            Bge | BgeFar => w::I64_GE_S,
            Bltu | BltuFar => w::I64_LT_U,
            _ => w::I64_GE_U,
        }]);
    }

    fn cuts(&mut self, s: i64) -> Vec<i32> {
        let d = s.div_euclid(SLOTS as i64);
        let n = s.rem_euclid(SLOTS as i64) as u16;
        // SAFETY: as in `insn`
        self.page(d).and_then(|p| unsafe { (*p).jit.cuts.get(&n) }).map_or(Vec::new(), |c| c.at.clone())
    }

    /// The values of all integer registers and, last, of the memory at the
    /// start of each block. The root of memory changes where something else
    /// than a store may have changed translations.
    fn values(&self, first: &[u32]) -> Vec<[Value; 33]> {
        let n = self.blocks.len();
        let at_start = |b: usize| -> [Value; 33] {
            std::array::from_fn(|r| Value { root: if r == 0 { ZERO } else { 2 + (33 * b + r) as u32 }, offset: 0 })
        };
        let mut known: Vec<Option<[Value; 33]>> = vec![None; n];
        known[0] = Some(at_start(0));
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &self.order {
                let Some(mut v) = known[b] else { continue };
                for (k, (s, i)) in self.blocks[b].insns.iter().enumerate() {
                    step(&mut v, *s, i, first[b] + 33 * k as u32);
                }
                for t in self.succ(b) {
                    let new = match &known[t] {
                        None => v,
                        Some(old) => {
                            let other = at_start(t);
                            std::array::from_fn(|r| if old[r] == v[r] { v[r] } else { other[r] })
                        }
                    };
                    if known[t] != Some(new) {
                        known[t] = Some(new);
                        changed = true;
                    }
                }
            }
        }
        known.into_iter().enumerate().map(|(b, v)| v.unwrap_or_else(|| at_start(b))).collect()
    }

    /// Find accesses that can use the translation of another one.
    fn find_groups(&mut self) {
        // Numbers for values: two fixed ones, 33 for the start of each block,
        // then 33 for each instruction
        let n = self.blocks.len();
        let mut next = 2 + 33 * n as u32;
        let mut numbers = Vec::new();
        for b in &self.blocks {
            numbers.push(next);
            next += 33 * b.insns.len() as u32;
        }
        let start = self.values(&numbers);
        self.members.resize_with(n, Vec::new);
        // Accesses of each block: number, address, size, write; and the memory
        let mut all: Vec<Vec<(usize, Value, i64, bool, u32)>> = vec![Vec::new(); n];
        let mut cuts: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
        for b in self.order.clone() {
            let insns = std::mem::take(&mut self.blocks[b].insns);
            let mut v = start[b];
            for (k, (s, i)) in insns.iter().enumerate() {
                let access = match size(i.op) {
                    Some((size, write)) => Some((v[i.rs1 as usize & 31], i.imm as i64, size as i64, write)),
                    None if i.op == Op::LdPcRel => Some((Value { root: HERE, offset: s * 2 }, i.imm as i64, 8, false)),
                    None => None,
                };
                if let Some((base, imm, size, write)) = access {
                    if base.root != ZERO {
                        if base.root != HERE {
                            let c = cuts.entry(base.root).or_default();
                            c.extend(self.cuts(*s).iter().map(|c| base.offset.wrapping_add(*c as i64)));
                        }
                        all[b].push((k, base.plus(imm), size, write, v[32].root));
                    }
                }
                step(&mut v, *s, i, numbers[b] + 33 * k as u32);
            }
            self.members[b] = vec![None; insns.len()];
            self.blocks[b].insns = insns;
        }
        // Blocks with the groups that were there before: a block comes after
        // all that dominate it.
        let mut work = vec![(0, Vec::<(u32, u32, usize)>::new())];
        while let Some((b, mut open)) = work.pop() {
            for (k, v, size, write, memory) in std::mem::take(&mut all[b]) {
                let none = Vec::new();
                let cuts = cuts.get(&v.root).unwrap_or(&none);
                let fits = |g: &&(u32, u32, usize)| {
                    if (g.0, g.1) != (v.root, memory) {
                        return false;
                    }
                    let g = &self.groups[g.2];
                    let (min, end) = (g.min.min(v.offset), g.end.max(v.offset.wrapping_add(size)));
                    let here = g.block == b;
                    // A store that may not happen must not ask for a page that
                    // can be written to.
                    (g.write || !write || here)
                        && end > min
                        && ((min, end) == (g.min, g.end) || end - min <= if here { GROUP } else { FAR })
                        && !cuts.iter().any(|c| min < *c && *c < end)
                        && (v.root != HERE || min >> 12 == (end - 1) >> 12)
                };
                let found = open.iter().rfind(fits).map(|g| g.2);
                let group = found.unwrap_or_else(|| {
                    self.groups.push(Group { min: v.offset, end: v.offset.wrapping_add(size), write, block: b, count: 0, local: 0 });
                    open.push((v.root, memory, self.groups.len() - 1));
                    self.groups.len() - 1
                });
                let g = &mut self.groups[group];
                g.min = g.min.min(v.offset);
                g.end = g.end.max(v.offset.wrapping_add(size));
                g.write |= write;
                g.count += 1;
                self.members[b][k] = Some(Member { group, first: found.is_none(), at: v.offset });
            }
            work.extend(self.children[b].iter().map(|c| (*c, open.clone())));
        }
        for g in self.groups.iter_mut().filter(|g| g.count > 1) {
            g.local = self.h_base + self.h_used;
            self.h_used += 1;
        }
    }

    /// Push an integer register.
    fn x(&mut self, r: u8) {
        if r == 0 || r == X0 {
            self.c.i64(0);
        } else {
            self.c.get(self.local[r as usize] - 1);
        }
    }
    fn set_x(&mut self, r: u8) {
        if r == 0 || r == X0 {
            self.c.op(&[w::DROP]);
        } else {
            self.c.set(self.local[r as usize] - 1);
        }
    }
    fn f(&mut self, r: u8) {
        self.c.get(self.local[32 + r as usize] - 1);
    }
    fn set_f(&mut self, r: u8) {
        self.c.set(self.local[32 + r as usize] - 1);
    }
    fn fd(&mut self, r: u8) {
        self.f(r);
        self.c.op(&[w::F64_REINTERPRET]);
    }
    /// Push a float32 after the NaN-boxing check.
    fn fs(&mut self, r: u8) {
        self.f(r);
        self.c.op(&[w::WRAP]).i32(0x7fc0_0000);
        self.f(r);
        self.c.i64(32).op(&[w::I64_SHR_U]).i64(0xffff_ffff).op(&[w::I64_EQ, w::SELECT, w::F32_REINTERPRET]);
    }
    fn put_d(&mut self, rd: u8) {
        self.c.tee(FD).op(&[w::I64_REINTERPRET]).i64(0x7ff8 << 48).get(FD).get(FD).op(&[w::F64_EQ, w::SELECT]);
        self.set_f(rd);
    }
    fn put_s(&mut self, rd: u8) {
        self.c.tee(FS).op(&[w::I32_REINTERPRET]).i32(0x7fc0_0000).get(FS).get(FS).op(&[w::F32_EQ, w::SELECT, w::EXT_U]);
        self.c.i64(-1 << 32).op(&[w::I64_OR]);
        self.set_f(rd);
    }

    /// Push the host address for `span` bytes at the address in A. If it is not
    /// known, leave so that the interpreter goes on at the slot `miss`; without
    /// one push 0. Never calls anything: V8 would save all registers for that.
    fn translate(&mut self, base: u8, span: i32, write: bool, miss: Option<i64>) {
        use w::*;
        let spot = self.spots.get(&(base, write)).copied().filter(|_| self.near && miss.is_some());
        if let Some(s) = spot {
            self.c.get(A).get(s.page).op(&[I64_SUB]).tee(B).i64(4096 - span as i64).op(&[I64_LE_U, IF, I32]);
            self.labels.push(Label::Other);
            self.c.get(s.host).get(B).op(&[WRAP, I32_ADD, ELSE]);
        }
        let add = self.tlb(span, write);
        if let Some(s) = miss {
            self.c.op(&[I64_NE, IF, VOID]);
            self.labels.push(Label::Other);
            self.c.i64(leave(s * 2) | ((span as i64) << 1 | write as i64) << 48).set(OFF);
            self.trap();
            self.labels.pop();
            self.c.op(&[END]);
            self.c.get(T).mem(I32_LOAD, add).get(A).op(&[WRAP, I32_ADD]);
        } else {
            self.c.op(&[I64_EQ, IF, I32]).get(T).mem(I32_LOAD, add).get(A).op(&[WRAP, I32_ADD, ELSE]).i32(0).op(&[END]);
        }
        if let Some(s) = spot {
            self.c.get(A).i64(!4095).op(&[I64_AND]).set(s.page);
            self.c.tee(T).i32(!4095).op(&[I32_AND]).set(s.host).get(T).op(&[END]);
            self.labels.pop();
        }
    }

    /// T = address of the TLB entry for the address in A. Pushes its tag and
    /// what that should be.
    fn tlb(&mut self, span: i32, write: bool) -> usize {
        use w::*;
        let bits = size_of::<TlbEntry>().trailing_zeros();
        let o = if write { offset_of!(Mm, tlb_w) } else { offset_of!(Mm, tlb_r) };
        self.c.get(A).op(&[WRAP]).i32(12 - bits as i32).op(&[I32_SHR_U]).i32((TLB_MASK as i32) << bits).op(&[I32_AND]);
        self.c.get(MM).op(&[I32_ADD]).tee(T).mem(I64_LOAD, o + offset_of!(TlbEntry, tag)).get(A);
        if span > 1 {
            self.c.i64(span as i64 - 1).op(&[I64_ADD]);
        }
        self.c.i64(!4095).op(&[I64_AND]);
        o + offset_of!(TlbEntry, add)
    }

    /// Local with a host address, and the offset of an access from there
    fn place(&mut self, s: i64, i: &Insn, size: i32, write: bool, member: Option<Member>) -> (u32, usize) {
        let base = if i.op == Op::LdPcRel { 0 } else { i.rs1 };
        let g = member.map(|m| (&self.groups[m.group], m)).filter(|g| g.0.count > 1);
        let Some((&Group { min, end, write: any, local, .. }, m)) = g else {
            self.address(s, i, 0);
            self.translate(base, size, write, Some(s));
            self.c.set(T);
            return (T, 0);
        };
        if m.first {
            self.address(s, i, min - m.at);
            self.translate(base, (end - min) as i32, any, Some(s));
            self.c.set(local);
        }
        (local, (m.at - min) as usize)
    }

    /// Emit a memory access. Loads leave the value on the stack.
    fn access(&mut self, s: i64, i: &Insn, member: Option<Member>) {
        use w::*;
        let (sz, write) = size(i.op).unwrap();
        let direct = match i.op {
            Op::Lb => I64_LOAD8_S,
            Op::Lbu => I64_LOAD8_U,
            Op::Lh => I64_LOAD16_S,
            Op::Lhu => I64_LOAD16_U,
            Op::Lw => I64_LOAD32_S,
            Op::Lwu | Op::Flw => I64_LOAD32_U,
            Op::Ld | Op::Fld => I64_LOAD,
            Op::Sb => I64_STORE8,
            Op::Sh => I64_STORE16,
            Op::Sw | Op::Fsw => I64_STORE32,
            _ => I64_STORE,
        };
        let (addr, offset) = self.place(s, i, sz, write, member);
        self.c.get(addr);
        if matches!(i.op, Op::Fsw | Op::Fsd) {
            self.f(i.rs2);
        } else if write {
            self.x(i.rs2);
        }
        self.c.mem(direct, offset);
    }

    /// A = address of an access + offset
    fn address(&mut self, s: i64, i: &Insn, offset: i64) {
        if i.op == Op::LdPcRel {
            self.pc(s * 2 + i.imm as i64 + offset);
        } else {
            self.x(i.rs1);
            let n = i.imm as i64 + offset;
            if n != 0 {
                self.c.i64(n).op(&[w::I64_ADD]);
            }
        }
        self.c.set(A);
    }

    /// Consume a result like that of `rt_slow`.
    fn check(&mut self, s: i64, len: i64) {
        use w::*;
        self.c.tee(T).op(&[IF, VOID]);
        self.labels.push(Label::Other);
        self.c.i64(leave(s * 2)).i64(leave((s + len) * 2)).get(T).i32(1).op(&[I32_EQ, SELECT]).set(OFF);
        self.trap();
        self.labels.pop();
        self.c.op(&[END]);
    }

    fn one(&mut self, s: i64, i: &Insn, member: Option<Member>) {
        use w::*;
        let here = s * 2;
        let (rd, a, b, imm) = (i.rd, i.rs1, i.rs2, i.imm as i64);

        // rd = a op b
        macro_rules! rr {
            ($($o:expr),*) => {{
                self.x(a);
                self.x(b);
                self.c.op(&[$($o),*]);
                self.set_x(rd);
            }};
        }
        // rd = a op imm
        macro_rules! ri {
            ($v:expr, $($o:expr),*) => {{
                self.x(a);
                self.c.i64($v).op(&[$($o),*]);
                self.set_x(rd);
            }};
        }
        // 32-bit operations
        macro_rules! rr32 {
            ($($o:expr),*) => {{
                self.x(a);
                self.c.op(&[WRAP]);
                self.x(b);
                self.c.op(&[WRAP, $($o),*]);
                self.set_x(rd);
            }};
        }
        macro_rules! ri32 {
            ($($o:expr),*) => {{
                self.x(a);
                self.c.op(&[WRAP]).i32(imm as i32).op(&[$($o),*]);
                self.set_x(rd);
            }};
        }
        macro_rules! un {
            ($($o:expr),*) => {{
                self.x(a);
                self.c.op(&[$($o),*]);
                self.set_x(rd);
            }};
        }
        macro_rules! shadd {
            ($sh:expr, $uw:expr) => {{
                self.x(a);
                if $uw {
                    self.c.op(&[WRAP, EXT_U]);
                }
                self.c.i64($sh).op(&[I64_SHL]);
                self.x(b);
                self.c.op(&[I64_ADD]);
                self.set_x(rd);
            }};
        }
        macro_rules! minmax {
            ($o:expr) => {{
                self.x(a);
                self.x(b);
                self.x(a);
                self.x(b);
                self.c.op(&[$o, SELECT]);
                self.set_x(rd);
            }};
        }
        // rd = a op (1 << b)
        macro_rules! bit {
            ($o:expr, $not:expr) => {{
                self.x(a);
                self.c.i64(1);
                self.x(b);
                self.c.op(&[I64_SHL]);
                if $not {
                    self.c.i64(-1).op(&[I64_XOR]);
                }
                self.c.op(&[$o]);
                self.set_x(rd);
            }};
        }
        macro_rules! fp {
            (d $o:expr) => {{
                self.fd(a);
                self.fd(b);
                self.c.op(&[$o]);
                self.put_d(rd);
            }};
            (s $o:expr) => {{
                self.fs(a);
                self.fs(b);
                self.c.op(&[$o]);
                self.put_s(rd);
            }};
            (c $o:expr) => {{
                self.fd(a);
                self.fd(b);
                self.c.op(&[$o, EXT_U]);
                self.set_x(rd);
            }};
        }

        match i.op {
            Op::Nop | Op::Fence | Op::FenceI | Op::J => {}
            Op::Lui => {
                self.c.i64(imm);
                self.set_x(rd);
            }
            Op::Auipc | Op::PcRel => {
                self.pc(here + imm);
                self.set_x(rd);
            }
            Op::LdPcRel => {
                let (addr, offset) = self.place(s, i, 8, false, member);
                self.c.get(addr).mem(I64_LOAD, offset);
                self.set_x(rd);
            }
            Op::Jal | Op::JalFar | Op::CallFar => {
                if x(rd) != 0 {
                    self.pc((s + len(i)) * 2);
                    self.set_x(rd);
                }
            }
            Op::Jalr | Op::Ret => {
                self.x(a);
                if imm != 0 {
                    self.c.i64(imm).op(&[I64_ADD]);
                }
                self.c.i64(-2).op(&[I64_AND]).set(NPC);
                if i.op == Op::Jalr && x(rd) != 0 {
                    self.pc((s + len(i)) * 2);
                    self.set_x(rd);
                }
            }
            Op::Beq | Op::Bne | Op::Blt | Op::Bge | Op::Bltu | Op::Bgeu => {}
            Op::BeqFar | Op::BneFar | Op::BltFar | Op::BgeFar | Op::BltuFar | Op::BgeuFar => {}
            Op::AddiBne => {
                self.x(rd);
                self.c.i64(i.imm as u8 as i8 as i64).op(&[I64_ADD]);
                self.set_x(rd);
            }
            Op::SlliSrli => {
                self.x(a);
                self.c.i64(imm & 63).op(&[I64_SHL]).i64(imm >> 8).op(&[I64_SHR_U]);
                self.set_x(rd);
            }

            Op::Lb | Op::Lh | Op::Lw | Op::Ld | Op::Lbu | Op::Lhu | Op::Lwu => {
                self.access(s, i, member);
                self.set_x(rd);
            }
            Op::Flw => {
                self.access(s, i, member);
                self.c.i64(-1 << 32).op(&[I64_OR]);
                self.set_f(rd);
            }
            Op::Fld => {
                self.access(s, i, member);
                self.set_f(rd);
            }
            Op::Sb | Op::Sh | Op::Sw | Op::Sd | Op::Fsw | Op::Fsd => self.access(s, i, member),

            Op::Addi if a == 0 => {
                self.c.i64(imm);
                self.set_x(rd);
            }
            Op::Addi if imm == 0 => un!(),
            Op::Addi => ri!(imm, I64_ADD),
            Op::Slti => ri!(imm, I64_LT_S, EXT_U),
            Op::Sltiu => ri!(imm, I64_LT_U, EXT_U),
            Op::Xori => ri!(imm, I64_XOR),
            Op::Ori => ri!(imm, I64_OR),
            Op::Andi => ri!(imm, I64_AND),
            Op::Slli => ri!(imm, I64_SHL),
            Op::Srli => ri!(imm, I64_SHR_U),
            Op::Srai => ri!(imm, I64_SHR_S),
            Op::Addiw if imm == 0 => un!(I64_EXT32),
            Op::Addiw => ri32!(I32_ADD, EXT_S),
            Op::Slliw => ri32!(I32_SHL, EXT_S),
            Op::Srliw => ri32!(I32_SHR_U, EXT_S),
            Op::Sraiw => ri32!(I32_SHR_S, EXT_S),
            Op::SlliUw => {
                self.x(a);
                self.c.op(&[WRAP, EXT_U]).i64(imm).op(&[I64_SHL]);
                self.set_x(rd);
            }

            Op::Add => rr!(I64_ADD),
            Op::Sub => rr!(I64_SUB),
            Op::Sll => rr!(I64_SHL),
            Op::Slt => rr!(I64_LT_S, EXT_U),
            Op::Sltu => rr!(I64_LT_U, EXT_U),
            Op::Xor => rr!(I64_XOR),
            Op::Srl => rr!(I64_SHR_U),
            Op::Sra => rr!(I64_SHR_S),
            Op::Or => rr!(I64_OR),
            Op::And => rr!(I64_AND),
            Op::Addw => rr32!(I32_ADD, EXT_S),
            Op::Subw => rr32!(I32_SUB, EXT_S),
            Op::Sllw => rr32!(I32_SHL, EXT_S),
            Op::Srlw => rr32!(I32_SHR_U, EXT_S),
            Op::Sraw => rr32!(I32_SHR_S, EXT_S),
            Op::Mul => rr!(I64_MUL),
            Op::Mulw => rr!(I64_MUL, I64_EXT32),
            Op::Mulhu | Op::Mulh | Op::Mulhsu => self.mulh(i),
            Op::Div => {
                self.x(b);
                self.c.op(&[I64_EQZ, IF, I64]).i64(-1).op(&[ELSE]);
                self.x(b);
                self.c.i64(-1).op(&[I64_EQ, IF, I64]).i64(0);
                self.x(a);
                self.c.op(&[I64_SUB, ELSE]);
                self.x(a);
                self.x(b);
                self.c.op(&[I64_DIV_S, END, END]);
                self.set_x(rd);
            }
            Op::Divu | Op::Rem | Op::Remu => {
                self.x(b);
                self.c.op(&[I64_EQZ, IF, I64]);
                if i.op == Op::Divu {
                    self.c.i64(-1);
                } else {
                    self.x(a);
                }
                self.c.op(&[ELSE]);
                self.x(a);
                self.x(b);
                self.c.op(&[match i.op {
                    Op::Divu => I64_DIV_U,
                    Op::Rem => I64_REM_S,
                    _ => I64_REM_U,
                }, END]);
                self.set_x(rd);
            }
            Op::Divw | Op::Remw | Op::Divuw | Op::Remuw => {
                let signed = matches!(i.op, Op::Divw | Op::Remw);
                let e: &[u8] = if signed { &[I64_EXT32] } else { &[WRAP, EXT_U] };
                self.x(b);
                self.c.op(&[WRAP, I32_EQZ, IF, I64]);
                if matches!(i.op, Op::Divw | Op::Divuw) {
                    self.c.i64(-1);
                } else {
                    self.x(a);
                }
                self.c.op(&[ELSE]);
                self.x(a);
                self.c.op(e);
                self.x(b);
                self.c.op(e).op(&[match i.op {
                    Op::Divw => I64_DIV_S,
                    Op::Divuw => I64_DIV_U,
                    Op::Remw => I64_REM_S,
                    _ => I64_REM_U,
                }, END, I64_EXT32]);
                self.set_x(rd);
            }

            Op::AddUw => shadd!(0, true),
            Op::Sh1add => shadd!(1, false),
            Op::Sh2add => shadd!(2, false),
            Op::Sh3add => shadd!(3, false),
            Op::Sh1addUw => shadd!(1, true),
            Op::Sh2addUw => shadd!(2, true),
            Op::Sh3addUw => shadd!(3, true),
            Op::Andn | Op::Orn => {
                self.x(a);
                self.x(b);
                self.c.i64(-1).op(&[I64_XOR, if i.op == Op::Andn { I64_AND } else { I64_OR }]);
                self.set_x(rd);
            }
            Op::Xnor => {
                self.x(a);
                self.x(b);
                self.c.op(&[I64_XOR]).i64(-1).op(&[I64_XOR]);
                self.set_x(rd);
            }
            Op::Min => minmax!(I64_LT_S),
            Op::Minu => minmax!(I64_LT_U),
            Op::Max => minmax!(I64_GE_S),
            Op::Maxu => minmax!(I64_GE_U),
            Op::Rol => rr!(I64_ROTL),
            Op::Ror => rr!(I64_ROTR),
            Op::Rolw => rr32!(I32_ROTL, EXT_S),
            Op::Rorw => rr32!(I32_ROTR, EXT_S),
            Op::Rori => ri!(imm, I64_ROTR),
            Op::Roriw => ri32!(I32_ROTR, EXT_S),
            Op::Clz => un!(I64_CLZ),
            Op::Ctz => un!(I64_CTZ),
            Op::Cpop => un!(I64_POPCNT),
            Op::Clzw => un!(WRAP, I32_CLZ, EXT_U),
            Op::Ctzw => un!(WRAP, I32_CTZ, EXT_U),
            Op::Cpopw => un!(WRAP, I32_POPCNT, EXT_U),
            Op::SextB => un!(I64_EXT8),
            Op::SextH => un!(I64_EXT16),
            Op::ZextH => ri!(0xffff, I64_AND),
            Op::Rev8 => {
                // swap bytes, then halves, then words
                self.x(a);
                self.c.set(A);
                for (sh, m) in [(8, 0x00ff_00ff_00ff_00ff), (16, 0x0000_ffff_0000_ffff)] {
                    self.c.get(A).i64(sh).op(&[I64_SHR_U]).i64(m).op(&[I64_AND]);
                    self.c.get(A).i64(m).op(&[I64_AND]).i64(sh).op(&[I64_SHL, I64_OR]).set(A);
                }
                self.c.get(A).i64(32).op(&[I64_ROTL]);
                self.set_x(rd);
            }
            Op::OrcB => {
                let lo = 0x7f7f_7f7f_7f7f_7f7f;
                self.x(a);
                self.c.i64(lo).op(&[I64_AND]).i64(lo).op(&[I64_ADD]);
                self.x(a);
                self.c.op(&[I64_OR]).i64(!lo).op(&[I64_AND]).i64(7).op(&[I64_SHR_U]).i64(255).op(&[I64_MUL]);
                self.set_x(rd);
            }
            Op::Bclr => bit!(I64_AND, true),
            Op::Binv => bit!(I64_XOR, false),
            Op::Bset => bit!(I64_OR, false),
            Op::Bext => {
                self.x(a);
                self.x(b);
                self.c.op(&[I64_SHR_U]).i64(1).op(&[I64_AND]);
                self.set_x(rd);
            }
            Op::Bclri => ri!(!(1i64 << (imm & 63)), I64_AND),
            Op::Binvi => ri!(1i64 << (imm & 63), I64_XOR),
            Op::Bseti => ri!(1i64 << (imm & 63), I64_OR),
            Op::Bexti => {
                self.x(a);
                self.c.i64(imm).op(&[I64_SHR_U]).i64(1).op(&[I64_AND]);
                self.set_x(rd);
            }
            Op::CzeroEqz | Op::CzeroNez => {
                if i.op == Op::CzeroEqz {
                    self.c.i64(0);
                    self.x(a);
                } else {
                    self.x(a);
                    self.c.i64(0);
                }
                self.x(b);
                self.c.op(&[I64_EQZ, SELECT]);
                self.set_x(rd);
            }

            Op::FaddD => fp!(d F64_ADD),
            Op::FsubD => fp!(d F64_SUB),
            Op::FmulD => fp!(d F64_MUL),
            Op::FaddS => fp!(s F32_ADD),
            Op::FsubS => fp!(s F32_SUB),
            Op::FmulS => fp!(s F32_MUL),
            Op::FeqD => fp!(c F64_EQ),
            Op::FltD => fp!(c F64_LT),
            Op::FleD => fp!(c F64_LE),
            Op::FmvXD => {
                self.f(a);
                self.set_x(rd);
            }
            Op::FmvDX => {
                self.x(a);
                self.set_f(rd);
            }
            Op::FsgnjD => {
                self.f(a);
                self.c.i64(i64::MAX).op(&[I64_AND]);
                self.f(b);
                self.c.i64(i64::MIN).op(&[I64_AND, I64_OR]);
                self.set_f(rd);
            }
            // The divide-by-zero flag needs care.
            Op::FdivD | Op::FdivS => {
                let fmt = if i.op == Op::FdivD { 0x1a00_0053u32 } else { 0x1800_0053 };
                let word = fmt | (b as u32) << 20 | (a as u32) << 15 | 7 << 12 | (rd as u32) << 7;
                self.f(b);
                self.c.i64(1).op(&[I64_SHL, I64_EQZ]);
                if i.op == Op::FdivS {
                    self.f(b);
                    self.c.op(&[WRAP]).i32(1).op(&[I32_SHL, I32_EQZ, I32_OR]);
                }
                self.c.op(&[IF, VOID]);
                self.labels.push(Label::Other);
                self.slow(s, &Insn { op: Op::Fp, rd, rs1: a, rs2: b, imm: word as i32 });
                self.labels.pop();
                self.c.op(&[ELSE]);
                if i.op == Op::FdivD {
                    fp!(d F64_DIV);
                } else {
                    fp!(s F32_DIV);
                }
                self.c.op(&[END]);
            }
            Op::VSet | Op::VLoad | Op::VStore | Op::VArith | Op::Csr => self.vector(s, i),
            Op::Fp if self.fp_inline(s, i.imm as u32) => {}
            _ => self.slow(s, i),
        }
    }

    /// Conversions that are common and exact.
    fn fp_inline(&mut self, s: i64, word: u32) -> bool {
        use w::*;
        let (rd, a, b) = ((word >> 7 & 31) as u8, (word >> 15 & 31) as u8, word >> 20 & 31);
        let (opc, fmt) = (word >> 2 & 31, word >> 25 & 3);
        if opc & 0b11100 == 0b10000 && self.fma && fmt < 2 {
            let (neg_mul, neg_add) = (opc & 2 != 0, matches!(opc & 3, 1 | 3));
            let double = fmt == 1;
            for (r, neg) in [(a, neg_mul), (b as u8, false), ((word >> 27) as u8, neg_add)] {
                if double {
                    self.fd(r);
                } else {
                    self.fs(r);
                }
                if neg {
                    self.c.op(&[if double { F64_NEG } else { F32_NEG }]);
                }
                self.c.op(&[0xfd, if double { 0x14 } else { 0x13 }]); // splat
            }
            if double {
                self.c.op(&[0xfd, 0x87, 0x02, 0xfd, 0x21, 0]); // f64x2.relaxed_madd, extract_lane 0
                self.put_d(rd);
            } else {
                self.c.op(&[0xfd, 0x85, 0x02, 0xfd, 0x1f, 0]);
                self.put_s(rd);
            }
            return true;
        }
        if opc != 0b10100 {
            return false;
        }
        match (word >> 25, b) {
            // fcvt.d.w, fcvt.d.wu
            (0x69, 0 | 1) => {
                self.x(a);
                if b == 0 {
                    self.c.op(&[I64_EXT32, F64_CONVERT_I64_S]);
                } else {
                    self.c.op(&[WRAP, EXT_U, F64_CONVERT_I64_U]);
                }
                self.put_d(rd);
            }
            // fcvt.d.l, fcvt.d.lu
            (0x69, 2 | 3) => {
                self.x(a);
                self.c.op(&[if b == 2 { F64_CONVERT_I64_S } else { F64_CONVERT_I64_U }]);
                self.put_d(rd);
            }
            // fcvt.w.d and fcvt.l.d towards zero; the rest has to set a flag
            (0x61, 0 | 2) if word >> 12 & 7 == 1 => {
                let max = if b == 0 { 2147483648.0f64 } else { 9223372036854775808.0 };
                self.fd(a);
                self.c.op(&[F64_ABS]).i64(max.to_bits() as i64).op(&[F64_REINTERPRET, F64_LT, IF, VOID]);
                self.fd(a);
                self.c.op(&[0xfc, 6]);
                self.set_x(rd);
                self.c.op(&[ELSE]);
                self.labels.push(Label::Other);
                let i = Insn { op: Op::Fp, rd: 0, rs1: 0, rs2: 0, imm: word as i32 };
                self.slow(s, &i);
                self.labels.pop();
                self.c.op(&[END]);
            }
            // fcvt.d.s
            (0x21, 0) => {
                self.fs(a);
                self.c.op(&[F64_PROMOTE]);
                self.put_d(rd);
            }
            // fmv.w.x
            (0x78, 0) => {
                self.x(a);
                self.c.i64(-1 << 32).op(&[I64_OR]);
                self.set_f(rd);
            }
            _ => return false,
        }
        true
    }

    /// Run an instruction through the runtime.
    fn slow(&mut self, s: i64, i: &Insn) {
        let (r, d) = effects(i);
        // Also what it writes: it may leave the register alone.
        self.write_back(r | d);
        self.c.get(CPU).get(MM).i32(i.imm).i32(i.op as i32).n(w::CALL, F_SLOW);
        // On a trap the registers are written back once more, unchanged.
        self.check_then(s, 2, d);
    }

    fn check_then(&mut self, s: i64, len: i64, reload: u64) {
        self.c.set(T);
        self.load(reload);
        self.c.get(T);
        self.check(s, len);
    }

    /// High half of a 64 x 64 bit product.
    fn mulh(&mut self, i: &Insn) {
        use w::*;
        let (a, b) = (i.rs1, i.rs2);
        let lo = 0xffff_ffff;
        let part = |c: &mut Self, r: u8, high: bool| {
            c.x(r);
            if high {
                c.c.i64(32).op(&[I64_SHR_U]);
            } else {
                c.c.i64(lo).op(&[I64_AND]);
            }
        };
        // A = ll >> 32, B = hl + A, C = lh + low(B), result = hh + (B >> 32) + (C >> 32)
        part(self, a, false);
        part(self, b, false);
        self.c.op(&[I64_MUL]).i64(32).op(&[I64_SHR_U]);
        part(self, a, true);
        part(self, b, false);
        self.c.op(&[I64_MUL, I64_ADD]).set(B);
        part(self, a, false);
        part(self, b, true);
        self.c.op(&[I64_MUL]).get(B).i64(lo).op(&[I64_AND, I64_ADD]).set(C);
        part(self, a, true);
        part(self, b, true);
        self.c.op(&[I64_MUL]).get(B).i64(32).op(&[I64_SHR_U, I64_ADD]).get(C).i64(32).op(&[I64_SHR_U, I64_ADD]);
        if i.op != Op::Mulhu {
            self.x(a);
            self.c.i64(63).op(&[I64_SHR_S]);
            self.x(b);
            self.c.op(&[I64_AND, I64_SUB]);
        }
        if i.op == Op::Mulh {
            self.x(b);
            self.c.i64(63).op(&[I64_SHR_S]);
            self.x(a);
            self.c.op(&[I64_AND, I64_SUB]);
        }
        self.set_x(i.rd);
    }
}

fn reg_offset(r: usize) -> usize {
    if r < 32 { offset_of!(Cpu, x) + r * 8 } else { offset_of!(Cpu, f) + (r - 32) * 8 }
}
