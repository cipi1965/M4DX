// SPDX-License-Identifier: LGPL-3.0-or-later
// kickbench: what does a dependency between two Metal 4 command buffers cost on the GPU timeline?
//
// Every case runs a producer command buffer P (one compute encoder, `bigGroups` threadgroups that fill the GPU for
// ~2 ms with the defaults) and a consumer C (small: `smallGroups` threadgroups), both committed long before P ends, so the
// CPU is never late. The gap is C's GPUStartTime − P's GPUEndTime from the commit feedback (negative = overlap).
//
//   1q none           same queue, two commits, no barrier (Metal may overlap them)
//   1q qbarrier       same queue, C's encoder starts with barrierAfterQueueStages:Dispatch (M4DX's ECL barrier)
//   1q qbar+timeline  as qbarrier, plus a queue signalEvent on a timeline after each commit (what M4DX does)
//   1q fence          same queue, P's encoder updateFence, C's encoder waitForFence (MTLFence, same queue only)
//   1q wait reached   same queue + qbarrier, plus a queue waitForEvent on a value the CPU signalled before
//   2q wait           (a) P on queue A + signalEvent; queue B waitForEvent, C committed after P's commit
//   2q wait, B first  B's wait + C committed first, then (100 µs later) P + signal on A (wait on a later signal)
//   2q wait reached   (b) B commits a producer P' (same size as P) then waits on a value already reached, then C
//                     (gap is P'->C on B: the cost of an already-satisfied wait at a command-buffer boundary)
//   cpu wait+commit   (d) P + signal on A; the CPU blocks in waitUntilSignaledValue, then commits C on B
//   cpu spin+commit   (d) as above, the CPU spins on signaledValue
//   1q qbar on B      same-queue baseline on B for (b) and (e)
//   2q wait, signal done on GPU early (e): B is busy with its own producer; a small CB on A signals long before B
//                     reaches its wait (satisfied on the GPU, not at encode time)
//   producer / consumer alone: their durations
//
// Chains (n small command buffers of `smallGroups` threadgroups, each depending on the previous, all committed up
// front behind a CPU-signalled gate): wall time, its excess per link over "one CB of n encoders", and for separate
// commits the mean start(i+1) - end(i):
//   1q n commits (queue barrier; + timeline signal; + reached wait; no barrier; MTLFence), one commit of n CBs,
//   one CB of n encoders, 2q ping-pong (alternate queues, signal/wait per link, with/without timeline signals),
//   and timestamps between the encoders of one CB: CB-level writeTimestampIntoHeap alone; + M4DX's resolve
//   sequence per timestamp (timestamps.rs: All->Dispatch barrier encoder + updateFence, then resolveCounterHeap
//   waiting on the fence); encoder-level writeTimestampWithGranularity (relaxed); + one resolve at the end;
//   CB-level timestamps with one resolve at the end; CB-level timestamp + resolve with no fence.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/kickbench.m -o kickbench
// Run:   ./kickbench [reps=40 bigIters=20000 bigGroups=2048 smallGroups=64 chainN=16 [onlyPairCase]]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <unistd.h>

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

typedef struct { double start, end; } Span;
static int cmpd(const void *x, const void *y) { double d = *(const double *)x - *(const double *)y; return d < 0 ? -1 : d > 0; }

