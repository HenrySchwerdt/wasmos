//! Tasks, processes and the scheduler.
//!
//! Blocking is done by restarting: a system call that cannot finish leaves the
//! program counter in place and is tried again once something has changed.

use crate::smp::smp;
use crate::abi::*;
use crate::file::*;
use crate::frames::pool;
use crate::fs::{self, image, Inode, InodeRef, Kind, PageErr};
use crate::interp::{self, Cpu, Exit};
use crate::mm::{Mm, Trap};
use crate::net::Net;
use crate::signal::Action;
use crate::Host;
use std::cell::{RefCell, UnsafeCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

// --- globals -------------------------------------------------------------------

static mut HOST: Option<Box<dyn Host>> = None;
/// Nanoseconds after which a program gets a CPU of its own
const LONG: u64 = 1_000_000;
static mut GEN: u64 = 1;

pub fn host() -> &'static mut dyn Host {
    // SAFETY: single threaded, set by `Kernel::new` before anything else runs.
    unsafe { (*core::ptr::addr_of_mut!(HOST)).as_mut().unwrap().as_mut() }
}
/// Something changed that a blocked task may be waiting for.
pub fn bump() {
    unsafe { GEN += 1 }
}
pub fn gen() -> u64 {
    unsafe { GEN }
}
pub fn real_ns() -> u64 {
    host().real_ns()
}
pub fn mono_ns() -> u64 {
    host().mono_ns()
}

// --- results -------------------------------------------------------------------

pub enum Stop {
    /// Return -errno.
    Err(i32),
    /// Try again later.
    Block,
    /// Registers are already set up (exec, sigreturn, exit).
    Jump,
}
pub type Res<T> = Result<T, Stop>;

impl From<i32> for Stop {
    fn from(e: i32) -> Stop {
        Stop::Err(e)
    }
}
impl From<Trap> for Stop {
    fn from(t: Trap) -> Stop {
        match t {
            Trap::Chunk(c) => {
                image().request(c);
                Stop::Block
            }
            Trap::Oom => Stop::Block,
            _ => Stop::Err(EFAULT),
        }
    }
}
impl From<PageErr> for Stop {
    fn from(e: PageErr) -> Stop {
        match e {
            PageErr::Chunk(c) => Trap::Chunk(c).into(),
            PageErr::Eof => Stop::Err(EIO),
        }
    }
}

// --- tasks -----------------------------------------------------------------------

/// Address space shared between threads.
#[derive(Clone)]
pub struct MmRef(Rc<UnsafeCell<Mm>>);
impl MmRef {
    pub fn new(mm: Mm) -> MmRef {
        MmRef(Rc::new(UnsafeCell::new(mm)))
    }
    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut Mm {
        // SAFETY: callers hold the lock and do not hold two at the same time.
        unsafe { &mut *self.0.get() }
    }
    pub fn id(&self) -> usize {
        self.0.get() as usize
    }
}

#[derive(Clone)]
pub struct FsCtx {
    pub cwd: InodeRef,
    pub root: InodeRef,
    pub umask: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ready,
    /// Waiting for a change after this generation.
    Blocked(u64),
    Dead,
}

pub struct Task {
    pub tid: i32,
    pub pid: i32,
    pub cpu: Box<Cpu>,
    pub mm: MmRef,
    pub files: Rc<RefCell<FdTable>>,
    pub fs: Rc<RefCell<FsCtx>>,
    pub mask: u64,
    pub pending: u64,
    /// Mask to restore after a system call that changed it temporarily.
    pub saved_mask: Option<u64>,
    pub altstack: (u64, u32, u64),
    pub state: State,
    /// Deadline of the blocked system call, monotonic.
    pub deadline: Option<u64>,
    pub clear_tid: u64,
    /// The vfork parent that waits for this task.
    pub vfork_parent: Option<i32>,
    pub vfork_wait: bool,
    /// Futex key and bit set; `woken` is set by the waker.
    pub futex: Option<((usize, u64), u32)>,
    pub woken: bool,
    /// Bytes already written by a blocked write.
    pub progress: usize,
    /// Nanoseconds that it ran so far
    pub ran: u64,
    pub name: [u8; 16],
}

