// SPDX-License-Identifier: LGPL-3.0-or-later
// sigvis: once the CPU sees a queue's shared-event signal behind a commit, may the next commit read that commit's writes
// WITHOUT a barrier? (No Wine, no M4DX. M4DX leaves its ExecuteCommandLists barrier out when the queue looks idle.) Each round is a
// chain of 60 commits, each copying 256 KB from cell k to k + 1; the CPU then compares every cell with the first. Bits of `mode`:
//   1: before the next commit the CPU waits for the event signalled behind this one   2: ... for its feedback   (0: neither)
//   4: each commit starts with a queue barrier   8: two other queues copy other cells all the time
//   16: up to 100 us pause after that wait   32: a second signal behind each commit, on another shared event
//   64: the CPU's wait is not for this commit but only a look: barrier only if the event isn't there yet (what M4DX does)
//   128: as 64, looking at the feedback
//   256: a queue wait before each commit, for an event the CPU signals 0-60 us after that commit   512: ... signals just before the wait
//   1024: ... that another queue signals after the commit   2048: the barrier is an encoder (barrier both ways) in a command buffer of its own
//   4096: after that wait one for the queue's own signal behind the last commit (T)   8192: the same before it   16384: ... after it, on a
//   non-shared event   32768: an MTLFence from each commit to the next   65536: no signal behind the commits (T, U and O are off)
//   131072: that signal is on a non-shared event   262144: the commits alternate between two queues (with 1: only the CPU's wait orders them)
// 256, 512 and 1024 with 4: is the barrier enough when a queue wait stands between the two commits? By MTL4CommandEncoder.h it should be;
// on an M2 Pro it isn't while the event is still to come (with 65536, no signal in the chain, about 3 to 5 times less often).
// Mode 0 is the control that may fail (nothing orders the copies), 4 the one that must not.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/sigvis.m -o sigvis
// Usage: sigvis <seconds per mode> <mode>...
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>

enum { CELL = 256 << 10, N = 60 };
static id<MTLDevice> dev;
static id<MTLBuffer> buf;
static int errors;
static id<MTLFence> fence;

static void commit(id<MTL4CommandQueue> q, id<MTL4CommandAllocator> a, int from, int to, int barrier, int *done) {
    id<MTL4CommandBuffer> l[2];
    int c = 0;
    if (barrier == 2) {
        id<MTL4CommandAllocator> a2 = [dev newCommandAllocator];
        id<MTL4CommandBuffer> b = [dev newCommandBuffer];
        [b beginCommandBufferWithAllocator:a2];
        id<MTL4ComputeCommandEncoder> e = [b computeCommandEncoder];
        [e barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
        [e barrierAfterStages:MTLStageDispatch | MTLStageBlit beforeQueueStages:MTLStageAll visibilityOptions:MTL4VisibilityOptionDevice];
        [e endEncoding];
        [b endCommandBuffer];
        l[c++] = b;
    }
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:a];
    id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
    if (barrier == 1) [e barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
    if (fence && from < N) [e waitForFence:fence beforeEncoderStages:MTLStageBlit];
    [e copyFromBuffer:buf sourceOffset:from * CELL toBuffer:buf destinationOffset:to * CELL size:CELL];
    if (fence && from < N) [e updateFence:fence afterEncoderStages:MTLStageBlit];
    [e endEncoding];
    [cb endCommandBuffer];
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { (void)a; if (f.error) __sync_fetch_and_add(&errors, 1); __atomic_fetch_add(done, 1, __ATOMIC_RELEASE); }];
    l[c++] = cb;
    [q commit:l count:c options:o];
}

static uint64_t now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }

