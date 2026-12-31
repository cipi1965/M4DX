// SPDX-License-Identifier: LGPL-3.0-or-later
// fexbench: micro tests of the x86-64 emulator (FEX or Rosetta) and of Wine's thread primitives. Windows x86-64 console program,
// no window, no GPU. Prints one line per sample: "<test>\t<ns per operation>". Use run.py, it compares emulators and settings.
//   fexbench list | fexbench micro [filter] [samples] | fexbench cold (first run of 3000 functions; one sample per process)
#include <windows.h>
#include <immintrin.h>
#include <intrin.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cmath>
#include <utility>

#define NOINL __attribute__((noinline))
typedef uint64_t u64;
typedef uint32_t u32;

static double qpc_ns;
static inline double now() { LARGE_INTEGER t; QueryPerformanceCounter(&t); return t.QuadPart * qpc_ns; }
static volatile u64 sink;
template <class T> static inline void keep(T const& v) { __asm__ volatile("" : : "r,m"(v) : "memory"); }

// ---- branches ----
template <int N> NOINL u32 tgt(u32 x) { return x * (2 * N + 1) + N; }
typedef u32 (*fn_t)(u32);
template <int... I> static void fill_tgt(fn_t* t, std::integer_sequence<int, I...>) { static const fn_t a[] = {tgt<I>...}; memcpy(t, a, sizeof a); }
static fn_t targets[1024];
static uint16_t order_[4096];
static void ind(u64 n, u32 mask) {
  u32 x = 1;
  for (u64 i = 0; i < n; i++) x = targets[order_[i & 4095] & mask](x);
  sink = x;
}
static void ind1(u64 n) { ind(n, 0); }
static void ind16(u64 n) { ind(n, 15); }
static void ind1024(u64 n) { ind(n, 1023); }
static NOINL u32 leaf(u32 x) { keep(x); return x + 3; }
static void callret(u64 n) { u32 x = 1; for (u64 i = 0; i < n; i++) x = leaf(x); sink = x; }
static NOINL u32 fib(u32 x) { keep(x); return x < 2 ? x : fib(x - 1) + fib(x - 2); }
static void fib20(u64 n) { for (u64 i = 0; i < n; i++) sink = fib(20); }