pub struct Proc {
    pub ppid: i32,
    pub pgid: i32,
    pub sid: i32,
    pub threads: u32,
    pub exit: Option<i32>,
    pub actions: Box<[Action; 65]>,
    pub pending: u64,
    /// Sender and status for the last signals: (pid, code, status).
    pub info: BTreeMap<u32, (i32, i32, i32)>,
    pub uid: [u32; 3],
    pub gid: [u32; 3],
    pub groups: Vec<u32>,
    pub exe: Vec<u8>,
    pub cmdline: Vec<u8>,
    pub environ: Vec<u8>,
    pub auxv: Vec<u8>,
    /// Real-time interval timer: expiry and interval.
    pub alarm: (u64, u64),
    pub console: Option<Rc<Console>>,
    /// Started by the host; its exit is reported there.
    pub top: bool,
    pub start: u64,
    pub cpu_ns: u64,
    pub child_cpu_ns: u64,
}

pub struct Kernel {
    pub tasks: BTreeMap<i32, Box<Task>>,
    pub procs: BTreeMap<i32, Proc>,
    pub root: InodeRef,
    pub next_pid: i32,
    pub net: Net,
    /// Timers up to this time have woken their readers.
    fired: u64,
    pub consoles: BTreeMap<i32, Rc<Console>>,
    /// Terminals in /dev/pts.
    pub terminals: BTreeMap<i32, Weak<Console>>,
    pub hostname: Vec<u8>,
    pub trace: bool,
    pub syscalls: u64,
    pub boot_ns: u64,
    pub oom_kills: u32,
    /// Task whose fork waited until caches were dropped.
    pub fork_retry: i32,
    pub fork_waits: bool,
    last_evict: u64,
    /// Tasks whose programs run without the lock. They are not in `tasks`.
    running: Vec<*mut Task>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Status {
    /// The time slice ended, call again.
    Running,
    /// Waiting for the host, or until this monotonic time.
    Idle(Option<u64>),
    /// No process left.
    Empty,
}

impl Kernel {
    pub fn new(host: Box<dyn Host>, index: &[u8]) -> Option<Kernel> {
        unsafe { HOST = Some(host) };
        pool().init();
        let root = fs::load_index(index)?;
        let mut k = Kernel {
            tasks: BTreeMap::new(),
            procs: BTreeMap::new(),
            root,
            next_pid: 1,
            net: Net::default(),
            fired: 0,
            consoles: BTreeMap::new(),
            terminals: BTreeMap::new(),
            hostname: b"wasmos".to_vec(),
            trace: false,
            syscalls: 0,
            boot_ns: mono_ns(),
            oom_kills: 0,
            fork_retry: 0,
            fork_waits: false,
            last_evict: 0,
            running: Vec::new(),
        };
        k.populate();
        Some(k)
    }

    fn populate(&mut self) {
        let dir = |p: &[u8], mode: u32| {
            let (d, n) = fs::parent_of(&self.root, p).unwrap();
            let have = d.entries().unwrap().borrow().get(n).cloned();
            let node = have.filter(|i| i.is_dir()).unwrap_or_else(|| {
                let i = Inode::dir(mode);
                let _ = d.link(n, &i);
                i
            });
            node.mode.set(S_IFDIR | mode);
            node
        };
        for (p, m) in [("/tmp", 0o1777), ("/run", 0o755), ("/run/lock", 0o1777), ("/root", 0o700), ("/sys", 0o755), ("/dev/shm", 0o1777), ("/dev/pts", 0o755)] {
            dir(p.as_bytes(), m);
        }
        let dev = dir(b"/dev", 0o755);
        for (n, maj, min) in [("null", 1, 3), ("zero", 1, 5), ("full", 1, 7), ("random", 1, 8), ("urandom", 1, 9), ("tty", 5, 0), ("console", 5, 1), ("ptmx", 5, 2)] {
            let _ = dev.link(n.as_bytes(), &Inode::new(S_IFCHR | 0o666, maj << 8 | min, Kind::Dev));
        }
        for (n, t) in [("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"), ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2")] {
            let _ = dev.link(n.as_bytes(), &Inode::symlink(t.as_bytes()));
        }
        let _ = self.root.link(b"proc", &Inode::new(S_IFDIR | 0o555, 0, Kind::Proc(crate::procfs::ProcNode::Root)));
        for (p, s) in [
            ("/etc/resolv.conf", "nameserver 10.0.2.3\n"),
            ("/etc/hostname", "wasmos\n"),
            ("/etc/hosts", "127.0.0.1 localhost wasmos\n"),
            // Translations double the package lists. Everything is in memory
            // and disposable, so syncing and the sandbox user gain nothing.
            ("/etc/apt/apt.conf.d/99wasmos", "Acquire::Languages \"none\";\nAPT::Sandbox::User \"root\";\nDPkg::Options { \"--force-unsafe-io\"; };\n"),
        ] {
            self.put_file(p.as_bytes(), s.as_bytes(), 0o644);
        }
        self.list_cpus();
    }

