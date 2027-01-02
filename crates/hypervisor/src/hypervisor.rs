//! The public interface, and what decides which VMs are awake.

use crate::core::{Core, Credit, Observer};
use crate::image::{Image, Load};
use crate::module::Compiler;
use crate::net::{self, Connect};
use crate::scheduler::Scheduler;
use crate::snapshot::{Snapshot, Template};
use crate::transfer::{self, Saved};
use crate::vm::{now_ms, Event, Platform};
use crate::{vm, Error, Result, Stats};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio::task::{AbortHandle, JoinHandle};

const MB: usize = 1 << 20;
/// How often load is measured
const TICK: Duration = Duration::from_millis(500);
/// At most this part of the time goes into measuring memory.
const MEASURE: u32 = 50;
/// Jumps to a place before it is part of what `learn` keeps
const LEARN: u32 = 1000;
/// What a VM is expected to need at first when it wakes up
const AWAKE: usize = 4 * MB;

pub struct Options {
    /// Contents of wasmos.wasm
    pub wasm: Vec<u8>,
    pub image: Load,
    /// How guests connect to the network; `None` refuses.
    pub connect: Option<Connect>,
    pub threads: usize,
    /// Bytes of host memory for VMs that are awake. Idle ones are put to sleep
    /// earlier when it gets tight. VMs that are busy can exceed it.
    pub memory: usize,
    /// Time without work after which a VM is put to sleep
    pub idle: Duration,
    /// Shell command that prepares the default template
    pub setup: String,
    /// Shell commands for `learn`, for the default template
    pub learn: String,
    /// Jumps to a place before it is compiled; 0 interprets only.
    pub jit: u32,
    /// Guest code that was compiled in advance, from scripts/precompile.mjs.
    /// Compiling it takes a while, so set `cache` too.
    pub code: Option<Vec<u8>>,
    /// Directory where templates are kept for the next start. Whoever can write
    /// there can run code in this process.
    pub cache: Option<PathBuf>,
}
const SETUP: &str = "for i in 1 2; do ls -l / | sort | grep usr | sed s/a/b/ | head -1 | cat; awk 1 /etc/hostname; perl -e 1; find /etc -maxdepth 1 -name x; done >/dev/null 2>&1; true";
impl Options {
    pub fn new(wasm: Vec<u8>, image: Load) -> Self {
        Self {
            wasm,
            image,
            connect: Some(net::tcp()),
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            memory: 4096 * MB,
            idle: Duration::from_secs(2),
            // What common programs need is then shared by all VMs. They have to
            // start twice until the kernel keeps their adjusted data.
            setup: SETUP.into(),
            learn: String::new(),
            // Compiling takes longer than in a browser, so less of it pays off.
            jit: 6000,
            code: None,
            cache: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Bytes that the guest may use, including its files. Above it writes fail,
    /// or the largest process is killed.
    pub memory: usize,
    /// How many cores it may use, at most 16. Above 1 the guest has several
    /// CPUs, for programs that run at the same time. Threads of one program
    /// take turns on one.
    pub cpus: f64,
    /// Share of the CPU time when not everyone gets enough
    pub weight: f64,
}
impl Default for Limits {
    fn default() -> Self {
        Self { memory: 512 * MB, cpus: 1.0, weight: 1.0 }
    }
}
impl Limits {
    fn check(self) -> Result<Self> {
        let bad = |s: &str| Err(Error::Invalid(s.into()));
        if !(32 * MB..=4095 * MB).contains(&self.memory) {
            return bad("memory must be between 32 MB and 4095 MB");
        }
        if !(self.cpus > 0.0 && self.cpus <= crate::cpus::MAX as f64) {
            return bad("cpus must be above 0 and at most 16");
        }
        if !(self.weight > 0.0 && self.weight.is_finite()) {
            return bad("weight must be above 0");
        }
        Ok(self)
    }
}

/// What a new VM is like.
#[derive(Clone, Default)]
pub struct Create {
    /// Chosen if `None`
    pub name: Option<String>,
    /// "ubuntu" if `None`
    pub template: Option<String>,
    pub limits: Limits,
}

/// How a program is started.
#[derive(Clone)]
pub struct Spawn {
    pub env: Vec<(String, String)>,
    pub cwd: String,
    /// Rows and columns of its terminal
    pub tty: Option<(u16, u16)>,
    /// All of its input; if `None` it can be written later.
    pub stdin: Option<Vec<u8>>,
    /// Only for `exec`: kill it after this time.
    pub timeout: Option<Duration>,
}
impl Default for Spawn {
    fn default() -> Self {
        Self { env: Vec::new(), cwd: "/root".into(), tty: None, stdin: None, timeout: None }
    }
}

/// Result of `exec`
#[derive(Clone, Debug, Default)]
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}
impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Awake,
    Asleep,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Info {
    pub name: String,
    pub template: String,
    pub state: State,
    pub limits: Limits,
    /// CPU time so far, and how much of a core it uses now
    pub cpu: Duration,
    pub load: f64,
    /// Bytes that the VM costs the host
    pub host_memory: usize,
    /// As of the last time that it was idle
    pub stats: Stats,
}

#[derive(Clone, Debug)]
pub struct HostInfo {
    pub threads: usize,
    /// Limit and use of memory for VMs that are awake, in bytes
    pub memory: usize,
    pub awake: usize,
    pub vms: Vec<Info>,
}

// --- programs ------------------------------------------------------------------

enum Message {
    Output(u32, Vec<u8>, Credit),
    Exit(i32),
    Failed(Error),
}

/// A program in a VM. It goes on without this handle; only its output is lost.
///
/// The whole VM pauses when 16 MB of output wait to be taken.
pub struct Program {
    pub pid: i32,
    vm: Vm,
    messages: mpsc::UnboundedReceiver<Message>,
    end: Option<Result<i32>>,
}

impl Program {
    /// Next piece of output: 1 or 2 for the stream, and the data. `None` after
    /// the program has ended. May be dropped and called again.
    pub async fn output(&mut self) -> Option<(u32, Vec<u8>)> {
        if self.end.is_some() {
            return None;
        }
        match self.messages.recv().await {
            Some(Message::Output(stream, d, _credit)) => return Some((stream, d)),
            Some(Message::Exit(code)) => self.end = Some(Ok(code)),
            Some(Message::Failed(e)) => self.end = Some(Err(e)),
            None => self.end = Some(Err(Error::Gone)),
        }
        None
    }
    /// Exit code; output that was not taken yet is lost.
    pub async fn wait(&mut self) -> Result<i32> {
        while self.output().await.is_some() {}
        self.end.clone().expect("output has ended")
    }

