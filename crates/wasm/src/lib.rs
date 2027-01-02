//! WebAssembly interface. The JavaScript side is host/vm.mjs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use wasmos_core::fs::image;
use wasmos_core::kernel::{Kernel, Status};
use wasmos_core::Host;

#[link(wasm_import_module = "host")]
extern "C" {
    fn real_ms() -> f64;
    fn mono_ms() -> f64;
    fn random(ptr: *mut u8, len: usize);
    fn output(id: i32, stream: u32, ptr: *const u8, len: usize);
    fn exited(id: i32, code: i32);
    fn chunk(id: u32);
    fn net_connect(id: u32, ptr: *const u8, len: usize, port: u32);
    fn net_send(id: u32, ptr: *const u8, len: usize);
    fn net_close(id: u32, close: u32);
    fn jit(ptr: *const u8, len: usize, table: u32) -> u32;
    /// The number of this CPU, + 256 if it has to leave, + 512 as in `run`.
    fn lock() -> u32;
    fn unlock();
    fn wake(cpus: u32, stacks: *const u32);
}

/// Clears large blocks when they are freed: a page of zeros needs no space in a
/// snapshot.
struct Alloc;
const LARGE: usize = 4096;
// SAFETY: all of it is up to `System`.
unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if l.size() >= LARGE {
            p.write_bytes(0, l.size());
        }
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        if l.size() < LARGE {
            return System.realloc(p, l, size);
        }
        let new = System.alloc(Layout::from_size_align_unchecked(size, l.align()));
        if !new.is_null() {
            new.copy_from_nonoverlapping(p, l.size().min(size));
            self.dealloc(p, l);
        }
        new
    }
}
#[global_allocator]
static ALLOC: Alloc = Alloc;

struct Js;
impl Host for Js {
    fn real_ns(&mut self) -> u64 {
        unsafe { (real_ms() * 1e6) as u64 }
    }
    fn mono_ns(&mut self) -> u64 {
        unsafe { (mono_ms() * 1e6) as u64 }
    }
    fn random(&mut self, buf: &mut [u8]) {
        unsafe { random(buf.as_mut_ptr(), buf.len()) }
    }
    fn output(&mut self, id: i32, stream: u32, d: &[u8]) {
        unsafe { output(id, stream, d.as_ptr(), d.len()) }
    }
    fn exited(&mut self, id: i32, code: i32) {
        unsafe { exited(id, code) }
    }
    fn chunk(&mut self, id: u32) {
        unsafe { chunk(id) }
    }
    fn net_connect(&mut self, id: u32, host: &str, port: u16) {
        unsafe { net_connect(id, host.as_ptr(), host.len(), port as u32) }
    }
    fn net_send(&mut self, id: u32, d: &[u8]) {
        unsafe { net_send(id, d.as_ptr(), d.len()) }
    }
    fn net_close(&mut self, id: u32, close: bool) {
        unsafe { net_close(id, close as u32) }
    }
    fn lock(&mut self) -> u32 {
        unsafe { lock() }
    }
    fn unlock(&mut self) {
        unsafe { unlock() }
    }
    fn wake(&mut self, cpus: usize) {
        unsafe { wake(cpus as u32, stacks()) }
    }
}

thread_local! {
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

static mut KERNEL: Option<Box<Kernel>> = None;

fn kernel() -> *mut Kernel {
    // SAFETY: the host lets only one CPU call at a time; `run` is the exception.
    unsafe { (*core::ptr::addr_of_mut!(KERNEL)).as_deref_mut().expect("boot first") }
}
fn with<T>(f: impl FnOnce(&mut Kernel) -> T) -> T {
    // SAFETY: see `kernel`
    f(unsafe { &mut *kernel() })
}
/// A buffer that the host allocated with `alloc`; freed after the call.
fn take(ptr: *mut u8, len: usize) -> Vec<u8> {
    unsafe { Vec::from_raw_parts(ptr, len, len) }
}

#[no_mangle]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len);
    let p = v.as_mut_ptr();
    // Capacity may be larger than asked for zero-length buffers only.
    std::mem::forget(v);
    p
}