// ---- arithmetic ----
alignas(64) static float fa[1024], fb[1024], fc[1024];
alignas(64) static uint8_t buf1[1 << 20], buf2[1 << 20];
static void int_mix(u64 n) {
  u64 a = 1, b = 7;
  for (u64 i = 0; i < n; i++) { a ^= a << 13; a ^= a >> 7; a ^= a << 17; b = b * 0x9E3779B97F4A7C15ull + a; if (b & 1) a += i; }
  sink = a + b;
}
static void flags(u64 n) { // add/adc chain, compares that need the x86 flags
  u64 a = 1, b = 3, c = 0;
  for (u64 i = 0; i < n; i++)
    __asm__ volatile("addq %[b],%[a]; adcq $5,%[c]; cmpq %[a],%[c]; sbbq $0,%[b]; rolq $3,%[a]" : [a] "+r"(a), [b] "+r"(b), [c] "+r"(c) : : "cc");
  sink = a + b + c;
}
__attribute__((target("sse4.2"))) static void scalar_f32(u64 n) { // camera/animation style scalar maths
  float x = 1.0f, y = 0.5f, z = 0.25f;
  for (u64 i = 0; i < n; i++) {
    __m128 a = _mm_set_ss(x), b = _mm_set_ss(y), c = _mm_set_ss(z);
    a = _mm_add_ss(_mm_mul_ss(a, b), c); b = _mm_sub_ss(_mm_mul_ss(b, c), a); c = _mm_max_ss(_mm_min_ss(b, a), c);
    x = _mm_cvtss_f32(a) * 0.5f; y = _mm_cvtss_f32(b) * 0.25f + 0.5f; z = _mm_cvtss_f32(_mm_sqrt_ss(_mm_mul_ss(c, c)));
  }
  sink = (u64)(x + y + z);
}
static void scalar_f64(u64 n) {
  double x = 1.0, y = 0.5;
  for (u64 i = 0; i < n; i++) { x = x * 0.999 + y * 0.001; y = y + x * 0.5 - (double)(int)y; __asm__ volatile("" : "+x"(x), "+x"(y)); }
  sink = (u64)(x + y);
}
__attribute__((target("sse4.2"))) static void sse4_mat(u64 n) { // 4x4 matrix times vector, with shuffles, dpps and blends
  __m128 m0 = _mm_load_ps(fa), m1 = _mm_load_ps(fa + 4), m2 = _mm_load_ps(fa + 8), m3 = _mm_load_ps(fa + 12), acc = _mm_setzero_ps();
  for (u64 i = 0; i < n; i++) {
    __m128 v = _mm_load_ps(fb + ((i * 4) & 1020));
    __m128 r = _mm_mul_ps(_mm_shuffle_ps(v, v, 0x00), m0);
    r = _mm_add_ps(r, _mm_mul_ps(_mm_shuffle_ps(v, v, 0x55), m1));
    r = _mm_add_ps(r, _mm_mul_ps(_mm_shuffle_ps(v, v, 0xaa), m2));
    r = _mm_add_ps(r, _mm_mul_ps(_mm_shuffle_ps(v, v, 0xff), m3));
    r = _mm_blendv_ps(r, _mm_dp_ps(r, v, 0x7f), _mm_cmplt_ps(r, acc));
    acc = _mm_min_ps(_mm_add_ps(acc, r), m3);
    _mm_store_ps(fc + ((i * 4) & 1020), acc);
  }
}
__attribute__((target("sse4.2"))) static void sse_bits(u64 n) { // strlen/hash style: pcmpeqb, pmovmskb, tzcnt-like, pshufb, ptest
  u64 s = 0; const __m128i k = _mm_set1_epi8(7), sh = _mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12);
  for (u64 i = 0; i < n; i++) {
    __m128i v = _mm_loadu_si128((const __m128i*)(buf1 + ((i * 16) & 0xffff)));
    unsigned m = _mm_movemask_epi8(_mm_cmpeq_epi8(v, k)); if (m) s += __builtin_ctz(m);
    v = _mm_shuffle_epi8(v, sh); s += _mm_cvtsi128_si64(v) + !_mm_testz_si128(v, k);
  }
  sink = s;
}
__attribute__((target("avx2,fma"))) static void avx2_f32(u64 n) { // 8 lanes of a*b+c, min, compare/blend
  __m256 acc = _mm256_setzero_ps(), one = _mm256_set1_ps(1);
  for (u64 i = 0; i < n; i++) {
    u64 k = (i * 8) & 1016; __m256 a = _mm256_load_ps(fa + k), b = _mm256_load_ps(fb + k);
    __m256 r = _mm256_fmadd_ps(a, b, acc);
    acc = _mm256_blendv_ps(r, one, _mm256_cmp_ps(r, one, _CMP_GT_OQ)); _mm256_store_ps(fc + k, acc);
  }
  _mm256_zeroupper();
}
__attribute__((target("avx2"))) static void avx2_i32(u64 n) {
  __m256i acc = _mm256_setzero_si256();
  for (u64 i = 0; i < n; i++) {
    __m256i v = _mm256_loadu_si256((const __m256i*)(buf1 + ((i * 32) & 0xffff)));
    acc = _mm256_add_epi32(_mm256_xor_si256(acc, _mm256_slli_epi32(v, 5)), _mm256_permutevar8x32_epi32(v, _mm256_and_si256(acc, _mm256_set1_epi32(7))));
  }
  sink = _mm256_extract_epi32(acc, 3); _mm256_zeroupper();
}

