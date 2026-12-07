// SPDX-License-Identifier: LGPL-3.0-or-later
// passbench: do render passes and their attachments cost more GPU time with Metal 4 than with classic Metal?
// encbench (MTL4 only, research/cost_model.md) with a classic arm. Every case is encoded twice from the same description:
//   classic  MTLCommandQueue + MTLRenderPassDescriptor encoders, timed with MTLCommandBuffer GPUStartTime/GPUEndTime
//            (first command buffer's start to the last one's end);
//   mtl4     MTL4CommandQueue + MTL4RenderPassDescriptor encoders, timed with MTL4CommitFeedback GPUStartTime/GPUEndTime.
// Both arms use the same textures, the same (classic-made) pipeline and depth-stencil states and the same draws.
// Inter-pass sync: classic relies on hazard tracking (textures tracked, the classic default); MTL4 puts a queue barrier
// Fragment -> Vertex|Fragment at the start of every pass but the first (like M4DX's Sync). The "nosync" cases use
// untracked textures and no barrier; "ff" keeps classic tracked and narrows the MTL4 barrier to Fragment -> Fragment.
// --sync sets the default for every case that doesn't pick its own.
//
// Method: every sample is one frame (one commit), run alone, preceded by ~--heat ms of ALU work on the same queue and
// gated behind it by a shared event (as encbench --heat), so the clock stays up and nothing overlaps the frame.
// Per case: warm-up, then R rounds of ABBA blocks (classic, mtl4, mtl4, classic; reversed on odd rounds) of K frames.
// The GPU clock of each block comes from IOReport (bench/gpufreq.h). A round's value per arm = median of its 2K frames;
// rounds whose arms' clocks differ by > 10 % are dropped. Mcycles = ms x MHz / 1000.
// Correctness: per case, each arm renders one frame into targets prefilled with a garbage pattern; every stored
// attachment / resolve target / depth+stencil plane / visibility buffer is read back and hashed, and the hashes of
// the two arms must match (and differ from the prefill). Undefined regions (DontCare) are left out of the hash.
//
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation -framework IOKit \
//          -framework CoreFoundation -lIOReport bench/passbench.m -o passbench
// Run:   passbench [all|ctl|ls|msaa|ds|gbuf|mless|pfv|occ|mix ...] [--rounds 7] [--reps 5] [--heat 2] [--passes 16] [--sync bar|none|ff]
//        CSV on stdout: R rows per round, S rows per case (summary); progress on stderr.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <stdio.h>
#include <stdlib.h>

static int gRounds = 7, gReps = 5, gWarm = 3, gPasses = 16;
static double gHeatMs = 2;
static uint32_t gHeatIters = 0;
static gpuf gF;
static int gFreqOK = 0;

static NSString *kShaders = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; uint pid [[flat]]; };
// A quad over x in [a, a + 0.9] (a = 0.05 * (iid % 3)), full height: every pass covers x in [0.1, 0.9].
vertex VOut vs_cover(uint vid [[vertex_id]], uint iid [[instance_id]]) {
    const float2 c[6] = { {0,0},{1,0},{0,1},{1,0},{1,1},{0,1} };
    float a = 0.05 * float(iid % 3);
    float2 p = float2(a + c[vid].x * 0.9, c[vid].y);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.9 - float(iid % 64) * 0.01, 1.0); o.pid = iid; return o;
}
// Cell (iid % 8, iid / 8 % 8) of an 8x8 grid: 64 draws cover the target once.
vertex VOut vs_grid(uint vid [[vertex_id]], uint iid [[instance_id]]) {
    const float2 c[6] = { {0,0},{1,0},{0,1},{1,0},{1,1},{0,1} };
    float2 cell = float2(iid % 8, (iid / 8) % 8);
    float2 p = (cell + c[vid]) / 8.0;
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.9 - float((iid / 64) % 64) * 0.01, 1.0); o.pid = iid; return o;
}
kernel void cs_alu(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid & 1023) * 1e-3f, y = 1.0f;
    for (uint i = 0; i < iters; i++) { x = fma(x, 1.000001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    if (tid < 1024) out[tid] = y;
}
static half4 val(float4 p, uint pid, uint i, bool noise) {
    if (noise) {
        float h = fract(sin(dot(p.xy + float(pid) * 7.0 + float(i), float2(12.9898, 78.233))) * 43758.5453);
        float g = fract(h * 13.7);
        return half4(half(h), half(g), half(fract(h + g)), 1.0h);
    }
    float2 g = fract(p.xy * 0.01 + float(pid) * 0.13);
    return half4(half2(g), half(i + 1) / 8.0h, 1.0h);
}
)MSL";

static NSString *fragSource(void) {
    NSMutableString *s = [NSMutableString string];
    for (int n = 1; n <= 6; n++) for (int nz = 0; nz < 2; nz++) {
        [s appendFormat:@"struct F%d_%d {", n, nz];
        for (int i = 0; i < n; i++) [s appendFormat:@" half4 c%d [[color(%d)]];", i, i];
        [s appendFormat:@" };\nfragment F%d_%d fs_%d_%d(VOut in [[stage_in]]) { F%d_%d o;", n, nz, n, nz, n, nz];
        for (int i = 0; i < n; i++) [s appendFormat:@" o.c%d = val(in.pos, in.pid, %d, %s);", i, i, nz ? "true" : "false"];
        [s appendString:@" return o; }\n"];
    }
    return s;
}

// ---------------------------------------------------------------- cases
enum { LA_LOAD, LA_CLEAR, LA_DC };
enum { SA_STORE, SA_DC, SA_RESOLVE, SA_STORE_RESOLVE };
enum { ST_PASSES, ST_MERGED, ST_LISTS, ST_PASSES_CB, ST_ALU };
enum { VS_COVER, VS_GRID };
enum { OCC_NONE, OCC_RESET, OCC_ACCUM };
static const char *laN[] = { "load", "clear", "dontcare" };
static const char *saN[] = { "store", "dontcare", "resolve", "store+resolve" };

