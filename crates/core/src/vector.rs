//! Vector extension (V 1.0, Zvbb, Zvfhmin conversions).
//!
//! Tail and masked-off elements stay undisturbed, which every policy allows.
//! Elements are handled as zero-extended u64 in the generic paths. The shapes
//! that libc uses for memory and string functions have fast paths.

use crate::fp::{self, NV};
use crate::interp::{Cpu, VLENB};
use crate::mm::{Mm, Trap};

type R = Result<(), Trap>;
const ILL: R = Err(Trap::Ill);

/// log2(element bytes), log2(lmul) of a vtype, None if unsupported.
pub(crate) fn vtype(v: u64) -> Option<(u32, i32)> {
    let lmul = ((v & 7) as i32) << 29 >> 29;
    let sew = (v >> 3 & 7) as u32;
    if v >> 8 != 0 || lmul == -4 || sew > 3 || (lmul < 0 && sew as i32 > 3 + lmul) {
        return None;
    }
    Some((sew, lmul))
}

pub(crate) fn vlmax(sew: u32, lmul: i32) -> u64 {
    let n = (VLENB as u64) >> sew;
    if lmul >= 0 { n << lmul } else { n >> -lmul }
}

pub fn vset(c: &mut Cpu, w: u32) -> R {
    let rd = (w >> 7 & 31) as usize;
    let rs1 = (w >> 15 & 31) as usize;
    let (ty, imm_avl) = if w >> 31 == 0 {
        ((w >> 20 & 0x7ff) as u64, false)
    } else if w >> 30 == 3 {
        ((w >> 20 & 0x3ff) as u64, true)
    } else {
        (c.x[(w >> 20 & 31) as usize], false)
    };
    let Some((sew, lmul)) = vtype(ty) else {
        c.vtype = 1 << 63;
        c.vl = 0;
        if rd != 0 {
            c.x[rd] = 0;
        }
        return Ok(());
    };
    let max = vlmax(sew, lmul);
    c.vl = if imm_avl {
        (rs1 as u64).min(max)
    } else if rs1 != 0 {
        c.x[rs1].min(max)
    } else if rd != 0 {
        max
    } else {
        c.vl.min(max)
    };
    c.vtype = ty;
    c.vstart = 0;
    if rd != 0 {
        c.x[rd] = c.vl;
    }
    Ok(())
}

// --- element access ----------------------------------------------------------

#[inline(always)]
fn get(c: &Cpu, reg: usize, i: usize, sew: u32) -> u64 {
    let o = reg * VLENB + (i << sew);
    if o + (1 << sew) > c.v.len() {
        return 0;
    }
    unsafe {
        let p = c.v.as_ptr().add(o);
        match sew {
            0 => p.read() as u64,
            1 => (p as *const u16).read_unaligned() as u64,
            2 => (p as *const u32).read_unaligned() as u64,
            _ => (p as *const u64).read_unaligned(),
        }
    }
}
#[inline(always)]
fn put(c: &mut Cpu, reg: usize, i: usize, sew: u32, v: u64) {
    let o = reg * VLENB + (i << sew);
    if o + (1 << sew) > c.v.len() {
        return;
    }
    unsafe {
        let p = c.v.as_mut_ptr().add(o);
        match sew {
            0 => p.write(v as u8),
            1 => (p as *mut u16).write_unaligned(v as u16),
            2 => (p as *mut u32).write_unaligned(v as u32),
            _ => (p as *mut u64).write_unaligned(v),
        }
    }
}
#[inline(always)]
fn bit(c: &Cpu, reg: usize, i: usize) -> bool {
    c.v[reg * VLENB + i / 8] >> (i % 8) & 1 != 0
}
#[inline(always)]
fn set_bit(c: &mut Cpu, reg: usize, i: usize, v: bool) {
    let b = &mut c.v[reg * VLENB + i / 8];
    *b = (*b & !(1 << (i % 8))) | (v as u8) << (i % 8);
}
#[inline(always)]
fn sx(v: u64, sew: u32) -> i64 {
    let s = 64 - (8 << sew);
    (v << s) as i64 >> s
}
#[inline(always)]
fn zx(v: u64, sew: u32) -> u64 {
    let s = 64 - (8 << sew);
    v << s >> s
}

// --- loads and stores ----------------------------------------------------------