    /// How many CPUs the guest sees and the host may run it on.
    pub fn set_cpus(&mut self, n: usize) {
        let n = n.clamp(1, crate::smp::MAX);
        if n != smp().count {
            smp().count = n;
            self.list_cpus();
        }
    }
    fn list_cpus(&mut self) {
        let n = smp().count;
        let list = if n > 1 { format!("0-{}\n", n - 1) } else { "0\n".into() };
        for f in ["online", "possible", "present"] {
            self.put_file(format!("/sys/devices/system/cpu/{f}").as_bytes(), list.as_bytes(), 0o444);
        }
    }

    /// Give a terminal a name in /dev/pts.
    pub fn add_terminal(&mut self, c: &Rc<Console>) {
        let gone: Vec<i32> = self.terminals.iter().filter(|(_, c)| c.upgrade().is_none_or(|c| c.hung.get())).map(|(n, _)| *n).collect();
        let dir = fs::parent_of(&self.root, b"/dev/pts/x").map(|d| d.0);
        for n in gone {
            self.terminals.remove(&n);
            if let Some(d) = &dir {
                d.unlink(n.to_string().as_bytes());
            }
        }
        let n = (0..).find(|n| !self.terminals.contains_key(n)).unwrap();
        let node = Inode::new(S_IFCHR | 0o620, 0x8800 + n as u64, Kind::Dev);
        if let Some(d) = &dir {
            let _ = d.link(n.to_string().as_bytes(), &node);
        }
        c.number.set(n);
        *c.node.borrow_mut() = Some(node);
        self.terminals.insert(n, Rc::downgrade(c));
    }

    /// The program that showed a terminal closed it.
    fn hang_up(&mut self) {
        for c in crate::file::hung_up() {
            if let Some((d, _)) = fs::parent_of(&self.root, b"/dev/pts/x") {
                d.unlink(c.number.get().to_string().as_bytes());
            }
            let leader = self.procs.iter().find(|(i, p)| p.sid == **i && p.console.as_ref().is_some_and(|x| Rc::ptr_eq(x, &c))).map(|x| *x.0);
            if let Some(pid) = leader {
                self.signal_proc(pid, SIGHUP, (0, 0x80, 0));
            }
            self.signal_group(c.pgrp.get(), SIGHUP, (0, 0x80, 0));
        }
    }

    /// Create or replace a file (host API).
    pub fn put_file(&mut self, path: &[u8], data: &[u8], mode: u32) -> bool {
        let Some((d, n)) = fs::parent_of(&self.root, path) else { return false };
        let f = Inode::file(mode);
        f.write_all(data);
        d.link(n, &f).is_ok()
    }

    /// Read a file (host API). EAGAIN means that the image must load first.
    pub fn get_file(&mut self, path: &[u8]) -> Result<Vec<u8>, i32> {
        let (d, n) = fs::parent_of(&self.root, path).ok_or(ENOENT)?;
        let mut f = d.entries().and_then(|e| e.borrow().get(n).cloned()).ok_or(ENOENT)?;
        if let Kind::Symlink(t) = &f.kind {
            let t = if t.first() == Some(&b'/') { t.clone() } else { [&fs::dir_path(&d)[..], b"/", t].concat() };
            let (d, n) = fs::parent_of(&self.root, &t).ok_or(ENOENT)?;
            let g = d.entries().and_then(|e| e.borrow().get(n).cloned()).ok_or(ENOENT)?;
            f = g;
        }
        if !matches!(f.kind, Kind::File(_)) {
            return Err(EISDIR);
        }
        f.read_all().map_err(|e| match e {
            PageErr::Chunk(c) => {
                image().request(c);
                EAGAIN
            }
            PageErr::Eof => EIO,
        })
    }

