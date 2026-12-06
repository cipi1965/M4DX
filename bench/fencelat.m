// SPDX-License-Identifier: LGPL-3.0-or-later
// fencelat: the native Metal reference for tests/fencelat (fence completion -> app wake-up latency).
// Each iteration commits a command buffer with a ~1 ms one-thread spin dispatch that signals an
// MTLSharedEvent at its end, and waits for the value in one of these modes:
//   spin      while (event.signaledValue < n) {}
//   wait      [event waitUntilSignaledValue:n timeoutMS:]
//   listener  notifyListener:atValue:block: (the listener's own dispatch queue) -> pthread condvar ->
//             a blocked waiter thread wakes (the shape of M4DX's FENCE_NOTIFY / FENCE_NOTIFY_WAIT path)
//   handler   addCompletedHandler -> dispatch semaphore the main thread waits on
// Latency = mach_absolute_time when the CPU saw the value - the command buffer's GPUEndTime (both host
// time). Also prints the cost of one signaledValue read. Modes interleave round-robin.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/fencelat.m -o fencelat
//        (add -arch x86_64 for the Rosetta numbers: M4DX's unix side runs as x86_64 under Rosetta)
// Usage: fencelat [iterations per mode (default 200)]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void spin(device uint *out [[buffer(0)]]) {
    uint x = 1;
    for (uint i = 0; i < 4000000; i++) x = x * 1664525u + 1013904223u;
    out[0] = x;
}
)MSL";

static double host_s(void)
{
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1e9;
}

static int cmp(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER, cv_back = PTHREAD_COND_INITIALIZER;
static uint64_t wake_seq, want_seq, seen_seq;
static double seen_at;

// The waiter thread: like M4DX's fence-event thread, blocks on a condvar the listener block signals.
static void *waiter(void *arg)
{
    (void)arg;
    pthread_mutex_lock(&mu);
    for (;;) {
        while (wake_seq == seen_seq) pthread_cond_wait(&cv, &mu);
        seen_seq = wake_seq;
        seen_at = host_s();
        pthread_cond_signal(&cv_back);
    }
    return NULL;
}

int main(int argc, char **argv)
{
    @autoreleasepool {
        int iters = argc > 1 ? atoi(argv[1]) : 200;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&err];
        if (!lib) { NSLog(@"%@", err); return 1; }
        id<MTLComputePipelineState> pso = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"spin"] error:&err];
        id<MTLCommandQueue> q = [dev newCommandQueue];
        id<MTLBuffer> buf = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        id<MTLSharedEvent> ev = [dev newSharedEvent];
        MTLSharedEventListener *listener = [[MTLSharedEventListener alloc] init];
        pthread_t t;
        pthread_create(&t, NULL, waiter, NULL);

        const int K = 200000;
        double a = host_s();
        uint64_t sink = 0;
        for (int i = 0; i < K; i++) sink += ev.signaledValue;
        printf("signaledValue: %.3f us per read (sink %llu)\n", (host_s() - a) * 1e6 / K, (unsigned long long)(sink & 1));

        enum { SPIN, WAIT, LISTENER, HANDLER, MODES };
        const char *names[MODES] = { "spin", "wait", "listener", "handler" };
        double *lat[MODES];
        for (int m = 0; m < MODES; m++) lat[m] = calloc(iters, sizeof(double));
        uint64_t n = 0;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        for (int it = 0; it < iters + 3; it++) {
            for (int m = 0; m < MODES; m++) {
                id<MTLCommandBuffer> cb = [q commandBuffer];
                id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
                [enc setComputePipelineState:pso];
                [enc setBuffer:buf offset:0 atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                [enc endEncoding];
                [cb encodeSignalEvent:ev value:++n];
                if (m == HANDLER)
                    [cb addCompletedHandler:^(id<MTLCommandBuffer> c) { (void)c; dispatch_semaphore_signal(sem); }];
                if (m == LISTENER) {
                    pthread_mutex_lock(&mu);
                    want_seq = wake_seq + 1;
                    pthread_mutex_unlock(&mu);
                    [ev notifyListener:listener atValue:n block:^(id<MTLSharedEvent> e, uint64_t v) {
                        (void)e; (void)v;
                        pthread_mutex_lock(&mu);
                        wake_seq++;
                        pthread_cond_broadcast(&cv);
                        pthread_mutex_unlock(&mu);
                    }];
                }
                [cb commit];
                double seen = 0;
                switch (m) {
                case SPIN:
                    while (ev.signaledValue < n) {}
                    seen = host_s();
                    break;
                case WAIT:
                    [ev waitUntilSignaledValue:n timeoutMS:5000];
                    seen = host_s();
                    break;
                case LISTENER:
                    pthread_mutex_lock(&mu);
                    while (seen_seq < want_seq) pthread_cond_wait(&cv_back, &mu);
                    seen = seen_at;
                    pthread_mutex_unlock(&mu);
                    break;
                default:
                    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
                    seen = host_s();
                    break;
                }
                [cb waitUntilCompleted];
                if (it >= 3) lat[m][it - 3] = (seen - cb.GPUEndTime) * 1e6;
            }
        }
        printf("GPUEndTime -> CPU sees the value (us):\n");
        for (int m = 0; m < MODES; m++) {
            qsort(lat[m], iters, sizeof(double), cmp);
            printf("  %-8s min %7.1f  p10 %7.1f  median %7.1f  p90 %7.1f  max %8.1f\n", names[m], lat[m][0],
                   lat[m][iters / 10], lat[m][iters / 2], lat[m][iters * 9 / 10], lat[m][iters - 1]);
        }
    }
    return 0;
}
