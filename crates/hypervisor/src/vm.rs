//! One virtual machine: instances of wasmos.wasm with their host functions.
//! `Vm` is used by one thread at a time; `core.rs` takes care of that. What
//! several threads use is in `cpus.rs`.

use crate::cpus::Cpus;
use crate::image::Image;
use crate::memory;
use crate::module::{Compiler, Ready};
use crate::net::{self, Connect, Socket};
use crate::snapshot::{Pages, Shown, Snapshot, Template, PAGE};
use crate::{Error, Result, Spawn, Stats};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use wasmtime::{AsContextMut, Caller, Extern, Global, GlobalType, Instance, Linker, Memory, Module, Mutability, Ref, ResourceLimiter, Store};
use wasmtime::{Table, TypedFunc, Val, ValType, WasmParams, WasmResults};

/// Milliseconds of guest work before others get their turn.
const SLICE: f64 = 10.0;
/// Room for the emulator itself, above what the guest may use.
const OVERHEAD: usize = 128 << 20;
/// A reader waits while the guest has more than this to read from a socket.
const UNREAD: u32 = 1 << 20;

const ENV: [(&str, &str); 5] = [
    ("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
    ("HOME", "/root"),
    ("USER", "root"),
    ("LANG", "C.UTF-8"),
    ("TERM", "xterm-256color"),
];

/// What programs in the VM do.
pub enum Event<'a> {
    Output { pid: i32, stream: u32, data: &'a [u8] },
    Exit { pid: i32, code: i32 },
}

/// What a VM needs from outside.
#[derive(Clone)]
pub struct Platform {
    pub compiler: Arc<Compiler>,
    pub image: Arc<Image>,
    pub connect: Option<Connect>,
    pub jit: u32,
    pub runtime: tokio::runtime::Handle,
}

/// Milliseconds on a clock that all VMs of this process share.
pub fn now_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1e3
}

struct Limiter(Arc<Cpus>);
impl ResourceLimiter for Limiter {
    fn memory_growing(&mut self, _: usize, desired: usize, _: Option<usize>) -> wasmtime::Result<bool> {
        Ok(desired <= self.0.bytes.load(Ordering::Relaxed))
    }
    fn table_growing(&mut self, _: usize, desired: usize, _: Option<usize>) -> wasmtime::Result<bool> {
        Ok(desired <= 1 << 24)
    }
    // Each batch of compiled guest code is an instance.
    fn instances(&self) -> usize {
        usize::MAX
    }
}

/// Exports that guest modules import.
#[derive(Clone)]
struct Exports {
    memory: Memory,
    table: Table,
    slow: Extern,
}

struct Env {
    vm: Arc<Cpus>,
    /// Number of this CPU
    cpu: usize,
    limiter: Limiter,
    exports: Option<Exports>,
    /// How many modules of guest code it has linked
    linked: usize,
}

struct Functions {
    alloc: TypedFunc<u32, u32>,
    boot: TypedFunc<(u32, u32, u32), i32>,
    spawn: TypedFunc<(u32, u32, u32, u32), i32>,
    run: TypedFunc<(f64, u32, u32), f64>,
    input: TypedFunc<(i32, u32, u32, u32), ()>,
    resize: TypedFunc<(i32, u32, u32), ()>,
    kill: TypedFunc<(i32, u32), ()>,
    chunk_ready: TypedFunc<(u32, u32, u32), ()>,
    chunk_place: TypedFunc<u32, u32>,
    chunk_placed: TypedFunc<(u32, u32), ()>,
    chunk_same: TypedFunc<(u32, u32), u64>,
    net_connected: TypedFunc<(u32, u32), ()>,
    net_data: TypedFunc<(u32, u32, u32), u32>,
    net_eof: TypedFunc<u32, ()>,
    put_file: TypedFunc<(u32, u32, u32, u32), i32>,
    get_file: TypedFunc<(u32, u32), i32>,
    out_ptr: TypedFunc<(), u32>,
    set_memory: TypedFunc<u32, ()>,
    stat: TypedFunc<u32, f64>,
    trim: TypedFunc<u32, ()>,
    jit_enable: TypedFunc<(u32, u32, u32, u32, u32, u32), u32>,
    jit_ready: TypedFunc<(u32, u32, u32, u32), u32>,
    jit_suspend: TypedFunc<(), ()>,
    jit_record: TypedFunc<(), ()>,
    jit_export: TypedFunc<(), u32>,
    cpus: TypedFunc<u32, ()>,
}