typedef struct {
    const char *group, *name;
    int w, h;
    int ncol; MTLPixelFormat col[6];
    MTLPixelFormat dfmt;     // Invalid = none; Depth32Float_Stencil8 also binds the stencil attachment
    int samples;
    BOOL memoryless;         // colour + depth memoryless
    BOOL extraOut;           // + a private RGBA8 attachment, Clear/Store (the checked output of memoryless cases)
    BOOL pfv;                // MTLTextureUsagePixelFormatView on colour targets
    BOOL noise;              // incompressible fragment output
    int load, store;         // actions of every pass (first pass: Load -> Clear; last pass always stores)
    int structure, P, D;     // P passes / lists, D draws in total
    int vs, occ;
    int sync;                // SY_GLOBAL (--sync), SY_BAR, SY_NONE, SY_FF
} Case;
enum { SY_GLOBAL, SY_BAR, SY_NONE, SY_FF };
static const char *syN[] = { "?", "bar", "none", "ff" };
static int gSync = SY_BAR;

typedef struct {
    NSMutableArray<id<MTLTexture>> *col, *res;   // res[i] = NSNull when no resolve
    id<MTLTexture> ds, out;
    id<MTLBuffer> vis;
    id<MTLRenderPipelineState> pso;
    id<MTLDepthStencilState> dss;
    NSMutableArray *allocs;                       // for residency removal
} Tgt;

// ---------------------------------------------------------------- context
static id<MTLDevice> dev;
static id<MTLCommandQueue> cq;
static id<MTL4CommandQueue> q4;
static id<MTLResidencySet> rs;
static NSMutableArray<id<MTL4CommandAllocator>> *allocs;
static id<MTLLibrary> lib;
static id<MTLComputePipelineState> csAlu;
static id<MTLBuffer> heatOut, heatArgs, aluOut, aluArgs;
static id<MTL4ArgumentTable> heatTable, aluTable;
static id<MTLSharedEvent> heatEv; static uint64_t heatVal;
static id<MTL4CommandAllocator> heatAlloc;
static NSMutableDictionary *pipes;

static void die(NSString *msg, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", msg.UTF8String, e.localizedDescription.UTF8String ?: ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) { if (n <= 0) return 0; double *t = malloc(n * sizeof *t); memcpy(t, v, n * sizeof *t);
    qsort(t, n, sizeof *t, cmpd); double m = n & 1 ? t[n / 2] : (t[n / 2 - 1] + t[n / 2]) / 2; free(t); return m; }

static void ctxInit(void) {
    dev = MTLCreateSystemDefaultDevice();
    if (![dev supportsFamily:MTLGPUFamilyMetal4]) die(@"no Metal 4", nil);
    cq = [dev newCommandQueueWithMaxCommandBufferCount:128];
    q4 = [dev newMTL4CommandQueue];
    NSError *e = nil;
    MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new]; rd.initialCapacity = 256;
    rs = [dev newResidencySetWithDescriptor:rd error:&e]; if (!rs) die(@"residency set", e);
    [q4 addResidencySet:rs];
    allocs = [NSMutableArray array];
    for (int i = 0; i < 64; i++) [allocs addObject:[dev newCommandAllocator]];
    lib = [dev newLibraryWithSource:[kShaders stringByAppendingString:fragSource()] options:nil error:&e];
    if (!lib) die(@"shader compile", e);
    csAlu = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_alu"] error:&e]; if (!csAlu) die(@"cs", e);
    heatOut = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
    heatArgs = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
    aluOut = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
    aluArgs = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
    for (id<MTLBuffer> b in @[heatOut, heatArgs, aluOut, aluArgs]) [rs addAllocation:b];
    [rs commit];
    MTL4ArgumentTableDescriptor *td = [MTL4ArgumentTableDescriptor new]; td.maxBufferBindCount = 2;
    heatTable = [dev newArgumentTableWithDescriptor:td error:&e]; if (!heatTable) die(@"table", e);
    [heatTable setAddress:heatOut.gpuAddress atIndex:0]; [heatTable setAddress:heatArgs.gpuAddress atIndex:1];
    aluTable = [dev newArgumentTableWithDescriptor:td error:&e]; if (!aluTable) die(@"table", e);
    [aluTable setAddress:aluOut.gpuAddress atIndex:0]; [aluTable setAddress:aluArgs.gpuAddress atIndex:1];
    heatEv = [dev newSharedEvent];
    heatAlloc = [dev newCommandAllocator];
    pipes = [NSMutableDictionary dictionary];
}

// ---------------------------------------------------------------- heater (same work on either queue)
static const MTLSize kHeatGrid = { 64 * 1024, 1, 1 }, kTG = { 256, 1, 1 };

static id<MTLCommandBuffer> heatClassic(void) {
    *(uint32_t *)heatArgs.contents = gHeatIters;
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
    [ce setComputePipelineState:csAlu]; [ce setBuffer:heatOut offset:0 atIndex:0]; [ce setBuffer:heatArgs offset:0 atIndex:1];
    [ce dispatchThreads:kHeatGrid threadsPerThreadgroup:kTG];
    [ce endEncoding];
    [cb encodeSignalEvent:heatEv value:++heatVal];
    [cb commit];
    return cb;
}
static void heatMTL4(void) {
    *(uint32_t *)heatArgs.contents = gHeatIters;
    [heatAlloc reset];
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:heatAlloc]; [cb useResidencySet:rs];
    id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
    [ce setComputePipelineState:csAlu]; [ce setArgumentTable:heatTable];
    [ce dispatchThreads:kHeatGrid threadsPerThreadgroup:kTG];
    [ce endEncoding]; [cb endCommandBuffer];
    [q4 commit:&cb count:1];
    [q4 signalEvent:heatEv value:++heatVal];
    [q4 waitForEvent:heatEv value:heatVal];
}
static void calibrateHeater(void) {
    uint32_t iters = 256;
    for (int round = 0; round < 14; round++) {
        *(uint32_t *)heatArgs.contents = iters;
        id<MTLCommandBuffer> cb = [cq commandBuffer];
        id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
        [ce setComputePipelineState:csAlu]; [ce setBuffer:heatOut offset:0 atIndex:0]; [ce setBuffer:heatArgs offset:0 atIndex:1];
        [ce dispatchThreads:kHeatGrid threadsPerThreadgroup:kTG]; [ce endEncoding];
        [cb commit]; [cb waitUntilCompleted];
        double ms = (cb.GPUEndTime - cb.GPUStartTime) * 1000.0; if (ms <= 0) ms = 0.001;
        double scale = gHeatMs / ms; if (scale > 8) scale = 8; if (scale < 0.125) scale = 0.125;
        iters = (uint32_t)(iters * scale); if (iters < 1) iters = 1;
        if (round >= 6 && ms > gHeatMs * 0.8 && ms < gHeatMs * 1.25) break;
    }
    gHeatIters = iters;
    fprintf(stderr, "heater: %u iterations for ~%.2f ms\n", gHeatIters, gHeatMs);
}

