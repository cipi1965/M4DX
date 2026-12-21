// SPDX-License-Identifier: LGPL-3.0-or-later
// commitlimit: vkd3d's test_fence_ping_pong_deadlock_stress in native Metal 4 (no Wine, no M4DX): does a deep backlog
// of commits on two queues that wait for each other get stuck, and does it depend on how many commits are in flight?
// Queue A, per iteration k: commit work, wait(F, 2k+1), [empty commit], signal(F, 2k+2), signal(ALT, 2k+2).
// Queue B, per iteration k: wait(F, 2k), [empty commit], signal(ALT, 2k+1), signal(F, 2k+1). As in the test, all of
// A's batch is submitted before B's. The empty commits are what M4DX_GPU_EVENT adds (a queue signalEvent doesn't wait
// for a waitForEvent that no commit follows).
// Each case runs in child processes, killed after 8 s; the whole run stops after 50 s.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/commitlimit.m -o commitlimit
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdatomic.h>
#include <signal.h>
#include <spawn.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void work(device float *s [[buffer(0)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid);
    for (uint i = 0; i < 2000; i++) x = fma(x, 1.0001f, 0.5f);
    if (x == -1.0f) s[0] = x;
}
)MSL";
static double now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1e9; }

static int child(int who, int iters, int empties, int batch) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e];
        id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"work"] error:&e];
        id<MTL4CommandQueue> qa = [dev newMTL4CommandQueue], qb = [dev newMTL4CommandQueue];
        id<MTLBuffer> buf = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:buf]; [rs commit]; [qa addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 1;
        id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
        [at setAddress:buf.gpuAddress atIndex:0];
        id<MTLSharedEvent> f = [dev newSharedEvent], alt = [dev newSharedEvent];
        // Never reset: the command buffers of a whole run share them.
        id<MTL4CommandAllocator> aa = [dev newCommandAllocator], ab = [dev newCommandAllocator];
        if (!ps || !qa || !qb || !f || !alt || !aa || !ab) { printf("  p%d: setup failed\n", who); return 2; }
        static atomic_int subA, subB, errors;
        MTL4CommitOptions *(^opts)(void) = ^{
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { if (fb.error) atomic_fetch_add(&errors, 1); }];
            return o;
        };
        void (^empty)(id<MTL4CommandQueue>, id<MTL4CommandAllocator>) = ^(id<MTL4CommandQueue> q, id<MTL4CommandAllocator> al) {
            id<MTL4CommandBuffer> c = [dev newCommandBuffer]; [c beginCommandBufferWithAllocator:al]; [c endCommandBuffer];
            id<MTL4CommandBuffer> p[1] = { c }; [q commit:p count:1 options:opts()];
        };
        double t0 = now();
        [NSThread detachNewThreadWithBlock:^{
            for (int base = 0; base < iters; base += batch) {
                int end = MIN(base + batch, iters);
                for (int k = base; k < end; k++) @autoreleasepool {
                    id<MTL4CommandBuffer> c = [dev newCommandBuffer]; [c beginCommandBufferWithAllocator:aa];
                    id<MTL4ComputeCommandEncoder> en = [c computeCommandEncoder];
                    [en setComputePipelineState:ps]; [en setArgumentTable:at];
                    [en dispatchThreads:MTLSizeMake(4096, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    [en endEncoding]; [c endCommandBuffer];
                    id<MTL4CommandBuffer> p[1] = { c }; [qa commit:p count:1 options:opts()];
                    [qa waitForEvent:f value:2 * k + 1];
                    if (empties) empty(qa, aa);
                    [qa signalEvent:f value:2 * k + 2]; [qa signalEvent:alt value:2 * k + 2];
                    atomic_store(&subA, k + 1);
                }
                for (int k = base; k < end; k++) @autoreleasepool {
                    [qb waitForEvent:f value:2 * k];
                    if (empties) empty(qb, ab);
                    [qb signalEvent:alt value:2 * k + 1]; [qb signalEvent:f value:2 * k + 1];
                    atomic_store(&subB, k + 1);
                }
                if (batch < iters) while (alt.signaledValue < 2 * (uint64_t)end) usleep(100);
            }
        }];
        uint64_t goal = 2 * (uint64_t)iters, last = 0; double tl = now(); int stuck = 0; uint64_t at0 = 0;
        while (now() - t0 < 6.8) {
            uint64_t v = alt.signaledValue;
            if (v >= goal) break;
            // Only once everything is submitted (or submission itself stopped): 1 s without progress.
            if (v != last) { last = v; tl = now(); }
            if (!stuck && atomic_load(&subB) > 0 && now() - tl > 1.0) {
                stuck = 1; at0 = v;
                printf("  p%d: STUCK at %llu of %llu after %.1f s (F=%llu, submitted A %d, B %d)\n", who, v, goal, now() - t0, f.signaledValue, atomic_load(&subA), atomic_load(&subB));
                fflush(stdout);
            }
            usleep(500);
        }
        uint64_t v = alt.signaledValue;
        printf("  p%d: %s, ALT %llu of %llu, %.2f s, submitted A %d B %d, commit errors %d%s\n", who, v >= goal ? "done" : "NOT DONE", v, goal, now() - t0,
               atomic_load(&subA), atomic_load(&subB), atomic_load(&errors), stuck && v > at0 ? " (moved again after the stall)" : "");
        fflush(stdout);
        f.signaledValue = UINT64_MAX; // let whatever is left drain
        usleep(100000);
        _exit(stuck || v < goal);
    }
}

