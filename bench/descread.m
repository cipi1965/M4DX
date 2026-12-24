// SPDX-License-Identifier: LGPL-3.0-or-later
// descread: CPU cost of reading descriptors back from a descriptor heap (research/overhead.md, idea "cached
// descriptor heaps"). M4DX creates shader-visible heaps as UPLOAD, which is write-combined memory (device.rs
// `storage_options`), and uavres.rs `resolve_with` reads 16 bytes per table slot from them for every draw whose
// resources it has to know. Write-combined memory isn't cached for reads. No GPU work.
//
// A second thread writes 2,048 tables (24 bytes per slot). Then this thread looks up the first 1, 2, 4 or 8 slots of
// every table, each draw's table depending on the value read before (so the CPU can't overlap the draws).
// Columns: ns per draw, without the loop itself:
//   wc_two, cached_two   ID and address of every slot (today)
//   wc_id, cached_id     only the ID word
// Build: clang -arch x86_64 -O2 -fobjc-arc -framework Metal -framework Foundation bench/descread.m -o descread_x86
//        (Rosetta, like the default unix side; -arch arm64 for the native one)
// Run:   descread_x86     (under a second)
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdlib.h>

enum { TABLES = 2048, STEP = 1024, SLOTS = 16, REPS = 21 };
static uint8_t *P;
static int GEN;

static double now_ns(void) {
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom;
}
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }

static void *writer(void *arg) {
    (void)arg;
    uint8_t s[24];
    for (int i = 0; i < TABLES; i++) for (int j = 0; j < SLOTS; j++) {
        memset(s, i + j + GEN, sizeof s);
        memcpy(P + (size_t)i * STEP + j * 24, s, sizeof s);
    }
    GEN++;
    return NULL;
}

static double run(int slots, int words) {
    double t[REPS];
    static volatile uint64_t sink, zero;
    uint64_t none = zero;   // 0, but the compiler can't know
    for (int r = 0; r < REPS; r++) {
        pthread_t h;
        pthread_create(&h, NULL, writer, NULL);
        pthread_join(h, NULL);
        uint64_t s = 0;
        double t0 = now_ns();
        for (int i = 0; i < TABLES; i++) {
            // The odd multiplier visits every table once; `s & none` only adds the dependency.
            uint32_t table = ((uint32_t)i * 1229u + (uint32_t)(s & none)) % TABLES;
            for (int j = 0; j < slots; j++) {
                const volatile uint64_t *d = (const volatile uint64_t *)(P + (size_t)table * STEP + j * 24);
                s += d[0];
                if (words > 1) s += d[1];
            }
            s = s * 6364136223846793005ull + 1442695040888963407ull;
        }
        t[r] = (now_ns() - t0) / TABLES;
        sink += s;
    }
    qsort(t, REPS, sizeof *t, cmpd);
    return t[REPS / 2];
}

int main(void) { @autoreleasepool {
    id<MTLDevice> D = MTLCreateSystemDefaultDevice();
    NSUInteger bytes = TABLES * STEP;
    id<MTLBuffer> b[2] = { [D newBufferWithLength:bytes options:MTLResourceStorageModeShared | MTLResourceCPUCacheModeWriteCombined],
                           [D newBufferWithLength:bytes options:MTLResourceStorageModeShared] };
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
#if __x86_64__
    const char *arch = "x86-64 (Rosetta)";
#else
    const char *arch = "arm64";
#endif
    printf("# %s, macOS %s, %s\nslots,wc_two,wc_id,cached_two,cached_id\n", D.name.UTF8String,
           NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String, arch);
    P = b[1].contents;
    double loop = run(0, 0);
    for (int s = 1; s <= 8; s *= 2) {
        double v[4];
        for (int m = 0; m < 2; m++) {
            P = b[m].contents;
            for (int w = 0; w < 2; w++) v[m * 2 + w] = run(s, 2 - w) - loop;
        }
        printf("%d,%.1f,%.1f,%.1f,%.1f\n", s, v[0], v[1], v[2], v[3]);
    }
    return 0;
} }
