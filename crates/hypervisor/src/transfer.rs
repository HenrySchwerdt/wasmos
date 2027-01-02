//! VMs and templates as bytes, for other processes and machines.

use crate::hypervisor::Limits;
use crate::module::Compiler;
use crate::snapshot::{Pages, Shown, Snapshot, Template, PAGE};
use crate::{Error, Result};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TEMPLATE: &[u8; 8] = b"wasmosT2";
const VM: &[u8; 8] = b"wasmosV2";

/// Milliseconds that other machines agree on
fn wall() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1e3
}

fn damaged() -> Error {
    Error::Invalid("these bytes are damaged or not from `export`".into())
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (d, rest) = self.0.split_at_checked(n).ok_or_else(damaged)?;
        self.0 = rest;
        Ok(d)
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }
    fn f64(&mut self) -> Result<f64> {
        Some(f64::from_bits(self.u64()?)).filter(|v| v.is_finite()).ok_or_else(damaged)
    }
    fn list(&mut self) -> Result<Vec<u32>> {
        let n = self.u32()? as usize;
        let d = self.take(n.checked_mul(4).ok_or_else(damaged)?)?;
        Ok(d.chunks_exact(4).map(|d| u32::from_le_bytes(d.try_into().expect("4 bytes"))).collect())
    }
    /// Size of a memory
    fn size(&mut self) -> Result<usize> {
        let n = self.u64()?;
        (n <= 4 << 30 && n % 65536 == 0).then_some(n as usize).ok_or_else(damaged)
    }
    fn pages(&mut self) -> Result<Pages> {
        let numbers = self.list()?;
        let blocks = (0..self.u32()?)
            .map(|_| {
                let n = self.u32()? as usize;
                self.take(n)
            })
            .collect::<Result<Vec<_>>>()?;
        Pages::from_parts(numbers, blocks).ok_or_else(damaged)
    }
    /// Compare with what the other side had.
    fn same(&mut self, id: u64, what: &str) -> Result<()> {
        if self.u64()? != id {
            return Err(Error::Invalid(format!("this was exported with another {what}")));
        }
        Ok(())
    }
    fn end(&self) -> Result<()> {
        self.0.is_empty().then_some(()).ok_or_else(damaged)
    }
}

fn put_list(to: &mut Vec<u8>, list: &[u32]) {
    to.extend((list.len() as u32).to_le_bytes());
    list.iter().for_each(|n| to.extend(n.to_le_bytes()));
}
fn put_pages(to: &mut Vec<u8>, pages: &Pages) {
    let (numbers, blocks) = pages.parts();
    put_list(to, numbers);
    to.extend((blocks.len() as u32).to_le_bytes());
    for b in blocks {
        to.extend((b.len() as u32).to_le_bytes());
        to.extend_from_slice(b);
    }
}
fn to_u32(pids: &[i32]) -> Vec<u32> {
    pids.iter().map(|p| *p as u32).collect()
}
fn to_pids(list: Vec<u32>) -> Vec<i32> {
    list.into_iter().map(|p| p as i32).collect()
}

/// `engine` stands for the program and the image: memory refers to both.
pub fn write_template(t: &Template, engine: u64) -> Vec<u8> {
    let mut d = TEMPLATE.to_vec();
    d.extend(engine.to_le_bytes());
    d.extend(t.clock.to_bits().to_le_bytes());
    put_list(&mut d, &to_u32(&t.pids));
    d.extend((t.bytes().len() as u64).to_le_bytes());
    put_pages(&mut d, &Pages::all(t.bytes()));
    d.extend_from_slice(t.learned.as_ref().map_or(&[], |c| c));
    d
}

pub fn read_template(compiler: &Compiler, engine: u64, data: &[u8]) -> Result<Template> {
    let mut r = Reader(data);
    if r.take(8)? != TEMPLATE {
        return Err(damaged());
    }
    r.same(engine, "version or image")?;
    let (clock, pids, size) = (r.f64()?, to_pids(r.list()?), r.size()?);
    let pages = r.pages()?;
    let mut all = vec![0; size];
    pages.put(&mut all, None)?;
    let t = Template::new(compiler, compiler.ready(), &all, clock, pids)?;
    // The rest is code from `learn`.
    if r.0.is_empty() { Ok(t) } else { t.with_code(compiler, r.0.to_vec(), None) }
}

/// A VM that sleeps. `timer` is the time until one of its programs goes on.
pub struct Saved {
    pub snapshot: Snapshot,
    pub timer: Option<Duration>,
    pub limits: Limits,
}

pub fn write_vm(vm: &Saved, engine: u64, now: f64) -> Vec<u8> {
    let s = &vm.snapshot;
    let mut d = VM.to_vec();
    for v in [engine, s.template.id(), (s.offset + now).to_bits(), wall().to_bits()] {
        d.extend(v.to_le_bytes());
    }
    let timer = vm.timer.map_or(-1.0, |t| t.as_secs_f64() * 1e3);
    for v in [timer, vm.limits.cpus, vm.limits.weight] {
        d.extend(v.to_bits().to_le_bytes());
    }
    d.extend((vm.limits.memory as u64).to_le_bytes());
    put_list(&mut d, &to_u32(&s.pids));
    put_list(&mut d, &s.sockets);
    d.extend((s.size as u64).to_le_bytes());
    put_list(&mut d, &s.shown.iter().flat_map(|s| [s.at, s.image, s.count]).collect::<Vec<_>>());
    put_pages(&mut d, &s.pages);
    d
}

/// `find` looks for the template with an id. For the guest, the time passed
/// that it was away.
pub fn read_vm(data: &[u8], engine: u64, now: f64, find: impl FnOnce(u64) -> Option<Arc<Template>>) -> Result<Saved> {
    let mut r = Reader(data);
    if r.take(8)? != VM {
        return Err(damaged());
    }
    r.same(engine, "version or image")?;
    let template = find(r.u64()?).ok_or_else(|| Error::Invalid("the template of this VM is missing here; import it first".into()))?;
    let clock = r.f64()?;
    // Clocks of machines differ a bit, but time does not run backwards.
    let away = (wall() - r.f64()?).max(0.0);
    let timer = Some(r.f64()?).filter(|t| *t >= 0.0).map(|t| Duration::try_from_secs_f64((t - away).max(0.0) / 1e3)).transpose().map_err(|_| damaged())?;
    let (cpus, weight, memory) = (r.f64()?, r.f64()?, r.u64()? as usize);
    let (pids, sockets, size) = (to_pids(r.list()?), r.list()?, r.size()?);
    let shown: Vec<_> = r.list()?.chunks(3).map(|s| (s.len() == 3).then(|| Shown { at: s[0], image: s[1], count: s[2] })).collect::<Option<_>>().ok_or_else(damaged)?;
    if shown.iter().any(|s| s.at as u64 + s.count as u64 > (size / PAGE) as u64) {
        return Err(damaged());
    }
    let pages = r.pages()?;
    r.end()?;
    if pages.parts().0.iter().any(|n| *n as usize >= size / PAGE) {
        return Err(damaged());
    }
    let snapshot = Snapshot { template, size, shown, pages, offset: clock + away - now, pids, sockets };
    Ok(Saved { snapshot, timer, limits: Limits { memory, cpus, weight } })
}
