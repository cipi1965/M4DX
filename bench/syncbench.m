// SPDX-License-Identifier: LGPL-3.0-or-later
// syncbench: does synchronisation (barriers, fences, events) cost more GPU time with Metal 4 than with classic
// Metal? Same work in every arm of a test; only the way the dependency is expressed changes.
// (research/m3vm4_sync.md)
//
// Tests (one "instance" = the unit the µs column is per):
//   c64   64 dependent small dispatches (2048 threads; each reads another thread's output of the previous one)
//   c8    8 dependent large dispatches (1M threads)
//   rr    8 render passes, each samples (reads) the R32Uint target the previous pass wrote, 1920x1080
//   rcv   4 rounds of compute -> render -> compute: the dispatch reads the render target, the next pass's VERTEX
//         shader reads the dispatch's buffer (64x64 instanced quads over 1024x1024)
//   rcf   the same, the FRAGMENT shader reads the dispatch's buffer
//   ip    16 dependent draws inside one render pass (fragment shader writes a buffer the next draw's fragment
//         shader reads at another pixel), 512x512
//   bl    32 dependent buffer copies (4 MB, each copies the previous copy's output)
//   ov    16 INDEPENDENT narrow dispatches (4 threadgroups, long ALU loop): does the API let them overlap?
//   ovrc  an independent render pass and a narrow dispatch: do they overlap?
//   ev    192 dependent small dispatches, one command buffer each, chained by queue sync: same queue, two queues
//         (MTLEvent / MTLSharedEvent), classic and MTL4 queues, and a classic<->MTL4 mixed pair. µs per hop =
//         (GPUEndTime(last hop) - GPUEndTime(hop 0)) / 191: the hop's work plus the sync latency; median of 3
//         samples per round.
// Each arm is first run once (2 instances, from a reset state) and its output compared with a CPU reference
// (ok=1). Floor arms ("[floor]": no synchronisation) may legitimately fail that check.
//
// Timing: a sample = a heater (~--heat ms of ALU, warms the clock) + S=5 command buffers of M instances each,
// all encoded before any is committed, committed back to back. Each command buffer waits (queue-level event)
// for the one before it to complete, so they never overlap; the time of one is its own GPUEndTime - GPUStartTime
// (classic: MTLCommandBuffer; MTL4: MTL4CommitFeedback). Sample = median over command buffers 1..4, / M.
// M is calibrated per test so a command buffer runs ~--target ms. MHz = IOReport GPU P-state residency
// (bench/gpufreq.h) from the first command buffer's completion to the last's. Rounds alternate the arm order
// (forward, reverse: ABBA). One CSV row per arm per round on stdout, a summary per test on stderr.
//
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          -framework IOKit -framework CoreFoundation -lIOReport bench/syncbench.m -o syncbench
// Run:   ./syncbench [all|c64,c8,rr,...] [--rounds 7] [--target 6] [--heat 20]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>
#include "gpufreq.h"

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct P { uint n; uint iters; uint salt; uint w; uint h; uint iv; uint pad0; uint pad1; };
static inline uint mixc(uint x, uint iters) { for (uint i = 0; i < iters; i++) x = x * 1664525u + 1013904223u; return x; }

kernel void cs_step(device const uint *in [[buffer(0)]], device uint *out [[buffer(1)]], constant P &p [[buffer(2)]],
                    uint tid [[thread_position_in_grid]]) {
    if (tid >= p.n) return;
    out[tid] = mixc(in[(tid * 7u + 13u) % p.n] ^ p.salt, p.iters) + in[tid];
}
kernel void cs_ind(device uint *out [[buffer(0)]], constant P &p [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    if (tid >= p.n) return;
    out[tid] = mixc(tid ^ p.salt, p.iters);
}
kernel void cs_heat(device uint *out [[buffer(0)]], constant P &p [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    uint x = mixc(tid, p.iters);
    if (x == 0x12345678u) out[0] = x;
}
kernel void cs_rc(texture2d<uint, access::read> t [[texture(0)]], device uint *cb [[buffer(0)]], constant P &p [[buffer(1)]],
                  uint tid [[thread_position_in_grid]]) {
    if (tid >= p.n) return;
    uint j = (tid * 37u + 11u) % p.n, cs = p.w / 64u, cx = j % 64u, cy = j / 64u, x = p.salt;
    for (uint k = 0; k < 4; k++) x = mixc(x ^ t.read(uint2(cx * cs + k * 3u + 1u, cy * cs + k * 2u + 2u)).x, p.iters);
    cb[tid] = x;
}
struct VOut { float4 pos [[position]]; };
struct FOut { uint c [[color(0)]]; };
vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 q = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(q * 2.0 - 1.0, 0.5, 1.0); return o;
}
fragment FOut fs_rr(VOut in [[stage_in]], texture2d<uint, access::read> src [[texture(0)]], constant P &p [[buffer(0)]]) {
    uint2 c = uint2(in.pos.xy);
    uint2 s = uint2((c.x * 7u + 13u) % p.w, (c.y * 5u + 3u) % p.h);
    FOut o; o.c = mixc(src.read(s).x ^ p.salt, p.iters) + src.read(c).x; return o;
}
fragment FOut fs_ip(VOut in [[stage_in]], device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]], constant P &p [[buffer(2)]]) {
    uint2 c = uint2(in.pos.xy); uint i = c.y * p.w + c.x;
    uint r = mixc(src[(i * 7u + 13u) % p.n] ^ p.salt, p.iters) + src[i];
    dst[i] = r;
    FOut o; o.c = r; return o;
}
fragment FOut fs_ovr(VOut in [[stage_in]], constant P &p [[buffer(0)]]) {
    uint2 c = uint2(in.pos.xy); FOut o; o.c = mixc((c.x << 16) | c.y, p.iters); return o;
}
struct GOut { float4 pos [[position]]; uint v [[flat]]; };
static float4 gridPos(uint vid, uint iid) {
    const float2 k[6] = { float2(0, 0), float2(1, 0), float2(0, 1), float2(1, 0), float2(1, 1), float2(0, 1) };
    float2 q = (float2(iid % 64u, iid / 64u) + k[vid]) / 64.0;
    return float4(q.x * 2.0 - 1.0, 1.0 - q.y * 2.0, 0.5, 1.0);
}
vertex GOut vs_grid_vtx(uint vid [[vertex_id]], uint iid [[instance_id]], device const uint *cb [[buffer(0)]], constant P &p [[buffer(1)]]) {
    GOut o; o.pos = gridPos(vid, iid); o.v = mixc(cb[iid] ^ p.salt, p.iv); return o;
}
vertex GOut vs_grid(uint vid [[vertex_id]], uint iid [[instance_id]]) { GOut o; o.pos = gridPos(vid, iid); o.v = 0; return o; }
fragment FOut fs_grid_vtx(GOut in [[stage_in]], constant P &p [[buffer(1)]]) {
    uint2 c = uint2(in.pos.xy); FOut o; o.c = mixc(in.v ^ ((c.x << 16) | c.y), p.iters); return o;
}
fragment FOut fs_grid_frag(GOut in [[stage_in]], device const uint *cb [[buffer(0)]], constant P &p [[buffer(1)]]) {
    uint2 c = uint2(in.pos.xy); uint cs = p.w / 64u;
    uint v = mixc(cb[(c.y / cs) * 64u + c.x / cs] ^ p.salt, p.iv);
    FOut o; o.c = mixc(v ^ ((c.x << 16) | c.y), p.iters); return o;
}
)MSL";

typedef struct { uint32_t n, iters, salt, w, h, iv, pad0, pad1; } P;
static inline uint32_t mixc(uint32_t x, uint32_t it) { for (uint32_t i = 0; i < it; i++) x = x * 1664525u + 1013904223u; return x; }

static id<MTLDevice> D;
static id<MTLCommandQueue> CQ, CQ2;
static id<MTL4CommandQueue> MQ, MQ2;
static id<MTLResidencySet> RS;
static NSMutableArray<id<MTL4CommandAllocator>> *AL;
static id<MTLLibrary> LIB;
static id<MTLBuffer> PB, STG;   // parameter slots, readback/upload staging
static uint32_t gPSlots;
static gpuf GF; static int gHaveF;
static int gRounds = 7; static double gTargetMs = 8, gHeatMs = 20; static uint32_t gHeatIters = 1000;
static const MTL4VisibilityOptions DEV = MTL4VisibilityOptionDevice;
static const MTLStages SHADERS = MTLStageVertex | MTLStageObject | MTLStageMesh | MTLStageFragment | MTLStageDispatch;
enum { S = 5 };

static void die(const char *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m, e ? e.localizedDescription.UTF8String : ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) { if (!n) return 0; qsort(v, n, sizeof *v, cmpd); return n & 1 ? v[n / 2] : 0.5 * (v[n / 2 - 1] + v[n / 2]); }

