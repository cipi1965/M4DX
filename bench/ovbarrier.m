// SPDX-License-Identifier: LGPL-3.0-or-later
// ovbarrier: can the next render pass's vertex work overlap the previous pass's fragment work across
// Metal 4 render encoders, and which barrier stage masks allow it while keeping a real RT -> SRV
// dependency correct?
//
// K pairs of passes in one command buffer, laid out like M4DX's Sync emits them (queue.rs):
//   A_i: fragment-heavy full-screen pass writing RT a[i] (value i+1).
//   B_i: vertex-heavy pass (many culled triangles with a long VS loop) plus one full-screen triangle
//        whose FS reads a[i] and counts pixels that don't hold i+1 (an RT -> PIXEL_SHADER_RESOURCE
//        dependency). B_i's first draw carries a consumer queue barrier (after = Fragment, before =
//        the case's mask); B_i ends with a producer barrier (after = render stages, before = mask),
//        as Sync::end does. A_{i+1} starts with a Fragment -> Fragment queue barrier (list start /
//        attachment ordering) or nothing.
// Reported: median GPU ms of the command buffer over reps, and the mismatch count (must be 0 for any
// mask the narrowing relies on).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/ovbarrier.m -o bench/ovbarrier
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
struct P { uint iters; uint value; uint vsIters; uint pad; };
vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
// Fragment-heavy: a dependent ALU loop, then the pass value.
fragment float4 fs_heavy(VOut in [[stage_in]], constant P &p [[buffer(0)]]) {
    float x = in.pos.x * 1e-4;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    return float4(float(p.value) + min(x, 0.0), 0, 0, 1);
}
// Vertex-heavy: long loop, then a position outside the clip volume (culled, no fragment work).
vertex VOut vs_heavy(uint vid [[vertex_id]], constant P &p [[buffer(0)]]) {
    float x = float(vid) * 1e-6;
    for (uint i = 0; i < p.vsIters; i++) x = fract(x * 1.0001 + 0.37);
    VOut o; o.pos = float4(2.0 + x, 2.0, 0.5, 1.0); return o;
}
// A vertex-stage consumer: each vertex reads one texel of a[i] spread over the texture (culled output).
vertex VOut vs_check(uint vid [[vertex_id]], constant P &p [[buffer(0)]],
                     texture2d<float, access::read> t [[texture(0)]], device atomic_uint *bad [[buffer(1)]]) {
    uint2 c = uint2((vid * 37u) % t.get_width(), (vid * 101u / 7u) % t.get_height());
    if (t.read(c).x != float(p.value)) atomic_fetch_add_explicit(bad, 1u, memory_order_relaxed);
    VOut o; o.pos = float4(2.0, 2.0, 0.5, 1.0); return o;
}
// An attachment consumer: the next pass loads a[i] (LoadActionLoad) and reads it by framebuffer fetch,
// as a pass reusing the previous pass's render target does (Sync::pass's attachment rule).
fragment float4 fs_fetch(VOut in [[stage_in]], constant P &p [[buffer(0)]], float4 c [[color(0)]],
                         device atomic_uint *bad [[buffer(1)]]) {
    if (c.x != float(p.value)) atomic_fetch_add_explicit(bad, 1u, memory_order_relaxed);
    return c;
}
// The consumer: reads a[i] at this pixel, counts mismatches.
fragment float4 fs_check(VOut in [[stage_in]], constant P &p [[buffer(0)]],
                         texture2d<float, access::read> t [[texture(0)]], device atomic_uint *bad [[buffer(1)]]) {
    float v = t.read(uint2(in.pos.xy)).x;
    if (v != float(p.value)) atomic_fetch_add_explicit(bad, 1u, memory_order_relaxed);
    return float4(v, 0, 0, 1);
}
)MSL";

