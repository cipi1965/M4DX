// SPDX-License-Identifier: LGPL-3.0-or-later
// waitrepro: native Metal shape of tests/fenceevents (no Wine, no M4DX), to tell whether Metal itself lets a
// queue's event wait pass before the event is signalled when another process loads the GPU
// (research/gpu_wait_contention.md; run it next to bench/gpuload).
// Each round r, for every fence f on queue f % QUEUES:
//   mtl4     [MTL4CommandQueue waitForEvent:gate value:r], <cbs> committed command buffers, signalEvent:f value:r
//            (M4DX's ID3D12CommandQueue::Wait / ExecuteCommandLists / Signal)
//   classic  one MTLCommandBuffer: encodeWaitForEvent:gate value:r, <cbs> compute encoders, encodeSignalEvent:f
// Each committed compute dispatch writes r to the fence's slot of a shared buffer (after <iters> ALU loop
// iterations). Then the CPU sleeps <delay> ms, checks that no fence has reached r ("early": the wait was
// skipped), sets gate = r, waits (10 s timeout) for every fence to reach r and checks that every slot holds r
// ("stale": the signal ran before the work it follows). Commit feedback / command buffer errors and statuses
// are counted.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/waitrepro.m -o waitrepro
// Usage: waitrepro [mtl4|classic (default mtl4)] [rounds (200)] [cbs per wait (0)] [delay ms (2)] [iters (0)]
//        env FENCES (16), QUEUES (3), PREWORK=1: also commit a command buffer before each wait.
// Holder modes (run a checker next to them): block|blockc <ms> (a queue waiting on an unsignalled event; HOLD_MS,
// AFTER=n), flood <queues> <ms>, storm <s> <queues> (commit/signal/wait rate), resid <GB> <s> (residency set size),
// rt <s> <tc|fifo|qui|bg> (thread scheduling of the committing thread). None of them sets off the system-wide skip.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <mach/mach.h>
#include <mach/thread_policy.h>
#include <pthread.h>
#include <pthread/qos.h>

static double now_s(void)
{
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1e9;
}

static const char *SRC =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct Args { device atomic_uint *slots; uint slot; uint value; uint iters; };\n"
    "kernel void mark(constant Args &a [[buffer(0)]], uint id [[thread_position_in_grid]]) {\n"
    "  float x = float(id), y = 1.0f;\n"
    "  for (uint i = 0; i < a.iters; i++) { x = fma(x, 0.999f, y); y = fma(y, 1.0001f, -x * 1e-4f); }\n"
    "  if (id == 0) atomic_store_explicit(&a.slots[a.slot], x == 12345.678f ? 0u : a.value, memory_order_relaxed);\n"
    "}\n";

struct Args {
    uint64_t slots;
    uint32_t slot, value, iters, pad;
};

static atomic_uint fb_errors, fb_count;

