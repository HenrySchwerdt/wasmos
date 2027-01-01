//! Less frequent scalar instructions: floating point, atomics, CSRs, cache ops.
//!
//! Arithmetic always rounds to nearest-even (WebAssembly has no other mode);
//! conversions honour the rounding mode. Only the NV and DZ flags are tracked.

use crate::interp::{Cpu, VLENB};
use crate::mm::{Mm, Trap};

pub const NV: u32 = 0x10;
pub const DZ: u32 = 0x08;

type R = Result<(), Trap>;

#[inline(always)]
pub fn box_s(v: u32) -> u64 {
    v as u64 | 0xffff_ffff_0000_0000
}
#[inline(always)]
pub fn unbox_s(v: u64) -> u32 {
    if v >> 32 == 0xffff_ffff { v as u32 } else { 0x7fc0_0000 }
}
fn box_h(v: u16) -> u64 {
    v as u64 | 0xffff_ffff_ffff_0000
}
fn unbox_h(v: u64) -> u16 {
    if v >> 16 == 0xffff_ffff_ffff { v as u16 } else { 0x7e00 }
}

pub fn h_to_f64(h: u16) -> f64 {
    let s = if h >> 15 == 1 { -1.0 } else { 1.0 };
    let (e, m) = ((h >> 10) & 31, (h & 1023) as f64);
    match e {
        0 => s * m * 2f64.powi(-24),
        31 if m == 0.0 => s * f64::INFINITY,
        31 => f64::NAN,
        _ => s * (1.0 + m / 1024.0) * 2f64.powi(e as i32 - 15),
    }
}

pub fn f64_to_h(v: f64) -> u16 {
    if v.is_nan() {
        return 0x7e00;
    }
    let s = if v.is_sign_negative() { 0x8000 } else { 0 };
    let a = v.abs();
    if a >= 65520.0 {
        return s | 0x7c00;
    }
    if a < 2f64.powi(-14) {
        return s | (a * 2f64.powi(24)).round_ties_even() as u16;
    }
    let e = ((a.to_bits() >> 52) as i32) - 1023;
    let m = (a / 2f64.powi(e) * 1024.0).round_ties_even() as u32;
    // A carry out of the mantissa correctly bumps the exponent.
    s | (((e + 15) as u32 * 1024) + (m - 1024)) as u16
}

pub fn round_mode(v: f64, rm: u32) -> f64 {
    match rm {
        0 => v.round_ties_even(),
        1 => v.trunc(),
        2 => v.floor(),
        3 => v.ceil(),
        _ => v.round(),
    }
}

/// Convert to an integer type given by its index: 0 w, 1 wu, 2 l, 3 lu.
pub fn to_int(v: f64, ty: u32, rm: u32, flags: &mut u32) -> u64 {
    let r = round_mode(v, rm);
    let (lo, hi): (f64, f64) = match ty {
        0 => (-2147483648.0, 2147483648.0),
        1 => (0.0, 4294967296.0),
        2 => (-9223372036854775808.0, 9223372036854775808.0),
        _ => (0.0, 18446744073709551616.0),
    };
    if v.is_nan() || r < lo || r >= hi {
        *flags |= NV;
    }
    // `as` saturates; NaN must give the maximum.
    match ty {
        0 => (if v.is_nan() { i32::MAX } else { r as i32 }) as i64 as u64,
        1 => (if v.is_nan() { u32::MAX } else { r as u32 }) as i32 as i64 as u64,
        2 => (if v.is_nan() { i64::MAX } else { r as i64 }) as u64,
        _ => if v.is_nan() { u64::MAX } else { r as u64 },
    }
}

pub fn classify(neg: bool, inf: bool, nan: bool, quiet: bool, zero: bool, sub: bool) -> u64 {
    if nan {
        return if quiet { 1 << 9 } else { 1 << 8 };
    }
    let k = if inf { 0 } else if zero { 3 } else if sub { 2 } else { 1 };
    1 << if neg { k } else { 7 - k }
}

pub fn min_max(a: f64, b: f64, max: bool) -> f64 {
    if a.is_nan() {
        return if b.is_nan() { f64::NAN } else { b };
    }
    if b.is_nan() {
        return a;
    }
    let a_first = if a == b { a.is_sign_negative() } else { a < b };
    if a_first != max { a } else { b }
}

const fn p2(e: i32) -> f64 {
    f64::from_bits(((1023 + e) as u64) << 52)
}
/// Zfa `fli` constants.
#[rustfmt::skip]
const FLI: [f64; 32] = [
    -1.0, f64::NAN /* minimum normal, set per format */, p2(-16), p2(-15), p2(-8), p2(-7), 0.0625, 0.125,
    0.25, 0.3125, 0.375, 0.4375, 0.5, 0.625, 0.75, 0.875,
    1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0,
    8.0, 16.0, 128.0, 256.0, 32768.0, 65536.0, f64::INFINITY, f64::NAN,
];