static id<MTLComputePipelineState> cps(NSString *n) {
    NSError *e = nil; id<MTLComputePipelineState> p = [D newComputePipelineStateWithFunction:[LIB newFunctionWithName:n] error:&e];
    if (!p) die(n.UTF8String, e); return p;
}
static id<MTLRenderPipelineState> rps(NSString *vs, NSString *fs) {
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [LIB newFunctionWithName:vs]; d.fragmentFunction = [LIB newFunctionWithName:fs];
    d.colorAttachments[0].pixelFormat = MTLPixelFormatR32Uint;
    NSError *e = nil; id<MTLRenderPipelineState> p = [D newRenderPipelineStateWithDescriptor:d error:&e];
    if (!p) die(fs.UTF8String, e); return p;
}
// set 0: classic tracked; set 1: untracked (classic untracked arms and all MTL4 arms).
static id<MTLBuffer> mkbuf(size_t len, int set) {
    MTLResourceOptions o = MTLResourceStorageModeShared | (set == 0 ? MTLResourceHazardTrackingModeTracked : MTLResourceHazardTrackingModeUntracked);
    id<MTLBuffer> b = [D newBufferWithLength:len options:o]; if (!b) die("buffer", nil);
    [RS addAllocation:b]; return b;
}
static id<MTLTexture> mktex(int w, int h, int set) {
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Uint width:w height:h mipmapped:NO];
    d.storageMode = MTLStorageModePrivate; d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    d.hazardTrackingMode = set == 0 ? MTLHazardTrackingModeTracked : MTLHazardTrackingModeUntracked;
    id<MTLTexture> t = [D newTextureWithDescriptor:d]; if (!t) die("texture", nil);
    [RS addAllocation:t]; return t;
}
static uint64_t pslot(uint32_t n, uint32_t iters, uint32_t salt, uint32_t w, uint32_t h, uint32_t iv) {
    P p = { n, iters, salt, w, h, iv, 0, 0 };
    uint64_t off = (uint64_t)gPSlots++ * 256; if (off + 256 > PB.length) die("param slots", nil);
    memcpy((char *)PB.contents + off, &p, sizeof p); return off;
}
static id<MTL4ArgumentTable> tab(NSArray<NSNumber *> *addrs, NSArray<id<MTLTexture>> *texs) {
    MTL4ArgumentTableDescriptor *d = [MTL4ArgumentTableDescriptor new];
    d.maxBufferBindCount = addrs.count ? addrs.count : 1;
    if (texs.count) d.maxTextureBindCount = texs.count;
    NSError *e = nil; id<MTL4ArgumentTable> t = [D newArgumentTableWithDescriptor:d error:&e]; if (!t) die("arg table", e);
    for (NSUInteger i = 0; i < addrs.count; i++) [t setAddress:addrs[i].unsignedLongLongValue atIndex:i];
    for (NSUInteger i = 0; i < texs.count; i++) [t setTexture:texs[i].gpuResourceID atIndex:i];
    return t;
}
static NSNumber *A(id<MTLBuffer> b, uint64_t off) { return @(b.gpuAddress + off); }

