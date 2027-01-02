//! The CPUs of one VM, see also crates/core/src/smp.rs.
//!
//! The first belongs to `Vm`, and only that one talks to the outside. The
//! others are made when the VM has more than one program to run, and help until
//! nothing is left for them.

use crate::memory::Map;
use crate::module::Ready;
use crate::net::{self, Socket};
use crate::vm::{Cpu, Event, Platform, Step};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use wasmtime::Module;

/// As in the guest
pub const MAX: usize = 16;
/// Looks at the lock before a thread goes to sleep. It is rarely held for long.
const SPIN: usize = 300;

/// Held by whoever runs the kernel of the guest. It is taken and given back in
/// different functions, which the one of the standard library cannot do.
#[derive(Default)]
struct Lock {
    held: AtomicBool,
    waiting: AtomicUsize,
    sleep: Mutex<()>,
    change: Condvar,
}
impl Lock {
    fn take(&self) -> bool {
        !self.held.swap(true, Ordering::SeqCst)
    }
    fn lock(&self) {
        for _ in 0..SPIN {
            if !self.held.load(Ordering::Relaxed) && self.take() {
                return;
            }
            std::hint::spin_loop();
        }
        let mut s = self.sleep.lock().unwrap();
        self.waiting.fetch_add(1, Ordering::SeqCst);
        while !self.take() {
            s = self.change.wait(s).unwrap();
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
    fn unlock(&self) {
        self.held.store(false, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) > 0 {
            drop(self.sleep.lock().unwrap());
            self.change.notify_one();
        }
    }
}

/// Counts as another CPU of the VM for the scheduler, so that the VM pays for it.
pub const COMPILER: usize = 31;

/// Guest code in the order in which it was linked. All CPUs have to do the
/// same, so that the numbers of functions agree.
#[derive(Default)]
pub struct Code {
    /// Size of the table before the code that was compiled in advance
    pub base: u32,
    /// With the size of the table that they need
    pub modules: Vec<(Module, u32)>,
    pub bytes: usize,
    /// Code that still has to be compiled, for the same list
    waiting: VecDeque<(Vec<u8>, u32)>,
    /// Goes up when all of it is forgotten.
    turn: u32,
}

pub struct State {
    pub sink: Box<dyn Fn(Event) + Send>,
    pub pids: BTreeSet<i32>,
    /// Image chunks that the guest waits for.
    pub chunks: Vec<u32>,
    /// Where the memory shows a part of the image: first pages of both. Some
    /// of these pages may have got another use.
    pub shown: BTreeMap<u32, u32>,
    pub sockets: HashMap<u32, Socket>,
    /// One bit for each CPU that has something to do
    active: u32,
    /// How many others than the first run a slice now
    inside: usize,
    /// They have to leave.
    stop: bool,
    failed: Option<Error>,
}

pub struct Cpus {
    pub platform: Platform,
    pub module: Module,
    pub ready: Option<Arc<Ready>>,
    /// Clock of the guest minus the shared one.
    pub offset: f64,
    pub attach: net::Attach,
    /// Limit for the size of the memory
    pub bytes: AtomicUsize,
    /// How many there are
    count: AtomicUsize,
    /// Where the guest has the stacks of the others
    pub stacks: AtomicU32,
    pub map: OnceLock<Arc<Map>>,
    pub code: Mutex<Code>,
    /// Number of `code.modules`, and how many there will be
    pub modules: AtomicUsize,
    pub expected: AtomicUsize,
    /// Compile guest code at once.
    pub wait_for_code: AtomicBool,
    lock: Lock,
    /// Who has the lock, + 1
    holder: AtomicUsize,
    state: Mutex<State>,
    /// One of the others has left.
    left: Condvar,
    others: [Mutex<Option<Box<Cpu>>>; MAX - 1],
}

impl Cpus {
    /// The first CPU has the lock.
    pub fn new(platform: Platform, module: Module, ready: Option<Arc<Ready>>, offset: f64, memory: usize, sink: Box<dyn Fn(Event) + Send>, attach: net::Attach) -> Arc<Self> {
        let r = Self {
            platform,
            module,
            ready,
            offset,
            attach,
            bytes: AtomicUsize::new(memory),
            count: AtomicUsize::new(1),
            stacks: AtomicU32::new(0),
            map: OnceLock::new(),
            code: Mutex::default(),
            modules: AtomicUsize::new(0),
            expected: AtomicUsize::new(0),
            wait_for_code: AtomicBool::new(false),
            lock: Lock::default(),
            holder: AtomicUsize::new(0),
            state: Mutex::new(State {
                sink,
                pids: BTreeSet::new(),
                chunks: Vec::new(),
                shown: BTreeMap::new(),
                sockets: HashMap::new(),
                active: 1,
                inside: 0,
                stop: false,
                failed: None,
            }),
            left: Condvar::new(),
            others: Default::default(),
        };
        r.lock(0);
        Arc::new(r)
    }
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
    pub fn set_count(&self, n: usize) {
        self.count.store(n, Ordering::Relaxed);
    }

    pub fn lock(&self, cpu: usize) {
        self.lock.lock();
        self.holder.store(cpu + 1, Ordering::Relaxed);
    }
    pub fn unlock(&self) {
        self.holder.store(0, Ordering::Relaxed);
        self.lock.unlock();
    }
    /// Does this CPU have the lock? An error can stop it with and without.
    pub fn holds(&self, cpu: usize) -> bool {
        self.holder.load(Ordering::Relaxed) == cpu + 1
    }

    /// Should it end its slice?
    pub fn stops(&self, cpu: usize) -> bool {
        let s = self.state();
        s.failed.is_some() || (s.stop && cpu != 0)
    }
    pub fn fail(&self, error: Error) {
        self.state().failed.get_or_insert(error);
    }
    pub fn check(&self) -> Result<()> {
        self.state().failed.clone().map_or(Ok(()), Err)
    }

    /// The guest could use that many more.
    pub fn wake(self: &Arc<Self>, wanted: u32) {
        let mut s = self.state();
        if s.stop || s.failed.is_some() {
            return;
        }
        let mut new = 0;
        for cpu in (0..self.count.load(Ordering::Relaxed)).filter(|n| s.active >> n & 1 == 0).take(wanted as usize) {
            new |= 1 << cpu;
        }
        s.active |= new;
        drop(s);
        if new != 0 {
            if let Some(core) = self.attach.upgrade() {
                core.start(self, new);
            }
        }
    }

    /// Compile guest code, later and elsewhere.
    pub fn compile(self: &Arc<Self>, code: Vec<u8>, size: u32) {
        let mut c = self.code.lock().unwrap();
        c.waiting.push_back((code, size));
        self.expected.fetch_add(1, Ordering::Release);
        drop(c);
        if let Some(core) = self.attach.upgrade() {
            core.start(self, 1 << COMPILER);
        }
    }
    /// Add a module, unless others have to come first.
    pub fn add_code(&self, module: Module, size: u32) -> bool {
        let mut c = self.code.lock().unwrap();
        let next = self.expected.load(Ordering::Acquire) == c.modules.len();
        if next {
            self.expected.fetch_add(1, Ordering::Release);
            self.linkable(&mut c, module, size);
        }
        next
    }
    fn linkable(&self, c: &mut Code, module: Module, size: u32) {
        c.bytes += module.image_range().end as usize - module.image_range().start as usize;
        c.modules.push((module, size));
        self.modules.store(c.modules.len(), Ordering::Release);
    }
    /// What `COMPILER` does: one module. Is there more?
    pub fn compile_next(&self) -> bool {
        let mut c = self.code.lock().unwrap();
        let (Some((code, size)), turn) = (c.waiting.pop_front(), c.turn) else { return false };
        drop(c);
        let r = self.platform.compiler.guest(&code);
        c = self.code.lock().unwrap();
        if c.turn != turn {
            return !c.waiting.is_empty();
        }
        match r {
            Ok(module) => self.linkable(&mut c, module, size),
            // The next ones need this one in its place. The VM goes on without.
            Err(_) => c.waiting.clear(),
        }
        !c.waiting.is_empty()
    }
    /// Forget all but what was compiled in advance.
    pub fn forget_code(&self, c: &mut Code) {
        c.turn += 1;
        c.waiting.clear();
        c.modules = Vec::new();
        self.modules.store(0, Ordering::Release);
        self.expected.store(0, Ordering::Release);
    }

    /// Do others than this one have something to do?
    pub fn others(&self, cpu: usize) -> bool {
        self.state().active & !(1 << cpu) != 0
    }
    /// The first one begins or ends its work.
    pub fn first(&self, active: bool) {
        let mut s = self.state();
        s.active = s.active & !1 | active as u32;
    }

    /// Let all others leave, and forget them. The first one has the lock.
    pub fn stop(&self) {
        let mut s = self.state();
        s.stop = true;
        if s.inside > 0 {
            self.unlock();
            while s.inside > 0 {
                s = self.left.wait(s).unwrap();
            }
            drop(s);
            self.lock(0);
        } else {
            drop(s);
        }
        for cpu in &self.others {
            cpu.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
    pub fn go_on(&self) {
        self.state().stop = false;
    }

    /// One slice of CPU `cpu`. Returns whether the first one is needed.
    pub fn help(self: &Arc<Self>, cpu: usize, pause: bool) -> Result<(Step, bool)> {
        self.lock(cpu);
        let inside = Inside { cpus: self, cpu };
        {
            let mut s = self.state();
            s.inside += 1;
            if s.stop || s.failed.is_some() || pause {
                s.active &= !(1 << cpu);
                return Ok((Step::Wait, false));
            }
        }
        let mut own = self.others[cpu - 1].lock().unwrap_or_else(|e| e.into_inner());
        let step = match &mut *own {
            Some(c) => c,
            None => own.insert(Box::new(Cpu::join(self, cpu)?)),
        }
        .resume()?;
        drop(own);
        let mut s = self.state();
        let again = matches!(step, Step::Again);
        let alone = s.active & !(1 << cpu) == 0;
        // The first CPU decides when the VM has nothing to do. And a single
        // program is best off there: it needs no lock.
        if again && !alone {
            return Ok((Step::Again, false));
        }
        s.active &= !(1 << cpu);
        drop(s);
        drop(inside);
        Ok((Step::Wait, alone))
    }
}

/// A CPU is in the VM, until this is dropped.
struct Inside<'a> {
    cpus: &'a Cpus,
    cpu: usize,
}
impl Drop for Inside<'_> {
    fn drop(&mut self) {
        self.cpus.state().inside -= 1;
        if self.cpus.holds(self.cpu) {
            self.cpus.unlock();
        }
        self.cpus.left.notify_all();
    }
}
