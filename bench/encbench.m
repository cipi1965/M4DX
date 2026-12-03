// encbench: Phase 0 microbenchmarks B1, B2, B3, B7 (see PLAN.md 2.3) on Metal 4.
// Build:  clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/encbench.m -o bench/encbench
// Run:    bench/encbench [b1|b2|b3|b7|all] [--reps N] [--heat MS]      (CSV on stdout, progress on stderr)
//         --heat MS: before every sample, run ~MS ms of ALU work on the same queue (gated by a shared event, so it never
//         overlaps the sample). Keeps GPU clocks at a game-like level instead of letting DVFS drop between short samples.
//
// Timing: every sample is ONE commit, executed alone (we wait for completion before the next),
// timed with MTL4CommitFeedback GPUStartTime/GPUEndTime. We report the median and min over reps.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>

static int gReps = 40, gWarm = 8;
static double gHeatMs = 0; static uint32_t gHeatIters = 0; static uint64_t gHeatVal = 0;

// ---------------------------------------------------------------- shaders
static NSString *kShaders = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };

// Full-screen triangle.
vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
// Quad in cell (iid % G, iid / G % G) of a G x G grid. G = 8 -> 1/64 of the target per draw.
static VOut gridQuad(uint vid, uint iid, float G) {
    const float2 c[6] = { {0,0},{1,0},{0,1},{1,0},{1,1},{0,1} };
    float2 cell = float2(iid % uint(G), (iid / uint(G)) % uint(G));
    float2 p = (cell + c[vid]) / G;
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
vertex VOut vs_small(uint vid [[vertex_id]], uint iid [[instance_id]]) { return gridQuad(vid, iid, 8.0); }
vertex VOut vs_tiny (uint vid [[vertex_id]], uint iid [[instance_id]]) { return gridQuad(vid, iid, 256.0); }
// Tiny quad whose vertex stage reads and writes a buffer (for VS->VS barrier tests).
vertex VOut vs_rw(uint vid [[vertex_id]], uint iid [[instance_id]], device atomic_uint *buf [[buffer(0)]]) {
    uint v = atomic_load_explicit(&buf[iid & 255], memory_order_relaxed);
    if (vid == 0) atomic_store_explicit(&buf[(iid + 1) & 255], v + 1, memory_order_relaxed);
    return gridQuad(vid, iid, 256.0);
}
// Heater: pure ALU, one result per thread so it isn't optimised away.
kernel void cs_heat(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid & 1023) * 1e-3f, y = 1.0f;
    for (uint i = 0; i < iters; i++) { x = fma(x, 1.000001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    if (x == 12345.0f) out[tid & 1023] = y;
}
kernel void cs_tiny(device atomic_uint *buf [[buffer(0)]], uint tid [[thread_position_in_grid]]) {
    atomic_fetch_add_explicit(&buf[tid & 255], 1u, memory_order_relaxed);
}
)MSL";

// Fragment shader with N colour outputs, generated per attachment count.
static NSString *fragSource(int n) {
    NSMutableString *s = [NSMutableString stringWithString:@"#include <metal_stdlib>\nusing namespace metal;\nstruct FOut {"];
    for (int i = 0; i < n; i++) [s appendFormat:@" half4 c%d [[color(%d)]];", i, i];
    [s appendString:@" };\nfragment FOut fs_main(float4 p [[position]]) { FOut o;"];
    for (int i = 0; i < n; i++) [s appendFormat:@" o.c%d = half4(half2(fract(p.xy * 0.01)), %d.0h / 8.0h, 1.0h);", i, i];
    [s appendString:@" return o; }\n"];
    return s;
}

// ---------------------------------------------------------------- context
typedef struct {
    int w, h, ncolor;           // ncolor colour attachments
    MTLPixelFormat colorFmt;    // same format for all colour attachments
    BOOL depth;                 // + Depth32Float
    BOOL memoryless;
} TargetCfg;

static NSString *cfgName(TargetCfg c) {
    NSString *f = c.colorFmt == MTLPixelFormatRGBA8Unorm ? @"rgba8" : c.colorFmt == MTLPixelFormatRGBA16Float ? @"rgba16f" : @"?";
    return [NSString stringWithFormat:@"%dx%d %d*%@%@%@", c.w, c.h, c.ncolor, f, c.depth ? @"+d32" : @"", c.memoryless ? @" memoryless" : @""];
}

@interface Ctx : NSObject
@property id<MTLDevice> dev;
@property id<MTL4CommandQueue> q;
@property id<MTLResidencySet> rs;
@property NSMutableArray<id<MTL4CommandAllocator>> *allocs;
@property id<MTLLibrary> lib;
@property NSMutableDictionary *pipes, *targets, *fragLibs;
@property id<MTLBuffer> scratch;
@property id<MTL4ArgumentTable> table;
@property id<MTLComputePipelineState> csTiny, csHeat;
@property id<MTLSharedEvent> heatEv;
@property id<MTL4CommandAllocator> heatAlloc;
@property id<MTL4ArgumentTable> heatTable;
@property id<MTLBuffer> heatArgs;
@end
@implementation Ctx @end

static Ctx *C;

static void die(NSString *msg, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", msg.UTF8String, e.localizedDescription.UTF8String ?: ""); exit(1); }

static void ctxInit(void) {
    C = [Ctx new];
    C.dev = MTLCreateSystemDefaultDevice();
    if (![C.dev supportsFamily:MTLGPUFamilyMetal4]) die(@"no Metal 4", nil);
    C.q = [C.dev newMTL4CommandQueue];
    MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
    rd.initialCapacity = 256;
    NSError *e = nil;
    C.rs = [C.dev newResidencySetWithDescriptor:rd error:&e]; if (!C.rs) die(@"residency set", e);
    [C.q addResidencySet:C.rs];
    C.allocs = [NSMutableArray array];
    for (int i = 0; i < 64; i++) [C.allocs addObject:[C.dev newCommandAllocator]];
    C.lib = [C.dev newLibraryWithSource:kShaders options:nil error:&e]; if (!C.lib) die(@"shader compile", e);
    C.pipes = [NSMutableDictionary dictionary]; C.targets = [NSMutableDictionary dictionary]; C.fragLibs = [NSMutableDictionary dictionary];
    C.scratch = [C.dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
    [C.rs addAllocation:C.scratch]; [C.rs commit];
    MTL4ArgumentTableDescriptor *td = [MTL4ArgumentTableDescriptor new];
    td.maxBufferBindCount = 1;
    C.table = [C.dev newArgumentTableWithDescriptor:td error:&e]; if (!C.table) die(@"arg table", e);
    [C.table setAddress:C.scratch.gpuAddress atIndex:0];
    C.csTiny = [C.dev newComputePipelineStateWithFunction:[C.lib newFunctionWithName:@"cs_tiny"] error:&e];
    if (!C.csTiny) die(@"cs pipeline", e);
    C.csHeat = [C.dev newComputePipelineStateWithFunction:[C.lib newFunctionWithName:@"cs_heat"] error:&e];
    if (!C.csHeat) die(@"heat pipeline", e);
    C.heatEv = [C.dev newSharedEvent];
    C.heatAlloc = [C.dev newCommandAllocator];
    C.heatArgs = [C.dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
    [C.rs addAllocation:C.heatArgs]; [C.rs commit];
    MTL4ArgumentTableDescriptor *hd = [MTL4ArgumentTableDescriptor new];
    hd.maxBufferBindCount = 2;
    C.heatTable = [C.dev newArgumentTableWithDescriptor:hd error:&e]; if (!C.heatTable) die(@"heat table", e);
    [C.heatTable setAddress:C.scratch.gpuAddress atIndex:0];
    [C.heatTable setAddress:C.heatArgs.gpuAddress atIndex:1];
}

// Commits the heater (iters loop count) and makes the queue wait for it before anything committed afterwards.
static void commitHeater(uint32_t iters, dispatch_semaphore_t done) {
    *(uint32_t *)C.heatArgs.contents = iters;
    [C.heatAlloc reset];
    id<MTL4CommandBuffer> cb = [C.dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:C.heatAlloc];
    [cb useResidencySet:C.rs];
    id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
    [ce setComputePipelineState:C.csHeat];
    [ce setArgumentTable:C.heatTable];
    [ce dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [ce endEncoding];
    [cb endCommandBuffer];
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    if (done) [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { dispatch_semaphore_signal(done); }];
    id<MTL4CommandBuffer> arr[1] = { cb };
    [C.q commit:arr count:1 options:o];
    [C.q signalEvent:C.heatEv value:++gHeatVal];
    [C.q waitForEvent:C.heatEv value:gHeatVal];
}

// Finds the loop count that makes the heater take about gHeatMs.
static void calibrateHeater(void) {
    uint32_t iters = 256;
    for (int round = 0; round < 12; round++) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block double ms = 0;
        *(uint32_t *)C.heatArgs.contents = iters;
        [C.heatAlloc reset];
        id<MTL4CommandBuffer> cb = [C.dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:C.heatAlloc]; [cb useResidencySet:C.rs];
        id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
        [ce setComputePipelineState:C.csHeat]; [ce setArgumentTable:C.heatTable];
        [ce dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
        [ce endEncoding]; [cb endCommandBuffer];
        MTL4CommitOptions *o = [MTL4CommitOptions new];
        [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { ms = (fb.GPUEndTime - fb.GPUStartTime) * 1000.0; dispatch_semaphore_signal(sem); }];
        id<MTL4CommandBuffer> arr[1] = { cb };
        [C.q commit:arr count:1 options:o];
        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
        if (ms <= 0) ms = 0.001;
        double scale = gHeatMs / ms; if (scale > 8) scale = 8; if (scale < 0.125) scale = 0.125;
        iters = (uint32_t)(iters * scale); if (iters < 1) iters = 1;
        if (round >= 6 && ms > gHeatMs * 0.8 && ms < gHeatMs * 1.25) break;
    }
    gHeatIters = iters;
    fprintf(stderr, "heater: %u iterations for ~%.2f ms\n", gHeatIters, gHeatMs);
}

static id<MTLRenderPipelineState> pipeFor(TargetCfg c, NSString *vs) {
    NSString *key = [NSString stringWithFormat:@"%@|%d|%lu|%d", vs, c.ncolor, (unsigned long)c.colorFmt, c.depth];
    id<MTLRenderPipelineState> p = C.pipes[key];
    if (p) return p;
    NSError *e = nil;
    id<MTLLibrary> fl = C.fragLibs[@(c.ncolor)];
    if (!fl) { fl = [C.dev newLibraryWithSource:fragSource(c.ncolor) options:nil error:&e]; if (!fl) die(@"frag compile", e); C.fragLibs[@(c.ncolor)] = fl; }
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [C.lib newFunctionWithName:vs];
    d.fragmentFunction = [fl newFunctionWithName:@"fs_main"];
    for (int i = 0; i < c.ncolor; i++) d.colorAttachments[i].pixelFormat = c.colorFmt;
    if (c.depth) d.depthAttachmentPixelFormat = MTLPixelFormatDepth32Float;
    p = [C.dev newRenderPipelineStateWithDescriptor:d error:&e]; if (!p) die(@"pipeline", e);
    C.pipes[key] = p;
    return p;
}

// Returns @[color0..colorN-1, depth?]
static NSArray<id<MTLTexture>> *targetsFor(TargetCfg c) {
    NSString *key = cfgName(c);
    NSArray *t = C.targets[key];
    if (t) return t;
    NSMutableArray *a = [NSMutableArray array];
    MTLStorageMode sm = c.memoryless ? MTLStorageModeMemoryless : MTLStorageModePrivate;
    for (int i = 0; i < c.ncolor + (c.depth ? 1 : 0); i++) {
        BOOL isDepth = i == c.ncolor;
        MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:isDepth ? MTLPixelFormatDepth32Float : c.colorFmt
                                                                                    width:c.w height:c.h mipmapped:NO];
        d.storageMode = sm;
        d.usage = MTLTextureUsageRenderTarget | (c.memoryless ? 0 : MTLTextureUsageShaderRead);
        id<MTLTexture> tex = [C.dev newTextureWithDescriptor:d];
        if (!tex) die(@"texture", nil);
        [a addObject:tex];
        if (!c.memoryless) [C.rs addAllocation:tex];
    }
    [C.rs commit];
    C.targets[key] = a;
    return a;
}

typedef enum { LS_CLEAR_STORE, LS_LOAD_STORE, LS_DONTCARE, LS_CLEAR_DONTCARE } LoadStore;
static const char *lsName[] = { "clear/store", "load/store", "dontcare/dontcare", "clear/dontcare" };

static MTL4RenderPassDescriptor *passFor(TargetCfg c, LoadStore ls) {
    NSArray<id<MTLTexture>> *t = targetsFor(c);
    MTLLoadAction la = ls == LS_LOAD_STORE ? MTLLoadActionLoad : (ls == LS_DONTCARE ? MTLLoadActionDontCare : MTLLoadActionClear);
    MTLStoreAction sa = (ls == LS_CLEAR_STORE || ls == LS_LOAD_STORE) ? MTLStoreActionStore : MTLStoreActionDontCare;
    MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
    for (int i = 0; i < c.ncolor; i++) {
        rp.colorAttachments[i].texture = t[i];
        rp.colorAttachments[i].loadAction = la;
        rp.colorAttachments[i].storeAction = sa;
        rp.colorAttachments[i].clearColor = MTLClearColorMake(0.1, 0.2, 0.3, 1);
    }
    if (c.depth) {
        rp.depthAttachment.texture = t[c.ncolor];
        rp.depthAttachment.loadAction = la;
        rp.depthAttachment.storeAction = sa;
        rp.depthAttachment.clearDepth = 1.0;
    }
    rp.renderTargetWidth = c.w; rp.renderTargetHeight = c.h;
    return rp;
}

// ---------------------------------------------------------------- timing
typedef NSArray<id<MTL4CommandBuffer>> *(^EncodeBlock)(void);

static id<MTL4CommandBuffer> newCB(int allocIndex) {
    id<MTL4CommandBuffer> cb = [C.dev newCommandBuffer];
    [cb beginCommandBufferWithAllocator:C.allocs[allocIndex]];
    [cb useResidencySet:C.rs];
    return cb;
}

static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }

// Runs the encode block warm+reps times; returns median GPU ms, writes min to *outMin.
static double timeCase(EncodeBlock enc, double *outMin) {
    double *s = calloc(gReps, sizeof(double));
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    for (int it = 0; it < gWarm + gReps; it++) {
        @autoreleasepool {
            for (id<MTL4CommandAllocator> a in C.allocs) [a reset];
            NSArray<id<MTL4CommandBuffer>> *cbs = enc();
            if (gHeatIters) commitHeater(gHeatIters, nil);
            __block double ms = 0; __block NSError *err = nil;
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
                ms = (fb.GPUEndTime - fb.GPUStartTime) * 1000.0; err = fb.error;
                dispatch_semaphore_signal(sem);
            }];
            id<MTL4CommandBuffer> arr[64]; NSUInteger n = cbs.count;
            for (NSUInteger i = 0; i < n; i++) arr[i] = cbs[i];
            [C.q commit:arr count:n options:o];
            dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
            if (err) die(@"GPU error", err);
            if (it >= gWarm) s[it - gWarm] = ms;
        }
    }
    qsort(s, gReps, sizeof(double), cmpd);
    double med = s[gReps / 2]; if (outMin) *outMin = s[0];
    free(s);
    return med;
}

typedef enum { SYNC_NONE, SYNC_FENCE_CHAIN, SYNC_QUEUE_BARRIER } SyncMode;
static const char *syncName[] = { "none", "fence-chain", "queue-barrier" };

// Encodes one render encoder; applies the chosen inter-encoder sync.
static void encodePass(id<MTL4CommandBuffer> cb, TargetCfg c, LoadStore ls, MTL4RenderEncoderOptions opt,
                       NSString *vs, int draws, int drawBase, SyncMode sync, BOOL first, id<MTLFence> fence) {
    id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:passFor(c, ls) options:opt];
    if (!first && sync == SYNC_FENCE_CHAIN) [e waitForFence:fence beforeEncoderStages:MTLStageVertex | MTLStageFragment];
    if (!first && sync == SYNC_QUEUE_BARRIER)
        [e barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageVertex | MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
    if (draws > 0) {
        [e setRenderPipelineState:pipeFor(c, vs)];
        NSUInteger vc = [vs isEqualToString:@"vs_full"] ? 3 : 6;
        for (int d = 0; d < draws; d++)
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:vc instanceCount:1 baseInstance:drawBase + d];
    }
    if (sync == SYNC_FENCE_CHAIN) [e updateFence:fence afterEncoderStages:MTLStageFragment];
    [e endEncoding];
}