pub fn load_store(c: &mut Cpu, mm: &mut Mm, w: u32, store: bool) -> R {
    let vd = (w >> 7 & 31) as usize;
    let base = c.x[(w >> 15 & 31) as usize];
    let rs2 = (w >> 20 & 31) as usize;
    let vm = w >> 25 & 1 == 1;
    let mop = w >> 26 & 3;
    let nf = (w >> 29) as usize + 1;
    let eew = match w >> 12 & 7 {
        0 => 0u32,
        5 => 1,
        6 => 2,
        _ => 3,
    };
    if mop == 0 && rs2 == 8 {
        // whole registers, independent of vtype
        let n = nf * VLENB;
        if vd + nf > 32 {
            return ILL;
        }
        let r = vd * VLENB..vd * VLENB + n;
        return if store { mm.write(base, &c.v[r]) } else { mm.read(base, &mut c.v[r]) };
    }
    let Some((sew, lmul)) = vtype(c.vtype) else { return ILL };
    let mut vl = c.vl as usize;
    if mop == 0 && rs2 == 11 {
        // mask load/store
        let n = vl.div_ceil(8);
        let r = vd * VLENB..vd * VLENB + n;
        return if store { mm.write(base, &c.v[r]) } else { mm.read(base, &mut c.v[r]) };
    }
    let indexed = mop & 1 == 1;
    let dew = if indexed { sew } else { eew };
    let emul = lmul + dew as i32 - sew as i32;
    if emul > 3 {
        return ILL;
    }
    let regs = 1usize << emul.max(0);
    if vd + regs * nf > 32 {
        return ILL;
    }
    let fof = mop == 0 && rs2 == 16;
    if mop == 0 && vm && nf == 1 && !fof {
        let r = vd * VLENB..vd * VLENB + (vl << dew);
        if store { mm.write(base, &c.v[r])? } else { mm.read(base, &mut c.v[r])? }
        c.vstart = 0;
        return Ok(());
    }
    if fof && vm && nf == 1 && c.vstart == 0 {
        // Load up to the end of the page; that is enough if it is not empty.
        let room = (4096 - (base as usize & 4095)) >> dew;
        if vl == 0 {
            return Ok(());
        }
        if room > 0 {
            let p = mm.rptr(base)?;
            let n = vl.min(room);
            let o = vd * VLENB;
            unsafe { core::ptr::copy_nonoverlapping(p, c.v.as_mut_ptr().add(o), n << dew) };
            if n < vl {
                let next = base.wrapping_add((n << dew) as u64);
                let end = o + (vl << dew);
                if next & 4095 != 0 || mm.read(next, &mut c.v[o + (n << dew)..end]).is_err() {
                    vl = n;
                }
            }
            c.vl = vl as u64;
            return Ok(());
        }
    }
    let size = 1usize << dew;
    let stride = if mop == 2 { c.x[rs2] } else { (nf * size) as u64 };
    for i in c.vstart as usize..vl {
        if !vm && !bit(c, 0, i) {
            continue;
        }
        let off = if indexed { get(c, rs2, i, eew) } else { stride.wrapping_mul(i as u64) };
        for f in 0..nf {
            let a = base.wrapping_add(off).wrapping_add((f * size) as u64);
            let reg = vd + f * regs;
            let r = if store {
                mm.store_slow(a, get(c, reg, i, dew), size)
            } else {
                mm.load_slow(a, size).map(|v| put(c, reg, i, dew, v))
            };
            if let Err(t) = r {
                if fof && i > 0 {
                    c.vl = i as u64;
                    c.vstart = 0;
                    return Ok(());
                }
                c.vstart = i as u64;
                return Err(t);
            }
        }
    }
    c.vstart = 0;
    Ok(())
}

// --- arithmetic ------------------------------------------------------------------

/// Second operand: a register group or a scalar.
#[derive(Clone, Copy)]
enum Src {
    V(usize),
    X(u64),
}

struct Ctx {
    vd: usize,
    vs2: usize,
    vm: bool,
    sew: u32,
    vl: usize,
    start: usize,
}

impl Ctx {
    #[inline(always)]
    fn on(&self, c: &Cpu, i: usize) -> bool {
        self.vm || bit(c, 0, i)
    }
    /// vd[i] = f(vs2[i], src[i], vd[i]) with separate element sizes.
    #[inline(always)]
    fn map3(&self, c: &mut Cpu, d: u32, a: u32, b: u32, src: Src, f: impl Fn(u64, u64, u64) -> u64) -> R {
        for i in self.start..self.vl {
            if self.on(c, i) {
                let y = match src {
                    Src::V(r) => get(c, r, i, b),
                    Src::X(x) => x,
                };
                let v = f(get(c, self.vs2, i, a), y, get(c, self.vd, i, d));
                put(c, self.vd, i, d, v);
            }
        }
        Ok(())
    }
    #[inline(always)]
    fn map(&self, c: &mut Cpu, src: Src, f: impl Fn(u64, u64) -> u64) -> R {
        match self.sew {
            0 => self.map3(c, 0, 0, 0, src, |a, b, _| f(a, b)),
            1 => self.map3(c, 1, 1, 1, src, |a, b, _| f(a, b)),
            2 => self.map3(c, 2, 2, 2, src, |a, b, _| f(a, b)),
            _ => self.map3(c, 3, 3, 3, src, |a, b, _| f(a, b)),
        }
    }
    /// Operations that work on bytes whatever the element size is.
    #[inline(always)]
    fn bitwise(&self, c: &mut Cpu, src: Src, f: impl Fn(u64, u64) -> u64) -> R {
        if let (Src::V(r), true, 0) = (src, self.vm, self.start) {
            let bytes = self.vl << self.sew;
            if bytes % 8 == 0 {
                for i in 0..bytes / 8 {
                    let v = f(get(c, self.vs2, i, 3), get(c, r, i, 3));
                    put(c, self.vd, i, 3, v);
                }
                return Ok(());
            }
        }
        self.map(c, src, f)
    }
    /// Mask result.
    #[inline(always)]
    fn cmp(&self, c: &mut Cpu, src: Src, f: impl Fn(u64, u64) -> bool) -> R {
        let s = self.sew;
        if self.vm && self.start == 0 {
            let mut i = 0;
            while i < self.vl {
                let n = (self.vl - i).min(8);
                let mut m = 0u8;
                for k in 0..n {
                    let y = match src {
                        Src::V(r) => get(c, r, i + k, s),
                        Src::X(x) => x,
                    };
                    m |= (f(get(c, self.vs2, i + k, s), y) as u8) << k;
                }
                let b = &mut c.v[self.vd * VLENB + i / 8];
                let keep = if n == 8 { 0 } else { !0u8 << n };
                *b = (*b & keep) | m;
                i += 8;
            }
            return Ok(());
        }
        for i in self.start..self.vl {
            if self.on(c, i) {
                let y = match src {
                    Src::V(r) => get(c, r, i, s),
                    Src::X(x) => x,
                };
                let v = f(get(c, self.vs2, i, s), y);
                set_bit(c, self.vd, i, v);
            }
        }
        Ok(())
    }
    /// Reduction: vd[0] = fold(vs1[0], vs2[*]).
    #[inline(always)]
    fn red(&self, c: &mut Cpu, vs1: usize, d: u32, f: impl Fn(u64, u64) -> u64) -> R {
        if self.vl == 0 {
            return Ok(());
        }
        let mut acc = get(c, vs1, 0, d);
        for i in 0..self.vl {
            if self.on(c, i) {
                acc = f(acc, get(c, self.vs2, i, self.sew));
            }
        }
        put(c, self.vd, 0, d, acc);
        Ok(())
    }
}