pub enum Step {
    /// There is more to do.
    Again,
    /// Wait for an event.
    Wait,
    /// Wait for an event, at most until then.
    Until(Instant),
    /// Nothing to do for this CPU, but others are still busy.
    Others,
}

/// An instance of the program. All of a VM have the same memory.
pub struct Cpu {
    store: Store<Env>,
    memory: Memory,
    f: Functions,
}

pub struct Vm {
    cpu: Cpu,
    shared: Arc<Cpus>,
    /// Readers that were told to wait.
    paused: Vec<net::Ack>,
    /// All programs wait: the time of the next timer.
    pub idle: Option<Option<Instant>>,
    /// Threshold of the JIT while its code is recorded
    recording: Option<u32>,
}

fn bytes<'a>(caller: &'a mut Caller<'_, Env>, p: u32, n: u32) -> wasmtime::Result<(&'a mut [u8], &'a Arc<Cpus>)> {
    let memory = caller.data().exports.as_ref().expect("instance is complete").memory;
    let (all, env) = memory.data_and_store_mut(caller);
    let d = all.get_mut(p as usize..p as usize + n as usize).ok_or(wasmtime::Trap::MemoryOutOfBounds)?;
    Ok((d, &env.vm))
}

pub fn linker(engine: &wasmtime::Engine) -> Result<LinkerPre> {
    let mut l = Linker::<Env>::new(engine);
    l.func_wrap("host", "real_ms", || SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1e3))?;
    l.func_wrap("host", "mono_ms", |c: Caller<Env>| c.data().vm.offset + now_ms())?;
    l.func_wrap("host", "random", |mut c: Caller<Env>, p: u32, n: u32| -> wasmtime::Result<()> {
        getrandom::fill(bytes(&mut c, p, n)?.0).map_err(|e| wasmtime::Error::msg(e.to_string()))
    })?;
    l.func_wrap("host", "output", |mut c: Caller<Env>, pid: i32, stream: u32, p: u32, n: u32| -> wasmtime::Result<()> {
        let (data, vm) = bytes(&mut c, p, n)?;
        (vm.state().sink)(Event::Output { pid, stream, data });
        Ok(())
    })?;
    l.func_wrap("host", "exited", |mut c: Caller<Env>, pid: i32, code: i32| {
        let mut s = c.data_mut().vm.state();
        s.pids.remove(&pid);
        (s.sink)(Event::Exit { pid, code });
    })?;
    // The guest is in the middle of something, so this has to wait.
    l.func_wrap("host", "chunk", |c: Caller<Env>, id: u32| c.data().vm.state().chunks.push(id))?;
    l.func_wrap("host", "net_connect", |mut c: Caller<Env>, id: u32, p: u32, n: u32, port: u32| -> wasmtime::Result<()> {
        let (host, vm) = bytes(&mut c, p, n)?;
        let host = String::from_utf8_lossy(host).into_owned();
        let p = &vm.platform;
        let s = Socket::open(&p.runtime, p.connect.clone(), vm.attach.clone(), id, host, port as u16);
        vm.state().sockets.insert(id, s);
        Ok(())
    })?;
    l.func_wrap("host", "net_send", |mut c: Caller<Env>, id: u32, p: u32, n: u32| -> wasmtime::Result<()> {
        let (data, vm) = bytes(&mut c, p, n)?;
        if let Some(s) = vm.state().sockets.get(&id) {
            s.send(data.to_vec());
        }
        Ok(())
    })?;
    l.func_wrap("host", "net_close", |c: Caller<Env>, id: u32, close: u32| {
        let sockets = &mut c.data().vm.state().sockets;
        if close != 0 {
            if let Some(s) = sockets.remove(&id) {
                s.close();
            }
        } else if let Some(s) = sockets.get(&id) {
            s.end();
        }
    })?;
    l.func_wrap("host", "jit", |mut c: Caller<Env>, p: u32, n: u32, size: u32| install(&mut c, p, n, size).unwrap_or(0))?;
    l.func_wrap("host", "lock", |mut c: Caller<Env>| -> wasmtime::Result<u32> {
        let (vm, cpu) = (c.data().vm.clone(), c.data().cpu);
        vm.lock(cpu);
        catch_up(&mut c)?;
        Ok(cpu as u32 | (vm.stops(cpu) as u32) << 8 | late(&c) << 9)
    })?;
    l.func_wrap("host", "unlock", |c: Caller<Env>| c.data().vm.unlock())?;
    l.func_wrap("host", "wake", |c: Caller<Env>, cpus: u32, stacks: u32| {
        let vm = &c.data().vm;
        vm.stacks.store(stacks, Ordering::Relaxed);
        vm.wake(cpus);
    })?;
    Ok(LinkerPre(l))
}
/// Hides the type of the host state.
pub struct LinkerPre(Linker<Env>);

