// SPDX-License-Identifier: LGPL-3.0-or-later
// shaderbench: does the same shader cost more GPU time when its pipeline is built and/or run through Metal 4?
// 2x2 factorial per workload (research/m3vm4_shader.md):
//   pipeline  C = classic  newRenderPipelineStateWithDescriptor / newComputePipelineStateWithFunction
//             M = MTL4Compiler newRenderPipelineStateWithDescriptor / newComputePipelineStateWithDescriptor
//                 (MTL4RenderPipelineDescriptor / MTL4ComputePipelineDescriptor + MTL4LibraryFunctionDescriptor)
//   queue     C = MTLCommandQueue + classic encoders (setBuffer/setTexture/setSamplerState)
//             M = MTL4CommandQueue + MTL4 encoders (MTL4ArgumentTable)
// Arms: CC, CM (classic PSO on the MTL4 queue: what M4DX does), MC, MM, and LM (MTL4 pipeline from a library
// that MTL4Compiler newLibraryWithDescriptor compiled, MTL4 queue; source workloads only). Every other arm uses
// the same MTLLibrary, made by newLibraryWithSource with default MTLCompileOptions (or newLibraryWithURL for MSC).
// Workloads (one encoder, one draw or dispatch per command buffer; the size is calibrated on CC to ~--ms ms):
//   alu_frag  full-screen fragment, dependent fma/fract/sin/exp2 loop      1920x1080 RGBA16F
//   tex_frag  full-screen fragment, N trilinear 16x-aniso samples          1920x1080 RGBA16F, 2048^2 RGBA8 mips
//   vtx_draw  ~1 px triangles, ALU-heavier vertex shader, depth test       1920x1080 RGBA8 + D32F
//   reg_cs    compute keeping 32 float4 live per thread (register pressure)
//   tgm_cs    compute, 16 KB threadgroup memory, write/barrier/read loop
//   msc_cs    MSC 4.0b3 metallib (bench/shaderbench_msc.hlsl) with its top-level argument buffer; --msc PATH
// Each sample: encode, commit, wait (no overlap between samples), GPU time from MTLCommandBuffer or
// MTL4CommitFeedback GPUStartTime/GPUEndTime. A block = 2 warm + --reps samples of one arm, median; the GPU
// clock of the block comes from IOReport (bench/gpufreq.h). Arms are interleaved per round, order reversed
// every other round and rotated (ABBA-like). Rounds whose arms' clocks differ by >10 % are dropped.
// Correctness: one sample per arm, output read back and compared bit for bit with CC.
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          -framework IOKit -framework CoreFoundation -lIOReport bench/shaderbench.m -o shaderbench
// Run:   shaderbench [--msc msc_cs.metallib] [--rounds 9] [--reps 10] [--ms 2] [--only W] [--arms CC,CM,...]
//                    [--check-only] [--heat S]
//        --check-only: correctness + pipeline properties only (use with MTL_DEBUG_LAYER=1 to see whether Metal
//        accepts a PSO in the other API's encoder; pass --arms to test one arm per process).
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>
#include <math.h>
#include "gpufreq.h"

enum { A_CC, A_CM, A_MC, A_MM, A_LM, NARMS };
static const char *armName[NARMS] = { "CC", "CM", "MC", "MM", "LM" };
static int gRounds = 9, gReps = 10, gWarm = 2;
static double gTargetMs = 2.0, gHeatS = 2.0;
static BOOL gCheckOnly = NO;
static BOOL gArmOn[NARMS] = { YES, YES, YES, YES, YES };
static const char *gOnly = NULL, *gMscPath = NULL;

static void die(NSString *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m.UTF8String, e ? e.localizedDescription.UTF8String : ""); exit(1); }

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct Params { uint n; uint pad0, pad1, pad2; float4x4 m; };
struct VOut { float4 pos [[position]]; float4 c; };

vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); o.c = float4(0); return o;
}

fragment half4 fs_alu(VOut in [[stage_in]], constant Params &p [[buffer(0)]]) {
    float x = in.pos.x * 1e-3f, y = in.pos.y * 1e-3f, z = 0.5f;
    for (uint i = 0; i < p.n; i++) {
        x = fma(x, 1.000001f, 0.5f);
        y = fma(y, x, -0.25f);
        z = fma(z, y, x * 0.125f);
        x = fract(x + y);
        y = fract(y * 1.5f + z);
        z = sin(z) * 0.5f + exp2(-x) * 0.25f;
    }
    return half4(half(x), half(y), half(z), 1.0h);
}

fragment half4 fs_tex(VOut in [[stage_in]], constant Params &p [[buffer(0)]],
                      texture2d<float> t [[texture(0)]], sampler s [[sampler(0)]]) {
    float2 uv0 = in.pos.xy / 1080.0f;
    float4 acc = 0;
    for (uint i = 0; i < p.n; i++) {
        float a = float(i) * 0.7f;
        float2 r = float2(cos(a), sin(a));
        float2 uv = float2(uv0.x * r.x - uv0.y * r.y, uv0.x * r.y + uv0.y * r.x);
        uv *= float2(3.0f + float(i & 3), 0.4f + 0.1f * float(i & 7));   // anisotropic footprint
        acc += t.sample(s, uv + float2(float(i) * 0.137f, float(i) * 0.071f));
    }
    return half4(acc / float(max(p.n, 1u)));
}