/// Rounding increment for a right shift by `d` (vxrm).
fn round_inc(v: u128, d: u32, vxrm: u32) -> u128 {
    if d == 0 {
        return 0;
    }
    let lsb = v >> d & 1;
    let half = v >> (d - 1) & 1;
    let rest = v & ((1u128 << (d - 1)) - 1) != 0;
    match vxrm {
        0 => half,
        1 => (half == 1 && (rest || lsb == 1)) as u128,
        2 => 0,
        _ => (lsb == 0 && (half == 1 || rest)) as u128,
    }
}
fn rshift_u(v: u128, d: u32, rm: u32) -> u128 {
    (v >> d) + round_inc(v, d, rm)
}
fn rshift_s(v: i128, d: u32, rm: u32) -> i128 {
    (v >> d) + round_inc(v as u128, d, rm) as i128
}

pub fn arith(c: &mut Cpu, w: u32) -> R {
    let f3 = w >> 12 & 7;
    let f6 = w >> 26;
    let vs1 = (w >> 15 & 31) as usize;
    let vd = (w >> 7 & 31) as usize;
    let vs2 = (w >> 20 & 31) as usize;
    let vm = w >> 25 & 1 == 1;
    if f3 == 3 && f6 == 0x27 {
        // vmv<n>r.v does not depend on vl
        let n = (vs1 + 1) * VLENB;
        if vd * VLENB + n > c.v.len() || vs2 * VLENB + n > c.v.len() {
            return ILL;
        }
        c.v.copy_within(vs2 * VLENB..vs2 * VLENB + n, vd * VLENB);
        return Ok(());
    }
    let Some((sew, lmul)) = vtype(c.vtype) else { return ILL };
    let group = 1usize << lmul.max(0);
    if (vd | vs2) % group != 0 && group > 1 && f6 == 0x17 && f3 != 2 {
        return ILL;
    }
    let x = Ctx { vd, vs2, vm, sew, vl: c.vl as usize, start: c.vstart as usize };
    let r = match f3 {
        0 => int(c, &x, f6, Src::V(vs1), vs1, f3),
        3 => int(c, &x, f6, Src::X(zx(((vs1 as i64) << 59 >> 59) as u64, sew)), vs1, f3),
        4 => int(c, &x, f6, Src::X(zx(c.x[vs1], sew)), vs1, f3),
        2 => mul(c, &x, f6, Src::V(vs1), vs1, true),
        6 => mul(c, &x, f6, Src::X(zx(c.x[vs1], sew)), vs1, false),
        1 => float(c, &x, f6, Src::V(vs1), vs1, true),
        5 => float(c, &x, f6, Src::X(c.f[vs1]), vs1, false),
        _ => ILL,
    };
    if r.is_ok() {
        c.vstart = 0;
    }
    r
}

