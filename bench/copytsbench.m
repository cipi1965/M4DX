// SPDX-License-Identifier: LGPL-3.0-or-later
// copytsbench: classic Metal vs Metal 4 GPU cost of copies, timestamps and command-buffer submission
// (research/m3vm4_copyts.md). Same work, same device, one classic MTLCommandQueue and one MTL4CommandQueue.
//
// Sections (argv[1]: copies | ts | sub | xq | all):
//   copies  one command buffer of copy ops per sample:
//             classic MTLBlitCommandEncoder, resources hazard-tracked (CT) or untracked (CU);
//             MTL4ComputeCommandEncoder copy ops, no barriers (M4) or a Blit->Blit barrier between ops (M4B).
//           Each sample runs right after a ~--heat ms ALU heater on the same queue, gated by an MTLSharedEvent
//           (as encbench --heat), so the GPU clock stays up and the heater never overlaps the sample.
//   ts      a 300-pass frame (one compute encoder + dispatch per pass, passes serialized) over 22 command buffers
//           with 600 timestamps (start + end of every pass), plus the variants' resolves:
//             classic: stage-boundary sampling (MTLComputePassDescriptor sampleBufferAttachments) with no GPU
//             resolve (CPU resolveCounterRange later), one blit resolveCounters at the frame end, or one per CB;
//             sampleCountersInBuffer at dispatch boundaries when the device supports it.
//             MTL4: writeTimestampWithGranularity (Precise / Relaxed) inside the pass encoder, or in an encoder of its
//             own (queue barrier + stamp), or command-buffer-level writeTimestampIntoHeap between encoders (M4DX's
//             EndQuery) with no GPU resolve, one resolveCounterHeap at the frame end, or one per CB (+ M4DX #224's
//             scratch copy).
//   sub     22 serialized passes per frame as 1 CB or 22 CBs: classic 1 commit / 22 commits; MTL4 1 CB /
//           commit:count:22 / 22 commits; and per CB (classic encode*Event, MTL4 queue wait/signal around each
//           commit): MTLSharedEvent wait+signal, signal only, wait on a value already reached, MTLEvent wait+signal.
//           Frames run back to back (2 in flight). Big (~200 us) and small (~20 us) passes.
//   xq      cross-queue hop through an MTLSharedEvent or an MTLEvent: classic->classic->classic, MTL4->MTL4->MTL4,
//           and the mixed classic->MTL4->classic (a copy chain through all three; checks the data arrives).
// Every arm of every test is checked once per round: copies against a CPU model of the expected bytes (the target
// is poisoned first), ts/sub against the other arms' output (a serial integer hash chain: a missing dependency
// changes it) and the timestamps for zero / error values and order.
// Method: arms interleaved per round (forward order on even rounds, reversed on odd: ABBA), --rounds rounds,
// each arm sample = median of --reps samples (copies) or frames (ts, sub). The GPU clock (IOReport, bench/gpufreq.h)
// is sampled around every arm sample; rounds whose arms' clocks differ by > 10 % are dropped from the summary.
// GPU time: classic MTLCommandBuffer GPUStartTime/GPUEndTime, MTL4 MTL4CommitFeedback GPUStartTime/GPUEndTime.
// Output: CSV, "raw,..." per arm sample and "sum,..." per arm (medians over kept rounds; Mcycles = ms x MHz / 1000).
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          -framework IOKit -framework CoreFoundation -lIOReport bench/copytsbench.m -o copytsbench
// Run:   ./copytsbench [all|copies|ts|sub|xq] [--rounds 8] [--reps 15] [--heat 2]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <mach/mach_time.h>
#include <stdlib.h>

#define MB (1u << 20)

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void heat(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid & 1023) * 1e-3f, y = 1.0f;
    for (uint i = 0; i < iters; i++) { x = fma(x, 1.000001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    if (x == 12345.0f) out[tid & 1023] = y;
}
// Serial dependency chain: each pass reads and rewrites the buffer, so a missing order between passes changes the result.
kernel void chain(device uint *buf [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    uint x = buf[tid];
    for (uint i = 0; i < iters; i++) x = (x * 1664525u + 1013904223u) ^ (x >> 15);
    buf[tid] = x;
}
)MSL";

static id<MTLDevice> dev;
static id<MTLCommandQueue> cq, cq2;
static id<MTL4CommandQueue> mq, mq2;
static id<MTLResidencySet> rs;
static id<MTLComputePipelineState> psHeat, psChain;
static gpuf gF;
static int gHaveF;
static int gRounds = 8, gReps = 15;
static double gHeatMs = 2.0;
static volatile int gGpuErr;

static void die(const char *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m, e ? e.localizedDescription.UTF8String : ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) {
    if (n <= 0) return 0;
    double *t = malloc(n * sizeof(double)); memcpy(t, v, n * sizeof(double));
    qsort(t, n, sizeof(double), cmpd);
    double m = n & 1 ? t[n / 2] : 0.5 * (t[n / 2 - 1] + t[n / 2]);
    free(t); return m;
}
static double now_us(void) {
    static mach_timebase_info_data_t tb; if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1000.0;
}
static id<MTLBuffer> newBuf(NSUInteger n, MTLResourceOptions o) {
    id<MTLBuffer> b = [dev newBufferWithLength:n options:o];
    if (!b) die("buffer", nil);
    [rs addAllocation:b];
    return b;
}
static id<MTLTexture> newTex(MTLPixelFormat f, int w, int h, BOOL tracked) {
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    d.storageMode = MTLStorageModePrivate;
    d.usage = MTLTextureUsageShaderRead;
    d.hazardTrackingMode = tracked ? MTLHazardTrackingModeTracked : MTLHazardTrackingModeUntracked;
    id<MTLTexture> t = [dev newTextureWithDescriptor:d];
    if (!t) die("texture", nil);
    [rs addAllocation:t];
    return t;
}
static void classicWait(id<MTLCommandBuffer> cb) {
    [cb commit]; [cb waitUntilCompleted];
    if (cb.error) die("classic GPU error", cb.error);
}

// ---------------------------------------------------------------- heater (both queue types, same shader and size)
static id<MTLBuffer> heatOut, heatArg;
static id<MTL4ArgumentTable> heatTable;
static id<MTL4CommandAllocator> heatAlloc[2];
static int heatAi;
static id<MTLSharedEvent> gateEv;
static uint64_t gateVal;

static void encHeatClassic(id<MTLCommandBuffer> cb) {
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:psHeat]; [e setBuffer:heatOut offset:0 atIndex:0]; [e setBuffer:heatArg offset:0 atIndex:1];
    [e dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [e endEncoding];
}
static id<MTL4CommandBuffer> encHeatMTL4(void) {
    id<MTL4CommandAllocator> a = heatAlloc[heatAi++ & 1];
    [a reset];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:a];
    id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:psHeat]; [e setArgumentTable:heatTable];
    [e dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [e endEncoding]; [cb endCommandBuffer];
    return cb;
}
// Heater on the classic queue; the next classic CB waits for gateVal.
static void heatClassic(void) {
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    encHeatClassic(cb);
    [cb encodeSignalEvent:gateEv value:++gateVal];
    [cb commit];
}
// Heater on the MTL4 queue; the queue waits for it before anything committed afterwards.
static void heatMTL4(void) {
    id<MTL4CommandBuffer> cb = encHeatMTL4();
    id<MTL4CommandBuffer> arr[1] = { cb };
    [mq commit:arr count:1];
    [mq signalEvent:gateEv value:++gateVal];
    [mq waitForEvent:gateEv value:gateVal];
}
static double mtl4CommitWait(id<MTL4CommandBuffer> cb, id<MTL4CommandQueue> q) {
    id<MTL4CommandBuffer> arr[1] = { cb };
    dispatch_semaphore_t s = dispatch_semaphore_create(0);
    __block double us = 0; __block NSError *err = nil;
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { us = (fb.GPUEndTime - fb.GPUStartTime) * 1e6; err = fb.error; dispatch_semaphore_signal(s); }];
    [q commit:arr count:1 options:o];
    dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
    if (err) die("MTL4 GPU error", err);
    return us;
}
static void calibrateHeater(void) {
    uint32_t iters = 256;
    for (int r = 0; r < 12; r++) {
        *(uint32_t *)heatArg.contents = iters;
        double ms = mtl4CommitWait(encHeatMTL4(), mq) / 1000.0;
        if (ms <= 0) ms = 0.001;
        double sc = gHeatMs / ms; if (sc > 8) sc = 8; if (sc < 0.125) sc = 0.125;
        iters = (uint32_t)(iters * sc); if (!iters) iters = 1;
        if (r >= 6 && ms > gHeatMs * 0.8 && ms < gHeatMs * 1.25) break;
    }
    *(uint32_t *)heatArg.contents = iters;
    fprintf(stderr, "heater: %u iterations for ~%.1f ms\n", iters, gHeatMs);
}
// ~2 s of back-to-back heater work on both queues, to reach sustained clocks.
static void gpuWarmup(double secs) {
    double t0 = now_us();
    while (now_us() - t0 < secs * 1e6) @autoreleasepool {
        id<MTLCommandBuffer> cb = [cq commandBuffer]; encHeatClassic(cb); classicWait(cb);
        mtl4CommitWait(encHeatMTL4(), mq);
    }
}

