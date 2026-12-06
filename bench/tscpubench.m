// SPDX-License-Identifier: LGPL-3.0-or-later
// tscpubench: what getting a Metal 4 counter-heap timestamp out costs the GPU, per way of reading it.
//
// One commit of K command buffers; each runs a short compute dispatch and then writes a command-buffer-level
// timestamp (writeTimestampIntoHeap, what M4DX's EndQuery(TIMESTAMP) does). Cases:
//   none      no timestamp at all
//   cpu       timestamp only; read on the CPU after completion with MTL4CounterHeap resolveCounterRange:
//   gpu-cb    + M4DX's per-command-buffer GPU resolve (#224): fence encoder, resolveCounterHeap, blit copy
//   gpu-once  timestamps in every CB, one GPU resolve of all K slots in the last CB (batching across CBs)
// Reports the commit's GPU time (commit feedback GPUEndTime - GPUStartTime), median over reps, the CPU cost
// of resolveCounterRange, checks that the CPU and GPU resolves give the same values, and how the stamps sit
// relative to the commit's GPU start/end (what option "derive from commit feedback times" would give).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/tscpubench.m -o tscpubench
// Run:   ./tscpubench [reps=40] [K=16] [iters=4000] [groups=256]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void spin(device uint *buf [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    uint x = tid;
    for (uint i = 0; i < iters; i++) x = x * 1664525u + 1013904223u;
    if (x == 0x12345678u) buf[0] = x;
}
)MSL";