/// Load up to so many image chunks before they are needed.
#[no_mangle]
pub extern "C" fn read_ahead(chunks: u32) {
    wasmos_core::fs::image().ahead = chunks;
}

#[no_mangle]
pub extern "C" fn boot(ptr: *mut u8, len: usize, memory_limit: u32) -> i32 {
    let d = take(ptr, len);
    match Kernel::new(Box::new(Js), &d) {
        Some(k) => {
            set_memory(memory_limit);
            // SAFETY: nothing uses it yet.
            unsafe { KERNEL = Some(Box::new(k)) };
            0
        }
        None => -1,
    }
}

/// Arguments: counts of args and env, then cwd, args, env as length + bytes.
#[no_mangle]
pub extern "C" fn spawn(ptr: *mut u8, len: usize, rows: u32, cols: u32) -> i32 {
    let d = take(ptr, len);
    let mut at = 0;
    let mut u32_ = || {
        let v = u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        v
    };
    let (argc, envc) = (u32_(), u32_());
    let mut s = Vec::new();
    for _ in 0..1 + argc + envc {
        let n = u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        s.push(d[at + 4..at + 4 + n].to_vec());
        at += 4 + n;
    }
    let tty = (rows > 0).then_some((rows as u16, cols as u16));
    with(|k| k.spawn(&s[1..1 + argc], &s[1 + argc..], &s[0], tty)).unwrap_or_else(|e| -e)
}

/// Run a slice. -1: call again, -2: no process left, -3: waiting for an event,
/// otherwise waiting for an event or this many milliseconds.
/// With several CPUs, each has an instance with the same memory and its own
/// stack. They call it at the same time, holding a lock that `unlock` and
/// `lock` give back and take.
/// `cpu` is the number of this one, + 256 if others have something to do, + 512
/// for each module of compiled code that is not linked yet.
#[no_mangle]
pub extern "C" fn run(ms: f64, turns: u32, cpu: u32) -> f64 {
    match unsafe { Kernel::run_on(kernel(), cpu as usize & 255, cpu >> 8 & 1 != 0, cpu >> 9, (ms * 1e6) as u64, turns) } {
        Status::Running => -1.0,
        Status::Empty => -2.0,
        Status::Idle(None) => -3.0,
        Status::Idle(Some(t)) => (t as f64 / 1e6 - unsafe { mono_ms() }).max(0.0),
    }
}

const STACK: usize = 512 << 10;
static mut STACKS: Vec<Box<[u128]>> = Vec::new();

static mut TOPS: [u32; wasmos_core::smp::MAX] = [0; wasmos_core::smp::MAX];

/// Upper ends of the stacks for all CPUs but the first.
unsafe fn stacks() -> *const u32 {
    let stacks = &mut *core::ptr::addr_of_mut!(STACKS);
    while stacks.len() + 1 < wasmos_core::smp::smp().count {
        let s: Box<[u128]> = vec![0; STACK / 16].into();
        TOPS[stacks.len()] = s.as_ptr_range().end as usize as u32;
        stacks.push(s);
    }
    core::ptr::addr_of!(TOPS).cast()
}

/// How many CPUs there are.
#[no_mangle]
pub extern "C" fn cpus(n: u32) {
    with(|k| k.set_cpus(n as usize));
}

#[no_mangle]
pub extern "C" fn input(id: i32, ptr: *mut u8, len: usize, eof: u32) {
    let d = take(ptr, len);
    with(|k| k.console_input(id, &d, eof != 0))
}
#[no_mangle]
pub extern "C" fn resize(id: i32, rows: u32, cols: u32) {
    with(|k| k.console_resize(id, rows as u16, cols as u16))
}
/// Signal a whole session that `spawn` started.
#[no_mangle]
pub extern "C" fn kill(id: i32, sig: u32) {
    with(|k| {
        let pids: Vec<i32> = k.procs.iter().filter(|(_, p)| p.sid == id).map(|(i, _)| *i).collect();
        for p in pids {
            k.signal_proc(p, sig, (0, 0, 0));
        }
    })
}

