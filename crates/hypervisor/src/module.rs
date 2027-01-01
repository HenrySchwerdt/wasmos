//! The engine, compiled modules, and the module of a template.

use crate::cache::Cache;
use crate::snapshot::PAGE;
use crate::vm::{linker, LinkerPre};
use crate::{Error, Result};
use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use wasmtime::{CacheStore, Config, Engine, Instance, Module, OptLevel, Store};

/// Bytes of compiled functions that are kept for other VMs and templates
const KEEP: usize = 128 << 20;

/// Templates have the same functions, and VMs often make the same guest code.
struct Functions(Cache<[u8], Arc<Vec<u8>>>);
impl CacheStore for Functions {
    fn get(&self, key: &[u8]) -> Option<Cow<'_, [u8]>> {
        self.0.get(key).map(|v| Cow::Owned(v.to_vec()))
    }
    fn insert(&self, key: &[u8], value: Vec<u8>) -> bool {
        let n = key.len() + value.len();
        self.0.insert(key.into(), Arc::new(value), n);
        true
    }
}
impl std::fmt::Debug for Functions {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Functions")
    }
}

/// `f(a, b, c)` is `f64x2.relaxed_madd` of its arguments.
#[rustfmt::skip]
const MADD: [u8; 53] = [0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 1, 96, 3, 124, 124, 124, 1, 124, 3, 2, 1, 0, 7, 5, 1, 1, 102, 0, 0,
    10, 22, 1, 20, 0, 32, 0, 253, 20, 32, 1, 253, 20, 32, 2, 253, 20, 253, 135, 2, 253, 33, 0, 11];

pub struct Compiler {
    pub engine: Engine,
    pub linker: LinkerPre,
    /// relaxed_madd rounds once.
    pub fma: bool,
    wasm: Vec<u8>,
    base: OnceLock<Module>,
    guest: Cache<[u8], Module>,
}

impl Compiler {
    pub fn new(wasm: Vec<u8>) -> Result<Self> {
        let mut c = Config::new();
        c.cranelift_opt_level(OptLevel::Speed)
            // A memory image is as large as the machine that it holds.
            .memory_guaranteed_dense_image_size(u64::MAX)
            // Enough for any size, so that it never moves.
            .memory_reservation(4 << 30)
            .memory_may_move(false)
            .max_wasm_stack(1 << 20)
            // Each batch of guest code would have to be registered.
            .native_unwind_info(false)
            .wasm_backtrace_max_frames(None)
            .generate_address_map(false)
            .enable_incremental_compilation(Arc::new(Functions(Cache::new(KEEP))))?;
        let engine = Engine::new(&c)?;
        let linker = linker(&engine)?;
        let fma = Self::has_fma(&engine).unwrap_or(false);
        Ok(Self { engine, linker, fma, wasm, base: OnceLock::new(), guest: Cache::new(KEEP) })
    }

    fn has_fma(engine: &Engine) -> wasmtime::Result<bool> {
        let mut s = Store::new(engine, ());
        let x = Instance::new(&mut s, &Module::new(engine, MADD)?, &[])?;
        let f = x.get_typed_func::<(f64, f64, f64), f64>(&mut s, "f")?;
        let e = (-30f64).exp2();
        Ok(f.call(&mut s, (1.0 + e, 1.0 + e, -1.0 - 2.0 * e))? == e * e)
    }

    pub fn base(&self) -> Result<Module> {
        if let Some(m) = self.base.get() {
            return Ok(m.clone());
        }
        let m = Module::new(&self.engine, &self.wasm)?;
        Ok(self.base.get_or_init(|| m).clone())
    }

    /// The same program with `memory` as its initial memory. New instances map
    /// that copy-on-write, so they only pay for what they change.
    pub fn with_memory(&self, memory: &[u8]) -> Result<Module> {
        Ok(Module::new(&self.engine, replace_memory(&self.wasm, memory)?)?)
    }