// ---------------------------------------------------------------- targets
static int bpp(MTLPixelFormat f) {
    switch (f) { case MTLPixelFormatRGBA16Float: return 8; default: return 4; }
}
static NSString *fmtName(MTLPixelFormat f) {
    switch (f) {
        case MTLPixelFormatRGBA8Unorm: return @"rgba8"; case MTLPixelFormatRGBA16Float: return @"rgba16f";
        case MTLPixelFormatRGB10A2Unorm: return @"rgb10a2"; case MTLPixelFormatRG11B10Float: return @"rg11b10f";
        case MTLPixelFormatDepth32Float: return @"d32"; case MTLPixelFormatDepth32Float_Stencil8: return @"d32s8";
        default: return @"?";
    }
}

static id<MTLTexture> newTex(const Case *c, Tgt *t, MTLPixelFormat f, int samples, BOOL memless, BOOL colour) {
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:c->w height:c->h mipmapped:NO];
    if (samples > 1) { d.textureType = MTLTextureType2DMultisample; d.sampleCount = samples; }
    d.storageMode = memless ? MTLStorageModeMemoryless : MTLStorageModePrivate;
    d.usage = MTLTextureUsageRenderTarget | (memless ? 0 : MTLTextureUsageShaderRead) | (colour && c->pfv && !memless ? MTLTextureUsagePixelFormatView : 0);
    if (c->sync == SY_NONE) d.hazardTrackingMode = MTLHazardTrackingModeUntracked;
    id<MTLTexture> tex = [dev newTextureWithDescriptor:d];
    if (!tex) die(@"texture", nil);
    if (!memless) { [rs addAllocation:tex]; [t->allocs addObject:tex]; }
    return tex;
}

static id<MTLRenderPipelineState> pipeFor(const Case *c) {
    int n = c->ncol + (c->extraOut ? 1 : 0);
    NSMutableString *key = [NSMutableString stringWithFormat:@"%d|%d|%d|%lu|%d|", c->vs, c->samples, c->noise, (unsigned long)c->dfmt, n];
    for (int i = 0; i < c->ncol; i++) [key appendFormat:@"%lu,", (unsigned long)c->col[i]];
    id<MTLRenderPipelineState> p = pipes[key];
    if (p) return p;
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [lib newFunctionWithName:c->vs == VS_GRID ? @"vs_grid" : @"vs_cover"];
    if (n) d.fragmentFunction = [lib newFunctionWithName:[NSString stringWithFormat:@"fs_%d_%d", n, c->noise ? 1 : 0]];
    for (int i = 0; i < c->ncol; i++) d.colorAttachments[i].pixelFormat = c->col[i];
    if (c->extraOut) d.colorAttachments[c->ncol].pixelFormat = MTLPixelFormatRGBA8Unorm;
    if (c->dfmt) d.depthAttachmentPixelFormat = c->dfmt;
    if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) d.stencilAttachmentPixelFormat = c->dfmt;
    d.rasterSampleCount = c->samples;
    NSError *e = nil;
    p = [dev newRenderPipelineStateWithDescriptor:d error:&e]; if (!p) die(@"pipeline", e);
    pipes[key] = p;
    return p;
}

static Tgt makeTargets(const Case *c) {
    Tgt t = { .col = [NSMutableArray array], .res = [NSMutableArray array], .allocs = [NSMutableArray array] };
    if (c->structure == ST_ALU) return t;
    for (int i = 0; i < c->ncol; i++) {
        [t.col addObject:newTex(c, &t, c->col[i], c->samples, c->memoryless, YES)];
        [t.res addObject:c->samples > 1 ? newTex(c, &t, c->col[i], 1, NO, YES) : (id)[NSNull null]];
    }
    if (c->dfmt) t.ds = newTex(c, &t, c->dfmt, c->samples, c->memoryless, NO);
    if (c->extraOut) {
        Case o = *c; o.pfv = NO;
        t.out = newTex(&o, &t, MTLPixelFormatRGBA8Unorm, c->samples, NO, YES);
    }
    if (c->occ) {
        t.vis = [dev newBufferWithLength:(NSUInteger)c->D * 8 options:MTLResourceStorageModeShared];
        [rs addAllocation:t.vis]; [t.allocs addObject:t.vis];
    }
    [rs commit];
    t.pso = pipeFor(c);
    if (c->dfmt) {
        MTLDepthStencilDescriptor *dd = [MTLDepthStencilDescriptor new];
        dd.depthWriteEnabled = YES;
        dd.depthCompareFunction = c->load == LA_DC ? MTLCompareFunctionAlways : MTLCompareFunctionLessEqual;
        if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) {
            MTLStencilDescriptor *sd = [MTLStencilDescriptor new];
            sd.stencilCompareFunction = MTLCompareFunctionAlways;
            sd.depthStencilPassOperation = MTLStencilOperationReplace;
            dd.frontFaceStencil = sd; dd.backFaceStencil = sd;
        }
        t.dss = [dev newDepthStencilStateWithDescriptor:dd];
    }
    return t;
}
static void freeTargets(Tgt *t) {
    for (id a in t->allocs) [rs removeAllocation:a];
    [rs commit];
}

// ---------------------------------------------------------------- pass description, shared by both arms
static MTLStoreAction colStore(const Case *c, BOOL last) {
    BOOL ms = c->samples > 1;
    if (!ms) {
        if (c->memoryless) return MTLStoreActionDontCare;
        return last || c->store == SA_STORE ? MTLStoreActionStore : MTLStoreActionDontCare;
    }
    if (last) return (c->store == SA_STORE || c->store == SA_STORE_RESOLVE) && !c->memoryless ? MTLStoreActionStoreAndMultisampleResolve
                                                                                               : MTLStoreActionMultisampleResolve;
    switch (c->store) {
        case SA_STORE: return MTLStoreActionStore;
        case SA_DC: return MTLStoreActionDontCare;
        case SA_RESOLVE: return MTLStoreActionMultisampleResolve;
        default: return MTLStoreActionStoreAndMultisampleResolve;
    }
}