// ---- memory ----
static void load_seq(u64 n) { // plain 8-byte loads (x86 ordering)
  const u64* p = (const u64*)buf1; u64 s = 0;
  for (u64 i = 0; i < n; i++) { u64 k = (i * 8) & 2040; s += __atomic_load_n(p + k, __ATOMIC_RELAXED); s ^= __atomic_load_n(p + k + 1, __ATOMIC_RELAXED);
    s += __atomic_load_n(p + k + 2, __ATOMIC_RELAXED); s ^= __atomic_load_n(p + k + 3, __ATOMIC_RELAXED); }
  sink = s;
}
static void store_seq(u64 n) {
  u64* p = (u64*)buf2;
  for (u64 i = 0; i < n; i++) { u64 k = (i * 8) & 2040; for (int j = 0; j < 4; j++) __atomic_store_n(p + k + j, i, __ATOMIC_RELAXED); }
}
static u32 chain[4096];
static void load_chain(u64 n) { u32 x = 0; for (u64 i = 0; i < n; i++) x = __atomic_load_n(chain + x, __ATOMIC_RELAXED); sink = x; }
static void struct_copy(u64 n) { // loads and stores of small fields, as C++ game code does
  struct S { u32 a; float b; u64 c; uint16_t d, e; u32 f; }; S* s = (S*)buf1; S* d = (S*)buf2;
  for (u64 i = 0; i < n; i++) { u64 k = i & 1023; __asm__ volatile("" : : : "memory"); d[k].a = s[k].a + 1; d[k].b = s[k].b; d[k].c = s[k].c ^ i; d[k].d = s[k].e; d[k].f = s[k].f + s[k].d; }
}
static void repmovs(u64 n, size_t len) { for (u64 i = 0; i < n; i++) __movsb(buf2, buf1, len); }
static void movs64(u64 n) { repmovs(n, 64); }
static void movs4k(u64 n) { repmovs(n, 4096); }
static void movs1m(u64 n) { repmovs(n, 1 << 20); }
static void stos4k(u64 n) { for (u64 i = 0; i < n; i++) __stosb(buf2, 0, 4096); }
static void memcpy_crt(u64 n) { void* (*volatile f)(void*, const void*, size_t) = memcpy; for (u64 i = 0; i < n; i++) f(buf2, buf1, 200 + (i & 63)); }
static volatile LONG64 lk; alignas(16) static LONG64 lk128[2];
static void lock_xadd(u64 n) { for (u64 i = 0; i < n; i++) InterlockedExchangeAdd64(&lk, 3); }
static void lock_cmpxchg(u64 n) { LONG64 v = lk; for (u64 i = 0; i < n; i++) v = InterlockedCompareExchange64(&lk, v + 1, v); }
static void xchg_mem(u64 n) { LONG64 v = 1; for (u64 i = 0; i < n; i++) v = InterlockedExchange64(&lk, v + 1); sink = v; }
static void cmpxchg16(u64 n) { __int128* p = (__int128*)lk128; __int128 v = *p; for (u64 i = 0; i < n; i++) v = __sync_val_compare_and_swap(p, v, v + 1); sink = (u64)v; }

// ---- calls into Wine's DLLs (ARM64EC under FEX, x86-64 under Rosetta), callbacks, clocks, system calls ----
static void call_dll(u64 n) { for (u64 i = 0; i < n; i++) sink = GetLastError(); }
static void call_dll_args(u64 n) { for (u64 i = 0; i < n; i++) sink = CompareStringOrdinal(L"abcdEFGH", 8, L"abcdEFGH", 8, FALSE); }
static int __cdecl cmpi(const void* a, const void* b) { return *(const int*)a - *(const int*)b; }
static void callback(u64 n) { // bsearch in ucrtbase calls x86-64 code about 7 times; one operation = one bsearch
  static int v[128]; for (int i = 0; i < 128; i++) v[i] = i * 2; int key = 77; void* (*volatile f)(const void*, const void*, size_t, size_t, int(__cdecl*)(const void*, const void*)) = bsearch;
  for (u64 i = 0; i < n; i++) sink = (u64)f(&key, v, 128, 4, cmpi);
}
static void qpc(u64 n) { LARGE_INTEGER t; for (u64 i = 0; i < n; i++) QueryPerformanceCounter(&t); sink = t.QuadPart; }
static void rdtsc_(u64 n) { u64 s = 0; for (u64 i = 0; i < n; i++) s += __rdtsc(); sink = s; }
static void systime(u64 n) { FILETIME f; for (u64 i = 0; i < n; i++) GetSystemTimeAsFileTime(&f); sink = f.dwLowDateTime; }
static LONG(NTAPI* NtYield)(void);
static void syscall_yield(u64 n) { for (u64 i = 0; i < n; i++) NtYield(); }
static CRITICAL_SECTION cs; static SRWLOCK srw = SRWLOCK_INIT;
static void critsec(u64 n) { for (u64 i = 0; i < n; i++) { EnterCriticalSection(&cs); LeaveCriticalSection(&cs); } }
static void srwlock(u64 n) { for (u64 i = 0; i < n; i++) { AcquireSRWLockExclusive(&srw); ReleaseSRWLockExclusive(&srw); } }

