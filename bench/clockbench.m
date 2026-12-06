// SPDX-License-Identifier: LGPL-3.0-or-later
// clockbench: does the submission pattern change the GPU clock? The same GPU work per frame is submitted with
// different command-buffer counts and idle-gap patterns, and the bench records the effective clock two ways:
//   speed  = (best ns per work unit, measured hot) / (median ns per work unit in the pattern). The unit is an
//            ALU-bound dispatch, so its time scales with 1 / clock.
//   MHz    = IOReport GPU performance-state residency while the GPU was not OFF (bench/gpufreq.h, no sudo).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation -framework IOKit -lIOReport \
//          bench/clockbench.m -o bench/clockbench
// Run:   bench/clockbench [all|<pattern>...] [--work MS] [--period MS] [--secs S] [--settle S] [--timeline]
//        (one line per pattern on stdout; --timeline also prints speed and MHz per 0.5 s on stderr)
// Patterns: name = <period>-<cbs><mode>, e.g. p60-27g:
//   period  p60 = a frame starts every --period ms (16.67) like V-sync; free = next frame right after the last
//   cbs     command buffers per frame; the frame's --work ms (at the best clock) is split evenly between them
//   mode    q = all committed at once (queued: only command-buffer boundaries, no CPU gap)
//           g = each committed after the previous one completed (+ --gap-us spin): one short idle per boundary,
//               like a GPU waiting on the CPU or on a cross-queue fence between command buffers
//           L = 3 chunks with long gaps: the same total idle as the g pattern of the same frame, in 2 gaps
//           e, n, p = like g, but the CPU waits for each command buffer through an MTLSharedEvent it signals:
//               e = -waitUntilSignaledValue:timeoutMS:, n = -notifyListener:atValue:block: + a semaphore
//               (how M4DX's fence-event thread waits), p = polling signaledValue (20 us sleeps)
//           Q = like q, but the frame-end wait is a listener notification (n) instead of -waitUntilCompleted
// Metal 3 queue (MTLCommandBuffer GPUStartTime/GPUEndTime); clocks are a device-wide DVFS decision.
// The GPU is shared: run it alone (M4DX agents: hold gpu.lock). See research/gpu_perfstate.md.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdlib.h>

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void alu(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint id [[thread_position_in_grid]]) {
    float a = float(id) * 1e-7, b = 1.0001, c = 0.9999, d = 0.5;
    for (uint i = 0; i < iters; i++) { a = fma(a, b, c); c = fma(c, d, a); d = fma(d, a, b); b = fma(b, c, d); }
    if (a == 1234.5f) out[id & 1023] = a + b + c + d;   // practically never: keeps the loop alive, no bandwidth
}
)MSL";

static id<MTLDevice> gDev;
static id<MTLCommandQueue> gQ;
static id<MTLComputePipelineState> gPso;
static id<MTLBuffer> gOut;
static id<MTLSharedEvent> gEv;
static MTLSharedEventListener *gListener;
static uint64_t gEvVal;
static uint32_t gIters = 2000;
static const NSUInteger kThreads = 1 << 18;
static double gNsPerTick;

typedef struct { double s, e; int units; } Rec;
static Rec *gRec;
static _Atomic long gNRec;
static long gCap = 1 << 20;

static double now_ns(void) { return mach_absolute_time() * gNsPerTick; }
static void spin_until(double t) { while (now_ns() < t) {} }
static void sleep_until(double t) {
    double d = t - now_ns();
    if (d > 300e3) usleep((useconds_t)((d - 200e3) / 1e3));
    spin_until(t);
}

// Waits until the CPU sees command buffer `cb` (which signalled gEv to `v`) complete, the way `mode` says.
static void wait_cb(id<MTLCommandBuffer> cb, uint64_t v, char mode) {
    if (mode == 'e') {
        [gEv waitUntilSignaledValue:v timeoutMS:10000];
    } else if (mode == 'n' || mode == 'Q') {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [gEv notifyListener:gListener atValue:v block:^(id<MTLSharedEvent> ev, uint64_t val) { dispatch_semaphore_signal(sem); }];
        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    } else if (mode == 'p') {
        while (gEv.signaledValue < v) usleep(20);
    } else {
        [cb waitUntilCompleted];
    }
}

