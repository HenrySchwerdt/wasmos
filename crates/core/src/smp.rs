//! Several CPUs for one VM.
//!
//! One lock protects everything, and whoever runs code of the kernel or the
//! compiler holds it. A CPU only gives it back while it runs a program; for a
//! missing translation, and for all else that changes common data, it takes it
//! again (`Mm::guard`). Two rules keep programs apart: an address space is
//! never used by two CPUs at once, and neither are two that have writable
//! shared memory.
//!
//! What a running program may still read without the lock, such as decoded
//! code, is only freed when all who could have seen it have come back.

use crate::jit::jit;
use crate::kernel::host;

pub const MAX: usize = 16;

#[derive(Clone, Copy)]
struct One {
    /// In `Kernel::run`
    inside: bool,
    /// The host wants it to leave.
    stop: bool,
    /// How many modules of compiled code are in its function table.
    linked: u32,
    /// Epoch when its program started to run, or 0.
    since: u64,
}

pub struct Smp {
    /// CPUs that the guest may use
    pub count: usize,
    /// Others want the lock while programs run.
    pub live: bool,
    /// Who holds the lock
    pub me: usize,
    /// Goes up whenever something is given up that others may still read.
    epoch: u64,
    /// Modules that the host has compiled. A CPU that comes back links them.
    compiled: u32,
    one: [One; MAX],
}

static mut SMP: Smp = Smp { count: 1, live: false, me: 0, epoch: 1, compiled: 0, one: [One { inside: false, stop: false, linked: 0, since: 0 }; MAX] };

#[inline(always)]
pub fn smp() -> &'static mut Smp {
    // SAFETY: only used by the CPU that holds the lock, except `live`.
    unsafe { &mut *core::ptr::addr_of_mut!(SMP) }
}

impl Smp {
    /// A CPU begins a slice. The host has the lock for it. `late` is the
    /// number of modules that the host has yet to link.
    pub fn enter(&mut self, me: usize, others: bool, late: u32) {
        self.me = me;
        self.one[me] = One { inside: true, stop: false, linked: 0, since: 0 };
        self.has_linked(late);
        jit().publish();
        self.live = others || me != 0;
    }
    pub fn leave(&mut self, me: usize) {
        self.one[me].inside = false;
        jit().publish();
    }
    pub fn stops(&self, me: usize) -> bool {
        self.one[me].stop
    }

    /// This CPU lets go of the lock to run a program.
    pub fn open(&mut self) {
        self.one[self.me].since = self.epoch;
        host().unlock();
    }
    pub fn close(&mut self) {
        lock();
        self.one[self.me].since = 0;
    }

    /// Stamp for something that others may still read.
    pub fn retire(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch - 1
    }
    /// Everything with an older stamp is unused.
    pub fn safe(&self) -> u64 {
        self.one.iter().map(|o| o.since).filter(|s| *s != 0).min().unwrap_or(u64::MAX)
    }
    /// Modules that all CPUs have which might run compiled code.
    pub fn linked(&self) -> u32 {
        self.one.iter().filter(|o| o.inside).map(|o| o.linked).min().unwrap_or(self.compiled)
    }
    /// The one who holds the lock has just linked all but the last few.
    pub fn has_linked(&mut self, late: u32) {
        self.compiled = jit().modules - late;
        self.one[self.me].linked = self.compiled;
    }
}

/// Take the lock in the middle of a program.
#[cold]
#[inline(never)]
pub fn lock() {
    // The host also links new compiled code and adjusts the memory size.
    let r = host().lock();
    let s = smp();
    s.me = r as usize & 255;
    s.one[s.me].stop |= r >> 8 & 1 != 0;
    s.has_linked(r >> 9);
    jit().publish();
}
#[cold]
#[inline(never)]
pub fn unlock() {
    host().unlock();
}