    pub async fn write(&self, data: impl Into<Vec<u8>>) -> Result<()> {
        let (pid, d) = (self.pid, data.into());
        self.vm.call(move |vm| vm.input(pid, &d, false)).await
    }
    /// End of input
    pub async fn close_input(&self) -> Result<()> {
        let pid = self.pid;
        self.vm.call(move |vm| vm.input(pid, &[], true)).await
    }
    pub async fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        let pid = self.pid;
        self.vm.call(move |vm| vm.resize(pid, rows, cols)).await
    }
    pub async fn kill(&self, signal: u32) -> Result<()> {
        let pid = self.pid;
        self.vm.call(move |vm| vm.kill(pid, signal)).await
    }
}

// --- machines ------------------------------------------------------------------

/// Handle of a VM
#[derive(Clone)]
pub struct Vm(Arc<Machine>);

enum Life {
    /// Not booted yet
    New,
    /// With the time when a program wants to go on
    Asleep(Snapshot, Option<Instant>),
    Awake(Arc<Core>),
}

struct Machine {
    hv: Weak<Inner>,
    name: String,
    template: String,
    /// Calls and moves happen one after the other.
    life: tokio::sync::Mutex<Life>,
    status: Mutex<Status>,
}

struct Status {
    state: State,
    limits: Limits,
    stats: Stats,
    /// Number for the scheduler while it is awake
    id: u64,
    /// CPU milliseconds: before it woke up last, and at the last tick
    earlier: f64,
    counted: f64,
    load: f64,
    /// All programs wait: the time of the next timer.
    idle: Option<Option<Instant>>,
    since: Instant,
    /// Bytes of host memory
    cost: usize,
    /// Do not measure it again before
    measure: Instant,
    /// Wakes the VM up for a timer
    alarm: Option<AbortHandle>,
    failed: Option<Error>,
    programs: HashMap<i32, mpsc::UnboundedSender<Message>>,
}