/// Compile guest code and link it, which fills in its table entries.
fn install(c: &mut Caller<Env>, p: u32, n: u32, size: u32) -> wasmtime::Result<u32> {
    let vm = c.data().vm.clone();
    let code = bytes(c, p, n)?.0;
    let compiler = &vm.platform.compiler;
    let module = if vm.wait_for_code.load(Ordering::Relaxed) { Some(compiler.guest(code)?) } else { compiler.known(code) };
    if !module.is_some_and(|m| vm.add_code(m, size)) {
        vm.compile(code.to_vec(), size);
    }
    catch_up(&mut *c)?;
    Ok(if late(c) == 0 { 1 } else { 2 })
}

/// Modules that this CPU still has to link
fn late(c: &impl wasmtime::AsContext<Data = Env>) -> u32 {
    let c = c.as_context();
    (c.data().vm.expected.load(Ordering::Acquire) - c.data().linked) as u32
}

/// Learn what the other CPUs did: how large the memory is, and new code.
fn catch_up(mut c: impl AsContextMut<Data = Env>) -> wasmtime::Result<()> {
    let mut c = c.as_context_mut();
    let vm = c.data().vm.clone();
    let memory = c.data().exports.as_ref().expect("instance is complete").memory;
    let more = vm.map.get().map_or(0, |m| m.size()).saturating_sub(memory.data_size(&c));
    if more > 0 {
        memory.grow(&mut c, more as u64 / 65536)?;
    }
    while c.data().linked < vm.modules.load(Ordering::Acquire) {
        let n = c.data().linked;
        let (module, size) = vm.code.lock().unwrap().modules[n].clone();
        let e = c.data().exports.clone().expect("instance is complete");
        let missing = (size as u64).saturating_sub(e.table.size(&c));
        if missing > 0 {
            e.table.grow(&mut c, missing.max(256), Ref::Func(None))?;
        }
        link(&mut c, &e, &module, None)?;
        c.data_mut().linked += 1;
    }
    Ok(())
}

/// Instantiate guest code. The store keeps it.
fn link(mut c: impl AsContextMut, e: &Exports, module: &Module, base: Option<Global>) -> wasmtime::Result<()> {
    let imports: Vec<Extern> = module
        .imports()
        .map(|i| match i.name() {
            "base" => base.expect("only for code that was compiled in advance").into(),
            "memory" => e.memory.into(),
            "table" => e.table.into(),
            _ => e.slow.clone(),
        })
        .collect();
    Instance::new(&mut c, module, &imports)?;
    Ok(())
}

