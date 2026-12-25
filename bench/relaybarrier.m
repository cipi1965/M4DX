// SPDX-License-Identifier: LGPL-3.0-or-later
// relaybarrier: do two Metal 4 queue barriers combine through a stage in which no work ran between them?
//
// Apple's documentation says no ("A barrier orders work, not other barriers", MTL4CommandEncoder's
// barrier(afterQueueStages:beforeStages:visibilityOptions:)). M4DX relies on it in two places:
//   relay  the ExecuteCommandLists barrier: an empty compute encoder with All -> Dispatch|Blit and
//          Dispatch|Blit -> All (queue.rs, encode_ecl_barrier; encode_tail_barrier is the same with narrower stages);
//   chain  two D3D12 transitions with no work between them (research/lost_waits.md, kind 3): a pass that waits
//          Dispatch -> Fragment at its start and Fragment -> Vertex before the draw whose vertex shader reads.
// K pairs per command buffer: A_i writes texture i (a long fragment shader, or a dispatch), then B_i counts texels that
// don't hold this repetition's value. Every arm has the barriers M4DX encodes today or more. Mismatches prove a lost wait;
// none proves nothing alone, so compare the times too: an arm whose B overlaps its A is shorter than `direct`.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/relaybarrier.m -o /tmp/relaybarrier
// Run: relaybarrier [loop iterations] [repetitions]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct P { uint iters; uint value; uint pad[2]; };
struct V { float4 pos [[position]]; };
static float work(float x, uint n) { for (uint i = 0; i < n; i++) x = fract(x * 1.0001 + 0.37); return min(x, 0.0); }
vertex V vs_full(uint i [[vertex_id]]) { float2 p = float2((i << 1) & 2, i & 2); return { float4(p * 2 - 1, 0.5, 1) }; }
fragment float4 fs_write(V in [[stage_in]], constant P &p [[buffer(0)]]) { return float4(p.value + work(in.pos.x * 1e-4, p.iters), 0, 0, 1); }
kernel void cs_none(device atomic_uint *bad [[buffer(1)]]) { atomic_store_explicit(bad + 1, 1u, memory_order_relaxed); }
kernel void cs_write(uint2 c [[thread_position_in_grid]], constant P &p [[buffer(0)]], texture2d<float, access::write> t [[texture(0)]]) {
    t.write(float4(p.value + work(c.x * 1e-4, p.iters), 0, 0, 1), c);
}
fragment float4 fs_check(V in [[stage_in]], constant P &p [[buffer(0)]], device atomic_uint *bad [[buffer(1)]], texture2d<float, access::read> t [[texture(0)]]) {
    if (t.read(uint2(in.pos.xy)).x != float(p.value)) atomic_fetch_add_explicit(bad, 1u, memory_order_relaxed);
    return 0;
}
vertex V vs_check(uint i [[vertex_id]], constant P &p [[buffer(0)]], device atomic_uint *bad [[buffer(1)]], texture2d<float, access::read> t [[texture(0)]]) {
    uint2 c = uint2((i * 37u) % t.get_width(), (i * 101u / 7u) % t.get_height());
    if (t.read(c).x != float(p.value)) atomic_fetch_add_explicit(bad, 1u, memory_order_relaxed);
    return { float4(2, 2, 0.5, 1) };
}
vertex V vs_write(uint i [[vertex_id]], constant P &p [[buffer(0)]], texture2d<float, access::write> t [[texture(0)]]) {
    if (i < 1048576u) t.write(float4(p.value + work(i * 1e-6, p.iters / 4), 0, 0, 1), uint2(i % 1024u, i / 1024u));
    return { float4(2, 2, 0.5, 1) };
}
fragment float4 fs_none(V in [[stage_in]]) { return 0; }
)MSL";

enum { DIRECT, RELAY, WIDE, WIDE_Q, WIDE_P, RELAY_WORK, CHAIN, CHAIN_FIX };
enum { FS, CS, VS };   // who writes
enum { K = 6, W = 1024, H = 1024 };