impl Machine {
    fn new(hv: &Arc<Inner>, name: String, template: String, limits: Limits, life: Life) -> Arc<Self> {
        let cost = if let Life::Asleep(s, _) = &life { s.pages.bytes() } else { 0 };
        Arc::new(Self {
            hv: Arc::downgrade(hv),
            name,
            template,
            life: tokio::sync::Mutex::new(life),
            status: Mutex::new(Status {
                state: State::Asleep,
                limits,
                stats: Stats::default(),
                id: 0,
                earlier: 0.0,
                counted: 0.0,
                load: 0.0,
                idle: None,
                since: Instant::now(),
                cost,
                measure: Instant::now(),
                alarm: None,
                failed: None,
                programs: HashMap::new(),
            }),
        })
    }
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap()
    }

    /// Do something with the VM awake.
    async fn run<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&mut vm::Vm) -> Result<T> + Send + 'static) -> Result<T> {
        let mut life = self.life.lock().await;
        if let Some(e) = &self.status().failed {
            return Err(e.clone());
        }
        let core = self.wake(&mut life).await?;
        self.status().idle = None;
        let r = core.call(|slot| f(slot.as_mut().ok_or(Error::Gone)?)).await;
        drop(life);
        self.changed();
        r
    }

    /// Those who wait for memory may have a chance now.
    fn changed(&self) {
        if let Some(hv) = self.hv.upgrade() {
            hv.changed.notify_waiters();
        }
    }

    async fn wake(self: &Arc<Self>, life: &mut Life) -> Result<Arc<Core>> {
        if let Life::Awake(core) = life {
            return Ok(core.clone());
        }
        let hv = self.hv.upgrade().ok_or(Error::Gone)?;
        if let Some(a) = self.status().alarm.take() {
            a.abort();
        }
        let limits = self.status().limits;
        let changed = if let Life::Asleep(s, _) = life { s.pages.count() * crate::snapshot::PAGE } else { 0 };
        hv.place(self, changed + AWAKE).await;

        let observer: Weak<Self> = Arc::downgrade(self);
        let core = Core::new(hv.scheduler.clone(), observer, limits.cpus, limits.weight);
        {
            let mut s = self.status();
            if let Some(e) = s.failed.clone() {
                // It was removed in the meantime.
                drop(s);
                hv.scheduler.remove(core.id());
                hv.leave(self);
                return Err(e);
            }
            (s.state, s.id, s.idle, s.measure) = (State::Awake, core.id(), None, Instant::now());
        }
        let (platform, memory, attach) = (hv.platform.clone(), limits.memory as u32, Arc::downgrade(&core));
        let sink = self.sink(&core);
        let cpus = hv.cpus(&limits);
        let snapshot = if let Life::Asleep(s, _) = life { Some(s.clone()) } else { None };
        let started = core.call(move |slot| {
            *slot = Some(match snapshot {
                Some(s) => vm::Vm::restore(platform, &s, memory, cpus, sink, attach)?,
                None => vm::Vm::boot(platform, memory, cpus, sink, attach)?,
            });
            Ok(())
        });
        if let Err(e) = started.await {
            self.rest(&hv, State::Asleep);
            return Err(e);
        }
        *life = Life::Awake(core.clone());
        Ok(core)
    }

    fn sink(self: &Arc<Self>, core: &Arc<Core>) -> Box<dyn Fn(Event) + Send> {
        let (machine, core) = (Arc::downgrade(self), Arc::downgrade(core));
        Box::new(move |e| {
            let (Some(m), Some(core)) = (machine.upgrade(), core.upgrade()) else { return };
            let mut s = m.status();
            match e {
                Event::Output { pid, stream, data } => {
                    let Some(p) = s.programs.get(&pid).filter(|p| !p.is_closed()) else { return };
                    let _ = p.send(Message::Output(stream, data.to_vec(), core.owe(data.len())));
                }
                Event::Exit { pid, code } => {
                    if let Some(p) = s.programs.remove(&pid) {
                        let _ = p.send(Message::Exit(code));
                    }
                }
            }
        })
    }

    fn listen(&self, pid: i32, to: mpsc::UnboundedSender<Message>) {
        let mut s = self.status();
        // `fail` has told all others, and will not come again.
        if s.failed.is_none() {
            s.programs.insert(pid, to);
        }
    }

    /// Take it off the scheduler.
    fn rest(&self, hv: &Inner, state: State) {
        let mut s = self.status();
        let state = if s.failed.is_some() { State::Failed } else { state };
        s.earlier += hv.scheduler.used(s.id);
        hv.scheduler.remove(s.id);
        (s.id, s.state, s.load, s.idle) = (0, state, 0.0, None);
        drop(s);
        hv.leave(self);
    }

    /// Put it to sleep; if `nap`, only if it still has nothing to do.
    async fn suspend(self: &Arc<Self>, life: &mut Life, nap: bool) -> Result<()> {
        let Life::Awake(core) = life else { return Ok(()) };
        let hv = self.hv.upgrade().ok_or(Error::Gone)?;
        let template = hv.find_template(&self.template)?;
        let r = core.call(move |slot| {
            if nap && !slot.as_ref().is_some_and(|vm| vm.idle.is_some() && vm.sockets() == 0) {
                return Ok(None);
            }
            let mut vm = slot.take().ok_or(Error::Gone)?;
            let stats = vm.stats()?;
            Ok(Some((vm.snapshot(&template)?, stats, vm.idle.flatten())))
        });
        let (snapshot, stats, timer) = match r.await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(e) => {
                self.fail(e.clone());
                return Err(e);
            }
        };
        {
            let mut s = self.status();
            (s.stats, s.cost) = (stats, snapshot.pages.bytes());
        }
        *life = Life::Asleep(snapshot, timer);
        self.rest(&hv, State::Asleep);
        self.plan(timer);
        Ok(())
    }

    /// Its state, and when it wants to go on.
    async fn copy(&self, hv: &Inner) -> Result<(Snapshot, Option<Instant>)> {
        let mut life = self.life.lock().await;
        if let Some(e) = &self.status().failed {
            return Err(e.clone());
        }
        match &mut *life {
            Life::New => Err(Error::Gone),
            Life::Asleep(s, timer) => Ok((s.clone(), *timer)),
            Life::Awake(core) => {
                let template = hv.find_template(&self.template)?;
                let copy = move |slot: &mut Option<vm::Vm>| {
                    let vm = slot.as_mut().ok_or(Error::Gone)?;
                    Ok((vm.snapshot(&template)?, vm.idle.unwrap_or(Some(Instant::now()))))
                };
                core.call(copy).await
            }
        }
    }

    /// Wake up when the next timer of a program is due.
    fn plan(self: &Arc<Self>, timer: Option<Instant>) {
        let (Some(t), Some(hv)) = (timer, self.hv.upgrade()) else { return };
        let machine = Arc::downgrade(self);
        let mut s = self.status();
        let task = hv.platform.runtime.spawn(async move {
            tokio::time::sleep_until(t.into()).await;
            let Some(m) = machine.upgrade() else { return };
            // From here on it must not be aborted.
            if m.status().alarm.take().is_some() {
                let _ = m.run(|_| Ok(())).await;
            }
        });
        s.alarm = Some(task.abort_handle());
    }

    fn fail(&self, error: Error) {
        let mut s = self.status();
        if s.failed.is_some() {
            return;
        }
        s.failed = Some(error.clone());
        s.cost = 0;
        if let Some(a) = s.alarm.take() {
            a.abort();
        }
        for (_, p) in s.programs.drain() {
            let _ = p.send(Message::Failed(error.clone()));
        }
        drop(s);
        if let Some(hv) = self.hv.upgrade() {
            self.rest(&hv, State::Failed);
        }
    }

    fn cpu(&self, s: &Status, hv: Option<&Inner>) -> f64 {
        s.earlier + hv.map_or(0.0, |hv| hv.scheduler.used(s.id))
    }
}