static id<MTLCommandBuffer> make_cb(int units) {
    id<MTLCommandBuffer> cb = [gQ commandBuffer];
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:gPso];
    [e setBuffer:gOut offset:0 atIndex:0];
    [e setBytes:&gIters length:4 atIndex:1];
    for (int i = 0; i < units; i++) [e dispatchThreads:MTLSizeMake(kThreads, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [e endEncoding];
    [cb encodeSignalEvent:gEv value:++gEvVal];
    [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
        long i = atomic_fetch_add(&gNRec, 1);
        if (i < gCap) gRec[i] = (Rec){ c.GPUStartTime * 1e9, c.GPUEndTime * 1e9, units };
    }];
    return cb;
}

static double median(double *v, long n) {
    if (n <= 0) return 0;
    for (long i = 1; i < n; i++) { double x = v[i]; long j = i; while (j > 0 && v[j - 1] > x) { v[j] = v[j - 1]; j--; } v[j] = x; }
    return n & 1 ? v[n / 2] : (v[n / 2 - 1] + v[n / 2]) / 2;
}

// ns per unit of every record in [from, to) of GPU time (seconds of the GPU clock, as GPUStartTime).
static double ns_per_unit(long r0, long r1, double t0, double t1) {
    double *v = malloc(sizeof(double) * (r1 - r0 + 1));
    long n = 0;
    for (long i = r0; i < r1; i++)
        if (gRec[i].s >= t0 && gRec[i].s < t1 && gRec[i].units > 0) v[n++] = (gRec[i].e - gRec[i].s) / gRec[i].units;
    double m = median(v, n);
    free(v);
    return m;
}

static double gBest;          // best ns per unit (hot)
static double gWorkMs = 8, gPeriodMs = 1000.0 / 60, gSecs = 6, gSettle = 2, gGapUs = 0, gIdleBefore = 2;
static int gTimeline;
static gpuf gF;

// Run one frame of the pattern; returns when the frame's last command buffer has been committed (q) or completed (g/L).
static void frame(int cbs, char mode, int unitsPerFrame) {
    if (mode == 'q' || mode == 'Q') {
        id<MTLCommandBuffer> last = nil;
        for (int i = 0; i < cbs; i++) {
            int u = unitsPerFrame * (i + 1) / cbs - unitsPerFrame * i / cbs;
            last = make_cb(u);
            [last commit];
        }
        wait_cb(last, gEvVal, mode);
    } else if (mode != 'L') {
        for (int i = 0; i < cbs; i++) {
            int u = unitsPerFrame * (i + 1) / cbs - unitsPerFrame * i / cbs;
            id<MTLCommandBuffer> cb = make_cb(u);
            [cb commit];
            wait_cb(cb, gEvVal, mode);
            if (gGapUs > 0) spin_until(now_ns() + gGapUs * 1e3);
        }
    } else {   // 'L': 3 chunks; each of the 2 gaps lasts half the idle the 'g' pattern of cbs command buffers measured
        extern double gLongGapNs;
        for (int i = 0; i < 3; i++) {
            int u = unitsPerFrame * (i + 1) / 3 - unitsPerFrame * i / 3;
            id<MTLCommandBuffer> cb = make_cb(u);
            [cb commit];
            [cb waitUntilCompleted];
            if (i < 2) spin_until(now_ns() + gLongGapNs);
        }
    }
}
double gLongGapNs = 1.5e6;

typedef struct { const char *name; int paced, cbs; char mode; } Pat;