static void row(const char *bench, NSString *cfg, NSString *variant, int n, double med, double mn, double perUnit) {
    printf("%s,\"%s\",\"%s\",%d,%.4f,%.4f,%.4f\n", bench, cfg.UTF8String, variant.UTF8String, n, med, mn, perUnit);
    fflush(stdout);
}

// ---------------------------------------------------------------- B1: per-encoder fixed cost
static void benchB1(void) {
    fprintf(stderr, "B1: render-encoder fixed cost\n");
    int sizes[][2] = { {1280, 720}, {1920, 1200}, {2560, 1440}, {3840, 2160} };
    TargetCfg base[] = {
        { .ncolor = 1, .colorFmt = MTLPixelFormatRGBA8Unorm },
        { .ncolor = 1, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES },
        { .ncolor = 4, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES },
        { .ncolor = 0, .depth = YES },   // depth-only (shadow-map-like)
    };
    LoadStore lss[] = { LS_CLEAR_STORE, LS_LOAD_STORE, LS_DONTCARE };
    const int N = 16;
    id<MTLFence> fence = [C.dev newFence];
    for (int si = 0; si < 4; si++) for (int bi = 0; bi < 4; bi++) for (int li = 0; li < 3; li++)
    for (int draws = 0; draws <= 1; draws++) for (int sy = 0; sy < 3; sy++) {
        TargetCfg c = base[bi]; c.w = sizes[si][0]; c.h = sizes[si][1];
        LoadStore ls = lss[li];
        double mn1, mnN;
        double t1 = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            encodePass(cb, c, ls, 0, @"vs_tiny", draws, 0, sy, YES, fence); [cb endCommandBuffer]; return @[cb]; }, &mn1);
        double tN = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            for (int i = 0; i < N; i++) encodePass(cb, c, ls, 0, @"vs_tiny", draws, i, sy, i == 0, fence);
            [cb endCommandBuffer]; return @[cb]; }, &mnN);
        NSString *v = [NSString stringWithFormat:@"%s draws=%d sync=%s", lsName[ls], draws, syncName[sy]];
        row("B1", cfgName(c), v, N, tN, mnN, (tN - t1) / (N - 1));
    }
    // Memoryless: the floor (no tile load/store traffic possible).
    for (int si = 0; si < 4; si++) {
        TargetCfg c = { .w = sizes[si][0], .h = sizes[si][1], .ncolor = 4, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES, .memoryless = YES };
        double mn1, mnN;
        double t1 = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            encodePass(cb, c, LS_CLEAR_DONTCARE, 0, @"vs_tiny", 1, 0, SYNC_NONE, YES, fence); [cb endCommandBuffer]; return @[cb]; }, &mn1);
        double tN = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            for (int i = 0; i < N; i++) encodePass(cb, c, LS_CLEAR_DONTCARE, 0, @"vs_tiny", 1, i, SYNC_NONE, YES, fence);
            [cb endCommandBuffer]; return @[cb]; }, &mnN);
        row("B1", cfgName(c), @"clear/dontcare draws=1 sync=none", N, tN, mnN, (tN - t1) / (N - 1));
    }
}