impl Observer for Machine {
    fn ran(&self, vm: &mut vm::Vm) {
        let now = Instant::now();
        let mut s = self.status();
        s.since = now;
        // Connections would not survive.
        let before = s.idle;
        s.idle = vm.idle.filter(|_| vm.sockets() == 0);
        let rests = before.is_none() && s.idle.is_some();
        let measure = now >= s.measure;
        if measure || vm.idle.is_some() {
            if let Ok(stats) = vm.stats() {
                s.stats = stats;
            }
        }
        if measure {
            s.cost = vm.resident();
            s.measure = Instant::now() + now.elapsed() * MEASURE;
            let cost = s.cost;
            drop(s);
            if let Some(hv) = self.hv.upgrade() {
                if let Some(c) = hv.awake.lock().unwrap().get_mut(&key(self)) {
                    *c = cost;
                }
            }
        } else {
            drop(s);
        }
        if rests {
            self.changed();
        }
    }
    fn crashed(&self, error: Error) {
        self.fail(error);
    }
}

impl Vm {
    pub fn name(&self) -> &str {
        &self.0.name
    }

    async fn call<T: Send + 'static>(&self, f: impl FnOnce(&mut vm::Vm) -> Result<T> + Send + 'static) -> Result<T> {
        self.0.run(f).await
    }

    /// Start a program.
    pub async fn spawn<S: Into<String>>(&self, argv: impl IntoIterator<Item = S>, options: Spawn) -> Result<Program> {
        let argv: Vec<String> = argv.into_iter().map(Into::into).collect();
        let (send, messages) = mpsc::unbounded_channel();
        let machine = Arc::downgrade(&self.0);
        let start = move |vm: &mut vm::Vm| {
            let pid = vm.spawn(&argv, &options)?;
            if let Some(m) = machine.upgrade() {
                m.listen(pid, send);
            }
            if let Some(d) = &options.stdin {
                vm.input(pid, d, true)?;
            }
            Ok(pid)
        };
        let pid = self.call(start).await?;
        Ok(Program { pid, vm: self.clone(), messages, end: None })
    }

    /// Output from now on of a program that already runs, as after `clone`.
    pub async fn attach(&self, pid: i32) -> Result<Program> {
        let (send, messages) = mpsc::unbounded_channel();
        let machine = Arc::downgrade(&self.0);
        let attach = move |vm: &mut vm::Vm| {
            if !vm.runs(pid) {
                return Err(Error::Invalid(format!("no program {pid}")));
            }
            if let Some(m) = machine.upgrade() {
                m.listen(pid, send);
            }
            Ok(())
        };
        self.call(attach).await?;
        Ok(Program { pid, vm: self.clone(), messages, end: None })
    }

    /// Run a shell command to its end and collect the output.
    pub async fn exec(&self, command: &str) -> Result<Output> {
        self.exec_with(["/bin/bash", "-c", command], Spawn::default()).await
    }
    pub async fn exec_with<S: Into<String>>(&self, argv: impl IntoIterator<Item = S>, mut options: Spawn) -> Result<Output> {
        options.stdin.get_or_insert_default();
        let end = options.timeout.map(|t| tokio::time::Instant::now() + t);
        let mut p = self.spawn(argv, options).await?;
        let mut r = Output::default();
        loop {
            let next = match end.filter(|_| !r.timed_out) {
                Some(t) => tokio::time::timeout_at(t, p.output()).await,
                None => Ok(p.output().await),
            };
            match next {
                Ok(Some((1, d))) => r.stdout.extend(d),
                Ok(Some((_, d))) => r.stderr.extend(d),
                Ok(None) => break,
                Err(_) => {
                    r.timed_out = true;
                    p.kill(9).await?;
                }
            }
        }
        r.code = p.wait().await?;
        Ok(r)
    }

    pub async fn write_file(&self, path: &str, data: impl Into<Vec<u8>>, mode: u32) -> Result<()> {
        let (path, d) = (path.to_string(), data.into());
        self.call(move |vm| vm.write_file(&path, &d, mode)).await
    }
    pub async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let path = path.to_string();
        self.call(move |vm| vm.read_file(&path)).await
    }

    /// Change limits while it runs.
    pub async fn set_limits(&self, limits: Limits) -> Result<()> {
        let limits = limits.check()?;
        let life = self.0.life.lock().await;
        let id = {
            let mut s = self.0.status();
            s.limits = limits;
            s.id
        };
        if let (Life::Awake(core), Some(hv)) = (&*life, self.0.hv.upgrade()) {
            hv.scheduler.set(id, limits.cpus, limits.weight);
            let cpus = hv.cpus(&limits);
            core.call(move |slot| {
                let vm = slot.as_mut().ok_or(Error::Gone)?;
                vm.set_cpus(cpus)?;
                vm.set_memory(limits.memory as u32)
            })
            .await?;
        }
        Ok(())
    }

    /// Put it to sleep now. The next call wakes it up; so does a timer, if all
    /// programs were waiting. Connections are closed.
    pub async fn sleep(&self) -> Result<()> {
        let mut life = self.0.life.lock().await;
        self.0.suspend(&mut life, false).await
    }

    /// A second VM in the same state, running programs included. This one goes
    /// on as before.
    pub async fn clone_as(&self, name: &str) -> Result<Vm> {
        let m = &self.0;
        let hv = m.hv.upgrade().ok_or(Error::Gone)?;
        hv.free(name)?;
        let (snapshot, timer) = m.copy(&hv).await?;
        let limits = m.status().limits;
        let copy = Machine::new(&hv, name.into(), m.template.clone(), limits, Life::Asleep(snapshot, timer));
        hv.insert(&copy)?;
        copy.plan(timer);
        Ok(Vm(copy))
    }

    /// The VM as bytes, running programs included, for `Hypervisor::import`.
    /// Connections are closed in the copy. This one goes on as before; to move
    /// the VM, do not use it in between and `remove` it afterwards.
    pub async fn export(&self) -> Result<Vec<u8>> {
        let hv = self.0.hv.upgrade().ok_or(Error::Gone)?;
        let (snapshot, timer) = self.0.copy(&hv).await?;
        let timer = timer.map(|t| t.saturating_duration_since(Instant::now()));
        let saved = Saved { snapshot, timer, limits: self.0.status().limits };
        blocking(move || Ok(transfer::write_vm(&saved, hv.engine()?, now_ms()))).await
    }

    /// End all programs and forget the VM.
    pub async fn remove(&self) {
        if let Some(hv) = self.0.hv.upgrade() {
            let mut vms = hv.vms.lock().unwrap();
            if vms.get(&self.0.name).is_some_and(|m| Arc::ptr_eq(m, &self.0)) {
                vms.remove(&self.0.name);
            }
        }
        // Ends calls that are under way.
        self.0.fail(Error::Gone);
        *self.0.life.lock().await = Life::New;
    }

    pub fn info(&self) -> Info {
        let hv = self.0.hv.upgrade();
        let s = self.0.status();
        Info {
            name: self.0.name.clone(),
            template: self.0.template.clone(),
            state: s.state,
            limits: s.limits,
            cpu: Duration::from_secs_f64(self.0.cpu(&s, hv.as_deref()) / 1e3),
            load: s.load,
            host_memory: s.cost,
            stats: s.stats,
        }
    }
}