    /// Start a process. Returns its pid, which also names its console.
    pub fn spawn(&mut self, argv: &[Vec<u8>], env: &[Vec<u8>], cwd: &[u8], tty: Option<(u16, u16)>) -> Result<i32, i32> {
        let pid = self.new_pid();
        let con = Rc::new(Console::new(tty.is_some(), false));
        if tty.is_some() {
            self.add_terminal(&con);
        }
        let name = if tty.is_some() { format!("/dev/pts/{}", con.number.get()) } else { "pipe:[1]".into() };
        con.id.set(pid);
        con.pgrp.set(pid);
        if let Some(s) = tty {
            con.size.set(s);
        }
        let mut files = FdTable::default();
        for i in 0..3u32 {
            let f = File::new(FileKind::Console(Slave::new(&con), i.max(1)), O_RDWR, name.as_bytes());
            files.set(i as usize, f, false);
        }
        let root = self.root.clone();
        let mut t = Box::new(Task {
            tid: pid,
            pid,
            cpu: Default::default(),
            mm: MmRef::new(Mm::new()),
            files: Rc::new(RefCell::new(files)),
            fs: Rc::new(RefCell::new(FsCtx { cwd: root.clone(), root, umask: 0o22 })),
            mask: 0,
            pending: 0,
            saved_mask: None,
            altstack: (0, 2, 0),
            state: State::Ready,
            deadline: None,
            clear_tid: 0,
            vfork_parent: None,
            vfork_wait: false,
            futex: None,
            woken: false,
            progress: 0,
            ran: 0,
            name: [0; 16],
        });
        self.procs.insert(pid, Proc {
            ppid: 0,
            pgid: pid,
            sid: pid,
            threads: 1,
            exit: None,
            actions: Box::new([Action::default(); 65]),
            pending: 0,
            info: BTreeMap::new(),
            uid: [0; 3],
            gid: [0; 3],
            groups: vec![0],
            exe: Vec::new(),
            cmdline: Vec::new(),
            environ: Vec::new(),
            auxv: Vec::new(),
            alarm: (0, 0),
            console: Some(con.clone()),
            top: true,
            start: mono_ns(),
            cpu_ns: 0,
            child_cpu_ns: 0,
        });
        self.consoles.insert(pid, con);
        let r = (|| {
            if !cwd.is_empty() {
                let d = self.walk(&t, None, cwd, true)?.node()?;
                t.fs.borrow_mut().cwd = d;
            }
            let path = self.search_path(&t, &argv[0], env)?;
            // The program may not be loaded yet, so start it with a call to
            // execve that can be restarted like any other.
            let r = self.stage_exec(&mut t, &path, argv, env);
            if !pool().oom {
                return r;
            }
            // Nobody else may be there to make room.
            self.reclaim(false);
            pool().oom = false;
            self.stage_exec(&mut t, &path, argv, env)
        })();
        match r {
            Ok(()) => {
                self.tasks.insert(pid, t);
                Ok(pid)
            }
            Err(e) => {
                self.procs.remove(&pid);
                self.consoles.remove(&pid);
                Err(match e {
                    Stop::Err(e) => e,
                    _ if pool().oom => ENOMEM,
                    _ => EIO,
                })
            }
        }
    }

    fn search_path(&self, t: &Task, name: &[u8], env: &[Vec<u8>]) -> Res<Vec<u8>> {
        if name.contains(&b'/') {
            self.walk(t, None, name, true)?.node()?;
            return Ok(name.to_vec());
        }
        let path = env.iter().find_map(|e| e.strip_prefix(b"PATH=")).unwrap_or(b"/usr/bin:/bin");
        for d in path.split(|b| *b == b':') {
            let p = [d, b"/", name].concat();
            if self.walk(t, None, &p, true).and_then(|r| r.node()).is_ok() {
                return Ok(p);
            }
        }
        Err(ENOENT.into())
    }

    pub fn new_pid(&mut self) -> i32 {
        loop {
            self.next_pid = if self.next_pid >= 4_000_000 { 2 } else { self.next_pid + 1 };
            let p = self.next_pid;
            if !self.procs.contains_key(&p) && !self.others().any(|t| t.tid == p) {
                return p;
            }
        }
    }

