// CPU kernels; prints milliseconds per kernel and a checksum.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e3 + t.tv_nsec / 1e6; }
static uint32_t crc(void) {
  static uint8_t b[65536]; uint32_t t[256], c = ~0u;
  for (uint32_t i = 0; i < 256; i++) { uint32_t v = i; for (int k = 0; k < 8; k++) v = v & 1 ? v >> 1 ^ 0xedb88320 : v >> 1; t[i] = v; }
  for (int i = 0; i < 65536; i++) b[i] = i * 7;
  for (int r = 0; r < 200; r++) for (int i = 0; i < 65536; i++) c = t[(c ^ b[i]) & 255] ^ c >> 8;
  return c;
}
static uint32_t sieve(void) {
  enum { N = 2000000 }; char *s = calloc(N, 1); uint32_t n = 0;
  for (int i = 2; i < N; i++) if (!s[i]) { n++; for (long j = (long)i * i; j < N; j += i) s[j] = 1; }
  free(s); return n;
}
static uint32_t fib(uint32_t n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
static int cmp(const void *a, const void *b) { uint32_t x = *(uint32_t *)a, y = *(uint32_t *)b; return x < y ? -1 : x > y; }
static uint32_t sorts(void) {
  enum { N = 200000 }; uint32_t *v = malloc(N * 4), x = 1;
  for (int i = 0; i < N; i++) v[i] = x = x * 1103515245 + 12345;
  qsort(v, N, 4, cmp); x = v[N / 2]; free(v); return x;
}
static uint32_t floats(void) {
  static double a[120][120], b[120][120], c[120][120]; 
  for (int i = 0; i < 120; i++) for (int j = 0; j < 120; j++) a[i][j] = i + j, b[i][j] = i - j;
  for (int i = 0; i < 120; i++) for (int j = 0; j < 120; j++) { double s = 0; for (int k = 0; k < 120; k++) s += a[i][k] * b[k][j]; c[i][j] = s; }
  return (uint32_t)(int64_t)c[7][9];
}
static uint32_t strings(void) {
  char *b = malloc(1 << 20), *d = malloc(1 << 20); uint32_t n = 0;
  for (int i = 0; i < 1 << 20; i++) b[i] = i % 61 == 60 ? '\n' : 'a' + i % 26;
  b[(1 << 20) - 1] = 0;
  for (int r = 0; r < 40; r++) { memcpy(d, b, 1 << 20); for (char *p = d; (p = strchr(p, '\n')); p++) n++; n += strlen(d); }
  free(b); free(d); return n;
}
static void pass(void) {
  struct { const char *n; uint32_t v; double t; } r[6];
  double t;
#define RUN(i, name, e) t = now(); r[i].v = e; r[i].t = now() - t; r[i].n = name;
  RUN(0, "crc32", crc()) RUN(1, "sieve", sieve()) RUN(2, "fib", fib(32)) RUN(3, "qsort", sorts()) RUN(4, "matmul", floats()) RUN(5, "string", strings())
  double sum = 0;
  for (int i = 0; i < 6; i++) { printf("%s=%.0f[%08x] ", r[i].n, r[i].t, r[i].v); sum += r[i].t; }
  printf("total=%.0f ms\n", sum);
}
// Each pass prints one line; later ones show the speed without the warm-up.
int main(int argc, char **argv) {
  for (int n = argc > 1 ? atoi(argv[1]) : 1; n > 0; n--) pass();
}