int main(int argc, char **argv)
{
    @autoreleasepool {
        const char *mode = argc > 1 ? argv[1] : "mtl4";
        int rounds = argc > 2 ? atoi(argv[2]) : 200;
        int cbs = argc > 3 ? atoi(argv[3]) : 0;
        double delay_ms = argc > 4 ? atof(argv[4]) : 2;
        uint32_t iters = argc > 5 ? (uint32_t)atoi(argv[5]) : 0;
        int FENCES = getenv("FENCES") ? atoi(getenv("FENCES")) : 16;
        int QUEUES = getenv("QUEUES") ? atoi(getenv("QUEUES")) : 3;
        int prework = getenv("PREWORK") && atoi(getenv("PREWORK"));
        BOOL mtl4 = strcmp(mode, "classic") != 0;

        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *err = nil;
        if (!strcmp(mode, "rt")) {
            // waitrepro rt <seconds> <policy>: a thread commits an empty MTL4 command buffer + signalEvent every 8 ms;
            // policy: tc (Mach time-constraint, a real-time thread), qui (QoS user-interactive), bg (QoS background),
            // fifo (SCHED_FIFO priority 47), none.
            double secs = argc > 2 ? atof(argv[2]) : 15;
            const char *pol = argc > 3 ? argv[3] : "tc";
            __block int ok = -1;
            dispatch_semaphore_t done = dispatch_semaphore_create(0);
            NSThread *t = [[NSThread alloc] initWithBlock:^{
                if (!strcmp(pol, "tc")) {
                    mach_timebase_info_data_t tb;
                    mach_timebase_info(&tb);
                    double ms = 1e6 * tb.denom / tb.numer; // abs units per ms
                    thread_time_constraint_policy_data_t p = { (uint32_t)(8 * ms), (uint32_t)(2 * ms), (uint32_t)(8 * ms), 1 };
                    ok = thread_policy_set(mach_thread_self(), THREAD_TIME_CONSTRAINT_POLICY, (thread_policy_t)&p, THREAD_TIME_CONSTRAINT_POLICY_COUNT);
                } else if (!strcmp(pol, "qui")) {
                    ok = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
                } else if (!strcmp(pol, "bg")) {
                    ok = pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0);
                } else if (!strcmp(pol, "fifo")) {
                    struct sched_param sp = { .sched_priority = 47 };
                    ok = pthread_setschedparam(pthread_self(), SCHED_FIFO, &sp);
                }
                id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
                id<MTL4CommandAllocator> al = [dev newCommandAllocator];
                id<MTLSharedEvent> e = [dev newSharedEvent];
                uint64_t v = 0;
                double t0 = now_s();
                while (now_s() - t0 < secs) {
                    @autoreleasepool {
                        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                        [cb beginCommandBufferWithAllocator:al];
                        [cb endCommandBuffer];
                        [q commit:&cb count:1];
                        [q signalEvent:e value:++v];
                        [e waitUntilSignaledValue:v timeoutMS:5000];
                        [al reset];
                        usleep(8000);
                    }
                }
                dispatch_semaphore_signal(done);
            }];
            [t start];
            dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
            printf("rt: policy %s set -> %d\n", pol, ok);
            return 0;
        }
        if (!strcmp(mode, "resid")) {
            // waitrepro resid <GB> <seconds> [MB per buffer]: <GB> of private buffers in one residency set on an MTL4
            // queue (M4DX keeps every allocation in one device-wide set), an empty commit every 10 ms, held <seconds>.
            double gb = argc > 2 ? atof(argv[2]) : 8;
            double secs = argc > 3 ? atof(argv[3]) : 20;
            double mb = argc > 4 ? atof(argv[4]) : 256;
            MTLResidencySetDescriptor *rsd = [MTLResidencySetDescriptor new];
            id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rsd error:&err];
            id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
            [q addResidencySet:rs];
            NSMutableArray *bufs = [NSMutableArray array];
            int n = (int)(gb * 1024 / mb);
            for (int i = 0; i < n; i++) {
                id<MTLBuffer> b = [dev newBufferWithLength:(NSUInteger)(mb * 1048576) options:MTLResourceStorageModePrivate];
                if (!b) { printf("resid: allocation %d failed\n", i); break; }
                [bufs addObject:b];
                [rs addAllocation:b];
            }
            [rs commit];
            [rs requestResidency];
            printf("resid: %lu buffers, %.1f GB resident set, device allocated %.1f GB\n", (unsigned long)bufs.count, rs.allocatedSize / 1073741824.0,
                   dev.currentAllocatedSize / 1073741824.0);
            fflush(stdout);
            id<MTL4CommandAllocator> al = [dev newCommandAllocator];
            id<MTLSharedEvent> e = [dev newSharedEvent];
            uint64_t v = 0;
            double t0 = now_s();
            while (now_s() - t0 < secs) {
                @autoreleasepool {
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:al];
                    [cb endCommandBuffer];
                    [q commit:&cb count:1];
                    [q signalEvent:e value:++v];
                    [e waitUntilSignaledValue:v timeoutMS:5000];
                    [al reset];
                    usleep(10000);
                }
            }
            printf("resid: done\n");
            return 0;
        }
        if (!strcmp(mode, "storm")) {
            // waitrepro storm <seconds> <queues> [cbs per step] [waits per step]: each step, on each queue, commits <cbs>
            // empty command buffers, signals that queue's timeline event and waits (already reached) for another
            // queue's last value, as fast as the CPU goes (M4DX's commit + timeline signal + cross-queue Wait shape at
            // HZD's rates). Run a checker next to it.
            double secs = argc > 2 ? atof(argv[2]) : 20;
            int nq = argc > 3 ? atoi(argv[3]) : 3;
            int ncb = argc > 4 ? atoi(argv[4]) : 1;
            int nw = argc > 5 ? atoi(argv[5]) : 1;
            NSMutableArray *qs = [NSMutableArray array], *evs = [NSMutableArray array], *als = [NSMutableArray array];
            for (int i = 0; i < nq; i++) {
                [qs addObject:[dev newMTL4CommandQueue]];
                [evs addObject:[dev newSharedEvent]];
                [als addObject:[dev newCommandAllocator]];
            }
            uint64_t *val = calloc(nq, sizeof *val), steps = 0, commits = 0, signals = 0, waits = 0;
            double t0 = now_s();
            while (now_s() - t0 < secs) {
                @autoreleasepool {
                    for (int i = 0; i < nq; i++) {
                        id<MTL4CommandQueue> q = qs[i];
                        for (int c = 0; c < ncb; c++) {
                            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                            [cb beginCommandBufferWithAllocator:als[i]];
                            [cb endCommandBuffer];
                            [q commit:&cb count:1];
                            commits++;
                        }
                        val[i]++;
                        [q signalEvent:evs[i] value:val[i]];
                        signals++;
                        for (int w = 0; w < nw; w++) {
                            int j = (i + 1 + w) % nq;
                            id<MTLSharedEvent> e = evs[j];
                            uint64_t v = e.signaledValue;
                            [q waitForEvent:e value:v];
                            waits++;
                        }
                    }
                    steps++;
                    // keep at most ~64 steps in flight so the allocators can be reset
                    if ((steps & 63) == 0) {
                        for (int i = 0; i < nq; i++) [(id<MTLSharedEvent>)evs[i] waitUntilSignaledValue:val[i] timeoutMS:5000];
                        for (int i = 0; i < nq; i++) [(id<MTL4CommandAllocator>)als[i] reset];
                    }
                }
            }
            double dt = now_s() - t0;
            printf("storm: %.1f s, %d queues: %.0f commits/s, %.0f signals/s, %.0f waits/s\n", dt, nq, commits / dt, signals / dt, waits / dt);
            return 0;
        }
        if (!strcmp(mode, "flood")) {
            // waitrepro flood <queues> <ms> [waits per queue]: <queues> MTL4 queues each wait for <waits> unsignalled
            // events (a command buffer behind each wait), held <ms> ms, then all released. Run a checker next to it.
            int nq = argc > 2 ? atoi(argv[2]) : 64;
            double ms = argc > 3 ? atof(argv[3]) : 3000;
            int nw = argc > 4 ? atoi(argv[4]) : 1;
            id<MTLSharedEvent> e = [dev newSharedEvent], done = [dev newSharedEvent];
            NSMutableArray *keep = [NSMutableArray array];
            for (int i = 0; i < nq; i++) {
                id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
                if (!q) { printf("flood: queue %d failed\n", i); break; }
                [keep addObject:q];
                for (int w = 0; w < nw; w++) {
                    [q waitForEvent:e value:(uint64_t)(i * nw + w + 1)];
                    id<MTL4CommandAllocator> al = [dev newCommandAllocator];
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:al];
                    [cb endCommandBuffer];
                    [q commit:&cb count:1];
                    [keep addObject:al];
                }
                [q signalEvent:done value:(uint64_t)i + 1];
            }
            double t0 = now_s();
            usleep((useconds_t)(ms * 1000));
            printf("flood: %d queues x %d waits, after %.0f ms done=%llu (queues past their waits)\n", nq, nw, (now_s() - t0) * 1e3,
                   (unsigned long long)done.signaledValue);
            e.signaledValue = (uint64_t)nq * nw + 1;
            usleep(200000);
            return 0;
        }
        if (!strcmp(mode, "block") || !strcmp(mode, "blockc")) {
            // waitrepro block|blockc <ms>: a queue (MTL4 / classic) waits for an event nobody signals for <ms> ms,
            // with a command buffer committed behind the wait; then the CPU signals it. Run next to a checker.
            double ms = argc > 2 ? atof(argv[2]) : 5000;
            id<MTLSharedEvent> e = [dev newSharedEvent], done = [dev newSharedEvent];
            double t0 = now_s();
            id<MTL4CommandQueue> q4b = nil;
            if (!strcmp(mode, "block")) {
                id<MTL4CommandQueue> q = q4b = [dev newMTL4CommandQueue];
                [q waitForEvent:e value:1];
                id<MTL4CommandAllocator> al = [dev newCommandAllocator];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al];
                [cb endCommandBuffer];
                [q commit:&cb count:1];
                [q signalEvent:done value:1];
            } else {
                id<MTLCommandQueue> q = [dev newCommandQueue];
                id<MTLCommandBuffer> cb = [q commandBuffer];
                [cb encodeWaitForEvent:e value:1];
                [cb encodeSignalEvent:done value:1];
                [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
                    printf("block blockc: command buffer completed at %.1f ms, status %ld, error %ld %s\n", (now_s() - t0) * 1e3, (long)c.status,
                           (long)c.error.code, c.error ? c.error.localizedDescription.UTF8String : "");
                    fflush(stdout);
                }];
                [cb commit];
            }
            BOOL early = [done waitUntilSignaledValue:1 timeoutMS:(uint64_t)ms];
            printf("block %s: blocked queue %s after %.1f ms\n", mode, early ? "RAN EARLY (wait skipped)" : "still waiting", (now_s() - t0) * 1e3);
            fflush(stdout);
            // HOLD_MS: keep the process (and the queue, its event unsignalled) alive this long before signalling.
            if (getenv("HOLD_MS")) usleep((useconds_t)(atof(getenv("HOLD_MS")) * 1000));
            // AFTER=n: then n rounds of a short gated wait (wait g=k, signal f=k, CPU checks f, sets g) on the queue
            // whose wait timed out and on a fresh queue: are later waits honoured?
            if (q4b && getenv("AFTER")) {
                int n = atoi(getenv("AFTER"));
                id<MTL4CommandQueue> q2 = [dev newMTL4CommandQueue];
                id<MTLSharedEvent> g = [dev newSharedEvent], f1 = [dev newSharedEvent], f2 = [dev newSharedEvent];
                int bad1 = 0, bad2 = 0;
                for (int k = 1; k <= n; k++) {
                    [q4b waitForEvent:g value:k];
                    [q4b signalEvent:f1 value:k];
                    [q2 waitForEvent:g value:k];
                    [q2 signalEvent:f2 value:k];
                    usleep(2000);
                    bad1 += f1.signaledValue >= (uint64_t)k;
                    bad2 += f2.signaledValue >= (uint64_t)k;
                    g.signaledValue = k;
                    [f1 waitUntilSignaledValue:k timeoutMS:5000];
                    [f2 waitUntilSignaledValue:k timeoutMS:5000];
                }
                printf("block: after the timeout, %d rounds: early on the timed-out queue %d, on a fresh queue %d\n", n, bad1, bad2);
            }
            e.signaledValue = 1;
            BOOL fin = [done waitUntilSignaledValue:1 timeoutMS:10000];
            printf("block %s: released, done %d after %.1f ms total\n", mode, fin, (now_s() - t0) * 1e3);
            usleep(200000);
            return early ? 1 : 0;
        }
        id<MTLLibrary> lib = [dev newLibraryWithSource:@(SRC) options:nil error:&err];
        id<MTLComputePipelineState> ps = lib ? [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"mark"] error:&err] : nil;
        if (!ps) { fprintf(stderr, "waitrepro: %s\n", err.localizedDescription.UTF8String); return 1; }
        id<MTLBuffer> slots = [dev newBufferWithLength:4 * 64 options:MTLResourceStorageModeShared];
        memset(slots.contents, 0, 4 * 64);
        volatile uint32_t *sv = (volatile uint32_t *)slots.contents;
        // Per-dispatch argument records (MTL4: read through the argument table's address; classic: setBytes).
        id<MTLBuffer> argbuf = [dev newBufferWithLength:sizeof(struct Args) * 64 * 64 options:MTLResourceStorageModeShared];
        id<MTLSharedEvent> gate = [dev newSharedEvent];
        NSMutableArray<id<MTLSharedEvent>> *fences = [NSMutableArray array];
        for (int f = 0; f < FENCES; f++) [fences addObject:[dev newSharedEvent]];

        // MTL4 objects
        NSMutableArray *q4 = [NSMutableArray array], *qc = [NSMutableArray array];
        id<MTLResidencySet> rs = nil;
        id<MTL4ArgumentTable> table = nil;
        NSMutableArray *allocs = [NSMutableArray array];
        if (mtl4) {
            MTLResidencySetDescriptor *rsd = [MTLResidencySetDescriptor new];
            rs = [dev newResidencySetWithDescriptor:rsd error:&err];
            [rs addAllocation:slots];
            [rs addAllocation:argbuf];
            [rs commit];
            for (int i = 0; i < QUEUES; i++) {
                id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
                [q addResidencySet:rs];
                [q4 addObject:q];
            }
            MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
            atd.maxBufferBindCount = 1;
            table = [dev newArgumentTableWithDescriptor:atd error:&err];
            if (!table) { fprintf(stderr, "waitrepro: argument table: %s\n", err.localizedDescription.UTF8String); return 1; }
        } else {
            for (int i = 0; i < QUEUES; i++) [qc addObject:[dev newCommandQueue]];
        }
        MTL4CommitOptions *opts = nil;
        if (mtl4) {
            opts = [MTL4CommitOptions new];
            [opts addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
                atomic_fetch_add(&fb_count, 1);
                if (fb.error && atomic_fetch_add(&fb_errors, 1) < 10)
                    fprintf(stderr, "waitrepro: commit feedback error %ld: %s\n", (long)fb.error.code, fb.error.localizedDescription.UTF8String);
            }];
        }
        __block atomic_uint cb_errors = 0;
        int early = 0, stale = 0, timeouts = 0, early_rounds = 0;
        __block uint32_t argi = 0;
        double lat_sum = 0;
        int lat_n = 0;
        // A compute dispatch writing `value` to `slot`.
        void (^encode4)(id<MTL4CommandBuffer>, int, uint32_t) = ^(id<MTL4CommandBuffer> cb, int slot, uint32_t value) {
            struct Args *a = (struct Args *)argbuf.contents + (argi++ % 4096);
            *a = (struct Args){ slots.gpuAddress, (uint32_t)slot, value, iters, 0 };
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            [e setComputePipelineState:ps];
            [table setAddress:argbuf.gpuAddress + ((uint8_t *)a - (uint8_t *)argbuf.contents) atIndex:0];
            [e setArgumentTable:table];
            [e dispatchThreads:MTLSizeMake(iters ? 65536 : 1, 1, 1) threadsPerThreadgroup:MTLSizeMake(iters ? 256 : 1, 1, 1)];
            [e endEncoding];
        };
        void (^encodec)(id<MTLCommandBuffer>, int, uint32_t) = ^(id<MTLCommandBuffer> cb, int slot, uint32_t value) {
            struct Args a = { slots.gpuAddress, (uint32_t)slot, value, iters, 0 };
            id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
            [e setComputePipelineState:ps];
            [e useResource:slots usage:MTLResourceUsageWrite];
            [e setBytes:&a length:sizeof a atIndex:0];
            [e dispatchThreads:MTLSizeMake(iters ? 65536 : 1, 1, 1) threadsPerThreadgroup:MTLSizeMake(iters ? 256 : 1, 1, 1)];
            [e endEncoding];
        };
        id<MTL4CommandBuffer> (^begin4)(void) = ^id<MTL4CommandBuffer>(void) {
            id<MTL4CommandAllocator> al = [dev newCommandAllocator];
            [allocs addObject:al]; // keep alive for the run (small)
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:al];
            return cb;
        };

        double t_start = now_s();
        for (int r = 1; r <= rounds; r++) {
            @autoreleasepool {
                for (int f = 0; f < FENCES; f++) {
                    if (mtl4) {
                        id<MTL4CommandQueue> q = q4[f % QUEUES];
                        if (prework) {
                            id<MTL4CommandBuffer> cb = begin4();
                            encode4(cb, 32 + f, (uint32_t)r);
                            [cb endCommandBuffer];
                            [q commit:&cb count:1 options:opts];
                        }
                        [q waitForEvent:gate value:r];
                        for (int c = 0; c < cbs; c++) {
                            id<MTL4CommandBuffer> cb = begin4();
                            encode4(cb, f, (uint32_t)r);
                            [cb endCommandBuffer];
                            [q commit:&cb count:1 options:opts];
                        }
                        [q signalEvent:fences[f] value:r];
                    } else {
                        id<MTLCommandQueue> q = qc[f % QUEUES];
                        if (prework) {
                            id<MTLCommandBuffer> cb = [q commandBuffer];
                            encodec(cb, 32 + f, (uint32_t)r);
                            [cb commit];
                        }
                        id<MTLCommandBuffer> cb = [q commandBuffer];
                        [cb encodeWaitForEvent:gate value:r];
                        for (int c = 0; c < cbs; c++) encodec(cb, f, (uint32_t)r);
                        [cb encodeSignalEvent:fences[f] value:r];
                        [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
                            if (c.error && atomic_fetch_add(&cb_errors, 1) < 10)
                                fprintf(stderr, "waitrepro: CB status %ld error %ld: %s\n", (long)c.status, (long)c.error.code, c.error.localizedDescription.UTF8String);
                        }];
                        [cb commit];
                    }
                }
                if (delay_ms > 0) usleep((useconds_t)(delay_ms * 1000));
                int e = 0;
                for (int f = 0; f < FENCES; f++)
                    if (fences[f].signaledValue >= (uint64_t)r) {
                        if (early++ < 10) printf("EARLY: round %d fence %d reached %llu before the gate\n", r, f, (unsigned long long)fences[f].signaledValue);
                        e = 1;
                    }
                early_rounds += e;
                double tg = now_s();
                gate.signaledValue = r;
                for (int f = 0; f < FENCES; f++) {
                    if (![fences[f] waitUntilSignaledValue:r timeoutMS:10000]) {
                        if (timeouts++ < 10) printf("TIMEOUT: round %d fence %d at %llu\n", r, f, (unsigned long long)fences[f].signaledValue);
                        continue;
                    }
                    if (cbs > 0 && sv[f] != (uint32_t)r) {
                        if (stale++ < 10) printf("STALE: round %d fence %d slot %u\n", r, f, sv[f]);
                    }
                }
                lat_sum += now_s() - tg;
                lat_n++;
            }
        }
        // Let the feedback handlers run.
        for (id<MTL4CommandQueue> q in q4) {
            id<MTLSharedEvent> e = [dev newSharedEvent];
            [q signalEvent:e value:1];
            [e waitUntilSignaledValue:1 timeoutMS:10000];
        }
        for (id<MTLCommandQueue> q in qc) {
            id<MTLCommandBuffer> cb = [q commandBuffer];
            [cb commit];
            [cb waitUntilCompleted];
        }
        usleep(100000);
        printf("waitrepro %s: %d rounds x %d fences, %d queues, %d CBs/wait, prework %d, delay %.1f ms, iters %u, %.1f s: "
               "early %d (in %d rounds), stale %d, timeouts %d, commit feedback %u (errors %u), CB errors %u, gate->all %.2f ms mean\n",
               mtl4 ? "mtl4" : "classic", rounds, FENCES, QUEUES, cbs, prework, delay_ms, iters, now_s() - t_start, early, early_rounds, stale,
               timeouts, atomic_load(&fb_count), atomic_load(&fb_errors), atomic_load(&cb_errors), lat_n ? lat_sum / lat_n * 1e3 : 0);
        int bad = early + stale + timeouts + (int)atomic_load(&fb_errors) + (int)atomic_load(&cb_errors);
        printf("%s\n", bad ? "FAIL" : "PASS");
        return bad ? 1 : 0;
    }
}