    /// Code that the JIT made. VMs from the same template often make the same.
    pub fn guest(&self, code: &[u8]) -> wasmtime::Result<Module> {
        if let Some(m) = self.guest.get(code) {
            return Ok(m);
        }
        let m = Module::new(&self.engine, code)?;
        self.guest.insert(code.into(), m.clone(), code.len() + m.text().len());
        Ok(m)
    }

    /// A module that was written with `Module::serialize`.
    ///
    /// # Safety
    /// The file must be from there and never change: its machine code runs as
    /// part of this program.
    pub unsafe fn load(&self, path: &Path) -> wasmtime::Result<Module> {
        Module::deserialize_file(&self.engine, path)
    }

    /// Changes with the program, and with `more`.
    pub fn hash(&self, more: &[&[u8]]) -> u64 {
        let mut h = DefaultHasher::new();
        self.wasm.hash(&mut h);
        more.hash(&mut h);
        h.finish()
    }
}

fn read_leb(d: &[u8], at: &mut usize) -> Option<u32> {
    let mut v = 0u32;
    for shift in (0..35).step_by(7) {
        let b = *d.get(*at)?;
        *at += 1;
        v |= ((b & 127) as u32) << shift;
        if b < 128 {
            return Some(v);
        }
    }
    None
}
fn leb(out: &mut Vec<u8>, mut v: u32) {
    while v >= 128 {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8);
}
fn sleb(out: &mut Vec<u8>, mut v: i32) {
    while !(-64..64).contains(&v) {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8 & 127);
}
fn section(out: &mut Vec<u8>, id: u8, content: &[u8]) {
    out.push(id);
    leb(out, content.len() as u32);
    out.extend_from_slice(content);
}

/// Rewrite the memory and data sections of a module.
fn replace_memory(wasm: &[u8], memory: &[u8]) -> Result<Vec<u8>> {
    let bad = || Error::Vm("unexpected WebAssembly module".into());
    let mut out = Vec::with_capacity(wasm.len() + memory.len() + 1024);
    out.extend_from_slice(wasm.get(..8).ok_or_else(bad)?);
    let mut at = 8;
    let mut replaced = 0;
    while at < wasm.len() {
        let start = at;
        let id = wasm[at];
        at += 1;
        let n = read_leb(wasm, &mut at).ok_or_else(bad)? as usize;
        let end = at + n;
        if end > wasm.len() {
            return Err(bad());
        }
        match id {
            // One memory without a maximum.
            5 if wasm[at..].starts_with(&[1, 0]) => {
                replaced += 1;
                let mut s = vec![1, 0];
                leb(&mut s, (memory.len() / 65536) as u32);
                section(&mut out, 5, &s);
            }
            // A data count only comes with passive segments, which would be lost.
            5 | 12 => return Err(bad()),
            11 => {
                replaced += 1;
                section(&mut out, 11, &data_section(memory));
            }
            // Names and such
            0 => {}
            _ => out.extend_from_slice(&wasm[start..end]),
        }
        at = end;
    }
    if replaced != 2 {
        return Err(bad());
    }
    Ok(out)
}

/// One segment for each run of pages that are not zero.
fn data_section(memory: &[u8]) -> Vec<u8> {
    let used: Vec<bool> = memory.chunks(PAGE).map(|p| p.iter().any(|b| *b != 0)).collect();
    let mut segments = Vec::new();
    let mut count = 0;
    let mut i = 0;
    while i < used.len() {
        if !used[i] {
            i += 1;
            continue;
        }
        let first = i;
        while i < used.len() && used[i] {
            i += 1;
        }
        count += 1;
        segments.extend([0, 0x41]);
        sleb(&mut segments, (first * PAGE) as u32 as i32);
        segments.push(0x0b);
        leb(&mut segments, ((i - first) * PAGE) as u32);
        segments.extend_from_slice(&memory[first * PAGE..i * PAGE]);
    }
    let mut s = Vec::new();
    leb(&mut s, count);
    s.extend(segments);
    s
}
