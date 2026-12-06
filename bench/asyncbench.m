// SPDX-License-Identifier: LGPL-3.0-or-later
// asyncbench: how much does Metal 4 overlap compute dispatches with render passes, on one queue (the way
// M4DX's Sync emits HZD's direct-queue dispatches between render passes) and on two MTL4 queues (a D3D12
// compute queue next to the direct queue), with and without a shared-event wait between them?
//
// Work: K compute encoders (one dispatch each: `groups` threadgroups of 64 threads running a dependent ALU
// loop of `csIters`) and K render passes (a full-screen triangle at W x H, a fragment ALU loop of `fsIters`).
// Each workload alone leaves much of the GPU idle when `groups` is small, like HZD's culling dispatches.
//
// One queue, one command buffer, encoders interleaved C0 R0 C1 R1 ...:
//   none        no barriers (overlap upper bound; correct here, nothing is shared)
//   producer    each compute encoder ends with barrierAfterStages:Dispatch beforeQueueStages:Dispatch|Vertex|Fragment
//               (Sync::end after a barrier whose 'before' stages had render stages left pending)
//   consumer    each render pass starts with barrierAfterQueueStages:Dispatch beforeStages:Vertex|Fragment
//               (a real compute -> render dependency)
//   prodC       each compute encoder ends with barrierAfterStages:Dispatch beforeQueueStages:Dispatch only
//   r->c        each compute encoder starts with barrierAfterQueueStages:Fragment beforeStages:Dispatch
// Two queues (compute chain on Qc, render chain on Qr, one command buffer each, committed back to back):
//   2q          no events
//   2q wait0    Qr waits on an event Qc signals before its work (already-satisfied style wait)
//   2q waitHalf Qr's chain is split in two commits; the second waits for Qc's first half (signalled midway)
//   2q waitEnd  Qr waits for all of Qc's work (full serialisation through the event)
//   2q r-first  Qr committed first, Qc 0.3 ms later on the CPU
// Reported: median wall GPU ms (earliest start to latest end over the commits), and for reference the
// compute-only and render-only times; overlap = (C + R - wall) / min(C, R).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/asyncbench.m -o asyncbench
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <unistd.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
struct P { uint iters; uint pad[3]; };
vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
fragment float4 fs_heavy(VOut in [[stage_in]], constant P &p [[buffer(0)]]) {
    float x = in.pos.x * 1e-4;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    return float4(x, 0, 0, 1);
}
kernel void cs_heavy(constant P &p [[buffer(0)]], device float *out [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid) * 1e-6;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    out[tid] = x;
}
)MSL";

typedef struct { double start, end; } Span;