#[no_mangle]
pub extern "C" fn chunk_ready(id: u32, ptr: *mut u8, len: usize) {
    let d = take(ptr, len);
    image().supply(id, &d)
}
/// Where the host may put a chunk itself, so that several VMs share it: an
/// address, or 0 if it has to use `chunk_ready`. Then call `chunk_placed`.
#[no_mangle]
pub extern "C" fn chunk_place(id: u32) -> u32 {
    use wasmos_core::frames::pool;
    image().place(id).map_or(0, |f| {
        unsafe { PLACE = f };
        pool().ptr(f) as u32
    })
}
static mut PLACE: u32 = 0;
#[no_mangle]
pub extern "C" fn chunk_placed(id: u32, ok: u32) {
    image().placed(id, unsafe { PLACE }, ok != 0)
}
/// Which of the 64 pages of the image from `page` on are still at `at`, where
/// `chunk_place` had them, and in use: a bit for each.
#[no_mangle]
pub extern "C" fn chunk_same(page: u32, at: *const u8) -> u64 {
    image().same(page, at)
}
#[no_mangle]
pub extern "C" fn net_connected(id: u32, ok: u32) {
    with(|k| k.net_connected(id, ok != 0))
}
/// Returns how many bytes the guest has not read yet.
#[no_mangle]
pub extern "C" fn net_data(id: u32, ptr: *mut u8, len: usize) -> usize {
    let d = take(ptr, len);
    with(|k| k.net_data(id, &d))
}
#[no_mangle]
pub extern "C" fn net_eof(id: u32) {
    with(|k| k.net_eof(id))
}

/// Write a file: path and contents follow each other in the buffer.
#[no_mangle]
pub extern "C" fn put_file(ptr: *mut u8, len: usize, path_len: usize, mode: u32) -> i32 {
    let d = take(ptr, len);
    with(|k| k.put_file(&d[..path_len], &d[path_len..], mode)) as i32
}
/// Read a file. Returns its size (data at `out_ptr`), or -errno; -11 means
/// that a chunk of the image was requested and the call must be repeated.
#[no_mangle]
pub extern "C" fn get_file(ptr: *mut u8, len: usize) -> i32 {
    let p = take(ptr, len);
    with(|k| match k.get_file(&p) {
        Ok(v) => OUT.with(|o| {
            *o.borrow_mut() = v;
            o.borrow().len() as i32
        }),
        Err(e) => -e,
    })
}
#[no_mangle]
pub extern "C" fn out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

/// Memory that the guest may use, in bytes.
#[no_mangle]
pub extern "C" fn set_memory(bytes: u32) {
    wasmos_core::frames::pool().limit = (bytes as usize / 4096).max(1024);
}

/// 0: system calls, 1: frames in use, 2: processes, 3: image chunks loaded,
/// 4: compiled regions, 5: compiled modules, 6: memory in use in units of
/// 4 KiB, 7: processes killed for lack of memory
#[no_mangle]
pub extern "C" fn stat(what: u32) -> f64 {
    with(|k| match what {
        0 => k.syscalls as f64,
        1 => wasmos_core::frames::pool().used() as f64,
        6 => (wasmos_core::frames::pool().used() + wasmos_core::frames::pool().extra) as f64,
        7 => k.oom_kills as f64,
        2 => k.procs.len() as f64,
        4 => wasmos_core::jit::jit().regions as f64,
        5 => wasmos_core::jit::jit().modules as f64,
        _ => image().loaded as f64,
    })
}
/// Before a snapshot: clear free memory. For a template the caches stay and
/// are marked as part of it (1), or only image pages that were
/// used (2), which keeps it
/// small; else they are freed, except a template's.
#[no_mangle]
pub extern "C" fn trim(template: u32) {
    with(|k| {
        if template != 0 {
            if template == 2 {
                image().evict_untouched();
            }
            image().pin();
            wasmos_core::prelink::pin();
            if template == 2 {
                k.reclaim(true);
            }
            wasmos_core::frames::pool().pin_code();
        } else {
            k.reclaim(true);
        }
        wasmos_core::frames::pool().scrub();
        // SAFETY: the other CPUs are away.
        for s in unsafe { &mut *core::ptr::addr_of_mut!(STACKS) } {
            // Looking at pages that were never used costs no memory.
            for page in s.chunks_mut(256).filter(|p| p.iter().any(|v| *v != 0)) {
                page.fill(0);
            }
        }
    })
}