static void texUpload(id<MTLTexture> t, const uint32_t *data) {
    size_t bpr = t.width * 4; memcpy(STG.contents, data, bpr * t.height);
    id<MTLCommandBuffer> cb = [CQ commandBuffer]; id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    [b copyFromBuffer:STG sourceOffset:0 sourceBytesPerRow:bpr sourceBytesPerImage:bpr * t.height sourceSize:MTLSizeMake(t.width, t.height, 1)
            toTexture:t destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
    [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
}
static BOOL texEquals(id<MTLTexture> t, const uint32_t *ref) {
    size_t bpr = t.width * 4;
    id<MTLCommandBuffer> cb = [CQ commandBuffer]; id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    [b copyFromTexture:t sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(t.width, t.height, 1)
              toBuffer:STG destinationOffset:0 destinationBytesPerRow:bpr destinationBytesPerImage:bpr * t.height];
    [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
    return memcmp(STG.contents, ref, bpr * t.height) == 0;
}

// ---------------------------------------------------------------- arms, tests, timing
typedef void (^CEnc)(id<MTLCommandBuffer> cb, int reps);
typedef void (^MEnc)(id<MTL4CommandBuffer> cb, int reps);
@interface Arm : NSObject
@property NSString *name; @property BOOL mtl4, must; @property int set, ok;
@property (copy) CEnc c; @property (copy) MEnc m;
@property NSMutableArray<NSNumber *> *us, *mhz;
@end
@implementation Arm @end
@interface Test : NSObject
@property NSString *name, *unit; @property NSMutableArray<Arm *> *arms; @property int M;
@property (copy) void (^reset)(int set); @property (copy) BOOL (^verify)(int set);
@end
@implementation Test @end

static Test *newTest(NSString *name, NSString *unit) { Test *t = [Test new]; t.name = name; t.unit = unit; t.arms = [NSMutableArray array]; return t; }
static void CA(Test *t, NSString *name, int set, BOOL must, CEnc c) {
    Arm *a = [Arm new]; a.name = name; a.set = set; a.must = must; a.c = c; a.us = [NSMutableArray array]; a.mhz = [NSMutableArray array]; [t.arms addObject:a];
}
static void MA(Test *t, NSString *name, BOOL must, MEnc m) {
    Arm *a = [Arm new]; a.name = name; a.mtl4 = YES; a.set = 1; a.must = must; a.m = m; a.us = [NSMutableArray array]; a.mhz = [NSMutableArray array]; [t.arms addObject:a];
}

static id<MTLComputePipelineState> PS_step, PS_ind, PS_heat, PS_rc;
static id<MTLRenderPipelineState> PR_rr, PR_ip, PR_ovr, PR_gv, PR_gf;
static uint64_t gHeatSlot;
static id<MTLBuffer> gHeatBuf;
static id<MTL4ArgumentTable> gHeatTab;

static id<MTLEvent> GATE_C, GATE_M; static uint64_t gGateC, gGateM; static int gOverlaps;
// signal: if nonzero, the heater command buffer signals GATE_C with it when done.
static void heatClassic(id<MTLCommandQueue> q, uint32_t iters, BOOL wait, double *ms, uint64_t signal) {
    ((P *)((char *)PB.contents + gHeatSlot))->iters = iters;
    id<MTLCommandBuffer> cb = [q commandBuffer]; id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:PS_heat]; [e setBuffer:gHeatBuf offset:0 atIndex:0]; [e setBuffer:PB offset:gHeatSlot atIndex:1];
    [e dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [e endEncoding];
    if (signal) [cb encodeSignalEvent:GATE_C value:signal];
    [cb commit];
    if (wait) { [cb waitUntilCompleted]; if (ms) *ms = (cb.GPUEndTime - cb.GPUStartTime) * 1000; }
}
// Uses allocator AL[idx]; the caller resets it after the commit completed.
static void heatMTL4(id<MTL4CommandQueue> q, int idx) {
    id<MTL4CommandBuffer> cb = [D newCommandBuffer]; [cb beginCommandBufferWithAllocator:AL[idx]];
    id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:PS_heat]; [e setArgumentTable:gHeatTab];
    [e dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [e endEncoding]; [cb endCommandBuffer];
    id<MTL4CommandBuffer> arr[1] = { cb }; [q commit:arr count:1 options:[MTL4CommitOptions new]];
}
static void calibrateHeater(void) {
    uint32_t it = 1000;
    for (int r = 0; r < 10; r++) {
        double ms = 0; heatClassic(CQ, it, YES, &ms, 0); if (ms < 0.01) ms = 0.01;
        double sc = gHeatMs / ms; if (sc > 8) sc = 8; if (sc < 0.125) sc = 0.125;
        it = (uint32_t)(it * sc); if (it < 1) it = 1;
        if (r >= 4 && sc > 0.9 && sc < 1.1) break;
    }
    gHeatIters = it; ((P *)((char *)PB.contents + gHeatSlot))->iters = it;
    fprintf(stderr, "heater: %u iterations ~ %.0f ms\n", it, gHeatMs);
}

static void runOnce(Arm *a, int reps) {
    if (!a.mtl4) {
        id<MTLCommandBuffer> cb = [CQ commandBuffer]; a.c(cb, reps); [cb commit]; [cb waitUntilCompleted];
        if (cb.error) die("GPU error (classic)", cb.error);
    } else {
        [AL[0] reset];
        id<MTL4CommandBuffer> cb = [D newCommandBuffer]; [cb beginCommandBufferWithAllocator:AL[0]];
        a.m(cb, reps); [cb endCommandBuffer];
        dispatch_semaphore_t sem = dispatch_semaphore_create(0); __block NSError *err = nil;
        MTL4CommitOptions *o = [MTL4CommitOptions new];
        [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { err = fb.error; dispatch_semaphore_signal(sem); }];
        id<MTL4CommandBuffer> arr[1] = { cb }; [MQ commit:arr count:1 options:o];
        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
        if (err) die("GPU error (MTL4)", err);
    }
}

// Gates: every timed command buffer starts only after the one before it (and the heater) completed, through an
// event wait on the queue, so command buffers never overlap and each one's GPU time is its own work.
// Classic: the wait sits in its own empty command buffer, so it isn't inside the timed one's GPU interval.
typedef struct { double us, mhz; } Meas;
static Meas timeArm(Arm *a, int M) {
    double st[S], en[S]; CFDictionaryRef s0 = NULL, s1 = NULL;
    if (!a.mtl4) {
        id<MTLCommandBuffer> cbs[S];
        uint64_t v = ++gGateC;   // the heater signals v, cbs[s] signals v + s + 1
        for (int s = 0; s < S; s++) { cbs[s] = [CQ commandBufferWithUnretainedReferences]; a.c(cbs[s], M); [cbs[s] encodeSignalEvent:GATE_C value:++gGateC]; }
        heatClassic(CQ, gHeatIters, NO, NULL, v);
        for (int s = 0; s < S; s++) {
            id<MTLCommandBuffer> g = [CQ commandBufferWithUnretainedReferences]; [g encodeWaitForEvent:GATE_C value:v + s]; [g commit];
            [cbs[s] commit];
        }
        [cbs[0] waitUntilCompleted]; if (gHaveF) s0 = gpuf_sample(&GF);
        for (int s = 1; s < S; s++) [cbs[s] waitUntilCompleted];
        if (gHaveF) s1 = gpuf_sample(&GF);
        for (int s = 0; s < S; s++) { if (cbs[s].error) die("GPU error (classic)", cbs[s].error); st[s] = cbs[s].GPUStartTime; en[s] = cbs[s].GPUEndTime; }
    } else {
        for (int s = 0; s <= S; s++) [AL[s] reset];
        id<MTL4CommandBuffer> cbs[S];
        for (int s = 0; s < S; s++) { cbs[s] = [D newCommandBuffer]; [cbs[s] beginCommandBufferWithAllocator:AL[s]]; a.m(cbs[s], M); [cbs[s] endCommandBuffer]; }
        heatMTL4(MQ, S);
        [MQ signalEvent:GATE_M value:++gGateM]; [MQ waitForEvent:GATE_M value:gGateM];
        dispatch_semaphore_t sem[S]; double e2[S], s2[S]; __block NSError *err = nil;
        double *ep = e2, *sp = s2;
        for (int s = 0; s < S; s++) {
            sem[s] = dispatch_semaphore_create(0); dispatch_semaphore_t sm = sem[s]; int idx = s;
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { if (fb.error) err = fb.error; sp[idx] = fb.GPUStartTime; ep[idx] = fb.GPUEndTime; dispatch_semaphore_signal(sm); }];
            id<MTL4CommandBuffer> arr[1] = { cbs[s] }; [MQ commit:arr count:1 options:o];
            [MQ signalEvent:GATE_M value:++gGateM]; [MQ waitForEvent:GATE_M value:gGateM];
        }
        dispatch_semaphore_wait(sem[0], DISPATCH_TIME_FOREVER); if (gHaveF) s0 = gpuf_sample(&GF);
        for (int s = 1; s < S; s++) dispatch_semaphore_wait(sem[s], DISPATCH_TIME_FOREVER);
        if (gHaveF) s1 = gpuf_sample(&GF);
        if (err) die("GPU error (MTL4)", err);
        for (int s = 0; s < S; s++) { st[s] = s2[s]; en[s] = e2[s]; }
    }
    // Median over command buffers 1..S-1 (0 absorbs the start-up after the heater).
    double d[S];
    for (int s = 1; s < S; s++) { d[s - 1] = (en[s] - st[s]) * 1e6 / M; if (st[s] < en[s - 1] - 1e-6) gOverlaps++; }
    Meas m = { median(d, S - 1), 0 };
    if (s0 && s1) { gpuf_delta dl; gpuf_diff(s0, s1, &dl); double act, top; gpuf_stats(&GF, &dl, &act, &m.mhz, &top); }
    if (s0) CFRelease(s0); if (s1) CFRelease(s1);
    return m;
}

static void printSummary(Test *t) {
    fprintf(stderr, "\n== %s (M=%d, µs per %s; overlapping timed command buffers so far: %d) ==\n", t.name.UTF8String, t.M, t.unit.UTF8String, gOverlaps);
    for (Arm *a in t.arms) {
        int n = (int)a.us.count; double u[64], h[64];
        for (int i = 0; i < n; i++) { u[i] = a.us[i].doubleValue; h[i] = a.mhz[i].doubleValue; }
        double mu = median(u, n), mh = median(h, n);
        fprintf(stderr, "  %-62s %s ok=%d  %9.2f µs  %5.0f MHz  %8.1f kcyc\n", a.name.UTF8String, a.mtl4 ? "MTL4" : "MTL3", a.ok, mu, mh, mu * mh / 1000);
    }
}

static void runTest(Test *t) {
    fprintf(stderr, "%s: correctness\n", t.name.UTF8String);
    for (Arm *a in t.arms) @autoreleasepool {
        t.reset(a.set); runOnce(a, 2); a.ok = t.verify(a.set);
        if (!a.ok) fprintf(stderr, "  %s: %s (%s)\n", a.must ? "MISMATCH" : "wrong result (floor arm, expected possible)", a.name.UTF8String, t.name.UTF8String);
    }
    Arm *cal = t.arms[0];
    for (Arm *a in t.arms) if (a.mtl4 && a.must) { cal = a; break; }
    timeArm(cal, 1);
    Meas m1 = timeArm(cal, 1);
    int M = (int)(gTargetMs * 1000 / (m1.us > 0.1 ? m1.us : 0.1) + 0.5); if (M < 1) M = 1; if (M > 400) M = 400;
    t.M = M;
    fprintf(stderr, "%s: M=%d (calibration %.1f µs per %s)\n", t.name.UTF8String, M, m1.us, t.unit.UTF8String);
    int n = (int)t.arms.count;
    for (int r = 0; r < gRounds; r++)
        for (int k = 0; k < n; k++) @autoreleasepool {
            Arm *a = t.arms[r & 1 ? n - 1 - k : k];
            Meas m = timeArm(a, M);
            [a.us addObject:@(m.us)]; [a.mhz addObject:@(m.mhz)];
            printf("%s,\"%s\",%s,%d,%d,%d,%d,%d,%.3f,%.0f\n", t.name.UTF8String, a.name.UTF8String, a.mtl4 ? "mtl4" : "classic",
                   a.set, a.must, a.ok, M, r, m.us, m.mhz);
            fflush(stdout);
        }
    printSummary(t);
}

// ---------------------------------------------------------------- c64 / c8: dependent compute chains
static Test *testC(NSString *name, int L, uint32_t N, uint32_t iters) {
    Test *t = newTest(name, [NSString stringWithFormat:@"%d dispatches", L]);
    NSArray *B[2]; for (int s = 0; s < 2; s++) B[s] = @[mkbuf(N * 4, s), mkbuf(N * 4, s)];
    NSArray *B0 = B[0], *B1 = B[1];
    uint64_t *po = calloc(L, 8); NSMutableArray *T = [NSMutableArray array];
    for (int s = 0; s < L; s++) {
        po[s] = pslot(N, iters, s + 1, 0, 0, 0);
        [T addObject:tab(@[A(B1[s & 1], 0), A(B1[(s + 1) & 1], 0), A(PB, po[s])], nil)];
    }
    uint32_t *init = malloc(N * 4), *ref = malloc(N * 4), *tmp = malloc(N * 4);
    for (uint32_t i = 0; i < N; i++) init[i] = i * 2654435761u ^ 0x9e3779b9u;
    memcpy(ref, init, N * 4);
    for (int st = 0; st < 2 * L; st++) {
        uint32_t salt = st % L + 1; uint32_t *in = ref, *out = tmp;
        dispatch_apply(64, DISPATCH_APPLY_AUTO, ^(size_t c) {
            for (uint32_t i = (uint32_t)(c * N / 64); i < (uint32_t)((c + 1) * N / 64); i++) out[i] = mixc(in[(i * 7u + 13u) % N] ^ salt, iters) + in[i];
        });
        uint32_t *x = ref; ref = tmp; tmp = x;
    }
    t.reset = ^(int set) { NSArray *b = set ? B1 : B0; memcpy([b[0] contents], init, N * 4); memset([b[1] contents], 0, N * 4); };
    t.verify = ^BOOL(int set) { NSArray *b = set ? B1 : B0; return memcmp([b[0] contents], ref, N * 4) == 0; };
    MTLSize grid = MTLSizeMake(N, 1, 1), tg = MTLSizeMake(64, 1, 1);
    void (^cs)(id<MTLComputeCommandEncoder>, int, int) = ^(id<MTLComputeCommandEncoder> e, int set, int s) {
        NSArray *b = set ? B1 : B0;
        [e setComputePipelineState:PS_step]; [e setBuffer:b[s & 1] offset:0 atIndex:0]; [e setBuffer:b[(s + 1) & 1] offset:0 atIndex:1];
        [e setBuffer:PB offset:po[s] atIndex:2]; [e dispatchThreads:grid threadsPerThreadgroup:tg];
    };
    void (^ms)(id<MTL4ComputeCommandEncoder>, int) = ^(id<MTL4ComputeCommandEncoder> e, int s) {
        [e setComputePipelineState:PS_step]; [e setArgumentTable:T[s]]; [e dispatchThreads:grid threadsPerThreadgroup:tg];
    };
    id<MTLFence> F = [D newFence];
    // classic
    CA(t, @"tracked, 1 serial encoder (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
        for (int i = 0; i < reps * L; i++) cs(e, 0, i % L);
        [e endEncoding]; });
    CA(t, @"tracked, encoder per dispatch (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) { id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder]; cs(e, 0, i % L); [e endEncoding]; } });
    CA(t, @"untracked, 1 serial encoder", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
        for (int i = 0; i < reps * L; i++) cs(e, 1, i % L);
        [e endEncoding]; });
    CA(t, @"untracked, concurrent + memoryBarrierWithScope:Buffers", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoderWithDispatchType:MTLDispatchTypeConcurrent];
        for (int i = 0; i < reps * L; i++) { if (i) [e memoryBarrierWithScope:MTLBarrierScopeBuffers]; cs(e, 1, i % L); }
        [e endEncoding]; });
    CA(t, @"untracked, concurrent + memoryBarrierWithResources", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoderWithDispatchType:MTLDispatchTypeConcurrent];
        __unsafe_unretained id<MTLResource> rr[2] = { B1[0], B1[1] };
        for (int i = 0; i < reps * L; i++) { if (i) [e memoryBarrierWithResources:rr count:2]; cs(e, 1, i % L); }
        [e endEncoding]; });
    CA(t, @"untracked, encoder per dispatch + MTLFence", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) {
            id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
            if (i) [e waitForFence:F]; cs(e, 1, i % L); [e updateFence:F]; [e endEncoding];
        } });
    CA(t, @"untracked, concurrent, no barrier [floor]", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoderWithDispatchType:MTLDispatchTypeConcurrent];
        for (int i = 0; i < reps * L; i++) cs(e, 1, i % L);
        [e endEncoding]; });
    CA(t, @"untracked, encoder per dispatch, no sync [floor]", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) { id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder]; cs(e, 1, i % L); [e endEncoding]; } });
    // MTL4
    MTLStages encAfter[3] = { MTLStageDispatch, MTLStageDispatch | MTLStageBlit, MTLStageAll };
    MTLStages encBefore[3] = { MTLStageDispatch, MTLStageDispatch, MTLStageAll };
    NSString *encName[3] = { @"1 encoder + encoder barrier Dispatch->Dispatch", @"1 encoder + encoder barrier Dispatch|Blit->Dispatch (M4DX app_continue)",
                             @"1 encoder + encoder barrier All->All" };
    for (int k = 0; k < 3; k++) {
        MTLStages af = encAfter[k], bf = encBefore[k];
        MA(t, encName[k], YES, ^(id<MTL4CommandBuffer> cb, int reps) {
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            for (int i = 0; i < reps * L; i++) { if (i) [e barrierAfterEncoderStages:af beforeEncoderStages:bf visibilityOptions:DEV]; ms(e, i % L); }
            [e endEncoding]; });
    }
    MA(t, @"1 encoder + encoder barrier + queue barrier (M4DX after a UAV barrier)", YES, ^(id<MTL4CommandBuffer> cb, int reps) {
        id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
        for (int i = 0; i < reps * L; i++) {
            if (i) {
                [e barrierAfterEncoderStages:MTLStageDispatch | MTLStageBlit beforeEncoderStages:MTLStageDispatch visibilityOptions:DEV];
                [e barrierAfterQueueStages:SHADERS beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:DEV];
            }
            ms(e, i % L);
        }
        [e endEncoding]; });
    MA(t, @"encoder per dispatch + queue barrier (consumer)", YES, ^(id<MTL4CommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) {
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            if (i) [e barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:DEV];
            ms(e, i % L); [e endEncoding];
        } });
    MA(t, @"encoder per dispatch + producer barrier", YES, ^(id<MTL4CommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) {
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            ms(e, i % L); [e barrierAfterStages:MTLStageDispatch beforeQueueStages:MTLStageDispatch visibilityOptions:DEV]; [e endEncoding];
        } });
    MA(t, @"encoder per dispatch + MTL4 fence", YES, ^(id<MTL4CommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) {
            id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
            if (i) [e waitForFence:F beforeEncoderStages:MTLStageDispatch];
            ms(e, i % L); [e updateFence:F afterEncoderStages:MTLStageDispatch]; [e endEncoding];
        } });
    MA(t, @"1 encoder, no barrier [floor]", NO, ^(id<MTL4CommandBuffer> cb, int reps) {
        id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
        for (int i = 0; i < reps * L; i++) ms(e, i % L);
        [e endEncoding]; });
    MA(t, @"encoder per dispatch, no sync [floor]", NO, ^(id<MTL4CommandBuffer> cb, int reps) {
        for (int i = 0; i < reps * L; i++) { id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder]; ms(e, i % L); [e endEncoding]; } });
    return t;
}

