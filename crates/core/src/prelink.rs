//! Programs whose addresses are already adjusted.
//!
//! A program that can be loaded anywhere has a list of places in its data to
//! which the loader adds the address it got. For large programs that is most
//! of the time of a start, and every process gets its own copy of these pages.
//! Here a program is always loaded at the same address as the last time. So
//! when one starts again, its data is adjusted once, kept like a file, and
//! mapped in place of the original; the loader sees a list that is empty.

use crate::frames::pool;
use crate::fs::{Inode, InodeRef};
use crate::mm::Mm;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

/// How many to remember
const MOST: usize = 256;

struct Entry {
    source: Weak<Inode>,
    /// The file must not have changed.
    version: (u64, u64),
    /// Last use
    used: u64,
    state: State,
}
enum State {
    /// Mapped once.
    Seen,
    /// Cannot be done.
    No,
    Ready {
        data: InodeRef,
        /// Where the start of the file has to be, and the offset there
        head: (u64, u64),
        /// A template has it, so copies of a VM share it.
        pinned: bool,
    },
}

#[derive(Default)]
struct Cache {
    /// By file, address and offset of the mapping
    all: HashMap<(u64, u64, u64), Entry>,
    clock: u64,
}
static mut CACHE: Option<Cache> = None;
fn cache() -> &'static mut Cache {
    // SAFETY: only used by the CPU that has the lock, and only inside the
    // functions here.
    unsafe { (*core::ptr::addr_of_mut!(CACHE)).get_or_insert_with(Cache::default) }
}

/// The file to map instead of `file` for the data of a program at `at`. Only
/// for private mappings that can be written and whose place was chosen by the
/// caller.
pub fn data(mm: &Mm, file: &InodeRef, at: u64, off: u64) -> Option<InodeRef> {
    let c = cache();
    c.clock += 1;
    let (key, version) = ((file.ino, at, off), (file.size.get(), file.mtime.get()));
    let same = |e: &Entry| e.version == version && e.source.upgrade().is_some_and(|s| Rc::ptr_eq(&s, file));
    match c.all.get_mut(&key).filter(|e| same(e)) {
        None => {
            if c.all.len() >= MOST {
                let oldest = c.all.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| *k)?;
                c.all.remove(&oldest);
            }
            c.all.insert(key, Entry { source: Rc::downgrade(file), version, used: c.clock, state: State::Seen });
            return None;
        }
        Some(e) => {
            e.used = c.clock;
            if let State::Seen = e.state {
                e.state = match adjust(file, at, off) {
                    Some(Ok((data, head))) => State::Ready { data, head, pinned: false },
                    Some(Err(())) => State::No,
                    // A part of the file is not there.
                    None => return None,
                };
            }
            let State::Ready { data, head, .. } = &e.state else { return None };
            // A program loader has mapped the start before.
            let ok = mm.vma_at(head.0).is_some_and(|(start, v)| v.file.as_ref().is_some_and(|(i, o)| Rc::ptr_eq(i, file) && head.0 - start + o == head.1));
            ok.then(|| data.clone())
        }
    }
}

/// Free what no process uses; before a snapshot, only what its template does
/// not have.
pub fn evict(snapshot: bool) {
    for e in cache().all.values_mut() {
        if let State::Ready { data, pinned, .. } = &e.state {
            if Rc::strong_count(data) == 1 && !(snapshot && *pinned) {
                e.state = State::Seen;
            }
        }
    }
}
pub fn pin() {
    for e in cache().all.values_mut() {
        if let State::Ready { pinned, .. } = &mut e.state {
            *pinned = true;
        }
    }
}

const LOAD: u32 = 1;
const DYNAMIC: u32 = 2;
const WRITE: u32 = 2;
const RELA: u64 = 7;
const RELASZ: u64 = 8;
const RELAENT: u64 = 9;
const RELRSZ: u64 = 35;
const RELR: u64 = 36;
const RELACOUNT: u64 = 0x6fff_fff9;
const R_RISCV_RELATIVE: u64 = 3;
const PAGE: u64 = 4096;

struct Segment {
    off: u64,
    va: u64,
    size: u64,
}

fn u64s(d: &[u8]) -> impl Iterator<Item = u64> + '_ {
    d.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

