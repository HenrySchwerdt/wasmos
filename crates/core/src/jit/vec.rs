//! Vector instructions as 128-bit SIMD.
//!
//! Only the forms that compilers and libc use all the time: unmasked, and with
//! a vtype that is known from the code before. Everything else goes through
//! `rt_slow`. While a vtype is known, vstart is 0. Elements past vl keep their
//! value, like in the interpreter.

use super::w::*;
use super::*;
use crate::interp::VLENB;
use crate::vector::{vlmax, vtype};

const M0: u32 = super::V; // byte masks of the two halves of a register
const S: u32 = super::V + 2; // splatted scalar

/// What is known about vtype and vl at some point of the code.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Vt {
    sew: u32,
    lmul: i32,
    vl: Option<u32>,
}
impl Vt {
    fn max(&self) -> u32 {
        vlmax(self.sew, self.lmul) as u32
    }
}

/// How to cover the active bytes of an operand.
#[derive(Clone, Copy)]
struct Plan {
    /// 16-byte pieces.
    n: u32,
    /// Number of active bytes, if known.
    known: Option<u32>,
    /// Only valid if vl is vlmax; that has to be checked first.
    guard: bool,
}

#[derive(Clone, Copy)]
enum Src {
    Reg(u32),
    Splat,
}

fn fields(w: u32) -> (u8, u8, u32, u32, u32) {
    // rd, rs1, rs2, funct3, funct6
    ((w >> 7 & 31) as u8, (w >> 15 & 31) as u8, w >> 20 & 31, w >> 12 & 7, w >> 26)
}

/// The vtype that a vsetvli or vsetivli sets, and its immediate vl.
fn vset_type(w: u32) -> Option<(u64, Option<u32>)> {
    if w >> 31 == 0 {
        Some(((w >> 20 & 0x7ff) as u64, None))
    } else if w >> 30 == 3 {
        Some(((w >> 20 & 0x3ff) as u64, Some(w >> 15 & 31)))
    } else {
        None
    }
}

/// State after an instruction.
fn after(v: Option<Vt>, i: &Insn) -> Option<Vt> {
    let w = i.imm as u32;
    match i.op {
        Op::VSet => {
            let (ty, imm) = vset_type(w)?;
            let (sew, lmul) = vtype(ty)?;
            let (rd, rs1, ..) = fields(w);
            let max = vlmax(sew, lmul) as u32;
            let vl = match imm {
                Some(n) => Some(n.min(max)),
                None if rs1 != 0 => None,
                None if rd != 0 => Some(max),
                None => v.and_then(|v| v.vl).map(|n| n.min(max)),
            };
            Some(Vt { sew, lmul, vl })
        }
        // Fault-only-first loads can shorten vl.
        Op::VLoad if w >> 26 & 3 == 0 && w >> 20 & 31 == 16 => v.map(|v| Vt { vl: None, ..v }),
        // Anything but a plain read might set vstart.
        Op::Csr if w >> 15 & 31 != 0 => None,
        _ => v,
    }
}

/// Base register and direction of accesses that are done inline.
pub fn vmem(i: &Insn) -> Option<(u8, bool)> {
    let w = i.imm as u32;
    let plain = w >> 25 & 15 == 1 && matches!(w >> 20 & 31, 0 | 8 | 16);
    (matches!(i.op, Op::VLoad | Op::VStore) && plain).then_some(((w >> 15 & 31) as u8, i.op == Op::VStore))
}

fn simd(c: &mut Code, op: u32) -> &mut Code {
    c.n(0xfd, op)
}