// ---------------------------------------------------------------- B2: N encoders vs 1 encoder with N x draws
static void benchB2(void) {
    fprintf(stderr, "B2: split vs merged encoders\n");
    TargetCfg cfgs[] = {
        { .w = 1920, .h = 1200, .ncolor = 1, .colorFmt = MTLPixelFormatRGBA8Unorm, .depth = YES },
        { .w = 1920, .h = 1200, .ncolor = 4, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES },
        { .w = 2048, .h = 2048, .ncolor = 0, .depth = YES },
    };
    NSArray *vss = @[@"vs_tiny", @"vs_small", @"vs_full"];
    int Ns[] = { 4, 16, 64 };
    id<MTLFence> fence = [C.dev newFence];
    for (int ci = 0; ci < 3; ci++) for (NSString *vs in vss) for (int ni = 0; ni < 3; ni++) {
        TargetCfg c = cfgs[ci]; int N = Ns[ni];
        double mn;
        double merged = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            encodePass(cb, c, LS_CLEAR_STORE, 0, vs, N, 0, SYNC_NONE, YES, fence); [cb endCommandBuffer]; return @[cb]; }, &mn);
        row("B2", cfgName(c), [NSString stringWithFormat:@"%@ merged", vs], N, merged, mn, merged / N);
        for (int sy = 0; sy < 3; sy++) {
            double split = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
                for (int i = 0; i < N; i++) encodePass(cb, c, i == 0 ? LS_CLEAR_STORE : LS_LOAD_STORE, 0, vs, 1, i, sy, i == 0, fence);
                [cb endCommandBuffer]; return @[cb]; }, &mn);
            row("B2", cfgName(c), [NSString stringWithFormat:@"%@ split sync=%s", vs, syncName[sy]], N, split, mn, (split - merged) / (N - 1));
        }
    }
}