/// OPIVV, OPIVX, OPIVI.
fn int(c: &mut Cpu, x: &Ctx, f6: u32, src: Src, vs1: usize, f3: u32) -> R {
    let s = x.sew;
    let bits = 8u32 << s;
    let shm = bits as u64 - 1;
    let vxrm = c.vcsr >> 1 & 3;
    // Shifts and slides take the immediate unsigned.
    let usrc = if f3 == 3 { Src::X(vs1 as u64) } else { src };
    let wide = s + 1;
    match f6 {
        0x00 => x.map(c, src, |a, b| a.wrapping_add(b)),
        0x01 => x.bitwise(c, src, |a, b| a & !b),
        0x02 => x.map(c, src, |a, b| a.wrapping_sub(b)),
        0x03 => x.map(c, src, |a, b| b.wrapping_sub(a)),
        0x04 => x.map(c, src, |a, b| a.min(b)),
        0x05 => x.map(c, src, |a, b| sx(a, s).min(sx(b, s)) as u64),
        0x06 => x.map(c, src, |a, b| a.max(b)),
        0x07 => x.map(c, src, |a, b| sx(a, s).max(sx(b, s)) as u64),
        0x09 => x.bitwise(c, src, |a, b| a & b),
        0x0a => x.bitwise(c, src, |a, b| a | b),
        0x0b => x.bitwise(c, src, |a, b| a ^ b),
        0x0c => {
            let src = full_scalar(c, usrc, vs1, f3);
            gather(c, x, src, s)
        }
        0x0e if f3 == 0 => gather(c, x, src, 1),
        0x0e => {
            let Src::X(o) = full_scalar(c, usrc, vs1, f3) else { return ILL };
            for i in (o.min(x.vl as u64) as usize).max(x.start)..x.vl {
                if x.on(c, i) {
                    let v = get(c, x.vs2, i - o as usize, s);
                    put(c, x.vd, i, s, v);
                }
            }
            Ok(())
        }
        0x0f => {
            let Src::X(o) = full_scalar(c, usrc, vs1, f3) else { return ILL };
            let max = max_elems(c, s);
            for i in x.start..x.vl {
                if x.on(c, i) {
                    let j = o.saturating_add(i as u64);
                    let v = if j < max { get(c, x.vs2, j as usize, s) } else { 0 };
                    put(c, x.vd, i, s, v);
                }
            }
            Ok(())
        }
        0x10 | 0x12 => {
            for i in x.start..x.vl {
                let (a, b, k) = (get(c, x.vs2, i, s), pick(c, src, i, s), bit(c, 0, i) as u64);
                let v = if f6 == 0x10 { a.wrapping_add(b).wrapping_add(k) } else { a.wrapping_sub(b).wrapping_sub(k) };
                put(c, x.vd, i, s, v);
            }
            Ok(())
        }
        0x11 | 0x13 => {
            for i in x.start..x.vl {
                let k = (!x.vm && bit(c, 0, i)) as u128;
                let (a, b) = (get(c, x.vs2, i, s) as u128, pick(c, src, i, s) as u128);
                let v = if f6 == 0x11 { (a + b + k) >> bits != 0 } else { a < b + k };
                set_bit(c, x.vd, i, v);
            }
            Ok(())
        }
        0x14 | 0x15 => {
            // ror, rol; ror.vi has a six-bit immediate that reaches into funct6
            let src = if f3 == 3 { Src::X(vs1 as u64 | ((f6 as u64 & 1) << 5)) } else { src };
            let left = f6 == 0x15 && f3 != 3;
            x.map(c, src, |a, b| {
                let n = (b & shm) as u32;
                let n = if left { (bits - n) % bits } else { n };
                if n == 0 { a } else { (a >> n) | (a << (bits - n)) }
            })
        }
        0x17 if x.vm => splat(c, x, src),
        0x17 => {
            for i in x.start..x.vl {
                let v = if bit(c, 0, i) { pick(c, src, i, s) } else { get(c, x.vs2, i, s) };
                put(c, x.vd, i, s, v);
            }
            Ok(())
        }
        0x18 => x.cmp(c, src, |a, b| a == b),
        0x19 => x.cmp(c, src, |a, b| a != b),
        0x1a => x.cmp(c, src, |a, b| a < b),
        0x1b => x.cmp(c, src, |a, b| sx(a, s) < sx(b, s)),
        0x1c => x.cmp(c, src, |a, b| a <= b),
        0x1d => x.cmp(c, src, |a, b| sx(a, s) <= sx(b, s)),
        0x1e => x.cmp(c, src, |a, b| a > b),
        0x1f => x.cmp(c, src, |a, b| sx(a, s) > sx(b, s)),
        0x20 => x.map(c, src, |a, b| (a as u128 + b as u128).min(zx(!0, s) as u128) as u64),
        0x22 => x.map(c, src, |a, b| a.saturating_sub(b)),
        0x21 | 0x23 => {
            let (lo, hi) = (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1);
            let sub = f6 == 0x23;
            x.map(c, src, |a, b| {
                let (a, b) = (sx(a, s) as i128, sx(b, s) as i128);
                (if sub { a - b } else { a + b }).clamp(lo, hi) as u64
            })
        }
        0x25 => x.map(c, usrc, |a, b| a << (b & shm)),
        0x27 => {
            let hi = (1i128 << (bits - 1)) - 1;
            x.map(c, src, |a, b| rshift_s(sx(a, s) as i128 * sx(b, s) as i128, bits - 1, vxrm).min(hi) as u64)
        }
        0x28 => x.map(c, usrc, |a, b| a >> (b & shm)),
        0x29 => x.map(c, usrc, |a, b| (sx(a, s) >> (b & shm)) as u64),
        0x2a => x.map(c, usrc, |a, b| rshift_u(a as u128, (b & shm) as u32, vxrm) as u64),
        0x2b => x.map(c, usrc, |a, b| rshift_s(sx(a, s) as i128, (b & shm) as u32, vxrm) as u64),
        0x2c..=0x2f if s < 3 => {
            let m = bits as u64 * 2 - 1;
            let (lo, hi) = (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1);
            let um = zx(!0, s) as u128;
            x.map3(c, s, wide, s, usrc, |a, b, _| match f6 {
                0x2c => a >> (b & m),
                0x2d => (sx(a, wide) >> (b & m)) as u64,
                0x2e => rshift_u(a as u128, (b & m) as u32, vxrm).min(um) as u64,
                _ => rshift_s(sx(a, wide) as i128, (b & m) as u32, vxrm).clamp(lo, hi) as u64,
            })
        }
        0x30 if s < 3 => x.red(c, vs1, wide, |a, b| a.wrapping_add(b)),
        0x31 if s < 3 => x.red(c, vs1, wide, |a, b| a.wrapping_add(sx(b, s) as u64)),
        0x35 if s < 3 => x.map3(c, wide, s, s, usrc, |a, b, _| a << (b & (bits as u64 * 2 - 1))),
        _ => ILL,
    }
}

