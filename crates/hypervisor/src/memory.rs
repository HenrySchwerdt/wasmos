//! Memory of VMs. wasmtime could make it itself, but several instances, one
//! for each CPU, have to use the same.

use std::cell::Cell;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::fs::File;
use std::sync::{Arc, OnceLock};

use rustix::mm::{mmap, mmap_anonymous, mprotect, munmap, MapFlags, MprotectFlags, ProtFlags};
use wasmtime::{LinearMemory, MemoryCreator, MemoryImage, MemoryRequest, Result};

pub struct Map {
    start: *mut u8,
    /// Address space, with the guard at the end
    whole: usize,
    size: AtomicUsize,
    /// Its first contents are an image that was mapped, not data that an
    /// instance copies there.
    image: AtomicBool,
    /// Parts that show a file
    files: AtomicUsize,
}
/// The same in this process. The system has a limit, which other things need
/// as well.
static FILES: AtomicUsize = AtomicUsize::new(0);
fn most_files() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        let limit = std::fs::read_to_string("/proc/sys/vm/max_map_count").ok().and_then(|s| s.trim().parse::<usize>().ok());
        // Each makes up to three of one.
        limit.unwrap_or(65530) / 6
    })
}
// SAFETY: only an address. Who uses the memory has to follow the rules of
// crates/core/src/smp.rs.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    fn new(size: usize, whole: usize) -> Result<Self> {
        // SAFETY: a new mapping
        let start = unsafe { mmap_anonymous(null_mut(), whole, ProtFlags::empty(), MapFlags::PRIVATE | MapFlags::NORESERVE)? };
        let map = Self { start: start.cast(), whole, size: AtomicUsize::new(0), image: AtomicBool::new(false), files: AtomicUsize::new(0) };
        map.grow(size)?;
        Ok(map)
    }
    pub fn size(&self) -> usize {
        self.size.load(Ordering::Acquire)
    }
    pub fn has_image(&self) -> bool {
        self.image.load(Ordering::Acquire)
    }
    /// Show a part of a file at `at`; what is written there stays here. False
    /// if that is not possible, and then the contents are undefined.
    pub fn show(&self, at: usize, file: &File, offset: u64, len: usize) -> Result<bool> {
        let host = rustix::param::page_size();
        let fits = at.checked_add(len).is_some_and(|end| end <= self.size());
        if !fits || at % host != 0 || len % host != 0 || offset % host as u64 != 0 || FILES.load(Ordering::Relaxed) >= most_files() {
            return Ok(false);
        }
        let (prot, flags) = (ProtFlags::READ | ProtFlags::WRITE, MapFlags::PRIVATE | MapFlags::FIXED | MapFlags::NORESERVE);
        // SAFETY: the guest gave this part of its memory away for it.
        unsafe {
            let place = self.start.add(at).cast();
            if mmap(place, len, prot, flags, file, offset).is_err() {
                // There may be a hole now.
                mmap_anonymous(place, len, prot, flags)?;
                return Ok(false);
            }
        }
        FILES.fetch_add(1, Ordering::Relaxed);
        self.files.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Only one thread at a time may do this.
    fn grow(&self, size: usize) -> Result<()> {
        let old = self.size();
        if size > old {
            // SAFETY: a part of the mapping that nobody uses yet. wasmtime
            // never asks for more than it reserved.
            unsafe { mprotect(self.start.add(old).cast(), size - old, MprotectFlags::READ | MprotectFlags::WRITE)? };
            self.size.store(size, Ordering::Release);
        }
        Ok(())
    }
}
impl Drop for Map {
    fn drop(&mut self) {
        FILES.fetch_sub(*self.files.get_mut(), Ordering::Relaxed);
        // SAFETY: the last one who knew it is gone.
        let _ = unsafe { munmap(self.start.cast(), self.whole) };
    }
}

/// Memory as one instance sees it. It learns with `grow` how large it is.
struct View {
    map: Arc<Map>,
    size: usize,
    capacity: usize,
    first: bool,
}
// SAFETY: the mapping never moves and is as large as was asked for.
unsafe impl LinearMemory for View {
    fn byte_size(&self) -> usize {
        self.size
    }
    fn byte_capacity(&self) -> usize {
        self.capacity
    }
    fn grow_to(&mut self, size: usize) -> Result<()> {
        self.map.grow(size)?;
        self.size = size;
        Ok(())
    }
    fn as_ptr(&self) -> *mut u8 {
        self.map.start
    }
    fn init_from_image(&mut self, image: &MemoryImage) -> Result<bool> {
        if self.first {
            // SAFETY: the memory is new, and the image is within its size.
            unsafe { image.map_at(self.map.start)? };
            self.map.image.store(true, Ordering::Release);
        }
        // Otherwise the contents are in use already.
        Ok(true)
    }
}

thread_local! {
    /// What the next instance on this thread gets
    static NEXT: Cell<Option<Arc<Map>>> = const { Cell::new(None) };
    /// What the last one got
    static LAST: Cell<Option<Arc<Map>>> = const { Cell::new(None) };
}

pub struct Creator;
// SAFETY: see `View`
unsafe impl MemoryCreator for Creator {
    fn new_memory(&self, r: &MemoryRequest<'_>) -> Result<Box<dyn LinearMemory>> {
        let capacity = r.reserved_size_in_bytes().max(r.minimum());
        let (map, first) = match NEXT.take() {
            Some(map) => (map, false),
            None => (Arc::new(Map::new(r.minimum(), capacity + r.guard_size_in_bytes())?), true),
        };
        LAST.set(Some(map.clone()));
        Ok(Box::new(View { size: map.size(), map, capacity, first }))
    }
}

/// Run `f`, which makes an instance with a new memory.
pub fn create<T>(f: impl FnOnce() -> Result<T>) -> Result<(T, Arc<Map>)> {
    let r = f();
    let map = LAST.take();
    Ok((r?, map.expect("the module has a memory")))
}

/// Run `f`, which makes another instance of the same module for that memory.
pub fn join<T>(map: &Arc<Map>, f: impl FnOnce() -> Result<T>) -> Result<T> {
    // Its data would be copied over what is there.
    assert!(map.has_image());
    NEXT.set(Some(map.clone()));
    let r = f();
    NEXT.set(None);
    LAST.set(None);
    r
}