// --- hypervisor ----------------------------------------------------------------

pub struct Hypervisor {
    inner: Arc<Inner>,
    housekeeper: JoinHandle<()>,
}

struct Inner {
    platform: Platform,
    scheduler: Arc<Scheduler>,
    threads: usize,
    memory: usize,
    idle: Duration,
    cache: Option<PathBuf>,
    vms: Mutex<BTreeMap<String, Arc<Machine>>>,
    templates: Mutex<BTreeMap<String, Arc<Template>>>,
    /// Bytes of host memory of the VMs that are awake, by `key`
    awake: Mutex<HashMap<usize, usize>>,
    changed: Notify,
    count: AtomicU64,
}

impl Hypervisor {
    /// Call this in a tokio runtime with time and I/O; it is used for timers and
    /// connections. VMs run in threads of their own.
    pub async fn new(options: Options) -> Result<Self> {
        let Options { wasm, image, connect, threads, memory, idle, setup, learn, jit, code, cache } = options;
        let dir = cache.clone();
        let (compiler, image) = blocking(move || {
            let image = Image::new(image, dir.as_deref()).map_err(|e| Error::Image(e.to_string()))?;
            Ok((Arc::new(Compiler::new(wasm, code.as_deref(), dir.as_deref())?), Arc::new(image)))
        })
        .await?;
        let platform = Platform { compiler, image, connect, jit, runtime: tokio::runtime::Handle::current() };
        let scheduler = Arc::new(Scheduler::new(threads).map_err(|e| Error::Vm(e.to_string()))?);
        let inner = Arc::new(Inner {
            platform,
            scheduler,
            threads: threads.max(1),
            memory,
            idle,
            cache,
            vms: Mutex::default(),
            templates: Mutex::default(),
            awake: Mutex::default(),
            changed: Notify::new(),
            count: AtomicU64::new(0),
        });
        let housekeeper = tokio::spawn(housekeep(Arc::downgrade(&inner), idle));
        let hv = Self { inner, housekeeper };
        hv.template("ubuntu", &setup).await?;
        if !learn.is_empty() {
            hv.learn("ubuntu", &learn).await?;
        }
        Ok(hv)
    }