static void configPass(const Case *c, const Tgt *t, int i, int P, MTLRenderPassColorAttachmentDescriptorArray *ca,
                       MTLRenderPassDepthAttachmentDescriptor *da, MTLRenderPassStencilAttachmentDescriptor *sa) {
    BOOL first = i == 0, last = i == P - 1;
    MTLLoadAction la = c->load == LA_LOAD ? MTLLoadActionLoad : c->load == LA_CLEAR ? MTLLoadActionClear : MTLLoadActionDontCare;
    if (first && la == MTLLoadActionLoad) la = MTLLoadActionClear;
    for (int j = 0; j < c->ncol; j++) {
        ca[j].texture = t->col[j];
        ca[j].loadAction = la;
        ca[j].clearColor = MTLClearColorMake(0.1 + 0.1 * j, 0.2, 0.3, 1);
        ca[j].storeAction = colStore(c, last);
        if (c->samples > 1) ca[j].resolveTexture = t->res[j];
    }
    if (t->out) {
        ca[c->ncol].texture = t->out;
        ca[c->ncol].loadAction = MTLLoadActionClear;
        ca[c->ncol].clearColor = MTLClearColorMake(0, 0, 0, 1);
        ca[c->ncol].storeAction = MTLStoreActionStore;
    }
    if (t->ds) {
        BOOL keep = !c->memoryless && (last || c->store == SA_STORE || c->store == SA_STORE_RESOLVE);
        da.texture = t->ds; da.loadAction = la; da.clearDepth = 1.0;
        da.storeAction = keep ? MTLStoreActionStore : MTLStoreActionDontCare;
        if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) {
            sa.texture = t->ds; sa.loadAction = la; sa.clearStencil = 0;
            sa.storeAction = keep ? MTLStoreActionStore : MTLStoreActionDontCare;
        }
    }
}

// Draws [g0, g1) into an encoder of either API (the selectors are the same).
static void encodeDraws(id e, const Case *c, const Tgt *t, int g0, int g1) {
    [e setRenderPipelineState:t->pso];
    if (t->dss) { [e setDepthStencilState:t->dss]; if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) [e setStencilReferenceValue:0x5A]; }
    for (int g = g0; g < g1; g++) {
        if (c->occ) [e setVisibilityResultMode:MTLVisibilityResultModeCounting offset:(NSUInteger)g * 8];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:g];
    }
    if (c->occ) [e setVisibilityResultMode:MTLVisibilityResultModeDisabled offset:0];
}

static int partStart(const Case *c, int i, int P) { int per = c->D / P, rem = c->D % P; return i * per + (i < rem ? i : rem); }

// ---------------------------------------------------------------- the two arms
static MTLRenderPassDescriptor *classicRP(const Case *c, const Tgt *t, int i, int P) {
    MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
    configPass(c, t, i, P, rp.colorAttachments, rp.depthAttachment, rp.stencilAttachment);
    if (c->occ) { rp.visibilityResultBuffer = t->vis; rp.visibilityResultType = c->occ == OCC_ACCUM ? MTLVisibilityResultTypeAccumulate : MTLVisibilityResultTypeReset; }
    rp.renderTargetWidth = c->w; rp.renderTargetHeight = c->h;
    if (!c->ncol && !t->out) rp.defaultRasterSampleCount = c->samples;
    return rp;
}
static MTL4RenderPassDescriptor *mtl4RP(const Case *c, const Tgt *t, int i, int P) {
    MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
    configPass(c, t, i, P, rp.colorAttachments, rp.depthAttachment, rp.stencilAttachment);
    if (c->occ) { rp.visibilityResultBuffer = t->vis; rp.visibilityResultType = c->occ == OCC_ACCUM ? MTLVisibilityResultTypeAccumulate : MTLVisibilityResultTypeReset; }
    rp.renderTargetWidth = c->w; rp.renderTargetHeight = c->h;
    if (!c->ncol && !t->out) rp.defaultRasterSampleCount = c->samples;
    return rp;
}

static uint32_t aluIters = 2000;

// Encodes + commits one classic frame; returns GPU ms (first CB start -> last CB end).
static double frameClassic(const Case *c, const Tgt *t, BOOL heat) {
    if (c->occ) memset(t->vis.contents, 0, t->vis.length);
    if (heat) heatClassic();
    NSMutableArray<id<MTLCommandBuffer>> *cbs = [NSMutableArray array];
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    if (heat) [cb encodeWaitForEvent:heatEv value:heatVal];
    [cbs addObject:cb];
    switch (c->structure) {
        case ST_ALU: {
            *(uint32_t *)aluArgs.contents = aluIters;
            id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
            [ce setComputePipelineState:csAlu]; [ce setBuffer:aluOut offset:0 atIndex:0]; [ce setBuffer:aluArgs offset:0 atIndex:1];
            [ce dispatchThreads:kHeatGrid threadsPerThreadgroup:kTG]; [ce endEncoding];
            break;
        }
        case ST_MERGED: {
            id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:classicRP(c, t, 0, 1)];
            encodeDraws(e, c, t, 0, c->D); [e endEncoding];
            break;
        }
        case ST_LISTS: {
            id<MTLParallelRenderCommandEncoder> pe = [cb parallelRenderCommandEncoderWithDescriptor:classicRP(c, t, 0, 1)];
            NSMutableArray *subs = [NSMutableArray array];
            for (int i = 0; i < c->P; i++) [subs addObject:[pe renderCommandEncoder]];
            for (int i = 0; i < c->P; i++) { encodeDraws(subs[i], c, t, partStart(c, i, c->P), partStart(c, i + 1, c->P)); [subs[i] endEncoding]; }
            [pe endEncoding];
            break;
        }
        case ST_PASSES:
        case ST_PASSES_CB:
            for (int i = 0; i < c->P; i++) {
                if (i && c->structure == ST_PASSES_CB) { cb = [cq commandBuffer]; [cbs addObject:cb]; }
                id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:classicRP(c, t, i, c->P)];
                encodeDraws(e, c, t, partStart(c, i, c->P), partStart(c, i + 1, c->P)); [e endEncoding];
            }
            break;
    }
    for (id<MTLCommandBuffer> b in cbs) [b commit];
    [cbs.lastObject waitUntilCompleted];
    [cbs.firstObject waitUntilCompleted];
    for (id<MTLCommandBuffer> b in cbs) if (b.error) die(@"classic GPU error", b.error);
    return (cbs.lastObject.GPUEndTime - cbs.firstObject.GPUStartTime) * 1000.0;
}