// ---------------------------------------------------------------- rr: render -> render (sample the previous target)
static Test *testRR(void) {
    const int L = 8, W = 1920, H = 1080; const uint32_t iters = 8;
    Test *t = newTest(@"rr", @"8 passes");
    NSArray *T0 = @[mktex(W, H, 0), mktex(W, H, 0)], *T1 = @[mktex(W, H, 1), mktex(W, H, 1)];
    uint64_t *po = calloc(L, 8); NSMutableArray *tabs = [NSMutableArray array];
    for (int s = 0; s < L; s++) { po[s] = pslot(W * H, iters, s + 1, W, H, 0); [tabs addObject:tab(@[A(PB, po[s])], @[T1[s & 1]])]; }
    size_t n = (size_t)W * H;
    uint32_t *init = malloc(n * 4), *zero = calloc(n, 4), *ref = malloc(n * 4), *tmp = malloc(n * 4);
    for (size_t i = 0; i < n; i++) init[i] = (uint32_t)i * 2246822519u ^ 0x85ebca6bu;
    memcpy(ref, init, n * 4);
    for (int st = 0; st < 2 * L; st++) {
        uint32_t salt = st % L + 1; uint32_t *in = ref, *out = tmp;
        dispatch_apply(H, DISPATCH_APPLY_AUTO, ^(size_t y) {
            for (uint32_t x = 0; x < (uint32_t)W; x++) {
                uint32_t sx = (x * 7u + 13u) % W, sy = ((uint32_t)y * 5u + 3u) % H;
                out[y * W + x] = mixc(in[sy * W + sx] ^ salt, iters) + in[y * W + x];
            }
        });
        uint32_t *x = ref; ref = tmp; tmp = x;
    }
    t.reset = ^(int set) { NSArray *tt = set ? T1 : T0; texUpload(tt[0], init); texUpload(tt[1], zero); };
    t.verify = ^BOOL(int set) { NSArray *tt = set ? T1 : T0; return texEquals(tt[0], ref); };
    // Pass s writes target (s+1)&1 and reads s&1. Every pixel is written: load DontCare.
    MTLRenderPassDescriptor *cd[2][2]; MTL4RenderPassDescriptor *md[2];
    for (int set = 0; set < 2; set++) for (int k = 0; k < 2; k++) {
        MTLRenderPassDescriptor *d = [MTLRenderPassDescriptor renderPassDescriptor];
        d.colorAttachments[0].texture = (set ? T1 : T0)[k]; d.colorAttachments[0].loadAction = MTLLoadActionDontCare; d.colorAttachments[0].storeAction = MTLStoreActionStore;
        cd[set][k] = d;
    }
    for (int k = 0; k < 2; k++) {
        MTL4RenderPassDescriptor *d = [MTL4RenderPassDescriptor new];
        d.colorAttachments[0].texture = T1[k]; d.colorAttachments[0].loadAction = MTLLoadActionDontCare; d.colorAttachments[0].storeAction = MTLStoreActionStore;
        d.renderTargetWidth = W; d.renderTargetHeight = H; md[k] = d;
    }
    MTLRenderPassDescriptor *cd00 = cd[0][0], *cd01 = cd[0][1], *cd10 = cd[1][0], *cd11 = cd[1][1];
    MTL4RenderPassDescriptor *md0 = md[0], *md1 = md[1];
    id<MTLFence> F = [D newFence];
    // classic modes: 0 tracked, 1 fence before Fragment, 2 fence before Vertex, 3 none
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        int set = mode == 0 ? 0 : 1; NSArray *tt = set ? T1 : T0;
        for (int i = 0; i < reps * L; i++) {
            int s = i % L; int tgt = (s + 1) & 1;
            MTLRenderPassDescriptor *d = set ? (tgt ? cd11 : cd10) : (tgt ? cd01 : cd00);
            id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:d];
            if (i && mode == 1) [e waitForFence:F beforeStages:MTLRenderStageFragment];
            if (i && mode == 2) [e waitForFence:F beforeStages:MTLRenderStageVertex];
            [e setRenderPipelineState:PR_rr]; [e setFragmentTexture:tt[s & 1] atIndex:0]; [e setFragmentBuffer:PB offset:po[s] atIndex:0];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (mode == 1 || mode == 2) [e updateFence:F afterStages:MTLRenderStageFragment];
            [e endEncoding];
        }
    };
    CA(t, @"tracked (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 0, reps); });
    CA(t, @"untracked + MTLFence (wait before Fragment)", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 1, reps); });
    CA(t, @"untracked + MTLFence (wait before Vertex)", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 2, reps); });
    CA(t, @"untracked, no sync [floor]", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 3, reps); });
    // MTL4 modes: 0 queue F->F, 1 queue F->V|F, 2 M4DX (queue F->F + producer V|F->F), 3 producer only, 4 fence, 5 none
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        for (int i = 0; i < reps * L; i++) {
            int s = i % L;
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:((s + 1) & 1) ? md1 : md0];
            if (i && (mode == 0 || mode == 2)) [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:DEV];
            if (i && mode == 1) [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageVertex | MTLStageFragment visibilityOptions:DEV];
            if (i && mode == 4) [e waitForFence:F beforeEncoderStages:MTLStageFragment];
            [e setRenderPipelineState:PR_rr]; [e setArgumentTable:tabs[s] atStages:MTLRenderStageFragment];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (mode == 2) [e barrierAfterStages:MTLStageVertex | MTLStageFragment beforeQueueStages:MTLStageFragment visibilityOptions:DEV];
            if (mode == 3) [e barrierAfterStages:MTLStageFragment beforeQueueStages:MTLStageFragment visibilityOptions:DEV];
            if (mode == 4) [e updateFence:F afterEncoderStages:MTLStageFragment];
            [e endEncoding];
        }
    };
    NSString *mn[6] = { @"queue barrier Fragment->Fragment (consumer)", @"queue barrier Fragment->Vertex|Fragment (consumer)",
                        @"M4DX: consumer F->F + producer V|F->F", @"producer barrier F->F only", @"MTL4 fence (Fragment)", @"no sync [floor]" };
    for (int k = 0; k < 6; k++) { int mode = k; MA(t, mn[k], k != 5, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, mode, reps); }); }
    return t;
}