// ~1 px triangles on a 2 px grid, one layer per instance, each layer closer than the last.
vertex VOut vs_tiny(uint vid [[vertex_id]], uint iid [[instance_id]], constant Params &p [[buffer(0)]],
                    device const float4 *jit [[buffer(1)]]) {
    uint t = vid / 3, k = vid % 3;
    uint col = t % 960u, row = t / 960u;
    float4 j = jit[(t + iid * 7919u) & 65535u];
    float2 c = float2(k == 1, k == 2) * 1.5f;
    float2 px = float2(col * 2u, row * 2u) + c + j.xy * 0.25f;
    float4 w = p.m * float4(px, float(iid), 1.0f);
    for (uint i = 0; i < 8; i++) w = p.m * float4(normalize(w.xyz + j.xyz), 1.0f) * 0.001f + w;
    float2 ndc = px / float2(1920.0f, 1080.0f) * 2.0f - 1.0f;
    VOut o;
    o.pos = float4(ndc, 0.9f - float(iid) * 0.01f + w.x * 1e-9f, 1.0f);
    o.c = float4(fract(w.xyz * 0.01f), 1.0f) + j * 0.1f;
    return o;
}
fragment half4 fs_col(VOut in [[stage_in]]) { return half4(in.c); }

#define NR 32
kernel void cs_regs(constant Params &p [[buffer(0)]], device float4 *out [[buffer(1)]],
                    uint tid [[thread_position_in_grid]]) {
    float4 r[NR];
    #pragma unroll
    for (uint j = 0; j < NR; j++) r[j] = float4(float(tid & 255u) * 1e-3f + float(j) * 0.01f, float(j), 0.5f, 0.25f);
    for (uint i = 0; i < p.n; i++) {
        #pragma unroll
        for (uint j = 0; j < NR; j++) r[j] = fract(fma(r[j], r[(j + 1) % NR].yzwx, r[(j + 7) % NR] * 0.5f));
    }
    float4 s = 0;
    #pragma unroll
    for (uint j = 0; j < NR; j++) s += r[j] * float(j + 1);
    out[tid] = s;
}

kernel void cs_tgmem(constant Params &p [[buffer(0)]], device float4 *out [[buffer(1)]],
                     uint lid [[thread_index_in_threadgroup]], uint gid [[threadgroup_position_in_grid]]) {
    threadgroup float4 tile[1024];   // 16 KB
    float4 acc = float4(float(lid), float(gid & 1023u), 0.0f, 1.0f) * 1e-3f;
    for (uint i = 0; i < p.n; i++) {
        for (uint k = 0; k < 4; k++) tile[lid + k * 256u] = acc + float(k);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint k = 0; k < 4; k++) acc = fract(acc + tile[(lid * 7u + i * 13u + k * 61u) & 1023u] * 0.37f);
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    out[gid * 256u + lid] = acc;
}
)MSL";

typedef struct { uint32_t n, pad[3]; float m[16]; } Params;

@interface Work : NSObject
@property NSString *name;
@property BOOL render, msc;
@property NSMutableArray *pso;                   // per arm (NSNull when the arm doesn't apply)
@property id<MTLTexture> color, depth, tex;
@property id<MTLSamplerState> samp;
@property id<MTLDepthStencilState> dss;
@property NSArray *bufs;                         // index -> id<MTLBuffer> or NSNull
@property id<MTLBuffer> params, out, readback;
@property id<MTL4ArgumentTable> table;
@property NSUInteger vertexCount, instanceCount, tgSize, outBytes;
@property MTLSize grid;
@property uint32_t n;                            // calibrated parameter
@property uint32_t nMax;
@end
@implementation Work @end

static id<MTLDevice> D;
static id<MTLCommandQueue> CQ;
static id<MTL4CommandQueue> MQ;
static id<MTL4CommandAllocator> MAlloc;
static id<MTL4CommandBuffer> MCB;
static id<MTL4Compiler> Comp;
static id<MTLResidencySet> RS;
static id<MTLLibrary> Lib, Lib4, MscLib;
static gpuf GF;

static void setN(Work *w, uint32_t n) {
    w.n = n;
    if ([w.name isEqualToString:@"vtx_draw"]) w.instanceCount = n;
    else if (w.msc) w.grid = MTLSizeMake((NSUInteger)n * 64, 1, 1);
    else ((Params *)w.params.contents)->n = n;
}

// ---------------------------------------------------------------- pipelines
static MTL4LibraryFunctionDescriptor *fd4(id<MTLLibrary> l, NSString *name) {
    MTL4LibraryFunctionDescriptor *f = [MTL4LibraryFunctionDescriptor new];
    f.library = l; f.name = name; return f;
}

