//! Native front end: builds images and runs a VM without WebAssembly.

use flate2::read::{GzDecoder, GzEncoder};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wasmos_core::fs::{image, MAGIC};
use wasmos_core::kernel::{Kernel, Status};
use wasmos_core::Host;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;
const CHUNK_PAGES: usize = 64;

/// Turn a root file system tarball into an index and compressed chunks.
fn mkimage(tarball: &str, out: &Path) -> Fallible<()> {
    let mut ar = tar::Archive::new(GzDecoder::new(std::fs::File::open(tarball)?));
    std::fs::create_dir_all(out)?;
    let (mut entries, mut data) = (Vec::new(), Vec::<u8>::new());
    let mut n = 0u32;
    for e in ar.entries()? {
        let mut e = e?;
        let h = e.header().clone();
        let path = e.path_bytes().into_owned();
        let path = path.strip_prefix(b"./").unwrap_or(&path).to_vec();
        use tar::EntryType as T;
        let kind: u32 = match h.entry_type() {
            T::Directory => 0o040000,
            T::Symlink => 0o120000,
            T::Regular | T::Continuous | T::Link => 0o100000,
            _ => continue,
        };
        let hard = h.entry_type() == T::Link;
        let target = if kind == 0o120000 || hard { e.link_name_bytes().map(|l| l.into_owned()).unwrap_or_default() } else { Vec::new() };
        let target = if hard { target.strip_prefix(b"./").unwrap_or(&target).to_vec() } else { target };
        let size = if kind == 0o100000 && !hard { h.size()? } else { 0 };
        let first = (data.len() / 4096) as u32;
        if size > 0 {
            e.read_to_end(&mut data)?;
            data.resize(data.len().next_multiple_of(4096), 0);
        }
        for v in [h.mode()? & 0o7777 | kind, h.uid()? as u32, h.gid()? as u32, first] {
            entries.extend(v.to_le_bytes());
        }
        entries.extend(h.mtime()?.to_le_bytes());
        entries.extend(size.to_le_bytes());
        for s in [&path, &target] {
            entries.extend((s.len() as u32).to_le_bytes());
            entries.extend(s);
        }
        n += 1;
    }
    let mut index = MAGIC.to_vec();
    for v in [CHUNK_PAGES as u32, (data.len() / 4096) as u32, n] {
        index.extend(v.to_le_bytes());
    }
    index.extend(entries);
    let gz = |d: &[u8], name: String| -> Fallible<usize> {
        let mut z = Vec::new();
        GzEncoder::new(d, flate2::Compression::best()).read_to_end(&mut z)?;
        std::fs::write(out.join(name), &z)?;
        Ok(z.len())
    };
    let mut total = gz(&index, "index.gz".into())?;
    let chunks = data.chunks(CHUNK_PAGES * 4096);
    let count = chunks.len();
    for (i, c) in chunks.enumerate() {
        total += gz(c, format!("{i}.gz"))?;
    }
    println!("{n} entries, {} MB in {count} chunks, {} MB compressed", data.len() >> 20, total >> 20);
    Ok(())
}

struct Native {
    dir: PathBuf,
    exit: HashMap<i32, i32>,
}
static START: OnceLock<Instant> = OnceLock::new();
static mut EXIT: Option<i32> = None;

impl Host for Native {
    fn real_ns(&mut self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
    }
    fn mono_ns(&mut self) -> u64 {
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1_000_000_000
    }
    fn random(&mut self, buf: &mut [u8]) {
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).expect("random numbers");
    }
    fn output(&mut self, _: i32, stream: u32, data: &[u8]) {
        let _ = if stream == 2 { std::io::stderr().write_all(data) } else { std::io::stdout().write_all(data).and_then(|_| std::io::stdout().flush()) };
    }
    fn exited(&mut self, id: i32, code: i32) {
        self.exit.insert(id, code);
        unsafe { EXIT = Some(code) };
    }
    fn chunk(&mut self, id: u32) {
        let d = gunzip(&self.dir.join(format!("{id}.gz"))).expect("image chunk");
        image().supply(id, &d);
    }
    // The native front end has no network; use the JavaScript host for that.
    fn net_connect(&mut self, _: u32, _: &str, _: u16) {}
    fn net_send(&mut self, _: u32, _: &[u8]) {}
    fn net_close(&mut self, _: u32, _: bool) {}
}

