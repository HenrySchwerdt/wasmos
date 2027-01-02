//! Program loading.

use crate::abi::*;
use crate::fs::InodeRef;
use crate::interp::Cpu;
use crate::kernel::{host, Kernel, MmRef, Res, State, Stop, Task};
use crate::prelink;
use crate::mm::{Mm, Vma, PROT_EXEC, PROT_READ, PROT_WRITE};

const STACK_TOP: u64 = 0x3f_ff00_0000;
const STACK_SIZE: u64 = 8 << 20;
/// Address of the signal return code.
pub const SIGRETURN: u64 = 0x3f_ffff_0000;
const PIE_BASE: u64 = 0x2a_0000_0000;

struct Elf {
    entry: u64,
    phdr: u64,
    phnum: u64,
    base: u64,
    interp: Option<Vec<u8>>,
    end: u64,
}

fn anon(prot: u32, name: &'static str) -> Vma {
    Vma { end: 0, prot, shared: false, file: None, name }
}

fn map_elf(mm: &mut Mm, ino: &InodeRef, pie: u64) -> Res<Elf> {
    let mut h = [0u8; 64];
    let n = ino.read_at(0, &mut h)?;
    if n < 64 || &h[..4] != b"\x7fELF" {
        return Err(ENOEXEC.into());
    }
    let u16a = |b: &[u8], o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap()) as u64;
    let u64a = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    // 64-bit, RISC-V
    if h[4] != 2 || u16a(&h, 18) != 243 {
        return Err(ENOEXEC.into());
    }
    let dynamic = u16a(&h, 16) == 3;
    let (phoff, phnum) = (u64a(&h, 32), u16a(&h, 56));
    let mut ph = vec![0u8; phnum as usize * 56];
    ino.read_at(phoff, &mut ph)?;
    let segs: Vec<[u64; 7]> = ph.chunks(56).map(|p| {
        let w = u64a(p, 0);
        [w & 0xffff_ffff, w >> 32, u64a(p, 8), u64a(p, 16), u64a(p, 32), u64a(p, 40), u64a(p, 48)]
    }).collect();
    let base = if dynamic { pie } else { 0 };
    let mut e = Elf { entry: base + u64a(&h, 24), phdr: 0, phnum, base, interp: None, end: 0 };
    for s in &segs {
        let [ty, flags, off, va, filesz, memsz, _] = *s;
        match ty {
            3 => {
                let mut p = vec![0; filesz as usize];
                ino.read_at(off, &mut p)?;
                p.retain(|b| *b != 0);
                e.interp = Some(p);
            }
            1 => {
                let prot = (flags as u32 & 4) >> 2 | (flags as u32 & 2) | (flags as u32 & 1) << 2;
                let va = base + va;
                let start = va & !4095;
                let file_end = (va + filesz + 4095) & !4095;
                let mem_end = (va + memsz + 4095) & !4095;
                if mem_end > crate::mm::TASK_SIZE || (va ^ off) & 4095 != 0 {
                    return Err(ENOEXEC.into());
                }
                if filesz > 0 {
                    let off = off & !4095;
                    let ready = if prot & PROT_WRITE != 0 { prelink::data(mm, ino, start, off) } else { None };
                    let file = Some((ready.unwrap_or_else(|| ino.clone()), off));
                    mm.map(start, file_end - start, Vma { end: 0, prot, shared: false, file, name: "" });
                }
                let bss = if filesz > 0 { file_end } else { start };
                if mem_end > bss {
                    mm.map(bss, mem_end - bss, anon(prot, ""));
                }
                // Clear the rest of the last file page.
                if memsz > filesz && filesz > 0 && prot & PROT_WRITE != 0 {
                    let z = va + filesz;
                    let n = (file_end - z).min(memsz - filesz) as usize;
                    mm.write(z, &vec![0; n])?;
                }
                if off <= phoff && phoff < off + filesz {
                    e.phdr = va + phoff - off;
                }
                e.end = e.end.max(mem_end);
            }
            _ => {}
        }
    }
    Ok(e)
}