fn pick(c: &Cpu, src: Src, i: usize, s: u32) -> u64 {
    match src {
        Src::V(r) => get(c, r, i, s),
        Src::X(v) => v,
    }
}

/// Slide offsets use the whole register, not its low SEW bits.
fn full_scalar(c: &Cpu, src: Src, rs1: usize, f3: u32) -> Src {
    if f3 == 4 { Src::X(c.x[rs1]) } else { src }
}

fn max_elems(c: &Cpu, s: u32) -> u64 {
    vtype(c.vtype).map_or(0, |(_, l)| vlmax(s, l))
}

fn splat(c: &mut Cpu, x: &Ctx, src: Src) -> R {
    let (o, n) = (x.vd * VLENB, x.vl << x.sew);
    if o + n > c.v.len() {
        return ILL;
    }
    match src {
        Src::V(r) => c.v.copy_within(r * VLENB..r * VLENB + n, o),
        Src::X(v) => match x.sew {
            0 => c.v[o..o + n].fill(v as u8),
            1 => c.v[o..o + n].chunks_exact_mut(2).for_each(|p| p.copy_from_slice(&(v as u16).to_le_bytes())),
            2 => c.v[o..o + n].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&(v as u32).to_le_bytes())),
            _ => c.v[o..o + n].chunks_exact_mut(8).for_each(|p| p.copy_from_slice(&v.to_le_bytes())),
        },
    }
    Ok(())
}

fn gather(c: &mut Cpu, x: &Ctx, src: Src, idx: u32) -> R {
    let max = max_elems(c, x.sew);
    for i in x.start..x.vl {
        if x.on(c, i) {
            let j = pick(c, src, i, idx);
            let v = if j < max { get(c, x.vs2, j as usize, x.sew) } else { 0 };
            put(c, x.vd, i, x.sew, v);
        }
    }
    Ok(())
}