// ---------------------------------------------------------------- rcv / rcf: render <-> compute
static Test *testRC(BOOL vtx) {
    const int K = 4, W = 1024, NC = 4096; const uint32_t itc = 16, itr = 4, iv = 4;
    Test *t = newTest(vtx ? @"rcv" : @"rcf", @"4 rounds (compute+render)");
    id<MTLTexture> TX[2] = { mktex(W, W, 0), mktex(W, W, 1) };
    id<MTLBuffer> CB[2] = { mkbuf(NC * 4, 0), mkbuf(NC * 4, 1) };
    id<MTLTexture> TX0 = TX[0], TX1 = TX[1]; id<MTLBuffer> CB0 = CB[0], CB1 = CB[1];
    uint64_t *pc = calloc(K, 8), *pr = calloc(K, 8); NSMutableArray *tc = [NSMutableArray array], *tr = [NSMutableArray array];
    for (int r = 0; r < K; r++) {
        pc[r] = pslot(NC, itc, 2 * r + 1, W, W, 0); pr[r] = pslot(NC, itr, 2 * r + 2, W, W, iv);
        [tc addObject:tab(@[A(CB1, 0), A(PB, pc[r])], @[TX1])];
        [tr addObject:tab(@[A(CB1, 0), A(PB, pr[r])], nil)];
    }
    size_t n = (size_t)W * W;
    uint32_t *init = malloc(n * 4), *ref = malloc(n * 4), *cref = malloc(NC * 4);
    for (size_t i = 0; i < n; i++) init[i] = (uint32_t)i * 3266489917u ^ 0x27d4eb2fu;
    memcpy(ref, init, n * 4);
    for (int st = 0; st < 2 * K; st++) {
        int r = st % K; uint32_t sc = 2 * r + 1, sr = 2 * r + 2, cs = W / 64;
        for (uint32_t i = 0; i < (uint32_t)NC; i++) {
            uint32_t j = (i * 37u + 11u) % NC, cx = j % 64, cy = j / 64, x = sc;
            for (uint32_t k = 0; k < 4; k++) x = mixc(x ^ ref[(cy * cs + k * 2 + 2) * W + cx * cs + k * 3 + 1], itc);
            cref[i] = x;
        }
        uint32_t *rf = ref, *cr = cref;
        dispatch_apply(W, DISPATCH_APPLY_AUTO, ^(size_t y) {
            for (uint32_t x = 0; x < (uint32_t)W; x++) {
                uint32_t v = mixc(cr[(y / cs) * 64 + x / cs] ^ sr, iv);
                rf[y * W + x] = mixc(v ^ ((x << 16) | (uint32_t)y), itr);
            }
        });
    }
    t.reset = ^(int set) { texUpload(set ? TX1 : TX0, init); memset([(set ? CB1 : CB0) contents], 0, NC * 4); };
    t.verify = ^BOOL(int set) { return texEquals(set ? TX1 : TX0, ref) && memcmp([(set ? CB1 : CB0) contents], cref, NC * 4) == 0; };
    MTLRenderPassDescriptor *cd[2]; for (int s = 0; s < 2; s++) {
        cd[s] = [MTLRenderPassDescriptor renderPassDescriptor];
        cd[s].colorAttachments[0].texture = TX[s]; cd[s].colorAttachments[0].loadAction = MTLLoadActionDontCare; cd[s].colorAttachments[0].storeAction = MTLStoreActionStore;
    }
    MTLRenderPassDescriptor *cd0 = cd[0], *cd1 = cd[1];
    MTL4RenderPassDescriptor *md = [MTL4RenderPassDescriptor new];
    md.colorAttachments[0].texture = TX1; md.colorAttachments[0].loadAction = MTLLoadActionDontCare; md.colorAttachments[0].storeAction = MTLStoreActionStore;
    md.renderTargetWidth = W; md.renderTargetHeight = W;
    id<MTLRenderPipelineState> pso = vtx ? PR_gv : PR_gf;
    MTLRenderStages cons3 = vtx ? MTLRenderStageVertex : MTLRenderStageFragment;
    // What the render pass's consumers need: the buffer at Vertex (rcv) or Fragment (rcf); the target write
    // (fragment) after the dispatch read it (WAR).
    MTLStages cons4 = vtx ? (MTLStageVertex | MTLStageFragment) : MTLStageFragment;
    id<MTLFence> F = [D newFence];
    // classic modes: 0 tracked, 1 fence (narrow stage), 2 fence before Vertex, 3 none
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        int set = mode == 0 ? 0 : 1; id<MTLTexture> tx = set ? TX1 : TX0; id<MTLBuffer> cbuf = set ? CB1 : CB0;
        for (int i = 0; i < reps * K; i++) {
            int r = i % K;
            id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
            if (i && (mode == 1 || mode == 2)) [ce waitForFence:F];
            [ce setComputePipelineState:PS_rc]; [ce setTexture:tx atIndex:0]; [ce setBuffer:cbuf offset:0 atIndex:0]; [ce setBuffer:PB offset:pc[r] atIndex:1];
            [ce dispatchThreads:MTLSizeMake(NC, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (mode == 1 || mode == 2) [ce updateFence:F];
            [ce endEncoding];
            id<MTLRenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:set ? cd1 : cd0];
            if (mode == 1) [re waitForFence:F beforeStages:cons3];
            if (mode == 2) [re waitForFence:F beforeStages:MTLRenderStageVertex];
            [re setRenderPipelineState:pso];
            if (vtx) { [re setVertexBuffer:cbuf offset:0 atIndex:0]; [re setVertexBuffer:PB offset:pr[r] atIndex:1]; }
            else [re setFragmentBuffer:cbuf offset:0 atIndex:0];
            [re setFragmentBuffer:PB offset:pr[r] atIndex:1];
            [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:4096];
            if (mode == 1 || mode == 2) [re updateFence:F afterStages:MTLRenderStageFragment];
            [re endEncoding];
        }
    };
    CA(t, @"tracked (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 0, reps); });
    CA(t, vtx ? @"untracked + MTLFence (render waits before Vertex)" : @"untracked + MTLFence (render waits before Fragment)", 1, YES,
       ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 1, reps); });
    if (!vtx) CA(t, @"untracked + MTLFence (render waits before Vertex)", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 2, reps); });
    CA(t, @"untracked, no sync [floor]", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 3, reps); });
    // MTL4 modes: 0 consumer queue barriers (narrow), 1 consumer All->All, 2 M4DX consumer+producer, 3 producer only, 4 fence, 5 none
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        for (int i = 0; i < reps * K; i++) {
            int r = i % K;
            id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
            if (i && (mode == 0 || mode == 2)) [ce barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageDispatch visibilityOptions:DEV];
            if (i && mode == 1) [ce barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:DEV];
            if (i && mode == 4) [ce waitForFence:F beforeEncoderStages:MTLStageDispatch];
            [ce setComputePipelineState:PS_rc]; [ce setArgumentTable:tc[r]];
            [ce dispatchThreads:MTLSizeMake(NC, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (mode == 2 || mode == 3) [ce barrierAfterStages:MTLStageDispatch beforeQueueStages:cons4 visibilityOptions:DEV];
            if (mode == 4) [ce updateFence:F afterEncoderStages:MTLStageDispatch];
            [ce endEncoding];
            id<MTL4RenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:md];
            if (mode == 0 || mode == 2) [re barrierAfterQueueStages:MTLStageDispatch beforeStages:cons4 visibilityOptions:DEV];
            if (mode == 1) [re barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:DEV];
            if (mode == 4) [re waitForFence:F beforeEncoderStages:cons4];
            [re setRenderPipelineState:pso]; [re setArgumentTable:tr[r] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:4096];
            if (mode == 2 || mode == 3) [re barrierAfterStages:MTLStageVertex | MTLStageFragment beforeQueueStages:MTLStageDispatch visibilityOptions:DEV];
            if (mode == 4) [re updateFence:F afterEncoderStages:MTLStageFragment];
            [re endEncoding];
        }
    };
    NSString *mn[6] = { vtx ? @"queue barriers (consumer; render waits Vertex|Fragment)" : @"queue barriers (consumer; render waits Fragment)",
                        @"queue barriers All->All (consumer)", @"M4DX: consumer + producer barriers", @"producer barriers only",
                        @"MTL4 fences", @"no sync [floor]" };
    for (int k = 0; k < 6; k++) { int mode = k; MA(t, mn[k], k != 5, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, mode, reps); }); }
    return t;
}

// ---------------------------------------------------------------- ip: draw -> draw inside one render pass (F->F)
static Test *testIP(void) {
    const int K = 16, W = 512; const uint32_t N = W * W, iters = 8;
    Test *t = newTest(@"ip", @"16 draws");
    NSArray *B0 = @[mkbuf(N * 4, 0), mkbuf(N * 4, 0)], *B1 = @[mkbuf(N * 4, 1), mkbuf(N * 4, 1)];
    id<MTLTexture> RT0 = mktex(W, W, 0), RT1 = mktex(W, W, 1);
    uint64_t *po = calloc(K, 8); NSMutableArray *tabs = [NSMutableArray array];
    for (int s = 0; s < K; s++) { po[s] = pslot(N, iters, s + 1, W, W, 0); [tabs addObject:tab(@[A(B1[s & 1], 0), A(B1[(s + 1) & 1], 0), A(PB, po[s])], nil)]; }
    uint32_t *init = malloc(N * 4), *ref = malloc(N * 4), *tmp = malloc(N * 4);
    for (uint32_t i = 0; i < N; i++) init[i] = i * 2654435761u ^ 0x1b873593u;
    memcpy(ref, init, N * 4);
    for (int st = 0; st < 2 * K; st++) {
        uint32_t salt = st % K + 1;
        for (uint32_t i = 0; i < N; i++) tmp[i] = mixc(ref[(i * 7u + 13u) % N] ^ salt, iters) + ref[i];
        uint32_t *x = ref; ref = tmp; tmp = x;
    }
    t.reset = ^(int set) { NSArray *b = set ? B1 : B0; memcpy([b[0] contents], init, N * 4); memset([b[1] contents], 0, N * 4); };
    t.verify = ^BOOL(int set) { NSArray *b = set ? B1 : B0; return memcmp([b[0] contents], ref, N * 4) == 0; };
    MTLRenderPassDescriptor *cd[2]; MTL4RenderPassDescriptor *md;
    for (int s = 0; s < 2; s++) {
        cd[s] = [MTLRenderPassDescriptor renderPassDescriptor];
        cd[s].colorAttachments[0].texture = s ? RT1 : RT0; cd[s].colorAttachments[0].loadAction = MTLLoadActionLoad; cd[s].colorAttachments[0].storeAction = MTLStoreActionStore;
    }
    md = [MTL4RenderPassDescriptor new];
    md.colorAttachments[0].texture = RT1; md.colorAttachments[0].loadAction = MTLLoadActionLoad; md.colorAttachments[0].storeAction = MTLStoreActionStore;
    md.renderTargetWidth = W; md.renderTargetHeight = W;
    MTLRenderPassDescriptor *cd0 = cd[0], *cd1 = cd[1];
    id<MTLFence> F = [D newFence];
    void (^cdraw)(id<MTLRenderCommandEncoder>, NSArray *, int) = ^(id<MTLRenderCommandEncoder> e, NSArray *b, int s) {
        [e setFragmentBuffer:b[s & 1] offset:0 atIndex:0]; [e setFragmentBuffer:b[(s + 1) & 1] offset:0 atIndex:1]; [e setFragmentBuffer:PB offset:po[s] atIndex:2];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    };
    // classic modes: 0 memoryBarrierWithScope, 1 memoryBarrierWithResources, 2 none (one pass); 3 tracked pass per draw, 4 fence pass per draw
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        int set = mode == 3 ? 0 : 1; NSArray *b = set ? B1 : B0;
        if (mode <= 2) {
            id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:cd1];
            [e setRenderPipelineState:PR_ip];
            __unsafe_unretained id<MTLResource> rr[2] = { B1[0], B1[1] };
            for (int i = 0; i < reps * K; i++) {
                if (i && mode == 0) [e memoryBarrierWithScope:MTLBarrierScopeBuffers afterStages:MTLRenderStageFragment beforeStages:MTLRenderStageFragment];
                if (i && mode == 1) [e memoryBarrierWithResources:rr count:2 afterStages:MTLRenderStageFragment beforeStages:MTLRenderStageFragment];
                cdraw(e, b, i % K);
            }
            [e endEncoding];
        } else {
            for (int i = 0; i < reps * K; i++) {
                id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:set ? cd1 : cd0];
                if (i && mode == 4) [e waitForFence:F beforeStages:MTLRenderStageFragment];
                [e setRenderPipelineState:PR_ip]; cdraw(e, b, i % K);
                if (mode == 4) [e updateFence:F afterStages:MTLRenderStageFragment];
                [e endEncoding];
            }
        }
    };
    CA(t, @"1 pass + memoryBarrierWithScope:Buffers F->F", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 0, reps); });
    CA(t, @"1 pass + memoryBarrierWithResources F->F", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 1, reps); });
    CA(t, @"tracked, pass per draw (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 3, reps); });
    CA(t, @"untracked, pass per draw + MTLFence F->F", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 4, reps); });
    CA(t, @"1 pass, no barrier [floor]", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 2, reps); });
    // MTL4 modes: 0 enc F->F, 1 enc V|F->V|F, 2 enc All->All, 3 M4DX in_pass (queue F->F + enc F->F), 4 none, 5 pass per draw + queue F->F
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        MTLRenderStages st = MTLRenderStageFragment;
        if (mode <= 4) {
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:md];
            [e setRenderPipelineState:PR_ip];
            for (int i = 0; i < reps * K; i++) {
                if (i && mode == 0) [e barrierAfterEncoderStages:MTLStageFragment beforeEncoderStages:MTLStageFragment visibilityOptions:DEV];
                if (i && mode == 1) [e barrierAfterEncoderStages:MTLStageVertex | MTLStageFragment beforeEncoderStages:MTLStageVertex | MTLStageFragment visibilityOptions:DEV];
                if (i && mode == 2) [e barrierAfterEncoderStages:MTLStageAll beforeEncoderStages:MTLStageAll visibilityOptions:DEV];
                if (i && mode == 3) {
                    [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:DEV];
                    [e barrierAfterEncoderStages:MTLStageFragment beforeEncoderStages:MTLStageFragment visibilityOptions:DEV];
                }
                [e setArgumentTable:tabs[i % K] atStages:st];
                [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            }
            [e endEncoding];
        } else {
            for (int i = 0; i < reps * K; i++) {
                id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:md];
                if (i) [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:DEV];
                [e setRenderPipelineState:PR_ip]; [e setArgumentTable:tabs[i % K] atStages:st];
                [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                [e endEncoding];
            }
        }
    };
    NSString *mn[6] = { @"1 pass + encoder barrier Fragment->Fragment", @"1 pass + encoder barrier Vertex|Fragment->Vertex|Fragment",
                        @"1 pass + encoder barrier All->All", @"1 pass + M4DX in_pass (queue F->F + encoder F->F)",
                        @"1 pass, no barrier [floor]", @"pass per draw + queue barrier F->F" };
    for (int k = 0; k < 6; k++) { int mode = k; MA(t, mn[k], k != 4, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, mode, reps); }); }
    return t;
}

