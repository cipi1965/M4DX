// SPDX-License-Identifier: LGPL-3.0-or-later
// drawstatebench: CPU cost per draw of the Metal 4 calls M4DX's prepare_draw makes (research/metal_call_diet.md),
// with the state re-set on every draw (main) against the redundant calls left out.
// Build (x86_64, like the unix side under Rosetta):
//   clang -arch x86_64 -O2 -fobjc-arc -framework Metal -framework Foundation bench/drawstatebench.m -o bench/drawstatebench
// Run:   bench/drawstatebench [draws per encoder, default 2000] [reps, default 30]
// Prints the median ns per draw of each variant. Encoding only is timed (begin to endEncoding); every
// command buffer is committed and waited for so the allocator stays small.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>

static double now_ns(void) {
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom;
}
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) { qsort(v, n, sizeof *v, cmpd); return v[n / 2]; }

static NSString *kShaders = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
struct Root { uint4 v; };
vertex VOut vs_main(uint vid [[vertex_id]], constant Root *heap [[buffer(0)]], constant Root *root [[buffer(2)]],
                    constant float4 *vb0 [[buffer(11)]], constant float4 *vb1 [[buffer(12)]]) {
    VOut o; o.pos = vb0[vid] + vb1[vid] * float(root->v.x + heap->v.y) * 1e-9; return o;
}
fragment half4 fs_main(float4 p [[position]], constant Root *heap [[buffer(0)]], constant Root *samp [[buffer(1)]]) {
    return half4(half(heap->v.x), half(samp->v.y), 0, 1);
}
fragment half4 fs_alt(float4 p [[position]], constant Root *heap [[buffer(0)]]) { return half4(half(heap->v.z), 0, 0, 1); }
)MSL";

// Groups of calls re-sent with unchanged values on every draw (main re-sends all of them); a variant
// re-sends the groups in its mask and sets the others only at the first draw. The root-argument address
// (table slots 2 and 3) changes on every draw in all variants, as it does on HZD.
enum { G_PSO = 1, G_RASTER = 2, G_VPSC = 4, G_HEAP = 8, G_VB = 16, G_BIND = 32, G_ALL = 63 };
static const struct { const char *name; int mask; int alt; } kVariants[] = {
    { "all re-sent (main)", G_ALL, 0 },
    { "none re-sent", 0, 0 },
    { "only PSO+DSS re-sent", G_PSO, 0 },
    { "only raster/bias/blend/stencil re-sent", G_RASTER, 0 },
    { "only viewport+scissor re-sent", G_VPSC, 0 },
    { "only heap slots re-written", G_HEAP, 0 },
    { "only VB slots re-written", G_VB, 0 },
    { "only table re-bound", G_BIND, 0 },
    { "render state elided (table as main)", G_HEAP | G_VB | G_BIND, 0 },
    { "table elided (render state as main)", G_PSO | G_RASTER | G_VPSC, 0 },
    { "all re-sent, PSO alternates", G_ALL, 1 },
    { "none re-sent, PSO alternates", 0, 1 },
};
enum { V_N = sizeof kVariants / sizeof kVariants[0] };

