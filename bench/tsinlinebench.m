// SPDX-License-Identifier: LGPL-3.0-or-later
// tsinlinebench: where MTL4 encoder-level timestamps land relative to earlier work (research/fix_tsinline.md).
//
// M4DX_TS_INLINE writes EndQuery(TIMESTAMP) inside an open encoder instead of at command-buffer level. This checks,
// per arm, whether a stamp is written after the earlier work that D3D12 says it follows. Every arm: encoder A runs a
// long ALU dispatch (~0.3 ms) and ends with a Precise stamp a1 (its own end, the reference); then:
//   end-own      B: no barrier, short dispatch, Precise stamp b1 at its end. b1 < a1 means an end-of-encoder stamp
//                does not wait for an earlier encoder it isn't ordered after (the semantic difference vs. CB level).
//   end-own-qbar B: no barrier at its start, short dispatch, then a queue barrier (All -> Dispatch) and the stamp b1 at
//                its end (M4DX_TS_INLINE's in-encoder stamp): b1 >= a1 expected if the barrier holds the stamp.
//   end-barrier  B: queue barrier (All -> Dispatch), short dispatch, stamp b1 at its end: b1 >= a1 expected.
//   start-cbar   B: queue barrier (All -> Dispatch), Precise stamp b0 at its START, then a short dispatch. Does the
//                barrier hold the stamp (b0 >= a1)?
//   start-nobar  B: no barrier, stamp b0 at its start, short dispatch.
//   start-rbar   B: render pass, queue barrier (All -> Vertex|Fragment), stamp b0 afterStage:Vertex before any draw,
//                one draw, stamp b1 afterStage:Fragment at the end.
//   end-render-qbar  B: render pass with no barrier at its start, one draw, then a queue barrier (All -> render stages)
//                and a stamp afterStage:Fragment b1 at its end.
//   start-cbar-xcb  as start-cbar, but B in the next command buffer of the same commit (call boundary).
//   own-fill     an encoder of its own between A and B: queue barrier, a 4-byte fillBuffer, stamp c (M4DX_TS_INLINE's
//                stamp at a command buffer's end with no encoder after it); B: queue barrier, stamp b0 at its start,
//                short dispatch. c >= a1 expected, and b0 >= c ("bad2" counts b0 < c).
//   cb-start     a command-buffer-level stamp c between A and B, B as in own-fill: "bad2" counts b0 < c (the
//                mix of command-buffer and encoder stamps).
//   cb           a command-buffer-level writeTimestampIntoHeap between A and B (M4DX's EndQuery): c >= a1 expected.
// Output: per arm, reps, how many violate the expected order and the median of (stamp - a1) in us.
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          bench/tsinlinebench.m -o tsinlinebench
// Run:   ./tsinlinebench [reps=200]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void heat(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid & 1023) * 1e-3f, y = 1.0f;
    for (uint i = 0; i < iters; i++) { x = fma(x, 1.000001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    if (x == 12345.0f) out[tid & 1023] = y;
}
struct V { float4 p [[position]]; };
vertex V vs(uint vid [[vertex_id]]) { V v; v.p = float4((vid & 1) ? 3.0 : -1.0, (vid & 2) ? 3.0 : -1.0, 0, 1); return v; }
fragment float4 fs() { return float4(1, 0, 0, 1); }
)MSL";

static void die(const char *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m, e ? e.localizedDescription.UTF8String : ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }

enum { A_END_OWN, A_END_QBAR, A_END_BAR, A_START_CBAR, A_START_NOBAR, A_START_RBAR, A_END_RQBAR, A_START_XCB, A_OWN, A_CBSTART, A_CB, NARMS };
static const char *kNames[NARMS] = {"end-own", "end-own-qbar", "end-barrier", "start-cbar", "start-nobar", "start-rbar", "end-render-qbar", "start-cbar-xcb", "own-fill", "cb-start", "cb"};