// ---------------------------------------------------------------- bl: dependent buffer copies
static Test *testBL(void) {
    const int L = 32; const size_t SZ = 4 << 20;
    Test *t = newTest(@"bl", @"32 copies");
    NSArray *B0 = @[mkbuf(SZ, 0), mkbuf(SZ, 0)], *B1 = @[mkbuf(SZ, 1), mkbuf(SZ, 1)];
    uint8_t *init = malloc(SZ), *r0 = malloc(SZ), *r1 = calloc(SZ, 1);
    for (size_t i = 0; i < SZ / 4; i++) ((uint32_t *)init)[i] = (uint32_t)i * 2654435761u;
    memcpy(r0, init, SZ);
    for (int st = 0; st < 2 * L; st++) {
        int s = st % L; size_t d = 256 * (s % 7 + 1); uint8_t *src = st & 1 ? r1 : r0, *dst = st & 1 ? r0 : r1;
        memcpy(dst + d, src, SZ - d);
    }
    t.reset = ^(int set) { NSArray *b = set ? B1 : B0; memcpy([b[0] contents], init, SZ); memset([b[1] contents], 0, SZ); };
    t.verify = ^BOOL(int set) { NSArray *b = set ? B1 : B0; return !memcmp([b[0] contents], r0, SZ) && !memcmp([b[1] contents], r1, SZ); };
    id<MTLFence> F = [D newFence];
    // classic modes: 0 tracked 1 blit encoder, 1 untracked 1 blit encoder, 2 tracked encoder per copy, 3 untracked encoder per copy + fence
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        NSArray *b = (mode == 0 || mode == 2) ? B0 : B1;
        id<MTLBlitCommandEncoder> e = nil;
        for (int i = 0; i < reps * L; i++) {
            int s = i % L; size_t d = 256 * (s % 7 + 1);
            if (!e || mode >= 2) {
                if (e) { if (mode == 3) [e updateFence:F]; [e endEncoding]; }
                e = [cb blitCommandEncoder];
                if (i && mode == 3) [e waitForFence:F];
            }
            [e copyFromBuffer:b[i & 1] sourceOffset:0 toBuffer:b[(i + 1) & 1] destinationOffset:d size:SZ - d];
        }
        if (mode == 3) [e updateFence:F];
        [e endEncoding];
    };
    CA(t, @"tracked, 1 blit encoder (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 0, reps); });
    CA(t, @"untracked, 1 blit encoder (no explicit sync)", 1, NO, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 1, reps); });
    CA(t, @"tracked, blit encoder per copy (automatic)", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 2, reps); });
    CA(t, @"untracked, blit encoder per copy + MTLFence", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 3, reps); });
    // MTL4 modes: 0 enc Blit->Blit, 1 M4DX transfer_continue (enc D|B->D|B + queue All->All), 2 encoder per copy + queue Blit->Blit, 3 none
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        id<MTL4ComputeCommandEncoder> e = nil;
        for (int i = 0; i < reps * L; i++) {
            int s = i % L; size_t d = 256 * (s % 7 + 1);
            if (!e || mode == 2) {
                if (e) [e endEncoding];
                e = [cb computeCommandEncoder];
                if (i && mode == 2) [e barrierAfterQueueStages:MTLStageBlit beforeStages:MTLStageBlit visibilityOptions:DEV];
            } else if (mode == 0) [e barrierAfterEncoderStages:MTLStageBlit beforeEncoderStages:MTLStageBlit visibilityOptions:DEV];
            else if (mode == 1) {
                [e barrierAfterEncoderStages:MTLStageDispatch | MTLStageBlit beforeEncoderStages:MTLStageDispatch | MTLStageBlit visibilityOptions:DEV];
                [e barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:DEV];
            }
            [e copyFromBuffer:B1[i & 1] sourceOffset:0 toBuffer:B1[(i + 1) & 1] destinationOffset:d size:SZ - d];
        }
        [e endEncoding];
    };
    NSString *mn[4] = { @"1 encoder + encoder barrier Blit->Blit", @"1 encoder + M4DX transfer_continue (enc D|B->D|B + queue All->All)",
                        @"encoder per copy + queue barrier Blit->Blit", @"1 encoder, no barrier [floor]" };
    for (int k = 0; k < 4; k++) { int mode = k; MA(t, mn[k], k != 3, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, mode, reps); }); }
    return t;
}

// ---------------------------------------------------------------- ov: independent narrow dispatches
static Test *testOV(void) {
    const int K = 16, NT = 256; const uint32_t iters = 16384;
    Test *t = newTest(@"ov", @"16 independent dispatches");
    NSMutableArray *O0 = [NSMutableArray array], *O1 = [NSMutableArray array];
    for (int k = 0; k < K; k++) { [O0 addObject:mkbuf(NT * 4, 0)]; [O1 addObject:mkbuf(NT * 4, 1)]; }
    uint64_t *po = calloc(K, 8); NSMutableArray *tabs = [NSMutableArray array];
    for (int k = 0; k < K; k++) { po[k] = pslot(NT, iters, k + 1, 0, 0, 0); [tabs addObject:tab(@[A(O1[k], 0), A(PB, po[k])], nil)]; }
    uint32_t *ref = malloc(K * NT * 4);
    for (int k = 0; k < K; k++) for (uint32_t i = 0; i < (uint32_t)NT; i++) ref[k * NT + i] = mixc(i ^ (k + 1), iters);
    t.reset = ^(int set) { for (id<MTLBuffer> b in set ? O1 : O0) memset(b.contents, 0, NT * 4); };
    t.verify = ^BOOL(int set) { NSArray *o = set ? O1 : O0; for (int k = 0; k < K; k++) if (memcmp([o[k] contents], ref + k * NT, NT * 4)) return NO; return YES; };
    MTLSize grid = MTLSizeMake(NT, 1, 1), tg = MTLSizeMake(64, 1, 1);
    // classic modes: 0 tracked serial 1 enc, 1 untracked serial 1 enc, 2 untracked concurrent 1 enc, 3 untracked enc per dispatch, 4 tracked enc per dispatch
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        NSArray *o = (mode == 0 || mode == 4) ? O0 : O1;
        id<MTLComputeCommandEncoder> e = nil;
        for (int i = 0; i < reps * K; i++) {
            int k = i % K;
            if (!e || mode >= 3) {
                if (e) [e endEncoding];
                e = mode == 2 ? [cb computeCommandEncoderWithDispatchType:MTLDispatchTypeConcurrent] : [cb computeCommandEncoder];
            }
            [e setComputePipelineState:PS_ind]; [e setBuffer:o[k] offset:0 atIndex:0]; [e setBuffer:PB offset:po[k] atIndex:1];
            [e dispatchThreads:grid threadsPerThreadgroup:tg];
        }
        [e endEncoding];
    };
    NSString *cn[5] = { @"tracked, 1 serial encoder", @"untracked, 1 serial encoder", @"untracked, 1 concurrent encoder",
                        @"untracked, encoder per dispatch", @"tracked, encoder per dispatch" };
    for (int k = 0; k < 5; k++) { int mode = k; CA(t, cn[k], (k == 0 || k == 4) ? 0 : 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, mode, reps); }); }
    // MTL4 modes: 0 1 enc none, 1 enc per dispatch none, 2 1 enc + encoder barriers (serial reference), 3 enc per dispatch + queue barrier (serial)
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        id<MTL4ComputeCommandEncoder> e = nil;
        for (int i = 0; i < reps * K; i++) {
            int k = i % K;
            if (!e || mode == 1 || mode == 3) {
                if (e) [e endEncoding];
                e = [cb computeCommandEncoder];
                if (i && mode == 3) [e barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:DEV];
            } else if (mode == 2) [e barrierAfterEncoderStages:MTLStageDispatch beforeEncoderStages:MTLStageDispatch visibilityOptions:DEV];
            [e setComputePipelineState:PS_ind]; [e setArgumentTable:tabs[k]]; [e dispatchThreads:grid threadsPerThreadgroup:tg];
        }
        [e endEncoding];
    };
    NSString *mn[4] = { @"1 encoder, no barrier", @"encoder per dispatch, no barrier", @"1 encoder + encoder barriers (serial ref)",
                        @"encoder per dispatch + queue barrier (serial ref)" };
    for (int k = 0; k < 4; k++) { int mode = k; MA(t, mn[k], YES, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, mode, reps); }); }
    return t;
}