impl Compiler<'_> {
    /// Find out which vtype holds at the start of each block.
    pub(super) fn vector_types(&mut self) {
        let n = self.blocks.len();
        // None: not reached yet
        let mut at: Vec<Option<Option<Vt>>> = vec![None; n];
        at[0] = Some(None);
        let mut changed = true;
        while changed {
            changed = false;
            for k in 0..self.order.len() {
                let b = self.order[k];
                let Some(v) = at[b] else { continue };
                let out = self.blocks[b].insns.iter().fold(v, |v, (_, i)| after(v, i));
                for t in self.succ(b) {
                    let new = match (at[t], out) {
                        (None, o) => o,
                        (Some(Some(a)), Some(b)) if (a.sew, a.lmul) == (b.sew, b.lmul) => {
                            Some(Vt { vl: a.vl.filter(|_| a.vl == b.vl), ..a })
                        }
                        _ => None,
                    };
                    if at[t] != Some(new) {
                        at[t] = Some(new);
                        changed = true;
                    }
                }
            }
        }
        self.vt_in = at.into_iter().map(|v| v.flatten()).collect();
    }

    pub(super) fn vector_block(&mut self, b: usize) {
        self.vt = self.vt_in[b];
        self.vmask = None;
    }

    /// Translate a vector instruction or a read of a vector CSR.
    pub(super) fn vector(&mut self, s: i64, i: &Insn) {
        let new = after(self.vt, i);
        if matches!(i.op, Op::VSet) {
            self.vmask = None;
        }
        let done = match i.op {
            Op::VSet => self.vset(i.imm as u32, new),
            Op::VLoad | Op::VStore => self.vmemory(s, i),
            Op::VArith => self.varith(s, i),
            _ => self.vcsr(i.imm as u32),
        };
        if !done {
            self.slow(s, i);
        }
        if new != self.vt || i.op == Op::VLoad && new.is_some_and(|v| v.vl.is_none()) && i.imm >> 20 & 31 == 16 {
            self.vmask = None;
        }
        self.vt = new;
    }

    fn vcsr(&mut self, w: u32) -> bool {
        let (rd, rs1, _, f3, _) = fields(w);
        if f3 != 2 || rs1 != 0 {
            return false;
        }
        match w >> 20 {
            0xc20 => self.vl(),
            0xc22 => {
                self.c.i64(VLENB as i64);
            }
            _ => return false,
        }
        self.set_x(rd);
        true
    }

    fn vl(&mut self) {
        match self.vt.and_then(|v| v.vl) {
            Some(n) => self.c.i64(n as i64),
            None => self.c.get(CPU).mem(I64_LOAD, offset_of!(Cpu, vl)),
        };
    }

    fn vset(&mut self, w: u32, new: Option<Vt>) -> bool {
        let Some(new) = new else { return false };
        let Some((ty, _)) = vset_type(w) else { return false };
        let (rd, rs1, ..) = fields(w);
        let max = new.max() as i64;
        match new.vl {
            Some(n) => {
                self.c.i64(n as i64);
            }
            None => {
                if rs1 != 0 {
                    self.x(rs1);
                } else {
                    self.vl();
                }
                self.c.tee(A).i64(max).get(A).i64(max).op(&[I64_LT_U, SELECT]);
            }
        }
        self.c.set(A);
        self.c.get(CPU).get(A).mem(I64_STORE, offset_of!(Cpu, vl));
        if self.vt.is_none() {
            self.c.get(CPU).i64(0).mem(I64_STORE, offset_of!(Cpu, vstart));
        }
        self.c.get(CPU).i64(ty as i64).mem(I64_STORE, offset_of!(Cpu, vtype));
        if rd != 0 {
            self.c.get(A);
            self.set_x(rd);
        }
        true
    }

    /// Cover vl elements of 1 << e bytes.
    fn plan(&self, v: Vt, e: u32) -> Plan {
        let max = v.max() << e;
        match v.vl {
            Some(n) => Plan { n: (n << e).div_ceil(16), known: Some(n << e), guard: false },
            None if max <= VLENB as u32 => Plan { n: max.div_ceil(16), known: None, guard: false },
            None => Plan { n: max / 16, known: Some(max), guard: true },
        }
    }

    /// Compute the masks for a plan before they are used conditionally.
    fn masks(&mut self, p: Plan, e: u32) {
        if p.known.is_some() || self.vmask == Some((e, p.n)) {
            return;
        }
        for k in 0..p.n {
            self.iota(|i| (k * 16 + i) as u8);
            self.vl();
            self.c.op(&[WRAP]);
            if e > 0 {
                self.c.i32(e as i32).op(&[I32_SHL]);
            }
            simd(simd(&mut self.c, 15), 38).set(M0 + k); // splat, lt_u
        }
        self.vmask = Some((e, p.n));
    }

    fn iota(&mut self, f: impl Fn(u32) -> u8) {
        simd(&mut self.c, 12);
        self.c.0.extend((0..16).map(f));
    }

    /// Mix the value on the stack with the old one, which `old` pushes, so that
    /// only active bytes of piece `k` change.
    fn blend(&mut self, p: Plan, k: u32, old: impl Fn(&mut Code)) {
        match p.known {
            Some(n) if n >= (k + 1) * 16 => return,
            Some(n) => {
                old(&mut self.c);
                self.iota(|i| if k * 16 + i < n { 255 } else { 0 });
            }
            None => {
                old(&mut self.c);
                self.c.get(M0 + k);
            }
        }
        simd(&mut self.c, 82);
    }

    fn vload(&mut self, reg: u32, k: u32) {
        self.c.get(CPU);
        v128(&mut self.c, 0, vreg(reg, k));
    }

    /// Store piece `k` of register group `reg`; `value` pushes it.
    fn vput(&mut self, p: Plan, reg: u32, k: u32, value: impl Fn(&mut Self)) {
        self.c.get(CPU);
        value(self);
        self.blend(p, k, |c| {
            c.get(CPU);
            v128(c, 0, vreg(reg, k));
        });
        v128(&mut self.c, 11, vreg(reg, k));
    }

    /// Run `fast` if the plan holds, else the slow path.
    fn guarded(&mut self, p: Plan, s: i64, i: &Insn, fast: impl FnOnce(&mut Self)) {
        if !p.guard {
            return fast(self);
        }
        self.vl();
        self.c.i64(self.vt.unwrap().max() as i64).op(&[I64_EQ, IF, VOID]);
        self.labels.push(Label::Other);
        fast(self);
        self.c.op(&[ELSE]);
        self.slow(s, i);
        self.labels.pop();
        self.c.op(&[END]);
    }

    fn vmemory(&mut self, s: i64, i: &Insn) -> bool {
        let w = i.imm as u32;
        let Some((base, write)) = vmem(i) else { return false };
        let (rd, _, mode, f3, _) = fields(w);
        let (vd, nf) = (rd as u32, (w >> 29) + 1);
        let (e, p) = if mode == 8 {
            if !nf.is_power_of_two() || vd % nf != 0 {
                return false;
            }
            let bytes = nf * VLENB as u32;
            (0, Plan { n: bytes / 16, known: Some(bytes), guard: false })
        } else {
            let Some(v) = self.vt else { return false };
            let e = if f3 == 0 { 0 } else { f3 - 4 };
            let emul = v.lmul + e as i32 - v.sew as i32;
            if nf != 1 || !(-3..=3).contains(&emul) || vd % (1 << emul.max(0)) != 0 || mode == 16 && write {
                return false;
            }
            (e, self.plan(v, e))
        };
        if p.n == 0 {
            return true;
        }
        self.masks(p, e);
        if p.guard {
            self.vl();
            self.c.i64(self.vt.unwrap().max() as i64).op(&[I64_EQ, IF, I32]);
        }
        self.x(base);
        self.c.set(A);
        self.translate(base, p.n as i32 * 16, write, None);
        if p.guard {
            self.c.op(&[ELSE]).i32(0).op(&[END]);
        }
        self.c.tee(T).op(&[IF, VOID]);
        self.labels.push(Label::Other);
        for k in 0..p.n {
            let host = k as usize * 16;
            if write {
                self.c.get(T);
                self.vload(vd, k);
                self.blend(p, k, |c| {
                    c.get(T);
                    v128(c, 0, host);
                });
                v128(&mut self.c, 11, host);
            } else {
                self.vput(p, vd, k, |c| {
                    c.c.get(T);
                    v128(&mut c.c, 0, host);
                });
            }
        }
        self.c.op(&[ELSE]);
        self.slow(s, i);
        self.labels.pop();
        self.c.op(&[END]);
        true
    }

    fn varith(&mut self, s: i64, i: &Insn) -> bool {
        let w = i.imm as u32;
        let (rd, rs1, vs2, f3, f6) = fields(w);
        let (vd, vs1) = (rd as u32, rs1 as u32);
        let Some(v) = self.vt.filter(|_| w >> 25 & 1 == 1) else { return false };
        let sew = v.sew;
        let group = 1u32 << v.lmul.max(0);
        let base = 96 + 32 * sew;
        let p = self.plan(v, sew);
        if matches!(f3, 1 | 5) {
            return false;
        }
        if matches!(f3, 2 | 6) && f6 == 0x10 {
            return self.to_scalar(v, f3, vd, vs1, vs2, rd, rs1);
        }
        if f3 == 2 && (0x18..0x20).contains(&f6) {
            return self.mask_logic(v, f6, vd, vs1, vs2);
        }
        let aligned = |r: u32| r % group == 0;
        // Operation on a whole piece; operands are swapped for the second flag.
        let mut shift = false;
        let op = match (f3, f6) {
            (2, 0x14) if vs1 == 17 && aligned(vd) => {
                self.masks(p, sew);
                self.guarded(p, s, i, |c| {
                    for k in 0..p.n {
                        c.vput(p, vd, k, |c| {
                            c.iota(|i| {
                                let n = (k * 16 + i) >> sew;
                                if i & ((1 << sew) - 1) == 0 { n as u8 } else { 0 }
                            })
                        });
                    }
                });
                return true;
            }
            (2 | 6, 0x25) if sew > 0 => (base + 21, false),
            (2 | 6, _) => return false,
            (_, 0x17) if vs2 == 0 => (0, false),
            (_, 0x00) => (base + 14, false),
            (_, 0x02) if f3 != 3 => (base + 17, false),
            (_, 0x03) if f3 != 0 => (base + 17, true),
            (_, 0x04) if sew < 3 && f3 != 3 => (base + 23, false),
            (_, 0x05) if sew < 3 && f3 != 3 => (base + 22, false),
            (_, 0x06) if sew < 3 && f3 != 3 => (base + 25, false),
            (_, 0x07) if sew < 3 && f3 != 3 => (base + 24, false),
            (_, 0x01) if f3 != 3 => (79, false),
            (_, 0x09) => (78, false),
            (_, 0x0a) => (80, false),
            (_, 0x0b) => (81, false),
            (3 | 4, 0x25 | 0x28 | 0x29) => {
                shift = true;
                (base + [11, 13, 12][[0x25, 0x28, 0x29].iter().position(|o| *o == f6).unwrap()], false)
            }
            (_, 0x18..=0x1f) => {
                let k = f6 as usize - 0x18;
                let op = if sew < 3 {
                    35 + 10 * sew + [0, 1, 3, 2, 7, 6, 5, 4][k]
                } else {
                    match k {
                        0 | 1 => 214 + k as u32,
                        3 => 216,
                        5 => 218,
                        7 => 217,
                        _ => return false,
                    }
                };
                return self.compare(s, i, v, p, op);
            }
            _ => return false,
        };
        let vv = matches!(f3, 0 | 2);
        if !aligned(vd) || !aligned(vs2) || vv && !aligned(vs1) || p.n == 0 {
            return false;
        }
        self.masks(p, sew);
        self.guarded(p, s, i, |c| {
            if shift {
                if f3 == 3 {
                    c.c.i32(rs1 as i32);
                } else {
                    c.x(rs1);
                    c.c.op(&[WRAP]);
                }
                c.c.set(T);
            }
            let src = if shift { Src::Splat } else { c.source(vv, f3, rs1, sew) };
            for k in 0..p.n {
                c.vput(p, vd, k, |c| {
                    let (op, swap) = op;
                    if op == 0 {
                        return c.operand(src, k);
                    }
                    if swap {
                        c.operand(src, k);
                    }
                    c.vload(vs2, k);
                    if shift {
                        c.c.get(T);
                    } else if !swap {
                        c.operand(src, k);
                    }
                    simd(&mut c.c, op);
                });
            }
        });
        true
    }

    /// The second operand: a register, or a scalar that goes to a local.
    fn source(&mut self, vv: bool, f3: u32, rs1: u8, sew: u32) -> Src {
        if vv {
            return Src::Reg(rs1 as u32);
        }
        if f3 == 3 {
            let v = ((rs1 as i64) << 59 >> 59).to_le_bytes();
            self.iota(|i| v[i as usize & ((1 << sew) - 1)]);
        } else {
            self.x(rs1);
            if sew < 3 {
                self.c.op(&[WRAP]);
            }
            simd(&mut self.c, 15 + sew);
        }
        self.c.set(S);
        Src::Splat
    }

    fn operand(&mut self, src: Src, k: u32) {
        match src {
            Src::Reg(r) => self.vload(r, k),
            Src::Splat => {
                self.c.get(S);
            }
        }
    }

    fn compare(&mut self, s: i64, i: &Insn, v: Vt, p: Plan, op: u32) -> bool {
        let (rd, rs1, vs2, f3, _) = fields(i.imm as u32);
        let (vd, vv, sew) = (rd as u32, f3 == 0, v.sew);
        let group = 1u32 << v.lmul.max(0);
        let n = p.known.map(|b| b >> sew);
        // Either all bits of 64-bit words, or a single word with the rest kept.
        let whole = n.is_some_and(|n| n % 64 == 0);
        if vs2 % group != 0 || vv && rs1 as u32 % group != 0 || p.n == 0 || !whole && n.unwrap_or(v.max()) >= 64 {
            return false;
        }
        let lanes = 16 >> sew;
        self.guarded(p, s, i, |c| {
            let src = c.source(vv, f3, rs1, sew);
            let words = (p.n * lanes).div_ceil(64);
            let per = p.n.div_ceil(words);
            for word in 0..words {
                let at = offset_of!(Cpu, v) + vd as usize * VLENB + word as usize * 8;
                for k in 0..per {
                    c.vload(vs2, word * per + k);
                    c.operand(src, word * per + k);
                    simd(simd(&mut c.c, op), 100 + 32 * sew).op(&[EXT_U]);
                    if k > 0 {
                        c.c.i64((k * lanes) as i64).op(&[I64_SHL, I64_OR]);
                    }
                }
                c.c.set(C);
                if whole {
                    c.c.get(CPU).get(C).mem(I64_STORE, at);
                } else {
                    c.put_bits(at);
                }
            }
        });
        true
    }

    /// Push a word with the lowest vl bits set; vl < 64.
    fn low_bits(&mut self) {
        match self.vt.and_then(|v| v.vl) {
            Some(n) => self.c.i64((1 << n) - 1),
            None => self.c.i64(1).get(CPU).mem(I64_LOAD, offset_of!(Cpu, vl)).op(&[I64_SHL]).i64(1).op(&[I64_SUB]),
        };
    }

    /// Store the lowest vl bits of C; the others keep their value.
    fn put_bits(&mut self, at: usize) {
        self.c.get(CPU).get(CPU).mem(I64_LOAD, at).tee(B).get(B).get(C).op(&[I64_XOR]);
        self.low_bits();
        self.c.op(&[I64_AND, I64_XOR]).mem(I64_STORE, at);
    }

    fn mask_logic(&mut self, v: Vt, f6: u32, vd: u32, vs1: u32, vs2: u32) -> bool {
        if v.vl.unwrap_or(v.max()) >= 64 {
            return false;
        }
        let word = |r: u32| offset_of!(Cpu, v) + r as usize * VLENB;
        let (op, not_b, not) = match f6 {
            0x18 => (I64_AND, true, false),
            0x19 => (I64_AND, false, false),
            0x1a => (I64_OR, false, false),
            0x1b => (I64_XOR, false, false),
            0x1c => (I64_OR, true, false),
            0x1d => (I64_AND, false, true),
            0x1e => (I64_OR, false, true),
            _ => (I64_XOR, false, true),
        };
        self.c.get(CPU).mem(I64_LOAD, word(vs2)).get(CPU).mem(I64_LOAD, word(vs1));
        if not_b {
            self.c.i64(-1).op(&[I64_XOR]);
        }
        self.c.op(&[op]);
        if not {
            self.c.i64(-1).op(&[I64_XOR]);
        }
        self.c.set(C);
        self.put_bits(word(vd));
        true
    }

    /// vmv.x.s, vcpop.m, vfirst.m and vmv.s.x
    #[allow(clippy::too_many_arguments)]
    fn to_scalar(&mut self, v: Vt, f3: u32, vd: u32, vs1: u32, vs2: u32, rd: u8, rs1: u8) -> bool {
        let word = |r: u32| offset_of!(Cpu, v) + r as usize * VLENB;
        let sew = v.sew as usize;
        if f3 == 6 {
            if vs2 != 0 {
                return false;
            }
            if v.vl != Some(0) {
                let some = v.vl.is_some();
                if !some {
                    self.vl();
                    self.c.op(&[I64_EQZ, I32_EQZ, IF, VOID]);
                }
                self.c.get(CPU);
                self.x(rs1);
                self.c.mem([I64_STORE8, I64_STORE16, I64_STORE32, I64_STORE][sew], word(vd));
                if !some {
                    self.c.op(&[END]);
                }
            }
            return true;
        }
        match vs1 {
            0 => {
                self.c.get(CPU).mem([I64_LOAD8_S, I64_LOAD16_S, I64_LOAD32_S, I64_LOAD][sew], word(vs2));
            }
            16 | 17 if v.vl.unwrap_or(v.max()) < 64 => {
                self.c.get(CPU).mem(I64_LOAD, word(vs2));
                self.low_bits();
                self.c.op(&[I64_AND]);
                if vs1 == 16 {
                    self.c.op(&[I64_POPCNT]);
                } else {
                    self.c.set(C);
                    self.c.i64(-1).get(C).op(&[I64_CTZ]).get(C).op(&[I64_EQZ, SELECT]);
                }
            }
            _ => return false,
        }
        self.set_x(rd);
        true
    }
}

/// Offset of a 16-byte piece of a vector register group in `Cpu`.
fn vreg(reg: u32, k: u32) -> usize {
    offset_of!(Cpu, v) + reg as usize * VLENB + k as usize * 16
}

/// v128.load (0) or v128.store (11)
fn v128(c: &mut Code, op: u32, offset: usize) {
    simd(c, op).op(&[0]);
    leb(&mut c.0, offset as u32);
}
