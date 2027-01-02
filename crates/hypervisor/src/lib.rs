//! Runs many wasmos VMs on a few threads, without JavaScript.
//!
//! A VM only takes memory and CPU time while something happens in it. When all
//! its programs wait, it is put to sleep: what differs from its template is
//! packed and the WebAssembly instance goes away. The next call, or a timer of a
//! program, wakes it up again. Programs do not notice, except that time has
//! passed. The JavaScript counterpart is host/hypervisor.mjs.

mod cache;
mod core;
mod cpus;
mod hypervisor;
mod image;
mod memory;
mod module;
mod net;
mod scheduler;
mod snapshot;
mod transfer;
mod vm;

pub use hypervisor::{Create, HostInfo, Hypervisor, Info, Limits, Options, Output, Program, Spawn, State, Vm};
pub use image::{directory, Load};
pub use net::{tcp, Connect, Connecting, Stream};

#[derive(Clone, Debug)]
pub enum Error {
    /// A call that makes no sense, such as a name that is taken
    Invalid(String),
    /// What failed in the guest, and its errno
    Errno(String, i32),
    /// The image cannot be loaded.
    Image(String),
    /// The emulator stopped; the VM cannot go on.
    Trap(String),
    Vm(String),
    /// The VM was removed.
    Gone,
}
pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Invalid(s) | Self::Vm(s) => f.write_str(s),
            Self::Errno(s, e) => write!(f, "{s}: errno {e}"),
            Self::Image(s) => write!(f, "image {s}"),
            Self::Trap(s) => write!(f, "the VM crashed: {s}"),
            Self::Gone => f.write_str("the VM was removed"),
        }
    }
}
impl std::error::Error for Error {}
impl From<wasmtime::Error> for Error {
    fn from(e: wasmtime::Error) -> Self {
        Self::Trap(format!("{e:#}"))
    }
}

/// Counters of a VM
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub syscalls: u64,
    pub processes: u32,
    pub sockets: usize,
    /// Bytes that the guest uses
    pub memory: usize,
    /// Compiled pieces of guest code, and modules that they are in
    pub regions: u32,
    pub modules: u32,
    pub oom_kills: u32,
}
