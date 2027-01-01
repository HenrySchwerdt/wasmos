//! The compressed Ubuntu image: an index and numbered chunks.

use crate::cache::Cache;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

const KEEP: usize = 64 << 20;

/// Returns gzip data of an image file: "index" or a chunk number. Blocks a
/// thread that runs VMs, so a slow source should keep its own copies.
pub type Load = Arc<dyn Fn(&str) -> std::io::Result<Vec<u8>> + Send + Sync>;

/// Read image files `NAME.gz` from a directory.
pub fn directory(path: impl Into<PathBuf>) -> Load {
    let path = path.into();
    Arc::new(move |name| std::fs::read(path.join(format!("{name}.gz"))))
}

/// Unpacked image files, shared by all VMs.
pub struct Image {
    load: Load,
    files: Cache<str, Arc<Vec<u8>>>,
}

impl Image {
    pub fn new(load: Load) -> Self {
        Self { load, files: Cache::new(KEEP) }
    }

    pub fn get(&self, name: &str) -> std::io::Result<Arc<Vec<u8>>> {
        if let Some(d) = self.files.get(name) {
            return Ok(d);
        }
        let mut d = Vec::new();
        flate2::read::MultiGzDecoder::new(&(self.load)(name)?[..]).read_to_end(&mut d)?;
        let d = Arc::new(d);
        self.files.insert(name.into(), d.clone(), d.len());
        Ok(d)
    }
}
