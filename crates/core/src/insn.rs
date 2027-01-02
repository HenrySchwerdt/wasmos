//! Instruction decoding: RISC-V (RVA23U64 scalar part) to a compact internal form.
//!
//! Every halfword of a code page has one 8-byte slot. A slot is decoded on
//! first execution. `pc` maps to a slot by arithmetic alone, so jumps inside a
//! page are a pointer addition and there is no block lookup.

#[derive(Clone, Copy, Debug)]
#[repr(C, align(8))]
pub struct Insn {
    pub op: Op,
    pub rd: u8,
    pub rs1: u8,
    pub rs2: u8,
    pub imm: i32,
}

impl Insn {
    /// Replace an instruction of live code. Others may run it, so they must see
    /// either the old one or the new one.
    #[inline(always)]
    pub fn put(&mut self, new: Insn) {
        // SAFETY: a struct of that size and alignment without padding
        unsafe { (self as *mut Insn).cast::<u64>().write_volatile(core::mem::transmute::<Insn, u64>(new)) }
    }
    /// # Safety
    /// `at` must be in a live table.
    #[inline(always)]
    pub unsafe fn get(at: *const Insn) -> Insn {
        core::mem::transmute::<u64, Insn>(at.cast::<u64>().read_volatile())
    }

    /// A load or store that compiled code does itself.
    pub fn is_memory(&self) -> bool {
        use Op::*;
        matches!(self.op, Lb | Lh | Lw | Ld | Lbu | Lhu | Lwu | Sb | Sh | Sw | Sd | Flw | Fld | Fsw | Fsd | LdPcRel)
    }
}

pub const SLOTS: usize = 2048;

#[repr(C)]
pub struct CodePage {
    /// One slot per halfword, then `PageEnd` sentinels.
    pub slots: [Insn; SLOTS + 2],
    /// Host address of the frame that holds the raw code.
    /// Part of a template, see `Pool::pin_code`.
    pub pinned: bool,
    pub raw: *const u8,
    /// Of the raw code.
    pub hash: u64,
    pub jit: crate::jit::PageJit,
}

// The length of the instruction (as a byte offset in the slot table: 8 or 16)
// is stored in whichever field the format leaves free:
//   R: imm   I/load/shift: rs2   S/B: rd   U/J: rs1
// Ops in the "raw" group keep the instruction word in imm and are 4 bytes long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[rustfmt::skip]
pub enum Op {
    Undecoded = 0, PageEnd, Cross, Illegal,
    Nop, Lui, Auipc, Jal, J, JalFar, Jalr, Ret,
    Beq, Bne, Blt, Bge, Bltu, Bgeu,
    BeqFar, BneFar, BltFar, BgeFar, BltuFar, BgeuFar,
    Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu, Sb, Sh, Sw, Sd,
    Addi, Slti, Sltiu, Xori, Ori, Andi, Slli, Srli, Srai,
    Addiw, Slliw, Srliw, Sraiw,
    Add, Sub, Sll, Slt, Sltu, Xor, Srl, Sra, Or, And,
    Addw, Subw, Sllw, Srlw, Sraw,
    Mul, Mulh, Mulhsu, Mulhu, Div, Divu, Rem, Remu,
    Mulw, Divw, Divuw, Remw, Remuw,
    // Zba, Zbb, Zbs, Zicond
    AddUw, Sh1add, Sh2add, Sh3add, Sh1addUw, Sh2addUw, Sh3addUw, SlliUw,
    Andn, Orn, Xnor, Min, Minu, Max, Maxu, Rol, Ror, Rolw, Rorw, Rori, Roriw,
    Clz, Ctz, Cpop, Clzw, Ctzw, Cpopw, SextB, SextH, ZextH, Rev8, OrcB,
    Bclr, Bext, Binv, Bset, Bclri, Bexti, Binvi, Bseti,
    CzeroEqz, CzeroNez,
    // system
    Ecall, Ebreak, Fence, FenceI, Pause,
    // floating point with a fast path
    Flw, Fld, Fsw, Fsd,
    FaddD, FsubD, FmulD, FdivD, FaddS, FsubS, FmulS, FdivS,
    FeqD, FltD, FleD, FmvXD, FmvDX, FsgnjD,
    // raw group
    Fp, Amo, Csr, Cbo, VSet, VLoad, VStore, VArith,
    // fused pairs
    /// lui/auipc + addi style constant that depends on pc: rd = pc + imm
    PcRel,
    /// auipc rd + ld rd, off(rd)
    LdPcRel,
    /// auipc rd + jalr rd/ra, off(rd): direct call
    CallFar,
    /// addi rd, rd, imm16 ; bne/beq rd, rs2 in page (target in the high half)
    AddiBne,
    /// slli rd, rs1, rs2 ; srli rd, rd, imm
    SlliSrli,
    /// Entry of a compiled region, imm = index in the function table.
    Jit,
}

