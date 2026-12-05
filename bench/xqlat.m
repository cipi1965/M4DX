// SPDX-License-Identifier: LGPL-3.0-or-later
// Cross-queue handoff latency on the GPU: queue A runs a ~2 ms kernel, then signalEvent(v); queue B
// (committed first, so it is already waiting) waits for v and runs a tiny kernel. The gap is
// B.GPUStartTime - A.GPUEndTime from MTL4CommitFeedback. Modes: shared (MTLSharedEvent),
// event (plain MTLEvent, GPU-only), same (both command buffers on one queue, no event).
// Build: clang -fobjc-arc -framework Metal -framework Foundation xqlat.m -o xqlat
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dispatch/dispatch.h>

static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }

int main(int argc, char **argv) {
  const char *mode = argc > 1 ? argv[1] : "shared";
  int iters = argc > 2 ? atoi(argv[2]) : 100;
  unsigned spin = argc > 3 ? atoi(argv[3]) : 4000;
  id<MTLDevice> d = MTLCreateSystemDefaultDevice(); NSError *e = nil;
  id<MTLLibrary> l = [d newLibraryWithSource:@"#include <metal_stdlib>\nusing namespace metal;\n"
    "kernel void k(device uint *o [[buffer(0)]], constant uint &n [[buffer(1)]], uint i [[thread_position_in_grid]]) {"
    " uint x = i; for (uint j = 0; j < n; j++) x = x * 1664525u + 1013904223u; o[i] = x; }"
    options:nil error:&e];
  id<MTL4Compiler> comp = [d newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e];
  MTL4ComputePipelineDescriptor *pd = [MTL4ComputePipelineDescriptor new];
  MTL4LibraryFunctionDescriptor *fd = [MTL4LibraryFunctionDescriptor new]; fd.name = @"k"; fd.library = l;
  pd.computeFunctionDescriptor = fd;
  id<MTLComputePipelineState> p = [comp newComputePipelineStateWithDescriptor:pd compilerTaskOptions:nil error:&e];
  const NSUInteger N = 1 << 18;
  id<MTLBuffer> b = [d newBufferWithLength:N * 4 options:MTLResourceStorageModePrivate];
  id<MTLBuffer> args = [d newBufferWithLength:256 options:MTLResourceStorageModeShared];
  ((uint32_t *)args.contents)[0] = spin; ((uint32_t *)args.contents)[16] = 1;
  id<MTL4CommandQueue> qa = [d newMTL4CommandQueue];
  id<MTL4CommandQueue> qb = strcmp(mode, "same") ? [d newMTL4CommandQueue] : qa;
  id<MTLResidencySet> rs = [d newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
  [rs addAllocation:b]; [rs addAllocation:args]; [rs commit]; [qa addResidencySet:rs]; if (qb != qa) [qb addResidencySet:rs];
  MTL4ArgumentTableDescriptor *td = [MTL4ArgumentTableDescriptor new]; td.maxBufferBindCount = 2;
  id<MTL4ArgumentTable> ta = [d newArgumentTableWithDescriptor:td error:&e], tb = [d newArgumentTableWithDescriptor:td error:&e];
  [ta setAddress:b.gpuAddress atIndex:0]; [ta setAddress:args.gpuAddress atIndex:1];
  [tb setAddress:b.gpuAddress atIndex:0]; [tb setAddress:args.gpuAddress + 64 atIndex:1];
  id<MTLEvent> ev = strcmp(mode, "event") ? (id<MTLEvent>)[d newSharedEvent] : [d newEvent];
  id<MTLSharedEvent> done = [d newSharedEvent];
  id<MTL4CommandAllocator> aa = [d newCommandAllocator], ab = [d newCommandAllocator];
  double *gap = calloc(iters, sizeof(double));
  for (int i = 1; i <= iters; i++) {
    __block double aEnd = 0, bStart = 0;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    [aa reset]; [ab reset];
    id<MTL4CommandBuffer> ca = [d newCommandBuffer], cbb = [d newCommandBuffer];
    [ca beginCommandBufferWithAllocator:aa];
    id<MTL4ComputeCommandEncoder> ea = [ca computeCommandEncoder];
    [ea setComputePipelineState:p]; [ea setArgumentTable:ta];
    [ea dispatchThreads:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)]; [ea endEncoding];
    [ca endCommandBuffer];
    [cbb beginCommandBufferWithAllocator:ab];
    id<MTL4ComputeCommandEncoder> eb = [cbb computeCommandEncoder];
    [eb setComputePipelineState:p]; [eb setArgumentTable:tb];
    [eb dispatchThreads:MTLSizeMake(256, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)]; [eb endEncoding];
    [cbb endCommandBuffer];
    MTL4CommitOptions *oa = [MTL4CommitOptions new], *ob = [MTL4CommitOptions new];
    [oa addFeedbackHandler:^(id<MTL4CommitFeedback> f) { aEnd = f.GPUEndTime; dispatch_semaphore_signal(sem); }];
    [ob addFeedbackHandler:^(id<MTL4CommitFeedback> f) { bStart = f.GPUStartTime; dispatch_semaphore_signal(sem); }];
    id<MTL4CommandBuffer> arra[1] = { ca }, arrb[1] = { cbb };
    if (qb == qa) {
      [qa commit:arra count:1 options:oa]; [qa commit:arrb count:1 options:ob];
    } else {
      [qb waitForEvent:ev value:i]; [qb commit:arrb count:1 options:ob];
      [qa commit:arra count:1 options:oa]; [qa signalEvent:ev value:i];
    }
    [qb signalEvent:done value:i];
    [done waitUntilSignaledValue:i timeoutMS:5000];
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER); dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    gap[i - 1] = (bStart - aEnd) * 1e6;
  }
  qsort(gap, iters, sizeof(double), cmpd);
  printf("%s %s: A-end -> B-start gap us p10 %.0f p50 %.0f p90 %.0f max %.0f\n", d.name.UTF8String, mode,
         gap[iters / 10], gap[iters / 2], gap[iters * 9 / 10], gap[iters - 1]);
}