// ---------------------------------------------------------------- ovrc: independent render pass + narrow dispatch
static Test *testOVRC(void) {
    const int W = 1024, NT = 256; const uint32_t itr = 48, itc = 32768;
    Test *t = newTest(@"ovrc", @"pass + dispatch");
    id<MTLTexture> X0 = mktex(W, W, 0), X1 = mktex(W, W, 1);
    id<MTLBuffer> O0 = mkbuf(NT * 4, 0), O1 = mkbuf(NT * 4, 1);
    uint64_t pr = pslot(0, itr, 0, W, W, 0), pc = pslot(NT, itc, 7, 0, 0, 0);
    id<MTL4ArgumentTable> trr = tab(@[A(PB, pr)], nil), tcc = tab(@[A(O1, 0), A(PB, pc)], nil);
    size_t n = (size_t)W * W; uint32_t *rref = malloc(n * 4), *cref = malloc(NT * 4), *zero = calloc(n, 4);
    for (uint32_t y = 0; y < (uint32_t)W; y++) for (uint32_t x = 0; x < (uint32_t)W; x++) rref[y * W + x] = mixc((x << 16) | y, itr);
    for (uint32_t i = 0; i < (uint32_t)NT; i++) cref[i] = mixc(i ^ 7, itc);
    t.reset = ^(int set) { texUpload(set ? X1 : X0, zero); memset([(set ? O1 : O0) contents], 0, NT * 4); };
    t.verify = ^BOOL(int set) { return texEquals(set ? X1 : X0, rref) && !memcmp([(set ? O1 : O0) contents], cref, NT * 4); };
    MTLRenderPassDescriptor *cd[2];
    for (int s = 0; s < 2; s++) {
        cd[s] = [MTLRenderPassDescriptor renderPassDescriptor];
        cd[s].colorAttachments[0].texture = s ? X1 : X0; cd[s].colorAttachments[0].loadAction = MTLLoadActionDontCare; cd[s].colorAttachments[0].storeAction = MTLStoreActionStore;
    }
    MTLRenderPassDescriptor *cd0 = cd[0], *cd1 = cd[1];
    MTL4RenderPassDescriptor *md = [MTL4RenderPassDescriptor new];
    md.colorAttachments[0].texture = X1; md.colorAttachments[0].loadAction = MTLLoadActionDontCare; md.colorAttachments[0].storeAction = MTLStoreActionStore;
    md.renderTargetWidth = W; md.renderTargetHeight = W;
    id<MTLFence> F = [D newFence];
    // classic modes: 0 tracked, 1 untracked none, 2 untracked + fence render->compute (serial ref)
    void (^cenc)(id<MTLCommandBuffer>, int, int) = ^(id<MTLCommandBuffer> cb, int mode, int reps) {
        int set = mode == 0 ? 0 : 1;
        for (int i = 0; i < reps; i++) {
            id<MTLRenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:set ? cd1 : cd0];
            if (i && mode == 2) [re waitForFence:F beforeStages:MTLRenderStageFragment];
            [re setRenderPipelineState:PR_ovr]; [re setFragmentBuffer:PB offset:pr atIndex:0];
            [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (mode == 2) [re updateFence:F afterStages:MTLRenderStageFragment];
            [re endEncoding];
            id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
            if (mode == 2) [ce waitForFence:F];
            [ce setComputePipelineState:PS_ind]; [ce setBuffer:set ? O1 : O0 offset:0 atIndex:0]; [ce setBuffer:PB offset:pc atIndex:1];
            [ce dispatchThreads:MTLSizeMake(NT, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (mode == 2) [ce updateFence:F];
            [ce endEncoding];
        }
    };
    CA(t, @"tracked", 0, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 0, reps); });
    CA(t, @"untracked, no sync", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 1, reps); });
    CA(t, @"untracked + MTLFence chain (serial ref)", 1, YES, ^(id<MTLCommandBuffer> cb, int reps) { cenc(cb, 2, reps); });
    // MTL4 modes: 0 none, 1 queue barriers both ways (serial ref)
    void (^menc)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int mode, int reps) {
        for (int i = 0; i < reps; i++) {
            id<MTL4RenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:md];
            if (i && mode == 1) [re barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageFragment visibilityOptions:DEV];
            [re setRenderPipelineState:PR_ovr]; [re setArgumentTable:trr atStages:MTLRenderStageFragment];
            [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            [re endEncoding];
            id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
            if (mode == 1) [ce barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageDispatch visibilityOptions:DEV];
            [ce setComputePipelineState:PS_ind]; [ce setArgumentTable:tcc];
            [ce dispatchThreads:MTLSizeMake(NT, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            [ce endEncoding];
        }
    };
    MA(t, @"no sync", YES, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, 0, reps); });
    MA(t, @"queue barriers both ways (serial ref)", YES, ^(id<MTL4CommandBuffer> cb, int reps) { menc(cb, 1, reps); });
    return t;
}