static void run(Pat p) {
    // 1 unit at the best clock = gBest ns.
    int unitsPerFrame = (int)(gWorkMs * 1e6 / gBest + 0.5);
    if (unitsPerFrame < 1) unitsPerFrame = 1;   // fewer units than command buffers: some are empty (timing skips them)
    usleep((useconds_t)(gIdleBefore * 1e6));          // start every pattern from an idle GPU
    long r0 = atomic_load(&gNRec);
    double t0 = now_ns(), tEnd = t0 + (gSettle + gSecs) * 1e9, tMeas = t0 + gSettle * 1e9;
    CFDictionaryRef s0 = NULL, s1;
    double next = t0;
    long frames = 0;
    while (now_ns() < tEnd) {
        if (!s0 && now_ns() >= tMeas) s0 = gpuf_sample(&gF);
        frame(p.cbs, p.mode, unitsPerFrame);
        frames++;
        if (p.paced) { next += gPeriodMs * 1e6; if (next < now_ns()) next = now_ns(); sleep_until(next); }
    }
    s1 = gpuf_sample(&gF);
    if (!s0) s0 = s1;
    long r1 = atomic_load(&gNRec);
    // GPU busy fraction in the measured part (union of CB intervals; CBs on one queue don't overlap).
    double gs0 = 1e300, ge1 = 0, busy = 0;
    double tGpuMeas = 0;
    // map CPU time to GPU timestamps: both are mach_absolute_time based on Apple Silicon (GPUStartTime is in seconds
    // of the same clock), so tMeas in ns is directly comparable.
    tGpuMeas = tMeas;
    for (long i = r0; i < r1; i++) {
        if (gRec[i].s < tGpuMeas) continue;
        if (gRec[i].s < gs0) gs0 = gRec[i].s;
        if (gRec[i].e > ge1) ge1 = gRec[i].e;
        busy += gRec[i].e - gRec[i].s;
    }
    double npu = ns_per_unit(r0, r1, tGpuMeas, 1e300);
    gpuf_delta d;
    gpuf_diff(s0, s1, &d);
    double act, mhz, top;
    gpuf_stats(&gF, &d, &act, &mhz, &top);
    char st[512];
    gpuf_fmt(&gF, &d, st, sizeof st);
    double fpsMeas = frames / ((now_ns() - t0) / 1e9);
    printf("%-12s %6.1f%%  %5.0f MHz  at_max %5.1f%%  gpu_busy %5.1f%%  frame_ms %6.2f  units/frame %d  %s\n",
           p.name, gBest / npu * 100, mhz, top * 100, ge1 > gs0 ? busy / (ge1 - gs0) * 100 : 0, 1e3 / fpsMeas,
           unitsPerFrame, st);
    fflush(stdout);
    if (gTimeline) {
        fprintf(stderr, "  %s speed per 0.5 s:", p.name);
        for (double t = t0; t < tEnd; t += 0.5e9) fprintf(stderr, " %.0f", gBest / ns_per_unit(r0, r1, t, t + 0.5e9) * 100);
        fprintf(stderr, "\n");
    }
    if (s0 != s1) CFRelease(s0);
    CFRelease(s1);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        mach_timebase_info_data_t tb;
        mach_timebase_info(&tb);
        gNsPerTick = (double)tb.numer / tb.denom;
        gRec = calloc(gCap, sizeof(Rec));
        NSMutableArray<NSString *> *names = [NSMutableArray array];
        for (int i = 1; i < argc; i++) {
            NSString *a = @(argv[i]);
            if ([a isEqual:@"--work"] && i + 1 < argc) gWorkMs = atof(argv[++i]);
            else if ([a isEqual:@"--period"] && i + 1 < argc) gPeriodMs = atof(argv[++i]);
            else if ([a isEqual:@"--secs"] && i + 1 < argc) gSecs = atof(argv[++i]);
            else if ([a isEqual:@"--settle"] && i + 1 < argc) gSettle = atof(argv[++i]);
            else if ([a isEqual:@"--idle"] && i + 1 < argc) gIdleBefore = atof(argv[++i]);
            else if ([a isEqual:@"--gap-us"] && i + 1 < argc) gGapUs = atof(argv[++i]);
            else if ([a isEqual:@"--timeline"]) gTimeline = 1;
            else [names addObject:a];
        }
        if (!names.count || [names containsObject:@"all"])
            names = [@[ @"free-1q", @"p60-1q", @"p60-14q", @"p60-27q", @"p60-14g", @"p60-27g", @"p60-27L",
                        @"free-27g", @"free-27L" ] mutableCopy];
        gDev = MTLCreateSystemDefaultDevice();
        gQ = [gDev newCommandQueue];
        NSError *err;
        id<MTLLibrary> lib = [gDev newLibraryWithSource:kSrc options:nil error:&err];
        if (!lib) { fprintf(stderr, "%s\n", err.description.UTF8String); return 1; }
        gPso = [gDev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"alu"] error:&err];
        gOut = [gDev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
        gEv = [gDev newSharedEvent];
        gListener = [[MTLSharedEventListener alloc] initWithDispatchQueue:dispatch_queue_create("clockbench.listener", DISPATCH_QUEUE_SERIAL)];
        if (!gpuf_open(&gF)) fprintf(stderr, "clockbench: IOReport not available, MHz column will be 0\n");
        // Calibrate: unit ~100 us at the best clock. Heat 2 s with back-to-back work, then take the fastest unit.
        for (int pass = 0; pass < 2; pass++) {
            long r0 = atomic_load(&gNRec);
            double tEnd = now_ns() + (pass ? 2e9 : 0.3e9);
            id<MTLCommandBuffer> last = nil;
            while (now_ns() < tEnd) {
                for (int k = 0; k < 8; k++) { last = make_cb(4); [last commit]; }
                [last waitUntilCompleted];
            }
            long r1 = atomic_load(&gNRec);
            double best = 1e300;
            for (long i = r0 + (r1 - r0) / 2; i < r1; i++) {
                double v = (gRec[i].e - gRec[i].s) / gRec[i].units;
                if (v < best) best = v;
            }
            if (!pass) { gIters = (uint32_t)(gIters * 100e3 / best); if (gIters < 16) gIters = 16; }
            else gBest = best;
        }
        // Long-gap length: measure the 'g' idle per frame once (27 CBs) so L has the same total idle.
        {
            int units = (int)(gWorkMs * 1e6 / gBest + 0.5);
            double busy = 0, t0 = now_ns();
            long r0 = atomic_load(&gNRec);
            for (int f = 0; f < 20; f++) frame(27, 'g', units);
            long r1 = atomic_load(&gNRec);
            double span = now_ns() - t0;
            for (long i = r0; i < r1; i++) busy += gRec[i].e - gRec[i].s;
            gLongGapNs = (span - busy) / 20 / 2;
        }
        fprintf(stderr, "clockbench: %s, unit %.1f us at the best clock (iters %u), work %.1f ms/frame, period %.2f ms, "
                "long gap %.0f us; %d clock steps, top %.0f MHz\n", gDev.name.UTF8String, gBest / 1e3, gIters, gWorkMs,
                gPeriodMs, gLongGapNs / 1e3, gF.nmhz, gF.nmhz ? gF.mhz[gF.nmhz - 1] : 0.0);
        printf("%-12s %7s  %9s  %13s  %14s  %15s\n", "pattern", "speed", "clock", "", "", "");
        for (NSString *n in names) {
            Pat p = { 0 };
            p.name = n.UTF8String;
            p.paced = [n hasPrefix:@"p"];
            NSRange dash = [n rangeOfString:@"-"];
            if (dash.location == NSNotFound) { fprintf(stderr, "bad pattern %s\n", p.name); continue; }
            NSString *rest = [n substringFromIndex:dash.location + 1];
            p.cbs = rest.intValue;
            p.mode = [rest characterAtIndex:rest.length - 1];
            if (p.cbs <= 0 || !strchr("qQgLenp", p.mode)) { fprintf(stderr, "bad pattern %s\n", p.name); continue; }
            run(p);
        }
    }
    return 0;
}