/// OPMVV, OPMVX.
fn mul(c: &mut Cpu, x: &Ctx, f6: u32, src: Src, vs1: usize, vv: bool) -> R {
    let s = x.sew;
    let bits = 8u32 << s;
    let wide = s + 1;
    let vxrm = c.vcsr >> 1 & 3;
    let rd = x.vd;
    match f6 {
        0x00 if vv => x.red(c, vs1, s, |a, b| a.wrapping_add(b)),
        0x01 if vv => x.red(c, vs1, s, |a, b| a & b),
        0x02 if vv => x.red(c, vs1, s, |a, b| a | b),
        0x03 if vv => x.red(c, vs1, s, |a, b| a ^ b),
        0x04 if vv => x.red(c, vs1, s, |a, b| a.min(b)),
        0x05 if vv => x.red(c, vs1, s, |a, b| sx(a, s).min(sx(b, s)) as u64),
        0x06 if vv => x.red(c, vs1, s, |a, b| a.max(b)),
        0x07 if vv => x.red(c, vs1, s, |a, b| sx(a, s).max(sx(b, s)) as u64),
        0x08 => x.map(c, src, |a, b| rshift_u(a as u128 + b as u128, 1, vxrm) as u64),
        0x09 => x.map(c, src, |a, b| rshift_s(sx(a, s) as i128 + sx(b, s) as i128, 1, vxrm) as u64),
        0x0a => x.map(c, src, |a, b| rshift_s(a as i128 - b as i128, 1, vxrm) as u64),
        0x0b => x.map(c, src, |a, b| rshift_s(sx(a, s) as i128 - sx(b, s) as i128, 1, vxrm) as u64),
        0x0e | 0x0f if !vv => {
            let Src::X(v) = src else { return ILL };
            slide1(c, x, v, f6 == 0x0e)
        }
        0x10 if vv => {
            let v = match vs1 {
                0 => sx(get(c, x.vs2, 0, s), s) as u64,
                16 => (0..x.vl).filter(|i| bit(c, x.vs2, *i) && x.on(c, *i)).count() as u64,
                17 => first(c, x).map_or(u64::MAX, |i| i as u64),
                _ => return ILL,
            };
            if rd != 0 {
                c.x[rd] = v;
            }
            Ok(())
        }
        0x10 => {
            if x.vl > x.start {
                let Src::X(v) = src else { return ILL };
                put(c, rd, 0, s, v);
            }
            Ok(())
        }
        0x12 if vv => match vs1 {
            2..=7 => {
                let k = 4 - (vs1 as u32 >> 1);
                if k > s {
                    return ILL;
                }
                let n = s - k;
                if vs1 & 1 == 0 {
                    x.map3(c, s, n, s, Src::X(0), |a, _, _| a)
                } else {
                    x.map3(c, s, n, s, Src::X(0), |a, _, _| sx(a, n) as u64)
                }
            }
            8 => x.bitwise(c, src, |a, _| a.reverse_bits().swap_bytes()),
            9 => x.map(c, src, |a, _| a.swap_bytes() >> (64 - bits)),
            10 => x.map(c, src, |a, _| a.reverse_bits() >> (64 - bits)),
            12 => x.map(c, src, |a, _| (a.leading_zeros() - (64 - bits)) as u64),
            13 => x.map(c, src, |a, _| a.trailing_zeros().min(bits) as u64),
            14 => x.map(c, src, |a, _| a.count_ones() as u64),
            _ => ILL,
        },
        0x14 if vv => match vs1 {
            1..=3 => {
                let f = first(c, x).unwrap_or(usize::MAX);
                for i in 0..x.vl {
                    if x.on(c, i) {
                        let v = match vs1 {
                            1 => i < f,
                            2 => i == f,
                            _ => i <= f,
                        };
                        set_bit(c, rd, i, v);
                    }
                }
                Ok(())
            }
            16 => {
                let mut n = 0;
                for i in 0..x.vl {
                    if x.on(c, i) {
                        let b = bit(c, x.vs2, i);
                        put(c, rd, i, s, n);
                        n += b as u64;
                    }
                }
                Ok(())
            }
            17 => {
                for i in x.start..x.vl {
                    if x.on(c, i) {
                        put(c, rd, i, s, i as u64);
                    }
                }
                Ok(())
            }
            _ => ILL,
        },
        0x17 if vv => {
            let mut n = 0;
            for i in 0..x.vl {
                if bit(c, vs1, i) {
                    let v = get(c, x.vs2, i, s);
                    put(c, rd, n, s, v);
                    n += 1;
                }
            }
            Ok(())
        }
        0x18..=0x1f if vv => {
            let f = |a: u8, b: u8| match f6 {
                0x18 => a & !b,
                0x19 => a & b,
                0x1a => a | b,
                0x1b => a ^ b,
                0x1c => a | !b,
                0x1d => !(a & b),
                0x1e => !(a | b),
                _ => !(a ^ b),
            };
            for k in 0..x.vl.div_ceil(8) {
                let n = x.vl - k * 8;
                let keep = if n >= 8 { 0 } else { !0u8 << n };
                let v = f(c.v[x.vs2 * VLENB + k], c.v[vs1 * VLENB + k]);
                let d = &mut c.v[rd * VLENB + k];
                *d = (*d & keep) | (v & !keep);
            }
            Ok(())
        }
        0x20 => x.map(c, src, |a, b| a.checked_div(b).unwrap_or(!0)),
        0x21 => x.map(c, src, |a, b| if b == 0 { !0 } else { sx(a, s).wrapping_div(sx(b, s)) as u64 }),
        0x22 => x.map(c, src, |a, b| a.checked_rem(b).unwrap_or(a)),
        0x23 => x.map(c, src, |a, b| if b == 0 { a } else { sx(a, s).wrapping_rem(sx(b, s)) as u64 }),
        0x24 => x.map(c, src, |a, b| ((a as u128 * b as u128) >> bits) as u64),
        0x25 => x.map(c, src, |a, b| a.wrapping_mul(b)),
        0x26 => x.map(c, src, |a, b| ((sx(a, s) as i128 * b as i128) >> bits) as u64),
        0x27 => x.map(c, src, |a, b| ((sx(a, s) as i128 * sx(b, s) as i128) >> bits) as u64),
        0x29 => x.map3(c, s, s, s, src, |a, b, d| b.wrapping_mul(d).wrapping_add(a)),
        0x2b => x.map3(c, s, s, s, src, |a, b, d| a.wrapping_sub(b.wrapping_mul(d))),
        0x2d => x.map3(c, s, s, s, src, |a, b, d| d.wrapping_add(a.wrapping_mul(b))),
        0x2f => x.map3(c, s, s, s, src, |a, b, d| d.wrapping_sub(a.wrapping_mul(b))),
        0x30..=0x37 if s < 3 => {
            let a_wide = f6 >= 0x34;
            let signed = f6 & 1 == 1;
            let sub = f6 & 2 != 0;
            x.map3(c, wide, if a_wide { wide } else { s }, s, src, |a, b, _| {
                let a = if signed && !a_wide { sx(a, s) as u64 } else { a };
                let b = if signed { sx(b, s) as u64 } else { b };
                if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) }
            })
        }
        0x38..=0x3f if s < 3 && f6 != 0x39 => {
            // which operands are signed: (vs2, src)
            let (sa, sb) = match f6 {
                0x38 | 0x3c => (false, false),
                0x3a => (true, false),
                0x3b | 0x3d => (true, true),
                0x3e => (true, false),
                _ => (false, true),
            };
            let acc = f6 >= 0x3c;
            x.map3(c, wide, s, s, src, |a, b, d| {
                let a = if sa { sx(a, s) as u64 } else { a };
                let b = if sb { sx(b, s) as u64 } else { b };
                a.wrapping_mul(b).wrapping_add(if acc { d } else { 0 })
            })
        }
        _ => ILL,
    }
}

/// Index of the first active set bit of vs2.
fn first(c: &Cpu, x: &Ctx) -> Option<usize> {
    let mut i = 0;
    while i < x.vl {
        let mut m = c.v[x.vs2 * VLENB + i / 8];
        if !x.vm {
            m &= c.v[i / 8];
        }
        if m != 0 {
            let k = i + m.trailing_zeros() as usize;
            return (k < x.vl).then_some(k);
        }
        i += 8;
    }
    None
}