int main(int argc, char **argv) {
    @autoreleasepool {
        uint32_t iters = argc > 1 ? atoi(argv[1]) : 300; int reps = argc > 2 ? atoi(argv[2]) : 40;
        if (reps > 200) reps = 200;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice(); NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLRenderPipelineState> (^mk)(NSString *, NSString *) = ^(NSString *v, NSString *f) {
            MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
            d.vertexFunction = [lib newFunctionWithName:v]; d.fragmentFunction = [lib newFunctionWithName:f];
            d.colorAttachments[0].pixelFormat = MTLPixelFormatR32Float;
            NSError *x = nil; id<MTLRenderPipelineState> p = [dev newRenderPipelineStateWithDescriptor:d error:&x];
            if (!p) { NSLog(@"%@", x); exit(1); } return p;
        };
        id<MTLRenderPipelineState> psW = mk(@"vs_full", @"fs_write"), psF = mk(@"vs_full", @"fs_check"), psV = mk(@"vs_check", @"fs_none"), psX = mk(@"vs_write", @"fs_none");
        id<MTLComputePipelineState> csW = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_write"] error:&e]; if (!csW) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> csN = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_none"] error:&e]; if (!csN) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al = [dev newCommandAllocator];
        id<MTLBuffer> bad = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared], params = [dev newBufferWithLength:64 * K options:MTLResourceStorageModeShared];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float width:W height:H mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
        id<MTLTexture> out = [dev newTextureWithDescriptor:td]; [rs addAllocation:out]; [rs addAllocation:bad]; [rs addAllocation:params];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2; atd.maxTextureBindCount = 1;
        NSMutableArray<id<MTLTexture>> *t = [NSMutableArray new]; NSMutableArray<id<MTL4ArgumentTable>> *at = [NSMutableArray new];
        for (int i = 0; i < K; i++) {
            [t addObject:[dev newTextureWithDescriptor:td]]; [rs addAllocation:t[i]];
            [at addObject:[dev newArgumentTableWithDescriptor:atd error:&e]];
            [at[i] setAddress:params.gpuAddress + 64 * i atIndex:0]; [at[i] setAddress:bad.gpuAddress atIndex:1]; [at[i] setTexture:t[i].gpuResourceID atIndex:0];
        }
        [rs commit]; [q addResidencySet:rs];
        const MTLStages geo = MTLStageVertex | MTLStageObject | MTLStageMesh, comp = MTLStageDispatch | MTLStageBlit;
        const MTL4VisibilityOptions vis = MTL4VisibilityOptionDevice;
        struct { const char *name; int link, compute, vs, split; } arm[] = {
            { "RT -> PS, direct", DIRECT, 0, 0, 0 }, { "RT -> PS, relay (M4DX today)", RELAY, 0, 0, 0 }, { "RT -> PS, wide relay", WIDE, 0, 0, 0 },
            { "RT -> VS, direct", DIRECT, 0, 1, 0 }, { "RT -> VS, relay (M4DX today)", RELAY, 0, 1, 0 }, { "RT -> VS, wide relay", WIDE, 0, 1, 0 },
            { "RT -> PS, direct, 2 commits", DIRECT, 0, 0, 1 }, { "RT -> PS, relay, 2 commits", RELAY, 0, 0, 1 }, { "RT -> PS, wide relay, 2 commits", WIDE, 0, 0, 1 },
            { "RT -> VS, direct, 2 commits", DIRECT, 0, 1, 1 }, { "RT -> VS, relay, 2 commits", RELAY, 0, 1, 1 }, { "RT -> VS, wide relay, 2 commits", WIDE, 0, 1, 1 },
            { "RT -> VS, only the 1st barrier wide", WIDE_Q, 0, 1, 0 }, { "RT -> VS, only the 2nd barrier wide", WIDE_P, 0, 1, 0 },
            { "RT -> VS, relay with a dispatch in it", RELAY_WORK, 0, 1, 0 },
            { "VS -> VS, direct", DIRECT, VS, 1, 0 }, { "VS -> VS, relay (M4DX today)", RELAY, VS, 1, 0 }, { "VS -> VS, wide relay", WIDE, VS, 1, 0 },
            { "CS -> VS, direct", DIRECT, 1, 1, 0 }, { "CS -> VS, relay (M4DX today)", RELAY, 1, 1, 0 },
            { "CS -> VS, chain (kind 3, main)", CHAIN, 1, 1, 0 }, { "CS -> VS, chain with the fix", CHAIN_FIX, 1, 1, 0 },
        };
        const int N = sizeof arm / sizeof *arm;
        double (*ms)[200] = calloc(N, sizeof *ms); uint64_t wrong[32] = { 0 }; int wrongReps[32] = { 0 };
        uint32_t value = 0;
        for (int r = -2; r < reps; r++) for (int j = 0; j < N; j++) @autoreleasepool {
            int c = r & 1 ? N - 1 - j : j;
            memset(bad.contents, 0, 16);
            for (int i = 0; i < K; i++) { uint32_t *p = (uint32_t *)params.contents + 16 * i; p[0] = iters; p[1] = ++value; }
            [al reset];
            NSMutableArray<id<MTL4CommandBuffer>> *cbs = [NSMutableArray new];
            id<MTL4CommandBuffer> (^begin)(void) = ^{ id<MTL4CommandBuffer> b = [dev newCommandBuffer]; [b beginCommandBufferWithAllocator:al]; [cbs addObject:b]; return b; };
            // Every commit is waited for: the allocator and the textures are used again after that.
            dispatch_group_t all = dispatch_group_create(); __block double gpu = 0; __block NSError *err = nil;
            void (^commit)(id<MTL4CommandBuffer>) = ^(id<MTL4CommandBuffer> b) {
                MTL4CommitOptions *o = [MTL4CommitOptions new]; dispatch_group_enter(all);
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { gpu = (f.GPUEndTime - f.GPUStartTime) * 1e3; if (f.error) err = f.error; dispatch_group_leave(all); }];
                [q commit:(const id<MTL4CommandBuffer>[]){ b } count:1 options:o];
            };
            id<MTL4CommandBuffer> cb = begin();
            id<MTL4RenderCommandEncoder> (^pass)(id<MTL4CommandBuffer>, id<MTLTexture>) = ^(id<MTL4CommandBuffer> b, id<MTLTexture> x) {
                MTL4RenderPassDescriptor *d = [MTL4RenderPassDescriptor new];
                d.colorAttachments[0].texture = x; d.colorAttachments[0].loadAction = MTLLoadActionDontCare; d.colorAttachments[0].storeAction = MTLStoreActionStore;
                return [b renderCommandEncoderWithDescriptor:d];
            };
            for (int i = 0; i < K; i++) {
                // A: starts after everything before it, so that each pair is on its own.
                if (arm[c].compute == CS) {
                    id<MTL4ComputeCommandEncoder> a = [cb computeCommandEncoder];
                    [a barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:vis];
                    [a setComputePipelineState:csW]; [a setArgumentTable:at[i]];
                    [a dispatchThreads:MTLSizeMake(W, H, 1) threadsPerThreadgroup:MTLSizeMake(32, 32, 1)]; [a endEncoding];
                } else {
                    BOOL v = arm[c].compute == VS;
                    id<MTL4RenderCommandEncoder> a = pass(cb, v ? out : t[i]);
                    [a barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:vis];
                    [a setRenderPipelineState:v ? psX : psW]; [a setArgumentTable:at[i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                    [a drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:v ? 1048578 : 3]; [a endEncoding];
                }
                if (arm[c].split) { [cb endCommandBuffer]; commit(cb); cb = begin(); }
                int link = arm[c].link;
                if (link >= RELAY && link <= RELAY_WORK) {
                    id<MTL4ComputeCommandEncoder> x = [cb computeCommandEncoder];
                    [x barrierAfterQueueStages:MTLStageAll beforeStages:link == WIDE || link == WIDE_Q ? MTLStageAll : comp visibilityOptions:vis];
                    if (link == RELAY_WORK) {
                        [x setComputePipelineState:csN]; [x setArgumentTable:at[i]];
                        [x dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                    }
                    [x barrierAfterStages:link == WIDE || link == WIDE_P ? MTLStageAll : comp beforeQueueStages:MTLStageAll visibilityOptions:vis];
                    [x endEncoding];
                }
                id<MTL4RenderCommandEncoder> b = pass(cb, out);
                if (link == DIRECT) [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:vis];
                if (link == CHAIN || link == CHAIN_FIX) {
                    [b barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageFragment visibilityOptions:vis];
                    [b barrierAfterQueueStages:link == CHAIN ? MTLStageFragment : MTLStageFragment | MTLStageDispatch beforeStages:geo visibilityOptions:vis];
                }
                [b setRenderPipelineState:arm[c].vs ? psV : psF]; [b setArgumentTable:at[i] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                [b drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:arm[c].vs ? 60000 : 3]; [b endEncoding];
            }
            [cb endCommandBuffer];
            commit(cb);
            if (dispatch_group_wait(all, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC))) { fprintf(stderr, "m4dx: GPU error: no answer in 5 s\n"); return 2; }
            if (err) { fprintf(stderr, "m4dx: GPU error: %s\n", err.description.UTF8String); return 2; }
            if (r < 0) continue;
            ms[c][r] = gpu; uint32_t n = *(uint32_t *)bad.contents; wrong[c] += n; wrongReps[c] += n > 0;
        }
        printf("%s, macOS %s; %d pairs, %d repetitions, loop %u\n", dev.name.UTF8String, NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String, K, reps, iters);
        for (int c = 0; c < N; c++) {
            qsort_b(ms[c], reps, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            printf("%-38s wrong in %3d of %d repetitions, %8llu reads; GPU ms median %.3f [%.3f-%.3f]%s\n", arm[c].name, wrongReps[c], reps, wrong[c], ms[c][reps / 2], ms[c][reps / 4], ms[c][reps * 3 / 4], arm[c].split ? " (last commit only)" : "");
        }
    }
    return 0;
}