static id<MTL4CommandBuffer> newCB4(int ai) {
    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:allocs[ai]];
    [cb useResidencySet:rs];
    return cb;
}
static void barrier4(id<MTL4RenderCommandEncoder> e, const Case *c, int i) {
    if (i && c->sync == SY_BAR)
        [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageVertex | MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
    if (i && c->sync == SY_FF)
        [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
}

static double frameMTL4(const Case *c, const Tgt *t, BOOL heat) {
    if (c->occ) memset(t->vis.contents, 0, t->vis.length);
    for (int i = 0; i < 64 && i <= c->P; i++) [allocs[i] reset];
    if (heat) heatMTL4();
    id<MTL4CommandBuffer> arr[64]; NSUInteger n = 0;
    id<MTL4CommandBuffer> cb = newCB4(0); arr[n++] = cb;
    switch (c->structure) {
        case ST_ALU: {
            *(uint32_t *)aluArgs.contents = aluIters;
            id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
            [ce setComputePipelineState:csAlu]; [ce setArgumentTable:aluTable];
            [ce dispatchThreads:kHeatGrid threadsPerThreadgroup:kTG]; [ce endEncoding];
            break;
        }
        case ST_MERGED: {
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:mtl4RP(c, t, 0, 1)];
            encodeDraws(e, c, t, 0, c->D); [e endEncoding];
            break;
        }
        case ST_LISTS: {   // one logical pass suspended/resumed across P command buffers, committed together
            MTL4RenderPassDescriptor *rp = mtl4RP(c, t, 0, 1);
            for (int i = 0; i < c->P; i++) {
                if (i) { [cb endCommandBuffer]; cb = newCB4(i); arr[n++] = cb; }
                MTL4RenderEncoderOptions o = (i > 0 ? MTL4RenderEncoderOptionResuming : 0) | (i < c->P - 1 ? MTL4RenderEncoderOptionSuspending : 0);
                id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp options:o];
                encodeDraws(e, c, t, partStart(c, i, c->P), partStart(c, i + 1, c->P)); [e endEncoding];
            }
            break;
        }
        case ST_PASSES:
        case ST_PASSES_CB:
            for (int i = 0; i < c->P; i++) {
                if (i && c->structure == ST_PASSES_CB) { [cb endCommandBuffer]; cb = newCB4(i); arr[n++] = cb; }
                id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:mtl4RP(c, t, i, c->P)];
                barrier4(e, c, i);
                encodeDraws(e, c, t, partStart(c, i, c->P), partStart(c, i + 1, c->P)); [e endEncoding];
            }
            break;
    }
    [cb endCommandBuffer];
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block double ms = 0; __block NSError *err = nil;
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { ms = (fb.GPUEndTime - fb.GPUStartTime) * 1000.0; err = fb.error; dispatch_semaphore_signal(sem); }];
    [q4 commit:arr count:n options:o];
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    if (err) die(@"MTL4 GPU error", err);
    return ms;
}

static double frame(int arm, const Case *c, const Tgt *t, BOOL heat) {
    @autoreleasepool { return arm ? frameMTL4(c, t, heat) : frameClassic(c, t, heat); }
}

// ---------------------------------------------------------------- correctness
static uint64_t fnv(const uint8_t *p, size_t n, uint64_t h) { for (size_t i = 0; i < n; i++) { h ^= p[i]; h *= 1099511628211ull; } return h; }

// Hash of rows [0,h) x columns [x0,x1) of one texture plane (blit to a shared buffer on the classic queue).
static uint64_t hashTex(id<MTLTexture> tex, int x0, int x1, MTLBlitOption opt, int pixBytes) {
    NSUInteger w = tex.width, h = tex.height, row = w * pixBytes;
    id<MTLBuffer> b = [dev newBufferWithLength:row * h options:MTLResourceStorageModeShared];
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    id<MTLBlitCommandEncoder> be = [cb blitCommandEncoder];
    [be copyFromTexture:tex sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, 1)
               toBuffer:b destinationOffset:0 destinationBytesPerRow:row destinationBytesPerImage:row * h options:opt];
    [be endEncoding]; [cb commit]; [cb waitUntilCompleted];
    if (cb.error) die(@"readback", cb.error);
    uint64_t hs = 1469598103934665603ull;
    for (NSUInteger y = 0; y < h; y++) hs = fnv((uint8_t *)b.contents + y * row + x0 * pixBytes, (size_t)(x1 - x0) * pixBytes, hs);
    return hs;
}

// Garbage in every readable target, so an arm that writes nothing can't match.
static void prefill(const Case *c, const Tgt *t) {
    if (c->structure == ST_ALU) { memset(aluOut.contents, 0x5C, aluOut.length); return; }
    id<MTLCommandBuffer> cb = [cq commandBuffer];
    NSMutableArray *list = [NSMutableArray array];
    for (int i = 0; i < c->ncol; i++) { if (!c->memoryless) [list addObject:t->col[i]]; if (t->res[i] != (id)[NSNull null]) [list addObject:t->res[i]]; }
    if (t->out) [list addObject:t->out];
    for (id<MTLTexture> tex in list) {
        MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
        rp.colorAttachments[0].texture = tex; rp.colorAttachments[0].loadAction = MTLLoadActionClear;
        rp.colorAttachments[0].clearColor = MTLClearColorMake(0.77, 0.33, 0.55, 0.11); rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        [[cb renderCommandEncoderWithDescriptor:rp] endEncoding];
    }
    if (t->ds && !c->memoryless) {
        MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
        rp.depthAttachment.texture = t->ds; rp.depthAttachment.loadAction = MTLLoadActionClear; rp.depthAttachment.clearDepth = 0.123;
        rp.depthAttachment.storeAction = MTLStoreActionStore;
        if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) {
            rp.stencilAttachment.texture = t->ds; rp.stencilAttachment.loadAction = MTLLoadActionClear;
            rp.stencilAttachment.clearStencil = 0x33; rp.stencilAttachment.storeAction = MTLStoreActionStore;
        }
        [[cb renderCommandEncoderWithDescriptor:rp] endEncoding];
    }
    [cb commit]; [cb waitUntilCompleted];
    if (t->vis) memset(t->vis.contents, 0xA5, t->vis.length);
}