fn slide1(c: &mut Cpu, x: &Ctx, v: u64, up: bool) -> R {
    let s = x.sew;
    for i in x.start..x.vl {
        if x.on(c, i) {
            let e = if up {
                if i == 0 { v } else { get(c, x.vs2, i - 1, s) }
            } else if i == x.vl - 1 {
                v
            } else {
                get(c, x.vs2, i + 1, s)
            };
            put(c, x.vd, i, s, e);
        }
    }
    Ok(())
}

// --- floating point ------------------------------------------------------------

#[inline(always)]
fn f_of(v: u64, s: u32) -> f64 {
    match s {
        1 => fp::h_to_f64(v as u16),
        2 => f32::from_bits(v as u32) as f64,
        _ => f64::from_bits(v),
    }
}
#[inline(always)]
fn to_f(v: f64, s: u32) -> u64 {
    match s {
        1 => fp::f64_to_h(v) as u64,
        2 => if v.is_nan() { 0x7fc0_0000 } else { (v as f32).to_bits() as u64 },
        _ => if v.is_nan() { 0x7ff8_0000_0000_0000 } else { v.to_bits() },
    }
}
fn fma(a: f64, b: f64, d: f64, s: u32) -> f64 {
    if s == 2 { (a as f32).mul_add(b as f32, d as f32) as f64 } else { a.mul_add(b, d) }
}

/// Integer to float with one rounding step.
fn from_int(v: u64, s: u32, signed: bool, d: u32) -> u64 {
    match (d, signed) {
        (2, true) => (sx(v, s) as f32).to_bits() as u64,
        (2, false) => (v as f32).to_bits() as u64,
        (_, true) => to_f(sx(v, s) as f64, d),
        (_, false) => to_f(v as f64, d),
    }
}

/// Float to integer of 2^d bytes, saturating.
fn to_int(v: f64, d: u32, signed: bool, rm: u32, flags: &mut u32) -> u64 {
    let r = fp::round_mode(v, rm);
    if d == 3 {
        return fp::to_int(v, if signed { 2 } else { 3 }, rm, flags);
    }
    let bits = 8u32 << d;
    let (lo, hi) = if signed {
        (-((1i64 << (bits - 1)) as f64), ((1i64 << (bits - 1)) - 1) as f64)
    } else {
        (0.0, ((1u64 << bits) - 1) as f64)
    };
    if v.is_nan() {
        *flags |= NV;
        return hi as i64 as u64;
    }
    if r < lo || r > hi {
        *flags |= NV;
    }
    r.clamp(lo, hi) as i64 as u64
}