impl Kernel {
    /// Set a new task up so that its first action is an execve call.
    pub fn stage_exec(&mut self, t: &mut Task, path: &[u8], argv: &[Vec<u8>], env: &[Vec<u8>]) -> Res<()> {
        let mm = t.mm.get();
        let size: usize = 64 + path.len() + argv.iter().chain(env).map(|s| s.len() + 9).sum::<usize>();
        let size = (size as u64 + 4095) & !4095;
        let base = 0x10000u64;
        mm.map(base, size, anon(PROT_READ | PROT_WRITE | PROT_EXEC, ""));
        mm.write(base, &[0x73, 0, 0, 0])?;
        let mut at = base + 8;
        let mut put = |mm: &mut Mm, s: &[u8]| -> Res<u64> {
            let a = at;
            mm.write(a, s)?;
            mm.write(a + s.len() as u64, &[0])?;
            at += s.len() as u64 + 1;
            Ok(a)
        };
        let p = put(mm, path)?;
        let mut lists = [Vec::new(), Vec::new()];
        for (l, v) in lists.iter_mut().zip([argv, env]) {
            for s in v {
                l.push(put(mm, s)?);
            }
            l.push(0);
        }
        at = (at + 7) & !7;
        let mut ptrs = [0; 2];
        for (l, ptr) in lists.iter().zip(&mut ptrs) {
            *ptr = at;
            for a in l {
                mm.w64(at, *a)?;
                at += 8;
            }
        }
        t.cpu.pc = base;
        t.cpu.x[10] = p;
        t.cpu.x[11] = ptrs[0];
        t.cpu.x[12] = ptrs[1];
        t.cpu.x[17] = 221;
        Ok(())
    }