    /// Make a template from a fresh Ubuntu, for example with packages in it.
    pub async fn template(&self, name: &str, setup: &str) -> Result<()> {
        let hv = &self.inner;
        let taken = || Err(Error::Invalid(format!("there is a template {name}")));
        if hv.templates.lock().unwrap().contains_key(name) {
            return taken();
        }
        let (platform, text) = (hv.platform.clone(), setup.to_string());
        let file = match &hv.cache {
            Some(dir) => {
                let index = platform.image.index();
                let ready = platform.compiler.ready().map_or(0, |r| r.id);
                let hash = platform.compiler.hash(&[index, text.as_bytes(), &ready.to_le_bytes()]);
                Some(dir.join(format!("{hash:016x}")))
            }
            None => None,
        };
        let (compiler, path) = (platform.compiler.clone(), file.clone());
        let saved = blocking(move || {
            // SAFETY: only `save` writes there, as the option asks for.
            let t = path.and_then(|p| unsafe { Template::load(&compiler, &p) });
            if t.is_none() {
                compiler.base()?;
            }
            Ok(t)
        });
        let t = match saved.await? {
            Some(t) => t,
            None => self.build(name, setup, file).await?,
        };
        let mut all = hv.templates.lock().unwrap();
        if all.contains_key(name) {
            return taken();
        }
        all.insert(name.into(), Arc::new(t));
        Ok(())
    }

    /// Give the VMs of a template fast code from the start, for what `commands`
    /// do. A VM that is thrown away runs them a few times, so they have to work
    /// more than once. VMs that exist already stay as they are.
    pub async fn learn(&self, name: &str, commands: &str) -> Result<()> {
        let hv = &self.inner;
        let old = hv.find_template(name)?;
        let (platform, text, dir, engine) = (hv.platform.clone(), commands.to_string(), hv.cache.clone(), hv.engine()?);
        if platform.jit == 0 {
            return Ok(());
        }
        if old.learned.is_some() {
            return Err(Error::Invalid(format!("template {name} has learned already")));
        }
        let (t, c, d) = (old.clone(), platform.compiler.clone(), dir.clone());
        let saved = blocking(move || {
            let before = t.ready.as_ref().map_or(0, |r| r.id) as u64;
            let file = d.map(|d| d.join(format!("{:016x}", c.hash(&[text.as_bytes(), &[engine, t.id(), before].map(u64::to_le_bytes).concat()]))));
            // SAFETY: only `save` writes there, as the option asks for.
            let t = file.as_ref().and_then(|p| unsafe { Template::load(&c, p) });
            Ok((t, file))
        });
        let t = match saved.await? {
            (Some(t), _) => t,
            (None, file) => {
                let code = self.record(name, &old, commands).await?;
                let c = platform.compiler.clone();
                let t = blocking(move || old.with_code(&c, code, dir.as_deref())).await?;
                let learned = t.learned.clone();
                // A VM that starts and stops again leaves the code in place.
                self.copy(name, t.into(), move |vm| {
                    let mut t = vm.template()?;
                    t.learned = learned;
                    if let Some(path) = file {
                        t.save(&path)?;
                    }
                    Ok(t)
                })
                .await?
            }
        };
        hv.templates.lock().unwrap().insert(name.into(), Arc::new(t));
        Ok(())
    }

    /// The code that `commands` run most, as a module
    async fn record(&self, name: &str, t: &Arc<Template>, commands: &str) -> Result<Vec<u8>> {
        let life = Life::Asleep(t.start(now_ms()), None);
        let vm = Vm(Machine::new(&self.inner, format!("learn/{name}"), name.into(), Limits { memory: 1024 * MB, ..Limits::default() }, life));
        let run = async {
            // The first time shows what there is; then regions are complete at
            // once.
            for turn in 0..3 {
                let r = vm.exec(commands).await?;
                if r.code != 0 {
                    return Err(Error::Invalid(format!("the commands ended with {}: {}", r.code, String::from_utf8_lossy(&r.stderr))));
                }
                if turn == 0 {
                    vm.call(|vm| vm.record_code(LEARN)).await?;
                }
            }
            vm.call(|vm| vm.take_code()).await
        };
        let code = run.await;
        vm.remove().await;
        code
    }