const L2: u8 = 8;
const L4: u8 = 16;

#[inline(always)]
fn bits(w: u32, lo: u32, n: u32) -> u32 {
    (w >> lo) & ((1 << n) - 1)
}
fn sext(v: u32, n: u32) -> i32 {
    ((v << (32 - n)) as i32) >> (32 - n)
}

/// Registers are written without a check for x0, so x0 as destination maps to
/// a scratch slot behind the real registers.
fn dst(r: u32) -> u8 {
    if r == 0 { 32 } else { r as u8 }
}

/// Decode one instruction. `off` is its byte offset in the page, or `None` if
/// it must not use page-relative jumps.
pub fn decode(word: u32, off: Option<u32>) -> Insn {
    if word & 3 == 3 {
        decode32(word, L4, off)
    } else {
        match expand16(word as u16) {
            Some(w) => decode32(w, L2, off),
            None => ILLEGAL,
        }
    }
}

pub const ILLEGAL: Insn = Insn { op: Op::Illegal, rd: 0, rs1: 0, rs2: 0, imm: 0 };
pub const UNDECODED: Insn = Insn { op: Op::Undecoded, rd: 0, rs1: 0, rs2: 0, imm: 0 };
pub const PAGE_END: Insn = Insn { op: Op::PageEnd, rd: 0, rs1: 0, rs2: 0, imm: 0 };

