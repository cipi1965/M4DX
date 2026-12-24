// SPDX-License-Identifier: LGPL-3.0-or-later
// queryops: M4DX's occlusion-query arithmetic after a render pass (research/overhead.md, idea "parallel query kernel").
// Metal counts samples per query segment. clear.rs `query_ops` then zeroes each query and adds its segments, on one
// GPU thread that walks the whole list while everything else on the queue waits. Returnal (M2 Pro, pass log): one
// such kernel per frame, about 267 queries, two steps each.
//
// Arms: empty     one thread, nothing to do: the price of the encoder itself
//       serial    today's kernel: zero + add per query, one thread
//       parallel  one thread per query, which writes the sum
// A sample is one command buffer (GPUStartTime / GPUEndTime) with 16 compute encoders. Each encoder has one dispatch
// over its own records and counters, which the CPU wrote into write-combined shared memory just before, as M4DX
// does; the next encoder waits for it (tracked buffer). A compute heater runs before every sample, so the GPU keeps
// its clock, and the wait for it sits in a command buffer of its own. The CPU checks all sums after every sample.
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation -framework IOKit -framework CoreFoundation \
//          -lIOReport bench/queryops.m -o queryops
// Run:   queryops [queries, default 267] [rounds, default 60]     (a few seconds)
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <stdlib.h>

static NSString *kShaders = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct QOp { uint kind; uint size; device ulong *a; device ulong *b; };
struct QOpsArgs { device const QOp *ops; uint n; };
kernel void serial(constant QOpsArgs &q [[buffer(0)]]) {
    for (uint i = 0; i < q.n; i++) {
        QOp o = q.ops[i];
        if (o.kind == 0) { for (uint w = 0; w < o.size / 8; w++) o.a[w] = 0; }
        else if (o.kind == 1) { *o.b += *o.a; }
        else { *o.a = *o.a != 0 ? 1 : 0; }
    }
}
struct QRec { device ulong *dst; device const ulong *seg; uint count; uint flags; };   // flags: 1 keep, 2 boolean
struct QArgs { device const QRec *recs; uint n; };
kernel void parallel(constant QArgs &q [[buffer(0)]], uint i [[thread_position_in_grid]]) {
    QRec r = q.recs[i];
    ulong s = (r.flags & 1) ? *r.dst : 0;
    for (uint k = 0; k < r.count; k++) s += r.seg[k];
    *r.dst = (r.flags & 2) ? ulong(s != 0) : s;
}
kernel void heat(device float4 *b [[buffer(0)]], uint i [[thread_position_in_grid]]) {
    float4 x = b[i];
    for (int k = 0; k < 400; k++) x = fma(x, 1.0001f, 0.5f);
    b[i] = x;
}
)MSL";

typedef struct { uint32_t kind, size; uint64_t a, b; } QOp;
typedef struct { uint64_t dst, seg; uint32_t count, flags; } QRec;
typedef struct { uint64_t p; uint32_t n, pad; } Args;
enum { EMPTY, SERIAL, PARALLEL, ARMS };
enum { ENC = 16, RING = 16, MAXQ = 2048, MAXR = 512 };
enum { LIST = MAXQ * 2 * sizeof(QOp), REGION = LIST + MAXQ * 8, HEAP = MAXQ * 8 };   // per encoder: records, then counters
static const char *kArm[ARMS] = { "empty", "serial", "parallel" };