// ---------------------------------------------------------------- generic ABBA runner
#define MAXARMS 16
#define NMET 6
typedef struct { double v[NMET]; } Met;
typedef Met (^ArmFn)(void);
typedef BOOL (^CheckFn)(char *msg, size_t cap);

static double armMHz(CFDictionaryRef a, CFDictionaryRef b) {
    if (!gHaveF) return 0;
    gpuf_delta d; gpuf_diff(a, b, &d);
    double act, mhz, top; gpuf_stats(&gF, &d, &act, &mhz, &top);
    return mhz;
}

// Runs every arm once per round (ABBA order), checks each arm once per round, prints raw rows and a summary.
// metNames: names of v[0..nmet-1]; v[0] is GPU us (Mcycles are derived from it). ref = arm index ratios are against.
static void runTest(const char *section, const char *test, int narms, const char **arms, ArmFn __strong fns[], CheckFn __strong checks[],
                    int nmet, const char **metNames, int ref) {
    if (narms > MAXARMS) die("too many arms", nil);
    double mhz[64][MAXARMS]; Met m[64][MAXARMS]; int ok[MAXARMS];
    for (int a = 0; a < narms; a++) ok[a] = 1;
    int R = gRounds > 64 ? 64 : gRounds;
    fprintf(stderr, "[%s] %s\n", section, test);
    // one untimed warm pass over all arms (first-use costs, page-ins)
    for (int a = 0; a < narms; a++) @autoreleasepool { fns[a](); }
    for (int r = 0; r < R; r++) {
        for (int k = 0; k < narms; k++) @autoreleasepool {
            int a = (r & 1) ? narms - 1 - k : k;
            CFDictionaryRef s0 = gHaveF ? gpuf_sample(&gF) : NULL;
            m[r][a] = fns[a]();
            CFDictionaryRef s1 = gHaveF ? gpuf_sample(&gF) : NULL;
            mhz[r][a] = armMHz(s0, s1);
            if (s0) CFRelease(s0);
            if (s1) CFRelease(s1);
            if (gGpuErr) die("GPU error in a completion handler", nil);
        }
        for (int a = 0; a < narms; a++) @autoreleasepool {
            char msg[256] = "";
            if (checks && checks[a] && !checks[a](msg, sizeof msg)) {
                if (ok[a]) fprintf(stderr, "CHECK FAILED: %s / %s / %s: %s\n", section, test, arms[a], msg);
                ok[a] = 0;
            }
        }
        for (int a = 0; a < narms; a++) {
            printf("raw,%s,%s,%s,%d,%.0f", section, test, arms[a], r, mhz[r][a]);
            for (int i = 0; i < nmet; i++) printf(",%.3f", m[r][a].v[i]);
            printf("\n");
        }
        fflush(stdout);
    }
    // keep rounds whose arm clocks agree within 10 %
    int keep[64], nk = 0;
    for (int r = 0; r < R; r++) {
        double lo = 1e9, hi = 0;
        for (int a = 0; a < narms; a++) { if (mhz[r][a] < lo) lo = mhz[r][a]; if (mhz[r][a] > hi) hi = mhz[r][a]; }
        keep[r] = !gHaveF || (lo > 0 && hi / lo <= 1.10);
        nk += keep[r];
    }
    int useAll = nk < 3;
    for (int a = 0; a < narms; a++) {
        double v[64], f[64], ratio[64]; int n = 0;
        printf("sum,%s,%s,%s,%d%s", section, test, arms[a], useAll ? R : nk, useAll ? (R < 3 ? "(all)" : "(all; clocks differed)") : "");
        for (int r = 0; r < R; r++) if (useAll || keep[r]) { f[n] = mhz[r][a]; ratio[n] = m[r][ref].v[0] > 0 ? m[r][a].v[0] / m[r][ref].v[0] : 0; n++; }
        double fm = median(f, n);
        for (int i = 0; i < nmet; i++) {
            n = 0;
            for (int r = 0; r < R; r++) if (useAll || keep[r]) v[n++] = m[r][a].v[i];
            double md = median(v, n);
            if (i == 0) printf(",MHz=%.0f,%s=%.2f,Mcycles=%.4f,ratio_vs_%s=%.3f", fm, metNames[0], md, md / 1000.0 * fm / 1000.0, arms[ref], median(ratio, n));
            else printf(",%s=%.2f", metNames[i], md);
        }
        printf(",check=%s\n", ok[a] ? "ok" : "FAIL");
    }
    fflush(stdout);
}

// ---------------------------------------------------------------- copies
@interface RSet : NSObject
@property id<MTLBuffer> up, src, dst;
@property id<MTLTexture> t8, tBig, t16s, t16d, t8s, t8d;
@property NSMutableArray<id<MTLTexture>> *opt;
@end
@implementation RSet @end

static RSet *setT, *setU;                 // hazard-tracked (classic CT arm) and untracked (CU, M4, M4B arms)
static id<MTLBuffer> poisonBuf, stage16, rb;
static uint8_t *upData, *data16;          // CPU copies of the source contents
static const uint8_t POISON = 0xCD;