// ---- kernel objects ----
static HANDLE ev_a, ev_b, sem_a, sem_b, many[64];
static void event_set(u64 n) { for (u64 i = 0; i < n; i++) { SetEvent(ev_a); ResetEvent(ev_a); } }
static void event_wait0(u64 n) { SetEvent(many[0]); for (u64 i = 0; i < n; i++) { WaitForSingleObject(ev_b, 0); } }
static void event_signal_wait(u64 n) { for (u64 i = 0; i < n; i++) { SetEvent(ev_a); WaitForSingleObject(ev_a, INFINITE); } }
static void sem_signal_wait(u64 n) { for (u64 i = 0; i < n; i++) { ReleaseSemaphore(sem_a, 1, nullptr); WaitForSingleObject(sem_a, INFINITE); } }
static void wfmo(u64 n, DWORD count) { for (u64 i = 0; i < n; i++) { SetEvent(many[count - 1]); WaitForMultipleObjects(count, many, FALSE, INFINITE); } }
static void wfmo2(u64 n) { wfmo(n, 2); }
static void wfmo16(u64 n) { wfmo(n, 16); }
static void wfmo64(u64 n) { wfmo(n, 64); }
struct PP { u64 n; int kind; };
static volatile LONG turn; 
static DWORD WINAPI pp_thread(void* p) {
  PP* a = (PP*)p;
  for (u64 i = 0; i < a->n; i++) {
    if (a->kind == 0) { WaitForSingleObject(ev_a, INFINITE); SetEvent(ev_b); }
    else if (a->kind == 1) { WaitForSingleObject(sem_a, INFINITE); ReleaseSemaphore(sem_b, 1, nullptr); }
    else if (a->kind == 2) { HANDLE h[2] = {many[1], ev_a}; WaitForMultipleObjects(2, h, FALSE, INFINITE); SetEvent(ev_b); }
    else { LONG v = 0; while (turn != 1) WaitOnAddress(&turn, &v, 4, INFINITE); InterlockedExchange(&turn, 0); WakeByAddressSingle((void*)&turn); }
  }
  return 0;
}
static void pingpong(u64 n, int kind) { // one operation = one round trip between two threads
  PP a = {n, kind}; HANDLE t = CreateThread(nullptr, 0, pp_thread, &a, 0, nullptr);
  for (u64 i = 0; i < n; i++) {
    if (kind == 0 || kind == 2) { SetEvent(ev_a); WaitForSingleObject(ev_b, INFINITE); }
    else if (kind == 1) { ReleaseSemaphore(sem_a, 1, nullptr); WaitForSingleObject(sem_b, INFINITE); }
    else { InterlockedExchange(&turn, 1); WakeByAddressSingle((void*)&turn); LONG v = 1; while (turn != 0) WaitOnAddress(&turn, &v, 4, INFINITE); }
  }
  WaitForSingleObject(t, INFINITE); CloseHandle(t);
}
static void pp_event(u64 n) { pingpong(n, 0); }
static void pp_sem(u64 n) { pingpong(n, 1); }
static void pp_wfmo(u64 n) { pingpong(n, 2); }
static void pp_address(u64 n) { pingpong(n, 3); }
static DWORD WINAPI nop_thread(void*) { return 0; }
static void thread_create(u64 n) { for (u64 i = 0; i < n; i++) { HANDLE t = CreateThread(nullptr, 0, nop_thread, nullptr, 0, nullptr); WaitForSingleObject(t, INFINITE); CloseHandle(t); } }