int main(int argc, char **argv) {
    @autoreleasepool {
        int K = 8, REPS = 15;
        uint32_t fsIters = argc > 1 ? atoi(argv[1]) : 200, vsIters = argc > 2 ? atoi(argv[2]) : 400;
        uint32_t vtx = argc > 3 ? atoi(argv[3]) : 3 * 60000;
        const int W = 1024, H = 1024;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLRenderPipelineState> (^mk)(NSString *, NSString *) = ^(NSString *v, NSString *f) {
            MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
            pd.vertexFunction = [lib newFunctionWithName:v];
            pd.fragmentFunction = [lib newFunctionWithName:f];
            pd.colorAttachments[0].pixelFormat = MTLPixelFormatR32Float;
            NSError *err = nil;
            id<MTLRenderPipelineState> ps = [dev newRenderPipelineStateWithDescriptor:pd error:&err];
            if (!ps) { NSLog(@"%@", err); exit(1); }
            return ps;
        };
        id<MTLRenderPipelineState> psA = mk(@"vs_full", @"fs_heavy"), psV = mk(@"vs_heavy", @"fs_heavy"),
                                   psC = mk(@"vs_full", @"fs_check"), psVC = mk(@"vs_check", @"fs_heavy"), psF = mk(@"vs_full", @"fs_fetch");
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al = [dev newCommandAllocator];
        id<MTLBuffer> bad = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        id<MTLBuffer> params = [dev newBufferWithLength:256 * 64 options:MTLResourceStorageModeShared];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float width:W height:H mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
        NSMutableArray<id<MTLTexture>> *a = [NSMutableArray new], *b = [NSMutableArray new];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
        for (int i = 0; i < K; i++) {
            [a addObject:[dev newTextureWithDescriptor:td]]; [b addObject:[dev newTextureWithDescriptor:td]];
            [rs addAllocation:a[i]]; [rs addAllocation:b[i]];
        }
        [rs addAllocation:bad]; [rs addAllocation:params]; [rs commit]; [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2; atd.maxTextureBindCount = 1;
        NSMutableArray<id<MTL4ArgumentTable>> *ats = [NSMutableArray new];
        uint32_t *pp = params.contents;
        for (int i = 0; i < 2 * K; i++) {
            id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
            int pass = i / 2;
            pp[i * 16 + 0] = fsIters; pp[i * 16 + 1] = pass + 1; pp[i * 16 + 2] = vsIters;
            [at setAddress:params.gpuAddress + i * 64 atIndex:0];
            [at setAddress:bad.gpuAddress atIndex:1];
            if (i & 1) [at setTexture:a[pass].gpuResourceID atIndex:0];
            [ats addObject:at];
        }
        const MTLStages geo = MTLStageVertex | MTLStageObject | MTLStageMesh;
        const MTLStages render = geo | MTLStageFragment | MTLStageTile;
        // mode 3: B = cheap draw, [mid-encoder queue barrier Fragment->Vertex if aBarrier == 3], VS-check draw.
        struct { const char *name; int mode; MTLStages before; int aBarrier; } cases[] = {
            { "RT reuse (Load), no barrier (wrong)", 4, 0, 1 },
            { "RT reuse (Load), Frag->Frag", 4, MTLStageFragment, 1 },
            { "RT reuse (Load), All->All", 4, MTLStageAll, 1 },
            { "VS reads, Frag->Frag only (wrong)", 3, MTLStageFragment, 1 },
            { "2nd VS pass, P Vtx->Vtx", 3, MTLStageFragment, 4 },
            { "2nd VS pass, no P (wrong)", 3, MTLStageFragment, 5 },
            { "VS reads, Frag->Frag + mid Q Frag->Vtx", 3, MTLStageFragment, 3 },
            { "VS reads, Frag->Geo|Frag at start", 3, MTLStageVertex | MTLStageFragment, 1 },
            { "A only (fragment work)", 1, 0, 0 },
            { "B only (vertex work + check)", 2, 0, 0 },
            { "no barriers (wrong; overlap bound)", 0, 0, 0 },
            { "Frag->Frag, A: none", 0, MTLStageFragment, 0 },
            { "Frag->Frag, A: Frag->Frag", 0, MTLStageFragment, 1 },
            { "Frag->Geo|Frag, A: Frag->Frag", 0, geo | MTLStageFragment, 1 },
            
            { "All->All, A: All->All", 0, MTLStageAll, 2 },
        };
        int ncases = sizeof(cases) / sizeof(cases[0]);
        printf("K=%d pairs, %dx%d R32F, fs iters %u, vs iters %u, %u vertices\n", K, W, H, fsIters, vsIters, vtx);
        for (int round = 0; round < 2; round++)
        for (int c = 0; c < ncases; c++) {
            double ms[64]; uint32_t badTotal = 0;
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                memset(bad.contents, 0, 16);
                // A new value per rep: a[i] still holds the last rep's value, so a stale read must show.
                for (int j = 0; j < 2 * K; j++) pp[j * 16 + 1] = (uint32_t)((round * 64 + r) * 100 + j / 2 + 1);
                [al reset];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al];
                for (int i = 0; i < K; i++) {
                    if (cases[c].mode != 2) {
                        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                        rp.colorAttachments[0].texture = a[i];
                        rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                        id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                        if (cases[c].aBarrier != 0 && cases[c].aBarrier != 2)
                            [enc barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
                        else if (cases[c].aBarrier == 2)
                            [enc barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:MTL4VisibilityOptionDevice];
                        [enc setRenderPipelineState:psA];
                        [enc setArgumentTable:ats[2 * i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                        if (cases[c].aBarrier)
                            [enc barrierAfterStages:render beforeQueueStages:MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
                        [enc endEncoding];
                    }
                    if (cases[c].mode != 1) {
                        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                        rp.colorAttachments[0].texture = cases[c].mode == 4 ? a[i] : b[i];
                        rp.colorAttachments[0].loadAction = cases[c].mode == 4 ? MTLLoadActionLoad : MTLLoadActionDontCare;
                        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                        id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                        MTLStages bf = cases[c].before;
                        if (bf)
                            [enc barrierAfterQueueStages:(bf == MTLStageAll ? MTLStageAll : MTLStageFragment) beforeStages:bf visibilityOptions:MTL4VisibilityOptionDevice];
                        if (cases[c].mode == 4) {
                            [enc setRenderPipelineState:psV];
                            [enc setArgumentTable:ats[2 * i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:vtx];
                            [enc setRenderPipelineState:psF];
                            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                        } else if (cases[c].mode == 3) {
                            [enc setRenderPipelineState:psV];
                            [enc setArgumentTable:ats[2 * i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                            if (cases[c].aBarrier >= 3)
                                [enc barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageVertex visibilityOptions:MTL4VisibilityOptionDevice];
                            [enc setRenderPipelineState:psVC];
                            [enc setArgumentTable:ats[2 * i + 1] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3 * 20000];
                        } else {
                        [enc setRenderPipelineState:psV];
                        [enc setArgumentTable:ats[2 * i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:vtx];
                        [enc setRenderPipelineState:psC];
                        [enc setArgumentTable:ats[2 * i + 1] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                        }
                        if (bf)
                            [enc barrierAfterStages:render beforeQueueStages:bf & (render | MTLStageDispatch | MTLStageBlit) visibilityOptions:MTL4VisibilityOptionDevice];
                        // Mode 3, aBarrier 4/5: the encoder that took the vertex wait passes it on with a
                        // Vertex -> Vertex producer barrier (4) or not (5, wrong); a second pass reads a[i]
                        // in its VS with no barrier of its own.
                        if (cases[c].mode == 3 && cases[c].aBarrier == 4)
                            [enc barrierAfterStages:geo beforeQueueStages:geo visibilityOptions:MTL4VisibilityOptionDevice];
                        [enc endEncoding];
                        if (cases[c].mode == 3 && cases[c].aBarrier >= 4) {
                            MTL4RenderPassDescriptor *rp2 = [MTL4RenderPassDescriptor new];
                            rp2.colorAttachments[0].texture = b[i];
                            rp2.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                            rp2.colorAttachments[0].storeAction = MTLStoreActionStore;
                            id<MTL4RenderCommandEncoder> e2 = [cb renderCommandEncoderWithDescriptor:rp2];
                            [e2 setRenderPipelineState:psVC];
                            [e2 setArgumentTable:ats[2 * i + 1] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                            [e2 drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3 * 20000];
                            [e2 endEncoding];
                        }
                    }
                }
                [cb endCommandBuffer];
                dispatch_semaphore_t s = dispatch_semaphore_create(0);
                __block double t = 0; __block NSError *err = nil;
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { t = (f.GPUEndTime - f.GPUStartTime) * 1000.0; err = f.error; dispatch_semaphore_signal(s); }];
                id<MTL4CommandBuffer> arr[1] = { cb };
                [q commit:arr count:1 options:o];
                dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
                if (err) { NSLog(@"GPU error: %@", err); return 1; }
                ms[r] = t;
                badTotal += ((uint32_t *)bad.contents)[0];
            }
            qsort_b(ms, REPS, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            if (round == 1)
                printf("%-38s  median %7.3f ms  min %7.3f  max %7.3f   mismatched pixels %u\n", cases[c].name, ms[REPS / 2], ms[0], ms[REPS - 1], badTotal);
        }
    }
    return 0;
}
