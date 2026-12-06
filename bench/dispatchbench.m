// SPDX-License-Identifier: LGPL-3.0-or-later
// dispatchbench: what does ordering cost between consecutive compute dispatches on one MTL4 queue?
// (research/dispatch_overlap.md)
//
// A chain of N independent dispatches (each writes its own output range; `groups` threadgroups of 64 threads
// running a dependent ALU loop of `iters`), encoded as:
//   1enc none        one compute encoder, no barriers (MTL4 compute encoders have no dispatch type: dispatches
//                    may run concurrently unless a barrier orders them)
//   1enc encbar      one encoder, barrierAfterEncoderStages:Dispatch|Blit beforeEncoderStages:Dispatch before
//                    every dispatch but the first (what M4DX's Sync::app_continue emits after a D3D12 barrier)
//   1enc enc+queue   encbar plus the queue barrier Sync::emit adds (barrierAfterQueueStages:Dispatch
//                    beforeStages:Dispatch) before every dispatch but the first
//   1enc queue only  only that queue barrier (it doesn't order the dispatches of its own encoder)
//   1enc encbar/4    an encoder barrier before every 4th dispatch (groups of 4 independent dispatches)
//   1enc encbar vis0 encbar with MTL4VisibilityOptionNone (execution barrier only)
//   N enc none       one compute encoder per dispatch, no barriers
//   N enc consumer   one encoder per dispatch, each but the first starts with barrierAfterQueueStages:Dispatch
//                    beforeStages:Dispatch (a new encoder after a D3D12 barrier)
//   N enc producer   one encoder per dispatch, each ends with barrierAfterStages:Dispatch
//                    beforeQueueStages:Dispatch (Sync::end after an encoder took a barrier)
// Reported: median GPU ms of the command buffer (GPUEndTime - GPUStartTime over REPS commits), and the
// per-dispatch cost against "1enc none". `serial` = N x one dispatch alone (the chain without overlap).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/dispatchbench.m -o dispatchbench
// Run:   ./dispatchbench [N groups iters]   (no arguments: a sweep of dispatch sizes)
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct P { uint iters; uint pad[3]; };
kernel void cs_heavy(constant P &p [[buffer(0)]], device float *out [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid) * 1e-6;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    out[tid] = x;
}
)MSL";

enum { NONE, ENCBAR, ENCQ, QONLY, ENCBAR4, ENCVIS0, NENC, NENC_CONS, NENC_PROD, ONE, NCASES };
static const char *names[NCASES] = { "1enc none", "1enc encbar", "1enc enc+queue", "1enc queue only", "1enc encbar/4",
                                     "1enc encbar vis0", "N enc none", "N enc consumer", "N enc producer", "one dispatch" };

static id<MTLDevice> dev;
static id<MTL4CommandQueue> q;
static id<MTL4CommandAllocator> al;
static id<MTLComputePipelineState> cps;
static NSMutableArray<id<MTL4ArgumentTable>> *tables;

static double run(int c, int N, uint32_t groups) {
    [al reset];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:al];
    id<MTL4ComputeCommandEncoder> enc = nil;
    const MTL4VisibilityOptions dv = MTL4VisibilityOptionDevice;
    int n = c == ONE ? 1 : N;
    for (int i = 0; i < n; i++) {
        bool sep = c == NENC || c == NENC_CONS || c == NENC_PROD;
        if (!enc || sep) {
            if (enc) [enc endEncoding];
            enc = [cb computeCommandEncoder];
            if (c == NENC_CONS && i > 0) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:dv];
        }
        if (i > 0) {
            if (c == ENCBAR || c == ENCQ || (c == ENCBAR4 && i % 4 == 0))
                [enc barrierAfterEncoderStages:MTLStageDispatch | MTLStageBlit beforeEncoderStages:MTLStageDispatch visibilityOptions:dv];
            if (c == ENCVIS0) [enc barrierAfterEncoderStages:MTLStageDispatch | MTLStageBlit beforeEncoderStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionNone];
            if (c == ENCQ || c == QONLY) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:dv];
        }
        [enc setComputePipelineState:cps];
        [enc setArgumentTable:tables[i]];
        [enc dispatchThreadgroups:MTLSizeMake(groups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
        if (c == NENC_PROD) [enc barrierAfterStages:MTLStageDispatch beforeQueueStages:MTLStageDispatch visibilityOptions:dv];
    }
    [enc endEncoding];
    [cb endCommandBuffer];
    __block double ms = 0;
    dispatch_semaphore_t s = dispatch_semaphore_create(0);
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
        if (f.error) NSLog(@"GPU error: %@", f.error);
        ms = (f.GPUEndTime - f.GPUStartTime) * 1000.0;
        dispatch_semaphore_signal(s);
    }];
    id<MTL4CommandBuffer> arr[1] = { cb };
    [q commit:arr count:1 options:o];
    dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
    return ms;
}

static void sweep(int N, uint32_t groups, uint32_t iters, id<MTLBuffer> params) {
    ((uint32_t *)params.contents)[0] = iters;
    enum { REPS = 25 };
    double med[NCASES];
    for (int round = 0; round < 2; round++)
        for (int c = 0; c < NCASES; c++) {
            double ms[REPS];
            for (int r = 0; r < REPS; r++) @autoreleasepool { ms[r] = run(c, N, groups); }
            qsort_b(ms, REPS, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            med[c] = ms[REPS / 2];
            if (round == 1 && c == NCASES - 1) {
                printf("N=%d, %u groups x 64 threads, %u iters: one dispatch %.4f ms, serial %.3f ms\n", N, groups, iters, med[ONE], N * med[ONE]);
                for (int k = 0; k < ONE; k++)
                    printf("  %-18s %8.4f ms  (%+.2f us/dispatch vs 1enc none)\n", names[k], med[k], (med[k] - med[NONE]) * 1000.0 / (N - 1));
            }
        }
}

int main(int argc, char **argv) {
    @autoreleasepool {
        dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e];
        if (!lib) { NSLog(@"%@", e); return 1; }
        cps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_heavy"] error:&e];
        if (!cps) { NSLog(@"%@", e); return 1; }
        q = [dev newMTL4CommandQueue];
        al = [dev newCommandAllocator];
        const int MAXN = 64;
        const uint32_t MAXG = 4096;
        id<MTLBuffer> params = [dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
        id<MTLBuffer> out = [dev newBufferWithLength:(size_t)MAXG * 64 * 4 * MAXN options:MTLResourceStorageModePrivate];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:params]; [rs addAllocation:out]; [rs commit]; [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
        atd.maxBufferBindCount = 2;
        tables = [NSMutableArray new];
        for (int i = 0; i < MAXN; i++) {
            id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
            [at setAddress:params.gpuAddress atIndex:0];
            [at setAddress:out.gpuAddress + (uint64_t)i * MAXG * 64 * 4 atIndex:1];
            [tables addObject:at];
        }
        printf("dispatchbench: %s\n", dev.name.UTF8String);
        if (argc > 3) {
            sweep(atoi(argv[1]), (uint32_t)atoi(argv[2]), (uint32_t)atoi(argv[3]), params);
            return 0;
        }
        // HZD-like sizes: tiny (fixed costs), small/medium (tails of partly-filled GPUs), large (saturating).
        uint32_t cfg[][2] = { { 1, 10 }, { 8, 2000 }, { 64, 2000 }, { 256, 2000 }, { 1024, 500 }, { 4096, 200 } };
        for (unsigned i = 0; i < sizeof(cfg) / sizeof(cfg[0]); i++) sweep(32, cfg[i][0], cfg[i][1], params);
    }
    return 0;
}
