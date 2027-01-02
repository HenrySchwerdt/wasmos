//! A VM while it is awake: what the threads of the scheduler run.

use crate::scheduler::{Run, Scheduler};
use crate::cpus::{Cpus, COMPILER};
use crate::vm::{Step, Vm};
use crate::{Error, Result};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::oneshot;

/// While others have yet to take this many bytes that it sent, a VM only runs
/// for a moment when something happens, such as data that it waits for.
const OWED: usize = 16 << 20;
/// Here it stops altogether.
const TOO_MUCH: usize = 4 * OWED;

/// An error ends the VM.
type Job = Box<dyn FnOnce(&mut Option<Vm>) -> Result<()> + Send>;

/// Learns how a VM is doing.
pub trait Observer: Send + Sync {
    /// Called after each slice; `vm.idle` tells if there is more to do.
    fn ran(&self, vm: &mut Vm);
    fn crashed(&self, error: Error);
}

pub struct Core {
    scheduler: Arc<Scheduler>,
    id: AtomicU64,
    vm: Mutex<Option<Vm>>,
    /// The other CPUs of the VM, when it has used them
    cpus: Mutex<Option<Arc<Cpus>>>,
    /// `None` after the end
    inbox: Mutex<Option<VecDeque<Job>>>,
    owed: AtomicUsize,
    observer: Weak<dyn Observer>,
}

impl Core {
    pub fn new(scheduler: Arc<Scheduler>, observer: Weak<dyn Observer>, cpus: f64, weight: f64) -> Arc<Self> {
        let core = Arc::new(Self {
            scheduler,
            id: AtomicU64::new(0),
            vm: Mutex::new(None),
            cpus: Mutex::new(None),
            inbox: Mutex::new(Some(VecDeque::new())),
            owed: AtomicUsize::new(0),
            observer,
        });
        core.id.store(core.scheduler.add(core.clone(), cpus, weight), Ordering::Release);
        core
    }
    pub fn id(&self) -> u64 {
        self.id.load(Ordering::Acquire)
    }

    fn push(&self, job: Job) {
        match &mut *self.inbox.lock().unwrap() {
            Some(inbox) => inbox.push_back(job),
            None => return,
        }
        self.scheduler.wake(self.id());
    }

    /// Do something with the VM before it runs next.
    pub fn post(&self, f: impl FnOnce(&mut Vm) -> Result<()> + Send + 'static) {
        self.push(Box::new(|slot| slot.as_mut().map_or(Ok(()), f)));
    }

    /// The same with the place where the VM is, and an answer.
    pub async fn call<T: Send + 'static>(&self, f: impl FnOnce(&mut Option<Vm>) -> Result<T> + Send + 'static) -> Result<T> {
        let (answer, result) = oneshot::channel();
        self.push(Box::new(move |slot| {
            let r = f(slot);
            let trap = match &r {
                Err(e @ Error::Trap(_)) => Err(e.clone()),
                _ => Ok(()),
            };
            let _ = answer.send(r);
            trap
        }));
        // Without an answer the VM has crashed or was removed.
        result.await.unwrap_or(Err(Error::Gone))
    }

    /// Count bytes that leave the VM until the result is dropped.
    pub fn owe(self: &Arc<Self>, bytes: usize) -> Credit {
        self.owed.fetch_add(bytes, Ordering::AcqRel);
        Credit { core: Arc::downgrade(self), bytes }
    }

    /// Too much that it sent is still waiting.
    pub fn stopped(&self) -> bool {
        self.owed.load(Ordering::Acquire) > OWED
    }

    /// Let more CPUs of the VM run.
    pub fn start(&self, cpus: &Arc<Cpus>, which: u32) {
        let mut own = self.cpus.lock().unwrap();
        if !own.as_ref().is_some_and(|c| Arc::ptr_eq(c, cpus)) {
            *own = Some(cpus.clone());
        }
        drop(own);
        for cpu in (0..32).filter(|n| which >> n & 1 != 0) {
            self.scheduler.wake_cpu(self.id(), cpu);
        }
    }

    /// One slice of another CPU than the first
    fn help(&self, cpu: usize) -> Step {
        let Some(cpus) = self.cpus.lock().unwrap().clone() else { return Step::Wait };
        if cpu == COMPILER {
            return if cpus.compile_next() { Step::Again } else { Step::Wait };
        }
        let r = catch_unwind(AssertUnwindSafe(|| cpus.help(cpu, self.stopped())));
        let (step, first) = r.unwrap_or_else(|_| Err(Error::Vm("internal error".into()))).unwrap_or_else(|e| {
            // The first CPU tells everyone.
            cpus.fail(e);
            (Step::Wait, true)
        });
        if first {
            self.scheduler.wake(self.id());
        }
        step
    }

    fn run(&self, slot: &mut Option<Vm>) -> Result<Step> {
        if let Some(vm) = slot {
            vm.enter()?;
        }
        let r = self.run_first(slot);
        if let Some(vm) = slot {
            vm.leave();
        }
        r
    }

    fn run_first(&self, slot: &mut Option<Vm>) -> Result<Step> {
        let mut event = false;
        loop {
            let Some(job) = self.inbox.lock().unwrap().as_mut().and_then(|i| i.pop_front()) else { break };
            job(slot)?;
            event = true;
        }
        let Some(vm) = slot else { return Ok(Step::Wait) };
        let owed = self.owed.load(Ordering::Acquire);
        if owed > TOO_MUCH || (owed > OWED && !event) {
            vm.idle = None;
            return Ok(Step::Wait);
        }
        let r = vm.step()?;
        vm.idle = match r {
            Step::Again | Step::Others => None,
            Step::Wait => Some(None),
            Step::Until(t) => Some(Some(t)),
        };
        if let Some(o) = self.observer.upgrade() {
            o.ran(vm);
        }
        Ok(r)
    }

    fn crash(&self, slot: &mut Option<Vm>, error: Error) {
        *slot = None;
        self.ended();
        if let Some(o) = self.observer.upgrade() {
            o.crashed(error);
        }
    }
}

impl Run for Core {
    fn step(&self, cpu: usize) -> Step {
        if cpu > 0 {
            return self.help(cpu);
        }
        let mut slot = self.vm.lock().unwrap_or_else(|e| e.into_inner());
        let r = catch_unwind(AssertUnwindSafe(|| self.run(&mut slot)));
        match r {
            Ok(Ok(step)) => return step,
            Ok(Err(e)) => self.crash(&mut slot, e),
            Err(_) => self.crash(&mut slot, Error::Vm("internal error".into())),
        }
        Step::Wait
    }
    fn ended(&self) {
        // Those who wait for an answer learn that there is none.
        let jobs = self.inbox.lock().unwrap().take();
        drop(jobs);
        self.cpus.lock().unwrap().take();
    }
}

pub struct Credit {
    core: Weak<Core>,
    bytes: usize,
}
impl Drop for Credit {
    fn drop(&mut self) {
        let Some(core) = self.core.upgrade() else { return };
        let before = core.owed.fetch_sub(self.bytes, Ordering::AcqRel);
        let now = before - self.bytes;
        if [OWED, TOO_MUCH].iter().any(|limit| before > *limit && now <= *limit) {
            core.scheduler.wake(core.id());
        }
    }
}