int main(int argc, char **argv) {
    dev = MTLCreateSystemDefaultDevice();
    buf = [dev newBufferWithLength:(N + 5) * CELL options:MTLResourceStorageModeShared];
    id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:nil];
    [rs addAllocation:buf]; [rs commit]; [rs requestResidency];
    id<MTL4CommandQueue> q[3];
    for (int i = 0; i < 3; i++) { q[i] = [dev newMTL4CommandQueue]; [q[i] addResidencySet:rs]; }
    id<MTLSharedEvent> T = [dev newSharedEvent], U = [dev newSharedEvent], W = [dev newSharedEvent], D = [dev newSharedEvent];
    id<MTLEvent> O = [dev newEvent], X = [dev newEvent];
    uint64_t x = 0;
    static int fb, other;
    uint64_t t = 0, d = 0, wv = 0, *p = buf.contents, n = CELL / 8;
    double secs = argc > 1 ? atof(argv[1]) : 5;
    for (int m = 2; m < argc; m++) {
        int mode = atoi(argv[m]), slow = 0, rounds = 0, bad = 0, badfree = 0, links = 0, freel = 0;
        fence = mode & 32768 ? [dev newFence] : nil;
        [q[0] signalEvent:O value:t];
        uint64_t stop = now() + (uint64_t)(secs * 1e9);
        for (; now() < stop && !errors && !slow; rounds++) @autoreleasepool {
            uint64_t v = ((uint64_t)(mode + 1) << 32) | (uint64_t)(rounds + 1);
            for (uint64_t i = 0; i < n; i++) p[i] = v;
            memset(p + n, 0xDD, N * CELL);
            fb = other = 0;
            int others = 0;
            int barrier[N];
            for (int k = 0; k < N; k++) {
                if ((mode & 8) && k % 4 == 0) for (int i = 1; i < 3; i++, others++) commit(q[i], [dev newCommandAllocator], N + 2 * i - 1, N + 2 * i, NO, &other);
                BOOL seen = mode & 128 ? __atomic_load_n(&fb, __ATOMIC_ACQUIRE) >= k : T.signaledValue >= t;
                barrier[k] = (mode & 4) || ((mode & 192) && !seen);
                if (barrier[k] && (mode & 2048)) barrier[k] = 2;
                if (mode & 512) W.signaledValue = wv + 1;
                if (mode & 8192) [q[0] waitForEvent:T value:t];
                if (mode & (256 | 512 | 1024)) [q[0] waitForEvent:W value:++wv];
                if (mode & 4096) [q[0] waitForEvent:T value:t];
                if (mode & 16384) [q[0] waitForEvent:O value:t];
                id<MTL4CommandQueue> c = q[(mode & 262144) && (k & 1) ? 1 : 0];
                commit(c, [dev newCommandAllocator], k, k + 1, barrier[k], &fb);
                if (mode & 131072) [c signalEvent:X value:++x];
                else if (!(mode & 65536)) [c signalEvent:T value:++t];
                if (mode & 32) [q[0] signalEvent:U value:t];
                if (mode & 16384) [q[0] signalEvent:O value:t];
                uint64_t end = now() + arc4random_uniform(60000);
                if (mode & 256) { while (now() < end) { } W.signaledValue = wv; }
                if (mode & 1024) [q[1] signalEvent:W value:wv];
                end = now() + 1000000000ull;
                while (((mode & 1) && T.signaledValue < t) || ((mode & 2) && __atomic_load_n(&fb, __ATOMIC_ACQUIRE) <= k)) if (now() > end) { slow = 1; break; }
                if (mode & 16) { end = now() + arc4random_uniform(100000); while (now() < end) { } }
            }
            for (int i = 0; i < 3; i++) { [q[i] signalEvent:D value:++d]; if (![D waitUntilSignaledValue:d timeoutMS:3000]) slow = 1; }
            while (__atomic_load_n(&fb, __ATOMIC_ACQUIRE) < N || __atomic_load_n(&other, __ATOMIC_ACQUIRE) < others) usleep(20);
            // Only the first wrong cell of a chain counts: the ones behind it copied its fault.
            for (int k = 0; k < N; k++) {
                links++; freel += !barrier[k];
                uint64_t w = 0, a = n, b = 0;
                for (uint64_t i = 0; i < n; i++) if (p[(k + 1) * n + i] != v) { w++; if (i < a) a = i; b = i; }
                if (!w) continue;
                if (bad++ < 4) printf("  round %d link %d (barrier %d): %llu of %llu words wrong, %llu..%llu\n", rounds, k, barrier[k], w, n, a, b);
                badfree += !barrier[k];
                break;
            }
        }
        printf("mode %3d: %d of %d chains wrong, %d at a link without a barrier; %d links, %d without a barrier; slow %d, GPU errors %d\n", mode, bad, rounds, badfree, links, freel, slow, errors);
        fflush(stdout);
        if (errors) return 3;
    }
    return 0;
}