// ---- memory management ----
static DWORD WINAPI va_thread(void* p) {
  u64 n = *(u64*)p;
  for (u64 i = 0; i < n; i++) { char* m = (char*)VirtualAlloc(nullptr, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE); m[0] = m[32768] = 1; VirtualFree(m, 0, MEM_RELEASE); }
  return 0;
}
static DWORD WINAPI heap_thread(void* p) {
  u64 n = *(u64*)p; void* h[16] = {}; u32 r = GetCurrentThreadId();
  for (u64 i = 0; i < n; i++) { r = r * 1664525 + 1013904223; u32 k = (r >> 20) & 15; if (h[k]) free(h[k]); h[k] = malloc(16 + ((r >> 8) & 1023)); }
  for (void* x : h) free(x); return 0;
}
static void mt(u64 n, LPTHREAD_START_ROUTINE f, int threads) { // one operation = one alloc+free in one of the threads
  u64 each = n / threads + 1; HANDLE t[8]; for (int i = 0; i < threads; i++) t[i] = CreateThread(nullptr, 0, f, &each, 0, nullptr);
  WaitForMultipleObjects(threads, t, TRUE, INFINITE); for (int i = 0; i < threads; i++) CloseHandle(t[i]);
}
static void valloc1(u64 n) { va_thread(&n); }
static void valloc4(u64 n) { mt(n, va_thread, 4); }
static void heap1(u64 n) { heap_thread(&n); }
static void heap4(u64 n) { mt(n, heap_thread, 4); }

struct Test { const char* name; void (*run)(u64); };
static const Test tests[] = {
    {"ind1", ind1}, {"ind16", ind16}, {"ind1024", ind1024}, {"callret", callret}, {"fib20", fib20},
    {"int_mix", int_mix}, {"flags", flags}, {"scalar_f32", scalar_f32}, {"scalar_f64", scalar_f64}, {"sse4_mat", sse4_mat}, {"sse_bits", sse_bits}, {"avx2_f32", avx2_f32}, {"avx2_i32", avx2_i32},
    {"load_seq4", load_seq}, {"store_seq4", store_seq}, {"load_chain", load_chain}, {"struct_copy", struct_copy},
    {"movs64", movs64}, {"movs4k", movs4k}, {"movs1m", movs1m}, {"stos4k", stos4k}, {"memcpy_crt", memcpy_crt},
    {"lock_xadd", lock_xadd}, {"lock_cmpxchg", lock_cmpxchg}, {"xchg_mem", xchg_mem}, {"cmpxchg16", cmpxchg16},
    {"call_dll", call_dll}, {"call_dll_args", call_dll_args}, {"callback", callback}, {"qpc", qpc}, {"rdtsc", rdtsc_}, {"systime", systime}, {"syscall_yield", syscall_yield}, {"critsec", critsec}, {"srwlock", srwlock},
    {"event_set_reset", event_set}, {"event_poll", event_wait0}, {"event_signal_wait", event_signal_wait}, {"sem_signal_wait", sem_signal_wait}, {"wfmo2", wfmo2}, {"wfmo16", wfmo16}, {"wfmo64", wfmo64},
    {"pp_event", pp_event}, {"pp_sem", pp_sem}, {"pp_wfmo", pp_wfmo}, {"pp_address", pp_address}, {"thread_create", thread_create},
    {"valloc1", valloc1}, {"valloc4", valloc4}, {"heap1", heap1}, {"heap4", heap4},
};