// Hashes of everything the frame defines.
static NSArray<NSNumber *> *hashes(const Case *c, const Tgt *t) {
    NSMutableArray *a = [NSMutableArray array];
    if (c->structure == ST_ALU) { [a addObject:@(fnv(aluOut.contents, 4096, 1469598103934665603ull))]; return a; }
    // Fully defined unless the load action is DontCare, or Load follows a DontCare store; then only the last
    // pass's coverage, x in [0.1, 0.9] for VS_COVER (kept away from the edges), all of it for VS_GRID.
    BOOL full = c->load == LA_CLEAR || (c->load == LA_LOAD && (c->store == SA_STORE || c->store == SA_STORE_RESOLVE)) || c->vs == VS_GRID;
    int x0 = full ? 0 : (int)(c->w * 0.12), x1 = full ? c->w : (int)(c->w * 0.88);
    for (int i = 0; i < c->ncol; i++) {
        id<MTLTexture> tex = c->samples > 1 ? t->res[i] : (c->memoryless ? nil : t->col[i]);
        if (tex) [a addObject:@(hashTex(tex, x0, x1, MTLBlitOptionNone, bpp(c->col[i])))];
    }
    if (t->out) [a addObject:@(hashTex(t->out, 0, c->w, MTLBlitOptionNone, 4))];
    if (t->ds && !c->memoryless && c->samples == 1) {
        if (c->dfmt == MTLPixelFormatDepth32Float_Stencil8) {
            [a addObject:@(hashTex(t->ds, x0, x1, MTLBlitOptionDepthFromDepthStencil, 4))];
            [a addObject:@(hashTex(t->ds, x0, x1, MTLBlitOptionStencilFromDepthStencil, 1))];
        } else [a addObject:@(hashTex(t->ds, x0, x1, MTLBlitOptionNone, 4))];
    }
    if (t->vis) [a addObject:@(fnv(t->vis.contents, t->vis.length, 1469598103934665603ull))];
    return a;
}

// "OK" when both arms produce the same hashes and the first one changed from the prefill.
static const char *verify(const Case *c, const Tgt *t) {
    prefill(c, t);
    NSArray *pre = hashes(c, t);
    NSArray *h[2];
    for (int arm = 0; arm < 2; arm++) { prefill(c, t); frame(arm, c, t, NO); h[arm] = hashes(c, t); }
    if (c->sync == SY_NONE) {   // racy on purpose: which arm differs from a synchronised (ff) MTL4 frame?
        Case r = *c; r.sync = SY_FF;
        prefill(&r, t); frame(1, &r, t, NO);
        NSArray *ref = hashes(&r, t);
        BOOL ok0 = [h[0] isEqualToArray:ref], ok1 = [h[1] isEqualToArray:ref];
        return ok0 && ok1 ? "OK" : ok0 ? "RACE(mtl4 wrong)" : ok1 ? "RACE(classic wrong)" : "RACE(both wrong)";
    }
    if (![h[0] isEqualToArray:h[1]]) {
        fprintf(stderr, "  VERIFY MISMATCH %s/%s:", c->group, c->name);
        for (NSUInteger i = 0; i < h[0].count; i++) fprintf(stderr, " %016llx/%016llx", [h[0][i] unsignedLongLongValue], [h[1][i] unsignedLongLongValue]);
        fprintf(stderr, "\n");
        return "MISMATCH";
    }
    if (!h[0].count || [h[0][0] isEqual:pre[0]]) return "UNWRITTEN";
    return "OK";
}

// ---------------------------------------------------------------- timing
static double blockRun(int arm, const Case *c, const Tgt *t, double *samples, double *mhz) {
    CFDictionaryRef s0 = gFreqOK ? gpuf_sample(&gF) : NULL;
    for (int k = 0; k < gReps; k++) samples[k] = frame(arm, c, t, gHeatIters > 0);
    *mhz = 0;
    if (gFreqOK) {
        CFDictionaryRef s1 = gpuf_sample(&gF);
        gpuf_delta d; gpuf_diff(s0, s1, &d);
        double act, top; gpuf_stats(&gF, &d, &act, mhz, &top);
        CFRelease(s0); CFRelease(s1);
    }
    return median(samples, gReps);
}

static void runCase(Case c) {
    if (c.sync == SY_GLOBAL) c.sync = gSync;
    @autoreleasepool {
        Tgt t = makeTargets(&c);
        const char *ok = verify(&c, &t);
        for (int arm = 0; arm < 2; arm++) for (int k = 0; k < gWarm; k++) frame(arm, &c, &t, gHeatIters > 0);
        double ms[2][64], mz[2][64], buf[2][128], tmp[64];
        int R = gRounds > 64 ? 64 : gRounds;
        for (int r = 0; r < R; r++) {
            int order[4] = { r & 1, !(r & 1), !(r & 1), r & 1 };
            int cnt[2] = { 0, 0 }; double mzs[2] = { 0, 0 };
            for (int b = 0; b < 4; b++) {
                int arm = order[b]; double m;
                blockRun(arm, &c, &t, tmp, &m);
                memcpy(&buf[arm][cnt[arm]], tmp, gReps * sizeof(double)); cnt[arm] += gReps;
                mzs[arm] += m / 2;
            }
            for (int arm = 0; arm < 2; arm++) { ms[arm][r] = median(buf[arm], cnt[arm]); mz[arm][r] = mzs[arm]; }
            printf("R,%s,\"%s\",%s,%d,%.2f,%.2f,%.0f,%.0f\n", c.group, c.name, syN[c.sync], r, ms[0][r] * 1000, ms[1][r] * 1000, mz[0][r], mz[1][r]);
        }
        // Summary over clock-matched rounds.
        double km[2][64], kz[2][64], kc[2][64], kr[64]; int K = 0;
        for (int r = 0; r < R; r++) {
            double a = mz[0][r], b = mz[1][r];
            if (gFreqOK && (a <= 0 || b <= 0 || fabs(a - b) / fmax(a, b) > 0.10)) continue;
            for (int arm = 0; arm < 2; arm++) { km[arm][K] = ms[arm][r]; kz[arm][K] = mz[arm][r]; kc[arm][K] = gFreqOK ? ms[arm][r] * mz[arm][r] / 1000 : ms[arm][r]; }
            kr[K] = kc[1][K] / kc[0][K]; K++;
        }
        double us0 = median(km[0], K) * 1000, us1 = median(km[1], K) * 1000;
        double z0 = median(kz[0], K), z1 = median(kz[1], K), c0 = median(kc[0], K), c1 = median(kc[1], K), rr = median(kr, K);
        printf("S,%s,\"%s\",%s,%d/%d,%.1f,%.1f,%.0f,%.0f,%.4f,%.4f,%.3f,%s\n", c.group, c.name, syN[c.sync], K, R, us0, us1, z0, z1, c0, c1, rr, ok);
        fprintf(stderr, "%-6s %-4s %-50s %d/%d  classic %8.1f us  mtl4 %8.1f us  %4.0f/%4.0f MHz  ratio %.3f  %s\n",
                c.group, syN[c.sync], c.name, K, R, us0, us1, z0, z1, rr, ok);
        fflush(stdout);
        freeTargets(&t);
    }
}