pub fn exec(c: &mut Cpu, mm: &mut Mm, w: u32) -> R {
    let rd = (w >> 7 & 31) as usize;
    let rs1 = (w >> 15 & 31) as usize;
    let rs2 = (w >> 20 & 31) as usize;
    let f3 = w >> 12 & 7;
    let opc = w >> 2 & 31;
    let fmt = w >> 25 & 3;

    if opc == 0b00001 || opc == 0b01001 {
        // flh / fsh
        if opc == 1 {
            let a = c.x[rs1].wrapping_add(((w as i32) >> 20) as i64 as u64);
            c.f[rd] = box_h(mm.load_slow(a, 2)? as u16);
        } else {
            let imm = (((w as i32) >> 25) << 5) | rd as i32;
            mm.store_slow(c.x[rs1].wrapping_add(imm as i64 as u64), c.f[rs2], 2)?;
        }
        return Ok(());
    }

    let get = |c: &Cpu, r: usize| -> f64 {
        match fmt {
            0 => f32::from_bits(unbox_s(c.f[r])) as f64,
            1 => f64::from_bits(c.f[r]),
            _ => h_to_f64(unbox_h(c.f[r])),
        }
    };
    let put = |c: &mut Cpu, v: f64| {
        c.f[rd] = match fmt {
            0 => box_s(if v.is_nan() { 0x7fc0_0000 } else { (v as f32).to_bits() }),
            1 => if v.is_nan() { 0x7ff8_0000_0000_0000 } else { v.to_bits() },
            _ => box_h(f64_to_h(v)),
        }
    };
    let rm = if f3 == 7 { c.fcsr >> 5 & 7 } else { f3 };
    let setx = |c: &mut Cpu, v: u64| if rd != 0 { c.x[rd] = v };

    if opc & 0b11100 == 0b10000 {
        // fused multiply-add
        let rs3 = (w >> 27) as usize;
        let neg_mul = opc & 2 != 0;
        // fmadd 00, fmsub 01, fnmsub 10, fnmadd 11
        let neg_add = matches!(opc & 3, 1 | 3);
        match fmt {
            0 => {
                let g = |r: usize| f32::from_bits(unbox_s(c.f[r]));
                let a = if neg_mul { -g(rs1) } else { g(rs1) };
                let d = if neg_add { -g(rs3) } else { g(rs3) };
                let r = a.mul_add(g(rs2), d);
                c.f[rd] = box_s(if r.is_nan() { 0x7fc0_0000 } else { r.to_bits() });
            }
            1 => {
                let g = |r: usize| f64::from_bits(c.f[r]);
                let a = if neg_mul { -g(rs1) } else { g(rs1) };
                let d = if neg_add { -g(rs3) } else { g(rs3) };
                let r = a.mul_add(g(rs2), d);
                put(c, r);
            }
            _ => return Err(Trap::Ill),
        }
        return Ok(());
    }

    // Zfhmin only has conversions and moves for half precision.
    match w >> 27 {
        0x00 if fmt < 2 => { let v = arith(fmt, get(c, rs1), get(c, rs2), 0); put(c, v) }
        0x01 if fmt < 2 => { let v = arith(fmt, get(c, rs1), get(c, rs2), 1); put(c, v) }
        0x02 if fmt < 2 => { let v = arith(fmt, get(c, rs1), get(c, rs2), 2); put(c, v) }
        0x03 if fmt < 2 => { let v = arith(fmt, get(c, rs1), get(c, rs2), 3); put(c, v) }
        0x0b if fmt < 2 => {
            let a = get(c, rs1);
            if a < 0.0 {
                c.fcsr |= NV;
            }
            let v = if fmt == 0 { (a as f32).sqrt() as f64 } else { a.sqrt() };
            put(c, v);
        }
        0x04 => {
            // sign injection works on the raw bits
            let (a, b, sbit) = match fmt {
                0 => (unbox_s(c.f[rs1]) as u64, unbox_s(c.f[rs2]) as u64, 1u64 << 31),
                1 => (c.f[rs1], c.f[rs2], 1 << 63),
                _ => return Err(Trap::Ill),
            };
            let s = match f3 {
                0 => b & sbit,
                1 => !b & sbit,
                2 => (a ^ b) & sbit,
                _ => return Err(Trap::Ill),
            };
            let v = (a & !sbit) | s;
            c.f[rd] = if fmt == 0 { box_s(v as u32) } else { v };
        }
        0x05 if fmt < 2 => {
            let (a, b) = (get(c, rs1), get(c, rs2));
            let v = match f3 {
                0 | 1 => min_max(a, b, f3 == 1),
                // fminm / fmaxm propagate NaN
                2 | 3 => if a.is_nan() || b.is_nan() { f64::NAN } else { min_max(a, b, f3 == 3) },
                _ => return Err(Trap::Ill),
            };
            put(c, v);
        }
        0x08 => {
            // float to float
            match rs2 {
                0 | 1 | 2 => {
                    let v = match rs2 {
                        0 => f32::from_bits(unbox_s(c.f[rs1])) as f64,
                        1 => f64::from_bits(c.f[rs1]),
                        _ => h_to_f64(unbox_h(c.f[rs1])),
                    };
                    put(c, v);
                }
                4 | 5 => {
                    let v = get(c, rs1);
                    let r = if v.is_finite() { round_mode(v, rm).copysign(v) } else { v };
                    put(c, r);
                }
                _ => return Err(Trap::Ill),
            }
        }
        0x14 => {
            let (a, b) = (get(c, rs1), get(c, rs2));
            let nan = a.is_nan() || b.is_nan();
            let v = match f3 {
                0 | 4 => a <= b,
                1 | 5 => a < b,
                2 => a == b,
                _ => return Err(Trap::Ill),
            };
            if nan && f3 < 2 {
                c.fcsr |= NV;
            }
            setx(c, v as u64);
        }
        0x18 => {
            if rs2 == 8 {
                // fcvtmod.w.d
                let v = f64::from_bits(c.f[rs1]);
                let r = if v.is_finite() {
                    let m = v.trunc() % 4294967296.0;
                    m as i64 as i32
                } else { 0 };
                setx(c, r as i64 as u64);
                return Ok(());
            }
            let v = get(c, rs1);
            let mut fl = c.fcsr;
            let r = to_int(v, rs2 as u32 & 3, rm, &mut fl);
            c.fcsr = fl;
            setx(c, r);
        }
        0x1a => {
            let x = c.x[rs1];
            if fmt == 0 {
                // one rounding step only
                let v = match rs2 {
                    0 => x as i32 as f32,
                    1 => x as u32 as f32,
                    2 => x as i64 as f32,
                    _ => x as f32,
                };
                c.f[rd] = box_s(v.to_bits());
            } else {
                let v = match rs2 {
                    0 => x as i32 as f64,
                    1 => x as u32 as f64,
                    2 => x as i64 as f64,
                    _ => x as f64,
                };
                put(c, v);
            }
        }
        0x1c => match (f3, fmt) {
            (0, 0) => setx(c, c.f[rs1] as i32 as i64 as u64),
            (0, 1) => setx(c, c.f[rs1]),
            (0, 2) => setx(c, c.f[rs1] as i16 as i64 as u64),
            (1, 0) => {
                let v = f32::from_bits(unbox_s(c.f[rs1]));
                let q = v.to_bits() >> 22 & 1 == 1;
                setx(c, classify(v.is_sign_negative(), v.is_infinite(), v.is_nan(), q, v == 0.0, v.is_subnormal()));
            }
            (1, 1) => {
                let v = f64::from_bits(c.f[rs1]);
                let q = v.to_bits() >> 51 & 1 == 1;
                setx(c, classify(v.is_sign_negative(), v.is_infinite(), v.is_nan(), q, v == 0.0, v.is_subnormal()));
            }
            _ => return Err(Trap::Ill),
        },
        0x1e => match rs2 {
            0 => {
                c.f[rd] = match fmt {
                    0 => box_s(c.x[rs1] as u32),
                    1 => c.x[rs1],
                    _ => box_h(c.x[rs1] as u16),
                }
            }
            1 => {
                let v = match (rs1, fmt) {
                    (1, 0) => f32::MIN_POSITIVE as f64,
                    (1, 1) => f64::MIN_POSITIVE,
                    (1, _) => p2(-14),
                    _ => FLI[rs1],
                };
                put(c, v);
            }
            _ => return Err(Trap::Ill),
        },
        _ => return Err(Trap::Ill),
    }
    Ok(())
}