// --- display -------------------------------------------------------------------

/// Plug in a display of this size, with keyboard and pointer, or give it
/// another size. The guest may keep the old one.
#[no_mangle]
pub extern "C" fn display(width: u32, height: u32) {
    with(|k| k.plug_display(width, height))
}
/// What is new on the display; returns the address of a `drm::Update`. Call it
/// until its first field is 0. What it points to is valid until the next call.
/// `all`: begin with the whole picture.
#[no_mangle]
pub extern "C" fn display_update(all: u32) -> *const wasmos_core::drm::Update {
    static NONE: wasmos_core::drm::Update = wasmos_core::drm::Update { kind: 0, x: 0, y: 0, width: 0, height: 0, data: 0 };
    let Some(c) = wasmos_core::drm::card() else { return &NONE };
    if all != 0 {
        c.refresh();
    }
    c.update()
}
/// An event of device 0, the keyboard, or 1, the pointer, with the numbers of
/// Linux. Type 0 ends a group of events.
#[no_mangle]
pub extern "C" fn device_event(device: u32, kind: u32, code: u32, value: i32) {
    wasmos_core::input::event(device, kind, code, value)
}

// --- compiler ------------------------------------------------------------------

/// Compile hot code from now on. `table` is the current size of the function
/// table. Also call this after a snapshot was restored; `threshold` 0 turns
/// the compiler off.
/// The host function `jit` returns 1 when it has linked a module. With 2 it does
/// that later: until then `run` and `lock` learn how many are missing.
#[no_mangle]
pub extern "C" fn jit_enable(threshold: u32, tail_calls: u32, fma: u32, table: u32, ready: u32, base: u32) -> u32 {
    use wasmos_core::jit::{Install, Installed};
    let install: Install = |code, table| match unsafe { jit(code.as_ptr(), code.len(), table) } {
        0 => Installed::Failed,
        1 => Installed::Now,
        _ => Installed::Later,
    };
    wasmos_core::jit::jit().enable((threshold > 0).then_some(install), tail_calls != 0, fma != 0, threshold as u16, table, ready, base) as u32
}
/// Before a snapshot: `jit_enable` with the same `ready` and `base` then
/// returns 1, and `jit_ready` is not needed again.
#[no_mangle]
pub extern "C" fn jit_suspend() {
    wasmos_core::jit::jit().suspend()
}
/// Use code that was compiled in advance: the contents of the section "regions"
/// of its module, whose functions are in the table from `base` on. Call it
/// after `jit_enable`. Returns 0 if it does not fit.
#[no_mangle]
pub extern "C" fn jit_ready(ptr: *mut u8, len: usize, base: u32, id: u32) -> u32 {
    let d = take(ptr, len);
    wasmos_core::jit::jit().ready(&d, base, id) as u32
}
/// Record what is compiled from now on.
#[no_mangle]
pub extern "C" fn jit_record() {
    wasmos_core::jit::jit().record = true;
}
/// Everything recorded as one module. Returns its size; the data is at `out_ptr`.
#[no_mangle]
pub extern "C" fn jit_export() -> usize {
    OUT.with(|o| {
        *o.borrow_mut() = wasmos_core::jit::jit().export();
        o.borrow().len()
    })
}

/// # Safety
/// Only for compiled code.
#[no_mangle]
pub unsafe extern "C" fn jit_slow(cpu: *mut wasmos_core::interp::Cpu, mm: *mut wasmos_core::mm::Mm, w: u32, op: u32) -> u32 {
    wasmos_core::jit::rt_slow(cpu, mm, w, op)
}
