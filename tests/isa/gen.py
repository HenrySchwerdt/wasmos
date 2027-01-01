#!/usr/bin/env python3
"""Generate a riscv64 program that runs every instruction on many inputs and
prints one hash per case. Run it under wasmos and QEMU and compare."""
import sys

out, names = [], []

def case(name, body, kind):
    i = len(names)
    names.append((name, kind))
    out.append(f"\t.p2align 2\nt{i}:\n\t{body}\n\tret\n")

R = "add sub sll slt sltu xor srl sra or and addw subw sllw srlw sraw mul mulh mulhsu mulhu div divu rem remu mulw divw divuw remw remuw " \
    "add.uw sh1add sh2add sh3add sh1add.uw sh2add.uw sh3add.uw andn orn xnor min minu max maxu rol ror rolw rorw bclr bext binv bset czero.eqz czero.nez"
for o in R.split():
    case(o, f"{o} a0, a1, a2", "x")
for o, imms in [(o, [-2048, -1, 0, 7, 2047]) for o in "addi slti sltiu xori ori andi addiw".split()] + \
               [(o, [0, 1, 31, 33, 63]) for o in "slli srli srai slli.uw rori bclri bexti binvi bseti".split()] + \
               [(o, [0, 1, 17, 31]) for o in "slliw srliw sraiw roriw".split()]:
    for i in imms:
        case(f"{o} {i}", f"{o} a0, a1, {i}", "x")
for o in "clz ctz cpop clzw ctzw cpopw sext.b sext.h zext.h rev8 orc.b".split():
    case(o, f"{o} a0, a1", "x")
for o in "beq bne blt bge bltu bgeu".split():
    case(o, f"li a0, 1\n\t{o} a1, a2, 1f\n\tli a0, 2\n1:", "x")
case("fuse slli+srli", "slli a0, a1, 32\n\tsrli a0, a0, 29", "x")
case("fuse lui+addiw", "lui a0, 0x80000\n\taddiw a0, a0, -3\n\tadd a0, a0, a1", "x")
case("loop addi+bne", "andi a3, a1, 63\n\taddi a3, a3, 1\n\tli a0, 0\n\tli a4, 0\n1:\tadd a0, a0, a2\n\txor a0, a0, a3\n\taddi a3, a3, -1\n\tbne a3, a4, 1b", "x")
# compressed forms
for o in ["c.add a0, a1", "c.addi a0, -5", "c.addiw a0, 9", "c.slli a0, 13", "c.srli a0, 13", "c.srai a0, 13", "c.andi a0, -7",
          "c.sub a0, a1", "c.xor a0, a1", "c.or a0, a1", "c.and a0, a1", "c.subw a0, a1", "c.addw a0, a1", "c.mul a0, a1",
          "c.zext.b a0", "c.sext.b a0", "c.zext.h a0", "c.sext.h a0", "c.zext.w a0", "c.not a0"]:
    case(o, f"mv a0, a2\n\t{o}", "x")
# memory; a3 points to 64 random bytes, misaligned on purpose
for o in "lb lh lw ld lbu lhu lwu".split():
    for off in (0, 3, 8):
        case(f"{o} {off}", f"{o} a0, {off}(a3)", "x")
for o in "sb sh sw sd".split():
    case(o, f"{o} a1, 5(a4)\n\tld a0, 0(a4)\n\tld a5, 8(a4)\n\txor a0, a0, a5", "x")
for o in ["c.lbu a0, 1(a3)", "c.lhu a0, 2(a3)", "c.lh a0, 2(a3)", "c.lw a0, 4(a3)", "c.ld a0, 8(a3)"]:
    case(o, o, "x")
for o in ["c.sb a1, 1(a4)", "c.sh a1, 2(a4)", "c.sw a1, 4(a4)", "c.sd a1, 8(a4)"]:
    case(o, f"{o}\n\tld a0, 0(a4)\n\tld a5, 8(a4)\n\txor a0, a0, a5", "x")
for s in "wd":
    for o in "amoadd amoxor amoand amoor amomin amomax amominu amomaxu amoswap".split():
        case(f"{o}.{s}", f"{o}.{s} a0, a1, (a4)\n\tld a5, (a4)\n\txor a0, a0, a5", "x")
    case(f"lrsc.{s}", f"lr.{s} a0, (a4)\n\tsc.{s} a5, a1, (a4)\n\tadd a0, a0, a5\n\tld a5, (a4)\n\txor a0, a0, a5", "x")
