//! Templates, and what a VM changed since it was made from one.

use crate::module::{Compiler, Ready};
use crate::{Error, Result};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};
use wasmtime::{Linker, Memory, Module, Store};

/// Unit of comparison
pub const PAGE: usize = 4096;
/// Pages that are packed together
const BLOCK: usize = 256;
static ZERO: [u8; PAGE] = [0; PAGE];

/// A prepared machine that VMs start from.
pub struct Template {
    /// The program with the memory of the template as its initial memory.
    pub module: Module,
    /// An instance that never runs, for a look at that memory.
    pristine: Store<()>,
    memory: Memory,
    /// Clock of the guest when it was made.
    pub clock: f64,
    pub pids: Vec<i32>,
    id: OnceLock<u64>,
    /// Code that its VMs have from the start
    pub ready: Option<Arc<Ready>>,
    /// The part of it that `learn` added, to make it again elsewhere
    pub learned: Option<Arc<Vec<u8>>>,
}

impl Template {
    pub fn new(compiler: &Compiler, ready: Option<Arc<Ready>>, all: &[u8], clock: f64, pids: Vec<i32>) -> Result<Self> {
        Self::with(compiler, ready, compiler.with_memory(all)?, clock, pids)
    }

    /// The same machine, whose VMs have the code of a recording.
    pub fn with_code(&self, compiler: &Compiler, code: Vec<u8>, cache: Option<&Path>) -> Result<Self> {
        let ready = compiler.more_ready(&code, cache)?;
        let mut t = Self::with(compiler, Some(ready), self.module.clone(), self.clock, self.pids.clone())?;
        t.learned = Some(Arc::new(code));
        Ok(t)
    }

    fn with(compiler: &Compiler, ready: Option<Arc<Ready>>, module: Module, clock: f64, pids: Vec<i32>) -> Result<Self> {
        let mut pristine = Store::new(&compiler.engine, ());
        let mut linker = Linker::new(&compiler.engine);
        linker.define_unknown_imports_as_traps(&module)?;
        let x = linker.instantiate(&mut pristine, &module)?;
        let memory = x.get_memory(&mut pristine, "memory").ok_or_else(|| Error::Vm("no memory".into()))?;
        Ok(Self { module, pristine, memory, clock, pids, id: OnceLock::new(), ready, learned: None })
    }

    /// The whole memory
    pub fn bytes(&self) -> &[u8] {
        self.memory.data(&self.pristine)
    }

    /// Hash of the contents
    pub fn id(&self) -> u64 {
        *self.id.get_or_init(|| {
            let mut h = DefaultHasher::new();
            self.bytes().hash(&mut h);
            h.finish()
        })
    }