    async fn copy<T: Send + 'static>(&self, name: &str, t: Arc<Template>, make: impl FnOnce(vm::Vm) -> Result<T> + Send + 'static) -> Result<T> {
        let m = Machine::new(&self.inner, format!("learn/{name}"), name.into(), Limits::default(), Life::Asleep(t.start(now_ms()), None));
        let vm = async {
            let mut life = m.life.lock().await;
            m.wake(&mut life).await?.call(|slot| slot.take().ok_or(Error::Gone)).await
        };
        let r = match vm.await {
            Ok(vm) => blocking(move || make(vm)).await,
            Err(e) => Err(e),
        };
        Vm(m).remove().await;
        r
    }

    async fn build(&self, name: &str, setup: &str, file: Option<PathBuf>) -> Result<Template> {
        let limits = Limits { memory: 1024 * MB, ..Limits::default() };
        let builder = Vm(Machine::new(&self.inner, format!("template/{name}"), String::new(), limits, Life::New));
        let t = async {
            if !setup.is_empty() {
                let r = builder.exec(setup).await?;
                if r.code != 0 {
                    return Err(Error::Invalid(format!("setup ended with {}: {}", r.code, String::from_utf8_lossy(&r.stderr))));
                }
            }
            let mut life = builder.0.life.lock().await;
            let core = builder.0.wake(&mut life).await?;
            let vm = core.call(|slot| slot.take().ok_or(Error::Gone)).await?;
            let make = move || {
                let t = vm.template()?;
                if let Some(path) = file {
                    t.save(&path)?;
                }
                Ok(t)
            };
            blocking(make).await
        };
        let t = t.await;
        builder.remove().await;
        t
    }

    /// New VM. It takes no memory until it is used.
    pub fn create(&self, options: Create) -> Result<Vm> {
        let hv = &self.inner;
        let limits = options.limits.check()?;
        let template = options.template.unwrap_or_else(|| "ubuntu".into());
        let snapshot = hv.find_template(&template)?.start(now_ms());
        let name = options.name.unwrap_or_else(|| loop {
            let n = format!("vm{}", hv.count.fetch_add(1, Ordering::Relaxed) + 1);
            if !hv.vms.lock().unwrap().contains_key(&n) {
                break n;
            }
        });
        hv.free(&name)?;
        let m = Machine::new(hv, name, template, limits, Life::Asleep(snapshot, None));
        hv.insert(&m)?;
        Ok(Vm(m))
    }

    /// A VM from `Vm::export`, also from another machine. Its template has to be
    /// here under any name; each process makes its own, so copy it once with
    /// `export_template`. Version and image must be the same.
    pub async fn import(&self, name: &str, data: Vec<u8>) -> Result<Vm> {
        let hv = self.inner.clone();
        hv.free(name)?;
        let name = name.to_string();
        let vm = blocking(move || {
            let mut used = String::new();
            let find = |id| {
                let all = hv.templates.lock().unwrap().clone();
                let (name, t) = all.into_iter().find(|(_, t)| t.id() == id)?;
                used = name;
                Some(t)
            };
            let Saved { snapshot, timer, limits } = transfer::read_vm(&data, hv.engine()?, now_ms(), find)?;
            let timer = timer.and_then(|t| Instant::now().checked_add(t));
            let m = Machine::new(&hv, name, used, limits.check()?, Life::Asleep(snapshot, timer));
            hv.insert(&m)?;
            m.plan(timer);
            Ok(Vm(m))
        });
        vm.await
    }

    /// A template as bytes, for `import_template` on other machines.
    pub async fn export_template(&self, name: &str) -> Result<Vec<u8>> {
        let (hv, t) = (self.inner.clone(), self.inner.find_template(name)?);
        blocking(move || Ok(transfer::write_template(&t, hv.engine()?))).await
    }
    pub async fn import_template(&self, name: &str, data: Vec<u8>) -> Result<()> {
        let (hv, name) = (self.inner.clone(), name.to_string());
        let import = move || {
            let t = transfer::read_template(&hv.platform.compiler, hv.engine()?, &data)?;
            let mut all = hv.templates.lock().unwrap();
            if all.contains_key(&name) {
                return Err(Error::Invalid(format!("there is a template {name}")));
            }
            all.insert(name, Arc::new(t));
            Ok(())
        };
        blocking(import).await
    }

    pub fn get(&self, name: &str) -> Option<Vm> {
        self.inner.vms.lock().unwrap().get(name).cloned().map(Vm)
    }

    pub fn info(&self) -> HostInfo {
        let hv = &self.inner;
        let vms: Vec<_> = hv.vms.lock().unwrap().values().cloned().collect();
        HostInfo { threads: hv.threads, memory: hv.memory, awake: hv.awake(), vms: vms.into_iter().map(|m| Vm(m).info()).collect() }
    }

    /// End everything and wait for the threads.
    pub async fn close(self) {
        let scheduler = self.inner.scheduler.clone();
        drop(self);
        scheduler.stop();
        let _ = tokio::task::spawn_blocking(move || scheduler.join()).await;
    }
}