/// OPFVV, OPFVF.
fn float(c: &mut Cpu, x: &Ctx, f6: u32, src: Src, vs1: usize, vv: bool) -> R {
    let s = x.sew;
    if s == 0 {
        // Only the widening int8 -> fp16 conversions would be valid here.
        return ILL;
    }
    let src = match src {
        Src::X(v) => Src::X(match s {
            1 => if v >> 16 == 0xffff_ffff_ffff { v & 0xffff } else { 0x7e00 },
            2 => fp::unbox_s(v) as u64,
            _ => v,
        }),
        v => v,
    };
    let rm = c.fcsr >> 5 & 7;
    let fmt = if s == 3 { 1 } else { 0 };
    let sign = 1u64 << ((8 << s) - 1);
    let wide = s + 1;
    let wok = s < 3;
    let op = |k: u32| move |a: u64, b: u64| to_f(fp::arith(fmt, f_of(a, s), f_of(b, s), k), s);
    // Zvfhmin: half precision has only f16 <-> f32 conversions.
    if s == 1 && !(f6 == 0x12 && vv && matches!(vs1, 12 | 20)) {
        return ILL;
    }
    match f6 {
        0x00 => x.map(c, src, op(0)),
        0x02 => x.map(c, src, op(1)),
        0x27 => x.map(c, src, |a, b| op(1)(b, a)),
        0x24 => x.map(c, src, op(2)),
        0x20 => x.map(c, src, op(3)),
        0x21 => x.map(c, src, |a, b| op(3)(b, a)),
        0x01 | 0x03 if vv => x.red(c, vs1, s, op(0)),
        0x04 => x.map(c, src, |a, b| to_f(fp::min_max(f_of(a, s), f_of(b, s), false), s)),
        0x06 => x.map(c, src, |a, b| to_f(fp::min_max(f_of(a, s), f_of(b, s), true), s)),
        0x05 if vv => x.red(c, vs1, s, |a, b| to_f(fp::min_max(f_of(a, s), f_of(b, s), false), s)),
        0x07 if vv => x.red(c, vs1, s, |a, b| to_f(fp::min_max(f_of(a, s), f_of(b, s), true), s)),
        0x08 => x.map(c, src, |a, b| (a & !sign) | (b & sign)),
        0x09 => x.map(c, src, |a, b| (a & !sign) | (!b & sign)),
        0x0a => x.map(c, src, |a, b| a ^ (b & sign)),
        0x0e | 0x0f if !vv => {
            let Src::X(v) = src else { return ILL };
            slide1(c, x, v, f6 == 0x0e)
        }
        0x10 if vv && vs1 == 0 => {
            let v = get(c, x.vs2, 0, s);
            c.f[x.vd] = if s == 2 { fp::box_s(v as u32) } else { v };
            Ok(())
        }
        0x10 if !vv => {
            if x.vl > x.start {
                let Src::X(v) = src else { return ILL };
                put(c, x.vd, 0, s, v);
            }
            Ok(())
        }
        0x17 if !vv && x.vm => splat(c, x, src),
        0x17 if !vv => {
            for i in x.start..x.vl {
                let v = if bit(c, 0, i) { pick(c, src, i, s) } else { get(c, x.vs2, i, s) };
                put(c, x.vd, i, s, v);
            }
            Ok(())
        }
        0x18 => x.cmp(c, src, |a, b| f_of(a, s) == f_of(b, s)),
        0x19 => x.cmp(c, src, |a, b| f_of(a, s) <= f_of(b, s)),
        0x1b => x.cmp(c, src, |a, b| f_of(a, s) < f_of(b, s)),
        0x1c => x.cmp(c, src, |a, b| f_of(a, s) != f_of(b, s)),
        0x1d => x.cmp(c, src, |a, b| f_of(a, s) > f_of(b, s)),
        0x1f => x.cmp(c, src, |a, b| f_of(a, s) >= f_of(b, s)),
        0x12 if vv => {
            let mut fl = c.fcsr;
            let (kind, form) = (vs1 & 7, vs1 >> 3);
            let (ds, ss) = match form {
                0 => (s, s),
                1 if wok => (wide, s),
                2 if wok => (s, wide),
                _ => return ILL,
            };
            for i in x.start..x.vl {
                if !x.on(c, i) {
                    continue;
                }
                let a = get(c, x.vs2, i, ss);
                let v = match kind {
                    0 | 1 => to_int(f_of(a, ss), ds, kind == 1, rm, &mut fl),
                    2 | 3 => from_int(a, ss, kind == 3, ds),
                    4 | 5 if form > 0 => to_f(f_of(a, ss), ds),
                    6 | 7 => to_int(f_of(a, ss), ds, kind == 7, 1, &mut fl),
                    _ => return ILL,
                };
                put(c, x.vd, i, ds, v);
            }
            c.fcsr = fl;
            Ok(())
        }
        0x13 if vv => match vs1 {
            0 if s == 2 => x.map(c, src, |a, _| to_f((f_of(a, 2) as f32).sqrt() as f64, 2)),
            0 => x.map(c, src, |a, _| to_f(f_of(a, s).sqrt(), s)),
            // Estimates: round the exact value to seven significant bits
            4 => x.map(c, src, |a, _| to_f(est7(1.0 / f_of(a, s).sqrt()), s)),
            5 => x.map(c, src, |a, _| to_f(est7(1.0 / f_of(a, s)), s)),
            16 => x.map(c, src, |a, _| {
                let v = f_of(a, s);
                let (q, sub) = if s == 2 {
                    (a >> 22 & 1 == 1, f32::from_bits(a as u32).is_subnormal())
                } else {
                    (a >> 51 & 1 == 1, v.is_subnormal())
                };
                fp::classify(a & sign != 0, v.is_infinite(), v.is_nan(), q, v == 0.0, sub)
            }),
            _ => ILL,
        },
        0x28..=0x2f => {
            let neg_d = matches!(f6 & 3, 1 | 2);
            let neg_m = matches!(f6 & 3, 1 | 3);
            let macc = f6 >= 0x2c;
            x.map3(c, s, s, s, src, |a, b, d| {
                let (a, b, d) = (f_of(a, s), f_of(b, s), f_of(d, s));
                let (m1, m2, add) = if macc { (a, b, d) } else { (d, b, a) };
                to_f(fma(if neg_m { -m1 } else { m1 }, m2, if neg_d { -add } else { add }, s), s)
            })
        }
        0x30 | 0x32 | 0x34 | 0x36 if wok => {
            let aw = if f6 >= 0x34 { wide } else { s };
            let sub = f6 & 2 != 0;
            x.map3(c, wide, aw, s, src, |a, b, _| {
                let (a, b) = (f_of(a, aw), f_of(b, s));
                to_f(if sub { a - b } else { a + b }, wide)
            })
        }
        0x31 | 0x33 if vv && wok => x.red(c, vs1, wide, |a, b| to_f(f_of(a, wide) + f_of(b, s), wide)),
        0x38 if wok => x.map3(c, wide, s, s, src, |a, b, _| to_f(f_of(a, s) * f_of(b, s), wide)),
        0x3c..=0x3f if wok => {
            let neg_d = matches!(f6 & 3, 1 | 2);
            let neg_m = matches!(f6 & 3, 1 | 3);
            x.map3(c, wide, s, s, src, |a, b, d| {
                let (a, b, d) = (f_of(a, s), f_of(b, s), f_of(d, wide));
                to_f(fma(if neg_m { -a } else { a }, b, if neg_d { -d } else { d }, wide), wide)
            })
        }
        _ => ILL,
    }
}

fn est7(v: f64) -> f64 {
    if !v.is_finite() || v == 0.0 {
        return v;
    }
    let b = v.to_bits();
    f64::from_bits(b & !((1u64 << 45) - 1))
}