static void die(const char *what, NSError *e) { fprintf(stderr, "%s: %s\n", what, e.localizedDescription.UTF8String ?: ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }

int main(int argc, char **argv) { @autoreleasepool {
    int nq = argc > 1 ? atoi(argv[1]) : 267, rounds = argc > 2 ? atoi(argv[2]) : 60;
    if (nq < 1 || nq > MAXQ) nq = 267;
    if (rounds < 1 || rounds > MAXR) rounds = 60;
    NSError *e = nil;
    id<MTLDevice> D = MTLCreateSystemDefaultDevice();
    id<MTLCommandQueue> Q = [D newCommandQueue];
    id<MTLEvent> ev = [D newEvent];
    uint64_t evv = 0;
    id<MTLLibrary> lib = [D newLibraryWithSource:kShaders options:nil error:&e];
    if (!lib) die("shaders", e);
    id<MTLComputePipelineState> pso[3];
    NSString *fn[3] = { @"serial", @"parallel", @"heat" };
    for (int i = 0; i < 3; i++) {
        pso[i] = [D newComputePipelineStateWithFunction:[lib newFunctionWithName:fn[i]] error:&e];
        if (!pso[i]) die("pipeline", e);
    }
    id<MTLBuffer> ring = [D newBufferWithLength:(NSUInteger)REGION * ENC * RING options:MTLResourceStorageModeShared | MTLResourceCPUCacheModeWriteCombined];
    id<MTLBuffer> heap = [D newBufferWithLength:HEAP * ENC options:MTLResourceStorageModeShared];
    id<MTLBuffer> hb = [D newBufferWithLength:16 << 20 options:MTLResourceStorageModePrivate];
    static uint64_t want[MAXQ];
    static QOp ops[MAXQ * 2];
    static QRec recs[MAXQ];
    static double us[ARMS][MAXR];
    static gpuf gf;
    CFDictionaryRef s0 = gpuf_open(&gf) ? gpuf_sample(&gf) : NULL;
    int slot = 0;
    for (int r = -4; r < rounds; r++) for (int j = 0; j < ARMS; j++) { @autoreleasepool {   // four rounds to warm up
        int a = r & 1 ? ARMS - 1 - j : j;
        NSUInteger base = (NSUInteger)REGION * ENC * (slot++ % RING);
        memset(heap.contents, 0xee, heap.length);
        for (int i = 0; i < nq; i++) want[i] = (uint32_t)(i * 2654435761u + (uint32_t)slot) >> 7;
        id<MTLCommandBuffer> w = [Q commandBuffer], gate = [Q commandBuffer], cb = [Q commandBuffer];
        id<MTLComputeCommandEncoder> ce = [w computeCommandEncoder];
        [ce setComputePipelineState:pso[2]]; [ce setBuffer:hb offset:0 atIndex:0];
        for (int k = 0; k < 6; k++) [ce dispatchThreads:MTLSizeMake(1 << 20, 1, 1) threadsPerThreadgroup:MTLSizeMake(512, 1, 1)];
        [ce endEncoding]; [w encodeSignalEvent:ev value:++evv];
        [gate encodeWaitForEvent:ev value:evv];
        for (int k = 0; k < ENC; k++) {
            NSUInteger off = base + (NSUInteger)REGION * k;
            uint64_t seg = ring.gpuAddress + off + LIST, dst = heap.gpuAddress + HEAP * k;
            for (int i = 0; i < nq; i++) {
                ops[2 * i] = (QOp){ 0, 8, dst + 8 * i, 0 };
                ops[2 * i + 1] = (QOp){ 1, 0, seg + 8 * i, dst + 8 * i };
                recs[i] = (QRec){ dst + 8 * i, seg + 8 * i, 1, 0 };
            }
            char *p = (char *)ring.contents + off;
            memcpy(p + LIST, want, nq * 8);
            if (a == PARALLEL) memcpy(p, recs, nq * sizeof *recs); else memcpy(p, ops, 2 * nq * sizeof *ops);
            Args args = { ring.gpuAddress + off, a == EMPTY ? 0 : a == SERIAL ? 2 * nq : nq, 0 };
            id<MTLComputeCommandEncoder> en = [cb computeCommandEncoder];
            [en setComputePipelineState:pso[a == PARALLEL]];
            [en setBytes:&args length:sizeof args atIndex:0];
            [en useResource:ring usage:MTLResourceUsageRead];
            [en useResource:heap usage:MTLResourceUsageRead | MTLResourceUsageWrite];
            if (a == PARALLEL) [en dispatchThreads:MTLSizeMake(nq, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            else [en dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
            [en endEncoding];
        }
        [w commit]; [gate commit]; [cb commit]; [cb waitUntilCompleted];
        if (cb.error) die("sample", cb.error);
        for (int k = 0; a != EMPTY && k < ENC; k++)
            if (memcmp((char *)heap.contents + HEAP * k, want, nq * 8)) { fprintf(stderr, "%s: wrong sums\n", kArm[a]); return 2; }
        if (r >= 0) us[a][r] = (cb.GPUEndTime - cb.GPUStartTime) * 1e6 / ENC;
    } }
    printf("# %s (%s), macOS %s\n# %d queries, %d rounds, sums correct\n", D.name.UTF8String, D.architecture.name.UTF8String,
           NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String, nq, rounds);
    if (s0) {
        CFDictionaryRef s1 = gpuf_sample(&gf);
        gpuf_delta d; double active, mhz, top;
        gpuf_diff(s0, s1, &d); gpuf_stats(&gf, &d, &active, &mhz, &top);
        printf("# GPU clock %.0f MHz, %.0f %% of the time at its highest state\n", mhz, top * 100);
        CFRelease(s0); CFRelease(s1);
    }
    printf("arm,us_per_encoder,q1,q3,us_without_the_empty_encoder\n");
    double none = 0;
    for (int a = 0; a < ARMS; a++) {
        qsort(us[a], rounds, sizeof(double), cmpd);
        if (a == EMPTY) none = us[a][rounds / 2];
        printf("%s,%.2f,%.2f,%.2f,%.2f\n", kArm[a], us[a][rounds / 2], us[a][rounds / 4], us[a][rounds * 3 / 4], us[a][rounds / 2] - none);
    }
    return 0;
} }
