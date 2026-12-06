// SPDX-License-Identifier: LGPL-3.0-or-later
// fencebench: can an MTLFence (updateFence:afterEncoderStages: on the producer encoder, waitForFence:
// beforeEncoderStages: on the consumer) let a dispatch wait only for the render pass that produced its input,
// where a Metal 4 queue barrier (barrierAfterQueueStages:Fragment beforeStages:Dispatch) waits for every earlier
// fragment stage on the queue?
//
// Work per group, on ONE MTL4 queue, encoded in this order:
//   R1  big render pass (unrelated: full-screen heavy fragment shader into its own target)
//   R2  small render pass writing texture T (every pixel = a fresh token)
//   C   compute encoder, one dispatch: each thread reads T first, runs a dependent ALU loop, writes what it read
// The dispatch must see R2's token in every thread (checked on the CPU after every rep).
// Cases (G groups per command buffer, REPS reps, median wall GPU time from commit feedback):
//   R1 only / R2+C (fence) only        reference times
//   none                               no sync (unsafe: overlap upper bound, shows the check catches races)
//   qbarrier                           C starts with barrierAfterQueueStages:Fragment beforeStages:Dispatch
//   fence                              R2 updateFence afterEncoderStages:Fragment, C waitForFence before Dispatch
//   fence+qD                           fence, and C also has a queue barrier Dispatch->Dispatch (M4DX's usual
//                                      compute-after-compute wait): does it pull in render work?
//   fence order R2,R1,C                producer first, the unrelated big pass between it and the consumer
//   qbarrier order R2,R1,C
//   fence 1 shared fence               all G groups reuse ONE fence object (most recent update is waited)
//   fence xCB / xCB-sep                C in a second command buffer (same commit / a separate commit)
//   order R1,R2,C,R3                  another big pass R3 encoded after C: does C's wait hold R3 back?
// overlap = (R1only + Conly - wall) / min(R1only, Conly), with Conly = the R2+C time.
// Fence cost: N tiny compute encoders in one command buffer: no sync, queue barrier Dispatch->Dispatch at each
// encoder start, fence chain (encoder i waits the fence encoder i-1 updated), and 8 fence waits per encoder.
// With a 6th argument "tl": precise GPU timestamps at each encoder's start and end (fragment stage for render
// passes), printed for the last rep of every case (encoder[start-end] in us from the first timestamp).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/fencebench.m -o fencebench
// Usage: fencebench [G=4] [fsIters=400] [W=2048] [csIters=30000] [groups=32] [tl]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
struct P { uint iters; uint token; uint pad[2]; };
vertex VOut vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
fragment float4 fs_heavy(VOut in [[stage_in]], constant P &p [[buffer(0)]]) {
    float x = in.pos.x * 1e-4;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    return float4(x, 0, 0, 1);
}
fragment uint4 fs_token(VOut in [[stage_in]], constant P &p [[buffer(0)]]) {
    float x = in.pos.x * 1e-4;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    return uint4(p.token + (x > 2.0 ? 1u : 0u), 0, 0, 0);
}
kernel void cs_read(constant P &p [[buffer(0)]], device uint *out [[buffer(1)]], texture2d<uint, access::read> t [[texture(0)]],
                    uint tid [[thread_position_in_grid]]) {
    uint v = t.read(uint2(tid & 255, (tid >> 8) & 255)).x;
    float x = float(tid) * 1e-6;
    for (uint i = 0; i < p.iters; i++) x = fract(x * 1.0001 + 0.37);
    out[tid] = v + (x > 2.0 ? 1u : 0u);
}
kernel void cs_tiny(device uint *out [[buffer(1)]], uint tid [[thread_position_in_grid]]) { out[tid] = tid; }
)MSL";

typedef struct { double start, end; } Span;