int main(int argc, char **argv) {
    @autoreleasepool {
        int K = argc > 1 ? atoi(argv[1]) : 8;
        uint32_t csIters = argc > 2 ? atoi(argv[2]) : 4000, groups = argc > 3 ? atoi(argv[3]) : 32;
        uint32_t fsIters = argc > 4 ? atoi(argv[4]) : 300;
        int W = argc > 5 ? atoi(argv[5]) : 1024, H = W;
        const int REPS = 15;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.vertexFunction = [lib newFunctionWithName:@"vs_full"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_heavy"];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatR32Float;
        id<MTLRenderPipelineState> rps = [dev newRenderPipelineStateWithDescriptor:pd error:&e]; if (!rps) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> cps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_heavy"] error:&e];
        if (!cps) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> qr = [dev newMTL4CommandQueue], qc = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al[4] = { [dev newCommandAllocator], [dev newCommandAllocator], [dev newCommandAllocator], [dev newCommandAllocator] };
        id<MTLBuffer> params = [dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
        id<MTLBuffer> out = [dev newBufferWithLength:(size_t)groups * 64 * 4 * K options:MTLResourceStorageModePrivate];
        uint32_t *pp = params.contents; pp[0] = fsIters; pp[16] = csIters;
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float width:W height:H mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        NSMutableArray<id<MTLTexture>> *rt = [NSMutableArray new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        for (int i = 0; i < K; i++) { [rt addObject:[dev newTextureWithDescriptor:td]]; [rs addAllocation:rt[i]]; }
        [rs addAllocation:params]; [rs addAllocation:out]; [rs commit]; [qr addResidencySet:rs]; [qc addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> atR = [dev newArgumentTableWithDescriptor:atd error:&e];
        [atR setAddress:params.gpuAddress atIndex:0];
        NSMutableArray<id<MTL4ArgumentTable>> *atC = [NSMutableArray new];
        for (int i = 0; i < K; i++) {
            id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
            [at setAddress:params.gpuAddress + 64 atIndex:0];
            [at setAddress:out.gpuAddress + (uint64_t)i * groups * 64 * 4 atIndex:1];
            [atC addObject:at];
        }
        id<MTLSharedEvent> ev = [dev newSharedEvent];
        __block uint64_t evv = 0;
        const MTLStages render = MTLStageVertex | MTLStageFragment;

        void (^compute)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int i, int mode) {
            id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
            if (mode == 4) [enc barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            [enc setComputePipelineState:cps];
            [enc setArgumentTable:atC[i]];
            [enc dispatchThreadgroups:MTLSizeMake(groups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (mode == 1) [enc barrierAfterStages:MTLStageDispatch beforeQueueStages:MTLStageDispatch | render visibilityOptions:MTL4VisibilityOptionDevice];
            if (mode == 3) [enc barrierAfterStages:MTLStageDispatch beforeQueueStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            [enc endEncoding];
        };
        void (^draw)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int i, int mode) {
            MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
            rp.colorAttachments[0].texture = rt[i];
            rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
            if (mode == 2) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:render visibilityOptions:MTL4VisibilityOptionDevice];
            [enc setRenderPipelineState:rps];
            [enc setArgumentTable:atR atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            [enc endEncoding];
        };
        // Commits `n` command buffers on queue q, recording each span into spans[*ns].
        void (^commit)(id<MTL4CommandQueue>, id<MTL4CommandBuffer>, Span *, dispatch_group_t) = ^(id<MTL4CommandQueue> q, id<MTL4CommandBuffer> cb, Span *sp, dispatch_group_t g) {
            [cb endCommandBuffer];
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            dispatch_group_enter(g);
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
                if (f.error) NSLog(@"GPU error: %@", f.error);
                sp->start = f.GPUStartTime; sp->end = f.GPUEndTime; dispatch_group_leave(g);
            }];
            id<MTL4CommandBuffer> arr[1] = { cb };
            [q commit:arr count:1 options:o];
        };
        const char *names[] = { "compute only", "render only", "1q none", "1q producer (Dispatch->D|V|F)", "1q prodC (Dispatch->Dispatch)",
                                "1q consumer (Dispatch->V|F)", "1q r->c (Frag->Dispatch)", "2q", "2q wait0", "2q waitHalf", "2q waitEnd", "2q r-first +0.3ms" };
        int ncases = sizeof(names) / sizeof(names[0]);
        double med[32];
        printf("K=%d, compute: %u groups x 64 threads, %u iters; render: %dx%d R32F, fs %u iters\n", K, groups, csIters, W, H, fsIters);
        for (int round = 0; round < 2; round++)
        for (int c = 0; c < ncases; c++) {
            double ms[64];
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                for (int a = 0; a < 4; a++) [al[a] reset];
                Span sp[4] = { 0 }; int nsp = 0;
                dispatch_group_t g = dispatch_group_create();
                if (c <= 6) {
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:al[0]];
                    int mode = c == 3 ? 1 : c == 4 ? 3 : c == 5 ? 2 : c == 6 ? 4 : 0;
                    for (int i = 0; i < K; i++) {
                        if (c != 1) compute(cb, i, mode);
                        if (c != 0) draw(cb, i, mode);
                    }
                    commit(qr, cb, &sp[nsp++], g);
                } else {
                    uint64_t base = evv; evv += 2;
                    id<MTL4CommandBuffer> cc = [dev newCommandBuffer], cc2 = nil;
                    [cc beginCommandBufferWithAllocator:al[0]];
                    int half = c == 9 ? K / 2 : K;
                    for (int i = 0; i < half; i++) compute(cc, i, 0);
                    id<MTL4CommandBuffer> cr = [dev newCommandBuffer], cr2 = nil;
                    [cr beginCommandBufferWithAllocator:al[1]];
                    for (int i = 0; i < (c == 9 ? K / 2 : K); i++) draw(cr, i, 0);
                    if (c == 9) {
                        cc2 = [dev newCommandBuffer]; [cc2 beginCommandBufferWithAllocator:al[2]];
                        for (int i = half; i < K; i++) compute(cc2, i, 0);
                        cr2 = [dev newCommandBuffer]; [cr2 beginCommandBufferWithAllocator:al[3]];
                        for (int i = K / 2; i < K; i++) draw(cr2, i, 0);
                    }
                    if (c == 11) { commit(qr, cr, &sp[nsp++], g); usleep(300); }
                    if (c == 8) [qc signalEvent:ev value:base + 1];
                    commit(qc, cc, &sp[nsp++], g);
                    if (c == 9 || c == 10) [qc signalEvent:ev value:base + 1];
                    if (c == 9) commit(qc, cc2, &sp[nsp++], g);
                    if (c == 8 || c == 10) [qr waitForEvent:ev value:base + 1];
                    if (c != 11) commit(qr, cr, &sp[nsp++], g);
                    if (c == 9) { [qr waitForEvent:ev value:base + 1]; commit(qr, cr2, &sp[nsp++], g); }
                }
                dispatch_group_wait(g, DISPATCH_TIME_FOREVER);
                double s = 1e30, en = 0;
                for (int i = 0; i < nsp; i++) { if (sp[i].start < s) s = sp[i].start; if (sp[i].end > en) en = sp[i].end; }
                ms[r] = (en - s) * 1000.0;
            }
            qsort_b(ms, REPS, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            med[c] = ms[REPS / 2];
            if (round == 1) {
                double C = med[0], R = med[1], mn = C < R ? C : R;
                printf("%-32s median %7.3f ms  min %7.3f  max %7.3f", names[c], ms[REPS / 2], ms[0], ms[REPS - 1]);
                if (c >= 2) printf("   overlap %5.1f %% of min(C,R)", 100.0 * (C + R - med[c]) / mn);
                printf("\n");
            }
        }
    }
    return 0;
}