fn decode32(w: u32, len: u8, off: Option<u32>) -> Insn {
    use Op::*;
    let rd = bits(w, 7, 5);
    let rs1 = bits(w, 15, 5) as u8;
    let rs2 = bits(w, 20, 5) as u8;
    let f3 = bits(w, 12, 3);
    let f7 = bits(w, 25, 7);
    let i_imm = (w as i32) >> 20;
    let i = |op, imm| Insn { op, rd: dst(rd), rs1, rs2: len, imm };
    let r = |op| Insn { op, rd: dst(rd), rs1, rs2, imm: len as i32 };
    let raw = |op| Insn { op, rd: dst(rd), rs1, rs2, imm: w as i32 };
    let nop = Insn { op: Nop, rd: 0, rs1: 0, rs2: len, imm: 0 };
    let near = |d: i32| match off {
        Some(o) => {
            let t = o as i32 + d;
            (0..4096).contains(&t)
        }
        None => false,
    };
    let sh = bits(w, 20, 6) as i32;
    let f6 = bits(w, 26, 6);

    match bits(w, 2, 5) {
        0b01101 | 0b00101 => {
            if rd == 0 {
                return nop;
            }
            let op = if bits(w, 2, 5) == 0b01101 { Lui } else { Auipc };
            Insn { op, rd: dst(rd), rs1: len, rs2: 0, imm: (w & 0xffff_f000) as i32 }
        }
        0b11011 => {
            let v = (bits(w, 31, 1) << 20) | (bits(w, 12, 8) << 12) | (bits(w, 20, 1) << 11) | (bits(w, 21, 10) << 1);
            let d = sext(v, 21);
            if near(d) {
                Insn { op: if rd == 0 { J } else { Jal }, rd: dst(rd), rs1: len, rs2: 0, imm: d * 4 }
            } else {
                Insn { op: JalFar, rd: dst(rd), rs1: len, rs2: 0, imm: d }
            }
        }
        0b11001 if f3 == 0 => {
            if rd == 0 && i_imm == 0 { i(Ret, 0) } else { i(Jalr, i_imm) }
        }
        0b11000 => {
            let v = (bits(w, 31, 1) << 12) | (bits(w, 7, 1) << 11) | (bits(w, 25, 6) << 5) | (bits(w, 8, 4) << 1);
            let d = sext(v, 13);
            let n = near(d);
            let op = match (f3, n) {
                (0, true) => Beq, (1, true) => Bne, (4, true) => Blt,
                (5, true) => Bge, (6, true) => Bltu, (7, true) => Bgeu,
                (0, _) => BeqFar, (1, _) => BneFar, (4, _) => BltFar,
                (5, _) => BgeFar, (6, _) => BltuFar, (7, _) => BgeuFar,
                _ => return ILLEGAL,
            };
            Insn { op, rd: len, rs1, rs2, imm: if n { d * 4 } else { d } }
        }
        0b00000 => i([Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu, Illegal][f3 as usize], i_imm),
        0b01000 => {
            let imm = sext((f7 << 5) | rd, 12);
            Insn { op: [Sb, Sh, Sw, Sd, Illegal, Illegal, Illegal, Illegal][f3 as usize], rd: len, rs1, rs2, imm }
        }
        0b00100 => {
            if rd == 0 {
                // includes prefetch and ntl hints
                return nop;
            }
            match f3 {
                0 => i(Addi, i_imm),
                2 => i(Slti, i_imm),
                3 => i(Sltiu, i_imm),
                4 => i(Xori, i_imm),
                6 => i(Ori, i_imm),
                7 => i(Andi, i_imm),
                1 => match f6 {
                    0b000000 => i(Slli, sh),
                    0b010010 => i(Bclri, sh),
                    0b011010 => i(Binvi, sh),
                    0b001010 => i(Bseti, sh),
                    0b011000 => match sh {
                        0 => i(Clz, 0),
                        1 => i(Ctz, 0),
                        2 => i(Cpop, 0),
                        4 => i(SextB, 0),
                        5 => i(SextH, 0),
                        _ => ILLEGAL,
                    },
                    _ => ILLEGAL,
                },
                _ => match f6 {
                    0b000000 => i(Srli, sh),
                    0b010000 => i(Srai, sh),
                    0b010010 => i(Bexti, sh),
                    0b011000 => i(Rori, sh),
                    _ => match bits(w, 20, 12) {
                        0x287 => i(OrcB, 0),
                        0x6b8 => i(Rev8, 0),
                        _ => ILLEGAL,
                    },
                },
            }
        }
        0b00110 => match f3 {
            0 => i(Addiw, i_imm),
            1 => match (f6, f7) {
                (0b000010, _) => i(SlliUw, sh),
                (_, 0) => i(Slliw, sh),
                (_, 0x30) => match rs2 {
                    0 => i(Clzw, 0),
                    1 => i(Ctzw, 0),
                    2 => i(Cpopw, 0),
                    _ => ILLEGAL,
                },
                _ => ILLEGAL,
            },
            5 => match f7 {
                0 => i(Srliw, sh),
                0x20 => i(Sraiw, sh & 31),
                0x30 => i(Roriw, sh & 31),
                _ => ILLEGAL,
            },
            _ => ILLEGAL,
        },
        0b01100 => {
            let op = match (f7, f3) {
                (0, 0) => Add, (0, 1) => Sll, (0, 2) => Slt, (0, 3) => Sltu,
                (0, 4) => Xor, (0, 5) => Srl, (0, 6) => Or, (0, 7) => And,
                (0x20, 0) => Sub, (0x20, 5) => Sra,
                (0x20, 7) => Andn, (0x20, 6) => Orn, (0x20, 4) => Xnor,
                (1, 0) => Mul, (1, 1) => Mulh, (1, 2) => Mulhsu, (1, 3) => Mulhu,
                (1, 4) => Div, (1, 5) => Divu, (1, 6) => Rem, (1, 7) => Remu,
                (0x10, 2) => Sh1add, (0x10, 4) => Sh2add, (0x10, 6) => Sh3add,
                (5, 4) => Min, (5, 5) => Minu, (5, 6) => Max, (5, 7) => Maxu,
                (7, 5) => CzeroEqz, (7, 7) => CzeroNez,
                (0x30, 1) => Rol, (0x30, 5) => Ror,
                (0x24, 1) => Bclr, (0x24, 5) => Bext, (0x34, 1) => Binv, (0x14, 1) => Bset,
                _ => return ILLEGAL,
            };
            r(op)
        }
        0b01110 => {
            let op = match (f7, f3) {
                (0, 0) => Addw, (0, 1) => Sllw, (0, 5) => Srlw,
                (0x20, 0) => Subw, (0x20, 5) => Sraw,
                (1, 0) => Mulw, (1, 4) => Divw, (1, 5) => Divuw, (1, 6) => Remw, (1, 7) => Remuw,
                (4, 0) => AddUw,
                (4, 4) if rs2 == 0 => return i(ZextH, 0),
                (0x10, 2) => Sh1addUw, (0x10, 4) => Sh2addUw, (0x10, 6) => Sh3addUw,
                (0x30, 1) => Rolw, (0x30, 5) => Rorw,
                _ => return ILLEGAL,
            };
            r(op)
        }
        0b00011 => match f3 {
            0 if w == 0x0100_000f => Insn { op: Pause, ..nop },
            0 => nop,
            1 => Insn { op: FenceI, ..nop },
            2 => raw(Cbo),
            _ => ILLEGAL,
        },
        0b11100 => match f3 {
            0 => match w >> 7 {
                0 => Insn { op: Ecall, ..nop },
                0x2000 => Insn { op: Ebreak, ..nop },
                // wrs.nto / wrs.sto: a stall that may end at any time
                0x1a000 | 0x3a000 => Insn { op: Pause, ..nop },
                _ => ILLEGAL,
            },
            // Zimop: may-be-operations write zero
            4 => {
                if bits(w, 31, 1) == 1 && bits(w, 28, 2) == 0 {
                    Insn { op: Lui, rd: dst(rd), rs1: len, rs2: 0, imm: 0 }
                } else {
                    ILLEGAL
                }
            }
            _ => raw(Csr),
        },
        0b01011 => raw(Amo),
        0b00001 => match f3 {
            2 => Insn { rd: rd as u8, ..i(Flw, i_imm) },
            3 => Insn { rd: rd as u8, ..i(Fld, i_imm) },
            1 => raw(Fp),
            0 | 5 | 6 | 7 => raw(VLoad),
            _ => ILLEGAL,
        },
        0b01001 => {
            let imm = sext((f7 << 5) | rd, 12);
            match f3 {
                2 => Insn { op: Fsw, rd: len, rs1, rs2, imm },
                3 => Insn { op: Fsd, rd: len, rs1, rs2, imm },
                1 => raw(Fp),
                0 | 5 | 6 | 7 => raw(VStore),
                _ => ILLEGAL,
            }
        }
        0b10000 | 0b10001 | 0b10010 | 0b10011 => raw(Fp),
        0b10100 => {
            let f = |op| Insn { op, rd: rd as u8, rs1, rs2, imm: len as i32 };
            let x = |op| Insn { op, rd: dst(rd), rs1, rs2, imm: len as i32 };
            match (f7, f3) {
                (0x01, _) => f(FaddD), (0x05, _) => f(FsubD), (0x09, _) => f(FmulD), (0x0d, _) => f(FdivD),
                (0x00, _) => f(FaddS), (0x04, _) => f(FsubS), (0x08, _) => f(FmulS), (0x0c, _) => f(FdivS),
                (0x51, 2) => x(FeqD), (0x51, 1) => x(FltD), (0x51, 0) => x(FleD),
                (0x71, 0) if rs2 == 0 => x(FmvXD),
                (0x79, 0) if rs2 == 0 => f(FmvDX),
                (0x11, 0) => f(FsgnjD),
                _ => raw(Fp),
            }
        }
        0b10101 => if f3 == 7 { raw(VSet) } else { raw(VArith) },
        // Zvbb/Zvkned and friends live in OP-VE; RVA23U64 does not require them
        _ => ILLEGAL,
    }
}

