// SPDX-License-Identifier: LGPL-3.0-or-later
// tspassbench: what an MTL4 timestamp in the middle of a render pass costs, and what it reads (research/timestamp_pass.md).
//
// Two equal groups of draws, A and B (blended full-screen triangles with an ALU loop), into the same five colour
// targets and depth, 1816x1180, loaded and stored. Every arm starts with a stamp s (compute encoder) and ends with e
// (behind a queue barrier at the last pass's end). m is the stamp D3D12 puts between A and B:
//   one         one pass, no m (the cost to beat)
//   split       A and m in one pass, B in a second one (M4DX today)
//   precise     one pass, m = Precise afterStage:Fragment between the draws
//   precise-bar as precise, behind a queue barrier (M4DX's form of a stamp)
//   relaxed     one pass, m = Relaxed afterStage:Fragment
//   precise-vs  one pass, m = Precise afterStage:Vertex
// Output per arm, medians in us: the commit's GPU time, m - s and e - s, how often m is unwritten or out of order.
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation bench/tspassbench.m -o tspassbench
// Run:   ./tspassbench [reps=60]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct V { float4 p [[position]]; };
vertex V vs(uint vid [[vertex_id]]) { V v; v.p = float4((vid & 1) ? 3.0 : -1.0, (vid & 2) ? 3.0 : -1.0, 0.5, 1); return v; }
struct O { float4 a [[color(0)]], b [[color(1)]], c [[color(2)]], d [[color(3)]], e [[color(4)]]; };
fragment O fs(V v [[stage_in]]) {
    float x = v.p.x * 1e-3f, y = v.p.y * 1e-3f;
    for (int i = 0; i < 24; i++) { x = fma(x, 1.0001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    float4 r = float4(x, y, x, 0.5); O o; o.a = r; o.b = r; o.c = r; o.d = r; o.e = r; return o;
}
kernel void nop(device uint *p [[buffer(0)]]) { p[0] = 1; }
)MSL";
static void die(const char *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m, e ? e.localizedDescription.UTF8String : ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
enum { ONE, SPLIT, PRECISE, PBAR, RELAXED, PVS, NARMS };
static const char *kNames[NARMS] = {"one", "split", "precise", "precise-bar", "relaxed", "precise-vs"};
#define RSTAGES (MTLStageVertex | MTLStageFragment | MTLStageObject | MTLStageMesh | MTLStageTile)

int main(int argc, char **argv) {
    @autoreleasepool {
        int reps = argc > 1 ? atoi(argv[1]) : 60, draws = 6;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue]; NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kSrc options:nil error:&e]; if (!lib) die("lib", e);
        MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
        rd.vertexFunction = [lib newFunctionWithName:@"vs"]; rd.fragmentFunction = [lib newFunctionWithName:@"fs"];
        rd.depthAttachmentPixelFormat = MTLPixelFormatDepth32Float;
        MTLResidencySetDescriptor *rsd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rsd error:&e];
        MTL4RenderPassDescriptor *pd = [MTL4RenderPassDescriptor new];
        for (int i = 0; i < 6; i++) {
            MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:i < 5 ? MTLPixelFormatRGBA8Unorm : MTLPixelFormatDepth32Float width:1816 height:1180 mipmapped:NO];
            td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
            id<MTLTexture> t = [dev newTextureWithDescriptor:td]; [rs addAllocation:t];
            MTLRenderPassAttachmentDescriptor *a = i < 5 ? (id)pd.colorAttachments[i] : (id)pd.depthAttachment;
            a.texture = t; a.loadAction = MTLLoadActionLoad; a.storeAction = MTLStoreActionStore;
            if (i < 5) {
                rd.colorAttachments[i].pixelFormat = MTLPixelFormatRGBA8Unorm; rd.colorAttachments[i].blendingEnabled = YES;
                rd.colorAttachments[i].sourceRGBBlendFactor = MTLBlendFactorSourceAlpha; rd.colorAttachments[i].destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
            }
        }
        id<MTLRenderPipelineState> rps = [dev newRenderPipelineStateWithDescriptor:rd error:&e]; if (!rps) die("rpso", e);
        id<MTLBuffer> pad = [dev newBufferWithLength:16 options:MTLResourceStorageModePrivate]; [rs addAllocation:pad];
        [rs commit]; [q addResidencySet:rs];
        MTL4CounterHeapDescriptor *hd = [MTL4CounterHeapDescriptor new]; hd.type = MTL4CounterHeapTypeTimestamp; hd.count = 4;
        id<MTL4CounterHeap> heap = [dev newCounterHeapWithDescriptor:hd error:&e]; if (!heap) die("heap", e);
        id<MTL4CommandAllocator> alloc = [dev newCommandAllocator];
        double tick = 1e6 / (double)dev.queryTimestampFrequency;
        static double g[NARMS][1000], m[NARMS][1000], en[NARMS][1000]; int bad[NARMS] = {0}, zero[NARMS] = {0}, nm[NARMS] = {0};
        if (reps > 1000) reps = 1000;
        for (int r = -5; r < reps; r++) for (int k = 0; k < NARMS; k++) @autoreleasepool {
            int arm = (r & 1) ? NARMS - 1 - k : k;
            [alloc reset]; [heap invalidateCounterRange:NSMakeRange(0, 4)];
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer]; [cb beginCommandBufferWithAllocator:alloc];
            id<MTL4ComputeCommandEncoder> c = [cb computeCommandEncoder];
            [c barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
            [c fillBuffer:pad range:NSMakeRange(0, 4) value:0];
            [c writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:0]; [c endEncoding];
            id<MTL4RenderCommandEncoder> p = nil;
            for (int half = 0; half < 2; half++) {
                if (!p) {
                    p = [cb renderCommandEncoderWithDescriptor:pd];
                    [p barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageVertex | MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
                    [p setRenderPipelineState:rps];
                }
                for (int d = 0; d < draws; d++) [p drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                if (half == 0) {
                    if (arm == SPLIT || arm == PBAR) [p barrierAfterQueueStages:MTLStageAll beforeStages:RSTAGES visibilityOptions:MTL4VisibilityOptionNone];
                    if (arm != ONE) [p writeTimestampWithGranularity:arm == RELAXED ? MTL4TimestampGranularityRelaxed : MTL4TimestampGranularityPrecise afterStage:arm == PVS ? MTLRenderStageVertex : MTLRenderStageFragment intoHeap:heap atIndex:1];
                    if (arm == SPLIT) { [p endEncoding]; p = nil; }
                }
            }
            [p barrierAfterQueueStages:MTLStageAll beforeStages:RSTAGES visibilityOptions:MTL4VisibilityOptionNone];
            [p writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:2];
            [p endEncoding]; [cb endCommandBuffer];
            dispatch_semaphore_t s = dispatch_semaphore_create(0); __block NSError *err = nil; __block double us = 0;
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { err = fb.error; us = (fb.GPUEndTime - fb.GPUStartTime) * 1e6; dispatch_semaphore_signal(s); }];
            [q commit:&cb count:1 options:o]; dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
            if (err) die("GPU error", err);
            uint64_t v[3]; memcpy(v, [heap resolveCounterRange:NSMakeRange(0, 3)].bytes, 24);
            if (r < 0) continue;
            g[arm][r] = us; en[arm][r] = ((double)v[2] - (double)v[0]) * tick;
            if (arm == ONE) continue;
            if (!v[1] || v[1] == ~0ull) { zero[arm]++; continue; }
            if (v[1] < v[0] || v[1] > v[2]) bad[arm]++;
            m[arm][nm[arm]++] = ((double)v[1] - (double)v[0]) * tick;
        }
        printf("# %s, %d reps, 2 x %d draws\narm,gpu_us,mid_us,end_us,mid_unwritten,mid_out_of_order\n", dev.name.UTF8String, reps, draws);
        for (int a = 0; a < NARMS; a++) {
            qsort(g[a], reps, 8, cmpd); qsort(en[a], reps, 8, cmpd); qsort(m[a], nm[a], 8, cmpd);
            printf("%s,%.0f,%.0f,%.0f,%d,%d\n", kNames[a], g[a][reps / 2], nm[a] ? m[a][nm[a] / 2] : 0, en[a][reps / 2], zero[a], bad[a]);
        }
    }
    return 0;
}