static id<MTLRenderPipelineState> renderClassic(NSString *vs, NSString *fs, MTLPixelFormat cf, MTLPixelFormat df) {
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [Lib newFunctionWithName:vs];
    d.fragmentFunction = [Lib newFunctionWithName:fs];
    d.colorAttachments[0].pixelFormat = cf;
    d.depthAttachmentPixelFormat = df;
    NSError *e = nil;
    id<MTLRenderPipelineState> p = [D newRenderPipelineStateWithDescriptor:d error:&e];
    if (!p) die(@"classic render pipeline", e);
    return p;
}
static id<MTLRenderPipelineState> renderMTL4(id<MTLLibrary> l, NSString *vs, NSString *fs, MTLPixelFormat cf) {
    MTL4RenderPipelineDescriptor *d = [MTL4RenderPipelineDescriptor new];
    d.vertexFunctionDescriptor = fd4(l, vs);
    d.fragmentFunctionDescriptor = fd4(l, fs);
    d.colorAttachments[0].pixelFormat = cf;
    NSError *e = nil;
    id<MTLRenderPipelineState> p = [Comp newRenderPipelineStateWithDescriptor:d compilerTaskOptions:nil error:&e];
    if (!p) die(@"MTL4 render pipeline", e);
    return p;
}
static id<MTLComputePipelineState> computeClassic(id<MTLLibrary> l, NSString *fn) {
    NSError *e = nil;
    id<MTLComputePipelineState> p = [D newComputePipelineStateWithFunction:[l newFunctionWithName:fn] error:&e];
    if (!p) die(@"classic compute pipeline", e);
    return p;
}
static id<MTLComputePipelineState> computeMTL4(id<MTLLibrary> l, NSString *fn) {
    MTL4ComputePipelineDescriptor *d = [MTL4ComputePipelineDescriptor new];
    d.computeFunctionDescriptor = fd4(l, fn);
    NSError *e = nil;
    id<MTLComputePipelineState> p = [Comp newComputePipelineStateWithDescriptor:d compilerTaskOptions:nil error:&e];
    if (!p) die(@"MTL4 compute pipeline", e);
    return p;
}

// ---------------------------------------------------------------- resources
static id<MTLBuffer> sharedBuf(NSUInteger len) {
    id<MTLBuffer> b = [D newBufferWithLength:len options:MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked];
    if (!b) die(@"buffer", nil);
    [RS addAllocation:b];
    return b;
}
static id<MTLTexture> privTex(MTLPixelFormat f, NSUInteger w, NSUInteger h, BOOL mips, MTLTextureUsage u) {
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:mips];
    d.storageMode = MTLStorageModePrivate; d.usage = u;
    d.hazardTrackingMode = MTLHazardTrackingModeUntracked;
    id<MTLTexture> t = [D newTextureWithDescriptor:d];
    if (!t) die(@"texture", nil);
    [RS addAllocation:t];
    return t;
}
static id<MTL4ArgumentTable> tableFor(Work *w) {
    MTL4ArgumentTableDescriptor *td = [MTL4ArgumentTableDescriptor new];
    td.maxBufferBindCount = w.bufs.count;
    td.maxTextureBindCount = w.tex ? 1 : 0;
    td.maxSamplerStateBindCount = w.samp ? 1 : 0;
    NSError *e = nil;
    id<MTL4ArgumentTable> t = [D newArgumentTableWithDescriptor:td error:&e];
    if (!t) die(@"argument table", e);
    for (NSUInteger i = 0; i < w.bufs.count; i++)
        if (w.bufs[i] != (id)[NSNull null]) [t setAddress:((id<MTLBuffer>)w.bufs[i]).gpuAddress atIndex:i];
    if (w.tex) [t setTexture:w.tex.gpuResourceID atIndex:0];
    if (w.samp) [t setSamplerState:w.samp.gpuResourceID atIndex:0];
    return t;
}

