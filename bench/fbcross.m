// SPDX-License-Identifier: LGPL-3.0-or-later
// fbcross: is a commit's feedback held back by a Wait on ANOTHER Metal 4 queue? (No Wine, no M4DX.) Bits of `mode`:
//   1: queue A waits for E (non-shared MTLEvent) before its commit; queue B signals E
//   2: A's wait is encoded 300 us before B's signal (else after it)
//   4: B then waits for S, which the CPU only sets after A's feedback came (or 1.5 s), with a commit behind that wait
//   8: A signals the non-shared event X after its commit      16: A signals the shared event T after its commit
//   32: a third queue also waits for S                         64: E is a shared event
// Prints how often A's feedback took over 1 s, and whether T (16) had its value by then.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/fbcross.m -o fbcross
// Usage: fbcross <rounds> <mode>...
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>

static id<MTLDevice> dev;
static id<MTLBuffer> buf;

static void commit(id<MTL4CommandQueue> q, dispatch_semaphore_t s, int *errors) {
    id<MTL4CommandAllocator> a = [dev newCommandAllocator];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:a];
    id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e copyFromBuffer:buf sourceOffset:0 toBuffer:buf destinationOffset:1 << 20 size:256 << 10];
    [e endEncoding];
    [cb endCommandBuffer];
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { (void)a; if (f.error) __sync_fetch_and_add(errors, 1); if (s) dispatch_semaphore_signal(s); }];
    id<MTL4CommandBuffer> l[1] = { cb };
    [q commit:l count:1 options:o];
}

int main(int argc, char **argv) {
    static int errors;
    dev = MTLCreateSystemDefaultDevice();
    buf = [dev newBufferWithLength:2 << 20 options:MTLResourceStorageModeShared];
    id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:nil];
    [rs addAllocation:buf]; [rs commit]; [rs requestResidency];
    id<MTL4CommandQueue> q[3];
    for (int i = 0; i < 3; i++) { q[i] = [dev newMTL4CommandQueue]; [q[i] addResidencySet:rs]; }
    id<MTL4CommandQueue> qa = q[0];
    int rounds = argc > 1 ? atoi(argv[1]) : 50;
    for (int m = 2; m < argc; m++) {
        int mode = atoi(argv[m]), late = 0, there = 0;
        id<MTLEvent> E = mode & 64 ? [dev newSharedEvent] : [dev newEvent], X = [dev newEvent];
        id<MTLSharedEvent> S = [dev newSharedEvent], T = [dev newSharedEvent], D = [dev newSharedEvent];
        for (int r = 1; r <= rounds && late < 3 && !errors; r++) @autoreleasepool {
            dispatch_semaphore_t s = dispatch_semaphore_create(0);
            void (^A)(void) = ^{
                if (mode & 1) [qa waitForEvent:E value:r];
                commit(qa, s, &errors);
                if (mode & 8) [qa signalEvent:X value:r];
                if (mode & 16) [qa signalEvent:T value:r];
            };
            if (mode & 2) { A(); usleep(300); }
            commit(q[1], NULL, &errors);
            [q[1] signalEvent:E value:r];
            if (!(mode & 2)) A();
            for (int i = 1; i < (mode & 32 ? 3 : 2) && mode & 4; i++) { [q[i] waitForEvent:S value:r]; commit(q[i], NULL, &errors); }
            if (dispatch_semaphore_wait(s, dispatch_time(DISPATCH_TIME_NOW, 1500 * NSEC_PER_MSEC))) { late++; there += T.signaledValue >= r; }
            S.signaledValue = r;
            for (int i = 0; i < 3; i++) { [q[i] signalEvent:D value:r * 3 + i]; [D waitUntilSignaledValue:r * 3 + i timeoutMS:6000]; }
        }
        printf("mode %3d: %d late of up to %d rounds (T there in %d), GPU errors %d\n", mode, late, rounds, there, errors);
        fflush(stdout);
        if (errors) return 3;
    }
    return 0;
}