static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) { qsort(v, n, sizeof(double), cmpd); return n ? v[n / 2] : 0; }
static double now_us(void) {
    static mach_timebase_info_data_t tb; if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1000.0;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int reps = argc > 1 ? atoi(argv[1]) : 40, K = argc > 2 ? atoi(argv[2]) : 16;
        uint32_t iters = argc > 3 ? (uint32_t)atoi(argv[3]) : 4000, groups = argc > 4 ? (uint32_t)atoi(argv[4]) : 256;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"spin"] error:&e];
        if (!ps) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        NSMutableArray<id<MTL4CommandAllocator>> *als = [NSMutableArray array];
        for (int i = 0; i < K; i++) [als addObject:[dev newCommandAllocator]];
        id<MTLBuffer> buf = [dev newBufferWithLength:64 options:MTLResourceStorageModeShared];
        id<MTLBuffer> arg = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        *(uint32_t *)arg.contents = iters;
        id<MTLBuffer> scratch = [dev newBufferWithLength:8 * 4096 options:MTLResourceStorageModePrivate];
        id<MTLBuffer> out = [dev newBufferWithLength:8 * 4096 options:MTLResourceStorageModeShared];
        MTL4CounterHeapDescriptor *hd = [MTL4CounterHeapDescriptor new];
        hd.type = MTL4CounterHeapTypeTimestamp; hd.count = 4096;
        id<MTL4CounterHeap> heap = [dev newCounterHeapWithDescriptor:hd error:&e]; if (!heap) { NSLog(@"%@", e); return 1; }
        id<MTLFence> f1 = [dev newFence], f2 = [dev newFence];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
        [rs addAllocation:buf]; [rs addAllocation:arg]; [rs addAllocation:scratch]; [rs addAllocation:out]; [rs commit];
        [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
        [at setAddress:buf.gpuAddress atIndex:0]; [at setAddress:arg.gpuAddress atIndex:1];
        double freq = (double)dev.queryTimestampFrequency;
        printf("device %s, timestamp frequency %.0f Hz, K=%d CBs per commit, iters=%u, groups=%u, reps=%d\n",
               dev.name.UTF8String, freq, K, iters, groups, reps);

        const char *names[] = { "none", "cpu", "gpu-cb", "gpu-once" };
        double base = 0;
        for (int mode = 0; mode < 4; mode++) {
            double *gpu = calloc(reps, sizeof(double)), *cpu = calloc(reps, sizeof(double));
            double *first = calloc(reps, sizeof(double)), *last = calloc(reps, sizeof(double));
            int mism = 0, nonmono = 0, zero = 0;
            for (int r = -3; r < reps; r++) @autoreleasepool {
                NSMutableArray<id<MTL4CommandBuffer>> *cbs = [NSMutableArray array];
                [heap invalidateCounterRange:NSMakeRange(0, K)];
                memset(out.contents, 0, 8 * K);
                for (int i = 0; i < K; i++) {
                    [als[i] reset];
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:als[i]];
                    id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                    [enc setComputePipelineState:ps];
                    [enc setArgumentTable:at];
                    [enc dispatchThreadgroups:MTLSizeMake(groups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    [enc endEncoding];
                    if (mode >= 1) [cb writeTimestampIntoHeap:heap atIndex:i];
                    bool resolve = mode == 2 || (mode == 3 && i == K - 1);
                    if (resolve) {
                        NSUInteger lo = mode == 2 ? i : 0, n = mode == 2 ? 1 : K;
                        id<MTL4ComputeCommandEncoder> b = [cb computeCommandEncoder];
                        [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                        [b updateFence:f1 afterEncoderStages:MTLStageDispatch];
                        [b endEncoding];
                        MTL4BufferRange br = { scratch.gpuAddress + 8 * lo, 8 * n };
                        [cb resolveCounterHeap:heap withRange:NSMakeRange(lo, n) intoBuffer:br waitFence:f1 updateFence:f2];
                        id<MTL4ComputeCommandEncoder> c = [cb computeCommandEncoder];
                        [c waitForFence:f2 beforeEncoderStages:MTLStageBlit];
                        [c copyFromBuffer:scratch sourceOffset:8 * lo toBuffer:out destinationOffset:8 * lo size:8 * n];
                        [c endEncoding];
                    }
                    [cb endCommandBuffer];
                    [cbs addObject:cb];
                }
                dispatch_semaphore_t s = dispatch_semaphore_create(0);
                __block double t0 = 0, t1 = 0; __block NSError *err = nil;
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { t0 = fb.GPUStartTime; t1 = fb.GPUEndTime; err = fb.error; dispatch_semaphore_signal(s); }];
                id<MTL4CommandBuffer> arr[64]; for (int i = 0; i < K; i++) arr[i] = cbs[i];
                [q commit:arr count:K options:o];
                dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
                if (err) { NSLog(@"GPU error: %@", err); return 1; }
                if (r < 0) continue;
                gpu[r] = (t1 - t0) * 1e6;
                if (mode >= 1) {
                    double c0 = now_us();
                    NSData *d = [heap resolveCounterRange:NSMakeRange(0, K)];
                    cpu[r] = now_us() - c0;
                    const uint64_t *v = d.bytes;
                    for (int i = 0; i < K; i++) {
                        if (!v[i]) zero++;
                        if (i && v[i] < v[i - 1]) nonmono++;
                        if (mode >= 2 && ((uint64_t *)out.contents)[i] != v[i]) mism++;
                    }
                    // Stamp time relative to the commit's GPU window. The feedback times are host seconds
                    // (mach absolute time base); the stamps are GPU ticks, which on Apple silicon share the
                    // timebase: compare the first stamp's distance to the start of the window with the
                    // last one's to its end.
                    double span_us = (double)(v[K - 1] - v[0]) / freq * 1e6;
                    first[r] = span_us;
                    last[r] = gpu[r] - span_us;
                }
            }
            double g = median(gpu, reps);
            if (mode == 0) base = g;
            printf("%-9s GPU %8.1f us/commit (%+7.1f vs none, %+6.2f us per CB)", names[mode], g, g - base, (g - base) / K);
            if (mode >= 1)
                printf("  CPU resolveCounterRange(%d) %.1f us  first..last stamp %.1f us, window - that %.1f us  zero %d nonmono %d mismatch %d",
                       K, median(cpu, reps), median(first, reps), median(last, reps), zero, nonmono, mism);
            printf("\n");
            free(gpu); free(cpu); free(first); free(last);
        }
    }
    return 0;
}