/// Combine the instruction at a slot with the one that follows it, if the pair
/// has a fused form. The second slot stays valid on its own as a jump target.
pub fn fuse(a: Insn, b: Insn, b_off: u32) -> Option<Insn> {
    use Op::*;
    match (a.op, b.op) {
        (Auipc, Addi) if b.rs1 == a.rd && b.rd == a.rd => {
            let imm = a.imm.checked_add(b.imm)?;
            Some(Insn { op: PcRel, rd: a.rd, rs1: a.rs1 + b.rs2, rs2: 0, imm })
        }
        (Lui, Addi) if b.rs1 == a.rd && b.rd == a.rd => {
            let imm = a.imm.checked_add(b.imm)?;
            Some(Insn { op: Lui, rd: a.rd, rs1: a.rs1 + b.rs2, rs2: 0, imm })
        }
        (Lui, Addiw) if b.rs1 == a.rd && b.rd == a.rd => {
            Some(Insn { op: Lui, rd: a.rd, rs1: a.rs1 + b.rs2, rs2: 0, imm: a.imm.wrapping_add(b.imm) })
        }
        (Auipc, Ld) if b.rs1 == a.rd && b.rd == a.rd => {
            let imm = a.imm.checked_add(b.imm)?;
            Some(Insn { op: LdPcRel, rd: a.rd, rs1: a.rs1 + b.rs2, rs2: 0, imm })
        }
        (Auipc, Jalr) if b.rs1 == a.rd && b.rd == a.rd => {
            let imm = a.imm.checked_add(b.imm)?;
            Some(Insn { op: CallFar, rd: a.rd, rs1: a.rs1 + b.rs2, rs2: 0, imm })
        }
        (Slli, Srli) if b.rs1 == a.rd && b.rd == a.rd => {
            // shifts: left | right << 8
            Some(Insn { op: SlliSrli, rd: a.rd, rs1: a.rs1, rs2: a.rs2 + b.rs2, imm: a.imm | (b.imm << 8) })
        }
        (Addi, Bne) if a.rd == a.rs1 && b.rs1 == a.rd && a.rs2 == L2 => {
            let (add, rel) = (i8::try_from(a.imm).ok()?, b.imm + L2 as i32);
            let _ = b_off;
            // rd, rs2 = compare register, rs1 = total length, imm = target << 8 | add
            Some(Insn { op: AddiBne, rd: a.rd, rs1: a.rs2 + b.rd, rs2: b.rs2, imm: (rel << 8) | (add as u8 as i32) })
        }
        _ => None,
    }
}