    // --- host events ---------------------------------------------------------

    pub fn console_input(&mut self, id: i32, data: &[u8], eof: bool) {
        let Some(c) = self.consoles.get(&id).cloned() else { return };
        if let Some(sig) = c.feed(data) {
            let pg = c.pgrp.get();
            self.signal_group(pg, sig, (0, 0x80, 0));
        }
        if eof {
            c.eof.set(true);
            bump();
        }
    }

    pub fn console_resize(&mut self, id: i32, rows: u16, cols: u16) {
        let Some(c) = self.consoles.get(&id).cloned() else { return };
        c.size.set((rows, cols));
        self.signal_group(c.pgrp.get(), SIGWINCH, (0, 0x80, 0));
    }

    pub fn signal_group(&mut self, pg: i32, sig: u32, info: (i32, i32, i32)) -> bool {
        let pids: Vec<i32> = self.procs.iter().filter(|(_, p)| p.pgid == pg && p.exit.is_none()).map(|(k, _)| *k).collect();
        for p in &pids {
            self.signal_proc(*p, sig, info);
        }
        !pids.is_empty()
    }

    pub fn signal_proc(&mut self, pid: i32, sig: u32, info: (i32, i32, i32)) {
        if let Some(p) = self.procs.get_mut(&pid) {
            if sig != 0 && p.exit.is_none() {
                p.pending |= 1 << (sig - 1);
                p.info.insert(sig, info);
                bump();
            }
        }
    }

    // --- scheduler -------------------------------------------------------------

    /// All tasks except the one that makes a system call now.
    pub fn others(&self) -> impl Iterator<Item = &Task> {
        // SAFETY: a running task stays where it is until it has the lock. Its
        // program only changes registers and, with the lock, memory.
        self.tasks.values().map(|t| &**t).chain(self.running.iter().map(|t| unsafe { &**t }))
    }

    /// Send a signal to one of `others`. Returns its process.
    pub fn post(&mut self, tid: i32, signals: u64) -> Option<i32> {
        if let Some(t) = self.tasks.get_mut(&tid) {
            t.pending |= signals;
            return Some(t.pid);
        }
        // SAFETY: as in `others`
        let t = self.running.iter().map(|t| unsafe { &mut **t }).find(|t| t.tid == tid)?;
        t.pending |= signals;
        Some(t.pid)
    }

    /// Is there something to do for a task, and may it run next to the others?
    fn ready(&self, t: &Task, now: u64) -> bool {
        let go = match t.state {
            State::Ready => true,
            State::Blocked(g) => g != gen() || t.deadline.is_some_and(|d| d <= now),
            State::Dead => false,
        };
        let (id, shared) = (t.mm.id(), t.mm.get().shared);
        // SAFETY: as in `others`
        go && !self.running.iter().map(|r| unsafe { &(**r).mm }).any(|m| m.id() == id || (shared && m.get().shared))
    }

    /// Run for about `slice_ns`, but not more than `turns` turns. Some
    /// platforms stop the clock while code runs, so time alone is not enough.
    pub fn run(&mut self, slice_ns: u64, turns: u32) -> Status {
        // SAFETY: there is no other CPU.
        unsafe { Self::run_on(self, 0, false, 0, slice_ns, turns) }
    }

    /// The same for one of several CPUs; `others` if more of them are busy.
    ///
    /// # Safety
    /// This CPU must have the lock. While programs run, others use the kernel.
    pub unsafe fn run_on(this: *mut Kernel, cpu: usize, others: bool, late: u32, slice_ns: u64, turns: u32) -> Status {
        smp().enter(cpu, others, late);
        let r = Self::slice(this, cpu, slice_ns, turns);
        smp().leave(cpu);
        r
    }