int main(int argc, char **argv) {
    if (argc == 6 && !strcmp(argv[1], "child")) return child(atoi(argv[2]), atoi(argv[3]), atoi(argv[4]), atoi(argv[5]));
    char model[128] = ""; size_t ml = sizeof(model); sysctlbyname("hw.model", model, &ml, NULL, 0);
    NSOperatingSystemVersion os = [[NSProcessInfo processInfo] operatingSystemVersion];
    printf("machine: %s, macOS %ld.%ld.%ld\n", model, (long)os.majorVersion, (long)os.minorVersion, (long)os.patchVersion);
    struct { const char *name; int procs, iters, empties, batch; } cases[] = {
        { "1 process, empty commits, all in flight", 1, 2048, 1, 2048 },
        { "6 processes, empty commits, all in flight", 6, 2048, 1, 2048 },
        { "6 processes, no empty commits, all in flight", 6, 2048, 0, 2048 },
        { "6 processes, empty commits, 128 iterations in flight", 6, 2048, 1, 128 },
    };
    double start = now();
    for (int c = 0; c < 4; c++) {
        if (now() - start > 41) { printf("time budget used, stopping\n"); break; }
        printf("%s\n", cases[c].name); fflush(stdout);
        pid_t pid[6]; int alive = cases[c].procs, failed = 0; double t0 = now();
        for (int i = 0; i < cases[c].procs; i++) {
            char a[4][16]; snprintf(a[0], 16, "%d", i); snprintf(a[1], 16, "%d", cases[c].iters); snprintf(a[2], 16, "%d", cases[c].empties); snprintf(a[3], 16, "%d", cases[c].batch);
            char *av[] = { argv[0], "child", a[0], a[1], a[2], a[3], NULL };
            if (posix_spawn(&pid[i], argv[0], NULL, NULL, av, environ)) { pid[i] = 0; alive--; failed++; }
        }
        while (alive > 0) {
            for (int i = 0; i < cases[c].procs; i++) {
                int st;
                if (pid[i] > 0 && waitpid(pid[i], &st, WNOHANG) == pid[i]) { pid[i] = 0; alive--; failed += !(WIFEXITED(st) && WEXITSTATUS(st) == 0); }
                else if (pid[i] > 0 && now() - t0 > 8) kill(pid[i], SIGKILL);
            }
            usleep(5000);
        }
        printf("  => %d of %d processes stuck or failed, %.1f s\n", failed, cases[c].procs, now() - t0); fflush(stdout);
        usleep(500000);
    }
    return 0;
}