/// Basic operation in the right precision.
pub fn arith(fmt: u32, a: f64, b: f64, op: u32) -> f64 {
    if fmt == 0 {
        let (a, b) = (a as f32, b as f32);
        (match op {
            0 => a + b,
            1 => a - b,
            2 => a * b,
            _ => a / b,
        }) as f64
    } else {
        match op {
            0 => a + b,
            1 => a - b,
            2 => a * b,
            _ => a / b,
        }
    }
}

pub fn amo(c: &mut Cpu, mm: &mut Mm, w: u32) -> R {
    let rd = (w >> 7 & 31) as usize;
    let addr = c.x[(w >> 15 & 31) as usize];
    let src = c.x[(w >> 20 & 31) as usize];
    let f3 = w >> 12 & 7;
    let size = match f3 {
        2 => 4usize,
        3 => 8,
        _ => return Err(Trap::Ill),
    };
    if addr & (size as u64 - 1) != 0 {
        return Err(Trap::Bus(addr));
    }
    let sx = |v: u64| if size == 4 { v as i32 as i64 as u64 } else { v };
    let op = w >> 27;
    let out = match op {
        0x02 => {
            let p = mm.rptr(addr)?;
            let v = unsafe { if size == 4 { (p as *const u32).read() as u64 } else { (p as *const u64).read() } };
            c.resv = (addr, v, size as u8);
            sx(v)
        }
        0x03 => {
            // Threads never run in parallel, so comparing the value is enough
            // together with the reservation being dropped on a task switch.
            let p = mm.wptr(addr)?;
            let hit = c.resv.0 == addr && c.resv.2 == size as u8;
            c.resv.2 = 0;
            if hit {
                unsafe { if size == 4 { (p as *mut u32).write(src as u32) } else { (p as *mut u64).write(src) } };
            }
            !hit as u64
        }
        _ => {
            let p = mm.wptr(addr)?;
            let old = unsafe { if size == 4 { (p as *const u32).read() as u64 } else { (p as *const u64).read() } };
            let (so, ss) = (sx(old) as i64, sx(src) as i64);
            let (uo, us) = if size == 4 { (old as u32 as u64, src as u32 as u64) } else { (old, src) };
            let n = match op {
                0x01 => src,
                0x00 => old.wrapping_add(src),
                0x04 => old ^ src,
                0x0c => old & src,
                0x08 => old | src,
                0x10 => so.min(ss) as u64,
                0x14 => so.max(ss) as u64,
                0x18 => uo.min(us),
                0x1c => uo.max(us),
                _ => return Err(Trap::Ill),
            };
            unsafe { if size == 4 { (p as *mut u32).write(n as u32) } else { (p as *mut u64).write(n) } };
            sx(old)
        }
    };
    if rd != 0 {
        c.x[rd] = out;
    }
    Ok(())
}

