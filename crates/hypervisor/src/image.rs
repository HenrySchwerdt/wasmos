//! The Ubuntu image that the VMs start from, in chunks.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Reads gzip data by name: "index", or the number of a chunk.
pub type Load = Arc<dyn Fn(&str) -> std::io::Result<Vec<u8>> + Send + Sync>;

/// Read image files `NAME.gz` from a directory.
pub fn directory(path: impl Into<PathBuf>) -> Load {
    let path = path.into();
    Arc::new(move |name| std::fs::read(path.join(format!("{name}.gz"))))
}

pub const PAGE: usize = 4096;

/// The image, unpacked as it is needed. All VMs map the same pages.
pub struct Image {
    load: Load,
    index: Vec<u8>,
    /// Pages in a chunk
    pub chunk: usize,
    /// Pages in the whole image
    pub pages: usize,
    /// Without a name, so it goes away with this process.
    file: Option<File>,
    ready: Mutex<HashSet<u32>>,
    /// Chunks that are being unpacked
    busy: Mutex<HashMap<u32, Arc<Mutex<()>>>>,
}

fn unpack(load: &Load, name: &str) -> std::io::Result<Vec<u8>> {
    let mut d = Vec::new();
    flate2::read::MultiGzDecoder::new(&load(name)?[..]).read_to_end(&mut d)?;
    Ok(d)
}

impl Image {
    /// The unpacked chunks are kept in `directory`, or in memory.
    pub fn new(load: Load, directory: Option<&Path>) -> std::io::Result<Self> {
        let index = unpack(&load, "index").map_err(|e| std::io::Error::new(e.kind(), format!("index: {e}")))?;
        let number = |at: usize| index.get(at..at + 4).map(|d| u32::from_le_bytes(d.try_into().expect("4 bytes")) as usize);
        let (Some(chunk), Some(pages)) = (number(8), number(12)) else {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid index"));
        };
        // Without it, each VM gets a copy.
        let file = open(directory).and_then(|f| f.set_len((pages.next_multiple_of(chunk.max(1)) * PAGE) as u64).map(|()| f)).ok();
        Ok(Self { load, index, chunk, pages, file, ready: Mutex::default(), busy: Mutex::default() })
    }

    pub fn index(&self) -> &[u8] {
        &self.index
    }

    /// A file that has this chunk at its place
    pub fn shared(&self, id: u32) -> Option<&File> {
        let file = self.file.as_ref()?;
        if self.ready.lock().unwrap().contains(&id) {
            return Some(file);
        }
        let one = self.busy.lock().unwrap().entry(id).or_default().clone();
        let _one = one.lock().unwrap();
        if !self.ready.lock().unwrap().contains(&id) {
            write_at(file, &self.chunk(id).ok()?, id as u64 * (self.chunk * PAGE) as u64).ok()?;
            self.ready.lock().unwrap().insert(id);
        }
        self.busy.lock().unwrap().remove(&id);
        Some(file)
    }

    pub fn chunk(&self, id: u32) -> std::io::Result<Vec<u8>> {
        unpack(&self.load, &id.to_string())
    }
}

fn open(directory: Option<&Path>) -> std::io::Result<File> {
    #[cfg(target_os = "linux")]
    if directory.is_none() {
        return Ok(rustix::fs::memfd_create("image", rustix::fs::MemfdFlags::CLOEXEC)?.into());
    }
    let directory = directory.map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&directory)?;
    for i in 0.. {
        let path = directory.join(format!("image.{}.{i}", std::process::id()));
        match File::options().read(true).write(true).create_new(true).open(&path) {
            Ok(f) => {
                std::fs::remove_file(&path)?;
                return Ok(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn write_at(file: &File, data: &[u8], at: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, at)
}