    unsafe fn slice(this: *mut Kernel, cpu: usize, slice_ns: u64, mut turns: u32) -> Status {
        let begin = mono_ns();
        loop {
            let now = mono_ns();
            (*this).fire_timers(now);
            let ids: Vec<i32> = (*this).tasks.keys().copied().collect();
            let mut ran = false;
            for id in ids {
                let k = &mut *this;
                if !k.tasks.get(&id).is_some_and(|t| k.ready(t, now)) {
                    continue;
                }
                let mut t = k.tasks.remove(&id).unwrap();
                turns = turns.saturating_sub(1);
                ran |= Self::step(this, &mut *t, cpu);
                let k = &mut *this;
                if t.state == State::Dead {
                    k.finish_task(t);
                } else {
                    k.tasks.insert(id, t);
                }
                if pool().oom {
                    k.out_of_memory();
                }
                k.hang_up();
                if smp().stops(cpu) {
                    return Status::Running;
                }
                if smp().count > 1 {
                    k.share();
                }
            }
            let k = &mut *this;
            k.evict();
            if k.tasks.is_empty() && k.running.is_empty() {
                return Status::Empty;
            }
            let now = mono_ns();
            if !ran {
                let next = k.next_deadline();
                // Some may have to wait for what another CPU runs. That one
                // will look after them.
                let due = k.running.is_empty() && next.is_some_and(|d| d <= now);
                if !due && !k.tasks.values().any(|t| k.ready(t, now)) {
                    return Status::Idle(next);
                }
            }
            if now >= begin + slice_ns || turns == 0 {
                return Status::Running;
            }
        }
    }

    /// Get help if several programs are busy. Those that are done soon do most
    /// of their work in the kernel, which only one CPU can run.
    fn share(&self) {
        if self.tasks.len() < 2 {
            return;
        }
        let now = mono_ns();
        let n = self.tasks.values().filter(|t| t.ran > LONG && t.state == State::Ready && self.ready(t, now)).count();
        if n > 1 {
            smp().live = true;
            host().wake((n - 1).min(smp().count - 1));
        }
    }

    /// Free everything that can be made or loaded again. Before a snapshot,
    /// what came from the template stays.
    pub fn reclaim(&mut self, snapshot: bool) {
        crate::prelink::evict(snapshot);
        if snapshot {
            image().evict_unpinned();
        } else {
            image().evict();
        }
        pool().flushes += 1;
        for t in self.tasks.values() {
            t.mm.get().flush_tlb();
        }
        pool().drop_all_code(snapshot);
    }

    /// Make room after an allocation failed: drop caches, then kill the
    /// process that uses the most memory.
    fn out_of_memory(&mut self) {
        let p = pool();
        p.oom = false;
        let fork = core::mem::take(&mut self.fork_waits);
        bump();
        self.reclaim(false);
        // A little room, so that a process near the limit gets on.
        // A fork can fail, so nobody has to die for it.
        if p.used() + p.extra + p.limit / 64 < p.limit + p.coming() || fork {
            return;
        }
        let dying = |p: &Proc| p.exit.is_none() && p.pending >> (SIGKILL - 1) & 1 == 1;
        if self.procs.values().any(dying) {
            return;
        }
        if let Some(pid) = self.others().max_by_key(|t| t.mm.get().own_pages()).map(|t| t.pid) {
            self.oom_kills += 1;
            self.signal_proc(pid, SIGKILL, (0, 0x80, 0));
        }
    }

    fn evict(&mut self) {
        if pool().full() {
            let now = mono_ns();
            if now - self.last_evict > 100_000_000 {
                self.last_evict = now;
                image().evict();
            }
        }
    }

    fn next_deadline(&self) -> Option<u64> {
        let t = self.tasks.values().filter_map(|t| t.deadline);
        let a = self.procs.values().map(|p| p.alarm.0).filter(|a| *a != 0);
        let f = self.others().flat_map(|t| {
            let fds = t.files.borrow();
            fds.fds.iter().flatten().filter_map(|(f, _)| match &f.kind {
                FileKind::Timer(e, _) if e.get() > self.fired => Some(e.get()),
                _ => None,
            }).collect::<Vec<_>>()
        });
        t.chain(a).chain(f).chain(crate::drm::card().and_then(|c| c.deadline())).min()
    }