impl Cpu {
    fn new(vm: &Arc<Cpus>, cpu: usize) -> wasmtime::Result<Cpu> {
        let compiler = &vm.platform.compiler;
        let env = Env { vm: vm.clone(), cpu, limiter: Limiter(vm.clone()), exports: None, linked: 0 };
        let mut store = Store::new(&compiler.engine, env);
        store.limiter(|e| &mut e.limiter);
        let s = &mut store;
        let x = compiler.linker.0.instantiate(&mut *s, &vm.module)?;
        let f = Functions {
            alloc: func(&x, s, "alloc")?,
            boot: func(&x, s, "boot")?,
            spawn: func(&x, s, "spawn")?,
            run: func(&x, s, "run")?,
            input: func(&x, s, "input")?,
            resize: func(&x, s, "resize")?,
            kill: func(&x, s, "kill")?,
            chunk_ready: func(&x, s, "chunk_ready")?,
            chunk_place: func(&x, s, "chunk_place")?,
            chunk_placed: func(&x, s, "chunk_placed")?,
            chunk_same: func(&x, s, "chunk_same")?,
            net_connected: func(&x, s, "net_connected")?,
            net_data: func(&x, s, "net_data")?,
            net_eof: func(&x, s, "net_eof")?,
            put_file: func(&x, s, "put_file")?,
            get_file: func(&x, s, "get_file")?,
            out_ptr: func(&x, s, "out_ptr")?,
            set_memory: func(&x, s, "set_memory")?,
            stat: func(&x, s, "stat")?,
            trim: func(&x, s, "trim")?,
            jit_enable: func(&x, s, "jit_enable")?,
            jit_ready: func(&x, s, "jit_ready")?,
            jit_suspend: func(&x, s, "jit_suspend")?,
            jit_record: func(&x, s, "jit_record")?,
            jit_export: func(&x, s, "jit_export")?,
            cpus: func(&x, s, "cpus")?,
        };
        let export = |s: &mut Store<Env>, name: &str| x.get_export(s, name).ok_or_else(|| wasmtime::Error::msg(format!("no export {name}")));
        let missing = |what: &str| wasmtime::Error::msg(format!("no {what}"));
        let memory = export(s, "memory")?.into_memory().ok_or_else(|| missing("memory"))?;
        let table = export(s, "__indirect_function_table")?.into_table().ok_or_else(|| missing("table"))?;
        let slow = export(s, "jit_slow")?;
        if cpu > 0 {
            // The guest has a list of the upper ends of the stacks.
            let at = vm.stacks.load(Ordering::Relaxed) as usize + (cpu - 1) * 4;
            let mut top = [0; 4];
            memory.read(&*s, at, &mut top)?;
            let stack = export(s, "__stack_pointer")?.into_global().ok_or_else(|| missing("stack"))?;
            stack.set(&mut *s, Val::I32(i32::from_le_bytes(top)))?;
        }
        store.data_mut().exports = Some(Exports { memory, table, slow });
        Ok(Cpu { store, memory, f })
    }

    /// Another CPU for a VM that runs already. It must have the lock.
    pub fn join(vm: &Arc<Cpus>, cpu: usize) -> Result<Cpu> {
        let mut c = memory::join(vm.map.get().expect("the first CPU is complete"), || Self::new(vm, cpu))?;
        let base = vm.code.lock().unwrap().base;
        c.link_ready(base)?;
        catch_up(&mut c.store)?;
        Ok(c)
    }

    /// Link what was compiled in advance, at `base` of the table. Returns its
    /// size.
    fn link_ready(&mut self, base: u32) -> Result<u32> {
        let env = self.store.data();
        let ready = env.vm.ready.clone();
        let e = env.exports.clone().expect("instance is complete");
        let mut at = base;
        for (module, regions) in ready.iter().flat_map(|r| &r.parts) {
            let start = Global::new(&mut self.store, GlobalType::new(ValType::I32, Mutability::Const), Val::I32(at as i32))?;
            at += regions;
            let missing = (at as u64).saturating_sub(e.table.size(&self.store));
            e.table.grow(&mut self.store, missing, Ref::Func(None))?;
            link(&mut self.store, &e, module, Some(start))?;
        }
        Ok(e.table.size(&self.store) as u32)
    }

    /// Copy data into the VM. The next call frees it there.
    fn pass(&mut self, data: &[u8]) -> Result<(u32, u32)> {
        let n = u32::try_from(data.len()).map_err(|_| Error::Vm("too much data".into()))?;
        let p = self.f.alloc.call(&mut self.store, n)?;
        self.memory.write(&mut self.store, p as usize, data).map_err(|e| Error::Vm(e.to_string()))?;
        Ok((p, n))
    }

    /// Supply image chunks. Returns false if there was nothing to do.
    fn load_chunks(&mut self) -> Result<bool> {
        let vm = self.store.data().vm.clone();
        let chunks = std::mem::take(&mut vm.state().chunks);
        for id in &chunks {
            if self.share_chunk(&vm, *id)? {
                continue;
            }
            let d = vm.platform.image.chunk(*id).map_err(|e| Error::Image(format!("chunk {id}: {e}")))?;
            let (p, n) = self.pass(&d)?;
            self.f.chunk_ready.call(&mut self.store, (*id, p, n))?;
        }
        Ok(!chunks.is_empty())
    }

    /// Map a chunk that all VMs share. False if this one needs a copy.
    fn share_chunk(&mut self, vm: &Cpus, id: u32) -> Result<bool> {
        let image = &vm.platform.image;
        let Some(file) = image.shared(id) else { return Ok(false) };
        let at = self.f.chunk_place.call(&mut self.store, id)?;
        if at == 0 {
            return Ok(false);
        }
        let len = image.chunk * PAGE;
        let map = vm.map.get().expect("the first CPU is complete");
        let ok = map.show(at as usize, file, id as u64 * len as u64, len)?;
        self.f.chunk_placed.call(&mut self.store, (id, ok as u32))?;
        if ok {
            let (at, n) = (at / PAGE as u32, image.chunk as u32);
            let shown = &mut vm.state().shown;
            // It was used before.
            shown.retain(|a, _| !(at..at + n).contains(a));
            shown.insert(at, id * n);
        }
        Ok(ok)
    }

