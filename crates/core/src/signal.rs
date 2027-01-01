//! Signal delivery.

use crate::abi::*;
use crate::exec::SIGRETURN;
use crate::interp::VLENB;
use crate::kernel::{Kernel, Res, State, Stop, Task};

#[derive(Default, Clone, Copy)]
pub struct Action {
    /// 0 default, 1 ignore
    pub handler: u64,
    pub flags: u64,
    pub mask: u64,
}

const SA_SIGINFO_SIZE: u64 = 128;
const UC: u64 = SA_SIGINFO_SIZE;
const REGS: u64 = UC + 176;
const FPREGS: u64 = REGS + 256;
/// Vector state follows the official frame.
const VSTATE: u64 = FPREGS + 528;
pub const FRAME: u64 = VSTATE + 40 + 32 * VLENB as u64;

const SA_RESTART: u64 = 0x1000_0000;
const SA_ONSTACK: u64 = 0x0800_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

/// Calls that always end with EINTR when a handler ran.
fn never_restarts(nr: u64) -> bool {
    // ppoll, pselect6, epoll_pwait, nanosleep, clock_nanosleep, futex,
    // rt_sigsuspend, rt_sigtimedwait, pause-like calls
    matches!(nr, 73 | 72 | 22 | 101 | 115 | 98 | 133 | 137)
}

impl Kernel {
    /// Signal caused by the task itself; cannot be blocked or ignored.
    pub fn fault_signal(&mut self, t: &mut Task, sig: u32, addr: u64) {
        let bit = 1u64 << (sig - 1);
        let p = self.proc(t);
        if t.mask & bit != 0 || p.actions[sig as usize].handler == 1 {
            p.actions[sig as usize] = Action::default();
            t.mask &= !bit;
        }
        // si_addr shares its place with pid (low half) and status.
        p.info.insert(sig, (addr as i32, 1, (addr >> 32) as i32));
        t.pending |= bit;
    }

    /// Deliver what is pending. `blocked` says the task was in a blocked
    /// system call. Returns true if something was delivered.
    pub fn deliver_signals(&mut self, t: &mut Task, mut blocked: bool) -> bool {
        let mut any = false;
        loop {
            let Some(p) = self.procs.get_mut(&t.pid) else { return any };
            let set = (t.pending | p.pending) & !t.mask;
            if set == 0 {
                break;
            }
            let sig = set.trailing_zeros() + 1;
            let bit = 1u64 << (sig - 1);
            if t.pending & bit != 0 { t.pending &= !bit } else { p.pending &= !bit }
            let a = p.actions[sig as usize];
            let info = p.info.get(&sig).copied().unwrap_or((0, 0, 0));
            if sig == SIGKILL {
                self.kill_proc(t, SIGKILL as i32);
                return true;
            }
            if a.handler == 0 {
                match sig {
                    SIGCHLD | SIGURG | SIGWINCH | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => continue,
                    _ => {
                        if self.trace {
                            eprintln!("[{}] killed by signal {sig}, pc {:x}", t.tid, t.cpu.pc);
                        }
                        self.kill_proc(t, sig as i32);
                        return true;
                    }
                }
            }
            if a.handler == 1 {
                continue;
            }
            any = true;
            if a.flags & SA_RESETHAND != 0 {
                p.actions[sig as usize] = Action::default();
            }
            if blocked {
                blocked = false;
                if a.flags & SA_RESTART == 0 || never_restarts(t.cpu.x[17]) {
                    t.cpu.x[10] = -(EINTR as i64) as u64;
                    t.cpu.pc += 4;
                }
                t.deadline = None;
                t.futex = None;
                t.woken = false;
            }
            if self.push_frame(t, sig, &a, info).is_err() {
                self.kill_proc(t, SIGSEGV as i32);
                return true;
            }
        }
        if !blocked {
            if let Some(m) = t.saved_mask.take() {
                t.mask = m;
            }
        }
        any
    }