type Adjusted = (InodeRef, (u64, u64));
/// `None` if data is missing now, an error if it can never be done.
fn adjust(file: &InodeRef, at: u64, off: u64) -> Option<Result<Adjusted, ()>> {
    macro_rules! need { ($e:expr) => { match $e { Some(v) => v, None => return Some(Err(())) } } }
    let read = |off: u64, n: u64| -> Option<Result<Vec<u8>, ()>> {
        if off.checked_add(n).is_none_or(|end| end > file.size.get()) {
            return Some(Err(()));
        }
        let mut d = vec![0; n as usize];
        file.read_at(off, &mut d).ok()?;
        Some(Ok(d))
    };
    let h = need!(read(0, 64)?.ok());
    let n16 = |o: usize| u16::from_le_bytes([h[o], h[o + 1]]);
    // 64-bit, little endian, RISC-V, can be loaded anywhere
    if h[..6] != *b"\x7fELF\x02\x01" || n16(18) != 243 || n16(16) != 3 || n16(54) != 56 {
        return Some(Err(()));
    }
    let ph = need!(read(u64s(&h[32..40]).next().unwrap(), n16(56) as u64 * 56)?.ok());
    let (mut loads, mut dynamic, mut data) = (Vec::new(), None, None);
    for p in ph.chunks_exact(56) {
        let (kind, flags) = (u32::from_le_bytes(p[..4].try_into().unwrap()), u32::from_le_bytes(p[4..8].try_into().unwrap()));
        let v: Vec<u64> = u64s(&p[8..]).collect();
        let s = Segment { off: v[0], va: v[1], size: v[3] };
        match kind {
            LOAD => {
                if flags & WRITE != 0 && s.off & !(PAGE - 1) == off {
                    data = Some(loads.len());
                }
                loads.push(s);
            }
            DYNAMIC => dynamic = Some(s),
            _ => {}
        }
    }
    let (data, dynamic) = (&loads[need!(data)], need!(dynamic));
    let base = at.wrapping_sub(data.va & !(PAGE - 1));
    // Where an address of the program is in the file
    let place = |va: u64, n: u64| loads.iter().find(|s| va >= s.va && va - s.va <= s.size && s.size - (va - s.va) >= n).map(|s| va - s.va + s.off);
    let inside = |va: u64| va >= data.va && va - data.va <= data.size && data.size - (va - data.va) >= 8;
    let at = need!(place(dynamic.va, dynamic.size));
    let tags: Vec<u64> = u64s(&need!(read(at, dynamic.size)?.ok())).collect();
    let find = |tag: u64| tags.chunks_exact(2).take_while(|t| t[0] != 0).position(|t| t[0] == tag);
    let value = |tag: u64| find(tag).map(|i| tags[i * 2 + 1]);

    let count = value(RELACOUNT).unwrap_or(0);
    let relr = value(RELRSZ).unwrap_or(0);
    if (count == 0 && relr == 0) || !inside(dynamic.va) || !inside(dynamic.va + dynamic.size - 8) {
        return Some(Err(()));
    }
    let mut changes: Vec<(u64, u64)> = Vec::new();
    let entry = |tag: u64, v: u64| find(tag).map(|i| (dynamic.va + i as u64 * 16 + 8, v));
    let mut list = Vec::new();
    if count > 0 {
        let (from, size) = (need!(value(RELA)), need!(value(RELASZ)));
        let bytes = need!(count.checked_mul(24).filter(|b| *b <= size && value(RELAENT) == Some(24)));
        list = need!(read(need!(place(from, bytes)), bytes)?.ok());
        changes.extend([entry(RELA, from + bytes), entry(RELASZ, size - bytes), entry(RELACOUNT, 0)].into_iter().flatten());
    }
    for r in list.chunks_exact(24) {
        let mut r = u64s(r);
        let (va, kind, add) = (r.next().unwrap(), r.next().unwrap(), r.next().unwrap());
        if kind != R_RISCV_RELATIVE || !inside(va) {
            return Some(Err(()));
        }
        changes.push((va, base.wrapping_add(add)));
    }
    if relr > 0 {
        changes.extend(entry(RELRSZ, 0));
        let list = need!(read(need!(place(need!(value(RELR)), relr)), relr)?.ok());
        let mut next = 0;
        let mut add = |va: u64| -> Option<Result<(), ()>> {
            if !inside(va) {
                return Some(Err(()));
            }
            let old = u64s(&need!(read(va - data.va + data.off, 8)?.ok())).next().unwrap();
            changes.push((va, base.wrapping_add(old)));
            Some(Ok(()))
        };
        for w in u64s(&list) {
            if w & 1 == 0 {
                need!(add(w)?.ok());
                next = w + 8;
            } else {
                for i in (1..64).filter(|i| w >> i & 1 != 0) {
                    need!(add(next + (i - 1) * 8)?.ok());
                }
                next += 63 * 8;
            }
        }
    }
    // Not when memory is short.
    let p = pool();
    if p.used() + p.extra + (data.size / PAGE) as usize * 2 > p.limit {
        return None;
    }
    let new = file.part(off, data.off + data.size);
    for (va, v) in changes {
        let o = va - data.va + data.off;
        let n = (PAGE - o % PAGE).min(8) as usize;
        let v = v.to_le_bytes();
        new.write_page(o, &v[..n]).ok()?;
        if n < 8 {
            new.write_page(o + n as u64, &v[n..]).ok()?;
        }
    }
    let first = need!(loads.first());
    Some(Ok((new, (base.wrapping_add(first.va & !(PAGE - 1)), first.off & !(PAGE - 1)))))
}
