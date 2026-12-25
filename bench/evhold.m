// SPDX-License-Identifier: LGPL-3.0-or-later
// evhold: does a Metal 4 queue that goes into a queue wait hold back an MTLEvent signal it encoded before that wait? (No Wine, no
// M4DX.) Per round k, encoded in a random order of the two queues with small random pauses:
//   A: commit; signalEvent:E k; [signalEvent:T k]; waitForEvent:S k      (S: a shared event the CPU sets last; T: shared)
//   B: [waitForEvent:P k;] waitForEvent:E k; commit; signalEvent:D k     (D: shared; P: a second event A signals before E)
// The CPU waits for D (1.5 s), then sets S. Nothing B needs is behind A's wait, so D must always come at once.
// Bits of `mode`: 1 A's wait on S (else none), 2 T, 4 P, 8 E is a shared event, 16 an empty commit between E's signal and the wait,
//   32 E signalled a second time (the same value) behind that empty commit, 64 E signalled again, higher, behind A's wait for S and a commit
//   128 A always encoded first, 256 B always first
//   512 A's commit first waits for G, a third queue C's non-shared event; C then waits for S as well (without 1: only C does)
// Prints the rounds in which D was late, and whether E's signal had been encoded before B's wait in them.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/evhold.m -o evhold
// Usage: evhold <rounds> <mode>...
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>

static id<MTLDevice> dev;
static id<MTLBuffer> buf;
static int errors;

static void commit(id<MTL4CommandQueue> q, int empty) {
    id<MTL4CommandAllocator> a = [dev newCommandAllocator];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:a];
    if (!empty) {
        id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
        [e copyFromBuffer:buf sourceOffset:0 toBuffer:buf destinationOffset:1 << 20 size:256 << 10];
        [e endEncoding];
    }
    [cb endCommandBuffer];
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { (void)a; if (f.error) __sync_fetch_and_add(&errors, 1); }];
    id<MTL4CommandBuffer> l[1] = { cb };
    [q commit:l count:1 options:o];
}

int main(int argc, char **argv) {
    dev = MTLCreateSystemDefaultDevice();
    buf = [dev newBufferWithLength:2 << 20 options:MTLResourceStorageModeShared];
    id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:nil];
    [rs addAllocation:buf]; [rs commit]; [rs requestResidency];
    id<MTL4CommandQueue> a = [dev newMTL4CommandQueue], b = [dev newMTL4CommandQueue], c = [dev newMTL4CommandQueue];
    [a addResidencySet:rs]; [b addResidencySet:rs]; [c addResidencySet:rs];
    int rounds = argc > 1 ? atoi(argv[1]) : 1000;
    srandom(1);
    for (int m = 2; m < argc; m++) {
        int mode = atoi(argv[m]), late = 0, first = 0, r = 1;
        id<MTLEvent> E = mode & 8 ? [dev newSharedEvent] : [dev newEvent], P = [dev newEvent], G = [dev newEvent];
        id<MTLSharedEvent> S = [dev newSharedEvent], T = [dev newSharedEvent], D = [dev newSharedEvent];
        NSDate *t0 = [NSDate date];
        for (; r <= rounds && late < 4 && !errors; r++) @autoreleasepool {
            void (^A)(void) = ^{
                if (mode & 512) { commit(c, 0); [c signalEvent:G value:r]; [c waitForEvent:S value:r]; commit(c, 0); [a waitForEvent:G value:r]; }
                if (mode & 4) { commit(a, 0); [a signalEvent:P value:r]; }
                commit(a, 0);
                [a signalEvent:E value:2 * r];
                if (mode & 2) [a signalEvent:T value:r];
                if (mode & 16) commit(a, 1);
                if (mode & 32) [a signalEvent:E value:2 * r];
                if (mode & 1) [a waitForEvent:S value:r];
                if (mode & 64) { commit(a, 0); [a signalEvent:E value:2 * r + 1]; }
            };
            void (^B)(void) = ^{
                if (mode & 4) [b waitForEvent:P value:r];
                [b waitForEvent:E value:2 * r];
                commit(b, 0);
                [b signalEvent:D value:r];
            };
            int af = mode & 128 ? 1 : mode & 256 ? 0 : random() & 1, us = random() % 3 ? 0 : random() % 300;
            if (af) A(); else B();
            if (us) usleep(us);
            if (af) B(); else A();
            if (![D waitUntilSignaledValue:r timeoutMS:1500]) { late++; first += af; }
            S.signaledValue = r;
            [D waitUntilSignaledValue:r timeoutMS:6000];
        }
        printf("mode %3d: %d late in %d rounds (%d of them with the signal encoded first), GPU errors %d, %.1f s\n", mode, late, r - 1, first, errors, -t0.timeIntervalSinceNow);
        fflush(stdout);
        if (errors) return 3;
    }
    return 0;
}
