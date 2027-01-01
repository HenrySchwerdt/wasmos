//! Shares a pool of threads between virtual machines.
//!
//! Each VM gets CPU time in proportion to its weight while more want to run
//! than there are threads, and at most `cpus` of one thread. Time is measured,
//! so a busy VM cannot take more than its share from the others. Any thread can
//! run any VM; there is nothing to balance.

use crate::vm::Step;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Milliseconds of its quota that a limited VM may use at once.
const BURST: f64 = 50.0;

pub trait Run: Send + Sync {
    /// Run one slice. Never called from two threads at a time.
    fn step(&self) -> Step;
    /// It was removed.
    fn ended(&self);
}

struct Entry {
    task: Arc<dyn Run>,
    ready: bool,
    running: bool,
    /// Run it then even if nothing happens.
    timer: Option<Instant>,
    /// Virtual time: milliseconds divided by weight
    time: f64,
    /// CPU milliseconds
    used: f64,
    tokens: f64,
    at: Instant,
    cpus: f64,
    weight: f64,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<u64, Entry>,
    next: u64,
    /// Virtual time of the VM that started to run last
    now: f64,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    change: Condvar,
}

pub struct Scheduler {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Scheduler {
    pub fn new(threads: usize) -> std::io::Result<Self> {
        let shared = Arc::new(Shared { state: Mutex::default(), change: Condvar::new() });
        let start = |i| {
            let s = shared.clone();
            std::thread::Builder::new().name(format!("vm-{i}")).stack_size(4 << 20).spawn(move || s.work())
        };
        let threads = (0..threads.max(1)).map(start).collect::<std::io::Result<_>>()?;
        Ok(Self { shared, threads: Mutex::new(threads) })
    }

    pub fn add(&self, task: Arc<dyn Run>, cpus: f64, weight: f64) -> u64 {
        let mut s = self.shared.state.lock().unwrap();
        if s.stop {
            drop(s);
            task.ended();
            return 0;
        }
        s.next += 1;
        let (id, time) = (s.next, s.now);
        let e = Entry { task, ready: false, running: false, timer: None, time, used: 0.0, tokens: BURST, at: Instant::now(), cpus, weight };
        s.entries.insert(id, e);
        id
    }
    pub fn remove(&self, id: u64) {
        let e = self.shared.state.lock().unwrap().entries.remove(&id);
        // The VM may go away with it, which should not happen under the lock.
        if let Some(e) = e {
            e.task.ended();
        }
    }
    pub fn set(&self, id: u64, cpus: f64, weight: f64) {
        let mut s = self.shared.state.lock().unwrap();
        let now = s.now;
        if let Some(e) = s.entries.get_mut(&id) {
            (e.cpus, e.weight, e.time) = (cpus, weight, now);
        }
        self.shared.change.notify_all();
    }
    /// Something changed: run the VM soon.
    pub fn wake(&self, id: u64) {
        let mut s = self.shared.state.lock().unwrap();
        let now = s.now;
        if let Some(e) = s.entries.get_mut(&id).filter(|e| !e.ready) {
            e.ready = true;
            // Waiting does not save up time, but those who waited run first.
            e.time = e.time.max(now - 1.0);
            self.shared.change.notify_one();
        }
    }
    /// CPU milliseconds
    pub fn used(&self, id: u64) -> f64 {
        self.shared.state.lock().unwrap().entries.get(&id).map_or(0.0, |e| e.used)
    }

    /// Let the threads end after what they are doing now.
    pub fn stop(&self) {
        let mut s = self.shared.state.lock().unwrap();
        s.stop = true;
        let entries = std::mem::take(&mut s.entries);
        drop(s);
        for e in entries.into_values() {
            e.task.ended();
        }
        self.shared.change.notify_all();
    }
    pub fn join(&self) {
        for t in self.threads.lock().unwrap().drain(..) {
            let _ = t.join();
        }
    }
}

impl Shared {
    fn work(&self) {
        let mut s = self.state.lock().unwrap();
        while !s.stop {
            let now = Instant::now();
            let mut next: Option<(f64, u64)> = None;
            let mut soonest: Option<Instant> = None;
            for (id, e) in &mut s.entries {
                if e.timer.is_some_and(|t| t <= now) {
                    e.timer = None;
                    e.ready = true;
                }
                if e.running {
                    continue;
                }
                let at = if !e.ready {
                    e.timer
                } else if let Some(d) = e.delay(now) {
                    Some(now + d)
                } else {
                    if next.is_none_or(|n| e.time < n.0) {
                        next = Some((e.time, *id));
                    }
                    None
                };
                soonest = [soonest, at].into_iter().flatten().min();
            }
            let Some((time, id)) = next else {
                s = match soonest {
                    Some(t) => self.change.wait_timeout(s, t.saturating_duration_since(now)).unwrap().0,
                    None => self.change.wait(s).unwrap(),
                };
                continue;
            };
            if soonest.is_some() {
                // Another thread has to watch the clock in the meantime.
                self.change.notify_one();
            }
            s.now = s.now.max(time);
            let e = s.entries.get_mut(&id).unwrap();
            // Others may set it again while it runs.
            (e.ready, e.running, e.timer) = (false, true, None);
            let task = e.task.clone();
            drop(s);

            let began = Instant::now();
            let r = task.step();
            let ms = began.elapsed().as_secs_f64() * 1e3;
            drop(task);

            s = self.state.lock().unwrap();
            let Some(e) = s.entries.get_mut(&id) else { continue };
            e.running = false;
            e.used += ms;
            e.tokens -= ms;
            e.time += ms / e.weight;
            match r {
                Step::Again => e.ready = true,
                Step::Wait => {}
                Step::Until(t) => e.timer = Some(t),
            }
        }
    }
}

impl Entry {
    /// Time until it may run under its CPU limit.
    fn delay(&mut self, now: Instant) -> Option<Duration> {
        if self.cpus >= 1.0 {
            return None;
        }
        self.tokens = BURST.min(self.tokens + now.saturating_duration_since(self.at).as_secs_f64() * 1e3 * self.cpus);
        self.at = now;
        (self.tokens <= 0.0).then(|| Duration::from_secs_f64((-self.tokens / self.cpus + 0.1) / 1e3))
    }
}