// ---------------------------------------------------------------- B3: barrier costs
static void benchB3(void) {
    fprintf(stderr, "B3: barrier costs\n");
    const int K = 256;
    TargetCfg c = { .w = 1920, .h = 1200, .ncolor = 1, .colorFmt = MTLPixelFormatRGBA8Unorm, .depth = YES };
    // (a) Intra-render-encoder barriers between K draws whose vertex stage reads+writes a buffer.
    struct { const char *name; MTLStages after, before; } rb[] = {
        { "none", 0, 0 },
        { "V->V", MTLStageVertex, MTLStageVertex },
        { "F->V", MTLStageFragment, MTLStageVertex },
        { "F->F", MTLStageFragment, MTLStageFragment },
    };
    for (int i = 0; i < 4; i++) {
        MTLStages af = rb[i].after, bf = rb[i].before;
        double mn;
        double t = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:passFor(c, LS_CLEAR_STORE)];
            [e setRenderPipelineState:pipeFor(c, @"vs_rw")];
            [e setArgumentTable:C.table atStages:MTLRenderStageVertex];
            for (int d = 0; d < K; d++) {
                if (d && af) [e barrierAfterEncoderStages:af beforeEncoderStages:bf visibilityOptions:MTL4VisibilityOptionDevice];
                [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:d];
            }
            [e endEncoding]; [cb endCommandBuffer]; return @[cb]; }, &mn);
        row("B3", cfgName(c), [NSString stringWithFormat:@"render %d draws, intra-encoder barrier %s", K, rb[i].name], K, t, mn, t / K);
    }
    // (b) K tiny dispatches: one encoder (with/without barriers) vs K encoders (no sync / queue barrier / fence).
    const char *cn[] = { "1 encoder, no barrier", "1 encoder, Dispatch->Dispatch barrier",
                         "K encoders, no sync", "K encoders, queue barrier", "K encoders, fence chain" };
    id<MTLFence> fence = [C.dev newFence];
    for (int m = 0; m < 5; m++) {
        double mn;
        double t = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            id<MTL4ComputeCommandEncoder> e = nil;
            for (int d = 0; d < K; d++) {
                if (!e || m >= 2) {
                    if (e) { if (m == 4) [e updateFence:fence afterEncoderStages:MTLStageDispatch]; [e endEncoding]; }
                    e = [cb computeCommandEncoder];
                    [e setComputePipelineState:C.csTiny]; [e setArgumentTable:C.table];
                    if (d && m == 3) [e barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                    if (d && m == 4) [e waitForFence:fence beforeEncoderStages:MTLStageDispatch];
                } else if (m == 1) {
                    [e barrierAfterEncoderStages:MTLStageDispatch beforeEncoderStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                }
                [e dispatchThreads:MTLSizeMake(64, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            }
            [e endEncoding]; [cb endCommandBuffer]; return @[cb]; }, &mn);
        row("B3", @"compute 64 threads", [NSString stringWithFormat:@"%d dispatches, %s", K, cn[m]], K, t, mn, t / K);
    }
}

// ---------------------------------------------------------------- B7: G-buffer recorded as P command lists
static void benchB7(void) {
    fprintf(stderr, "B7: suspend/resume vs separate encoders\n");
    TargetCfg c = { .w = 1920, .h = 1200, .ncolor = 4, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES };
    const int D = 512;
    int Ps[] = { 1, 4, 8, 22 };
    id<MTLFence> fence = [C.dev newFence];
    for (int pi = 0; pi < 4; pi++) {
        int P = Ps[pi];
        int per = D / P, rem = D % P;
        double mn;
        double one = timeCase(^{ id<MTL4CommandBuffer> cb = newCB(0);
            encodePass(cb, c, LS_CLEAR_STORE, 0, @"vs_small", D, 0, SYNC_NONE, YES, fence); [cb endCommandBuffer]; return @[cb]; }, &mn);
        row("B7", cfgName(c), @"1 CB, 1 encoder (ideal)", P, one, mn, 0);
        if (P == 1) continue;
        // Suspend/resume: one logical pass across P command buffers committed together.
        double sr = timeCase(^{ NSMutableArray *a = [NSMutableArray array]; int base = 0;
            for (int i = 0; i < P; i++) {
                id<MTL4CommandBuffer> cb = newCB(i);
                MTL4RenderEncoderOptions o = (i > 0 ? MTL4RenderEncoderOptionResuming : 0) | (i < P - 1 ? MTL4RenderEncoderOptionSuspending : 0);
                int n = per + (i < rem);
                encodePass(cb, c, LS_CLEAR_STORE, o, @"vs_small", n, base, SYNC_NONE, YES, fence);
                base += n; [cb endCommandBuffer]; [a addObject:cb];
            } return a; }, &mn);
        row("B7", cfgName(c), [NSString stringWithFormat:@"%d CBs, suspend/resume", P], P, sr, mn, (sr - one) / (P - 1));
        for (int sy = 0; sy < 2; sy++) {
            double sep = timeCase(^{ NSMutableArray *a = [NSMutableArray array]; int base = 0;
                for (int i = 0; i < P; i++) {
                    id<MTL4CommandBuffer> cb = newCB(i);
                    int n = per + (i < rem);
                    encodePass(cb, c, i == 0 ? LS_CLEAR_STORE : LS_LOAD_STORE, 0, @"vs_small", n, base, sy, i == 0, fence);
                    base += n; [cb endCommandBuffer]; [a addObject:cb];
                } return a; }, &mn);
            row("B7", cfgName(c), [NSString stringWithFormat:@"%d CBs, separate encoders load/store, sync=%s", P, syncName[sy]], P, sep, mn, (sep - one) / (P - 1));
        }
    }
}

// Bring the GPU to sustained clocks before measuring: ~2 s of full-screen 4K G-buffer draws.
static void gpuWarmup(void) {
    TargetCfg c = { .w = 3840, .h = 2160, .ncolor = 4, .colorFmt = MTLPixelFormatRGBA16Float, .depth = YES };
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    NSDate *t0 = [NSDate date];
    while (-[t0 timeIntervalSinceNow] < 2.0) @autoreleasepool {
        [C.allocs[0] reset];
        id<MTL4CommandBuffer> cb = newCB(0);
        encodePass(cb, c, LS_CLEAR_STORE, 0, @"vs_full", 64, 0, SYNC_NONE, YES, nil);
        [cb endCommandBuffer];
        MTL4CommitOptions *o = [MTL4CommitOptions new];
        [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { dispatch_semaphore_signal(sem); }];
        id<MTL4CommandBuffer> arr[1] = { cb };
        [C.q commit:arr count:1 options:o];
        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    }
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        const char *which = argc > 1 ? argv[1] : "all";
        for (int i = 2; i < argc; i++) { if (!strcmp(argv[i], "--reps") && i + 1 < argc) gReps = atoi(argv[++i]);
                                           else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatMs = atof(argv[++i]); }
        ctxInit();
        fprintf(stderr, "device: %s, reps=%d\n", C.dev.name.UTF8String, gReps);
        gpuWarmup();
        if (gHeatMs > 0) calibrateHeater();
        fprintf(stderr, "heat: %.2f ms per sample\n", gHeatMs);
        printf("bench,config,variant,n,median_ms,min_ms,per_unit_ms\n");
        BOOL all = !strcmp(which, "all");
        if (all || !strcmp(which, "b1")) benchB1();
        if (all || !strcmp(which, "b2")) benchB2();
        if (all || !strcmp(which, "b3")) benchB3();
        if (all || !strcmp(which, "b7")) benchB7();
    }
    return 0;
}