// --- compressed instructions -------------------------------------------------

fn e_i(imm: i32, rs1: u32, f3: u32, rd: u32, opc: u32) -> u32 {
    ((imm as u32) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opc
}
fn e_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, opc: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opc
}
fn e_s(imm: u32, rs2: u32, rs1: u32, f3: u32, opc: u32) -> u32 {
    (bits(imm, 5, 7) << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (bits(imm, 0, 5) << 7) | opc
}
fn e_b(imm: i32, rs1: u32, f3: u32) -> u32 {
    let m = imm as u32;
    (bits(m, 12, 1) << 31) | (bits(m, 5, 6) << 25) | (rs1 << 15) | (f3 << 12) | (bits(m, 1, 4) << 8) | (bits(m, 11, 1) << 7) | 0x63
}
fn e_j(imm: i32, rd: u32) -> u32 {
    let m = imm as u32;
    (bits(m, 20, 1) << 31) | (bits(m, 1, 10) << 21) | (bits(m, 11, 1) << 20) | (bits(m, 12, 8) << 12) | (rd << 7) | 0x6f
}

/// Expand a 16-bit instruction (C and Zcb) to its 32-bit equivalent.
pub fn expand16(h: u16) -> Option<u32> {
    let w = h as u32;
    if w == 0 {
        return None;
    }
    let b = |lo, n| bits(w, lo, n);
    let rdp = b(2, 3) + 8;
    let rs1p = b(7, 3) + 8;
    let rd = b(7, 5);
    let rs2 = b(2, 5);
    let imm6 = sext((b(12, 1) << 5) | b(2, 5), 6);
    let sh6 = (b(12, 1) << 5) | b(2, 5);
    let uw = (b(10, 3) << 3) | (b(6, 1) << 2) | (b(5, 1) << 6);
    let ud = (b(10, 3) << 3) | (b(5, 2) << 6);
    Some(match (w & 3, b(13, 3)) {
        (0, 0) => {
            let imm = (b(7, 4) << 6) | (b(11, 2) << 4) | (b(5, 1) << 3) | (b(6, 1) << 2);
            if imm == 0 {
                return None;
            }
            e_i(imm as i32, 2, 0, rdp, 0x13)
        }
        (0, 1) => e_i(ud as i32, rs1p, 3, rdp, 0x07),
        (0, 2) => e_i(uw as i32, rs1p, 2, rdp, 0x03),
        (0, 3) => e_i(ud as i32, rs1p, 3, rdp, 0x03),
        (0, 4) => {
            let ub = (b(6, 1)) | (b(5, 1) << 1);
            let uh = b(5, 1) << 1;
            match b(10, 3) {
                0 => e_i(ub as i32, rs1p, 4, rdp, 0x03),
                1 => e_i(uh as i32, rs1p, if b(6, 1) == 0 { 5 } else { 1 }, rdp, 0x03),
                2 => e_s(ub, rdp, rs1p, 0, 0x23),
                3 if b(6, 1) == 0 => e_s(uh, rdp, rs1p, 1, 0x23),
                _ => return None,
            }
        }
        (0, 5) => e_s(ud, rdp, rs1p, 3, 0x27),
        (0, 6) => e_s(uw, rdp, rs1p, 2, 0x23),
        (0, 7) => e_s(ud, rdp, rs1p, 3, 0x23),
        (1, 0) => e_i(imm6, rd, 0, rd, 0x13),
        (1, 1) => {
            if rd == 0 {
                return None;
            }
            e_i(imm6, rd, 0, rd, 0x1b)
        }
        (1, 2) => e_i(imm6, 0, 0, rd, 0x13),
        (1, 3) => {
            if rd == 2 {
                let imm = sext((b(12, 1) << 9) | (b(3, 2) << 7) | (b(5, 1) << 6) | (b(2, 1) << 5) | (b(6, 1) << 4), 10);
                if imm == 0 {
                    return None;
                }
                e_i(imm, 2, 0, 2, 0x13)
            } else if imm6 == 0 {
                // c.mop.n: no effect
                if rd & 1 == 1 && rd < 16 { 0x13 } else { return None }
            } else {
                ((imm6 as u32) << 12) | (rd << 7) | 0x37
            }
        }
        (1, 4) => match b(10, 2) {
            0 => e_i(sh6 as i32, rs1p, 5, rs1p, 0x13),
            1 => e_i((sh6 | 0x400) as i32, rs1p, 5, rs1p, 0x13),
            2 => e_i(imm6, rs1p, 7, rs1p, 0x13),
            _ => match (b(12, 1), b(5, 2)) {
                (0, 0) => e_r(0x20, rdp, rs1p, 0, rs1p, 0x33),
                (0, 1) => e_r(0, rdp, rs1p, 4, rs1p, 0x33),
                (0, 2) => e_r(0, rdp, rs1p, 6, rs1p, 0x33),
                (0, 3) => e_r(0, rdp, rs1p, 7, rs1p, 0x33),
                (1, 0) => e_r(0x20, rdp, rs1p, 0, rs1p, 0x3b),
                (1, 1) => e_r(0, rdp, rs1p, 0, rs1p, 0x3b),
                (1, 2) => e_r(1, rdp, rs1p, 0, rs1p, 0x33),
                _ => match b(2, 3) {
                    0 => e_i(0xff, rs1p, 7, rs1p, 0x13),
                    1 => e_i(0x604, rs1p, 1, rs1p, 0x13),
                    2 => e_r(4, 0, rs1p, 4, rs1p, 0x3b),
                    3 => e_i(0x605, rs1p, 1, rs1p, 0x13),
                    4 => e_r(4, 0, rs1p, 0, rs1p, 0x3b),
                    5 => e_i(-1, rs1p, 4, rs1p, 0x13),
                    _ => return None,
                },
            },
        },
        (1, 5) => {
            let v = (b(12, 1) << 11) | (b(8, 1) << 10) | (b(9, 2) << 8) | (b(6, 1) << 7)
                | (b(7, 1) << 6) | (b(2, 1) << 5) | (b(11, 1) << 4) | (b(3, 3) << 1);
            e_j(sext(v, 12), 0)
        }
        (1, 6) | (1, 7) => {
            let v = (b(12, 1) << 8) | (b(5, 2) << 6) | (b(2, 1) << 5) | (b(10, 2) << 3) | (b(3, 2) << 1);
            e_b(sext(v, 9), rs1p, b(13, 1))
        }
        (2, 0) => e_i(sh6 as i32, rd, 1, rd, 0x13),
        (2, 1) => e_i(((b(12, 1) << 5) | (b(5, 2) << 3) | (b(2, 3) << 6)) as i32, 2, 3, rd, 0x07),
        (2, 2) => e_i(((b(12, 1) << 5) | (b(4, 3) << 2) | (b(2, 2) << 6)) as i32, 2, 2, rd, 0x03),
        (2, 3) => e_i(((b(12, 1) << 5) | (b(5, 2) << 3) | (b(2, 3) << 6)) as i32, 2, 3, rd, 0x03),
        (2, 4) => match (b(12, 1), rd, rs2) {
            (0, 0, 0) => return None,
            (0, _, 0) => e_i(0, rd, 0, 0, 0x67),
            (0, _, _) => e_r(0, rs2, 0, 0, rd, 0x33),
            (_, 0, 0) => 0x0010_0073,
            (_, _, 0) => e_i(0, rd, 0, 1, 0x67),
            _ => e_r(0, rs2, rd, 0, rd, 0x33),
        },
        (2, 5) => e_s((b(10, 3) << 3) | (b(7, 3) << 6), rs2, 2, 3, 0x27),
        (2, 6) => e_s((b(9, 4) << 2) | (b(7, 2) << 6), rs2, 2, 2, 0x23),
        (2, 7) => e_s((b(10, 3) << 3) | (b(7, 3) << 6), rs2, 2, 3, 0x23),
        _ => return None,
    })
}
