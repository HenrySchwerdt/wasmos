//! The interpreter loop.

use crate::frames::pool;
use crate::insn::{Insn, Op, SLOTS};
use crate::jit::{self, jit, Jit, Miss};
use crate::mm::{decode_run, Mm, Trap, CTLB_MASK, TLB_MASK};
use crate::smp::smp;
use crate::{fp, vector};

/// Vector register size in bytes (VLEN = 256).
pub const VLENB: usize = 32;

#[repr(C, align(16))]
#[derive(Clone)]
pub struct Cpu {
    /// x0..x31; slot 32 receives writes to x0.
    pub x: [u64; 33],
    pub f: [u64; 32],
    pub pc: u64,
    pub fcsr: u32,
    pub vl: u64,
    pub vtype: u64,
    pub vstart: u64,
    pub vcsr: u32,
    /// Load reservation: address and value, size 0 if there is none.
    pub resv: (u64, u64, u8),
    pub v: [u8; 32 * VLENB],

    // Notes of compiled code:
    /// Memory that a region had no translation for: address, and its size * 2
    /// + 1 if it will be written, or 0.
    pub wanted: [u64; 2],
    /// Page boundary inside the last range that had no single translation, or 0
    pub miss: u64,
    /// Entry of the region that returned to the interpreter last
    pub last: u64,
    pub trap: Option<Trap>,
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu {
            x: [0; 33],
            f: [0; 32],
            pc: 0,
            fcsr: 0,
            vl: 0,
            vtype: 1 << 63,
            vstart: 0,
            vcsr: 0,
            resv: (0, 0, 0),
            v: [0; 32 * VLENB],
            wanted: [0; 2],
            miss: 0,
            last: 0,
            trap: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Time slice used up.
    Budget,
    Ecall,
    Ebreak,
    Trap(Trap),
}

const NAN_D: u64 = 0x7ff8_0000_0000_0000;

#[inline(always)]
fn canon(v: f64) -> u64 {
    if v.is_nan() { NAN_D } else { v.to_bits() }
}
#[inline(always)]
fn canon_s(v: f32) -> u64 {
    fp::box_s(if v.is_nan() { 0x7fc0_0000 } else { v.to_bits() })
}

/// Run until something needs the kernel. `budget` counts taken jumps.
pub fn run(cpu: &mut Cpu, mm: &mut Mm, budget: i32) -> Exit {
    pool().reap();
    mm.begin();
    let compile = jit().enabled();
    if compile {
        jit().tick();
    }
    let open = smp().live;
    if open {
        mm.free = true;
        smp().open();
    }
    let e = if compile { run_loop::<true>(cpu, mm, budget) } else { run_loop::<false>(cpu, mm, budget) };
    if open {
        smp().close();
        mm.free = false;
    }
    if compile && e == Exit::Budget {
        jit().sample(cpu.pc, mm);
    }
    e
}

fn run_loop<const JIT: bool>(cpu: &mut Cpu, mm: &mut Mm, mut budget: i32) -> Exit {
    unsafe {
        let x = cpu.x.as_mut_ptr();
        let f = cpu.f.as_mut_ptr();
        let tlb_r = mm.tlb_r.as_ptr();
        let tlb_w = mm.tlb_w.as_ptr();
        let ctlb = mm.ctlb.as_ptr();

        // Current code page: guest address, slot table, next slot.
        let mut pva: u64;
        let mut base: *const Insn;
        let mut ip: *const Insn;
        // Home of an instruction that crosses a page, posing as slot 2047 of
        // the page that it starts in.
        let mut cross = [crate::insn::PAGE_END; 5];

        macro_rules! goto_pc {
            ($t:expr) => {{
                let t: u64 = $t;
                let e = ctlb.add(((t >> 12) & CTLB_MASK) as usize);
                if (*e).tag == t & !4095 {
                    base = (*e).base;
                } else {
                    match mm.code_page(t) {
                        Ok(b) => base = b,
                        Err(tr) => {
                            cpu.pc = t;
                            return Exit::Trap(tr);
                        }
                    }
                }
                pva = t & !4095;
                ip = base.byte_add((t & 4094) as usize * 4);
            }};
        }
        macro_rules! pc {
            () => {
                pva.wrapping_add((ip as usize).wrapping_sub(base as usize) as u64 / 4)
            };
        }
        macro_rules! trap {
            ($t:expr) => {{
                cpu.pc = pc!();
                return Exit::Trap($t);
            }};
        }
        macro_rules! tick {
            () => {{
                budget -= 1;
                if budget < 0 {
                    cpu.pc = pc!();
                    return Exit::Budget;
                }
                if JIT {
                    if jit().touch(ip) {
                        jit::request(mm, pva, base, ip);
                    }
                }
            }};
        }
        macro_rules! x {
            ($i:expr) => {
                *x.add($i as usize)
            };
        }
        macro_rules! fd {
            ($i:expr) => {
                f64::from_bits(*f.add($i as usize))
            };
        }
        macro_rules! fs {
            ($i:expr) => {
                f32::from_bits(fp::unbox_s(*f.add($i as usize)))
            };
        }
        macro_rules! load {
            ($ty:ty, $va:expr) => {{
                let va: u64 = $va;
                let e = tlb_r.add(((va >> 12) & TLB_MASK) as usize);
                const S: u64 = core::mem::size_of::<$ty>() as u64;
                if (*e).tag == va.wrapping_add(S - 1) & !4095 {
                    ((*e).add.wrapping_add(va as usize) as *const $ty).read_unaligned()
                } else {
                    match mm.load_slow(va, S as usize) {
                        Ok(v) => v as $ty,
                        Err(t) => trap!(t),
                    }
                }
            }};
        }
        macro_rules! store {
            ($ty:ty, $va:expr, $v:expr, $len:expr) => {{
                let va: u64 = $va;
                let v: u64 = $v;
                let e = tlb_w.add(((va >> 12) & TLB_MASK) as usize);
                const S: u64 = core::mem::size_of::<$ty>() as u64;
                if (*e).tag == va.wrapping_add(S - 1) & !4095 {
                    ((*e).add.wrapping_add(va as usize) as *mut $ty).write_unaligned(v as $ty);
                    ip = ip.byte_add($len as usize);
                } else {
                    if let Err(t) = mm.store_slow(va, v, S as usize) {
                        trap!(t);
                    }
                    // The store may have invalidated the code being run.
                    goto_pc!(pc!() + $len as u64 / 4);
                }
            }};
        }
        macro_rules! alu {
            // register-register
            (r $i:ident, $e:expr) => {{
                let v: u64 = $e;
                x!($i.rd) = v;
                ip = ip.byte_add($i.imm as usize);
            }};
            // register-immediate
            (i $i:ident, $e:expr) => {{
                let v: u64 = $e;
                x!($i.rd) = v;
                ip = ip.byte_add($i.rs2 as usize);
            }};
        }
        macro_rules! br {
            ($i:ident, $c:expr) => {{
                if $c {
                    ip = ip.byte_offset($i.imm as isize);
                    tick!();
                } else {
                    ip = ip.byte_add($i.rd as usize);
                }
            }};
        }
        macro_rules! br_far {
            ($i:ident, $c:expr) => {{
                if $c {
                    goto_pc!(pc!().wrapping_add($i.imm as i64 as u64));
                    tick!();
                } else {
                    ip = ip.byte_add($i.rd as usize);
                }
            }};
        }
        macro_rules! w {
            ($e:expr) => {
                ($e) as i32 as i64 as u64
            };
        }

        goto_pc!(cpu.pc);
        if JIT {
            if jit().touch(ip) {
                        jit::request(mm, pva, base, ip);
                    }
        }

        loop {
            // At once, because others may replace it. Without the JIT there is
            // only one CPU.
            let i = &if JIT { Insn::get(ip) } else { core::ptr::read(ip) };
            let (a, b) = (i.rs1, i.rs2);
            match i.op {
                Op::Undecoded => {
                    let _g = mm.guard();
                    decode_run(base, (ip as usize - base as usize) / 8);
                }
                Op::PageEnd => {
                    let t = pc!();
                    goto_pc!(t);
                    if JIT {
                        if jit().touch(ip) {
                        jit::request(mm, pva, base, ip);
                    }
                    }
                }
                Op::Jit => {
                    mm.stale = false;
                    budget = jit::call(i.imm, cpu, budget, pva, mm);
                    if let Some(t) = cpu.trap.take() {
                        return Exit::Trap(t);
                    }
                    if budget < 0 {
                        return Exit::Budget;
                    }
                    let from = pc!();
                    let missed = jit().take_miss(cpu, mm);
                    goto_pc!(cpu.pc);
                    let n = (ip as usize - base as usize) / 8;
                    let first = if missed != Miss::Filled && cpu.pc == from && n < SLOTS {
                        let _g = mm.guard();
                        Jit::original(base, n).filter(|i| i.is_memory())
                    } else {
                        None
                    };
                    if let Some(first) = first {
                        // It could not do its first memory access. Run that
                        // instruction from a copy, in the same pose as above.
                        cross[0] = first;
                        base = cross.as_ptr().wrapping_sub(n);
                        ip = cross.as_ptr();
                    } else if JIT && missed == Miss::None {
                        if jit().touch(ip) {
                        jit::request(mm, pva, base, ip);
                    }
                    }
                }
                Op::Cross => {
                    let t = pc!();
                    match mm.fetch_cross(t) {
                        Ok(n) => {
                            cross[0] = n;
                            base = cross.as_ptr().wrapping_sub(2047);
                            ip = cross.as_ptr();
                        }
                        Err(t) => trap!(t),
                    }
                }
                Op::Illegal => trap!(Trap::Ill),
                Op::Nop => ip = ip.byte_add(b as usize),
                Op::Pause => {
                    ip = ip.byte_add(b as usize);
                    cpu.pc = pc!();
                    return Exit::Budget;
                }
                Op::Lui => {
                    x!(i.rd) = i.imm as i64 as u64;
                    ip = ip.byte_add(a as usize);
                }
                Op::Auipc | Op::PcRel => {
                    x!(i.rd) = pc!().wrapping_add(i.imm as i64 as u64);
                    ip = ip.byte_add(a as usize);
                }
                Op::LdPcRel => {
                    let va = pc!().wrapping_add(i.imm as i64 as u64);
                    x!(i.rd) = load!(u64, va);
                    ip = ip.byte_add(a as usize);
                }
                Op::J => {
                    ip = ip.byte_offset(i.imm as isize);
                    tick!();
                }
                Op::Jal => {
                    x!(i.rd) = pc!() + a as u64 / 4;
                    ip = ip.byte_offset(i.imm as isize);
                    tick!();
                }
                Op::JalFar | Op::CallFar => {
                    let p = pc!();
                    let t = p.wrapping_add(i.imm as i64 as u64) & !1;
                    let rd = i.rd;
                    let l = a;
                    // First the link: loading the target page may trap there.
                    x!(rd) = p + l as u64 / 4;
                    goto_pc!(t);
                    tick!();
                }
                Op::Jalr => {
                    let p = pc!();
                    let t = x!(a).wrapping_add(i.imm as i64 as u64) & !1;
                    let rd = i.rd;
                    let l = b;
                    x!(rd) = p + l as u64 / 4;
                    if JIT {
                        jit().jumped(ip, t);
                    }
                    goto_pc!(t);
                    tick!();
                }
                Op::Ret => {
                    let t = x!(a) & !1;
                    goto_pc!(t);
                    tick!();
                }
                Op::Beq => br!(i, x!(a) == x!(b)),
                Op::Bne => br!(i, x!(a) != x!(b)),
                Op::Blt => br!(i, (x!(a) as i64) < x!(b) as i64),
                Op::Bge => br!(i, x!(a) as i64 >= x!(b) as i64),
                Op::Bltu => br!(i, x!(a) < x!(b)),
                Op::Bgeu => br!(i, x!(a) >= x!(b)),
                Op::BeqFar => br_far!(i, x!(a) == x!(b)),
                Op::BneFar => br_far!(i, x!(a) != x!(b)),
                Op::BltFar => br_far!(i, (x!(a) as i64) < x!(b) as i64),
                Op::BgeFar => br_far!(i, x!(a) as i64 >= x!(b) as i64),
                Op::BltuFar => br_far!(i, x!(a) < x!(b)),
                Op::BgeuFar => br_far!(i, x!(a) >= x!(b)),
                Op::AddiBne => {
                    let v = x!(i.rd).wrapping_add(i.imm as u8 as i8 as i64 as u64);
                    x!(i.rd) = v;
                    if v != x!(b) {
                        ip = ip.byte_offset((i.imm >> 8) as isize);
                        tick!();
                    } else {
                        ip = ip.byte_add(a as usize);
                    }
                }
                Op::SlliSrli => alu!(i i, (x!(a) << (i.imm & 63)) >> (i.imm >> 8)),

                Op::Lb => alu!(i i, load!(u8, x!(a).wrapping_add(i.imm as i64 as u64)) as i8 as i64 as u64),
                Op::Lh => alu!(i i, load!(u16, x!(a).wrapping_add(i.imm as i64 as u64)) as i16 as i64 as u64),
                Op::Lw => alu!(i i, load!(u32, x!(a).wrapping_add(i.imm as i64 as u64)) as i32 as i64 as u64),
                Op::Ld => alu!(i i, load!(u64, x!(a).wrapping_add(i.imm as i64 as u64))),
                Op::Lbu => alu!(i i, load!(u8, x!(a).wrapping_add(i.imm as i64 as u64)) as u64),
                Op::Lhu => alu!(i i, load!(u16, x!(a).wrapping_add(i.imm as i64 as u64)) as u64),
                Op::Lwu => alu!(i i, load!(u32, x!(a).wrapping_add(i.imm as i64 as u64)) as u64),
                Op::Sb => store!(u8, x!(a).wrapping_add(i.imm as i64 as u64), x!(b), i.rd),
                Op::Sh => store!(u16, x!(a).wrapping_add(i.imm as i64 as u64), x!(b), i.rd),
                Op::Sw => store!(u32, x!(a).wrapping_add(i.imm as i64 as u64), x!(b), i.rd),
                Op::Sd => store!(u64, x!(a).wrapping_add(i.imm as i64 as u64), x!(b), i.rd),

                Op::Addi => alu!(i i, x!(a).wrapping_add(i.imm as i64 as u64)),
                Op::Slti => alu!(i i, ((x!(a) as i64) < i.imm as i64) as u64),
                Op::Sltiu => alu!(i i, (x!(a) < i.imm as i64 as u64) as u64),
                Op::Xori => alu!(i i, x!(a) ^ i.imm as i64 as u64),
                Op::Ori => alu!(i i, x!(a) | i.imm as i64 as u64),
                Op::Andi => alu!(i i, x!(a) & i.imm as i64 as u64),
                Op::Slli => alu!(i i, x!(a).wrapping_shl(i.imm as u32)),
                Op::Srli => alu!(i i, x!(a).wrapping_shr(i.imm as u32)),
                Op::Srai => alu!(i i, (x!(a) as i64).wrapping_shr(i.imm as u32) as u64),
                Op::Addiw => alu!(i i, w!((x!(a) as i32).wrapping_add(i.imm))),
                Op::Slliw => alu!(i i, w!((x!(a) as i32).wrapping_shl(i.imm as u32))),
                Op::Srliw => alu!(i i, w!((x!(a) as u32).wrapping_shr(i.imm as u32))),
                Op::Sraiw => alu!(i i, w!((x!(a) as i32).wrapping_shr(i.imm as u32))),
                Op::SlliUw => alu!(i i, (x!(a) as u32 as u64).wrapping_shl(i.imm as u32)),

                Op::Add => alu!(r i, x!(a).wrapping_add(x!(b))),
                Op::Sub => alu!(r i, x!(a).wrapping_sub(x!(b))),
                Op::Sll => alu!(r i, x!(a).wrapping_shl(x!(b) as u32)),
                Op::Slt => alu!(r i, ((x!(a) as i64) < x!(b) as i64) as u64),
                Op::Sltu => alu!(r i, (x!(a) < x!(b)) as u64),
                Op::Xor => alu!(r i, x!(a) ^ x!(b)),
                Op::Srl => alu!(r i, x!(a).wrapping_shr(x!(b) as u32)),
                Op::Sra => alu!(r i, (x!(a) as i64).wrapping_shr(x!(b) as u32) as u64),
                Op::Or => alu!(r i, x!(a) | x!(b)),
                Op::And => alu!(r i, x!(a) & x!(b)),
                Op::Addw => alu!(r i, w!((x!(a) as i32).wrapping_add(x!(b) as i32))),
                Op::Subw => alu!(r i, w!((x!(a) as i32).wrapping_sub(x!(b) as i32))),
                Op::Sllw => alu!(r i, w!((x!(a) as i32).wrapping_shl(x!(b) as u32))),
                Op::Srlw => alu!(r i, w!((x!(a) as u32).wrapping_shr(x!(b) as u32))),
                Op::Sraw => alu!(r i, w!((x!(a) as i32).wrapping_shr(x!(b) as u32))),

                Op::Mul => alu!(r i, x!(a).wrapping_mul(x!(b))),
                Op::Mulh => alu!(r i, ((x!(a) as i64 as i128 * x!(b) as i64 as i128) >> 64) as u64),
                Op::Mulhsu => alu!(r i, ((x!(a) as i64 as i128 * x!(b) as i128) >> 64) as u64),
                Op::Mulhu => alu!(r i, mulhu(x!(a), x!(b))),
                Op::Div => alu!(r i, {
                    let (n, d) = (x!(a) as i64, x!(b) as i64);
                    if d == 0 { u64::MAX } else { n.wrapping_div(d) as u64 }
                }),
                Op::Divu => alu!(r i, x!(a).checked_div(x!(b)).unwrap_or(u64::MAX)),
                Op::Rem => alu!(r i, {
                    let (n, d) = (x!(a) as i64, x!(b) as i64);
                    if d == 0 { n as u64 } else { n.wrapping_rem(d) as u64 }
                }),
                Op::Remu => alu!(r i, x!(a).checked_rem(x!(b)).unwrap_or(x!(a))),
                Op::Mulw => alu!(r i, w!((x!(a) as i32).wrapping_mul(x!(b) as i32))),
                Op::Divw => alu!(r i, {
                    let (n, d) = (x!(a) as i32, x!(b) as i32);
                    if d == 0 { u64::MAX } else { w!(n.wrapping_div(d)) }
                }),
                Op::Divuw => alu!(r i, w!((x!(a) as u32).checked_div(x!(b) as u32).unwrap_or(u32::MAX))),
                Op::Remw => alu!(r i, {
                    let (n, d) = (x!(a) as i32, x!(b) as i32);
                    w!(if d == 0 { n } else { n.wrapping_rem(d) })
                }),
                Op::Remuw => alu!(r i, w!((x!(a) as u32).checked_rem(x!(b) as u32).unwrap_or(x!(a) as u32))),

                Op::AddUw => alu!(r i, (x!(a) as u32 as u64).wrapping_add(x!(b))),
                Op::Sh1add => alu!(r i, (x!(a) << 1).wrapping_add(x!(b))),
                Op::Sh2add => alu!(r i, (x!(a) << 2).wrapping_add(x!(b))),
                Op::Sh3add => alu!(r i, (x!(a) << 3).wrapping_add(x!(b))),
                Op::Sh1addUw => alu!(r i, ((x!(a) as u32 as u64) << 1).wrapping_add(x!(b))),
                Op::Sh2addUw => alu!(r i, ((x!(a) as u32 as u64) << 2).wrapping_add(x!(b))),
                Op::Sh3addUw => alu!(r i, ((x!(a) as u32 as u64) << 3).wrapping_add(x!(b))),
                Op::Andn => alu!(r i, x!(a) & !x!(b)),
                Op::Orn => alu!(r i, x!(a) | !x!(b)),
                Op::Xnor => alu!(r i, !(x!(a) ^ x!(b))),
                Op::Min => alu!(r i, (x!(a) as i64).min(x!(b) as i64) as u64),
                Op::Minu => alu!(r i, x!(a).min(x!(b))),
                Op::Max => alu!(r i, (x!(a) as i64).max(x!(b) as i64) as u64),
                Op::Maxu => alu!(r i, x!(a).max(x!(b))),
                Op::Rol => alu!(r i, x!(a).rotate_left(x!(b) as u32 & 63)),
                Op::Ror => alu!(r i, x!(a).rotate_right(x!(b) as u32 & 63)),
                Op::Rolw => alu!(r i, w!((x!(a) as u32).rotate_left(x!(b) as u32 & 31))),
                Op::Rorw => alu!(r i, w!((x!(a) as u32).rotate_right(x!(b) as u32 & 31))),
                Op::Rori => alu!(i i, x!(a).rotate_right(i.imm as u32)),
                Op::Roriw => alu!(i i, w!((x!(a) as u32).rotate_right(i.imm as u32))),
                Op::Clz => alu!(i i, x!(a).leading_zeros() as u64),
                Op::Ctz => alu!(i i, x!(a).trailing_zeros() as u64),
                Op::Cpop => alu!(i i, x!(a).count_ones() as u64),
                Op::Clzw => alu!(i i, (x!(a) as u32).leading_zeros() as u64),
                Op::Ctzw => alu!(i i, (x!(a) as u32).trailing_zeros() as u64),
                Op::Cpopw => alu!(i i, (x!(a) as u32).count_ones() as u64),
                Op::SextB => alu!(i i, x!(a) as i8 as i64 as u64),
                Op::SextH => alu!(i i, x!(a) as i16 as i64 as u64),
                Op::ZextH => alu!(i i, x!(a) as u16 as u64),
                Op::Rev8 => alu!(i i, x!(a).swap_bytes()),
                Op::OrcB => alu!(i i, {
                    let v = x!(a);
                    let lo = 0x7f7f_7f7f_7f7f_7f7f;
                    // high bit of each byte that is not zero
                    let nz = (((v & lo) + lo) | v) & !lo;
                    (nz >> 7) * 0xff
                }),
                Op::Bclr => alu!(r i, x!(a) & !(1 << (x!(b) & 63))),
                Op::Bext => alu!(r i, (x!(a) >> (x!(b) & 63)) & 1),
                Op::Binv => alu!(r i, x!(a) ^ (1 << (x!(b) & 63))),
                Op::Bset => alu!(r i, x!(a) | (1 << (x!(b) & 63))),
                Op::Bclri => alu!(i i, x!(a) & !(1u64 << (i.imm & 63))),
                Op::Bexti => alu!(i i, (x!(a) >> (i.imm & 63)) & 1),
                Op::Binvi => alu!(i i, x!(a) ^ (1u64 << (i.imm & 63))),
                Op::Bseti => alu!(i i, x!(a) | (1u64 << (i.imm & 63))),
                Op::CzeroEqz => alu!(r i, if x!(b) == 0 { 0 } else { x!(a) }),
                Op::CzeroNez => alu!(r i, if x!(b) != 0 { 0 } else { x!(a) }),

                Op::Ecall => {
                    cpu.pc = pc!();
                    return Exit::Ecall;
                }
                Op::Ebreak => {
                    cpu.pc = pc!();
                    return Exit::Ebreak;
                }
                Op::Fence => ip = ip.byte_add(b as usize),
                Op::FenceI => ip = ip.byte_add(b as usize),

                Op::Flw => {
                    let v = load!(u32, x!(a).wrapping_add(i.imm as i64 as u64));
                    *f.add(i.rd as usize) = fp::box_s(v);
                    ip = ip.byte_add(b as usize);
                }
                Op::Fld => {
                    let v = load!(u64, x!(a).wrapping_add(i.imm as i64 as u64));
                    *f.add(i.rd as usize) = v;
                    ip = ip.byte_add(b as usize);
                }
                Op::Fsw => store!(u32, x!(a).wrapping_add(i.imm as i64 as u64), *f.add(b as usize), i.rd),
                Op::Fsd => store!(u64, x!(a).wrapping_add(i.imm as i64 as u64), *f.add(b as usize), i.rd),
                Op::FaddD => {
                    *f.add(i.rd as usize) = canon(fd!(a) + fd!(b));
                    ip = ip.add(2);
                }
                Op::FsubD => {
                    *f.add(i.rd as usize) = canon(fd!(a) - fd!(b));
                    ip = ip.add(2);
                }
                Op::FmulD => {
                    *f.add(i.rd as usize) = canon(fd!(a) * fd!(b));
                    ip = ip.add(2);
                }
                Op::FdivD => {
                    if fd!(b) == 0.0 && fd!(a).is_finite() && fd!(a) != 0.0 {
                        cpu.fcsr |= fp::DZ;
                    }
                    *f.add(i.rd as usize) = canon(fd!(a) / fd!(b));
                    ip = ip.add(2);
                }
                Op::FaddS => {
                    *f.add(i.rd as usize) = canon_s(fs!(a) + fs!(b));
                    ip = ip.add(2);
                }
                Op::FsubS => {
                    *f.add(i.rd as usize) = canon_s(fs!(a) - fs!(b));
                    ip = ip.add(2);
                }
                Op::FmulS => {
                    *f.add(i.rd as usize) = canon_s(fs!(a) * fs!(b));
                    ip = ip.add(2);
                }
                Op::FdivS => {
                    if fs!(b) == 0.0 && fs!(a).is_finite() && fs!(a) != 0.0 {
                        cpu.fcsr |= fp::DZ;
                    }
                    *f.add(i.rd as usize) = canon_s(fs!(a) / fs!(b));
                    ip = ip.add(2);
                }
                Op::FeqD => {
                    x!(i.rd) = (fd!(a) == fd!(b)) as u64;
                    ip = ip.add(2);
                }
                Op::FltD => {
                    x!(i.rd) = (fd!(a) < fd!(b)) as u64;
                    ip = ip.add(2);
                }
                Op::FleD => {
                    x!(i.rd) = (fd!(a) <= fd!(b)) as u64;
                    ip = ip.add(2);
                }
                Op::FmvXD => {
                    x!(i.rd) = *f.add(a as usize);
                    ip = ip.add(2);
                }
                Op::FmvDX => {
                    *f.add(i.rd as usize) = x!(a);
                    ip = ip.add(2);
                }
                Op::FsgnjD => {
                    let s = 1u64 << 63;
                    *f.add(i.rd as usize) = (*f.add(a as usize) & !s) | (*f.add(b as usize) & s);
                    ip = ip.add(2);
                }

                // Out of line. Stores may invalidate the running code.
                Op::Fp | Op::Amo | Op::Csr | Op::Cbo | Op::VSet | Op::VLoad | Op::VStore | Op::VArith => {
                    let (op, w) = (i.op, i.imm as u32);
                    let r = match op {
                        Op::Fp => fp::exec(cpu, mm, w),
                        Op::Amo => fp::amo(cpu, mm, w),
                        Op::Csr => fp::csr(cpu, w),
                        Op::Cbo => fp::cbo(cpu, mm, w),
                        Op::VSet => vector::vset(cpu, w),
                        Op::VLoad => vector::load_store(cpu, mm, w, false),
                        Op::VStore => vector::load_store(cpu, mm, w, true),
                        _ => vector::arith(cpu, w),
                    };
                    if let Err(t) = r {
                        trap!(t);
                    }
                    if !mm.dropped {
                        ip = ip.add(2);
                    } else {
                        goto_pc!(pc!() + 4);
                    }
                }
            }
        }
    }
}

#[inline(always)]
fn mulhu(a: u64, b: u64) -> u64 {
    ((a as u128 * b as u128) >> 64) as u64
}