// ---------------------------------------------------------------- mixing a classic and an MTL4 queue in one frame
// Pass 1 on one queue, pass 2 (Load, draws over it) on the other, ordered by a shared event; must equal both passes on MTL4.
static void mixTest(void) {
    Case c = { "mix", "classic->mtl4 / mtl4->classic", 1920, 1080, 1, { MTLPixelFormatRGBA8Unorm }, MTLPixelFormatDepth32Float, 1,
               .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 2, .D = 2, .vs = VS_COVER };
    Tgt t = makeTargets(&c);
    prefill(&c, &t); frame(1, &c, &t, NO);
    NSArray *ref = hashes(&c, &t);
    id<MTLSharedEvent> ev = [dev newSharedEvent]; __block uint64_t v = 0;
    const char *res[2];
    for (int dir = 0; dir < 2; dir++) {
        prefill(&c, &t);
        for (int i = 0; i < 2; i++) {
            BOOL classic = (i == 0) == (dir == 0);
            if (classic) {
                id<MTLCommandBuffer> cb = [cq commandBuffer];
                if (i) [cb encodeWaitForEvent:ev value:v];
                id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:classicRP(&c, &t, i, 2)];
                encodeDraws(e, &c, &t, i, i + 1); [e endEncoding];
                [cb encodeSignalEvent:ev value:++v]; [cb commit];
            } else {
                [allocs[i] reset];
                id<MTL4CommandBuffer> cb = newCB4(i);
                id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:mtl4RP(&c, &t, i, 2)];
                encodeDraws(e, &c, &t, i, i + 1); [e endEncoding]; [cb endCommandBuffer];
                if (i) [q4 waitForEvent:ev value:v];
                [q4 commit:&cb count:1]; [q4 signalEvent:ev value:++v];
            }
        }
        [ev waitUntilSignaledValue:v timeoutMS:5000];
        res[dir] = [hashes(&c, &t) isEqualToArray:ref] ? "OK" : "MISMATCH";
    }
    printf("M,mix,classic pass then MTL4 pass (shared event),%s\nM,mix,MTL4 pass then classic pass (shared event),%s\n", res[0], res[1]);
    fprintf(stderr, "mix: classic->mtl4 %s, mtl4->classic %s (classic-made PSO used in MTL4 encoders throughout)\n", res[0], res[1]);
    freeTargets(&t);
}

// ---------------------------------------------------------------- case table
static BOOL want(int argc, const char **argv, const char *g) {
    BOOL any = NO;
    for (int i = 1; i < argc; i++) { if (argv[i][0] == '-') { i++; continue; } any = YES; if (!strcmp(argv[i], "all") || !strcmp(argv[i], g)) return YES; }
    return !any;
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--rounds") && i + 1 < argc) gRounds = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--reps") && i + 1 < argc) gReps = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatMs = atof(argv[++i]);
            else if (!strcmp(argv[i], "--passes") && i + 1 < argc) gPasses = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--sync") && i + 1 < argc) { i++; gSync = !strcmp(argv[i], "none") ? SY_NONE : !strcmp(argv[i], "ff") ? SY_FF : SY_BAR; }
        }
        if (gReps > 32) gReps = 32;
        ctxInit();
        gFreqOK = gpuf_open(&gF);
        fprintf(stderr, "device: %s, rounds=%d reps=%d heat=%.1f ms passes=%d, gpufreq %s\n", dev.name.UTF8String, gRounds, gReps, gHeatMs, gPasses, gFreqOK ? "on" : "OFF");
        // Warm-up: ~2 s of ALU.
        { NSDate *t0 = [NSDate date]; gHeatIters = 20000;
          while (-[t0 timeIntervalSinceNow] < 2.0) @autoreleasepool { [heatClassic() waitUntilCompleted]; } gHeatIters = 0; }
        if (gHeatMs > 0) { calibrateHeater(); aluIters = gHeatIters / 4 ? gHeatIters / 4 : 1; }   // ALU control ~0.5 ms
        printf("# R,group,case,sync,round,classic_us,mtl4_us,classic_mhz,mtl4_mhz\n");
        printf("# S,group,case,sync,kept/rounds,classic_us,mtl4_us,classic_mhz,mtl4_mhz,classic_mcyc,mtl4_mcyc,ratio_mtl4/classic,verify\n");
        const int W = 1920, H = 1080, N = gPasses;
        const MTLPixelFormat F16 = MTLPixelFormatRGBA16Float, F8 = MTLPixelFormatRGBA8Unorm, D32 = MTLPixelFormatDepth32Float,
                             D32S8 = MTLPixelFormatDepth32Float_Stencil8;
#define C1(g, nm, ...) (Case){ .group = g, .name = nm, .w = W, .h = H, .samples = 1, __VA_ARGS__ }
        NSMutableArray<NSValue *> *cases = [NSMutableArray array];