    fn push_frame(&mut self, t: &mut Task, sig: u32, a: &Action, info: (i32, i32, i32)) -> Res<()> {
        let (ss, sfl, ssz) = t.altstack;
        let sp = t.cpu.x[2];
        let on_alt = sfl & 2 == 0 && sp > ss && sp <= ss + ssz;
        let top = if a.flags & SA_ONSTACK != 0 && sfl & 2 == 0 && !on_alt { ss + ssz } else { sp };
        let f = (top - FRAME) & !15;
        let mut b = vec![0u8; FRAME as usize];
        let mut w = |o: u64, v: &[u8]| b[o as usize..o as usize + v.len()].copy_from_slice(v);
        w(0, &sig.to_le_bytes());
        w(8, &info.1.to_le_bytes());
        w(16, &info.0.to_le_bytes());
        if matches!(sig, SIGSEGV | SIGBUS | SIGILL | SIGTRAP | SIGFPE) {
            w(20, &info.2.to_le_bytes());
        } else {
            w(24, &info.2.to_le_bytes());
        }
        w(UC + 16, &ss.to_le_bytes());
        w(UC + 24, &(if on_alt { 1u32 } else { sfl }).to_le_bytes());
        w(UC + 32, &ssz.to_le_bytes());
        let old = t.saved_mask.take().unwrap_or(t.mask);
        w(UC + 40, &old.to_le_bytes());
        w(REGS, &t.cpu.pc.to_le_bytes());
        for i in 1..32 {
            w(REGS + i * 8, &t.cpu.x[i as usize].to_le_bytes());
        }
        for i in 0..32 {
            w(FPREGS + i * 8, &t.cpu.f[i as usize].to_le_bytes());
        }
        w(FPREGS + 256, &t.cpu.fcsr.to_le_bytes());
        for (i, v) in [t.cpu.vl, t.cpu.vtype, t.cpu.vstart, t.cpu.vcsr as u64].iter().enumerate() {
            w(VSTATE + i as u64 * 8, &v.to_le_bytes());
        }
        w(VSTATE + 40, &t.cpu.v);
        t.mm.get().write(f, &b)?;
        t.mask |= a.mask;
        if a.flags & SA_NODEFER == 0 {
            t.mask |= 1 << (sig - 1);
        }
        t.cpu.x[1] = SIGRETURN;
        t.cpu.x[2] = f;
        t.cpu.x[10] = sig as u64;
        t.cpu.x[11] = f;
        t.cpu.x[12] = f + UC;
        t.cpu.pc = a.handler;
        Ok(())
    }

    pub fn sigreturn(&mut self, t: &mut Task) -> Res<i64> {
        let f = t.cpu.x[2];
        let Ok(b) = t.mm.get().bytes(f, FRAME as usize) else {
            self.kill_proc(t, SIGSEGV as i32);
            return Err(Stop::Jump);
        };
        let r = |o: u64| u64::from_le_bytes(b[o as usize..o as usize + 8].try_into().unwrap());
        t.mask = r(UC + 40) & !(1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1));
        t.cpu.pc = r(REGS);
        for i in 1..32 {
            t.cpu.x[i as usize] = r(REGS + i * 8);
        }
        for i in 0..32 {
            t.cpu.f[i as usize] = r(FPREGS + i * 8);
        }
        t.cpu.fcsr = r(FPREGS + 256) as u32 & 255;
        t.cpu.vl = r(VSTATE);
        t.cpu.vtype = r(VSTATE + 8);
        t.cpu.vstart = r(VSTATE + 16);
        t.cpu.vcsr = r(VSTATE + 24) as u32;
        t.cpu.v.copy_from_slice(&b[VSTATE as usize + 40..]);
        t.cpu.resv.2 = 0;
        t.state = State::Ready;
        Err(Stop::Jump)
    }
}
