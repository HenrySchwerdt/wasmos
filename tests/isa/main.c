// Driver for the generated cases, see gen.py.
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include "cases.h"

extern void *cases[];
typedef uint64_t u64;

static u64 rng = 0x1234567;
static u64 next(void) {
  rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
  return rng;
}
static u64 pick(void) {
  static const u64 s[] = {0, 1, 2, ~0ull, 1ull << 63, ~0ull >> 1, 0x80000000, 0x7fffffff, 0xffffffff, 255, 0xffffffff80000000, 64, 0x00ff00ff00000100};
  u64 r = next();
  return r % 3 ? next() : s[(r >> 8) % 13];
}
static double pickd(void) {
  static const double s[] = {0.0, -0.0, 1.0, -1.0, 0.5, 1.5, 2.5, -2.5, 1e300, -1e-310, 1e10, 2147483647.5, 4294967295.5, -2147483648.5, 9.3e18, 1.9e19, 1.0 / 0.0, -1.0 / 0.0, 0.1, 65519.0, 65520.0, 6e-8};
  u64 r = next();
  if (r % 16 == 0) return __builtin_nan("");
  if (r % 2) return s[(r >> 8) % 22];
  return (double)(int64_t)next() / (double)(1ull << (r >> 20) % 64);
}
static u64 hash(u64 h, const void *p, size_t n) {
  const unsigned char *b = p;
  while (n--) h = (h ^ *b++) * 0x100000001b3ull;
  return h;
}

static unsigned char regs[1024] __attribute__((aligned(64))), mem[4096], scratch[4096] __attribute__((aligned(64)));

static int atoi_eq(const char *s, unsigned n) {
  unsigned v = 0;
  while (*s) v = v * 10 + (*s++ - 48);
  return v == n;
}

int main(int argc, char **argv) {
  int verbose = argc > 1;
  for (unsigned i = 0; i < sizeof info / sizeof *info; i++) {
    u64 h = 0xcbf29ce484222325ull;
    int k = info[i].kind, rounds = k < 5 ? 200 : 12;
    rng = 0x9e3779b97f4a7c15ull * (i + 1);
    for (int n = 0; n < rounds; n++) {
      u64 a = pick(), b = pick();
      double d1 = pickd(), d2 = pickd(), d3 = pickd();
      u64 f1, f2, f3, x0 = 0, f0 = 0;
      if (k == 2 || k == 4) {
        float s1 = d1, s2 = d2, s3 = d3;
        uint32_t u;
        memcpy(&u, &s1, 4); f1 = u | 0xffffffff00000000;
        memcpy(&u, &s2, 4); f2 = u | 0xffffffff00000000;
        memcpy(&u, &s3, 4); f3 = u | 0xffffffff00000000;
      } else {
        memcpy(&f1, &d1, 8); memcpy(&f2, &d2, 8); memcpy(&f3, &d3, 8);
      }
      for (int j = 0; j < 4096; j += 8) { u64 v = next(); memcpy(mem + j, &v, 8); memcpy(scratch + j, &v, 8); }
      for (int j = 0; j < 1024; j += 8) { u64 v = pick(); memcpy(regs + j, &v, 8); }
      if (k >= 6) {
        // plausible floats; the element width is in the name
        int wide = strstr(info[i].name, "[e64") != 0 || k == 7;
        for (int j = 256; j < 1024; j += 8) {
          if (wide) { double v = pickd(); memcpy(regs + j, &v, 8); }
          else { float v[2] = {pickd(), pickd()}; memcpy(regs + j, v, 8); }
        }
        if (!wide) { float s = d1; uint32_t u; memcpy(&u, &s, 4); f1 = u | 0xffffffff00000000; }
      }
      register void *fn asm("t3") = cases[i];
      register u64 a0 asm("a0") = 0, a1 asm("a1") = a, a2 asm("a2") = b;
      register void *a3 asm("a3") = mem + 8, *a4 asm("a4") = scratch + 64;
      register void *r asm("t4") = regs;
      asm volatile(
          ".option push\n.option arch, +v\n"
          "fmv.d.x fa1, %[f1]\nfmv.d.x fa2, %[f2]\nfmv.d.x fa3, %[f3]\nfmv.d.x fa0, zero\n"
          "addi t5, t4, 256\nvl8re8.v v0, (t4)\nvl8re8.v v8, (t5)\n"
          "addi t5, t5, 256\nvl8re8.v v16, (t5)\naddi t5, t5, 256\nvl8re8.v v24, (t5)\n"
          "jalr ra, t3\n"
          "addi t5, t4, 768\nvs8r.v v24, (t5)\n"
          "fmv.x.d %[f0], fa0\n"
          ".option pop\n"
          : "+r"(a0), "+r"(a1), "+r"(a2), "+r"(a3), "+r"(a4), "+r"(fn), "+r"(r), [f0] "=&r"(f0)
          : [f1] "r"(f1), [f2] "r"(f2), [f3] "r"(f3)
          : "ra", "a5", "t5", "fa0", "fa1", "fa2", "fa3", "memory");
      x0 = a0;
      if (k >= 5) { h = hash(h, regs + 768, 256); h = hash(h, scratch, 4096); }
      h = hash(h, &x0, 8);
      h = hash(h, &f0, 8);
      if (verbose && atoi_eq(argv[1], i)) {
        printf("  in a1=%016lx a2=%016lx f1=%016lx f2=%016lx f3=%016lx out a0=%016lx f0=%016lx\n", a, b, f1, f2, f3, x0, f0);
        if (k >= 5) { for (int j = 0; j < 1024; j++) printf("%02x%s", regs[j], j % 32 == 31 ? "\n" : j % 8 == 7 ? " " : ""); }
      }
    }
    printf("%u %016lx %s\n", i, h, info[i].name);
  }
  return 0;
}