# floating point: fa1, fa2, fa3 in; fa0 or a0 out. kinds d, s: inputs of that type
for s in "ds":
    for o in "fadd fsub fmul fdiv fmin fmax fsgnj fsgnjn fsgnjx fminm fmaxm".split():
        case(f"{o}.{s}", f"{o}.{s} fa0, fa1, fa2", s)
    for o in "fmadd fmsub fnmadd fnmsub".split():
        case(f"{o}.{s}", f"{o}.{s} fa0, fa1, fa2, fa3", s)
    case(f"fsqrt.{s}", f"fsqrt.{s} fa0, fa1", s)
    for o in "feq flt fle fltq fleq".split():
        case(f"{o}.{s}", f"{o}.{s} a0, fa1, fa2", s + "x")
    case(f"fclass.{s}", f"fclass.{s} a0, fa1", s + "x")
    for rm in "rne rtz rdn rup rmm".split():
        for i in "w wu l lu".split():
            case(f"fcvt.{i}.{s} {rm}", f"fcvt.{i}.{s} a0, fa1, {rm}", s + "x")
        case(f"fround.{s} {rm}", f"fround.{s} fa0, fa1, {rm}", s)
    for i in "w wu l lu".split():
        case(f"fcvt.{s}.{i}", f"fcvt.{s}.{i} fa0, a1", s)
    for c in ["-1.0", "min", "0.0625", "0.3125", "1.75", "3.0", "256.0", "65536.0", "inf", "nan"]:
        case(f"fli.{s} {c}", f"fli.{s} fa0, {c}", s)
case("fcvt.s.d", "fcvt.s.d fa0, fa1", "d")
case("fcvt.d.s", "fcvt.d.s fa0, fa1", "s")
case("fcvt.h.s", "fcvt.h.s fa0, fa1", "s")
case("fcvt.s.h", "fcvt.h.s fa0, fa1\n\tfcvt.s.h fa0, fa0", "s")
case("fcvt.h.d", "fcvt.h.d fa0, fa1", "d")
case("fmv.x.w", "fmv.x.w a0, fa1", "sx")
case("fcvtmod.w.d", "fcvtmod.w.d a0, fa1, rtz", "dx")

# vectors: v0 mask, v8 v16 sources, v24 destination (and accumulator)
S = ["e8,m1", "e16,m1", "e32,m1", "e64,m1", "e8,m8", "e16,m2", "e32,mf2", "e64,m4", "e8,mf4"]
def vec(o, sews=range(9), avl=None, kind="v"):
    for s in sews:
        for a in (avl or ([5, 200] if s in (4, 5, 7) else [7, 64])):
            case(f"{o} [{S[s]},{a}]", f"li a5, {a}\n\tvsetvli a5, a5, {S[s]}, tu, mu\n\t{o}", kind)
vv_vx_vi = "vadd vand vor vxor vmseq vmsne vmsleu vmsle vsaddu vsadd vadc- vrgather".split()
for o in vv_vx_vi:
    if o.endswith("-"): continue
    for m in ("", ", v0.t"):
        vec(f"{o}.vv v24, v8, v16{m}"); vec(f"{o}.vx v24, v8, a1{m}", [0, 3, 4]); vec(f"{o}.vi v24, v8, {5}{m}", [1, 2, 7])
for o in "vsub vminu vmin vmaxu vmax vmsltu vmslt vssubu vssub vmul vmulh vmulhu vmulhsu vdivu vdiv vremu vrem vmacc vnmsac vmadd vnmsub vaaddu vaadd vasubu vasub vsmul vandn vror vrol".split():
    order = "v16, v8" if o in ("vmacc", "vnmsac", "vmadd", "vnmsub") else "v8, v16"
    xo = "a1, v8" if o in ("vmacc", "vnmsac", "vmadd", "vnmsub") else "v8, a1"
    vec(f"{o}.vv v24, {order}"); vec(f"{o}.vx v24, {xo}, v0.t", [0, 1, 2, 3])
for o in "vsll vsrl vsra vssrl vssra".split():
    vec(f"{o}.vv v24, v8, v16"); vec(f"{o}.vx v24, v8, a1", [0, 3]); vec(f"{o}.vi v24, v8, 3, v0.t", [1, 2, 3])
vec("vror.vi v24, v8, 5", [0, 1, 2, 3]); vec("vror.vi v24, v8, 45", [3])
for o in "vmsgtu vmsgt".split():
    vec(f"{o}.vx v24, v8, a1"); vec(f"{o}.vi v24, v8, -3, v0.t", [0, 3])
