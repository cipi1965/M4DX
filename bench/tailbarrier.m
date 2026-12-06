// SPDX-License-Identifier: LGPL-3.0-or-later
// tailbarrier: does an EMPTY Metal 4 compute encoder holding a consumer barrier and a producer barrier
// order the work after it against the work before it? M4DX issues D3D12 barriers left pending at the end
// of a command list that way (queue.rs encode_tail_barrier), and the ExecuteCommandLists barrier too
// (encode_ecl_barrier). copysynctest's scenario C, per iteration k, in one command buffer:
//   E1  compute: slow kernel writes x = v_k                       (D3D12: dispatch, then barriers)
//   T1  tail: consumer Dispatch -> Dispatch|Blit, producer Dispatch|Blit -> Dispatch|Blit
//   E2  compute: consumer All -> All, copy x -> y (blit)           (D3D12: copy, then a barrier)
//   T2  tail: consumer Blit|Dispatch -> Dispatch|Blit, producer Dispatch|Blit -> Dispatch
//   E3  render pass with nothing drawn (a clear), consumer Fragment -> Fragment
//   E4  compute: read y -> out[k], no barrier of its own
//   T4  tail: consumer Dispatch|Blit -> Dispatch|Blit, producer Dispatch|Blit -> Dispatch|Blit
// Cases: the tails empty (as M4DX), the tails with a 1-thread no-op dispatch in them, the tails as
// consumer barriers on the next real encoder instead (no tail encoders), and no T2 (wrong; shows the
// race is observable). Optionally one commit per encoder group (chunk boundaries).
// Reported: wrong reads of out[] over all reps (must be 0 for a correct pattern).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/tailbarrier.m -o bench/tailbarrier
// Usage: bench/tailbarrier [reps] [spin iterations]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct P { uint value; uint iters; uint index; uint pad; };
kernel void slow_write(constant P &p [[buffer(0)]], device uint *x [[buffer(1)]]) {
    uint v = p.value;
    for (uint i = 0; i < p.iters; i++) v = v * 1664525u + 1013904223u;
    x[0] = p.value + (v == 0x9e3779b9u ? 1u : 0u);
}
kernel void read_y(constant P &p [[buffer(0)]], device uint *out [[buffer(1)]], device const uint *y [[buffer(2)]]) {
    out[p.index] = y[0];
}
kernel void nop(device uint *unused [[buffer(1)]]) {}
)MSL";

