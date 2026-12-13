// SPDX-License-Identifier: LGPL-3.0-or-later
// fwdhold: M4DX_GPU_EVENT's forward, natively (no Wine, no M4DX). Two MTL4 queues, every commit with a feedback handler. Per frame k:
//   D: commit Dk (slow); then waitForEvent(E, k)            [E: C's GPU signal]
//   C: waitForEvent(B, k); commit Ck (slow); signalEvent(E, k)
//   B is set to k by the CPU from Dk's feedback handler (the forward of "D: Signal(B, k)" after Dk).
// Frame k+1's D commit sits behind D's wait for (E, k). Frames are encoded without CPU waits (up to 2 in flight).
// A frame taking > 1 s = Dk's feedback was held back (the GPU had finished Dk), the deadlock Metal breaks at 4 s.
// Finding (M5 Max 40-core GPU, macOS 27.2.1): with the D wait, 9 of 20 frames take 4 s (Metal drops the wait); the
// commit feedback of Dk comes 4 s after the GPU finished it. Without the D wait (arg 3 = 0) every frame takes < 25 ms.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/fwdhold.m -o fwdhold
// Usage: fwdhold [frames (30)] [slow iterations (100000)] [D waits on E: 1 (default) or 0]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>
#include <mach/mach_time.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void slow(device uint *s [[buffer(0)]], constant uint &n [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid);
    for (uint i = 0; i < n; i++) x = fma(x, 1.0001f, 0.5f);
    if (x == -1.0f) s[0] = 1;
}
)MSL";

static double now_ms(void) { static mach_timebase_info_data_t tb; if (!tb.denom) mach_timebase_info(&tb); return (double)mach_absolute_time() * tb.numer / tb.denom / 1e6; }

int main(int argc, char **argv) {
    @autoreleasepool {
        int frames = argc > 1 ? atoi(argv[1]) : 30;
        unsigned iters = argc > 2 ? (unsigned)atoi(argv[2]) : 100000;
        int ewait = argc > 3 ? atoi(argv[3]) : 1;   // 1: D waits on E after Dk (as tlvasync); 0: no D wait
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e];
        id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"slow"] error:&e];
        id<MTLBuffer> buf = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
        *(uint32_t *)((char *)buf.contents + 256) = iters;
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:buf]; [rs commit];
        id<MTL4CommandQueue> qd = [dev newMTL4CommandQueue], qc = [dev newMTL4CommandQueue];
        [qd addResidencySet:rs]; [qc addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
        [at setAddress:buf.gpuAddress atIndex:0]; [at setAddress:buf.gpuAddress + 256 atIndex:1];
        id<MTLSharedEvent> B = [dev newSharedEvent], E = [dev newSharedEvent], Dd = [dev newSharedEvent];
        __block double worst = 0, last = now_ms();
        int slow_frames = 0;
        for (int k = 1; k <= frames; k++) @autoreleasepool {
            if (k > 2 && ![Dd waitUntilSignaledValue:k - 2 timeoutMS:10000]) { printf("timeout at frame %d\n", k); return 2; }
            double t = now_ms(); if (k > 2 && t - last > 1000) slow_frames++; if (t - last > worst && k > 2) worst = t - last; last = t;
            id<MTL4CommandBuffer> cbs[2];
            for (int i = 0; i < 2; i++) {
                id<MTL4CommandAllocator> a = [dev newCommandAllocator];
                cbs[i] = [dev newCommandBuffer]; [cbs[i] beginCommandBufferWithAllocator:a];
                id<MTL4ComputeCommandEncoder> en = [cbs[i] computeCommandEncoder];
                [en setComputePipelineState:ps]; [en setArgumentTable:at];
                [en dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                [en endEncoding]; [cbs[i] endCommandBuffer];
            }
            id<MTL4CommandBuffer> pd[1] = { cbs[0] }, pc[1] = { cbs[1] };
            MTL4CommitOptions *od = [MTL4CommitOptions new], *oc = [MTL4CommitOptions new];
            uint64_t kk = k;
            [od addFeedbackHandler:^(id<MTL4CommitFeedback> f) { if (B.signaledValue < kk) B.signaledValue = kk; if (Dd.signaledValue < kk) Dd.signaledValue = kk; }];
            [oc addFeedbackHandler:^(id<MTL4CommitFeedback> f) { }];
            [qd commit:pd count:1 options:od];
            [qc waitForEvent:B value:k];
            [qc commit:pc count:1 options:oc];
            [qc signalEvent:E value:k];
            if (ewait) [qd waitForEvent:E value:k];
        }
        [Dd waitUntilSignaledValue:frames timeoutMS:20000];
        printf("frames %d, D waits on E %d: frames over 1 s %d, worst %.0f ms\n", frames, ewait, slow_frames, worst);
    }
    return 0;
}