    pub fn execve(&mut self, t: &mut Task, mut path: Vec<u8>, mut argv: Vec<Vec<u8>>, env: Vec<Vec<u8>>, dirfd: Option<InodeRef>) -> Res<i64> {
        let mut file = None;
        for _ in 0..5 {
            let ino = match dirfd.clone().filter(|_| path.is_empty()) {
                Some(f) => f,
                None => self.walk(t, None, &path, true)?.node()?,
            };
            if ino.is_dir() {
                return Err(EACCES.into());
            }
            if ino.mode.get() & 0o111 == 0 {
                return Err(EACCES.into());
            }
            let mut h = [0u8; 256];
            let n = ino.read_at(0, &mut h)?;
            if n >= 2 && &h[..2] == b"#!" {
                let line = h[2..n].split(|b| *b == b'\n').next().unwrap();
                let line = line.trim_ascii();
                let (prog, arg) = match line.iter().position(|b| *b == b' ' || *b == b'\t') {
                    Some(i) => (&line[..i], line[i..].trim_ascii()),
                    None => (line, &b""[..]),
                };
                let mut a = vec![prog.to_vec()];
                if !arg.is_empty() {
                    a.push(arg.to_vec());
                }
                a.push(path.clone());
                a.extend(argv.drain(..).skip(1));
                argv = a;
                path = prog.to_vec();
                continue;
            }
            file = Some(ino);
            break;
        }
        let Some(ino) = file else { return Err(ELOOP.into()) };

        let mut mm = Mm::new();
        let e = map_elf(&mut mm, &ino, PIE_BASE)?;
        let (mut entry, mut ld_base) = (e.entry, 0);
        if let Some(i) = &e.interp {
            let li = self.walk(t, None, i, true)?.node()?;
            let size = li.size.get() + (4 << 20);
            let at = mm.find_free(size & !4095).ok_or(ENOMEM)?;
            let l = map_elf(&mut mm, &li, at)?;
            entry = l.entry;
            ld_base = l.base;
        }
        mm.brk_start = e.end + 0x1000;
        mm.brk = mm.brk_start;
        // li a7, 139; ecall
        mm.map(SIGRETURN, 4096, anon(PROT_READ | PROT_WRITE, "[vdso]"));
        mm.write(SIGRETURN, &[0x93, 0x08, 0xb0, 0x08, 0x73, 0, 0, 0])?;
        mm.protect(SIGRETURN, SIGRETURN + 4096, PROT_READ | PROT_EXEC);

        mm.map(STACK_TOP - STACK_SIZE, STACK_SIZE, anon(PROT_READ | PROT_WRITE, "[stack]"));
        let mut sp = STACK_TOP - 64;
        let mut push = |mm: &mut Mm, s: &[u8]| -> Res<u64> {
            sp -= s.len() as u64 + 1;
            if sp < STACK_TOP - STACK_SIZE / 4 {
                return Err(E2BIG.into());
            }
            mm.write(sp, s)?;
            Ok(sp)
        };
        let mut rnd = [0u8; 16];
        host().random(&mut rnd);
        let a_exec = push(&mut mm, &path)?;
        let a_plat = push(&mut mm, b"riscv64")?;
        let a_rnd = push(&mut mm, &rnd)?;
        let envp: Vec<u64> = env.iter().map(|s| push(&mut mm, s)).collect::<Res<_>>()?;
        let args: Vec<u64> = argv.iter().map(|s| push(&mut mm, s)).collect::<Res<_>>()?;
        let p = self.proc(t);
        let hwcap = "IMAFDCV".bytes().fold(0u64, |a, b| a | 1 << (b - b'A'));
        let other_rights = p.uid[0] != p.uid[1] || p.gid[0] != p.gid[1];
        let aux: [(u64, u64); 20] = [
            (3, e.phdr), (4, 56), (5, e.phnum), (6, 4096), (7, ld_base), (8, 0), (9, e.entry),
            (11, p.uid[0] as u64), (12, p.uid[1] as u64), (13, p.gid[0] as u64), (14, p.gid[1] as u64),
            (16, hwcap), (17, 100), (15, a_plat), (23, other_rights as u64), (25, a_rnd), (31, a_exec), (26, 0), (51, crate::signal::FRAME), (0, 0),
        ];
        let mut words = vec![args.len() as u64];
        words.extend(&args);
        words.push(0);
        words.extend(&envp);
        words.push(0);
        for (k, v) in aux {
            words.extend([k, v]);
        }
        let auxv: Vec<u8> = aux.iter().flat_map(|(k, v)| [*k, *v]).flat_map(|w| w.to_le_bytes()).collect();
        let sp = (sp - words.len() as u64 * 8) & !15;
        let raw: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        mm.write(sp, &raw)?;

        // Point of no return.
        let pid = t.pid;
        let others: Vec<i32> = self.tasks.iter().filter(|(_, o)| o.pid == pid).map(|(k, _)| *k).collect();
        for o in others {
            self.tasks.remove(&o);
            self.proc(t).threads -= 1;
        }
        t.tid = pid;
        self.release_mm(t);
        t.mm = MmRef::new(mm);
        t.cpu = Box::new(Cpu { pc: entry, ..Cpu::default() });
        t.cpu.x[2] = sp;
        t.altstack = (0, 2, 0);
        t.state = State::Ready;
        let files = t.files.borrow().clone();
        t.files = std::rc::Rc::new(std::cell::RefCell::new(files));
        for f in &mut t.files.borrow_mut().fds {
            if let Some((f, _)) = f.take_if(|f| f.1) {
                crate::lock::closed(t.pid, &f);
            }
        }
        let base = path.rsplit(|b| *b == b'/').next().unwrap();
        t.name = [0; 16];
        let n = base.len().min(15);
        t.name[..n].copy_from_slice(&base[..n]);
        let join = |v: &[Vec<u8>]| v.iter().flat_map(|a| a.iter().copied().chain([0])).collect::<Vec<u8>>();
        let exe = self.abs_path(t, &path);
        let p = self.proc(t);
        for a in p.actions.iter_mut() {
            if a.handler != 1 {
                *a = Default::default();
            }
        }
        p.exe = exe;
        p.cmdline = join(&argv);
        p.environ = join(&env);
        p.auxv = auxv;
        Err(Stop::Jump)
    }
}
