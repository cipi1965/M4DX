// SPDX-License-Identifier: LGPL-3.0-or-later
// waitcost: what queue events cost between commits that keep the GPU busy. (No Wine, no M4DX.) Every variant commits the same 100 pieces of
// copy work (each behind a queue barrier) in one go; the GPU starts when all are committed. Printed: microseconds more per
// commit than variant 0, from the first commit's GPU start to the last one's end (median of the rounds).
//   0: one queue, only barriers   1: + a shared-event signal per commit   2: + a wait for the queue's own signal (Queue::order_across_wait)
//   3: + a wait for an event reached long ago, without 2's   4: work alternating between two queues, linked by a shared event
//   5: the same, linked by a non-shared MTLEvent (what M4DX_GPU_EVENT_WAITS=1 does)
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/waitcost.m -o waitcost
// Usage: waitcost <rounds> <KB per copy>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>

enum { N = 100, V = 6 };
static int cmp(const void *a, const void *b) { double d = *(double *)a - *(double *)b; return (d > 0) - (d < 0); }

int main(int argc, char **argv) {
    int rounds = argc > 1 ? atoi(argv[1]) : 15;
    NSUInteger size = (NSUInteger)(argc > 2 ? atoi(argv[2]) : 8192) << 10;
    id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
    id<MTLBuffer> buf = [dev newBufferWithLength:2 * size options:MTLResourceStorageModePrivate];
    id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:nil];
    [rs addAllocation:buf]; [rs commit]; [rs requestResidency];
    id<MTL4CommandQueue> q[2];
    for (int i = 0; i < 2; i++) { q[i] = [dev newMTL4CommandQueue]; [q[i] addResidencySet:rs]; }
    id<MTLSharedEvent> go = [dev newSharedEvent], S = [dev newSharedEvent], old = [dev newSharedEvent], D = [dev newSharedEvent];
    id<MTLEvent> E = [dev newEvent];
    old.signaledValue = 1;
    double *t = calloc(V * rounds, sizeof(double));
    uint64_t g = 0, s = 0, e = 0, d = 0;
    static int errors;
    for (int r = 0; r < rounds * V && !errors; r++) @autoreleasepool {
        int v = r % V;
        __block double first = 1e30, last = 0;
        __block int left = N;
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        NSLock *lock = [NSLock new];
        g++;
        for (int i = 0; i < (v >= 4 ? 2 : 1); i++) [q[i] waitForEvent:go value:g];
        for (int k = 0; k < N; k++) {
            id<MTL4CommandQueue> c = q[v >= 4 ? k & 1 : 0];
            if (v == 2 && k) [c waitForEvent:S value:s];
            if (v == 3) [c waitForEvent:old value:1];
            if (v == 4 && k) [c waitForEvent:S value:s];
            if (v == 5 && k) [c waitForEvent:E value:e];
            id<MTL4CommandAllocator> a = [dev newCommandAllocator];
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:a];
            id<MTL4ComputeCommandEncoder> x = [cb computeCommandEncoder];
            [x barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
            [x copyFromBuffer:buf sourceOffset:(k & 1) * size toBuffer:buf destinationOffset:(~k & 1) * size size:size];
            [x endEncoding];
            [cb endCommandBuffer];
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
                (void)a;
                [lock lock];
                if (f.error) errors++;
                first = MIN(first, f.GPUStartTime); last = MAX(last, f.GPUEndTime);
                if (!--left) dispatch_semaphore_signal(done);
                [lock unlock];
            }];
            id<MTL4CommandBuffer> l[1] = { cb };
            [c commit:l count:1 options:o];
            if (v >= 1 && v <= 4) [c signalEvent:S value:++s];
            if (v == 5) [c signalEvent:E value:++e];
        }
        usleep(2000);
        go.signaledValue = g;
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC))) { printf("no end within 10 s\n"); return 2; }
        t[v * rounds + r / V] = (last - first) * 1e6 / N;
        for (int i = 0; i < 2; i++) { [q[i] signalEvent:D value:++d]; [D waitUntilSignaledValue:d timeoutMS:3000]; }
    }
    if (errors) { printf("GPU errors %d\n", errors); return 3; }
    for (int v = 0; v < V; v++) qsort(t + v * rounds, rounds, sizeof(double), cmp);
    double base = t[rounds / 2];
    for (int v = 0; v < V; v++) printf("variant %d: %.1f us per commit, %+.1f (quartiles %.1f..%.1f)\n", v, t[v * rounds + rounds / 2], t[v * rounds + rounds / 2] - base, t[v * rounds + rounds / 4], t[v * rounds + rounds * 3 / 4]);
    return 0;
}