int main(int argc, char **argv) {
    @autoreleasepool {
        setvbuf(stdout, NULL, _IOLBF, 0);
        int REPS = argc > 1 ? atoi(argv[1]) : 200;
        uint32_t iters = argc > 2 ? atoi(argv[2]) : 2000000;
        const int K = 8;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> (^mk)(NSString *) = ^(NSString *n) {
            NSError *err = nil;
            id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:n] error:&err];
            if (!ps) { NSLog(@"%@", err); exit(1); }
            return ps;
        };
        id<MTLComputePipelineState> psW = mk(@"slow_write"), psR = mk(@"read_y"), psN = mk(@"nop");
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al = [dev newCommandAllocator];
        id<MTLBuffer> x = [dev newBufferWithLength:256 options:MTLResourceStorageModePrivate];
        id<MTLBuffer> y = [dev newBufferWithLength:256 options:MTLResourceStorageModePrivate];
        id<MTLBuffer> out = [dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
        id<MTLBuffer> params = [dev newBufferWithLength:K * 64 options:MTLResourceStorageModeShared];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:1 height:1 mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        for (id<MTLAllocation> a in @[ x, y, out, params, rt ]) [rs addAllocation:a];
        [rs commit]; [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 3;
        NSMutableArray<id<MTL4ArgumentTable>> *atW = [NSMutableArray new], *atR = [NSMutableArray new];
        for (int k = 0; k < K; k++) {
            id<MTL4ArgumentTable> a = [dev newArgumentTableWithDescriptor:atd error:&e];
            [a setAddress:params.gpuAddress + k * 64 atIndex:0]; [a setAddress:x.gpuAddress atIndex:1];
            [atW addObject:a];
            id<MTL4ArgumentTable> b = [dev newArgumentTableWithDescriptor:atd error:&e];
            [b setAddress:params.gpuAddress + k * 64 atIndex:0]; [b setAddress:out.gpuAddress atIndex:1]; [b setAddress:y.gpuAddress atIndex:2];
            [atR addObject:b];
        }
        id<MTLSharedEvent> ev = [dev newSharedEvent];
        uint64_t evv = 0;
        const MTLStages DB = MTLStageDispatch | MTLStageBlit, copy = MTLStageBlit | MTLStageDispatch | MTLStageFragment;
        const MTL4VisibilityOptions vis = MTL4VisibilityOptionDevice;
        // mode: 0 empty tails (M4DX), 1 tails with a nop dispatch, 2 consumer barriers on the next encoder
        // instead of tails, 3 no T2 (wrong). split: commit after each list (chunk boundaries).
        struct { const char *name; int mode; int split; } cases[] = {
            { "empty tail encoders (M4DX)", 0, 0 },
            { "empty tail encoders, commit per list", 0, 1 },
            { "tail encoders with a nop dispatch", 1, 0 },
            { "consumer barrier on the next encoder", 2, 0 },
            { "no T2 (wrong)", 3, 0 },
        };
        uint32_t *pp = params.contents;
        printf("K=%d, %d reps, spin %u\n", K, REPS, iters);
        for (int round = 0; round < 2; round++)
        for (size_t c = 0; c < sizeof(cases) / sizeof(cases[0]); c++) {
            int mode = cases[c].mode, split = cases[c].split;
            uint32_t bad = 0;
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                for (int k = 0; k < K; k++) { pp[k * 16] = (uint32_t)(r * 16 + k + 1); pp[k * 16 + 1] = iters; pp[k * 16 + 2] = k; }
                memset(out.contents, 0, 256);
                [al reset];
                NSMutableArray<id<MTL4CommandBuffer>> *cbs = [NSMutableArray new];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al];
                [cbs addObject:cb];
                void (^next)(void) = ^{};
                __block id<MTL4CommandBuffer> cur = cb;
                next = ^{
                    if (!split) return;
                    [cur endCommandBuffer];
                    cur = [dev newCommandBuffer];
                    [cur beginCommandBufferWithAllocator:al];
                    [cbs addObject:cur];
                };
                void (^tail)(MTLStages, MTLStages) = ^(MTLStages after, MTLStages before) {
                    id<MTL4ComputeCommandEncoder> t = [cur computeCommandEncoder];
                    [t barrierAfterQueueStages:after beforeStages:DB visibilityOptions:vis];
                    if (mode == 1) {
                        [t setComputePipelineState:psN];
                        [t setArgumentTable:atW[0]];
                        [t dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                    }
                    [t barrierAfterStages:DB beforeQueueStages:before visibilityOptions:vis];
                    [t endEncoding];
                };
                for (int k = 0; k < K; k++) {
                    // L1
                    id<MTL4ComputeCommandEncoder> e1 = [cur computeCommandEncoder];
                    if (mode == 2 && k > 0) [e1 barrierAfterQueueStages:DB beforeStages:DB visibilityOptions:vis];
                    [e1 setComputePipelineState:psW]; [e1 setArgumentTable:atW[k]];
                    [e1 dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                    [e1 endEncoding];
                    if (mode != 2) tail(MTLStageDispatch, DB);
                    next();
                    // L2
                    id<MTL4ComputeCommandEncoder> e2 = [cur computeCommandEncoder];
                    [e2 barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:vis];
                    [e2 copyFromBuffer:x sourceOffset:0 toBuffer:y destinationOffset:0 size:4];
                    [e2 endEncoding];
                    if (mode == 0 || mode == 1) tail(copy, MTLStageDispatch);
                    next();
                    // L3
                    MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                    rp.colorAttachments[0].texture = rt; rp.colorAttachments[0].loadAction = MTLLoadActionClear;
                    rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                    id<MTL4RenderCommandEncoder> e3 = [cur renderCommandEncoderWithDescriptor:rp];
                    [e3 barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageFragment visibilityOptions:vis];
                    [e3 endEncoding];
                    next();
                    // L4
                    id<MTL4ComputeCommandEncoder> e4 = [cur computeCommandEncoder];
                    if (mode == 2) [e4 barrierAfterQueueStages:copy beforeStages:MTLStageDispatch visibilityOptions:vis];
                    [e4 setComputePipelineState:psR]; [e4 setArgumentTable:atR[k]];
                    [e4 dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                    [e4 endEncoding];
                    if (mode != 2) tail(DB, DB);
                    if (k + 1 < K) next();
                }
                [cur endCommandBuffer];
                for (id<MTL4CommandBuffer> b in cbs) { id<MTL4CommandBuffer> one[1] = { b }; [q commit:one count:1]; }
                [q signalEvent:ev value:++evv];
                if (![ev waitUntilSignaledValue:evv timeoutMS:20000]) { printf("timeout (case %zu rep %d)\n", c, r); return 1; }
                const uint32_t *o = out.contents;
                for (int k = 0; k < K; k++) if (o[k] != (uint32_t)(r * 16 + k + 1)) bad++;
            }
            printf("%-42s wrong reads %u of %d\n", cases[c].name, bad, REPS * K);
        }
    }
    return 0;
}
