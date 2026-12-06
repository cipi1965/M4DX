// SPDX-License-Identifier: LGPL-3.0-or-later
// sideq: should M4DX move the direct queue's dispatches to a second, internal MTL4 queue synchronised by
// MTLSharedEvent, instead of encoding them between the render passes with queue barriers?
//
// Work: G groups. Group g is a render pass R_g (full-screen triangle, fragment ALU loop) and a compute encoder C_g
// (one low-occupancy dispatch). Dependencies are modelled after HZD's direct queue:
//   C_g reads what R_{g-P} wrote   (P = producer lag; P = 0: the pass right before it; "ind": no render producer)
//   R_g reads what C_{g-Q} wrote   (Q = consumer lag; Q = 1: the next pass; "none": only the end of the frame)
// One queue (what M4DX does today, Sync's barriers, one command buffer):
//   C_g with a producer starts with barrierAfterQueueStages:Fragment beforeStages:Dispatch (every earlier fragment
//   stage on the queue, so R_g too, whatever P is); R_g with a consumer dependency starts with
//   barrierAfterQueueStages:Dispatch beforeStages:Vertex|Fragment (every earlier dispatch).
// Two queues (the proposal): R_g on the main queue, one commit per pass, each followed by signalEvent(main, g+1);
// C_g on the side queue, one commit each, preceded by waitForEvent(main, g-P+1) and followed by
// signalEvent(side, g+1); R_g preceded by waitForEvent(side, g-Q+1). The end of the frame waits for the side queue.
// Also: one queue with one commit per pass (the cost of splitting the main queue's command buffers), and a chain
// (ping-pong) that measures what an event wait that really blocks costs per link.
// Reported: median wall GPU ms over REPS (earliest GPU start to latest end over the commits), compute-only and
// render-only references, overlap = (C + R - wall) / min(C, R).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/sideq.m -o sideq
// Run:   ./sideq [G csIters groups fsIters W]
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
enum { MAXC = 160 };