// ---------------------------------------------------------------- ev: cross-queue events
// Arm kinds. q: queue of hop h (0 = first, 1 = second); api per queue.
typedef struct { const char *name; int api[2]; int twoq; int sync; int set; int must; } EvArm;  // api: 0 classic, 1 MTL4
enum { EV_NONE, EV_TRACKED, EV_BARRIER, EV_EVENT, EV_SHARED };
static EvArm kEv[] = {
    { "C 1 queue, tracked buffers (automatic)", {0, 0}, 0, EV_TRACKED, 0, 1 },
    { "C 1 queue, MTLEvent signal+wait", {0, 0}, 0, EV_EVENT, 1, 1 },
    { "C 2 queues, MTLEvent", {0, 0}, 1, EV_EVENT, 1, 1 },
    { "C 2 queues, MTLSharedEvent", {0, 0}, 1, EV_SHARED, 1, 1 },
    { "C 1 queue, untracked, no sync [floor]", {0, 0}, 0, EV_NONE, 1, 0 },
    { "M 1 queue, queue barrier", {1, 1}, 0, EV_BARRIER, 1, 1 },
    { "M 1 queue, MTLEvent signal+wait", {1, 1}, 0, EV_EVENT, 1, 1 },
    { "M 2 queues, MTLEvent", {1, 1}, 1, EV_EVENT, 1, 1 },
    { "M 2 queues, MTLSharedEvent", {1, 1}, 1, EV_SHARED, 1, 1 },
    { "M 1 queue, no sync [floor]", {1, 1}, 0, EV_NONE, 1, 0 },
    { "mixed C<->M queues, MTLSharedEvent", {0, 1}, 1, EV_SHARED, 1, 1 },
    { "mixed C<->M queues, MTLEvent", {0, 1}, 1, EV_EVENT, 1, 1 },
};
static void testEV(void) {
    enum { H = 192 }; const uint32_t N = 4096, iters = 16;
    int na = sizeof kEv / sizeof kEv[0];
    NSArray *B0 = @[mkbuf(N * 4, 0), mkbuf(N * 4, 0)], *B1 = @[mkbuf(N * 4, 1), mkbuf(N * 4, 1)];
    [RS commit];
    uint64_t *po = calloc(H, 8); NSMutableArray *tabs = [NSMutableArray array];
    for (int h = 0; h < H; h++) { po[h] = pslot(N, iters, h + 1, 0, 0, 0); [tabs addObject:tab(@[A(B1[h & 1], 0), A(B1[(h + 1) & 1], 0), A(PB, po[h])], nil)]; }
    uint32_t *init = malloc(N * 4), *ref = malloc(N * 4), *tmp = malloc(N * 4);
    for (uint32_t i = 0; i < N; i++) init[i] = i * 2654435761u ^ 0xcc9e2d51u;
    memcpy(ref, init, N * 4);
    for (int h = 0; h < H; h++) {
        for (uint32_t i = 0; i < N; i++) tmp[i] = mixc(ref[(i * 7u + 13u) % N] ^ (h + 1), iters) + ref[i];
        uint32_t *x = ref; ref = tmp; tmp = x;
    }
    id<MTLEvent> ev = [D newEvent]; id<MTLSharedEvent> sev = [D newSharedEvent];
    __block uint64_t evBase = 0, sevBase = 0;
    // One sample: H hops; returns µs per hop over hops 1..H-1 (hop 0 absorbs start-up), MHz, and whether the output is right.
    Meas (^sample)(EvArm *, BOOL, BOOL *) = ^Meas(EvArm *a, BOOL heat, BOOL *ok) {
        NSArray *b = a->set ? B1 : B0;
        memcpy([b[0] contents], init, N * 4); memset([b[1] contents], 0, N * 4);
        id<MTLEvent> e = a->sync == EV_SHARED ? sev : ev; uint64_t base = a->sync == EV_SHARED ? sevBase : evBase;
        id<MTLCommandBuffer> ccb[H]; id<MTL4CommandBuffer> mcb[H];
        for (int h = 0; h < H; h++) {
            int q = a->twoq ? (h & 1) : 0;
            if (a->api[q] == 0) {
                id<MTLCommandBuffer> cb = [(q ? CQ2 : CQ) commandBufferWithUnretainedReferences];
                if (h && (a->sync == EV_EVENT || a->sync == EV_SHARED)) [cb encodeWaitForEvent:e value:base + h];
                id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
                [ce setComputePipelineState:PS_step]; [ce setBuffer:b[h & 1] offset:0 atIndex:0]; [ce setBuffer:b[(h + 1) & 1] offset:0 atIndex:1];
                [ce setBuffer:PB offset:po[h] atIndex:2]; [ce dispatchThreads:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                [ce endEncoding];
                if (a->sync == EV_EVENT || a->sync == EV_SHARED) [cb encodeSignalEvent:e value:base + h + 1];
                ccb[h] = cb; mcb[h] = nil;
            } else {
                [AL[h] reset];
                id<MTL4CommandBuffer> cb = [D newCommandBuffer]; [cb beginCommandBufferWithAllocator:AL[h]];
                id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
                if (h && a->sync == EV_BARRIER) [ce barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:DEV];
                [ce setComputePipelineState:PS_step]; [ce setArgumentTable:tabs[h]];
                [ce dispatchThreads:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                [ce endEncoding]; [cb endCommandBuffer];
                mcb[h] = cb; ccb[h] = nil;
            }
        }
        if (heat) {   // gated like timeArm: hop 0 starts after the heater completed
            if (a->api[0] == 0) {
                uint64_t v = ++gGateC; heatClassic(CQ, gHeatIters, NO, NULL, v);
                id<MTLCommandBuffer> g = [CQ commandBufferWithUnretainedReferences]; [g encodeWaitForEvent:GATE_C value:v]; [g commit];
            } else {
                [AL[H] reset]; heatMTL4(MQ, H); [MQ signalEvent:GATE_M value:++gGateM]; [MQ waitForEvent:GATE_M value:gGateM];
            }
        }
        double mend[H]; double *mp = mend; dispatch_semaphore_t msem = dispatch_semaphore_create(0); __block NSError *merr = nil;
        int nm = 0;
        for (int h = 0; h < H; h++) {
            int q = a->twoq ? (h & 1) : 0;
            if (ccb[h]) { [ccb[h] commit]; continue; }
            id<MTL4CommandQueue> mq = q ? MQ2 : MQ;
            if (h && (a->sync == EV_EVENT || a->sync == EV_SHARED)) [mq waitForEvent:e value:base + h];
            MTL4CommitOptions *o = [MTL4CommitOptions new]; int idx = h;
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { if (fb.error) merr = fb.error; mp[idx] = fb.GPUEndTime; dispatch_semaphore_signal(msem); }];
            id<MTL4CommandBuffer> arr[1] = { mcb[h] }; [mq commit:arr count:1 options:o]; nm++;
            if (a->sync == EV_EVENT || a->sync == EV_SHARED) [mq signalEvent:e value:base + h + 1];
        }
        if (a->sync == EV_SHARED) sevBase += H + 1; else evBase += H + 1;
        // Hop 0 done -> first MHz sample.
        CFDictionaryRef s0 = NULL, s1 = NULL;
        double end[H];
        for (int h = 0; h < H; h++) {
            if (ccb[h]) [ccb[h] waitUntilCompleted]; else dispatch_semaphore_wait(msem, DISPATCH_TIME_FOREVER);
            if (h == 0 && gHaveF) s0 = gpuf_sample(&GF);
        }
        if (gHaveF) s1 = gpuf_sample(&GF);
        if (merr) die("GPU error (MTL4)", merr);
        for (int h = 0; h < H; h++) { if (ccb[h]) { if (ccb[h].error) die("GPU error (classic)", ccb[h].error); end[h] = ccb[h].GPUEndTime; } else end[h] = mend[h]; }
        double last = end[1]; for (int h = 2; h < H; h++) if (end[h] > last) last = end[h];
        Meas m = { (last - end[0]) * 1e6 / (H - 1), 0 };
        if (s0 && s1) { gpuf_delta d; gpuf_diff(s0, s1, &d); double act, top; gpuf_stats(&GF, &d, &act, &m.mhz, &top); }
        if (s0) CFRelease(s0); if (s1) CFRelease(s1);
        if (ok) *ok = memcmp([b[0] contents], ref, N * 4) == 0;
        return m;
    };
    fprintf(stderr, "ev: correctness\n");
    int okv[32]; NSMutableArray *us[32], *mh[32];
    for (int k = 0; k < na; k++) @autoreleasepool {
        BOOL ok = NO; sample(&kEv[k], NO, &ok); okv[k] = ok; us[k] = [NSMutableArray array]; mh[k] = [NSMutableArray array];
        if (!ok) fprintf(stderr, "  %s: %s\n", kEv[k].must ? "MISMATCH" : "wrong result (floor arm, expected possible)", kEv[k].name);
    }
    for (int r = 0; r < gRounds; r++)
        for (int i = 0; i < na; i++) @autoreleasepool {
            int k = r & 1 ? na - 1 - i : i; BOOL ok = NO;
            // Median of 3 back-to-back samples (one is short: ~200 hops).
            Meas m3[3]; double u3[3], h3[3];
            for (int j = 0; j < 3; j++) { m3[j] = sample(&kEv[k], YES, &ok); u3[j] = m3[j].us; h3[j] = m3[j].mhz; }
            Meas m = { median(u3, 3), median(h3, 3) };
            [us[k] addObject:@(m.us)]; [mh[k] addObject:@(m.mhz)];
            const char *api = kEv[k].api[0] != kEv[k].api[1] ? "mixed" : kEv[k].api[0] ? "mtl4" : "classic";
            printf("ev,\"%s\",%s,%d,%d,%d,%d,%d,%.3f,%.0f\n", kEv[k].name, api, kEv[k].set, kEv[k].must, okv[k], H, r, m.us, m.mhz);
            fflush(stdout);
        }
    fprintf(stderr, "\n== ev (µs per hop, %d hops) ==\n", H);
    for (int k = 0; k < na; k++) {
        int n = (int)us[k].count; double u[64], h[64];
        for (int i = 0; i < n; i++) { u[i] = [us[k][i] doubleValue]; h[i] = [mh[k][i] doubleValue]; }
        double mu = median(u, n), mhz = median(h, n);
        fprintf(stderr, "  %-62s ok=%d  %9.2f µs  %5.0f MHz  %8.1f kcyc\n", kEv[k].name, okv[k], mu, mhz, mu * mhz / 1000);
    }
}

// ---------------------------------------------------------------- main
int main(int argc, const char **argv) {
    @autoreleasepool {
        const char *which = "all";
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--rounds") && i + 1 < argc) gRounds = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--target") && i + 1 < argc) gTargetMs = atof(argv[++i]);
            else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatMs = atof(argv[++i]);
            else which = argv[i];
        }
        D = MTLCreateSystemDefaultDevice();
        if (![D supportsFamily:MTLGPUFamilyMetal4]) die("no Metal 4", nil);
        CQ = [D newCommandQueueWithMaxCommandBufferCount:256]; CQ2 = [D newCommandQueueWithMaxCommandBufferCount:256];
        MQ = [D newMTL4CommandQueue]; MQ2 = [D newMTL4CommandQueue];
        NSError *e = nil;
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new]; rd.initialCapacity = 256;
        RS = [D newResidencySetWithDescriptor:rd error:&e]; if (!RS) die("residency set", e);
        [MQ addResidencySet:RS]; [MQ2 addResidencySet:RS];
        AL = [NSMutableArray array]; for (int i = 0; i < 200; i++) [AL addObject:[D newCommandAllocator]];
        LIB = [D newLibraryWithSource:kSrc options:nil error:&e]; if (!LIB) die("shader compile", e);
        PS_step = cps(@"cs_step"); PS_ind = cps(@"cs_ind"); PS_heat = cps(@"cs_heat"); PS_rc = cps(@"cs_rc");
        PR_rr = rps(@"vs_full", @"fs_rr"); PR_ip = rps(@"vs_full", @"fs_ip"); PR_ovr = rps(@"vs_full", @"fs_ovr");
        PR_gv = rps(@"vs_grid_vtx", @"fs_grid_vtx"); PR_gf = rps(@"vs_grid", @"fs_grid_frag");
        PB = [D newBufferWithLength:4 << 20 options:MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked]; [RS addAllocation:PB];
        STG = [D newBufferWithLength:16 << 20 options:MTLResourceStorageModeShared];
        gHeatBuf = mkbuf(4096, 1); gHeatSlot = pslot(0, 1000, 0, 0, 0, 0);
        gHeatTab = tab(@[A(gHeatBuf, 0), A(PB, gHeatSlot)], nil);
        [RS commit];
        GATE_C = [D newEvent]; GATE_M = [D newEvent];
        gHaveF = gpuf_open(&GF);
        fprintf(stderr, "device: %s, rounds=%d, target %.1f ms per command buffer, heater %.0f ms, IOReport %s\n", D.name.UTF8String,
                gRounds, gTargetMs, gHeatMs, gHaveF ? "yes" : "NO");
        calibrateHeater();
        printf("test,arm,api,set,must,ok,M,round,us,mhz\n");
        NSString *w = [NSString stringWithUTF8String:which];
        BOOL all = [w isEqualToString:@"all"];
        NSArray *sel = [w componentsSeparatedByString:@","];
        BOOL (^on)(NSString *) = ^BOOL(NSString *n) { return all || [sel containsObject:n]; };
        // warm up ~2 s
        for (int i = 0; i < (int)(2000 / gHeatMs) + 1; i++) heatClassic(CQ, gHeatIters, i % 8 == 7, NULL, 0);
        Test *(^mk[])(void) = {
            ^{ return testC(@"c64", 64, 2048, 32); }, ^{ return testC(@"c8", 8, 1 << 20, 128); },
            ^{ return testRR(); }, ^{ return testRC(YES); }, ^{ return testRC(NO); },
            ^{ return testIP(); }, ^{ return testBL(); }, ^{ return testOV(); }, ^{ return testOVRC(); },
        };
        NSArray *names = @[@"c64", @"c8", @"rr", @"rcv", @"rcf", @"ip", @"bl", @"ov", @"ovrc"];
        for (NSUInteger i = 0; i < names.count; i++) if (on(names[i])) @autoreleasepool {
            Test *t = mk[i](); [RS commit]; runTest(t);
        }
        if (on(@"ev")) testEV();
    }
    return 0;
}