    fn fire_timers(&mut self, now: u64) {
        let due: Vec<i32> = self.procs.iter().filter(|(_, p)| p.alarm.0 != 0 && p.alarm.0 <= now).map(|(k, _)| *k).collect();
        for pid in due {
            let a = &mut self.procs.get_mut(&pid).unwrap().alarm;
            a.0 = if a.1 == 0 { 0 } else { now + a.1 };
            self.signal_proc(pid, SIGALRM, (0, 0x80, 0));
        }
        if let Some(c) = crate::drm::card() {
            c.tick(now);
        }
        // A timerfd that expires must wake its readers.
        for t in self.others() {
            for (f, _) in t.files.borrow().fds.iter().flatten() {
                if let FileKind::Timer(e, _) = &f.kind {
                    if e.get() > self.fired && e.get() <= now {
                        bump();
                    }
                }
            }
        }
        self.fired = now;
    }

    /// Give one task a turn. Returns whether it made progress.
    ///
    /// # Safety
    /// See `run_on`. `task` must not be in `tasks`.
    unsafe fn step(this: *mut Kernel, task: *mut Task, cpu: usize) -> bool {
        // Others use both while the program runs, so these are made again after it.
        let (mut k, mut t) = (&mut *this, &mut *task);
        let mm = t.mm.get();
        if mm.last_tid != t.tid || mm.shared {
            t.cpu.resv.2 = 0;
            mm.last_tid = t.tid;
        }
        if t.vfork_wait {
            t.state = State::Blocked(gen());
            return false;
        }
        let was_blocked = t.state != State::Ready;
        t.state = State::Ready;
        if k.deliver_signals(t, was_blocked) && t.state == State::Dead {
            return true;
        }
        let start = mono_ns();
        let (mut progress, mut turn) = (false, true);
        // Jumps per turn; a few milliseconds of work at most.
        for _ in 0..64 {
            let g = gen();
            k.running.push(task);
            let e = interp::run(&mut t.cpu, t.mm.get(), 200_000);
            (k, t) = (&mut *this, &mut *task);
            k.running.retain(|r| *r != task);
            match e {
                Exit::Ecall => {
                    k.syscalls += 1;
                    let (pc, nr) = (t.cpu.pc, t.cpu.x[17]);
                    // Since now nobody else changes anything.
                    let g = gen();
                    match k.syscall(t) {
                        Ok(v) => {
                            t.cpu.x[10] = v as u64;
                            k.done(t, pc);
                            // sched_yield, or a poll without result: others may
                            // need a lock that this one holds most of the time.
                            if nr == 124 || v == 0 && matches!(nr, 22 | 72 | 73) {
                                turn = false;
                            }
                        }
                        Err(Stop::Err(e)) => {
                            t.cpu.x[10] = -(e as i64) as u64;
                            k.done(t, pc);
                        }
                        Err(Stop::Jump) => {
                            t.deadline = None;
                            t.futex = None;
                        }
                        Err(Stop::Block) => {
                            if t.state == State::Ready {
                                // A signal that the call just unblocked must
                                // not wait for the next event.
                                let p = k.procs.get(&t.pid).map_or(0, |p| p.pending);
                                let now = (t.pending | p) & !t.mask != 0;
                                t.state = State::Blocked(if now { 0 } else { g });
                            }
                            k.charge(t, start);
                            return progress;
                        }
                    }
                    if t.state == State::Dead {
                        break;
                    }
                    if t.vfork_wait {
                        t.state = State::Blocked(gen());
                        break;
                    }
                }
                Exit::Budget => {
                    k.charge(t, start);
                    return true;
                }
                Exit::Ebreak => k.fault_signal(t, SIGTRAP, t.cpu.pc),
                Exit::Trap(Trap::Chunk(c)) => {
                    image().request(c);
                    t.state = State::Blocked(g);
                    k.charge(t, start);
                    return progress;
                }
                Exit::Trap(Trap::Oom) => {
                    t.state = State::Blocked(g);
                    k.charge(t, start);
                    return progress;
                }
                Exit::Trap(Trap::Ill) => {
                    if k.trace {
                        let mut b = [0; 4];
                        let _ = t.mm.get().read(t.cpu.pc, &mut b);
                        eprintln!("[{}] illegal instruction {:08x} at {:x}", t.tid, u32::from_le_bytes(b), t.cpu.pc);
                    }
                    k.fault_signal(t, SIGILL, t.cpu.pc)
                }
                Exit::Trap(Trap::Segv(a)) => {
                    if k.trace {
                        eprintln!("[{}] segfault at {:x}, pc {:x}", t.tid, a, t.cpu.pc);
                        for (i, r) in t.cpu.x[1..32].iter().enumerate() {
                            eprint!("x{}={r:x}{}", i + 1, if i % 8 == 7 { "\n" } else { " " });
                        }
                        eprintln!();
                    }
                    k.fault_signal(t, SIGSEGV, a)
                }
                Exit::Trap(Trap::Bus(a)) => k.fault_signal(t, SIGBUS, a),
            }
            progress = true;
            k.deliver_signals(t, false);
            if t.state == State::Dead || !turn || smp().stops(cpu) {
                break;
            }
        }
        k.charge(t, start);
        true
    }