vec("vrsub.vx v24, v8, a1"); vec("vrsub.vi v24, v8, 0")
for o in "vadc vsbc".split():
    vec(f"{o}.vvm v24, v8, v16, v0")
for o in "vmadc vmsbc".split():
    vec(f"{o}.vvm v24, v8, v16, v0"); vec(f"{o}.vv v24, v8, v16")
vec("vmerge.vvm v24, v8, v16, v0"); vec("vmerge.vim v24, v8, -2, v0"); vec("vmv.v.x v24, a1"); vec("vmv.v.i v24, -3"); vec("vmv.v.v v24, v8")
W = [0, 1, 2, 6, 8]  # widening needs SEW < 64, LMUL < 8
for o in "vwaddu vwadd vwsubu vwsub vwmulu vwmul vwmulsu vwsll".split():
    vec(f"{o}.vv v24, v8, v16", W); vec(f"{o}.vx v24, v8, a1, v0.t", W)
for o in "vwaddu vwadd vwsubu vwsub".split():
    vec(f"{o}.wv v24, v8, v16", W)
for o in "vwmaccu vwmacc vwmaccsu".split():
    vec(f"{o}.vv v24, v16, v8", W)
vec("vwmaccus.vx v24, a1, v8", W)
for o in "vnsrl vnsra vnclipu vnclip".split():
    vec(f"{o}.wv v24, v8, v16", W); vec(f"{o}.wi v24, v8, 4, v0.t", W)
for o in "vredsum vredand vredor vredxor vredminu vredmin vredmaxu vredmax".split():
    vec(f"{o}.vs v24, v8, v16"); vec(f"{o}.vs v24, v8, v16, v0.t", [0, 3])
for o in "vwredsumu vwredsum".split():
    vec(f"{o}.vs v24, v8, v16", W)
for o in "vslideup vslidedown".split():
    vec(f"andi a2, a2, 15\n\t{o}.vx v24, v8, a2"); vec(f"{o}.vi v24, v8, 3, v0.t")
for o in "vslide1up vslide1down".split():
    vec(f"{o}.vx v24, v8, a1")
vec("vrgatherei16.vv v24, v8, v16", [1, 2, 3]); vec("vcompress.vm v24, v8, v16")
for o in "vmand vmor vmxor vmnand vmnor vmxnor vmandn vmorn".split():
    vec(f"{o}.mm v24, v8, v16", [0, 3])
for o in "vmsbf.m vmsif.m vmsof.m viota.m".split():
    vec(f"{o} v24, v8", [0, 2]); vec(f"{o} v24, v8, v0.t", [0, 2])
vec("vid.v v24"); vec("vid.v v24, v0.t")
for o in "vcpop.m vfirst.m".split():
    vec(f"{o} a0, v8", [0, 3]); vec(f"{o} a0, v8, v0.t", [0, 3])
vec("vmv.x.s a0, v8"); vec("vmv.s.x v24, a1")
for o in "vzext vsext".split():
    vec(f"{o}.vf2 v24, v8", [1, 2, 3, 5]); vec(f"{o}.vf4 v24, v8", [2, 3]); vec(f"{o}.vf8 v24, v8", [3])
for o in "vbrev8 vrev8 vbrev vclz vctz vcpop".split():
    vec(f"{o}.v v24, v8")
for n in (1, 2, 4, 8):
    vec(f"vmv{n}r.v v24, v8", [0])
F = [2, 3, 6, 7]
for o in "vfadd vfsub vfmul vfdiv vfmin vfmax vfsgnj vfsgnjn vfsgnjx vmfeq vmfle vmflt vmfne".split():
    vec(f"{o}.vv v24, v8, v16", F, kind="f"); vec(f"{o}.vf v24, v8, fa1, v0.t", F, kind="f")
for o in "vfrsub vfrdiv vmfgt vmfge vfslide1up vfslide1down".split():
    vec(f"{o}.vf v24, v8, fa1", F, kind="f")
for o in "vfmacc vfnmacc vfmsac vfnmsac vfmadd vfnmadd vfmsub vfnmsub".split():
    vec(f"{o}.vv v24, v16, v8", F, kind="f")
for o in "vfredosum vfredmin vfredmax".split():
    vec(f"{o}.vs v24, v8, v16", F, kind="f")