int main(int argc, char **argv) {
    @autoreleasepool {
        int draws = argc > 1 ? atoi(argv[1]) : 2000, reps = argc > 2 ? atoi(argv[2]) : 30;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kShaders options:nil error:&e];
        if (!lib) { fprintf(stderr, "library: %s\n", e.description.UTF8String); return 1; }
        id<MTLRenderPipelineState> pso[2];
        for (int i = 0; i < 2; i++) {
            MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
            d.vertexFunction = [lib newFunctionWithName:@"vs_main"];
            d.fragmentFunction = [lib newFunctionWithName:i ? @"fs_alt" : @"fs_main"];
            d.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
            d.depthAttachmentPixelFormat = MTLPixelFormatDepth32Float;
            pso[i] = [dev newRenderPipelineStateWithDescriptor:d error:&e];
            if (!pso[i]) { fprintf(stderr, "pso: %s\n", e.description.UTF8String); return 1; }
        }
        MTLDepthStencilDescriptor *dsd = [MTLDepthStencilDescriptor new];
        dsd.depthCompareFunction = MTLCompareFunctionLessEqual;
        dsd.depthWriteEnabled = YES;
        id<MTLDepthStencilState> dss = [dev newDepthStencilStateWithDescriptor:dsd];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:1920 height:1080 mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget; td.storageMode = MTLStorageModePrivate;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        td.pixelFormat = MTLPixelFormatDepth32Float;
        id<MTLTexture> ds = [dev newTextureWithDescriptor:td];
        id<MTLBuffer> buf = [dev newBufferWithLength:1 << 22 options:MTLResourceStorageModeShared];
        memset(buf.contents, 0, buf.length);
        uint64_t va = buf.gpuAddress;
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
        [rs addAllocation:rt]; [rs addAllocation:ds]; [rs addAllocation:buf]; [rs commit];
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        [q addResidencySet:rs];
        id<MTL4CommandAllocator> alloc = [dev newCommandAllocator];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
        atd.maxBufferBindCount = 31; atd.supportAttributeStrides = YES;
        id<MTL4ArgumentTable> table = [dev newArgumentTableWithDescriptor:atd error:&e];
        id<MTLSharedEvent> ev = [dev newSharedEvent];
        uint64_t evv = 0;
        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
        rp.colorAttachments[0].texture = rt; rp.colorAttachments[0].loadAction = MTLLoadActionClear; rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        rp.depthAttachment.texture = ds; rp.depthAttachment.loadAction = MTLLoadActionClear; rp.depthAttachment.storeAction = MTLStoreActionStore;
        MTLViewport vp = { 0, 0, 1920, 1080, 0, 1 };
        MTLScissorRect sc = { 0, 0, 1920, 1080 };
        double *t = calloc(reps, sizeof(double));
        printf("arch %s, %d draws per encoder, %d reps (median ns per draw)\n",
#if defined(__x86_64__)
               "x86_64",
#else
               "arm64",
#endif
               draws, reps);
        for (int v = 0; v < V_N; v++) {
            for (int r = -3; r < reps; r++) {
                [alloc reset];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:alloc];
                double t0 = now_ns();
                id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                int m = kVariants[v].mask;
                bool alt = kVariants[v].alt;
                for (int i = 0; i < draws; i++) {
                    bool first = i == 0;
                    if (first || (m & G_PSO) || alt) {
                        [enc setRenderPipelineState:pso[alt ? i & 1 : 0]];
                    }
                    if (first || (m & G_PSO)) {
                        [enc setDepthStencilState:dss];
                    }
                    if (first || (m & G_RASTER)) {
                        [enc setCullMode:MTLCullModeBack];
                        [enc setFrontFacingWinding:MTLWindingClockwise];
                        [enc setTriangleFillMode:MTLTriangleFillModeFill];
                        [enc setDepthBias:0 slopeScale:0 clamp:0];
                        [enc setDepthClipMode:MTLDepthClipModeClip];
                        [enc setBlendColorRed:0 green:0 blue:0 alpha:0];
                        [enc setStencilFrontReferenceValue:0 backReferenceValue:0];
                    }
                    if (first || (m & G_VPSC)) {
                        [enc setViewports:&vp count:1];
                        [enc setScissorRects:&sc count:1];
                    }
                    if (first || (m & G_HEAP)) {
                        [table setAddress:va atIndex:0];
                        [table setAddress:va + 256 atIndex:1];
                    }
                    if (first || (m & G_VB)) {
                        [table setAddress:va + 512 attributeStride:16 atIndex:11];
                        [table setAddress:va + 1024 attributeStride:16 atIndex:12];
                    }
                    [table setAddress:va + 4096 + (uint64_t)(i % 4096) * 256 atIndex:2];
                    [table setAddress:va + 4096 + (uint64_t)(i % 4096) * 256 atIndex:3];
                    if (first || (m & G_BIND)) {
                        [enc setArgumentTable:table atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                    }
                    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3 instanceCount:1 baseInstance:0];
                }
                [enc endEncoding];
                double t1 = now_ns();
                [cb endCommandBuffer];
                [q commit:&cb count:1];
                [q signalEvent:ev value:++evv];
                [ev waitUntilSignaledValue:evv timeoutMS:5000];
                if (r >= 0) t[r] = (t1 - t0) / draws;
            }
            printf("%-40s %7.1f ns/draw\n", kVariants[v].name, median(t, reps));
        }
    }
    return 0;
}