impl Drop for Hypervisor {
    fn drop(&mut self) {
        self.housekeeper.abort();
        let vms = std::mem::take(&mut *self.inner.vms.lock().unwrap());
        for m in vms.values() {
            m.fail(Error::Gone);
        }
        self.inner.scheduler.stop();
    }
}

/// Names can be used again while the last VM with it goes away.
fn key(m: &Machine) -> usize {
    std::ptr::from_ref(m) as usize
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(Error::Vm(e.to_string())))
}

impl Inner {
    /// How many CPUs a VM has.
    fn cpus(&self, limits: &Limits) -> usize {
        // More than there are threads would only wait for each other. And only
        // the JIT's loop can run next to others.
        if self.platform.jit == 0 { 1 } else { (limits.cpus.ceil() as usize).clamp(1, self.threads.max(1)) }
    }

    /// Stands for everything that the memory of a VM refers to.
    fn engine(&self) -> Result<u64> {
        let index = self.platform.image.index();
        Ok(self.platform.compiler.hash(&[index]))
    }
    fn free(&self, name: &str) -> Result<()> {
        let ok = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if !(1..=64).contains(&name.len()) || !name.chars().all(ok) {
            return Err(Error::Invalid("a name has up to 64 letters, digits, \".\", \"_\" or \"-\"".into()));
        }
        if self.vms.lock().unwrap().contains_key(name) {
            return Err(Error::Invalid(format!("there is a VM {name}")));
        }
        Ok(())
    }
    fn insert(&self, m: &Arc<Machine>) -> Result<()> {
        let mut vms = self.vms.lock().unwrap();
        if vms.contains_key(&m.name) {
            return Err(Error::Invalid(format!("there is a VM {}", m.name)));
        }
        vms.insert(m.name.clone(), m.clone());
        Ok(())
    }
    fn find_template(&self, name: &str) -> Result<Arc<Template>> {
        self.templates.lock().unwrap().get(name).cloned().ok_or_else(|| Error::Invalid(format!("no template {name}")))
    }
    fn leave(&self, m: &Machine) {
        self.awake.lock().unwrap().remove(&key(m));
        self.changed.notify_waiters();
    }
    fn awake(&self) -> usize {
        self.awake.lock().unwrap().values().sum()
    }

    /// Find room for a VM that wakes up. Puts idle VMs to sleep until it fits,
    /// and waits if all are busy.
    async fn place(&self, vm: &Arc<Machine>, need: usize) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut awake = self.awake.lock().unwrap();
                // One VM may always run, or nothing would ever get done.
                if awake.is_empty() || awake.values().sum::<usize>() + need <= self.memory {
                    awake.insert(key(vm), need);
                    return;
                }
            }
            if !self.evict().await {
                // It can also get better without a notice, when a busy VM frees memory.
                let _ = tokio::time::timeout(TICK, changed).await;
            }
        }
    }

    /// Put the VM to sleep that has been idle for the longest time.
    async fn evict(&self) -> bool {
        let vms: Vec<_> = self.vms.lock().unwrap().values().cloned().collect();
        let mut idle: Vec<_> = vms
            .into_iter()
            .filter_map(|m| {
                let s = m.status();
                let since = s.idle.map(|_| s.since)?;
                drop(s);
                Some((since, m))
            })
            .collect();
        idle.sort_by_key(|i| i.0);
        for (_, m) in idle {
            // It is in use if that fails.
            let Ok(mut life) = m.life.try_lock() else { continue };
            if m.suspend(&mut life, true).await.is_ok() && matches!(*life, Life::Asleep(..)) {
                return true;
            }
        }
        false
    }
}

/// Measures load, and puts VMs to sleep that have nothing to do.
async fn housekeep(hv: Weak<Inner>, idle: Duration) {
    let mut ticks = tokio::time::interval((idle / 4).clamp(Duration::from_millis(5), TICK));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = Instant::now();
    loop {
        ticks.tick().await;
        let Some(hv) = hv.upgrade() else { return };
        let now = Instant::now();
        let ms = (now - last).as_secs_f64() * 1e3;
        let measure = now - last >= TICK;
        if measure {
            last = now;
        }
        let vms: Vec<_> = hv.vms.lock().unwrap().values().cloned().collect();
        for m in vms {
            let mut s = m.status();
            if measure {
                let cpu = m.cpu(&s, Some(&hv));
                s.load = ((cpu - s.counted) / ms).min(1.0);
                s.counted = cpu;
            }
            // A short nap is cheaper than putting the VM away.
            let long = |t: Option<Instant>| t.is_none_or(|t| t.saturating_duration_since(now) > hv.idle);
            if s.idle.is_some_and(long) && now - s.since >= hv.idle {
                drop(s);
                tokio::spawn(async move {
                    if let Ok(mut life) = m.life.try_lock() {
                        let _ = m.suspend(&mut life, true).await;
                    }
                });
            }
        }
    }
}