int main(int argc, char **argv) {
    @autoreleasepool {
        int reps = argc > 1 ? atoi(argv[1]) : 200;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        printf("# device %s\n", dev.name.UTF8String);
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kSrc options:nil error:&e]; if (!lib) die("lib", e);
        id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"heat"] error:&e]; if (!ps) die("pso", e);
        MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
        rd.vertexFunction = [lib newFunctionWithName:@"vs"]; rd.fragmentFunction = [lib newFunctionWithName:@"fs"];
        rd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        id<MTLRenderPipelineState> rps = [dev newRenderPipelineStateWithDescriptor:rd error:&e]; if (!rps) die("rpso", e);
        MTLResidencySetDescriptor *rsd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rsd error:&e]; if (!rs) die("rs", e);
        id<MTLBuffer> out = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
        id<MTLBuffer> pad = [dev newBufferWithLength:16 options:MTLResourceStorageModePrivate];
        [rs addAllocation:pad];
        id<MTLBuffer> argLong = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        id<MTLBuffer> argShort = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        *(uint32_t *)argShort.contents = 16;
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:64 height:64 mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        [rs addAllocation:out]; [rs addAllocation:argLong]; [rs addAllocation:argShort]; [rs addAllocation:rt]; [rs commit];
        [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *ad = [MTL4ArgumentTableDescriptor new]; ad.maxBufferBindCount = 2;
        id<MTL4ArgumentTable> tLong = [dev newArgumentTableWithDescriptor:ad error:&e], tShort = [dev newArgumentTableWithDescriptor:ad error:&e];
        [tLong setAddress:out.gpuAddress atIndex:0]; [tLong setAddress:argLong.gpuAddress atIndex:1];
        [tShort setAddress:out.gpuAddress atIndex:0]; [tShort setAddress:argShort.gpuAddress atIndex:1];
        MTL4CounterHeapDescriptor *hd = [MTL4CounterHeapDescriptor new]; hd.type = MTL4CounterHeapTypeTimestamp; hd.count = 8;
        id<MTL4CounterHeap> heap = [dev newCounterHeapWithDescriptor:hd error:&e]; if (!heap) die("heap", e);
        id<MTL4CommandAllocator> alloc = [dev newCommandAllocator];
        double tickUs = 1e6 / (double)dev.queryTimestampFrequency;

        __block double lastUs = 0;
        double (^run)(int, uint32_t, uint64_t *) = ^double(int arm, uint32_t iters, uint64_t *v) {
            *(uint32_t *)argLong.contents = iters;
            [alloc reset];
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer], cb2 = nil;
            [cb beginCommandBufferWithAllocator:alloc];
            [heap invalidateCounterRange:NSMakeRange(0, 8)];
            id<MTL4ComputeCommandEncoder> a = [cb computeCommandEncoder];
            [a barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
            [a setComputePipelineState:ps]; [a setArgumentTable:tLong];
            [a dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
            [a writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:0];
            [a endEncoding];
            id<MTL4CommandBuffer> bcb = cb;
            if (arm == A_START_XCB) {
                [cb endCommandBuffer];
                cb2 = [dev newCommandBuffer];
                [cb2 beginCommandBufferWithAllocator:alloc];
                bcb = cb2;
            }
            if (arm == A_CB || arm == A_CBSTART) [cb writeTimestampIntoHeap:heap atIndex:3];
            if (arm == A_OWN) {
                id<MTL4ComputeCommandEncoder> o = [cb computeCommandEncoder];
                [o barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch | MTLStageBlit visibilityOptions:MTL4VisibilityOptionNone];
                [o fillBuffer:pad range:NSMakeRange(0, 4) value:0];
                [o writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:3];
                [o endEncoding];
            }
            // (cb arm: stamp 3 is between A and B at command-buffer level)
            if (arm == A_END_RQBAR) {
                MTL4RenderPassDescriptor *pd = [MTL4RenderPassDescriptor new];
                pd.colorAttachments[0].texture = rt; pd.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                pd.colorAttachments[0].storeAction = MTLStoreActionStore;
                id<MTL4RenderCommandEncoder> r = [bcb renderCommandEncoderWithDescriptor:pd];
                [r setRenderPipelineState:rps];
                [r drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                [r barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageVertex | MTLStageFragment | MTLStageObject | MTLStageMesh | MTLStageTile visibilityOptions:MTL4VisibilityOptionNone];
                [r writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:2];
                [r endEncoding];
            } else if (arm == A_START_RBAR) {
                MTL4RenderPassDescriptor *pd = [MTL4RenderPassDescriptor new];
                pd.colorAttachments[0].texture = rt; pd.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                pd.colorAttachments[0].storeAction = MTLStoreActionStore;
                id<MTL4RenderCommandEncoder> r = [bcb renderCommandEncoderWithDescriptor:pd];
                [r barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageVertex | MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
                [r writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageVertex intoHeap:heap atIndex:1];
                [r setRenderPipelineState:rps];
                [r drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                [r writeTimestampWithGranularity:MTL4TimestampGranularityPrecise afterStage:MTLRenderStageFragment intoHeap:heap atIndex:2];
                [r endEncoding];
            } else {
                id<MTL4ComputeCommandEncoder> b = [bcb computeCommandEncoder];
                BOOL bar = arm == A_END_BAR || arm == A_START_CBAR || arm == A_START_XCB || arm == A_CB || arm == A_OWN || arm == A_CBSTART;
                if (bar) [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                BOOL start = arm == A_START_CBAR || arm == A_START_NOBAR || arm == A_START_XCB || arm == A_OWN || arm == A_CBSTART;
                if (start) [b writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:1];
                [b setComputePipelineState:ps]; [b setArgumentTable:tShort];
                [b dispatchThreads:MTLSizeMake(256, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
                if (arm == A_END_QBAR) [b barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionNone];
                [b writeTimestampWithGranularity:MTL4TimestampGranularityPrecise intoHeap:heap atIndex:2];
                [b endEncoding];
            }
            [bcb endCommandBuffer];
            if (bcb != cb) {}
            else {}
            if (cb2 == nil) {}
            id<MTL4CommandBuffer> arr[2] = { cb, cb2 };
            dispatch_semaphore_t s = dispatch_semaphore_create(0);
            __block NSError *err = nil; __block double us = 0;
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { err = fb.error; us = (fb.GPUEndTime - fb.GPUStartTime) * 1e6; dispatch_semaphore_signal(s); }];
            [q commit:arr count:cb2 ? 2 : 1 options:o];
            dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
            if (err) die("GPU error", err);
            NSData *d = [heap resolveCounterRange:NSMakeRange(0, 4)];
            memcpy(v, d.bytes, 32);
            lastUs = us;
            return us;
        };
        // Long dispatch ~300 us.
        uint32_t iters = 256; uint64_t v[4];
        for (int i = 0; i < 16; i++) {
            run(A_END_OWN, iters, v);
            if (lastUs > 300) break;
            iters *= 2;
        }
        printf("# iters %u, commit %.0f us, tick %.4f us\n", iters, lastUs, tickUs);
        printf("arm,reps,bad,zero,median_us,min_us,max_us,bad2\n");
        for (int arm = 0; arm < NARMS; arm++) {
            int bad = 0, zero = 0, bad2 = 0; double *dv = calloc(reps, sizeof(double)); int n = 0;
            for (int r = 0; r < reps; r++) {
                run(arm, iters, v);
                if ((arm == A_OWN || arm == A_CBSTART) && v[1] && v[3] && v[1] < v[3]) bad2++;
                int idx = (arm == A_CB || arm == A_OWN || arm == A_CBSTART) ? 3 : (arm == A_END_OWN || arm == A_END_QBAR || arm == A_END_BAR || arm == A_END_RQBAR) ? 2 : 1;
                if (v[0] == 0 || v[idx] == 0 || v[0] == ~0ull || v[idx] == ~0ull) { zero++; continue; }
                double dlt = ((double)v[idx] - (double)v[0]) * tickUs;
                if (v[idx] < v[0]) bad++;
                dv[n++] = dlt;
            }
            qsort(dv, n, sizeof(double), cmpd);
            printf("%s,%d,%d,%d,%.2f,%.2f,%.2f,%d\n", kNames[arm], reps, bad, zero, n ? dv[n / 2] : 0, n ? dv[0] : 0, n ? dv[n - 1] : 0, bad2);
            free(dv);
        }
    }
    return 0;
}