    fn charge(&mut self, t: &mut Task, start: u64) {
        let d = mono_ns() - start;
        t.ran += d;
        if let Some(p) = self.procs.get_mut(&t.pid) {
            p.cpu_ns += d;
        }
    }

    /// A system call finished normally.
    fn done(&mut self, t: &mut Task, pc: u64) {
        t.cpu.pc = pc + 4;
        t.deadline = None;
        t.futex = None;
        t.woken = false;
        t.progress = 0;
        // Keep the temporary mask until signals were delivered.
        if t.cpu.x[10] as i64 != -(EINTR as i64) {
            if let Some(m) = t.saved_mask.take() {
                t.mask = m;
            }
        }
    }

    // --- exit --------------------------------------------------------------------

    /// End a whole process with a wait status.
    pub fn kill_proc(&mut self, t: &mut Task, status: i32) {
        let pid = t.pid;
        t.state = State::Dead;
        let others: Vec<i32> = self.tasks.iter().filter(|(_, o)| o.pid == pid).map(|(k, _)| *k).collect();
        if let Some(p) = self.procs.get_mut(&pid) {
            p.exit.get_or_insert(status);
        }
        for o in others {
            let o = self.tasks.remove(&o).unwrap();
            self.finish_task(o);
        }
    }

    /// Release a dead task; the last thread ends the process.
    fn finish_task(&mut self, mut t: Box<Task>) {
        self.release_mm(&mut t);
        let pid = t.pid;
        drop(t);
        let Some(p) = self.procs.get_mut(&pid) else { return };
        p.threads -= 1;
        if p.threads > 0 {
            return;
        }
        let status = *p.exit.get_or_insert(0);
        let (ppid, top) = (p.ppid, p.top);
        p.alarm = (0, 0);
        p.console = None;
        crate::lock::process_gone(pid);
        bump();
        // Orphans belong to nobody and vanish when they end.
        let zombies: Vec<i32> = self.procs.iter().filter(|(_, c)| c.ppid == pid && c.exit.is_some() && c.threads == 0).map(|(k, _)| *k).collect();
        for z in zombies {
            self.procs.remove(&z);
        }
        for c in self.procs.values_mut().filter(|c| c.ppid == pid) {
            c.ppid = 1;
        }
        if top {
            self.procs.remove(&pid);
            self.consoles.remove(&pid);
            host().exited(pid, if status & 127 == 0 { status >> 8 } else { 128 + (status & 127) });
            return;
        }
        let ignored = match self.procs.get(&ppid) {
            Some(pp) => {
                let a = &pp.actions[SIGCHLD as usize];
                a.handler == 1 || a.flags & 2 != 0
            }
            None => true,
        };
        if ignored {
            self.procs.remove(&pid);
        }
        let code = if status & 127 == 0 { 1 } else { 2 };
        let st = if status & 127 == 0 { status >> 8 } else { status & 127 };
        self.signal_proc(ppid, SIGCHLD, (pid, code, st));
    }

    /// The task stops using its address space (exit or exec).
    pub fn release_mm(&mut self, t: &mut Task) {
        if t.clear_tid != 0 {
            let a = t.clear_tid;
            t.clear_tid = 0;
            if t.mm.get().w32(a, 0).is_ok() {
                self.futex_wake(t, a, 1, !0);
            }
        }
        if let Some(p) = t.vfork_parent.take() {
            if let Some(p) = self.tasks.get_mut(&p) {
                p.vfork_wait = false;
                p.state = State::Ready;
                bump();
            }
        }
    }

    pub fn proc(&mut self, t: &Task) -> &mut Proc {
        self.procs.get_mut(&t.pid).unwrap()
    }
}