    /// Run one slice after others may have had the lock.
    pub fn resume(&mut self) -> Result<Step> {
        catch_up(&mut self.store)?;
        self.step()
    }

    /// Run one slice.
    fn step(&mut self) -> Result<Step> {
        self.load_chunks()?;
        let (vm, cpu) = (self.store.data().vm.clone(), self.store.data().cpu);
        let others = vm.others(cpu) as u32;
        let what = cpu as u32 | others << 8 | late(&self.store) << 9;
        let r = self.f.run.call(&mut self.store, (SLICE, u32::MAX, what))?;
        if self.load_chunks()? || r == -1.0 {
            return Ok(Step::Again);
        }
        Ok(if r < 0.0 { Step::Wait } else { Step::Until(Instant::now() + Duration::from_secs_f64(r.min(1e12) / 1e3)) })
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        if !self.shared.holds(0) {
            self.shared.lock(0);
        }
        self.shared.stop();
        self.shared.unlock();
    }
}

impl Vm {
    /// Boot an empty Ubuntu.
    pub fn boot(platform: Platform, memory: u32, cpus: usize, sink: Box<dyn Fn(Event) + Send>, attach: net::Attach) -> Result<Vm> {
        let module = platform.compiler.base()?;
        let ready = platform.compiler.ready();
        let mut vm = Self::new(platform, &module, ready, 1000.0 - now_ms(), memory, cpus, sink, attach)?;
        let image = vm.shared.platform.image.clone();
        let (p, n) = vm.pass(image.index())?;
        if vm.cpu.f.boot.call(&mut vm.cpu.store, (p, n, memory))? != 0 {
            return Err(Error::Image("invalid index".into()));
        }
        vm.start_jit()?;
        vm.cpu.f.cpus.call(&mut vm.cpu.store, cpus as u32)?;
        Ok(vm)
    }

    /// Continue from a snapshot. For the guest, time has passed.
    pub fn restore(platform: Platform, snapshot: &Snapshot, memory: u32, cpus: usize, sink: Box<dyn Fn(Event) + Send>, attach: net::Attach) -> Result<Vm> {
        let t = &snapshot.template;
        let mut vm = Self::new(platform, &t.module, t.ready.clone(), snapshot.offset, memory, cpus, sink, attach)?;
        let missing = (snapshot.size as u64 / 65536).saturating_sub(vm.cpu.memory.size(&vm.cpu.store));
        if missing > 0 {
            vm.cpu.memory.grow(&mut vm.cpu.store, missing)?;
        }
        vm.show(&snapshot.shown)?;
        snapshot.pages.put(vm.cpu.memory.data_mut(&mut vm.cpu.store), Some(&snapshot.template))?;
        vm.shared.state().pids = snapshot.pids.iter().copied().collect();
        // The snapshot refers to compiled code of its own instance.
        vm.start_jit()?;
        vm.cpu.f.set_memory.call(&mut vm.cpu.store, memory)?;
        for id in &snapshot.sockets {
            vm.cpu.f.net_eof.call(&mut vm.cpu.store, *id)?;
        }
        vm.cpu.f.cpus.call(&mut vm.cpu.store, cpus as u32)?;
        Ok(vm)
    }

    #[allow(clippy::too_many_arguments)]
    fn new(platform: Platform, module: &Module, ready: Option<Arc<Ready>>, offset: f64, memory: u32, cpus: usize, sink: Box<dyn Fn(Event) + Send>, attach: net::Attach) -> Result<Vm> {
        let shared = Cpus::new(platform, module.clone(), ready, offset, memory as usize + OVERHEAD, sink, attach);
        let (cpu, map) = memory::create(|| Cpu::new(&shared, 0))?;
        // Without, all CPUs would have to copy the memory.
        shared.set_count(if map.has_image() { cpus } else { 1 });
        let _ = shared.map.set(map);
        Ok(Vm { cpu, shared, paused: Vec::new(), idle: None, recording: None })
    }