int main(int argc, char **argv) {
    @autoreleasepool {
        int REPS = argc > 1 ? atoi(argv[1]) : 40;
        uint32_t bigIters = argc > 2 ? atoi(argv[2]) : 20000, bigGroups = argc > 3 ? atoi(argv[3]) : 2048;
        uint32_t smallGroups = argc > 4 ? atoi(argv[4]) : 64;
        int N = argc > 5 ? atoi(argv[5]) : 16;
        int only = argc > 6 ? atoi(argv[6]) : -1;   // run only this pair case (for an Instruments trace), no chains
        uint32_t smallIters = 2000;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> cps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_heavy"] error:&e];
        if (!cps) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> qa = [dev newMTL4CommandQueue], qb = [dev newMTL4CommandQueue];
        enum { NAL = 40 };
        NSMutableArray<id<MTL4CommandAllocator>> *al = [NSMutableArray new];
        for (int i = 0; i < NAL; i++) [al addObject:[dev newCommandAllocator]];
        id<MTLBuffer> params = [dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
        size_t outLen = (size_t)bigGroups * 64 * 4 * 2;
        id<MTLBuffer> out = [dev newBufferWithLength:outLen options:MTLResourceStorageModePrivate];
        uint32_t *pp = params.contents; pp[0] = bigIters; pp[16] = smallIters;
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:params]; [rs addAllocation:out]; [rs commit]; [qa addResidencySet:rs]; [qb addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> atBig = [dev newArgumentTableWithDescriptor:atd error:&e], atSmall = [dev newArgumentTableWithDescriptor:atd error:&e];
        [atBig setAddress:params.gpuAddress atIndex:0]; [atBig setAddress:out.gpuAddress atIndex:1];
        [atSmall setAddress:params.gpuAddress + 64 atIndex:0]; [atSmall setAddress:out.gpuAddress + outLen / 2 atIndex:1];
        id<MTLSharedEvent> ev = [dev newSharedEvent], ev2 = [dev newSharedEvent], tlA = [dev newSharedEvent], tlB = [dev newSharedEvent];
        id<MTLFence> fence = [dev newFence], tsFence = [dev newFence];
        MTL4CounterHeapDescriptor *hd = [MTL4CounterHeapDescriptor new]; hd.type = MTL4CounterHeapTypeTimestamp; hd.count = 256;
        id<MTL4CounterHeap> heap = [dev newCounterHeapWithDescriptor:hd error:&e]; if (!heap) { NSLog(@"%@", e); return 1; }
        id<MTLBuffer> tsOut = [dev newBufferWithLength:256 * 8 options:MTLResourceStorageModeShared];
        [rs addAllocation:tsOut]; [rs commit];
        __block uint64_t evv = 0, ev2v = 0, tla = 0, tlb = 0;
        __block int nal = 0;

        // flags for enc(): 1 = queue barrier at start, 2 = updateFence at end, 4 = waitForFence at start
        void (^enc)(id<MTL4CommandBuffer>, BOOL, int) = ^(id<MTL4CommandBuffer> cb, BOOL big, int flags) {
            id<MTL4ComputeCommandEncoder> c = [cb computeCommandEncoder];
            if (flags & 1) [c barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            if (flags & 4) [c waitForFence:fence beforeEncoderStages:MTLStageDispatch];
            [c setComputePipelineState:cps];
            [c setArgumentTable:big ? atBig : atSmall];
            [c dispatchThreadgroups:MTLSizeMake(big ? bigGroups : smallGroups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (flags & 2) [c updateFence:fence afterEncoderStages:MTLStageDispatch];
            [c endEncoding];
        };
        id<MTL4CommandBuffer> (^mk)(BOOL, int) = ^id<MTL4CommandBuffer>(BOOL big, int flags) {
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:al[nal++]];
            enc(cb, big, flags);
            [cb endCommandBuffer];
            return cb;
        };
        void (^commitN)(id<MTL4CommandQueue>, id<MTL4CommandBuffer> __strong *, int, Span *, dispatch_group_t) =
            ^(id<MTL4CommandQueue> q, id<MTL4CommandBuffer> __strong *cbs, int n, Span *sp, dispatch_group_t g) {
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            dispatch_group_enter(g);
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
                if (f.error) NSLog(@"GPU error: %@", f.error);
                sp->start = f.GPUStartTime; sp->end = f.GPUEndTime; dispatch_group_leave(g);
            }];
            [q commit:cbs count:n options:o];
        };
        void (^commit)(id<MTL4CommandQueue>, id<MTL4CommandBuffer>, Span *, dispatch_group_t) =
            ^(id<MTL4CommandQueue> q, id<MTL4CommandBuffer> cb, Span *sp, dispatch_group_t g) {
            id<MTL4CommandBuffer> arr[1] = { cb };
            commitN(q, arr, 1, sp, g);
        };
        void (^reset)(void) = ^{ for (int i = 0; i < nal; i++) [al[i] reset]; nal = 0; };

        printf("kickbench: reps=%d, producer %u groups x 64 x %u iters, consumer %u groups x %u iters, chain n=%d of %u groups\n",
               REPS, bigGroups, bigIters, smallGroups, smallIters, N, smallGroups);
        // ---------------- pair cases ----------------
        const char *pnames[] = { "1q none", "1q qbarrier", "1q qbar+timeline", "1q fence", "1q qbar+wait reached",
                                 "2q wait (a)", "2q wait, B committed first", "2q wait reached (b)", "cpu wait+commit (d)",
                                 "cpu spin+commit (d)", "1q qbar on B (baseline for b/e)", "2q wait, signal done on GPU early (e)",
                                 "producer alone", "consumer alone" };
        int np = sizeof(pnames) / sizeof(pnames[0]);
        for (int round = 0; round < 2; round++) {
            if (round == 1) printf("\n%-34s %9s %9s %9s %9s   (gap = consumer start - producer end, us; last two rows: duration)\n", "pair case", "median", "p10", "p90", "max");
            for (int c = 0; c < np; c++) {
                if (only >= 0 && c != only) continue;
                double gaps[256];
                for (int r = 0; r < REPS; r++) @autoreleasepool {
                    reset();
                    Span sp[2] = { 0 };
                    dispatch_group_t g = dispatch_group_create();
                    uint64_t v = ++evv;
                    switch (c) {
                    case 0: commit(qa, mk(YES, 0), &sp[0], g); commit(qa, mk(NO, 0), &sp[1], g); break;
                    case 1: commit(qa, mk(YES, 0), &sp[0], g); commit(qa, mk(NO, 1), &sp[1], g); break;
                    case 2:
                        commit(qa, mk(YES, 0), &sp[0], g); [qa signalEvent:tlA value:++tla];
                        commit(qa, mk(NO, 1), &sp[1], g); [qa signalEvent:tlA value:++tla]; break;
                    case 3: commit(qa, mk(YES, 2), &sp[0], g); commit(qa, mk(NO, 4), &sp[1], g); break;
                    case 4:
                        ev.signaledValue = v;
                        commit(qa, mk(YES, 0), &sp[0], g); [qa waitForEvent:ev value:v]; commit(qa, mk(NO, 1), &sp[1], g); break;
                    case 5:
                        commit(qa, mk(YES, 0), &sp[0], g); [qa signalEvent:ev value:v];
                        [qb waitForEvent:ev value:v]; commit(qb, mk(NO, 0), &sp[1], g); break;
                    case 6: {
                        id<MTL4CommandBuffer> p = mk(YES, 0), cc = mk(NO, 0);
                        [qb waitForEvent:ev value:v]; commit(qb, cc, &sp[1], g); usleep(100);
                        commit(qa, p, &sp[0], g); [qa signalEvent:ev value:v]; break;
                    }
                    case 7:
                        ev.signaledValue = v;
                        commit(qb, mk(YES, 0), &sp[0], g); [qb waitForEvent:ev value:v]; commit(qb, mk(NO, 1), &sp[1], g); break;
                    case 8: {
                        id<MTL4CommandBuffer> cc = mk(NO, 0);
                        commit(qa, mk(YES, 0), &sp[0], g); [qa signalEvent:ev value:v];
                        [ev waitUntilSignaledValue:v timeoutMS:5000]; commit(qb, cc, &sp[1], g); break;
                    }
                    case 9: {
                        id<MTL4CommandBuffer> cc = mk(NO, 0);
                        commit(qa, mk(YES, 0), &sp[0], g); [qa signalEvent:ev value:v];
                        while (ev.signaledValue < v) {}
                        commit(qb, cc, &sp[1], g); break;
                    }
                    case 10: {
                        // the same-queue baseline for (b): B's producer, then a queue-barrier consumer, no event
                        commit(qb, mk(YES, 0), &sp[0], g); commit(qb, mk(NO, 1), &sp[1], g); break;
                    }
                    case 11: {
                        // B is busy with its own producer while A's small producer signals; B's wait comes after
                        Span dummy; id<MTL4CommandBuffer> s = mk(NO, 0);
                        commit(qb, mk(YES, 0), &sp[0], g); commit(qa, s, &dummy, g); [qa signalEvent:ev value:v];
                        [qb waitForEvent:ev value:v]; commit(qb, mk(NO, 1), &sp[1], g); break;
                    }
                    case 12: commit(qa, mk(YES, 0), &sp[0], g); sp[1] = sp[0]; break;
                    case 13: commit(qa, mk(NO, 0), &sp[0], g); sp[1] = sp[0]; break;
                    }
                    dispatch_group_wait(g, DISPATCH_TIME_FOREVER);
                    gaps[r] = c >= 12 ? (sp[0].end - sp[0].start) * 1e6 : (sp[1].start - sp[0].end) * 1e6;
                }
                qsort(gaps, REPS, sizeof(double), cmpd);
                if (round == 1)
                    printf("%-34s %9.2f %9.2f %9.2f %9.2f\n", pnames[c], gaps[REPS / 2], gaps[REPS / 10], gaps[REPS * 9 / 10], gaps[REPS - 1]);
            }
        }
        if (only >= 0) return 0;
        // ---------------- chains ----------------
        const char *cnames[] = { "chain: one small CB alone", "chain: 1q n commits, qbarrier", "chain: 1q n commits, qbar+timeline",
                                 "chain: 1q n commits, qbar+reached wait", "chain: 1q n commits, no barrier", "chain: 1q one commit of n CBs, qbarrier",
                                 "chain: 1q one CB of n encoders, qbarrier", "chain: 1q n commits, fence", "chain: 2q ping-pong signal/wait",
                                 "chain: 2q ping-pong + timeline", "chain: one CB, + CB-level timestamp per link",
                                 "chain: one CB, + CB-level ts + resolve (M4DX)", "chain: one CB, + encoder ts (relaxed) per link",
                                 "chain: one CB, + encoder ts + resolve at end", "chain: one CB, + CB-level ts, one resolve at end",
                                 "chain: one CB, + CB-level ts + resolve, no fence" };
        int nc = sizeof(cnames) / sizeof(cnames[0]);
        double alone = 0;
        for (int round = 0; round < 2; round++) {
            if (round == 1) printf("\n%-42s %9s %9s %9s   (wall us; vs one-CB = (wall - wall of 'one CB of n encoders')/(n-1); gap = mean start(i+1)-end(i))\n", "chain case", "wall med", "p10", "p90");
            for (int c = 0; c < nc; c++) {
                double walls[256], links[256];
                for (int r = 0; r < REPS; r++) @autoreleasepool {
                    reset();
                    Span sp[40] = { 0 }; int ns = 0;
                    dispatch_group_t g = dispatch_group_create();
                    // Everything is held back behind a CPU-signalled gate so all commits are queued before work starts.
                    uint64_t gate = ++evv;
                    [qa waitForEvent:ev value:gate]; [qb waitForEvent:ev value:gate];
                    if (c == 0) {
                        commit(qa, mk(NO, 0), &sp[ns++], g);
                    } else if (c == 5) {
                        id<MTL4CommandBuffer> cbs[40];
                        for (int i = 0; i < N; i++) cbs[i] = mk(NO, i ? 1 : 0);
                        commitN(qa, cbs, N, &sp[ns++], g);
                    } else if (c >= 10) {
                        // one CB of n encoders (queue barrier on each), with timestamps between them
                        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                        [cb beginCommandBufferWithAllocator:al[nal++]];
                        for (int i = 0; i < N; i++) {
                            if (c <= 11 || c >= 14) {
                                enc(cb, NO, i ? 1 : 0);
                                if (i == N - 1) break;
                                [cb writeTimestampIntoHeap:heap atIndex:i];
                                if (c == 15)
                                    [cb resolveCounterHeap:heap withRange:NSMakeRange(i, 1)
                                                intoBuffer:(MTL4BufferRange){ tsOut.gpuAddress + 8 * i, 8 } waitFence:nil updateFence:nil];
                                if (c == 11) {
                                    // what timestamps.rs does: a barrier encoder that updates a fence, then the resolve waits on it
                                    id<MTL4ComputeCommandEncoder> b = [cb computeCommandEncoder];
                                    [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                                    [b updateFence:tsFence afterEncoderStages:MTLStageDispatch];
                                    [b endEncoding];
                                    [cb resolveCounterHeap:heap withRange:NSMakeRange(i, 1)
                                                intoBuffer:(MTL4BufferRange){ tsOut.gpuAddress + 8 * i, 8 } waitFence:tsFence updateFence:nil];
                                }
                            } else {
                                id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
                                if (i) [ce barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                                [ce setComputePipelineState:cps];
                                [ce setArgumentTable:atSmall];
                                [ce dispatchThreadgroups:MTLSizeMake(smallGroups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                                [ce writeTimestampWithGranularity:MTL4TimestampGranularityRelaxed intoHeap:heap atIndex:i];
                                if (c == 13 && i == N - 1) [ce updateFence:tsFence afterEncoderStages:MTLStageDispatch];
                                [ce endEncoding];
                            }
                        }
                        if (c == 14) {
                            id<MTL4ComputeCommandEncoder> b = [cb computeCommandEncoder];
                            [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                            [b updateFence:tsFence afterEncoderStages:MTLStageDispatch];
                            [b endEncoding];
                            [cb resolveCounterHeap:heap withRange:NSMakeRange(0, N - 1) intoBuffer:(MTL4BufferRange){ tsOut.gpuAddress, 8 * (uint64_t)(N - 1) }
                                         waitFence:tsFence updateFence:nil];
                        }
                        if (c == 13) [cb resolveCounterHeap:heap withRange:NSMakeRange(0, N) intoBuffer:(MTL4BufferRange){ tsOut.gpuAddress, 8 * (uint64_t)N }
                                                  waitFence:tsFence updateFence:nil];
                        [cb endCommandBuffer];
                        commit(qa, cb, &sp[ns++], g);
                    } else if (c == 6) {
                        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                        [cb beginCommandBufferWithAllocator:al[nal++]];
                        for (int i = 0; i < N; i++) enc(cb, NO, i ? 1 : 0);
                        [cb endCommandBuffer];
                        commit(qa, cb, &sp[ns++], g);
                    } else if (c == 8 || c == 9) {
                        for (int i = 0; i < N; i++) {
                            id<MTL4CommandQueue> q = (i & 1) ? qb : qa;
                            if (i) [q waitForEvent:ev value:evv];
                            commit(q, mk(NO, 0), &sp[ns++], g);
                            if (c == 9) { if (i & 1) [qb signalEvent:tlB value:++tlb]; else [qa signalEvent:tlA value:++tla]; }
                            if (i < N - 1) [q signalEvent:ev value:++evv];
                        }
                    } else {
                        for (int i = 0; i < N; i++) {
                            int fl = c == 4 ? 0 : c == 7 ? ((i ? 4 : 0) | 2) : (i ? 1 : 0);
                            uint64_t rv = 0;
                            if (c == 3 && i) { rv = ++ev2v; ev2.signaledValue = rv; [qa waitForEvent:ev2 value:rv]; }
                            commit(qa, mk(NO, fl), &sp[ns++], g);
                            if (c == 2) [qa signalEvent:tlA value:++tla];
                        }
                    }
                    usleep(2000);
                    ev.signaledValue = gate; // open the gate (the ping-pong's later values are > gate)
                    dispatch_group_wait(g, DISPATCH_TIME_FOREVER);
                    double s = 1e30, en = 0;
                    for (int i = 0; i < ns; i++) { if (sp[i].start < s) s = sp[i].start; if (sp[i].end > en) en = sp[i].end; }
                    walls[r] = (en - s) * 1e6;
                    double lsum = 0;
                    for (int i = 1; i < ns; i++) lsum += sp[i].start - sp[i - 1].end;
                    links[r] = ns > 1 ? lsum / (ns - 1) * 1e6 : 0;
                }
                qsort(walls, REPS, sizeof(double), cmpd);
                qsort(links, REPS, sizeof(double), cmpd);
                double w = walls[REPS / 2];
                if (c == 6) alone = w;
                if (round == 1) {
                    printf("%-42s %9.2f %9.2f %9.2f", cnames[c], w, walls[REPS / 10], walls[REPS * 9 / 10]);
                    if (c && alone > 0) printf("   vs one-CB %+7.2f us/link", (w - alone) / (N - 1));
                    if (c && (c < 5 || c > 6) && c < 10) printf("   gap %7.2f us/link", links[REPS / 2]);
                    printf("\n");
                }
            }
        }
    }
    return 0;
}