static double median(double *v, int n) {
    qsort_b(v, n, sizeof(double), ^int(const void *a, const void *b) { double d = *(double *)a - *(double *)b; return d < 0 ? -1 : d > 0; });
    return v[n / 2];
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int G = argc > 1 ? atoi(argv[1]) : 4;
        uint32_t fsIters = argc > 2 ? atoi(argv[2]) : 400;
        int W = argc > 3 ? atoi(argv[3]) : 2048;
        uint32_t csIters = argc > 4 ? atoi(argv[4]) : 30000, groups = argc > 5 ? atoi(argv[5]) : 32;
        const int REPS = 21, TS = 256;
        const uint32_t nthreads = groups * 64;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.vertexFunction = [lib newFunctionWithName:@"vs_full"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_heavy"];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatR32Float;
        id<MTLRenderPipelineState> rpsBig = [dev newRenderPipelineStateWithDescriptor:pd error:&e]; if (!rpsBig) { NSLog(@"%@", e); return 1; }
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_token"];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatR32Uint;
        id<MTLRenderPipelineState> rpsTok = [dev newRenderPipelineStateWithDescriptor:pd error:&e]; if (!rpsTok) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> cpsRead = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_read"] error:&e];
        id<MTLComputePipelineState> cpsTiny = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_tiny"] error:&e];
        if (!cpsRead || !cpsTiny) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al[2] = { [dev newCommandAllocator], [dev newCommandAllocator] };
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        // params: [0] big fs, [16*(1+g)] token pass g (iters 20), [16*(1+G+g)] compute g
        id<MTLBuffer> params = [dev newBufferWithLength:64 * (2 + 2 * G) options:MTLResourceStorageModeShared];
        id<MTLBuffer> out = [dev newBufferWithLength:(size_t)nthreads * 4 * G options:MTLResourceStorageModeShared];
        id<MTLBuffer> tinyOut = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Float width:W height:W mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        NSMutableArray<id<MTLTexture>> *big = [NSMutableArray new], *tok = [NSMutableArray new];
        MTLTextureDescriptor *tt = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Uint width:TS height:TS mipmapped:NO];
        tt.storageMode = MTLStorageModePrivate; tt.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
        for (int g = 0; g < G; g++) {
            [big addObject:[dev newTextureWithDescriptor:td]]; [rs addAllocation:big[g]];
            [tok addObject:[dev newTextureWithDescriptor:tt]]; [rs addAllocation:tok[g]];
        }
        [rs addAllocation:params]; [rs addAllocation:out]; [rs addAllocation:tinyOut]; [rs commit]; [q addResidencySet:rs];
        uint32_t *pp = params.contents;
        pp[0] = fsIters;
        for (int g = 0; g < G; g++) { pp[16 * (1 + g)] = 20; pp[16 * (1 + G + g)] = csIters; }
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2; atd.maxTextureBindCount = 1;
        id<MTL4ArgumentTable> atBig = [dev newArgumentTableWithDescriptor:atd error:&e];
        [atBig setAddress:params.gpuAddress atIndex:0];
        NSMutableArray<id<MTL4ArgumentTable>> *atTok = [NSMutableArray new], *atC = [NSMutableArray new];
        for (int g = 0; g < G; g++) {
            id<MTL4ArgumentTable> a = [dev newArgumentTableWithDescriptor:atd error:&e];
            [a setAddress:params.gpuAddress + 64 * (1 + g) atIndex:0]; [atTok addObject:a];
            id<MTL4ArgumentTable> c = [dev newArgumentTableWithDescriptor:atd error:&e];
            [c setAddress:params.gpuAddress + 64 * (1 + G + g) atIndex:0];
            [c setAddress:out.gpuAddress + (uint64_t)g * nthreads * 4 atIndex:1];
            [c setTexture:tok[g].gpuResourceID atIndex:0];
            [atC addObject:c];
        }
        id<MTL4ArgumentTable> atTiny = [dev newArgumentTableWithDescriptor:atd error:&e];
        [atTiny setAddress:tinyOut.gpuAddress atIndex:1];
        NSMutableArray<id<MTLFence>> *fences = [NSMutableArray new];
        for (int i = 0; i < 64; i++) [fences addObject:[dev newFence]];

        BOOL tl = argc > 6 && !strcmp(argv[6], "tl");
        MTL4CounterHeapDescriptor *chd = [MTL4CounterHeapDescriptor new]; chd.type = MTL4CounterHeapTypeTimestamp; chd.count = 256;
        id<MTL4CounterHeap> heap = [dev newCounterHeapWithDescriptor:chd error:&e]; if (!heap) { NSLog(@"%@", e); return 1; }
        __block int tsi = 0; static char tsNameBuf[128][8]; char (*tsName)[8] = tsNameBuf;
        double tickNs = 1e9 / (double)[dev queryTimestampFrequency];
        enum { SYNC_NONE, SYNC_QB, SYNC_FENCE, SYNC_FENCE_QD, SYNC_FENCE1 };
        void (^passBig)(id<MTL4CommandBuffer>, int) = ^(id<MTL4CommandBuffer> cb, int g) {
            MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
            rp.colorAttachments[0].texture = big[g];
            rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
            if (tl) { snprintf(tsName[tsi / 2], 8, "B%d", g); [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:tsi++]; }
            [enc setRenderPipelineState:rpsBig];
            [enc setArgumentTable:atBig atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (tl) [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:tsi++];
            [enc endEncoding];
        };
        void (^passTok)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int g, int sync) {
            MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
            rp.colorAttachments[0].texture = tok[g];
            rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
            if (tl) { snprintf(tsName[tsi / 2], 8, "T%d", g); [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:tsi++]; }
            [enc setRenderPipelineState:rpsTok];
            [enc setArgumentTable:atTok[g] atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (tl) [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:tsi++];
            if (sync == SYNC_FENCE || sync == SYNC_FENCE_QD) [enc updateFence:fences[g] afterEncoderStages:MTLStageFragment];
            if (sync == SYNC_FENCE1) [enc updateFence:fences[0] afterEncoderStages:MTLStageFragment];
            [enc endEncoding];
        };
        void (^passC)(id<MTL4CommandBuffer>, int, int) = ^(id<MTL4CommandBuffer> cb, int g, int sync) {
            id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
            if (sync == SYNC_QB) [enc barrierAfterQueueStages:MTLStageFragment beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            if (sync == SYNC_FENCE || sync == SYNC_FENCE_QD) [enc waitForFence:fences[g] beforeEncoderStages:MTLStageDispatch];
            if (sync == SYNC_FENCE1) [enc waitForFence:fences[0] beforeEncoderStages:MTLStageDispatch];
            if (sync == SYNC_FENCE_QD) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            if (tl) { snprintf(tsName[tsi / 2], 8, "C%d", g); [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:tsi++]; }
            [enc setComputePipelineState:cpsRead];
            [enc setArgumentTable:atC[g]];
            [enc dispatchThreadgroups:MTLSizeMake(groups, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            if (tl) [enc writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:tsi++];
            [enc endEncoding];
        };
        // Commits the command buffers (in one commit call if together, else one call each) and waits.
        double (^run)(NSArray<id<MTL4CommandBuffer>> *, BOOL) = ^double(NSArray<id<MTL4CommandBuffer>> *cbs, BOOL together) {
            __block Span sp[4]; int n = (int)cbs.count;
            dispatch_group_t grp = dispatch_group_create();
                id<MTL4CommandBuffer> arr[4];
            for (int i = 0; i < n; i++) { [cbs[i] endCommandBuffer]; arr[i] = cbs[i]; }
            int ncommits = together ? 1 : n;
            for (int c = 0; c < ncommits; c++) {
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                dispatch_group_enter(grp);
                Span *s = &sp[c];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
                    if (f.error) NSLog(@"GPU error: %@", f.error);
                    s->start = f.GPUStartTime; s->end = f.GPUEndTime; dispatch_group_leave(grp);
                }];
                if (together) [q commit:arr count:n options:o];
                else [q commit:&arr[c] count:1 options:o];
            }
            dispatch_group_wait(grp, DISPATCH_TIME_FOREVER);
            double s0 = 1e30, e0 = 0;
            for (int c = 0; c < ncommits; c++) { if (sp[c].start < s0) s0 = sp[c].start; if (sp[c].end > e0) e0 = sp[c].end; }
            return (e0 - s0) * 1000.0;
        };

        // case: order 0 = R1,R2,C ; 1 = R2,R1,C. xcb: 0 = one CB, 1 = C in 2nd CB same commit, 2 = separate commits.
        // which: 0 all, 1 only R1, 2 only R2+C.
        typedef struct { const char *name; int sync, order, xcb, which; } Case;
        Case cases[] = {
            { "R1 only", SYNC_NONE, 0, 0, 1 },
            { "R2+C only (fence)", SYNC_FENCE, 0, 0, 2 },
            { "none (unsafe)", SYNC_NONE, 0, 0, 0 },
            { "qbarrier Frag->Dispatch", SYNC_QB, 0, 0, 0 },
            { "fence R2->C", SYNC_FENCE, 0, 0, 0 },
            { "fence + qbarrier Disp->Disp", SYNC_FENCE_QD, 0, 0, 0 },
            { "fence, 1 shared fence", SYNC_FENCE1, 0, 0, 0 },
            { "none (unsafe), order R2,R1,C", SYNC_NONE, 1, 0, 0 },
            { "qbarrier, order R2,R1,C", SYNC_QB, 1, 0, 0 },
            { "fence, order R2,R1,C", SYNC_FENCE, 1, 0, 0 },
            { "R1+R3 only", SYNC_NONE, 2, 0, 1 },
            { "none (unsafe), order R1,R2,C,R3", SYNC_NONE, 2, 0, 0 },
            { "qbarrier, order R1,R2,C,R3", SYNC_QB, 2, 0, 0 },
            { "fence, order R1,R2,C,R3", SYNC_FENCE, 2, 0, 0 },
            { "fence, C in 2nd CB (1 commit)", SYNC_FENCE, 0, 1, 0 },
            { "fence, C in 2nd CB (2 commits)", SYNC_FENCE, 0, 2, 0 },
            { "qbarrier, C in 2nd CB (1 commit)", SYNC_QB, 0, 1, 0 },
        };
        int ncases = sizeof(cases) / sizeof(cases[0]);
        double med[32]; int bad[32], checks[32];
        printf("G=%d groups/CB; R1: %dx%d R32F fs %u iters; R2: %dx%d R32Uint token; C: %u x 64 threads, %u iters\n",
               G, W, W, fsIters, TS, TS, groups, csIters);
        uint32_t token = 1000; int r13 = 0;
        for (int round = 0; round < 2; round++)
        for (int ci = 0; ci < ncases; ci++) {
            Case c = cases[ci];
            double ms[64]; bad[ci] = 0; checks[ci] = 0;
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                [al[0] reset]; [al[1] reset]; tsi = 0;
                for (int g = 0; g < G; g++) pp[16 * (1 + g) + 1] = ++token;
                memset(out.contents, 0xff, (size_t)nthreads * 4 * G);
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer], cb2 = nil;
                [cb beginCommandBufferWithAllocator:al[0]];
                if (c.xcb) { cb2 = [dev newCommandBuffer]; [cb2 beginCommandBufferWithAllocator:al[1]]; }
                for (int g = 0; g < G; g++) {
                    if (c.order == 1 && c.which != 1) passTok(cb, g, c.sync);
                    if (c.which != 2) passBig(cb, g);
                    if (c.order != 1 && c.which != 1) passTok(cb, g, c.sync);
                    if (c.which != 1) passC(c.xcb ? cb2 : cb, g, c.sync);
                    if (c.order == 2 && c.which != 2) passBig(cb, g);
                }
                ms[r] = run(c.xcb ? @[ cb, cb2 ] : @[ cb ], c.xcb != 2);
                if (tl && round == 1 && r == REPS - 1 && tsi) {
                    NSData *d = [heap resolveCounterRange:NSMakeRange(0, tsi)];
                    const uint64_t *ts = d.bytes; uint64_t t0 = UINT64_MAX;
                    for (int i = 0; i < tsi; i++) if (ts[i] && ts[i] < t0) t0 = ts[i];
                    printf("   timeline (us):");
                    for (int i = 0; i < tsi; i += 2) printf(" %s[%.0f-%.0f]", tsName[i / 2], (ts[i] - t0) * tickNs / 1000.0, (ts[i + 1] - t0) * tickNs / 1000.0);
                    printf("\n");
                }
                if (c.which != 1) {
                    uint32_t *o = out.contents;
                    for (int g = 0; g < G; g++) {
                        uint32_t want = pp[16 * (1 + g) + 1];
                        checks[ci]++;
                        for (uint32_t t = 0; t < nthreads; t++) if (o[g * nthreads + t] != want) { bad[ci]++; break; }
                    }
                }
            }
            med[ci] = median(ms, REPS);
            if (round == 1) {
                printf("%-34s median %7.3f ms", c.name, med[ci]);
                if (c.which == 1 && c.order == 2) r13 = ci;
                if (c.which == 0) {
                    double R = med[c.order == 2 ? r13 : 0], C = med[1], mn = R < C ? R : C;
                    printf("  overlap %5.1f %%", 100.0 * (R + C - med[ci]) / mn);
                }
                if (c.which != 1) printf("  stale reads %d/%d", bad[ci], checks[ci]);
                printf("\n");
            }
        }

        // Fence cost: N tiny compute encoders.
        const int N = 512;
        const char *cn[] = { "tiny x512: no sync", "tiny x512: qbarrier Disp->Disp each", "tiny x512: fence chain (2 fences)",
                             "tiny x512: fence chain (1 fence)", "tiny x512: 8 fence waits each", "tiny x512: update 8 fences each" };
        double base = 0;
        for (int m = 0; m < 6; m++) {
            double ms[64];
            for (int r = 0; r < REPS; r++) @autoreleasepool {
                [al[0] reset];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al[0]];
                for (int i = 0; i < N; i++) {
                    id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                    if (m == 1) [enc barrierAfterQueueStages:MTLStageDispatch beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                    if (m == 2 && i) [enc waitForFence:fences[(i - 1) & 1] beforeEncoderStages:MTLStageDispatch];
                    if (m == 3 && i) [enc waitForFence:fences[0] beforeEncoderStages:MTLStageDispatch];
                    if (m == 4 && i >= 8) for (int k = 0; k < 8; k++) [enc waitForFence:fences[8 + ((i - 1 - k) & 15)] beforeEncoderStages:MTLStageDispatch];
                    if (m == 5 && i) [enc waitForFence:fences[32 + ((i - 1) & 7)] beforeEncoderStages:MTLStageDispatch];
                    [enc setComputePipelineState:cpsTiny];
                    [enc setArgumentTable:atTiny];
                    [enc dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    if (m == 2) [enc updateFence:fences[i & 1] afterEncoderStages:MTLStageDispatch];
                    if (m == 3) [enc updateFence:fences[0] afterEncoderStages:MTLStageDispatch];
                    if (m == 4) [enc updateFence:fences[8 + (i & 15)] afterEncoderStages:MTLStageDispatch];
                    if (m == 5) for (int k = 0; k < 8; k++) [enc updateFence:fences[32 + ((i + k) & 7)] afterEncoderStages:MTLStageDispatch];
                    [enc endEncoding];
                }
                ms[r] = run(@[ cb ], YES);
            }
            double md = median(ms, REPS);
            if (m == 0) base = md;
            printf("%-38s median %7.3f ms  = %6.2f us/encoder", cn[m], md, md * 1000.0 / N);
            if (m) printf("  (+%5.2f us vs no sync)", (md - base) * 1000.0 / N);
            printf("\n");
        }
    }
    return 0;
}