// ---------------------------------------------------------------- encoding
static void encodeClassic(Work *w, id<MTLCommandBuffer> cb, id pso) {
    if (w.render) {
        MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
        rp.colorAttachments[0].texture = w.color;
        rp.colorAttachments[0].loadAction = MTLLoadActionClear;
        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        rp.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 1);
        if (w.depth) {
            rp.depthAttachment.texture = w.depth;
            rp.depthAttachment.loadAction = MTLLoadActionClear;
            rp.depthAttachment.storeAction = MTLStoreActionDontCare;
            rp.depthAttachment.clearDepth = 1.0;
        }
        id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp];
        [e setRenderPipelineState:pso];
        if (w.dss) [e setDepthStencilState:w.dss];
        for (NSUInteger i = 0; i < w.bufs.count; i++) if (w.bufs[i] != (id)[NSNull null]) {
            [e setVertexBuffer:w.bufs[i] offset:0 atIndex:i];
            [e setFragmentBuffer:w.bufs[i] offset:0 atIndex:i];
        }
        if (w.tex) [e setFragmentTexture:w.tex atIndex:0];
        if (w.samp) [e setFragmentSamplerState:w.samp atIndex:0];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:w.vertexCount instanceCount:w.instanceCount];
        [e endEncoding];
    } else {
        id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
        [e setComputePipelineState:pso];
        for (NSUInteger i = 0; i < w.bufs.count; i++) if (w.bufs[i] != (id)[NSNull null])
            [e setBuffer:w.bufs[i] offset:0 atIndex:i];
        [e dispatchThreads:w.grid threadsPerThreadgroup:MTLSizeMake(w.tgSize, 1, 1)];
        [e endEncoding];
    }
}
static void encodeMTL4(Work *w, id<MTL4CommandBuffer> cb, id pso) {
    if (w.render) {
        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
        rp.colorAttachments[0].texture = w.color;
        rp.colorAttachments[0].loadAction = MTLLoadActionClear;
        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        rp.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 1);
        if (w.depth) {
            rp.depthAttachment.texture = w.depth;
            rp.depthAttachment.loadAction = MTLLoadActionClear;
            rp.depthAttachment.storeAction = MTLStoreActionDontCare;
            rp.depthAttachment.clearDepth = 1.0;
        }
        id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp];
        [e setRenderPipelineState:pso];
        if (w.dss) [e setDepthStencilState:w.dss];
        [e setArgumentTable:w.table atStages:MTLRenderStageVertex | MTLRenderStageFragment];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:w.vertexCount instanceCount:w.instanceCount];
        [e endEncoding];
    } else {
        id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
        [e setComputePipelineState:pso];
        [e setArgumentTable:w.table];
        [e dispatchThreads:w.grid threadsPerThreadgroup:MTLSizeMake(w.tgSize, 1, 1)];
        [e endEncoding];
    }
}

static BOOL armClassicQueue(int a) { return a == A_CC || a == A_MC; }

// One sample: encode, commit, wait. Returns GPU µs.
static double runOnce(Work *w, int arm) {
    id pso = w.pso[arm];
    if (armClassicQueue(arm)) {
        id<MTLCommandBuffer> cb = [CQ commandBuffer];
        encodeClassic(w, cb, pso);
        [cb commit];
        [cb waitUntilCompleted];
        if (cb.error) die([NSString stringWithFormat:@"GPU error %@ %s", w.name, armName[arm]], cb.error);
        return (cb.GPUEndTime - cb.GPUStartTime) * 1e6;
    }
    [MAlloc reset];
    [MCB beginCommandBufferWithAllocator:MAlloc];
    encodeMTL4(w, MCB, pso);
    [MCB endCommandBuffer];
    __block double us = 0; __block NSError *err = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
        us = (fb.GPUEndTime - fb.GPUStartTime) * 1e6; err = fb.error; dispatch_semaphore_signal(sem);
    }];
    id<MTL4CommandBuffer> arr[1] = { MCB };
    [MQ commit:arr count:1 options:o];
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    if (err) die([NSString stringWithFormat:@"GPU error %@ %s", w.name, armName[arm]], err);
    return us;
}

static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) {
    double *t = malloc(n * sizeof *t); memcpy(t, v, n * sizeof *t); qsort(t, n, sizeof *t, cmpd);
    double m = n % 2 ? t[n / 2] : 0.5 * (t[n / 2 - 1] + t[n / 2]); free(t); return m;
}

// Warm + reps samples; median µs; block clock in *mhz.
static double block(Work *w, int arm, double *mhz) {
    for (int i = 0; i < gWarm; i++) @autoreleasepool { runOnce(w, arm); }
    CFDictionaryRef s0 = gpuf_sample(&GF);
    double s[256];
    for (int i = 0; i < gReps; i++) @autoreleasepool { s[i] = runOnce(w, arm); }
    CFDictionaryRef s1 = gpuf_sample(&GF);
    gpuf_delta d; gpuf_diff(s0, s1, &d);
    double act, top; gpuf_stats(&GF, &d, &act, mhz, &top);
    CFRelease(s0); CFRelease(s1);
    return median(s, gReps);
}

