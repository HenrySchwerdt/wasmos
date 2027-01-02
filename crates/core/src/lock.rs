//! File locks: `flock`, and those of `fcntl` for ranges of bytes.

use crate::abi::*;
use crate::file::{File, FileRef};
use crate::kernel::bump;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
pub enum Owner {
    /// An open file, by address. Copies of the descriptor share the lock.
    File(usize),
    Process(i32),
}
#[derive(Clone, Copy)]
struct Lock {
    ino: u64,
    owner: Owner,
    /// `flock` and `fcntl` do not know of each other.
    whole: bool,
    write: bool,
    start: u64,
    end: u64,
}
static mut LOCKS: Vec<Lock> = Vec::new();
fn locks() -> &'static mut Vec<Lock> {
    // SAFETY: only used inside functions here, none of which calls another
    // user while it has the list.
    unsafe { &mut *core::ptr::addr_of_mut!(LOCKS) }
}

/// Take away what `owner` has in a range. Returns whether there was something.
fn release(ino: u64, owner: Owner, whole: bool, start: u64, end: u64) -> bool {
    let all = locks();
    let mut rest = Vec::new();
    let before = all.len();
    all.retain(|l| {
        if l.ino != ino || l.owner != owner || l.whole != whole || l.end <= start || l.start >= end {
            return true;
        }
        if l.start < start {
            rest.push(Lock { end: start, ..*l });
        }
        if l.end > end {
            rest.push(Lock { start: end, ..*l });
        }
        false
    });
    let some = all.len() != before;
    all.extend(rest);
    some
}
fn conflict(new: &Lock) -> Option<Lock> {
    locks().iter().find(|l| l.ino == new.ino && l.whole == new.whole && l.owner != new.owner && (l.write || new.write) && l.start < new.end && new.start < l.end).copied()
}

/// Nobody has this open file any more.
pub fn file_gone(f: &File) {
    let owner = Owner::File(f as *const File as usize);
    locks().retain(|l| l.owner != owner);
    bump();
}
pub fn process_gone(pid: i32) {
    let n = locks().len();
    locks().retain(|l| l.owner != Owner::Process(pid));
    if locks().len() != n {
        bump();
    }
}
/// A process loses its locks when it closes any descriptor of the file.
pub fn closed(pid: i32, f: &File) {
    if locks().is_empty() {
        return;
    }
    if f.inode().is_some_and(|i| release(i.ino, Owner::Process(pid), false, 0, u64::MAX)) {
        bump();
    }
}

/// Returns false if the caller has to wait, or to give up.
pub fn flock(f: &FileRef, op: u32) -> Result<bool, i32> {
    let Some(i) = f.inode() else { return Ok(true) };
    let write = match op {
        1 => false,
        2 => true,
        8 => {
            unlock_file(f, i.ino);
            return Ok(true);
        }
        _ => return Err(EINVAL),
    };
    let new = Lock { ino: i.ino, owner: owner(f), whole: true, write, start: 0, end: u64::MAX };
    // Changing its kind gives the old one up first.
    unlock_file(f, i.ino);
    if conflict(&new).is_some() {
        return Ok(false);
    }
    f.locked.set(true);
    locks().push(new);
    Ok(true)
}
fn owner(f: &FileRef) -> Owner {
    Owner::File(Rc::as_ptr(f) as usize)
}
fn unlock_file(f: &FileRef, ino: u64) {
    if release(ino, owner(f), true, 0, u64::MAX) {
        bump();
    }
}

/// `struct flock` after its position was resolved
pub struct Range {
    /// 0 to read, 1 to write, 2 for no lock
    pub kind: u16,
    pub start: u64,
    pub end: u64,
}
/// For `fcntl`; `pid` is `None` if the lock belongs to the open file.
pub fn set(f: &FileRef, pid: Option<i32>, r: &Range) -> Result<bool, i32> {
    let Some(i) = f.inode() else { return Err(EINVAL) };
    let new = Lock { ino: i.ino, owner: pid.map_or_else(|| owner(f), Owner::Process), whole: false, write: r.kind == 1, start: r.start, end: r.end };
    if r.kind == 2 {
        if release(new.ino, new.owner, false, r.start, r.end) {
            bump();
        }
        return Ok(true);
    }
    if r.kind > 2 {
        return Err(EINVAL);
    }
    if (new.write && !f.writable()) || (!new.write && !f.readable()) {
        return Err(EBADF);
    }
    if conflict(&new).is_some() {
        return Ok(false);
    }
    if release(new.ino, new.owner, false, r.start, r.end) {
        bump();
    }
    if pid.is_none() {
        f.locked.set(true);
    }
    locks().push(new);
    Ok(true)
}
/// The lock that is in the way: its range and process.
pub fn get(f: &FileRef, pid: Option<i32>, r: &Range) -> Option<(Range, i32)> {
    let new = Lock { ino: f.inode()?.ino, owner: pid.map_or_else(|| owner(f), Owner::Process), whole: false, write: r.kind == 1, start: r.start, end: r.end };
    conflict(&new).map(|l| (Range { kind: l.write as u16, start: l.start, end: l.end }, if let Owner::Process(p) = l.owner { p } else { -1 }))
}