    /// Keep it in a file for other processes. `path` has no extension.
    pub fn save(&self, path: &Path) -> Result<()> {
        let io = |e: std::io::Error| Error::Vm(format!("cannot save {}: {e}", path.display()));
        let pids: Vec<_> = self.pids.iter().map(|p| p.to_string()).collect();
        let state = format!("{} {}", self.clock, pids.join(" "));
        std::fs::create_dir_all(path.parent().expect("it is in a directory")).map_err(io)?;
        // Files appear complete and never change. The small one comes last.
        let code = self.learned.iter().map(|c| ("wasm", c.to_vec()));
        for (ext, d) in code.chain([("cwasm", self.module.serialize()?), ("state", state.into_bytes())]) {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let new = path.with_extension(format!("{ext}.{}.{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
            std::fs::write(&new, d).and_then(|()| std::fs::rename(&new, path.with_extension(ext))).map_err(io)?;
        }
        Ok(())
    }
    /// # Safety
    /// See `Compiler::load`: only `save` may have written the files.
    pub unsafe fn load(compiler: &Compiler, path: &Path) -> Option<Self> {
        let state = std::fs::read_to_string(path.with_extension("state")).ok()?;
        let mut state = state.split_whitespace();
        let clock = state.next()?.parse().ok()?;
        let pids = state.map(|p| p.parse().ok()).collect::<Option<_>>()?;
        // Made by another version, or for another CPU: it has to be made again.
        let t = Self::with(compiler, compiler.ready(), compiler.load(&path.with_extension("cwasm")).ok()?, clock, pids).ok()?;
        match std::fs::read(path.with_extension("wasm")) {
            Ok(code) => t.with_code(compiler, code, path.parent()).ok(),
            Err(_) => Some(t),
        }
    }

    fn page(&self, n: usize) -> &[u8] {
        self.memory.data(&self.pristine).get(n * PAGE..(n + 1) * PAGE).unwrap_or(&ZERO)
    }

    /// The state of a new VM.
    pub fn start(self: &Arc<Self>, now: f64) -> Snapshot {
        Snapshot {
            template: self.clone(),
            size: self.memory.data_size(&self.pristine),
            shown: Vec::new(),
            pages: Pages::default(),
            offset: self.clock - now,
            pids: self.pids.clone(),
            sockets: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub template: Arc<Template>,
    pub size: usize,
    /// Parts that show the image
    pub shown: Vec<Shown>,
    pub pages: Pages,
    pub offset: f64,
    pub pids: Vec<i32>,
    pub sockets: Vec<u32>,
}

/// A part of the memory that shows a part of a chunk of the image, in pages.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub at: u32,
    pub image: u32,
    pub count: u32,
}

/// Changed pages, as difference to the template so that they pack well.
#[derive(Clone, Default)]
pub struct Pages(Arc<Packed>);
#[derive(Default)]
struct Packed {
    numbers: Vec<u32>,
    blocks: Vec<Box<[u8]>>,
}

fn xor(a: &mut [u8], b: &[u8]) {
    for (a, b) in a.iter_mut().zip(b) {
        *a ^= b;
    }
}

impl Pages {
    /// `same` are the pages that `shown` will show as they are, in order.
    pub fn take(all: &[u8], template: &Template, shown: &[Shown], same: &[u32]) -> Self {
        let mut ranges = Vec::new();
        let parts = shown.iter().map(|s| s.at as usize..(s.at + s.count) as usize);
        for mut r in written(all) {
            for p in parts.clone() {
                if p.start < r.end && p.end > r.start {
                    ranges.push(r.start..p.start.max(r.start));
                    r.start = p.end.min(r.end);
                }
            }
            ranges.push(r);
        }
        let mut pages: Vec<(usize, bool)> = ranges.into_iter().flatten().map(|n| (n, false)).collect();
        // The rest there has to be put back in any case.
        pages.extend(parts.flatten().filter(|n| same.binary_search(&(*n as u32)).is_err()).map(|n| (n, true)));
        Self::pack(all, pages, |n| template.page(n))
    }
    /// Everything that is not zero
    pub fn all(all: &[u8]) -> Self {
        Self::pack(all, (0..all.len() / PAGE).map(|n| (n, false)), |_| &ZERO)
    }

    pub fn parts(&self) -> (&[u32], &[Box<[u8]>]) {
        (&self.0.numbers, &self.0.blocks)
    }
    pub fn from_parts(numbers: Vec<u32>, blocks: Vec<&[u8]>) -> Option<Self> {
        let whole = blocks.len() == numbers.len().div_ceil(BLOCK);
        whole.then(|| Self(Arc::new(Packed { numbers, blocks: blocks.into_iter().map(Into::into).collect() })))
    }

    /// Pages with `true` are also kept if they did not change.
    fn pack<'a>(all: &'a [u8], pages: impl IntoIterator<Item = (usize, bool)>, base: impl Fn(usize) -> &'a [u8]) -> Self {
        let mut r = Packed::default();
        let mut raw = Vec::with_capacity(BLOCK * PAGE);
        let mut pack = |raw: &mut Vec<u8>| {
            r.blocks.push(lz4_flex::block::compress(raw).into());
            raw.clear();
        };
        for (n, always) in pages {
            let (page, base) = (&all[n * PAGE..(n + 1) * PAGE], base(n));
            if page == base && !always {
                continue;
            }
            r.numbers.push(n as u32);
            let at = raw.len();
            raw.extend_from_slice(page);
            xor(&mut raw[at..], base);
            if raw.len() == BLOCK * PAGE {
                pack(&mut raw);
            }
        }
        if !raw.is_empty() {
            pack(&mut raw);
        }
        r.numbers.shrink_to_fit();
        Self(Arc::new(r))
    }

    /// `all` is the memory of a new instance of the template, which may show
    /// something else where pages follow.
    pub fn put(&self, all: &mut [u8], template: Option<&Template>) -> Result<()> {
        let mut raw = vec![0; BLOCK * PAGE];
        for (numbers, block) in self.0.numbers.chunks(BLOCK).zip(&self.0.blocks) {
            lz4_flex::block::decompress_into(block, &mut raw).map_err(|e| Error::Vm(format!("damaged snapshot: {e}")))?;
            for (n, d) in numbers.iter().zip(raw.chunks(PAGE)) {
                let at = *n as usize * PAGE;
                let page = all.get_mut(at..at + PAGE).ok_or_else(|| Error::Vm("damaged snapshot".into()))?;
                page.copy_from_slice(d);
                if let Some(t) = template {
                    xor(page, t.page(*n as usize));
                }
            }
        }
        Ok(())
    }

    pub fn bytes(&self) -> usize {
        self.0.numbers.len() * 4 + self.0.blocks.iter().map(|b| b.len()).sum::<usize>()
    }
    pub fn count(&self) -> usize {
        self.0.numbers.len()
    }
}

/// Ranges of pages that may differ from the initial memory of the instance,
/// from the page tables of this process. The rest still shows the image of the
/// template, or was never used.
fn written(all: &[u8]) -> Vec<std::ops::Range<usize>> {
    page_table(all).unwrap_or_else(|| vec![0..all.len() / PAGE])
}

#[cfg(target_os = "linux")]
fn page_table(all: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    use std::os::unix::fs::FileExt;
    // See Documentation/admin-guide/mm/pagemap.rst. A private page that was
    // written to is anonymous, also if the file was mapped there before.
    const PRESENT: u64 = 1 << 63;
    const SWAPPED: u64 = 1 << 62;
    const FILE: u64 = 1 << 61;
    let host = rustix::param::page_size();
    let (start, count) = (all.as_ptr() as usize, all.len() / host);
    if !start.is_multiple_of(host) || !host.is_multiple_of(PAGE) || !all.len().is_multiple_of(host) {
        return None;
    }
    let mut entries = vec![0; count * 8];
    std::fs::File::open("/proc/self/pagemap").ok()?.read_exact_at(&mut entries, (start / host * 8) as u64).ok()?;
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let k = host / PAGE;
    for (i, e) in entries.chunks(8).enumerate() {
        let e = u64::from_le_bytes(e.try_into().unwrap());
        if e & (PRESENT | SWAPPED) == 0 || e & FILE != 0 {
            continue;
        }
        match ranges.last_mut() {
            Some(r) if r.end == i * k => r.end += k,
            _ => ranges.push(i * k..(i + 1) * k),
        }
    }
    Some(ranges)
}
#[cfg(not(target_os = "linux"))]
fn page_table(_: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    None
}

pub fn private_bytes(all: &[u8]) -> usize {
    written(all).iter().map(|r| r.len() * PAGE).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (module (memory (export "memory") 1) (data (i32.const 0) "x"))
    const WASM: [u8; 34] = [
        0, 97, 115, 109, 1, 0, 0, 0, 5, 3, 1, 0, 1, 7, 10, 1, 6, b'm', b'e', b'm', b'o', b'r', b'y', 2, 0, 11, 7, 1, 0, 0x41, 0, 11, 1, b'x',
    ];

    #[test]
    fn page_tables_tell_all_changes() {
        let compiler = Compiler::new(WASM.to_vec(), None, None).unwrap();
        let mut image = vec![0; 64 * 65536];
        for n in (3..900).filter(|n| n % 7 != 0) {
            image[n * PAGE + n] = n as u8 | 1;
        }
        let t = Arc::new(Template::new(&compiler, None, &image, 0.0, Vec::new()).unwrap());
        assert!(t.memory.data(&t.pristine) == image);
        let instance = |grow| {
            let mut s = Store::new(&compiler.engine, ());
            let x = wasmtime::Instance::new(&mut s, &t.module, &[]).unwrap();
            let m = x.get_memory(&mut s, "memory").unwrap();
            m.grow(&mut s, grow).unwrap();
            (s, m)
        };
        let (mut s, m) = instance(8);
        let all = m.data_mut(&mut s);
        for n in (0..all.len() / PAGE).step_by(5) {
            all[n * PAGE + 99] = 7;
        }
        // Written to, but the same as before
        all[16 * PAGE] = 0;
        all[22 * PAGE..32 * PAGE].fill(0);
        // Before others read pages, which would show up as well
        let written = page_table(all);
        let differ: Vec<u32> = (0..all.len() / PAGE).filter(|n| all[n * PAGE..][..PAGE] != *t.page(*n)).map(|n| n as u32).collect();
        #[cfg(target_os = "linux")]
        assert!(written.as_ref().is_some_and(|w| w.iter().map(|r| r.len()).sum::<usize>() < 400), "{written:?}");
        let pages = Pages::take(all, &t, &[], &[]);
        assert_eq!(pages.0.numbers, differ);
        let (mut s2, m2) = instance(8);
        pages.put(m2.data_mut(&mut s2), Some(&t)).unwrap();
        assert!(m2.data(&s2) == m.data(&s));
        // No instance changed the template.
        assert!(t.memory.data(&t.pristine) == image);
    }
}