// ---------------------------------------------------------------- correctness
static NSData *readOutput(Work *w) {
    if (!w.render) return [NSData dataWithBytes:w.out.contents length:w.msc ? w.grid.width * 4 : w.outBytes];
    id<MTLCommandBuffer> cb = [CQ commandBuffer];
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    NSUInteger bpp = w.color.pixelFormat == MTLPixelFormatRGBA16Float ? 8 : 4;
    [b copyFromTexture:w.color sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
            sourceSize:MTLSizeMake(w.color.width, w.color.height, 1) toBuffer:w.readback destinationOffset:0
       destinationBytesPerRow:w.color.width * bpp destinationBytesPerImage:w.color.width * bpp * w.color.height];
    [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
    return [NSData dataWithBytes:w.readback.contents length:w.color.width * w.color.height * bpp];
}
static void clearOutput(Work *w) {
    if (!w.render) { memset(w.out.contents, 0xAB, w.outBytes); return; }
    // Render targets are cleared by the pass itself; poison the readback buffer.
    memset(w.readback.contents, 0xAB, w.readback.length);
}

// "identical" or "<n> of <m> 32-bit words differ"
static NSString *compareData(NSData *a, NSData *b) {
    if (a.length != b.length) return @"length differs";
    const uint32_t *x = a.bytes, *y = b.bytes;
    NSUInteger n = a.length / 4, diff = 0;
    for (NSUInteger i = 0; i < n; i++) diff += x[i] != y[i];
    return diff ? [NSString stringWithFormat:@"%lu of %lu words differ", (unsigned long)diff, (unsigned long)n] : @"identical";
}

static NSUInteger poisoned(NSData *d) {
    const uint32_t *x = d.bytes; NSUInteger n = 0;
    for (NSUInteger i = 0; i < d.length / 4; i++) n += x[i] == 0xABABABABu;
    return n;
}

static uint64_t fnv(NSData *d) {
    const uint8_t *p = d.bytes; uint64_t h = 1469598103934665603ull;
    for (NSUInteger i = 0; i < d.length; i++) { h ^= p[i]; h *= 1099511628211ull; }
    return h;
}

// ---------------------------------------------------------------- workloads
static Work *mkRender(NSString *name, NSString *vs, NSString *fs, MTLPixelFormat cf, BOOL depth) {
    Work *w = [Work new]; w.name = name; w.render = YES;
    w.color = privTex(cf, 1920, 1080, NO, MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead);
    if (depth) {
        w.depth = privTex(MTLPixelFormatDepth32Float, 1920, 1080, NO, MTLTextureUsageRenderTarget);
        MTLDepthStencilDescriptor *dd = [MTLDepthStencilDescriptor new];
        dd.depthCompareFunction = MTLCompareFunctionLess; dd.depthWriteEnabled = YES;
        w.dss = [D newDepthStencilStateWithDescriptor:dd];
    }
    w.readback = sharedBuf(1920 * 1080 * 8);
    w.params = sharedBuf(sizeof(Params));
    w.vertexCount = 3; w.instanceCount = 1;
    MTLPixelFormat df = depth ? MTLPixelFormatDepth32Float : MTLPixelFormatInvalid;
    w.pso = [NSMutableArray arrayWithObjects:renderClassic(vs, fs, cf, df), renderClassic(vs, fs, cf, df),
             renderMTL4(Lib, vs, fs, cf), renderMTL4(Lib, vs, fs, cf), renderMTL4(Lib4, vs, fs, cf), nil];
    // CC/CM share one classic PSO object, MC/MM one MTL4 PSO object (as an app would); build them once.
    w.pso[A_CM] = w.pso[A_CC]; w.pso[A_MM] = w.pso[A_MC];
    return w;
}
static Work *mkCompute(NSString *name, id<MTLLibrary> l, id<MTLLibrary> l4, NSString *fn, NSUInteger outBytes) {
    Work *w = [Work new]; w.name = name;
    w.params = sharedBuf(sizeof(Params));
    w.out = sharedBuf(outBytes); w.outBytes = outBytes;
    id<MTLComputePipelineState> c = computeClassic(l, fn), m = computeMTL4(l, fn);
    w.pso = [NSMutableArray arrayWithObjects:c, c, m, m, l4 ? (id)computeMTL4(l4, fn) : (id)[NSNull null], nil];
    return w;
}

static NSArray<Work *> *makeWorks(void) {
    NSMutableArray *ws = [NSMutableArray array];
    Work *w;
    // alu_frag
    w = mkRender(@"alu_frag", @"vs_full", @"fs_alu", MTLPixelFormatRGBA16Float, NO);
    w.bufs = @[w.params]; w.nMax = 1 << 16; [ws addObject:w];
    // tex_frag
    w = mkRender(@"tex_frag", @"vs_full", @"fs_tex", MTLPixelFormatRGBA16Float, NO);
    {
        const int S = 2048;
        id<MTLBuffer> src = sharedBuf(S * S * 4);
        uint32_t *px = src.contents, seed = 12345;
        for (int i = 0; i < S * S; i++) { seed = seed * 1664525u + 1013904223u; px[i] = seed ^ (seed >> 13); }
        w.tex = privTex(MTLPixelFormatRGBA8Unorm, S, S, YES, MTLTextureUsageShaderRead);
        id<MTLCommandBuffer> cb = [CQ commandBuffer];
        id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
        [b copyFromBuffer:src sourceOffset:0 sourceBytesPerRow:S * 4 sourceBytesPerImage:S * S * 4 sourceSize:MTLSizeMake(S, S, 1)
                toTexture:w.tex destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
        [b generateMipmapsForTexture:w.tex];
        [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
        MTLSamplerDescriptor *sd = [MTLSamplerDescriptor new];
        sd.minFilter = sd.magFilter = MTLSamplerMinMagFilterLinear; sd.mipFilter = MTLSamplerMipFilterLinear;
        sd.maxAnisotropy = 16; sd.sAddressMode = sd.tAddressMode = MTLSamplerAddressModeRepeat;
        sd.supportArgumentBuffers = YES;
        w.samp = [D newSamplerStateWithDescriptor:sd];
    }
    w.bufs = @[w.params]; w.nMax = 4096; [ws addObject:w];
    // vtx_draw: 960x540 triangles per instance (layer)
    w = mkRender(@"vtx_draw", @"vs_tiny", @"fs_col", MTLPixelFormatRGBA8Unorm, YES);
    {
        id<MTLBuffer> jit = sharedBuf(65536 * 16);
        float *j = jit.contents; uint32_t seed = 777;
        for (int i = 0; i < 65536 * 4; i++) { seed = seed * 1664525u + 1013904223u; j[i] = (seed >> 8) * (1.0f / 16777216.0f); }
        Params *p = w.params.contents;
        float m[16] = { 1, 0.01f, 0, 0, -0.01f, 1, 0, 0, 0, 0, 1, 0, 0.5f, 0.25f, 0, 1 };
        memcpy(p->m, m, sizeof m);
        w.bufs = @[w.params, jit];
    }
    w.vertexCount = 960 * 540 * 3; w.nMax = 90; [ws addObject:w];
    // reg_cs: 1M threads
    w = mkCompute(@"reg_cs", Lib, Lib4, @"cs_regs", (1 << 20) * 16);
    w.bufs = @[w.params, w.out]; w.grid = MTLSizeMake(1 << 20, 1, 1); w.tgSize = 64; w.nMax = 1 << 16; [ws addObject:w];
    // tgm_cs: 4096 groups x 256
    w = mkCompute(@"tgm_cs", Lib, Lib4, @"cs_tgmem", 4096 * 256 * 16);
    w.bufs = @[w.params, w.out]; w.grid = MTLSizeMake(4096 * 256, 1, 1); w.tgSize = 256; w.nMax = 1 << 16; [ws addObject:w];
    // msc_cs: grid = n groups of 64 threads; top-level argument buffer at buffer(2): {gpuVA, 0, size}
    if (MscLib) {
        NSString *fn = MscLib.functionNames.firstObject;
        const uint32_t maxGroups = 1 << 18;   // 16M threads, 64 MB
        w = mkCompute(@"msc_cs", MscLib, nil, fn, (NSUInteger)maxGroups * 64 * 4);
        w.msc = YES;
        id<MTLBuffer> ab = sharedBuf(24);
        uint64_t *e = ab.contents; e[0] = w.out.gpuAddress; e[1] = 0; e[2] = w.outBytes & 0xffffffffull;
        w.bufs = @[[NSNull null], [NSNull null], ab]; w.tgSize = 64; w.nMax = maxGroups; [ws addObject:w];
    }
    for (Work *x in ws) { x.table = tableFor(x); setN(x, 1); }
    [RS commit];
    return ws;
}

// CC sample at n -> pick n for ~gTargetMs.
static void calibrate(Work *w) {
    uint32_t n = [w.name isEqualToString:@"vtx_draw"] ? 4 : w.msc ? 4096 : 64;
    for (int it = 0; it < 8; it++) {
        setN(w, n);
        double us[3]; for (int k = 0; k < 3; k++) us[k] = runOnce(w, A_CC);
        double ms = median(us, 3) / 1000.0;
        double sc = gTargetMs / (ms > 1e-3 ? ms : 1e-3);
        if (sc > 16) sc = 16;
        uint32_t nn = (uint32_t)fmax(1, fmin(w.nMax, n * sc));
        if (it >= 2 && fabs(sc - 1) < 0.1) break;
        n = nn;
    }
    setN(w, n);
}

// ---------------------------------------------------------------- reporting
static void printDefaults(void) {
    MTLCompileOptions *co = [MTLCompileOptions new];
    printf("# MTLCompileOptions defaults: mathMode=%ld mathFloatingPointFunctions=%ld optimizationLevel=%ld "
           "preserveInvariance=%d languageVersion=0x%lx\n", (long)co.mathMode, (long)co.mathFloatingPointFunctions,
           (long)co.optimizationLevel, co.preserveInvariance, (unsigned long)co.languageVersion);
    struct { NSString *cls; NSArray *keys; } t[] = {
        { @"MTLComputePipelineDescriptor", @[@"threadGroupSizeIsMultipleOfThreadExecutionWidth", @"maxTotalThreadsPerThreadgroup",
            @"supportIndirectCommandBuffers", @"supportAddingBinaryFunctions", @"maxCallStackDepth", @"shaderValidation",
            @"forwardProgressUsage", @"contentionRelief", @"optimizeForPersistentKernel"] },
        { @"MTL4ComputePipelineDescriptor", @[@"threadGroupSizeIsMultipleOfThreadExecutionWidth", @"maxTotalThreadsPerThreadgroup",
            @"supportIndirectCommandBuffers", @"supportBinaryLinking", @"options", @"forwardProgressUsage", @"contentionRelief",
            @"optimizeForPersistentKernel"] },
        { @"MTLRenderPipelineDescriptor", @[@"rasterSampleCount", @"alphaToCoverageEnabled", @"rasterizationEnabled",
            @"maxVertexAmplificationCount", @"inputPrimitiveTopology", @"supportIndirectCommandBuffers",
            @"supportAddingVertexBinaryFunctions", @"supportAddingFragmentBinaryFunctions", @"maxVertexCallStackDepth",
            @"maxFragmentCallStackDepth", @"shaderValidation"] },
        { @"MTL4RenderPipelineDescriptor", @[@"rasterSampleCount", @"alphaToCoverageState", @"rasterizationEnabled",
            @"maxVertexAmplificationCount", @"inputPrimitiveTopology", @"supportIndirectCommandBuffers",
            @"supportVertexBinaryLinking", @"supportFragmentBinaryLinking", @"colorAttachmentMappingState", @"options"] },
        { @"MTL4PipelineOptions", @[@"shaderValidation", @"shaderReflection"] },
        { @"MTL4CompilerTaskOptions", @[@"lookupArchives"] },
    };
    for (size_t i = 0; i < sizeof t / sizeof *t; i++) {
        id o = [NSClassFromString(t[i].cls) new];
        printf("# %s defaults:", t[i].cls.UTF8String);
        for (NSString *k in t[i].keys) {
            id v = nil;
            @try { v = [o valueForKey:k]; } @catch (NSException *x) { v = @"n/a"; }
            printf(" %s=%s", k.UTF8String, v ? [[v description] stringByReplacingOccurrencesOfString:@"\n" withString:@" "].UTF8String : "nil");
        }
        printf("\n");
    }
}

static void printProps(Work *w) {
    for (int a = 0; a < NARMS; a++) {
        if (a == A_CM || a == A_MM) continue;   // same PSO object as CC / MC
        id p = w.pso[a];
        if (p == (id)[NSNull null]) continue;
        const char *path = a == A_CC ? "classic" : a == A_MC ? "MTL4Compiler" : "MTL4Compiler+MTL4 library";
        if (w.render) {
            id<MTLRenderPipelineState> r = p;
            printf("props,%s,%s,maxTotalThreadsPerThreadgroup=%lu,supportIndirectCommandBuffers=%d,shaderValidation=%ld\n",
                   w.name.UTF8String, path, (unsigned long)r.maxTotalThreadsPerThreadgroup, r.supportIndirectCommandBuffers,
                   (long)r.shaderValidation);
        } else {
            id<MTLComputePipelineState> c = p;
            printf("props,%s,%s,maxTotalThreadsPerThreadgroup=%lu,threadExecutionWidth=%lu,staticThreadgroupMemoryLength=%lu,"
                   "supportIndirectCommandBuffers=%d,shaderValidation=%ld\n", w.name.UTF8String, path,
                   (unsigned long)c.maxTotalThreadsPerThreadgroup, (unsigned long)c.threadExecutionWidth,
                   (unsigned long)c.staticThreadgroupMemoryLength, c.supportIndirectCommandBuffers, (long)c.shaderValidation);
        }
    }
}

static void checkWork(Work *w) {
    NSData *ref = nil;
    for (int a = 0; a < NARMS; a++) {
        if (!gArmOn[a] || w.pso[a] == (id)[NSNull null]) continue;
        clearOutput(w);
        runOnce(w, a);
        NSData *d = readOutput(w);
        if (!ref && a == A_CC) ref = d;
        printf("check,%s,%s,n=%u,fnv=%016llx,unwritten_words=%lu,%s\n", w.name.UTF8String, armName[a], w.n,
               (unsigned long long)fnv(d), (unsigned long)poisoned(d),
               ref ? compareData(ref, d).UTF8String : "no CC reference");
    }
}

static void heat(NSArray<Work *> *ws, double secs) {
    NSDate *t0 = [NSDate date];
    while (-[t0 timeIntervalSinceNow] < secs) for (Work *w in ws) @autoreleasepool { runOnce(w, A_CC); }
}

static void benchWork(Work *w) {
    int arms[NARMS], na = 0;
    for (int a = 0; a < NARMS; a++) if (gArmOn[a] && w.pso[a] != (id)[NSNull null]) arms[na++] = a;
    double us[64][NARMS], mhz[64][NARMS];
    for (int r = 0; r < gRounds; r++) {
        int ord[NARMS];
        for (int i = 0; i < na; i++) ord[i] = arms[(i + r / 2) % na];
        if (r % 2) for (int i = 0; i < na / 2; i++) { int t = ord[i]; ord[i] = ord[na - 1 - i]; ord[na - 1 - i] = t; }
        for (int i = 0; i < na; i++) {
            int a = ord[i];
            us[r][a] = block(w, a, &mhz[r][a]);
            printf("raw,%s,%d,%s,%.2f,%.0f,%.4f\n", w.name.UTF8String, r, armName[a], us[r][a], mhz[r][a],
                   us[r][a] * mhz[r][a] / 1e6);
        }
        fflush(stdout);
    }
    // Keep rounds whose arm clocks agree within 10 %.
    int keep[64], nk = 0;
    for (int r = 0; r < gRounds; r++) {
        double lo = 1e9, hi = 0;
        for (int i = 0; i < na; i++) { double m = mhz[r][arms[i]]; lo = fmin(lo, m); hi = fmax(hi, m); }
        if (lo > 0 && hi / lo <= 1.10) keep[nk++] = r;
    }
    printf("summary,%s,n=%u,rounds_kept=%d/%d\n", w.name.UTF8String, w.n, nk, gRounds);
    if (!nk) return;
    double cc_us = 0, cc_mc = 0;
    for (int i = 0; i < na; i++) {
        int a = arms[i];
        double u[64], m[64], mc[64], rr[64];
        for (int k = 0; k < nk; k++) {
            int r = keep[k];
            u[k] = us[r][a]; m[k] = mhz[r][a]; mc[k] = us[r][a] * mhz[r][a] / 1e6;
            rr[k] = mc[k] / (us[r][A_CC] * mhz[r][A_CC] / 1e6);
        }
        double mu = median(u, nk), mm = median(m, nk), mmc = median(mc, nk), mr = gArmOn[A_CC] ? median(rr, nk) : NAN;
        double lo = 1e9, hi = 0; for (int k = 0; k < nk; k++) { lo = fmin(lo, rr[k]); hi = fmax(hi, rr[k]); }
        if (a == A_CC) { cc_us = mu; cc_mc = mmc; }
        printf("result,%s,%s,us=%.1f,mhz=%.0f,mcycles=%.4f,ratio_vs_CC=%.4f,ratio_min=%.4f,ratio_max=%.4f\n",
               w.name.UTF8String, armName[a], mu, mm, mmc, mr, lo, hi);
    }
    (void)cc_us; (void)cc_mc;
    fflush(stdout);
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--msc") && i + 1 < argc) gMscPath = argv[++i];
            else if (!strcmp(argv[i], "--rounds") && i + 1 < argc) gRounds = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--reps") && i + 1 < argc) gReps = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--ms") && i + 1 < argc) gTargetMs = atof(argv[++i]);
            else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatS = atof(argv[++i]);
            else if (!strcmp(argv[i], "--only") && i + 1 < argc) gOnly = argv[++i];
            else if (!strcmp(argv[i], "--check-only")) gCheckOnly = YES;
            else if (!strcmp(argv[i], "--arms") && i + 1 < argc) {
                const char *s = argv[++i];
                for (int a = 0; a < NARMS; a++) gArmOn[a] = strstr(s, armName[a]) != NULL;
            } else { fprintf(stderr, "unknown argument %s\n", argv[i]); return 2; }
        }
        if (gRounds > 64) gRounds = 64;
        if (gReps > 256) gReps = 256;
        D = MTLCreateSystemDefaultDevice();
        if (![D supportsFamily:MTLGPUFamilyMetal4]) die(@"no Metal 4", nil);
        if (!gpuf_open(&GF)) fprintf(stderr, "IOReport unavailable: MHz will be 0\n");
        CQ = [D newCommandQueue];
        MQ = [D newMTL4CommandQueue];
        MAlloc = [D newCommandAllocator];
        MCB = [D newCommandBuffer];
        NSError *e = nil;
        Comp = [D newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e]; if (!Comp) die(@"MTL4Compiler", e);
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new]; rd.initialCapacity = 64;
        RS = [D newResidencySetWithDescriptor:rd error:&e]; if (!RS) die(@"residency set", e);
        [CQ addResidencySet:RS];
        [MQ addResidencySet:RS];
        Lib = [D newLibraryWithSource:kSrc options:nil error:&e]; if (!Lib) die(@"newLibraryWithSource", e);
        MTL4LibraryDescriptor *ld = [MTL4LibraryDescriptor new]; ld.source = kSrc; ld.name = @"shaderbench4";
        Lib4 = [Comp newLibraryWithDescriptor:ld error:&e]; if (!Lib4) die(@"MTL4Compiler newLibraryWithDescriptor", e);
        if (gMscPath) {
            MscLib = [D newLibraryWithURL:[NSURL fileURLWithPath:@(gMscPath)] error:&e];
            if (!MscLib) die(@"MSC metallib", e);
        }
        printf("# device: %s, rounds=%d reps=%d target=%.2f ms\n", D.name.UTF8String, gRounds, gReps, gTargetMs);
        printDefaults();
        NSArray<Work *> *ws = makeWorks();
        if (gOnly) ws = [ws filteredArrayUsingPredicate:[NSPredicate predicateWithBlock:^BOOL(Work *w, NSDictionary *b) {
            return strstr(gOnly, w.name.UTF8String) != NULL; }]];
        if (gCheckOnly) {
            for (Work *w in ws) { setN(w, w.msc ? 4096 : [w.name isEqualToString:@"vtx_draw"] ? 4 : 64); printProps(w); checkWork(w); }
            return 0;
        }
        heat(ws, gHeatS);
        for (Work *w in ws) {
            calibrate(w);
            printProps(w);
            checkWork(w);
            heat(@[w], 0.5);
            benchWork(w);
        }
    }
    return 0;
}