// ---- first run of a large set of functions: the cost of translating new code ----
template <int N> NOINL u32 cold(u32 x, const u32* p) {
  u32 a = x + N, b = x ^ (N * 7919);
  if (a & 1) { b += p[N & 255] * (N | 1); a ^= b >> 3; } else { a -= p[(N + 3) & 255]; b = (b << 5) | (b >> 27); }
  for (int i = 0; i < (N & 3) + 1; i++) { a = a * 33 + p[(b + i) & 255]; b ^= a + N * 13; if (b > 0x80000000u + N) a++; }
  switch ((a ^ N) & 3) { case 0: a += b; break; case 1: a ^= b * 3; break; case 2: a -= b >> 1; break; default: a = b - N; }
  return a + b;
}
typedef u32 (*cold_t)(u32, const u32*);
template <int B, int... I> static void fill_cold(cold_t* t, std::integer_sequence<int, I...>) { static const cold_t a[] = {cold<B + I>...}; memcpy(t + B, a, sizeof a); }
static cold_t colds[4000]; static u32 cold_data[256];
struct Cold { int from, to; };
static DWORD WINAPI cold_thread(void* p) { Cold* c = (Cold*)p; u32 x = 1; for (int i = c->from; i < c->to; i++) x = colds[i](x, cold_data); return x; }
static void cold_all() {
  fill_cold<0>(colds, std::make_integer_sequence<int, 1000>()); fill_cold<1000>(colds, std::make_integer_sequence<int, 1000>());
  fill_cold<2000>(colds, std::make_integer_sequence<int, 1000>()); fill_cold<3000>(colds, std::make_integer_sequence<int, 1000>());
  for (u32 i = 0; i < 256; i++) cold_data[i] = i * 2654435761u;
  Cold one = {0, 1000}; double t0 = now(); cold_thread(&one); double t1 = now(); cold_thread(&one); double t2 = now();
  Cold c[3] = {{1000, 2000}, {2000, 3000}, {3000, 4000}}; HANDLE t[3]; double t3 = now();
  for (int i = 0; i < 3; i++) t[i] = CreateThread(nullptr, 0, cold_thread, &c[i], 0, nullptr);
  WaitForMultipleObjects(3, t, TRUE, INFINITE); double t4 = now();
  printf("cold_1thread\t%.2f\nwarm_after_cold\t%.3f\ncold_3threads\t%.2f\n", (t1 - t0) / 1000, (t2 - t1) / 1000, (t4 - t3) / 3000);
}

int main(int argc, char** argv) {
  LARGE_INTEGER f; QueryPerformanceFrequency(&f); qpc_ns = 1e9 / f.QuadPart;
  const char* mode = argc > 1 ? argv[1] : "micro";
  if (!strcmp(mode, "list")) { for (auto& t : tests) puts(t.name); return 0; }
  if (!strcmp(mode, "cold")) { cold_all(); return 0; }
  const char* filter = argc > 2 ? argv[2] : ""; int samples = argc > 3 ? atoi(argv[3]) : 7;
  fill_tgt(targets, std::make_integer_sequence<int, 1024>());
  u32 r = 1; for (auto& o : order_) { r = r * 1664525 + 1013904223; o = r >> 18; }
  for (u32 i = 0; i < 4096; i++) chain[i] = (i * 1103 + 977) & 4095;
  for (int i = 0; i < 1024; i++) { fa[i] = (i % 17) * 0.1f; fb[i] = (i % 13) * 0.07f; }
  for (u32 i = 0; i < sizeof buf1; i++) buf1[i] = (uint8_t)(i * 31 >> 3);
  ev_a = CreateEventW(nullptr, FALSE, FALSE, nullptr); ev_b = CreateEventW(nullptr, FALSE, FALSE, nullptr);
  sem_a = CreateSemaphoreW(nullptr, 0, 1000, nullptr); sem_b = CreateSemaphoreW(nullptr, 0, 1000, nullptr);
  for (auto& h : many) h = CreateEventW(nullptr, FALSE, FALSE, nullptr);
  InitializeCriticalSection(&cs); NtYield = (LONG(NTAPI*)(void))GetProcAddress(GetModuleHandleW(L"ntdll"), "NtYieldExecution");
  for (auto& t : tests) {
    if (*filter) { // comma separated list of names, or a part of one name
      char list[1024]; snprintf(list, sizeof list, ",%s,", filter); char name[64]; snprintf(name, sizeof name, ",%s,", t.name);
      if (strchr(filter, ',') ? !strstr(list, name) : !strstr(t.name, filter)) continue;
    }
    u64 n = 16; double dt = 0; // find a count that takes 4 ms or more
    for (;;) { double a = now(); t.run(n); dt = now() - a; if (dt > 4e6 || n > (1ull << 32)) break; n = dt < 4e5 ? n * 8 : (u64)(n * 5e6 / dt) + 1; }
    ResetEvent(ev_a); ResetEvent(ev_b);
    for (int i = 0; i < samples; i++) { double a = now(); t.run(n); double b = now(); printf("%s\t%.4f\n", t.name, (b - a) / n); }
    fflush(stdout);
  }
  return 0;
}