for o in "vfsqrt.v vfclass.v vfcvt.xu.f.v vfcvt.x.f.v vfcvt.rtz.xu.f.v vfcvt.rtz.x.f.v".split():
    vec(f"{o} v24, v8", F, kind="f")
for o in "vfcvt.f.xu.v vfcvt.f.x.v".split():
    vec(f"{o} v24, v8", F)
FW = [2, 6]
for o in "vfwadd vfwsub vfwmul vfwmacc vfwnmacc vfwmsac vfwnmsac".split():
    vec(f"{o}.vv v24, v8, v16", FW, kind="f")
for o in "vfwcvt.xu.f.v vfwcvt.x.f.v vfwcvt.f.f.v vfwcvt.rtz.x.f.v".split():
    vec(f"{o} v24, v8", FW, kind="f")
for o in "vfwcvt.f.xu.v vfwcvt.f.x.v vfncvt.f.xu.w vfncvt.f.x.w".split():
    vec(f"{o} v24, v8", FW)
for o in "vfncvt.f.f.w vfncvt.x.f.w vfncvt.rtz.xu.f.w".split():
    vec(f"{o} v24, v8", FW, kind="g")
vec("vfmv.v.f v24, fa1", F, kind="f"); vec("vfmerge.vfm v24, v8, fa1, v0", F, kind="f"); vec("vfmv.s.f v24, fa1", F, kind="f")
# vector memory: a3 source, a4 scratch that is hashed too
E = {0: 8, 1: 16, 2: 32, 3: 64, 4: 8, 5: 16, 6: 32, 7: 64, 8: 8}
for s in E:
    e = E[s]
    vec(f"vle{e}.v v24, (a3)", [s]); vec(f"vle{e}.v v24, (a3), v0.t", [s]); vec(f"vle{e}ff.v v24, (a3)", [s])
    vec(f"vse{e}.v v8, (a4)", [s]); vec(f"vse{e}.v v8, (a4), v0.t", [s])
    if s not in (4, 7):
        vec(f"li a5, 24\n\tvlse{e}.v v24, (a3), a5", [s]); vec(f"li a5, 24\n\tvsse{e}.v v8, (a4), a5", [s])
for s, e in ((0, 8), (1, 16), (2, 32), (3, 64), (6, 32)):
    for nf in (2, 3, 4, 8):
        vec(f"vlseg{nf}e{e}.v v24, (a3)", [s]); vec(f"vsseg{nf}e{e}.v v8, (a4)", [s])
for s in (0, 1, 2, 3):
    for ie in (8, 16, 32, 64):
        if s == 0 and ie == 64: pass
        vec(f"vmv.v.x v16, zero\n\tvid.v v16\n\tvsll.vi v16, v16, 3\n\tvzext.vf2 v8, v16" if False else
            f"vsetvli a5, a5, e{ie},m1, tu, mu\n\tvid.v v16\n\tvsll.vi v16, v16, 2\n\tvsetvli zero, a5, {S[s]}, tu, mu\n\tvluxei{ie}.v v24, (a3), v16", [s], avl=[4])
        vec(f"vsetvli a5, a5, e{ie},m1, tu, mu\n\tvid.v v16\n\tvsll.vi v16, v16, 2\n\tvsetvli zero, a5, {S[s]}, tu, mu\n\tvsuxei{ie}.v v8, (a4), v16", [s], avl=[4])
for n in (1, 2, 4, 8):
    vec(f"vl{n}re8.v v24, (a3)", [0]); vec(f"vs{n}r.v v8, (a4)", [0])
vec("vlm.v v24, (a3)", [0, 3]); vec("vsm.v v8, (a4)", [0, 3])

K = {"x": 0, "d": 1, "s": 2, "dx": 3, "sx": 4, "v": 5, "f": 6, "g": 7}
with open(sys.argv[1] + ".S", "w") as f:
    f.write("\t.option arch, +v, +zba, +zbb, +zbs, +zicond, +zfa, +zfhmin, +zcb, +zvbb, +zvkb\n\t.text\n")
    f.write("".join(out))
    f.write("\t.globl cases\n\t.data\n\t.p2align 3\ncases:\n" + "".join(f"\t.quad t{i}\n" for i in range(len(names))))
with open(sys.argv[1] + ".h", "w") as f:
    f.write("static const struct { const char *name; int kind; } info[] = {\n")
    for n, k in names:
        n = n.replace("\n\t", "; ")
        f.write(f'  {{"{n}", {K[k]}}},\n')
    f.write("};\n")