int main(int argc, char **argv) {
    @autoreleasepool {
        int G = argc > 1 ? atoi(argv[1]) : 16; if (G > 64) G = 64;
        uint32_t csIters = argc > 2 ? atoi(argv[2]) : 8000, groups = argc > 3 ? atoi(argv[3]) : 32;
        uint32_t fsIters = argc > 4 ? atoi(argv[4]) : 100;
        int W = argc > 5 ? atoi(argv[5]) : 1024, H = W;
        const int REPS = 21;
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
        id<MTL4CommandQueue> qm = [dev newMTL4CommandQueue], qs = [dev newMTL4CommandQueue];
        NSMutableArray<id<MTL4CommandAllocator>> *al = [NSMutableArray new];
        for (int i = 0; i < 2 * G + 2; i++) [al addObject:[dev newCommandAllocator]];
        id<MTLBuffer> params = [dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
        id<MTLBuffer> out = [dev newBufferWithLength:(size_t)groups * 64 * 4 * G options:MTLResourceStorageModePrivate];
        uint32_t *pp = params.contents; pp[0] = fsIters; pp[16] = csIters;
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float width:W height:H mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        NSMutableArray<id<MTLTexture>> *rt = [NSMutableArray new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        for (int i = 0; i < G; i++) { [rt addObject:[dev newTextureWithDescriptor:td]]; [rs addAllocation:rt[i]]; }
        [rs addAllocation:params]; [rs addAllocation:out]; [rs commit]; [qm addResidencySet:rs]; [qs addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> atR = [dev newArgumentTableWithDescriptor:atd error:&e];
        [atR setAddress:params.gpuAddress atIndex:0];
        NSMutableArray<id<MTL4ArgumentTable>> *atC = [NSMutableArray new];
        for (int i = 0; i < G; i++) {
            id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
            [at setAddress:params.gpuAddress + 64 atIndex:0];
            [at setAddress:out.gpuAddress + (uint64_t)i * groups * 64 * 4 atIndex:1];
            [atC addObject:at];
        }
        id<MTLSharedEvent> evm = [dev newSharedEvent], evs = [dev newSharedEvent];
        __block uint64_t base = 0;   // event values of a rep are base + g + 1
        const MTLStages render = MTLStageVertex | MTLStageFragment;

        void (^compute)(id<MTL4CommandBuffer>, int, bool) = ^(id<MTL4CommandBuffer> cb, int i, bool waitFrag) {
            id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
            if (waitFrag) [enc barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            [enc setComputePipelineState:cps];
            [enc setArgumentTable:atC[i]];
            [enc dispatchThreadgroups:MTLSizeMake(groups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            [enc endEncoding];
        };
        void (^draw)(id<MTL4CommandBuffer>, int, bool) = ^(id<MTL4CommandBuffer> cb, int i, bool waitDispatch) {
            MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
            rp.colorAttachments[0].texture = rt[i];
            rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
            if (waitDispatch) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:render visibilityOptions:MTL4VisibilityOptionDevice];
            [enc setRenderPipelineState:rps];
            [enc setArgumentTable:atR atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            [enc endEncoding];
        };
        __block int nal = 0;
        id<MTL4CommandBuffer> (^begin)(void) = ^id<MTL4CommandBuffer>(void) {
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:al[nal++]];
            return cb;
        };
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

        // A case: mode 0 = compute only, 1 = render only, 2 = one queue one CB, 3 = one queue one CB per pass,
        // 4 = two queues (pre-encoded), 5 = two queues (encoded at commit), 6 = two queues, one side CB. P < 0: no render producer; Q < 0: no render consumer until the end.
        typedef struct { const char *name; int mode, P, Q; } Case;
        Case cases[] = {
            { "compute only", 0, -1, -1 }, { "render only", 1, -1, -1 },
            { "1q  ind / none", 2, -1, -1 }, { "2q  ind / none", 4, -1, -1 },
            { "1q  ind / Q=1", 2, -1, 1 }, { "2q  ind / Q=1", 4, -1, 1 }, { "2q  ind / Q=2", 4, -1, 2 },
            { "1q  P=0 / none", 2, 0, -1 }, { "2q  P=0 / none", 4, 0, -1 },
            { "1q  P=1 / none", 2, 1, -1 }, { "2q  P=1 / none", 4, 1, -1 }, { "2q  P=2 / none", 4, 2, -1 },
            { "1q  P=0 / Q=1", 2, 0, 1 }, { "1qc P=0 / Q=1", 3, 0, 1 }, { "2q  P=0 / Q=1", 4, 0, 1 },
            { "1q  P=1 / Q=1", 2, 1, 1 }, { "2q  P=1 / Q=1", 4, 1, 1 },
            { "1q  P=1 / Q=2", 2, 1, 2 }, { "2q  P=1 / Q=2", 4, 1, 2 },
            { "2q  P=2 / Q=2", 4, 2, 2 },
            { "1qc ind / none", 3, -1, -1 }, { "2qe ind / none", 5, -1, -1 }, { "2q1 ind / none", 6, -1, -1 },
            { "2qe P=1 / Q=2", 5, 1, 2 },
        };
        int ncases = sizeof(cases) / sizeof(cases[0]);
        double med[64];
        printf("G=%d, compute: %u groups x 64 threads, %u iters; render: %dx%d R32F, fs %u iters; %d reps\n",
               G, groups, csIters, W, H, fsIters, REPS);
        for (int round = 0; round < 2; round++)
        for (int c = 0; c < ncases; c++) {
            Case k = cases[c];
            double ms[64];
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                for (id<MTL4CommandAllocator> a in al) [a reset];
                nal = 0;
                static Span sp[MAXC]; int nsp = 0;
                dispatch_group_t grp = dispatch_group_create();
                if (k.mode <= 2) {
                    id<MTL4CommandBuffer> cb = begin();
                    for (int g = 0; g < G; g++) {
                        if (k.mode != 0) draw(cb, g, k.mode == 2 && k.Q >= 0 && g >= k.Q);
                        if (k.mode != 1) compute(cb, g, k.mode == 2 && k.P >= 0 && g >= k.P);
                    }
                    commit(qm, cb, &sp[nsp++], grp);
                } else if (k.mode == 3) {
                    for (int g = 0; g < G; g++) {
                        id<MTL4CommandBuffer> cb = begin();
                        draw(cb, g, k.Q >= 0 && g >= k.Q);
                        compute(cb, g, k.P >= 0 && g >= k.P);
                        commit(qm, cb, &sp[nsp++], grp);
                    }
                } else {
                    // C_g on the side queue right after R_g (the order the app recorded them in). Mode 4 encodes
                    // every command buffer first and then commits (GPU behaviour only); mode 5 encodes each right
                    // before its commit, like M4DX's queue thread; mode 6 is mode 4 with all compute in one side
                    // command buffer (no events: independent work only).
                    id<MTL4CommandBuffer> crs[64], ccs[64];
                    for (int g = 0; g < G; g++) {
                        if (k.mode == 5) break;
                        crs[g] = begin(); draw(crs[g], g, false);
                        if (k.mode == 6) { if (g == 0) ccs[0] = begin(); compute(ccs[0], g, false); }
                        else { ccs[g] = begin(); compute(ccs[g], g, false); }
                    }
                    for (int g = 0; g < G; g++) {
                        id<MTL4CommandBuffer> cr = k.mode == 5 ? begin() : crs[g];
                        if (k.mode == 5) draw(cr, g, false);
                        if (k.Q >= 0 && g >= k.Q) [qm waitForEvent:evs value:base + (g - k.Q) + 1];
                        commit(qm, cr, &sp[nsp++], grp);
                        [qm signalEvent:evm value:base + g + 1];
                        if (k.mode == 6) { if (g == 0) commit(qs, ccs[0], &sp[nsp++], grp); continue; }
                        id<MTL4CommandBuffer> cc = k.mode == 5 ? begin() : ccs[g];
                        if (k.mode == 5) compute(cc, g, false);
                        if (k.P >= 0 && g >= k.P) [qs waitForEvent:evm value:base + (g - k.P) + 1];
                        commit(qs, cc, &sp[nsp++], grp);
                        [qs signalEvent:evs value:base + g + 1];
                    }
                    base += G;
                }
                dispatch_group_wait(grp, DISPATCH_TIME_FOREVER);
                double s = 1e30, en = 0;
                for (int i = 0; i < nsp; i++) { if (sp[i].start < s) s = sp[i].start; if (sp[i].end > en) en = sp[i].end; }
                ms[r] = (en - s) * 1000.0;
            }
            qsort_b(ms, REPS, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            med[c] = ms[REPS / 2];
            if (round == 1) {
                double C = med[0], R = med[1], mn = C < R ? C : R;
                printf("%-18s median %7.3f ms  min %7.3f  max %7.3f", k.name, ms[REPS / 2], ms[0], ms[REPS - 1]);
                if (c >= 2) printf("   overlap %6.1f %% of min(C,R)", 100.0 * (C + R - med[c]) / mn);
                printf("\n");
            }
        }

        // Event round trip: a ping-pong chain of G tiny links main -> side -> main, vs the same chain on one queue
        // with queue barriers, both one commit per link (us per link over the one-queue chain).
        uint32_t saveCs = pp[16], saveFs = pp[0]; pp[16] = 16; pp[0] = 1;
        double chain[2];
        for (int round = 0; round < 2; round++)
        for (int two = 0; two < 2; two++) {
            double ms[64];
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                for (id<MTL4CommandAllocator> a in al) [a reset];
                nal = 0;
                static Span sp[MAXC]; int nsp = 0;
                dispatch_group_t grp = dispatch_group_create();
                for (int g = 0; g < G; g++) {
                    id<MTL4CommandBuffer> cr = begin();
                    draw(cr, g, !two && g > 0);
                    if (two && g > 0) [qm waitForEvent:evs value:base + g];
                    commit(qm, cr, &sp[nsp++], grp);
                    if (two) [qm signalEvent:evm value:base + g + 1];
                    id<MTL4CommandBuffer> cc = begin();
                    compute(cc, g, !two);
                    if (two) [qs waitForEvent:evm value:base + g + 1];
                    commit(two ? qs : qm, cc, &sp[nsp++], grp);
                    if (two) [qs signalEvent:evs value:base + g + 1];
                }
                if (two) base += G;
                dispatch_group_wait(grp, DISPATCH_TIME_FOREVER);
                double s = 1e30, en = 0;
                for (int i = 0; i < nsp; i++) { if (sp[i].start < s) s = sp[i].start; if (sp[i].end > en) en = sp[i].end; }
                ms[r] = (en - s) * 1000.0;
            }
            qsort_b(ms, REPS, sizeof(double), ^int(const void *x, const void *y) { double d = *(double *)x - *(double *)y; return d < 0 ? -1 : d > 0; });
            chain[two] = ms[REPS / 2];
        }
        printf("chain of %d tiny R->C links, one commit each: 1q barriers %.3f ms, 2q events %.3f ms: %.1f us per event wait\n",
               G, chain[0], chain[1], (chain[1] - chain[0]) * 1000.0 / (2 * G - 1));
        pp[16] = saveCs; pp[0] = saveFs;
    }
    return 0;
}