    /// Keep what is compiled from now on for `take_code`. A place is compiled
    /// after `threshold` jumps to it.
    pub fn record_code(&mut self, threshold: u32) -> Result<()> {
        self.shared.stop();
        catch_up(&mut self.cpu.store)?;
        self.recording = Some(threshold);
        self.shared.wait_for_code.store(true, Ordering::Relaxed);
        self.cpu.f.jit_suspend.call(&mut self.cpu.store, ())?;
        self.start_jit()?;
        Ok(self.cpu.f.jit_record.call(&mut self.cpu.store, ())?)
    }
    /// A module like that of scripts/precompile.mjs
    pub fn take_code(&mut self) -> Result<Vec<u8>> {
        let n = self.cpu.f.jit_export.call(&mut self.cpu.store, ())? as usize;
        let p = self.cpu.f.out_ptr.call(&mut self.cpu.store, ())? as usize;
        let all = self.cpu.memory.data(&self.cpu.store);
        Ok(all.get(p..p + n).ok_or_else(|| Error::Vm("bad pointer".into()))?.to_vec())
    }

    /// The others have to be away.
    fn start_jit(&mut self) -> Result<()> {
        let ready = self.shared.ready.clone();
        let threshold = self.recording.unwrap_or(self.shared.platform.jit);
        let table = self.cpu.store.data().exports.as_ref().expect("instance is complete").table;
        let size = table.size(&self.cpu.store) as u32;
        // What was compiled in advance stays linked for a VM that goes on.
        let (base, first) = {
            let mut code = self.shared.code.lock().unwrap();
            let first = code.base == 0;
            if first {
                code.base = size;
            }
            self.shared.forget_code(&mut code);
            (code.base, first)
        };
        self.cpu.store.data_mut().linked = 0;
        let size = if first { self.cpu.link_ready(base)? } else { size };
        let (tail, fma) = (1, self.shared.platform.compiler.fma as u32);
        let id = ready.as_ref().map_or(0, |r| r.id);
        let same = self.cpu.f.jit_enable.call(&mut self.cpu.store, (threshold, tail, fma, size, id, base))? != 0;
        if let Some(r) = ready.filter(|_| !same) {
            let (p, n) = self.pass(&r.list)?;
            if self.cpu.f.jit_ready.call(&mut self.cpu.store, (p, n, base, id))? == 0 {
                return Err(Error::Invalid("the code was made by another version".into()));
            }
        }
        self.shared.go_on();
        Ok(())
    }

    fn pass(&mut self, data: &[u8]) -> Result<(u32, u32)> {
        self.cpu.pass(data)
    }

    /// Before anything else is done with the VM: other CPUs have to wait.
    pub fn enter(&mut self) -> Result<()> {
        self.shared.lock(0);
        self.shared.check()?;
        self.shared.first(true);
        Ok(catch_up(&mut self.cpu.store)?)
    }
    pub fn leave(&mut self) {
        self.shared.unlock();
    }

    /// Run one slice.
    pub fn step(&mut self) -> Result<Step> {
        let r = self.cpu.step()?;
        for ack in self.paused.drain(..) {
            let _ = ack.send(());
        }
        if matches!(r, Step::Again) {
            return Ok(r);
        }
        self.shared.first(false);
        // Another one is still busy, and will tell when it is done.
        Ok(if self.shared.others(0) { Step::Others } else { r })
    }

    // --- programs ---

    pub fn spawn(&mut self, argv: &[String], options: &Spawn) -> Result<i32> {
        let mut env: Vec<(&str, &str)> = ENV.to_vec();
        for (k, v) in &options.env {
            env.retain(|e| e.0 != k);
            env.push((k, v));
        }
        let mut d = Vec::new();
        d.extend((argv.len() as u32).to_le_bytes());
        d.extend((env.len() as u32).to_le_bytes());
        let env = env.iter().map(|(k, v)| format!("{k}={v}"));
        for s in std::iter::once(options.cwd.clone()).chain(argv.iter().cloned()).chain(env) {
            d.extend((s.len() as u32).to_le_bytes());
            d.extend(s.as_bytes());
        }
        let (rows, cols) = options.tty.unwrap_or((0, 0));
        let (p, n) = self.pass(&d)?;
        let pid = self.cpu.f.spawn.call(&mut self.cpu.store, (p, n, rows as u32, cols as u32))?;
        if pid < 0 {
            return Err(Error::Errno(format!("cannot start {}", argv.first().map_or("", |a| a)), -pid));
        }
        self.shared.state().pids.insert(pid);
        Ok(pid)
    }
    pub fn runs(&self, pid: i32) -> bool {
        self.shared.state().pids.contains(&pid)
    }
    pub fn input(&mut self, pid: i32, data: &[u8], eof: bool) -> Result<()> {
        let (p, n) = self.pass(data)?;
        Ok(self.cpu.f.input.call(&mut self.cpu.store, (pid, p, n, eof as u32))?)
    }
    pub fn resize(&mut self, pid: i32, rows: u16, cols: u16) -> Result<()> {
        Ok(self.cpu.f.resize.call(&mut self.cpu.store, (pid, rows as u32, cols as u32))?)
    }
    pub fn kill(&mut self, pid: i32, signal: u32) -> Result<()> {
        Ok(self.cpu.f.kill.call(&mut self.cpu.store, (pid, signal))?)
    }

