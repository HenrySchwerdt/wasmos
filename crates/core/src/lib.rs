//! wasmos: a Linux userland VM that runs unmodified Ubuntu (riscv64) binaries.
//!
//! The CPU is interpreted and the Linux kernel is re-implemented at the
//! system-call level, so there is nothing to boot and a VM is just memory.

pub mod abi;
pub mod devices;
pub mod drm;
pub mod exec;
pub mod file;
pub mod fp;
pub mod frames;
pub mod fs;
pub mod input;
pub mod insn;
pub mod interp;
pub mod jit;
pub mod kernel;
pub mod lock;
pub mod mm;
pub mod net;
pub mod prelink;
pub mod procfs;
pub mod signal;
pub mod smp;
pub mod syscall;
pub mod vector;

/// What the VM needs from the outside world. Everything that can take time is
/// a request; the answer comes back later through a method of `Kernel`.
pub trait Host {
    fn real_ns(&mut self) -> u64;
    fn mono_ns(&mut self) -> u64;
    fn random(&mut self, buf: &mut [u8]);
    /// Output of the console `id` (the pid `spawn` returned); stream 1 or 2.
    fn output(&mut self, id: i32, stream: u32, data: &[u8]);
    /// A process started with `spawn` ended.
    fn exited(&mut self, id: i32, code: i32);
    /// Load a chunk of the base image, answer with `fs::image().supply`.
    fn chunk(&mut self, id: u32);
    fn net_connect(&mut self, id: u32, host: &str, port: u16);
    fn net_send(&mut self, id: u32, data: &[u8]);
    /// No more data will be sent (`close` false) or the socket is gone.
    fn net_close(&mut self, id: u32, close: bool);

    // For several CPUs, see `smp`.
    /// Returns the number of this CPU, + 256 if it should end its slice.
    fn lock(&mut self) -> u32 {
        0
    }
    fn unlock(&mut self) {}
    /// So many more programs could run now.
    fn wake(&mut self, _cpus: usize) {}
}