pub fn csr(c: &mut Cpu, w: u32) -> R {
    let rd = (w >> 7 & 31) as usize;
    let rs1 = (w >> 15 & 31) as usize;
    let f3 = w >> 12 & 7;
    let num = w >> 20;
    let old = match num {
        1 => (c.fcsr & 31) as u64,
        2 => (c.fcsr >> 5 & 7) as u64,
        3 => (c.fcsr & 255) as u64,
        8 => c.vstart,
        9 => (c.vcsr & 1) as u64,
        10 => (c.vcsr >> 1 & 3) as u64,
        15 => (c.vcsr & 7) as u64,
        0xc00 | 0xc01 | 0xc02 => crate::kernel::mono_ns(),
        0xc20 => c.vl,
        0xc21 => c.vtype,
        0xc22 => VLENB as u64,
        _ => return Err(Trap::Ill),
    };
    let arg = if f3 & 4 != 0 { rs1 as u64 } else { c.x[rs1] };
    let new = match f3 & 3 {
        1 => Some(arg),
        2 if rs1 != 0 => Some(old | arg),
        3 if rs1 != 0 => Some(old & !arg),
        _ => None,
    };
    if let Some(n) = new {
        let n32 = n as u32;
        match num {
            1 => c.fcsr = (c.fcsr & !31) | (n32 & 31),
            2 => c.fcsr = (c.fcsr & 31) | (n32 & 7) << 5,
            3 => c.fcsr = n32 & 255,
            8 => c.vstart = n & (VLENB as u64 * 8 - 1),
            9 => c.vcsr = (c.vcsr & !1) | (n32 & 1),
            10 => c.vcsr = (c.vcsr & 1) | (n32 & 3) << 1,
            15 => c.vcsr = n32 & 7,
            _ => return Err(Trap::Ill),
        }
    }
    if rd != 0 {
        c.x[rd] = old;
    }
    Ok(())
}

pub fn cbo(c: &mut Cpu, mm: &mut Mm, w: u32) -> R {
    if w >> 20 == 4 {
        // cbo.zero with 64-byte blocks
        let a = c.x[(w >> 15 & 31) as usize] & !63;
        mm.write(a, &[0; 64])?;
    }
    Ok(())
}