    // --- files ---

    pub fn write_file(&mut self, path: &str, data: &[u8], mode: u32) -> Result<()> {
        let (p, n) = self.pass(&[path.as_bytes(), data].concat())?;
        match self.cpu.f.put_file.call(&mut self.cpu.store, (p, n, path.len() as u32, mode))? {
            0 => Err(Error::Invalid(format!("cannot write {path}"))),
            _ => Ok(()),
        }
    }
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        loop {
            let (p, n) = self.pass(path.as_bytes())?;
            let n = self.cpu.f.get_file.call(&mut self.cpu.store, (p, n))?;
            if n >= 0 {
                let p = self.cpu.f.out_ptr.call(&mut self.cpu.store, ())? as usize;
                let all = self.cpu.memory.data(&self.cpu.store);
                return Ok(all.get(p..p + n as usize).ok_or_else(|| Error::Vm("bad pointer".into()))?.to_vec());
            }
            // EAGAIN: a part of the image is needed first.
            if n != -11 || !self.cpu.load_chunks()? {
                return Err(Error::Errno(format!("cannot read {path}"), -n));
            }
        }
    }

    // --- network ---

    pub fn net_connected(&mut self, id: u32, ok: bool) -> Result<()> {
        if self.shared.state().sockets.contains_key(&id) {
            self.cpu.f.net_connected.call(&mut self.cpu.store, (id, ok as u32))?;
        }
        Ok(())
    }
    /// `ack` is answered when the guest wants more.
    pub fn net_data(&mut self, id: u32, data: &[u8], ack: net::Ack) -> Result<()> {
        if self.shared.state().sockets.contains_key(&id) {
            let (p, n) = self.pass(data)?;
            if self.cpu.f.net_data.call(&mut self.cpu.store, (id, p, n))? > UNREAD {
                self.paused.push(ack);
                return Ok(());
            }
        }
        let _ = ack.send(());
        Ok(())
    }
    pub fn net_eof(&mut self, id: u32) -> Result<()> {
        if self.shared.state().sockets.contains_key(&id) {
            self.cpu.f.net_eof.call(&mut self.cpu.store, id)?;
        }
        Ok(())
    }
    pub fn sockets(&self) -> usize {
        self.shared.state().sockets.len()
    }

    // --- the whole machine ---

    pub fn set_memory(&mut self, bytes: u32) -> Result<()> {
        self.shared.bytes.store(bytes as usize + OVERHEAD, Ordering::Relaxed);
        Ok(self.cpu.f.set_memory.call(&mut self.cpu.store, bytes)?)
    }

    pub fn set_cpus(&mut self, n: usize) -> Result<()> {
        if self.shared.map.get().is_some_and(|m| m.has_image()) {
            self.shared.set_count(n);
            self.cpu.f.cpus.call(&mut self.cpu.store, n as u32)?;
        }
        Ok(())
    }

    /// Put memory in order for a copy of it.
    fn settle(&mut self, trim: u32) -> Result<()> {
        // They would not know that compiled code goes away.
        self.shared.stop();
        // Until they left, they may have made the memory larger.
        catch_up(&mut self.cpu.store)?;
        // A chunk in flight would never arrive in the copy.
        self.cpu.load_chunks()?;
        // Puts back the code that compiled code had replaced.
        self.cpu.f.jit_suspend.call(&mut self.cpu.store, ())?;
        Ok(self.cpu.f.trim.call(&mut self.cpu.store, trim)?)
    }

    /// Copy the state of the VM: what differs from its template. Running
    /// programs are part of it; connections are not and look closed later.
    pub fn snapshot(&mut self, template: &Arc<Template>) -> Result<Snapshot> {
        self.settle(0)?;
        let (shown, same) = self.shown()?;
        let state = self.shared.state();
        let snapshot = Snapshot {
            template: template.clone(),
            size: self.cpu.memory.data_size(&self.cpu.store),
            pages: Pages::take(self.cpu.memory.data(&self.cpu.store), template, &shown, &same),
            shown,
            offset: self.shared.offset,
            pids: state.pids.iter().copied().collect(),
            sockets: state.sockets.keys().copied().collect(),
        };
        drop(state);
        self.start_jit()?;
        Ok(snapshot)
    }

    /// The parts of the memory that show the image and are in use, and which
    /// of their pages that are.
    fn shown(&mut self) -> Result<(Vec<Shown>, Vec<u32>)> {
        let chunk = self.shared.platform.image.chunk as u32;
        let all: Vec<_> = self.shared.state().shown.iter().map(|(at, image)| (*at, *image)).collect();
        let (mut parts, mut same) = (Vec::new(), Vec::new());
        for (at, image) in all {
            let before = same.len();
            let pages = chunk - image % chunk;
            for i in (0..pages).step_by(64) {
                let mask = self.cpu.f.chunk_same.call(&mut self.cpu.store, (image + i, (at + i) * PAGE as u32))?;
                same.extend((0..64.min(pages - i)).filter(|n| mask >> n & 1 != 0).map(|n| at + i + n));
            }
            if let (Some(first), Some(last)) = (same.get(before), same.last()) {
                parts.push(Shown { at: *first, image: image + (first - at), count: last - first + 1 });
            }
        }
        Ok((parts, same))
    }

    fn show(&mut self, shown: &[Shown]) -> Result<()> {
        let image = self.shared.platform.image.clone();
        for s in shown {
            let id = s.image / image.chunk as u32;
            let (at, offset, len) = (s.at as usize * PAGE, s.image as usize * PAGE, s.count as usize * PAGE);
            if s.image as usize + s.count as usize > image.pages || (s.image + s.count.max(1) - 1) / image.chunk as u32 != id {
                return Err(Error::Vm("damaged snapshot".into()));
            }
            let map = self.shared.map.get().expect("the first CPU is complete").clone();
            if let Some(file) = image.shared(id) {
                if map.show(at, file, offset as u64, len)? {
                    self.shared.state().shown.insert(s.at, s.image);
                    continue;
                }
            }
            let d = image.chunk(id).map_err(|e| Error::Image(format!("chunk {id}: {e}")))?;
            let from = offset - id as usize * image.chunk * PAGE;
            let to = self.cpu.memory.data_mut(&mut self.cpu.store).get_mut(at..at + len).ok_or_else(|| Error::Vm("damaged snapshot".into()))?;
            // The last page of a file may be short.
            let d = &d[from.min(d.len())..(from + len).min(d.len())];
            to[..d.len()].copy_from_slice(d);
            to[d.len()..].fill(0);
        }
        Ok(())
    }

    pub fn template(mut self) -> Result<Template> {
        self.settle(1)?;
        let (vm, all) = (&self.shared, self.cpu.memory.data(&self.cpu.store));
        let pids = vm.state().pids.iter().copied().collect();
        Template::new(&vm.platform.compiler, vm.ready.clone(), all, vm.offset + now_ms(), pids)
    }

    /// Bytes of host memory that only this VM uses.
    pub fn resident(&self) -> usize {
        crate::snapshot::private_bytes(self.cpu.memory.data(&self.cpu.store)) + self.shared.code.lock().unwrap().bytes
    }

    pub fn stats(&mut self) -> Result<Stats> {
        let mut s = |n| self.cpu.f.stat.call(&mut self.cpu.store, n);
        let (syscalls, processes, memory) = (s(0)? as u64, s(2)? as u32, s(6)? as usize * 4096);
        let (regions, modules, oom_kills) = (s(4)? as u32, s(5)? as u32, s(7)? as u32);
        Ok(Stats { syscalls, processes, memory, regions, modules, oom_kills, sockets: self.sockets() })
    }
}

fn func<P: WasmParams, R: WasmResults>(x: &Instance, s: &mut Store<Env>, name: &str) -> wasmtime::Result<TypedFunc<P, R>> {
    x.get_typed_func(s, name)
}