#define ADD(...) do { Case _c = C1(__VA_ARGS__); [cases addObject:[NSValue valueWithBytes:&_c objCType:@encode(Case)]]; } while (0)
        if (want(argc, argv, "ctl")) {
            ADD("ctl", "compute ALU dispatch (timing parity)", .structure = ST_ALU, .P = 1, .D = 1);
            ADD("ctl", "1 pass 64x64 rgba8 clear/dontcare", .w = 64, .h = 64, .ncol = 1, .col = { F8 }, .load = LA_CLEAR, .store = SA_DC,
                .structure = ST_PASSES, .P = 1, .D = 1, .vs = VS_COVER);
        }
        if (want(argc, argv, "ls")) {
            ADD("ls", "rgba16f merged: 1 pass, N draws", .ncol = 1, .col = { F16 }, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_MERGED, .P = 1, .D = N, .vs = VS_COVER);
            int combos[][2] = { { LA_LOAD, SA_STORE }, { LA_CLEAR, SA_STORE }, { LA_DC, SA_STORE }, { LA_LOAD, SA_DC }, { LA_CLEAR, SA_DC }, { LA_DC, SA_DC } };
            for (int i = 0; i < 6; i++) {
                const char *nm = [NSString stringWithFormat:@"rgba16f N passes %s/%s", laN[combos[i][0]], saN[combos[i][1]]].UTF8String;
                ADD("ls", strdup(nm), .ncol = 1, .col = { F16 }, .load = combos[i][0], .store = combos[i][1], .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
                if (i == 0 || i == 4) for (int sy = SY_NONE; sy <= SY_FF; sy++)
                    ADD("ls", strdup(nm), .ncol = 1, .col = { F16 }, .load = combos[i][0], .store = combos[i][1], .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER, .sync = sy);
            }
        }
        if (want(argc, argv, "msaa")) {
            ADD("msaa", "1x rgba16f+d32 clear/store (reference)", .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("msaa", "4x rgba16f+d32 clear/resolve", .samples = 4, .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_CLEAR, .store = SA_RESOLVE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("msaa", "4x rgba16f+d32 clear/store+resolve", .samples = 4, .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_CLEAR, .store = SA_STORE_RESOLVE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("msaa", "4x rgba16f+d32 load/store (last resolves)", .samples = 4, .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("msaa", "4x rgba16f+d32 memoryless clear/resolve", .samples = 4, .ncol = 1, .col = { F16 }, .dfmt = D32, .memoryless = YES, .load = LA_CLEAR, .store = SA_RESOLVE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
        }
        if (want(argc, argv, "ds")) {
            ADD("ds", "d32 only load/store", .dfmt = D32, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("ds", "d32 only clear/store", .dfmt = D32, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("ds", "d32 only clear/dontcare", .dfmt = D32, .load = LA_CLEAR, .store = SA_DC, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("ds", "rgba16f+d32 load/store", .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("ds", "rgba16f+d32s8 clear/store", .ncol = 1, .col = { F16 }, .dfmt = D32S8, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("ds", "rgba16f+d32s8 load/store", .ncol = 1, .col = { F16 }, .dfmt = D32S8, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
        }
        // G-buffer: rgba8, rgb10a2, rgba16f, rg11b10f + d32s8, 512 grid draws (8x coverage).
#define GB .ncol = 4, .col = { F8, MTLPixelFormatRGB10A2Unorm, F16, MTLPixelFormatRG11B10Float }, .dfmt = D32S8, .vs = VS_GRID, .D = 512
        if (want(argc, argv, "gbuf")) {
            ADD("gbuf", "merged: 1 pass 512 draws", GB, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_MERGED, .P = 1);
            ADD("gbuf", "16 passes load/store", GB, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 16);
            ADD("gbuf", "22 lists: MTL4 suspend/resume 22 CBs; classic parallel encoder 22 subs", GB, .load = LA_CLEAR, .store = SA_STORE, .structure = ST_LISTS, .P = 22);
            ADD("gbuf", "22 passes load/store, 1 CB", GB, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 22);
            ADD("gbuf", "22 passes load/store, 22 CBs", GB, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES_CB, .P = 22);
            ADD("gbuf", "22 passes load/store, 1 CB", GB, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 22, .sync = SY_NONE);
            ADD("gbuf", "22 passes load/store, 1 CB", GB, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 22, .sync = SY_FF);
        }
        if (want(argc, argv, "mless")) {
            ADD("mless", "4x rgba16f+d32 private clear/dontcare (+rgba8 out)", .ncol = 4, .col = { F16, F16, F16, F16 }, .dfmt = D32, .extraOut = YES,
                .load = LA_CLEAR, .store = SA_DC, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            ADD("mless", "4x rgba16f+d32 memoryless clear/dontcare (+rgba8 out)", .ncol = 4, .col = { F16, F16, F16, F16 }, .dfmt = D32, .extraOut = YES, .memoryless = YES,
                .load = LA_CLEAR, .store = SA_DC, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
        }
        if (want(argc, argv, "pfv")) {
            for (int nz = 0; nz < 2; nz++) for (int pf = 0; pf < 2; pf++) {
                ADD("pfv", strdup([NSString stringWithFormat:@"rgba8 load/store %s%s", nz ? "noise" : "gradient", pf ? " +PFV" : ""].UTF8String),
                    .ncol = 1, .col = { F8 }, .pfv = pf, .noise = nz, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
                ADD("pfv", strdup([NSString stringWithFormat:@"rgba16f load/store %s%s", nz ? "noise" : "gradient", pf ? " +PFV" : ""].UTF8String),
                    .ncol = 1, .col = { F16 }, .pfv = pf, .noise = nz, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N, .vs = VS_COVER);
            }
            ADD("pfv", "gbuf 16 passes load/store +PFV", GB, .pfv = YES, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = 16);
        }
        if (want(argc, argv, "occ")) {
            const char *on[] = { "none", "counting, reset", "counting, accumulate" };
            for (int o = 0; o < 3; o++)
                ADD("occ", strdup([NSString stringWithFormat:@"rgba16f+d32 N passes x 32 draws, occlusion %s", on[o]].UTF8String),
                    .ncol = 1, .col = { F16 }, .dfmt = D32, .load = LA_LOAD, .store = SA_STORE, .structure = ST_PASSES, .P = N, .D = N * 32, .vs = VS_GRID, .occ = o);
        }
        for (NSValue *v in cases) { Case c; [v getValue:&c]; runCase(c); }
        if (want(argc, argv, "mix")) mixTest();
    }
    return 0;
}