fn gunzip(p: &Path) -> Fallible<Vec<u8>> {
    let mut v = Vec::new();
    GzDecoder::new(std::fs::File::open(p)?).read_to_end(&mut v)?;
    Ok(v)
}

fn run(dir: &Path, argv: &[String]) -> Fallible<i32> {
    let t0 = Instant::now();
    let index = gunzip(&dir.join("index.gz"))?;
    let host = Native { dir: dir.into(), exit: HashMap::new() };
    let mut k = Kernel::new(Box::new(host), &index).ok_or("bad image index")?;
    k.trace = std::env::var_os("WASMOS_TRACE").is_some();
    // Extra files: WASMOS_PUT=/guest/path=host/path[,...]
    for p in std::env::var("WASMOS_PUT").unwrap_or_default().split(',').filter(|p| !p.is_empty()) {
        let (g, h) = p.split_once('=').ok_or("WASMOS_PUT needs guest=host")?;
        k.put_file(g.as_bytes(), &std::fs::read(h)?, 0o755);
    }
    // A display of this size, which nobody looks at: WASMOS_DISPLAY=1280x720
    if let Ok(size) = std::env::var("WASMOS_DISPLAY") {
        let (w, h) = size.split_once('x').ok_or("WASMOS_DISPLAY needs WIDTHxHEIGHT")?;
        k.plug_display(w.parse()?, h.parse()?);
    }
    let boot = t0.elapsed();
    let argv: Vec<Vec<u8>> = argv.iter().map(|s| s.as_bytes().to_vec()).collect();
    let env: Vec<Vec<u8>> = ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "HOME=/root", "LANG=C.UTF-8", "TERM=xterm"].iter().map(|s| s.as_bytes().to_vec()).collect();
    let id = k.spawn(&argv, &env, b"/", None).map_err(|e| format!("cannot start: errno {e}"))?;
    let mut input = Vec::new();
    if std::env::var_os("WASMOS_STDIN").is_some() {
        std::io::stdin().read_to_end(&mut input)?;
    }
    k.console_input(id, &input, true);
    loop {
        match k.run(50_000_000, u32::MAX) {
            Status::Empty => break,
            Status::Running => {}
            Status::Idle(None) => {
                eprintln!("deadlock: every process waits");
                return Ok(125);
            }
            Status::Idle(Some(d)) => {
                let now = START.get().unwrap().elapsed().as_nanos() as u64 + 1_000_000_000;
                std::thread::sleep(Duration::from_nanos(d.saturating_sub(now)));
            }
        }
    }
    if std::env::var_os("WASMOS_STATS").is_some() {
        eprintln!("boot {boot:?}, total {:?}, {} system calls, {} chunks, {} KB of memory", t0.elapsed(), k.syscalls, image().loaded, wasmos_core::frames::pool().total() * 4);
    }
    Ok(unsafe { EXIT }.unwrap_or(0))
}

fn main() -> Fallible<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(|s| s.as_str()) {
        Some("mkimage") if a.len() == 3 => mkimage(&a[1], Path::new(&a[2])),
        Some("run") if a.len() >= 3 => std::process::exit(run(Path::new(&a[1]), &a[2..])?),
        _ => {
            eprintln!("usage: wasmos mkimage ROOTFS.tar.gz DIR\n       wasmos run DIR PROGRAM [ARG...]");
            std::process::exit(2);
        }
    }
}