static RSet *makeSet(BOOL tracked) {
    MTLResourceOptions h = tracked ? MTLResourceHazardTrackingModeTracked : MTLResourceHazardTrackingModeUntracked;
    RSet *s = [RSet new];
    s.up = newBuf(64 * MB, MTLResourceStorageModeShared | h);
    s.src = newBuf(64 * MB, MTLResourceStorageModePrivate | h);
    s.dst = newBuf(64 * MB, MTLResourceStorageModePrivate | h);
    s.t8 = newTex(MTLPixelFormatRGBA8Unorm, 1024, 1024, tracked);
    s.tBig = newTex(MTLPixelFormatRGBA8Unorm, 4096, 4096, tracked);
    s.t16s = newTex(MTLPixelFormatRGBA16Float, 2048, 2048, tracked);
    s.t16d = newTex(MTLPixelFormatRGBA16Float, 2048, 2048, tracked);
    s.t8s = newTex(MTLPixelFormatRGBA8Unorm, 1024, 1024, tracked);
    s.t8d = newTex(MTLPixelFormatRGBA8Unorm, 1024, 1024, tracked);
    s.opt = [NSMutableArray array];
    for (int i = 0; i < 16; i++) [s.opt addObject:newTex(MTLPixelFormatRGBA8Unorm, 1024, 1024, tracked)];
    memcpy(s.up.contents, upData, 64 * MB);
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    [b copyFromBuffer:s.up sourceOffset:0 toBuffer:s.src destinationOffset:0 size:64 * MB];
    [b copyFromBuffer:stage16 sourceOffset:0 sourceBytesPerRow:2048 * 8 sourceBytesPerImage:2048 * 2048 * 8
           sourceSize:MTLSizeMake(2048, 2048, 1) toTexture:s.t16s destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
    [b copyFromBuffer:s.up sourceOffset:8 * MB sourceBytesPerRow:4096 sourceBytesPerImage:4 * MB
           sourceSize:MTLSizeMake(1024, 1024, 1) toTexture:s.t8s destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
    [b endEncoding];
    classicWait(cb);
    return s;
}

// One encoder abstraction over a classic blit encoder and an MTL4 compute encoder (copy ops).
typedef struct {
    __unsafe_unretained id<MTLBlitCommandEncoder> b;
    __unsafe_unretained id<MTL4ComputeCommandEncoder> m;
    BOOL bar; int n;
} E;
static void pre(E *e) {
    if (e->m && e->bar && e->n) [e->m barrierAfterEncoderStages:MTLStageBlit beforeEncoderStages:MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
    e->n++;
}
static void eBuf(E *e, id<MTLBuffer> s, NSUInteger so, id<MTLBuffer> d, NSUInteger dof, NSUInteger n) {
    pre(e);
    if (e->b) [e->b copyFromBuffer:s sourceOffset:so toBuffer:d destinationOffset:dof size:n];
    else [e->m copyFromBuffer:s sourceOffset:so toBuffer:d destinationOffset:dof size:n];
}
static void eB2T(E *e, id<MTLBuffer> s, NSUInteger so, NSUInteger bpr, int w, int h, id<MTLTexture> t, int x, int y) {
    pre(e);
    MTLSize sz = MTLSizeMake(w, h, 1); MTLOrigin o = MTLOriginMake(x, y, 0);
    if (e->b) [e->b copyFromBuffer:s sourceOffset:so sourceBytesPerRow:bpr sourceBytesPerImage:bpr * h sourceSize:sz toTexture:t destinationSlice:0 destinationLevel:0 destinationOrigin:o];
    else [e->m copyFromBuffer:s sourceOffset:so sourceBytesPerRow:bpr sourceBytesPerImage:bpr * h sourceSize:sz toTexture:t destinationSlice:0 destinationLevel:0 destinationOrigin:o];
}
static void eT2T(E *e, id<MTLTexture> s, int sx, int sy, int w, int h, id<MTLTexture> d, int dx, int dy) {
    pre(e);
    MTLOrigin so = MTLOriginMake(sx, sy, 0), dO = MTLOriginMake(dx, dy, 0); MTLSize sz = MTLSizeMake(w, h, 1);
    if (e->b) [e->b copyFromTexture:s sourceSlice:0 sourceLevel:0 sourceOrigin:so sourceSize:sz toTexture:d destinationSlice:0 destinationLevel:0 destinationOrigin:dO];
    else [e->m copyFromTexture:s sourceSlice:0 sourceLevel:0 sourceOrigin:so sourceSize:sz toTexture:d destinationSlice:0 destinationLevel:0 destinationOrigin:dO];
}
static void eT2Tall(E *e, id<MTLTexture> s, id<MTLTexture> d) {
    pre(e);
    if (e->b) [e->b copyFromTexture:s toTexture:d]; else [e->m copyFromTexture:s toTexture:d];
}
static void eFill(E *e, id<MTLBuffer> b, NSUInteger off, NSUInteger n, uint8_t v) {
    pre(e);
    if (e->b) [e->b fillBuffer:b range:NSMakeRange(off, n) value:v]; else [e->m fillBuffer:b range:NSMakeRange(off, n) value:v];
}
static void eOpt(E *e, id<MTLTexture> t) {
    pre(e);
    if (e->b) [e->b optimizeContentsForGPUAccess:t]; else [e->m optimizeContentsForGPUAccess:t];
}

typedef enum { DST_BUF, DST_T8, DST_TBIG, DST_T16D, DST_T8D, DST_OPT } DstKind;
typedef struct { const char *name; DstKind dst; NSUInteger rbBytes; int split; } CopyTest;
// split: the ops after index `split` go into a second encoder that waits for the first (dependent ops).
enum { CT_B2B_SMALL, CT_B2B_LARGE, CT_B2B_UPLOAD, CT_B2T_TILES, CT_B2T_FULL, CT_T2T_FULL, CT_T2T_REGIONS, CT_FILL_SMALL,
       CT_FILL_LARGE, CT_B2T_OPTBASE, CT_B2T_OPT, CT_N };
static const CopyTest kTests[CT_N] = {
    { "b2b 512x256B private", DST_BUF, 128 * 1024, 0 },
    { "b2b 4x16MB private", DST_BUF, 64 * MB, 0 },
    { "b2b 4x16MB shared->private (upload)", DST_BUF, 64 * MB, 0 },
    { "b2t 64 tiles 128x128 rgba8", DST_T8, 4 * MB, 0 },
    { "b2t 4096x4096 rgba8", DST_TBIG, 64 * MB, 0 },
    { "t2t 2048x2048 rgba16f whole", DST_T16D, 32 * MB, 0 },
    { "t2t 64 regions 128x128 rgba8", DST_T8D, 4 * MB, 0 },
    { "fill 256x4KB", DST_BUF, 2 * MB, 0 },
    { "fill 64MB", DST_BUF, 64 * MB, 0 },
    { "b2t 16x1024x1024 rgba8 (2 encoders)", DST_OPT, 64 * MB, 16 },
    { "b2t 16x1024x1024 rgba8 + optimizeContentsForGPUAccess", DST_OPT, 64 * MB, 16 },
};

// Encodes test t's ops. split handling is done by the caller through nextEncoder.
static void encodeOps(int t, RSet *s, E *e, void (^nextEncoder)(void)) {
    switch (t) {
    case CT_B2B_SMALL: for (int i = 0; i < 512; i++) eBuf(e, s.src, i * 512, s.dst, (511 - i) * 256, 256); break;
    case CT_B2B_LARGE: for (int i = 0; i < 4; i++) eBuf(e, s.src, i * 16 * MB, s.dst, (3 - i) * 16 * MB, 16 * MB); break;
    case CT_B2B_UPLOAD: for (int i = 0; i < 4; i++) eBuf(e, s.up, i * 16 * MB, s.dst, (3 - i) * 16 * MB, 16 * MB); break;
    case CT_B2T_TILES: for (int i = 0; i < 64; i++) eB2T(e, s.up, i * 65536, 512, 128, 128, s.t8, (i % 8) * 128, (i / 8) * 128); break;
    case CT_B2T_FULL: eB2T(e, s.up, 0, 16384, 4096, 4096, s.tBig, 0, 0); break;
    case CT_T2T_FULL: eT2Tall(e, s.t16s, s.t16d); break;
    case CT_T2T_REGIONS:
        for (int i = 0; i < 64; i++) eT2T(e, s.t8s, (i % 8) * 128, (i / 8) * 128, 128, 128, s.t8d, (7 - i % 8) * 128, (7 - i / 8) * 128);
        break;
    case CT_FILL_SMALL: for (int i = 0; i < 256; i++) eFill(e, s.dst, i * 8192, 4096, (uint8_t)(i * 3 + 1)); break;
    case CT_FILL_LARGE: eFill(e, s.dst, 0, 64 * MB, 0x5A); break;
    case CT_B2T_OPTBASE:
    case CT_B2T_OPT:
        for (int i = 0; i < 16; i++) eB2T(e, s.up, i * 4 * MB, 4096, 1024, 1024, s.opt[i], 0, 0);
        nextEncoder();
        if (t == CT_B2T_OPT) for (int i = 0; i < 16; i++) eOpt(e, s.opt[i]);
        break;
    }
}

typedef enum { ARM_CT, ARM_CU, ARM_M4, ARM_M4B } CopyArm;
static const char *kCopyArms[] = { "classic blit tracked", "classic blit untracked", "MTL4 compute copy", "MTL4 compute copy + barrier each" };
static id<MTL4CommandAllocator> copyAlloc;
static id<MTLFence> copyFence;

static void encodeClassic(int t, RSet *s, id<MTLCommandBuffer> cb) {
    __block id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    __block E e = { b, nil, NO, 0 };
    encodeOps(t, s, &e, ^{
        [b updateFence:copyFence]; [b endEncoding];
        b = [cb blitCommandEncoder]; [b waitForFence:copyFence];
        e.b = b;
    });
    [b endEncoding];
}
static id<MTL4CommandBuffer> encodeMTL4(int t, RSet *s, BOOL bar) {
    [copyAlloc reset];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:copyAlloc];
    __block id<MTL4ComputeCommandEncoder> m = [cb computeCommandEncoder];
    __block E e = { nil, m, bar, 0 };
    encodeOps(t, s, &e, ^{
        [m endEncoding];
        m = [cb computeCommandEncoder];
        [m barrierAfterQueueStages:MTLStageBlit beforeStages:MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
        e.m = m; e.n = 0;
    });
    [m endEncoding];
    [cb endCommandBuffer];
    return cb;
}
// One timed sample of arm a: heater, then the copy command buffer alone. Returns GPU us.
static double copySample(int t, int a, BOOL heat) {
    if (a == ARM_CT || a == ARM_CU) {
        RSet *s = a == ARM_CT ? setT : setU;
        if (heat) heatClassic();
        id<MTLCommandBuffer> cb = [cq commandBuffer];
        if (heat) [cb encodeWaitForEvent:gateEv value:gateVal];
        encodeClassic(t, s, cb);
        classicWait(cb);
        return (cb.GPUEndTime - cb.GPUStartTime) * 1e6;
    }
    if (heat) heatMTL4();
    return mtl4CommitWait(encodeMTL4(t, setU, a == ARM_M4B), mq);
}

static void texDims(DstKind k, int *w, int *h, int *bpp) {
    *w = 1024; *h = 1024; *bpp = 4;
    if (k == DST_TBIG) { *w = 4096; *h = 4096; }
    if (k == DST_T16D) { *w = 2048; *h = 2048; *bpp = 8; }
}
static NSArray<id<MTLTexture>> *dstTextures(DstKind k, RSet *s) {
    switch (k) {
    case DST_T8: return @[s.t8];
    case DST_TBIG: return @[s.tBig];
    case DST_T16D: return @[s.t16d];
    case DST_T8D: return @[s.t8d];
    case DST_OPT: return s.opt;
    default: return @[];
    }
}
// Poisons test t's destination in set s (classic queue, waited).
static void poison(int t, RSet *s) {
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    if (kTests[t].dst == DST_BUF) [b copyFromBuffer:poisonBuf sourceOffset:0 toBuffer:s.dst destinationOffset:0 size:64 * MB];
    else {
        int w, h, bpp; texDims(kTests[t].dst, &w, &h, &bpp);
        for (id<MTLTexture> tx in dstTextures(kTests[t].dst, s))
            [b copyFromBuffer:poisonBuf sourceOffset:0 sourceBytesPerRow:w * bpp sourceBytesPerImage:w * h * bpp sourceSize:MTLSizeMake(w, h, 1)
                    toTexture:tx destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
    }
    [b endEncoding];
    classicWait(cb);
}
static void readback(int t, RSet *s) {
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    if (kTests[t].dst == DST_BUF) [b copyFromBuffer:s.dst sourceOffset:0 toBuffer:rb destinationOffset:0 size:kTests[t].rbBytes];
    else {
        int w, h, bpp; texDims(kTests[t].dst, &w, &h, &bpp);
        NSUInteger off = 0;
        for (id<MTLTexture> tx in dstTextures(kTests[t].dst, s)) {
            [b copyFromTexture:tx sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, 1)
                      toBuffer:rb destinationOffset:off destinationBytesPerRow:w * bpp destinationBytesPerImage:w * h * bpp];
            off += (NSUInteger)w * h * bpp;
        }
    }
    [b endEncoding];
    classicWait(cb);
}
// CPU model of test t's destination after the copies (rbBytes bytes, as readback lays them out).
static uint8_t *expected(int t) {
    NSUInteger n = kTests[t].rbBytes;
    uint8_t *x = malloc(n); memset(x, POISON, n);
    switch (t) {
    case CT_B2B_SMALL: for (int i = 0; i < 512; i++) memcpy(x + (511 - i) * 256, upData + i * 512, 256); break;
    case CT_B2B_LARGE: case CT_B2B_UPLOAD: for (int i = 0; i < 4; i++) memcpy(x + (3 - i) * 16 * MB, upData + i * 16 * MB, 16 * MB); break;
    case CT_B2T_TILES:
        for (int i = 0; i < 64; i++) for (int y = 0; y < 128; y++)
            memcpy(x + (((i / 8) * 128 + y) * 1024 + (i % 8) * 128) * 4, upData + i * 65536 + y * 512, 512);
        break;
    case CT_B2T_FULL: case CT_B2T_OPTBASE: case CT_B2T_OPT: memcpy(x, upData, 64 * MB); break;
    case CT_T2T_FULL: memcpy(x, data16, 32 * MB); break;
    case CT_T2T_REGIONS: {
        const uint8_t *s8 = upData + 8 * MB;
        for (int i = 0; i < 64; i++) for (int y = 0; y < 128; y++) {
            int sx = (i % 8) * 128, sy = (i / 8) * 128 + y, dx = (7 - i % 8) * 128, dy = (7 - i / 8) * 128 + y;
            memcpy(x + (dy * 1024 + dx) * 4, s8 + (sy * 1024 + sx) * 4, 512);
        }
        break;
    }
    case CT_FILL_SMALL: for (int i = 0; i < 256; i++) memset(x + i * 8192, (uint8_t)(i * 3 + 1), 4096); break;
    case CT_FILL_LARGE: memset(x, 0x5A, 64 * MB); break;
    }
    return x;
}

static void sectionCopies(void) {
    upData = malloc(64 * MB);
    uint64_t z = 0x9E3779B97F4A7C15ull;
    for (size_t i = 0; i < 64 * MB / 8; i++) { z ^= z << 13; z ^= z >> 7; z ^= z << 17; ((uint64_t *)upData)[i] = z; }
    data16 = malloc(32 * MB);
    for (size_t i = 0; i < 16 * MB; i++) ((uint16_t *)data16)[i] = ((uint16_t *)upData)[i] & 0xBFFF;   // finite halfs only
    poisonBuf = newBuf(64 * MB, MTLResourceStorageModeShared); memset(poisonBuf.contents, POISON, 64 * MB);
    stage16 = newBuf(32 * MB, MTLResourceStorageModeShared); memcpy(stage16.contents, data16, 32 * MB);
    rb = newBuf(64 * MB, MTLResourceStorageModeShared);
    setT = makeSet(YES);
    setU = makeSet(NO);
    [rs commit];
    copyAlloc = [dev newCommandAllocator];
    copyFence = [dev newFence];
    const char *mn[] = { "gpu_us", "min_us" };
    for (int t = 0; t < CT_N; t++) {
        uint8_t *exp = expected(t);
        ArmFn fns[4]; CheckFn chk[4];
        for (int a = 0; a < 4; a++) {
            fns[a] = ^Met {
                double *s = malloc(gReps * sizeof(double));
                for (int i = 0; i < gReps; i++) @autoreleasepool { s[i] = copySample(t, a, YES); }
                Met m = {{ median(s, gReps), 0 }};
                qsort(s, gReps, sizeof(double), cmpd); m.v[1] = s[0];
                free(s); return m;
            };
            chk[a] = ^BOOL(char *msg, size_t cap) {
                RSet *s = a == ARM_CT ? setT : setU;
                poison(t, s);
                copySample(t, a, NO);
                readback(t, s);
                const uint8_t *g = rb.contents;
                for (NSUInteger i = 0; i < kTests[t].rbBytes; i++)
                    if (g[i] != exp[i]) { snprintf(msg, cap, "byte %lu: got %02x expected %02x", (unsigned long)i, g[i], exp[i]); return NO; }
                return YES;
            };
        }
        runTest("copies", kTests[t].name, 4, kCopyArms, fns, chk, 2, mn, ARM_CT);
        free(exp);
    }
}

// ---------------------------------------------------------------- frames (ts and sub sections)
#define MAXCB 32
#define SLOTS 2
typedef struct { double st[MAXCB], en[MAXCB]; int n; } FrameRec;
static id<MTL4CommandAllocator> fAlloc[SLOTS][MAXCB];
static id<MTLBuffer> chainBuf, argBuf;     // chainBuf: 64K uints; argBuf: iters at 0 (ts), 16 (sub big), 32 (sub small)
static id<MTL4ArgumentTable> chainTab[3];
static id<MTLFence> cFence, mF1, mF2;

static uint64_t chainHash(void) {
    const uint32_t *p = chainBuf.contents; uint64_t h = 1469598103934665603ull;
    for (int i = 0; i < 65536; i++) { h ^= p[i]; h *= 1099511628211ull; }
    return h;
}
static void chainReset(void) { uint32_t *p = chainBuf.contents; for (int i = 0; i < 65536; i++) p[i] = (uint32_t)i * 2654435761u; }

static void classicPassEncoder(id<MTLComputeCommandEncoder> e, int argIdx, uint32_t threads) {
    [e waitForFence:cFence];
    [e setComputePipelineState:psChain];
    [e setBuffer:chainBuf offset:0 atIndex:0];
    [e setBuffer:argBuf offset:16 * argIdx atIndex:1];
    [e dispatchThreads:MTLSizeMake(threads, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
    [e updateFence:cFence];
}
static void mtl4PassBody(id<MTL4ComputeCommandEncoder> e, int argIdx, uint32_t threads) {
    [e barrierAfterQueueStages:MTLStageDispatch | MTLStageBlit beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
    [e setComputePipelineState:psChain];
    [e setArgumentTable:chainTab[argIdx]];
    [e dispatchThreads:MTLSizeMake(threads, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
}

// Frame encoder: commits one frame using slot `slot`; arranges rec to be filled and `done` signalled when it completes.
typedef void (^FrameFn)(int slot, FrameRec *rec, dispatch_semaphore_t done);

static void classicTrack(id<MTLCommandBuffer> cb, FrameRec *rec, int i, BOOL last, dispatch_semaphore_t done) {
    [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
        rec->st[i] = c.GPUStartTime; rec->en[i] = c.GPUEndTime;
        if (c.error) { fprintf(stderr, "GPU error: %s\n", c.error.localizedDescription.UTF8String); gGpuErr = 1; }
        if (last) dispatch_semaphore_signal(done);
    }];
}
static MTL4CommitOptions *mtl4Track(FrameRec *rec, int i, BOOL last, dispatch_semaphore_t done) {
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
        rec->st[i] = fb.GPUStartTime; rec->en[i] = fb.GPUEndTime;
        if (fb.error) { fprintf(stderr, "GPU error: %s\n", fb.error.localizedDescription.UTF8String); gGpuErr = 1; }
        if (last) dispatch_semaphore_signal(done);
    }];
    return o;
}
static id<MTL4CommandBuffer> mtl4CB(int slot, int i) {
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:fAlloc[slot][i]];
    return cb;
}

// Runs warm + F frames back to back with SLOTS frames in flight. Returns medians: span, sum of gaps between the
// frame's command buffers (or commits), median gap, gap to the previous frame, sum of CB busy.
static Met runFrames(FrameFn fn, int F, int warm) {
    int N = F + warm;
    FrameRec *recs = calloc(N, sizeof(FrameRec));
    NSMutableArray<dispatch_semaphore_t> *done = [NSMutableArray arrayWithCapacity:N];
    for (int f = 0; f < N; f++) @autoreleasepool {
        int slot = f % SLOTS;
        if (f >= SLOTS) dispatch_semaphore_wait(done[f - SLOTS], DISPATCH_TIME_FOREVER);   // that slot's frame is complete
        for (int i = 0; i < MAXCB; i++) [fAlloc[slot][i] reset];
        [done addObject:dispatch_semaphore_create(0)];
        fn(slot, &recs[f], done[f]);
    }
    for (int f = N - SLOTS < 0 ? 0 : N - SLOTS; f < N; f++) dispatch_semaphore_wait(done[f], DISPATCH_TIME_FOREVER);
    double *span = calloc(F, sizeof(double)), *gsum = calloc(F, sizeof(double)), *gmed = calloc(F, sizeof(double));
    double *inter = calloc(F, sizeof(double)), *busy = calloc(F, sizeof(double)), g[MAXCB];
    for (int k = 0; k < F; k++) {
        FrameRec *r = &recs[warm + k];
        span[k] = (r->en[r->n - 1] - r->st[0]) * 1e6;
        double s = 0, b = 0;
        for (int i = 0; i < r->n; i++) b += (r->en[i] - r->st[i]) * 1e6;
        for (int i = 1; i < r->n; i++) { g[i - 1] = (r->st[i] - r->en[i - 1]) * 1e6; s += g[i - 1] > 0 ? g[i - 1] : 0; }
        gsum[k] = r->n > 1 ? s : -1; gmed[k] = r->n > 1 ? median(g, r->n - 1) : -1; busy[k] = b;
        FrameRec *p = &recs[warm + k - 1];
        inter[k] = (r->st[0] - p->en[p->n - 1]) * 1e6;
    }
    Met m = {{ median(span, F), median(gsum, F), median(gmed, F), median(inter, F), median(busy, F) }};
    free(span); free(gsum); free(gmed); free(inter); free(busy); free(recs);
    return m;
}
// One frame, alone, after resetting the chain buffer; returns the chain hash.
static double gVerifySpanUs;
static uint64_t verifyFrame(FrameFn fn) {
    chainReset();
    for (int i = 0; i < MAXCB; i++) [fAlloc[0][i] reset];
    FrameRec rec = {0};
    dispatch_semaphore_t d = dispatch_semaphore_create(0);
    fn(0, &rec, d);
    dispatch_semaphore_wait(d, DISPATCH_TIME_FOREVER);
    if (gGpuErr) die("GPU error", nil);
    gVerifySpanUs = (rec.en[rec.n - 1] - rec.st[0]) * 1e6;
    return chainHash();
}
// Calibrates argBuf[argIdx] so that frame fn takes ~targetUs.
static void calibrateFrame(FrameFn fn, int argIdx, double targetUs) {
    uint32_t *it = (uint32_t *)((uint8_t *)argBuf.contents + 16 * argIdx);
    *it = 64;
    for (int r = 0; r < 10; r++) {
        double us = runFrames(fn, 3, 2).v[0];
        double sc = targetUs / (us > 1 ? us : 1); if (sc > 8) sc = 8; if (sc < 0.125) sc = 0.125;
        uint32_t n = (uint32_t)(*it * sc); *it = n ? n : 1;
        if (r >= 3 && us > targetUs * 0.85 && us < targetUs * 1.15) break;
    }
    fprintf(stderr, "frame calibration: args[%d] = %u iterations for ~%.0f us\n", argIdx, *it, targetUs);
}

// ---------------------------------------------------------------- ts
#define TS_PASSES 300
#define TS_CBS 22
#define TS_STAMPS (2 * TS_PASSES)
#define TS_STRIDE 640
#define TS_THREADS 4096
enum { TC_NONE, TC_STAGE, TC_STAGE_GPU1, TC_STAGE_GPUCB, TC_DISP, TM_NONE, TM_ENC_PRECISE, TM_ENC_RELAXED, TM_ENCNEW, TM_CB,
       TM_CB_GPU1, TM_CB_GPUCB, TM_CB_GPUCB_COPY, TS_NV };
static const char *kTsArms[TS_NV] = {
    "classic none", "classic stage-boundary (CPU resolve)", "classic stage-boundary + 1 GPU resolve (extra CB)",
    "classic stage-boundary + GPU resolve per CB (in the next CB)", "classic dispatch-boundary sampleCountersInBuffer",
    "MTL4 none", "MTL4 encoder writeTimestamp Precise (CPU resolve)", "MTL4 encoder writeTimestamp Relaxed (CPU resolve)",
    "MTL4 own encoder per stamp: queue barrier + writeTimestamp Precise (CPU resolve)",
    "MTL4 CB writeTimestampIntoHeap (CPU resolve)", "MTL4 CB stamps + 1 GPU resolveCounterHeap",
    "MTL4 CB stamps + GPU resolve per CB", "MTL4 CB stamps + GPU resolve per CB + copy (M4DX #224)" };
static id<MTLCounterSampleBuffer> sbShared, sbPriv;
static id<MTL4CounterHeap> heap;
static id<MTLBuffer> tsOut, tsScratch;
static double tsFreq;

static int passCB(int p) { return p * TS_CBS / TS_PASSES; }

static void tsFrame(int v, int slot, FrameRec *rec, dispatch_semaphore_t done) {
    NSUInteger base = (NSUInteger)slot * TS_STRIDE;
    BOOL classic = v < TM_NONE;
    if (classic) {
        id<MTLCounterSampleBuffer> sb = (v == TC_STAGE_GPU1 || v == TC_STAGE_GPUCB) ? sbPriv : sbShared;
        // A resolve in the same CB as the last sampled encoder, behind a fence, read that encoder's end-of-encoder
        // sample stale (smoke run on the M5 Max): resolve each CB's samples at the start of the next CB instead, and
        // the last ones (or all, for one resolve) in one extra CB. On the M2 Pro some samples still come back stale
        // (from an earlier frame) that way, also with an MTLEvent wait/signal between the CBs: the check reports it.
        int p = 0, extra = v == TC_STAGE_GPU1 || v == TC_STAGE_GPUCB, ncb = TS_CBS + extra, prevP0 = 0, prevP1 = 0;
        rec->n = ncb;
        for (int c = 0; c < ncb; c++) {
            id<MTLCommandBuffer> cb = [cq commandBuffer];
            BOOL res = (v == TC_STAGE_GPUCB && c > 0) || (v == TC_STAGE_GPU1 && c == TS_CBS);
            if (res) {
                NSUInteger lo = v == TC_STAGE_GPUCB ? 2 * prevP0 : 0, n = v == TC_STAGE_GPUCB ? 2 * (prevP1 - prevP0) : TS_STAMPS;
                id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
                [b waitForFence:cFence];
                // destinationOffset must be aligned: one 256-byte region per CB (CB c of slot s at s*8192 + 256c)
                NSUInteger off = (NSUInteger)slot * 8192 + (v == TC_STAGE_GPUCB ? 256 * (c - 1) : 0);
                [b resolveCounters:sb inRange:NSMakeRange(base + lo, n) destinationBuffer:tsOut destinationOffset:off];
                [b updateFence:cFence];
                [b endEncoding];
            }
            int p0 = p;
            for (; p < TS_PASSES && passCB(p) == c; p++) {
                id<MTLComputeCommandEncoder> e;
                if (v == TC_STAGE || v == TC_STAGE_GPU1 || v == TC_STAGE_GPUCB) {
                    MTLComputePassDescriptor *pd = [MTLComputePassDescriptor computePassDescriptor];
                    pd.dispatchType = MTLDispatchTypeSerial;
                    pd.sampleBufferAttachments[0].sampleBuffer = sb;
                    pd.sampleBufferAttachments[0].startOfEncoderSampleIndex = base + 2 * p;
                    pd.sampleBufferAttachments[0].endOfEncoderSampleIndex = base + 2 * p + 1;
                    e = [cb computeCommandEncoderWithDescriptor:pd];
                } else e = [cb computeCommandEncoder];
                if (v == TC_DISP) {
                    [e waitForFence:cFence];
                    [e sampleCountersInBuffer:sb atSampleIndex:base + 2 * p withBarrier:YES];
                    [e setComputePipelineState:psChain]; [e setBuffer:chainBuf offset:0 atIndex:0]; [e setBuffer:argBuf offset:0 atIndex:1];
                    [e dispatchThreads:MTLSizeMake(TS_THREADS, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    [e sampleCountersInBuffer:sb atSampleIndex:base + 2 * p + 1 withBarrier:YES];
                    [e updateFence:cFence];
                } else classicPassEncoder(e, 0, TS_THREADS);
                [e endEncoding];
            }
            prevP0 = p0; prevP1 = p;
            classicTrack(cb, rec, c, c == ncb - 1, done);
            [cb commit];
        }
        return;
    }
    id<MTL4CommandBuffer> arr[MAXCB];
    int p = 0;
    for (int c = 0; c < TS_CBS; c++) {
        id<MTL4CommandBuffer> cb = mtl4CB(slot, c);
        int p0 = p;
        for (; p < TS_PASSES && passCB(p) == c; p++) {
            if (v >= TM_CB) [cb writeTimestampIntoHeap:heap atIndex:base + 2 * p];
            // TM_ENCNEW: what EndQuery could emit instead of a CB-level stamp: an encoder of its own whose queue
            // barrier waits for all earlier work, then one Precise stamp.
            void (^stampEnc)(NSUInteger) = ^(NSUInteger idx) {
                id<MTL4ComputeCommandEncoder> t = [cb computeCommandEncoder];
                [t barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionNone];
                [t writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:idx];
                [t endEncoding];
            };
            if (v == TM_ENCNEW) stampEnc(base + 2 * p);
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            if (v == TM_ENC_PRECISE || v == TM_ENC_RELAXED) {
                MTL4TimestampGranularity g = v == TM_ENC_PRECISE ? MTL4TimestampGranularityPrecise : MTL4TimestampGranularityRelaxed;
                [e barrierAfterQueueStages:MTLStageDispatch | MTLStageBlit beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                [e writeTimestampWithGranularity:g intoHeap:heap atIndex:base + 2 * p];
                [e setComputePipelineState:psChain]; [e setArgumentTable:chainTab[0]];
                [e dispatchThreads:MTLSizeMake(TS_THREADS, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                [e writeTimestampWithGranularity:g intoHeap:heap atIndex:base + 2 * p + 1];
            } else mtl4PassBody(e, 0, TS_THREADS);
            [e endEncoding];
            if (v >= TM_CB) [cb writeTimestampIntoHeap:heap atIndex:base + 2 * p + 1];
            if (v == TM_ENCNEW) stampEnc(base + 2 * p + 1);
        }
        BOOL res = v == TM_CB_GPUCB || v == TM_CB_GPUCB_COPY || (v == TM_CB_GPU1 && c == TS_CBS - 1);
        if (res) {
            NSUInteger lo = v == TM_CB_GPU1 ? 0 : 2 * p0, n = v == TM_CB_GPU1 ? TS_STAMPS : 2 * (p - p0);
            BOOL copy = v == TM_CB_GPUCB_COPY;
            id<MTL4ComputeCommandEncoder> f = [cb computeCommandEncoder];
            [f barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            [f updateFence:mF1 afterEncoderStages:MTLStageDispatch];
            [f endEncoding];
            id<MTLBuffer> dstb = copy ? tsScratch : tsOut;
            MTL4BufferRange br = { dstb.gpuAddress + 8 * (base + lo), 8 * n };
            [cb resolveCounterHeap:heap withRange:NSMakeRange(base + lo, n) intoBuffer:br waitFence:mF1 updateFence:mF2];
            if (copy) {
                id<MTL4ComputeCommandEncoder> k = [cb computeCommandEncoder];
                [k waitForFence:mF2 beforeEncoderStages:MTLStageBlit];
                [k copyFromBuffer:tsScratch sourceOffset:8 * (base + lo) toBuffer:tsOut destinationOffset:8 * (base + lo) size:8 * n];
                [k endEncoding];
            }
        }
        [cb endCommandBuffer];
        arr[c] = cb;
    }
    rec->n = 1;
    [mq commit:arr count:TS_CBS options:mtl4Track(rec, 0, YES, done)];
}

static void sectionTs(void) {
    tsFreq = (double)dev.queryTimestampFrequency;
    BOOL stage = [dev supportsCounterSampling:MTLCounterSamplingPointAtStageBoundary];
    BOOL disp = [dev supportsCounterSampling:MTLCounterSamplingPointAtDispatchBoundary];
    BOOL blitb = [dev supportsCounterSampling:MTLCounterSamplingPointAtBlitBoundary];
    fprintf(stderr, "ts: queryTimestampFrequency %.0f Hz, classic sampling: stage %d, dispatch %d, blit %d\n", tsFreq, stage, disp, blitb);
    printf("info,ts,stage_boundary=%d,dispatch_boundary=%d,blit_boundary=%d,ts_freq=%.0f\n", stage, disp, blitb, tsFreq);
    {   // How fast do GPU timestamps advance? -sampleTimestamps:gpuTimestamp: twice, 200 ms of wall time apart.
        MTLTimestamp c0, g0, c1, g1;
        double w0 = now_us(); [dev sampleTimestamps:&c0 gpuTimestamp:&g0];
        usleep(200000);
        double w1 = now_us(); [dev sampleTimestamps:&c1 gpuTimestamp:&g1];
        double gps = (double)(g1 - g0) / ((w1 - w0) * 1e-6), cps = (double)(c1 - c0) / ((w1 - w0) * 1e-6);
        fprintf(stderr, "ts: sampleTimestamps: GPU %.0f ticks/s, CPU %.0f ticks/s\n", gps, cps);
        printf("info,ts,gpu_ticks_per_s=%.0f,cpu_ticks_per_s=%.0f\n", gps, cps);
    }
    id<MTLCounterSet> tset = nil;
    for (id<MTLCounterSet> s in dev.counterSets) if ([s.name isEqualToString:MTLCommonCounterSetTimestamp]) tset = s;
    if (!tset) die("no timestamp counter set", nil);
    NSError *e = nil;
    MTLCounterSampleBufferDescriptor *sd = [MTLCounterSampleBufferDescriptor new];
    sd.counterSet = tset; sd.sampleCount = SLOTS * TS_STRIDE; sd.storageMode = MTLStorageModeShared;
    sbShared = [dev newCounterSampleBufferWithDescriptor:sd error:&e]; if (!sbShared) die("counter sample buffer (shared)", e);
    sd.storageMode = MTLStorageModePrivate;
    sbPriv = [dev newCounterSampleBufferWithDescriptor:sd error:&e]; if (!sbPriv) die("counter sample buffer (private)", e);
    MTL4CounterHeapDescriptor *hd = [MTL4CounterHeapDescriptor new];
    hd.type = MTL4CounterHeapTypeTimestamp; hd.count = SLOTS * TS_STRIDE;
    heap = [dev newCounterHeapWithDescriptor:hd error:&e]; if (!heap) die("counter heap", e);
    tsOut = newBuf(8192 * SLOTS, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
    tsScratch = newBuf(8 * SLOTS * TS_STRIDE, MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked);
    [rs commit];

    calibrateFrame(^(int slot, FrameRec *rec, dispatch_semaphore_t d) { tsFrame(TM_NONE, slot, rec, d); }, 0, 4500);
    int arms[TS_NV], na = 0;
    for (int v = 0; v < TS_NV; v++) if (v != TC_DISP || disp) arms[na++] = v;
    const char *names[TS_NV]; ArmFn fns[TS_NV]; CheckFn chk[TS_NV];
    __block uint64_t refHash = 0;
    double *cpuUs = calloc(TS_NV, sizeof(double)), *stampRatio = calloc(TS_NV, sizeof(double)), *passUs = calloc(TS_NV, sizeof(double));
    for (int k = 0; k < na; k++) {
        int v = arms[k];
        names[k] = kTsArms[v];
        FrameFn fn = ^(int slot, FrameRec *rec, dispatch_semaphore_t d) { tsFrame(v, slot, rec, d); };
        fns[k] = ^Met { Met m = runFrames(fn, 16, 2); m.v[1] = cpuUs[v]; m.v[2] = stampRatio[v]; m.v[3] = passUs[v]; return m; };
        chk[k] = ^BOOL(char *msg, size_t cap) {
            BOOL classic = v < TM_NONE, gpuRes = v == TC_STAGE_GPU1 || v == TC_STAGE_GPUCB || v >= TM_CB_GPU1;
            BOOL stamps = v != TC_NONE && v != TM_NONE;
            memset(tsOut.contents, 0, tsOut.length);
            if (!classic) [heap invalidateCounterRange:NSMakeRange(0, SLOTS * TS_STRIDE)];
            uint64_t h = verifyFrame(fn);
            if (!refHash) refHash = h;
            if (h != refHash) { snprintf(msg, cap, "chain output differs (%016llx vs %016llx)", h, refHash); return NO; }
            if (!stamps) return YES;
            uint64_t vals[TS_STAMPS];
            double c0 = now_us();
            if (classic && !gpuRes) {
                NSData *d = [sbShared resolveCounterRange:NSMakeRange(0, TS_STAMPS)];
                if (!d || d.length < 8 * TS_STAMPS) { snprintf(msg, cap, "classic CPU resolve returned %lu bytes", (unsigned long)d.length); return NO; }
                memcpy(vals, d.bytes, 8 * TS_STAMPS);
            } else if (!classic && !gpuRes) {
                NSData *d = [heap resolveCounterRange:NSMakeRange(0, TS_STAMPS)];
                if (!d || d.length < 8 * TS_STAMPS) { snprintf(msg, cap, "MTL4 CPU resolve returned %lu bytes", (unsigned long)d.length); return NO; }
                memcpy(vals, d.bytes, 8 * TS_STAMPS);
            } else if (v == TC_STAGE_GPUCB) {   // per-CB regions (see tsFrame)
                const uint8_t *o = tsOut.contents; int p = 0;
                for (int c = 0; c < TS_CBS; c++) { int p0 = p; while (p < TS_PASSES && passCB(p) == c) p++;
                    memcpy(vals + 2 * p0, o + 256 * c, 16 * (p - p0)); }
            } else memcpy(vals, tsOut.contents, 8 * TS_STAMPS);
            cpuUs[v] = (!gpuRes) ? now_us() - c0 : 0;
            if (!classic && gpuRes) {   // GPU-resolved values must equal the CPU resolve of the same heap
                NSData *d = [heap resolveCounterRange:NSMakeRange(0, TS_STAMPS)];
                if (memcmp(d.bytes, vals, 8 * TS_STAMPS)) { snprintf(msg, cap, "GPU resolve differs from CPU resolve"); return NO; }
            }
            int bad = 0, back = 0, firstBack = -1;
            for (int i = 0; i < TS_STAMPS; i++) {
                if (vals[i] == 0 || vals[i] == MTLCounterErrorValue) bad++;
                else if (i && vals[i - 1] && vals[i - 1] != MTLCounterErrorValue && vals[i] < vals[i - 1]) { back++; if (firstBack < 0) firstBack = i; }
            }
            // first..last stamp over the verification frame's GPU span (classic stamps are read as ns, MTL4 as ticks)
            double ticks = (double)(vals[TS_STAMPS - 1] - vals[0]);
            stampRatio[v] = (classic ? ticks / 1000.0 : ticks / tsFreq * 1e6) / gVerifySpanUs;
            double d[TS_PASSES];   // per-pass end - start stamp: what the pair actually brackets
            for (int q = 0; q < TS_PASSES; q++) d[q] = (double)(int64_t)(vals[2 * q + 1] - vals[2 * q]) / (classic ? 1000.0 : tsFreq * 1e-6);
            passUs[v] = median(d, TS_PASSES);
            if (bad || back) {
                int i = firstBack > 0 ? firstBack : 1;
                snprintf(msg, cap, "%d zero/error stamps, %d out of order; first at stamp %d (pass %d %s, CB %d): %llu after %llu (-%llu)",
                         bad, back, i, i / 2, i & 1 ? "end" : "start", passCB(i / 2), vals[i], vals[i - 1], vals[i - 1] - vals[i]);
                return NO;
            }
            return YES;
        };
    }
    const char *mn[] = { "frame_us", "cpu_resolve_us", "stampspan_over_framespan", "pass_us_from_stamps" };
    runTest("ts", "300 passes / 22 CBs / 600 timestamps", na, names, fns, chk, 4, mn, 0);
    free(cpuUs); free(stampRatio); free(passUs);
}

// ---------------------------------------------------------------- sub
#define SUB_PASSES 22
#define SUB_THREADS 65536
enum { SC_1, SC_22, SC_22EV, SC_22SIG, SC_22WOLD, SC_22LE, SM_1, SM_22C, SM_22N, SM_22EV, SM_22SIG, SM_22WOLD, SM_22LE, SUB_NV };
static const char *kSubArms[SUB_NV] = {
    "classic 1 CB", "classic 22 CBs, 22 commits", "classic 22 CBs + MTLSharedEvent wait/signal each",
    "classic 22 CBs + MTLSharedEvent signal only", "classic 22 CBs + MTLSharedEvent wait (value already reached)",
    "classic 22 CBs + MTLEvent wait/signal each",
    "MTL4 1 CB", "MTL4 22 CBs, 1 commit:count:22", "MTL4 22 CBs, 22 commits", "MTL4 22 commits + queue MTLSharedEvent wait/signal each",
    "MTL4 22 commits + queue MTLSharedEvent signal only", "MTL4 22 commits + queue MTLSharedEvent wait (value already reached)",
    "MTL4 22 commits + queue MTLEvent wait/signal each" };
static id<MTLSharedEvent> subEv;
static id<MTLEvent> subLEv;
static id<MTLSharedEvent> subOld;   // signalled to 1 by the CPU at setup: waits on it are already satisfied
static uint64_t subVal, subLVal;

static void subFrame(int v, int argIdx, int slot, FrameRec *rec, dispatch_semaphore_t done) {
    if (v < SM_1) {
        int ncb = v == SC_1 ? 1 : SUB_PASSES;
        rec->n = ncb;
        id<MTLCommandBuffer> cb = nil;
        for (int p = 0; p < SUB_PASSES; p++) {
            if (!cb) {
                cb = [cq commandBuffer];
                if (v == SC_22EV) [cb encodeWaitForEvent:subEv value:subVal];
                if (v == SC_22LE) [cb encodeWaitForEvent:subLEv value:subLVal];
                if (v == SC_22WOLD) [cb encodeWaitForEvent:subOld value:1];
            }
            id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
            classicPassEncoder(e, argIdx, SUB_THREADS);
            [e endEncoding];
            if (ncb > 1 || p == SUB_PASSES - 1) {
                int i = ncb > 1 ? p : 0;
                if (v == SC_22EV || v == SC_22SIG) [cb encodeSignalEvent:subEv value:++subVal];
                if (v == SC_22LE) [cb encodeSignalEvent:subLEv value:++subLVal];
                classicTrack(cb, rec, i, i == ncb - 1, done);
                [cb commit];
                cb = nil;
            }
        }
        return;
    }
    id<MTL4CommandBuffer> arr[MAXCB];
    int ncb = v == SM_1 ? 1 : SUB_PASSES;
    id<MTL4CommandBuffer> cb = nil;
    for (int p = 0; p < SUB_PASSES; p++) {
        int i = ncb > 1 ? p : 0;
        if (!cb) cb = mtl4CB(slot, i);
        id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
        mtl4PassBody(e, argIdx, SUB_THREADS);
        [e endEncoding];
        if (ncb > 1 || p == SUB_PASSES - 1) { [cb endCommandBuffer]; arr[i] = cb; cb = nil; }
    }
    if (v == SM_1 || v == SM_22C) {
        rec->n = 1;
        [mq commit:arr count:ncb options:mtl4Track(rec, 0, YES, done)];
        return;
    }
    rec->n = SUB_PASSES;
    for (int i = 0; i < SUB_PASSES; i++) {
        if (v == SM_22EV) [mq waitForEvent:subEv value:subVal];
        if (v == SM_22LE) [mq waitForEvent:subLEv value:subLVal];
        if (v == SM_22WOLD) [mq waitForEvent:subOld value:1];
        id<MTL4CommandBuffer> one[1] = { arr[i] };
        [mq commit:one count:1 options:mtl4Track(rec, i, i == SUB_PASSES - 1, done)];
        if (v == SM_22EV || v == SM_22SIG) [mq signalEvent:subEv value:++subVal];
        if (v == SM_22LE) [mq signalEvent:subLEv value:++subLVal];
    }
}

static void sectionSub(void) {
    subEv = [dev newSharedEvent]; subVal = 0;
    subLEv = [dev newEvent]; subLVal = 0;
    subOld = [dev newSharedEvent]; subOld.signaledValue = 1;
    struct { const char *name; int arg; double target; } sizes[] = {
        { "22 passes x ~200 us (big)", 1, 22 * 200.0 }, { "22 passes x ~20 us (small)", 2, 22 * 20.0 } };
    for (int s = 0; s < 2; s++) {
        int arg = sizes[s].arg;
        calibrateFrame(^(int slot, FrameRec *rec, dispatch_semaphore_t d) { subFrame(SM_1, arg, slot, rec, d); }, arg, sizes[s].target);
        const char *names[SUB_NV]; ArmFn fns[SUB_NV]; CheckFn chk[SUB_NV];
        __block uint64_t refHash = 0;
        for (int v = 0; v < SUB_NV; v++) {
            names[v] = kSubArms[v];
            FrameFn fn = ^(int slot, FrameRec *rec, dispatch_semaphore_t d) { subFrame(v, arg, slot, rec, d); };
            fns[v] = ^Met { return runFrames(fn, 20, 3); };
            chk[v] = ^BOOL(char *msg, size_t cap) {
                uint64_t h = verifyFrame(fn);
                if (!refHash) refHash = h;
                if (h != refHash) { snprintf(msg, cap, "chain output differs (%016llx vs %016llx)", h, refHash); return NO; }
                if ((v == SC_22EV || v == SM_22EV || v == SC_22SIG || v == SM_22SIG) && ![subEv waitUntilSignaledValue:subVal timeoutMS:2000]) {
                    snprintf(msg, cap, "event at %llu, expected %llu", subEv.signaledValue, subVal); return NO;
                }
                return YES;
            };
        }
        const char *mn[] = { "frame_us", "gap_sum_us", "gap_med_us", "inter_frame_us", "busy_sum_us" };
        runTest("sub", sizes[s].name, SUB_NV, names, fns, chk, 5, mn, 0);
    }
}

// ---------------------------------------------------------------- xq
enum { XQ_CCC, XQ_MMM, XQ_CMC, XQ_CCC_L, XQ_MMM_L, XQ_CMC_L, XQ_NV };
static const char *kXqArms[XQ_NV] = { "classic->classic(q2)->classic, MTLSharedEvent", "MTL4->MTL4(q2)->MTL4, MTLSharedEvent",
    "classic->MTL4->classic, MTLSharedEvent", "classic->classic(q2)->classic, MTLEvent", "MTL4->MTL4(q2)->MTL4, MTLEvent",
    "classic->MTL4->classic, MTLEvent" };
static id<MTLBuffer> xA, xB, xC, xD;
static id<MTLSharedEvent> xEvS;
static id<MTLEvent> xEvL;
static uint64_t xVal;
static id<MTL4CommandAllocator> xAl[3];

// Hop chain: step 1 copies A->B, step 2 B->C (on the other queue), step 3 C->D, each waiting for the previous through
// xEv. Returns the two GPU-side hop gaps (start of a step - end of the previous) and the whole span, in us.
static Met xqOnce(int v) {
    double times[6] = {0}, *st = times, *en = times + 3;
    dispatch_semaphore_t d = dispatch_semaphore_create(0);
    uint64_t v0 = xVal;
    id<MTLEvent> xEv = v >= XQ_CCC_L ? xEvL : xEvS;
    int kind = v % 3;   // 0 classic only, 1 MTL4 only, 2 mixed
    for (int step = 0; step < 3; step++) {
        BOOL classic = kind == 0 || (kind == 2 && step != 1);
        id<MTLBuffer> s = step == 0 ? xA : step == 1 ? xB : xC, t = step == 0 ? xB : step == 1 ? xC : xD;
        if (classic) {
            id<MTLCommandBuffer> cb = [(step == 1 ? cq2 : cq) commandBuffer];
            if (step) [cb encodeWaitForEvent:xEv value:v0 + step];
            id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
            [b copyFromBuffer:s sourceOffset:0 toBuffer:t destinationOffset:0 size:MB];
            [b endEncoding];
            [cb encodeSignalEvent:xEv value:v0 + step + 1];
            int k = step;
            [cb addCompletedHandler:^(id<MTLCommandBuffer> c) { st[k] = c.GPUStartTime; en[k] = c.GPUEndTime; if (c.error) gGpuErr = 1; dispatch_semaphore_signal(d); }];
            [cb commit];
        } else {
            id<MTL4CommandQueue> q = step == 1 ? mq2 : mq;
            [xAl[step] reset];
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:xAl[step]];
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            [e copyFromBuffer:s sourceOffset:0 toBuffer:t destinationOffset:0 size:MB];
            [e endEncoding];
            [cb endCommandBuffer];
            if (step) [q waitForEvent:xEv value:v0 + step];
            int k = step;
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { st[k] = fb.GPUStartTime; en[k] = fb.GPUEndTime; if (fb.error) gGpuErr = 1; dispatch_semaphore_signal(d); }];
            id<MTL4CommandBuffer> arr[1] = { cb };
            [q commit:arr count:1 options:o];
            [q signalEvent:xEv value:v0 + step + 1];
        }
    }
    xVal = v0 + 3;
    for (int i = 0; i < 3; i++) dispatch_semaphore_wait(d, DISPATCH_TIME_FOREVER);
    if (gGpuErr) die("GPU error (xq)", nil);
    Met m = {{ (st[1] - en[0]) * 1e6, (st[2] - en[1]) * 1e6, (en[2] - st[0]) * 1e6 }};
    return m;
}

static void sectionXq(void) {
    MTLResourceOptions o = MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked;
    xA = newBuf(MB, o); xB = newBuf(MB, o); xC = newBuf(MB, o); xD = newBuf(MB, o);
    [rs commit];
    for (NSUInteger i = 0; i < MB / 4; i++) ((uint32_t *)xA.contents)[i] = (uint32_t)(i * 2654435761u);
    xEvS = [dev newSharedEvent]; xEvL = [dev newEvent]; xVal = 0;
    for (int i = 0; i < 3; i++) xAl[i] = [dev newCommandAllocator];
    const char *names[XQ_NV]; ArmFn fns[XQ_NV]; CheckFn chk[XQ_NV];
    for (int v = 0; v < XQ_NV; v++) {
        names[v] = kXqArms[v];
        fns[v] = ^Met {
            Met r[64]; int n = gReps > 64 ? 64 : gReps;
            for (int i = 0; i < n; i++) @autoreleasepool { heatClassic(); { id<MTLCommandBuffer> w = [cq commandBuffer]; [w encodeWaitForEvent:gateEv value:gateVal]; classicWait(w); } r[i] = xqOnce(v); }
            Met m; double t[64];
            for (int k = 0; k < 3; k++) { for (int i = 0; i < n; i++) t[i] = r[i].v[k]; m.v[k] = median(t, n); }
            return m;
        };
        chk[v] = ^BOOL(char *msg, size_t cap) {
            memset(xB.contents, 0, MB); memset(xC.contents, 0, MB); memset(xD.contents, 0, MB);
            xqOnce(v);
            if (memcmp(xA.contents, xD.contents, MB)) { snprintf(msg, cap, "data did not arrive through the chain"); return NO; }
            return YES;
        };
    }
    const char *mn[] = { "hop1_gap_us", "hop2_gap_us", "span_us" };
    runTest("xq", "3-step copy chain over 2 queues via events", XQ_NV, names, fns, chk, 3, mn, 0);
}

// ---------------------------------------------------------------- main
int main(int argc, const char **argv) {
    @autoreleasepool {
        const char *which = argc > 1 && argv[1][0] != '-' ? argv[1] : "all";
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--rounds") && i + 1 < argc) gRounds = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--reps") && i + 1 < argc) gReps = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatMs = atof(argv[++i]);
        }
        dev = MTLCreateSystemDefaultDevice();
        if (![dev supportsFamily:MTLGPUFamilyMetal4]) die("no Metal 4", nil);
        gHaveF = gpuf_open(&gF);
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kSrc options:nil error:&e]; if (!lib) die("shaders", e);
        psHeat = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"heat"] error:&e]; if (!psHeat) die("heat pso", e);
        psChain = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"chain"] error:&e]; if (!psChain) die("chain pso", e);
        cq = [dev newCommandQueue]; cq2 = [dev newCommandQueue];
        mq = [dev newMTL4CommandQueue]; mq2 = [dev newMTL4CommandQueue];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new]; rd.initialCapacity = 128;
        rs = [dev newResidencySetWithDescriptor:rd error:&e]; if (!rs) die("residency set", e);
        [mq addResidencySet:rs]; [mq2 addResidencySet:rs];
        heatOut = newBuf(4096, MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked);
        heatArg = newBuf(16, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        chainBuf = newBuf(65536 * 4, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        argBuf = newBuf(64, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        [rs commit];
        MTL4ArgumentTableDescriptor *td = [MTL4ArgumentTableDescriptor new]; td.maxBufferBindCount = 2;
        heatTable = [dev newArgumentTableWithDescriptor:td error:&e]; if (!heatTable) die("arg table", e);
        [heatTable setAddress:heatOut.gpuAddress atIndex:0]; [heatTable setAddress:heatArg.gpuAddress atIndex:1];
        for (int i = 0; i < 3; i++) {
            chainTab[i] = [dev newArgumentTableWithDescriptor:td error:&e]; if (!chainTab[i]) die("arg table", e);
            [chainTab[i] setAddress:chainBuf.gpuAddress atIndex:0]; [chainTab[i] setAddress:argBuf.gpuAddress + 16 * i atIndex:1];
        }
        heatAlloc[0] = [dev newCommandAllocator]; heatAlloc[1] = [dev newCommandAllocator];
        for (int s = 0; s < SLOTS; s++) for (int i = 0; i < MAXCB; i++) fAlloc[s][i] = [dev newCommandAllocator];
        gateEv = [dev newSharedEvent];
        cFence = [dev newFence]; mF1 = [dev newFence]; mF2 = [dev newFence];
        chainReset();
        fprintf(stderr, "device %s, rounds %d, reps %d, heat %.1f ms, IOReport clock %s\n", dev.name.UTF8String, gRounds, gReps, gHeatMs,
                gHaveF ? "yes" : "NO");
        printf("info,device,%s,rounds=%d,reps=%d,heat_ms=%.1f\n", dev.name.UTF8String, gRounds, gReps, gHeatMs);
        gpuWarmup(2.0);
        calibrateHeater();
        BOOL all = !strcmp(which, "all");
        if (all || !strcmp(which, "copies")) sectionCopies();
        if (all || !strcmp(which, "ts")) sectionTs();
        if (all || !strcmp(which, "sub")) sectionSub();
        if (all || !strcmp(which, "xq")) sectionXq();
    }
    return 0;
}
