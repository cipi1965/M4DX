// SPDX-License-Identifier: LGPL-3.0-or-later
// presentqueue: native model of M4DX's present path (src/unix/src/swapchain.rs present_now) with a GPU-bound frame,
// for the M4DX_PRESENT_QUEUE A/B. Each frame: wait until at most LATENCY frames are in flight (DXGI's frame-latency
// fence), nextDrawable, one command buffer on the app queue with DISPATCHES compute dispatches (GPU load: GROUPS x 64
// threads x ITERS loop steps each) and a clear of back buffer n % BUFFERS, then the present:
//   old   the app queue waits for the drawable (waitForDrawable), draws the back buffer into it, signalDrawable,
//         present (M4DX main; M4DX_PRESENT_QUEUE=0)
//   inline  the app queue signals `ready` = n and waits for `shown` = n - (BUFFERS - 1); a second MTL4CommandQueue waits
//         for `ready` = n and the drawable, draws, presents and signals `shown` = n (M4DX_PRESENT_QUEUE=inline)
//   thread  as inline, but nextDrawable and the present are on a present thread, which presents the newest completed
//         frame and drops older ones (M4DX_PRESENT_QUEUE default)
//   tear  old with displaySyncEnabled = NO (M4DX_ALLOW_TEARING=1)
//   none  no present at all (the frame's GPU time: frames are serial on the GPU)
// and the latency fence is signalled on the app queue. Prints the CPU frame interval, the app queue's GPU time per
// frame (commit feedback; overlapping command buffers make it approximate), and the display intervals of the drawables (presentedTime).
// Build: clang -O2 -fobjc-arc -framework Metal -framework QuartzCore -framework AppKit -framework Foundation
//        bench/presentqueue.m -o presentqueue
// Usage: presentqueue <old|inline|thread|tear|none> [seconds (6)]
// Environment: WORK (compute; frag: DISPATCHES full-screen draws of ITERS loop steps per pixel instead), ITERS (3000),
//   GROUPS (512), DISPATCHES (200), BUFFERS (3), LATENCY (3), FULLSCREEN (0: an 800x500 window;
//   1: a borderless window covering the main screen), DRAWABLES (3, or 2: CAMetalLayer maximumDrawableCount), WIDTH/HEIGHT (drawable size; default the window's pixel size)
#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#include <mach/mach_time.h>
#include <stdlib.h>
#include <string.h>

static double now_s(void)
{
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1e9;
}

static unsigned envu(const char *k, unsigned d)
{
    const char *v = getenv(k);
    return v && *v ? (unsigned)strtoul(v, NULL, 10) : d;
}

static const char *KERNEL =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct A { device uint *buf; uint iters; };\n"
    "kernel void load(constant A &a [[buffer(0)]], uint id [[thread_position_in_grid]]) {\n"
    "    uint x = id;\n"
    "    for (uint i = 0; i < a.iters; i++) x = x * 1664525u + 1013904223u;\n"
    "    if (x == 0x9e3779b9u) a.buf[0] = x;\n"
    "}\n"
    "struct V { float4 pos [[position]]; float2 uv; };\n"
    "vertex V tri_vs(uint vid [[vertex_id]]) {\n"
    "    float2 p = float2((vid << 1) & 2, vid & 2);\n"
    "    V o; o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0); o.uv = float2(p.x, 1.0 - p.y); return o;\n"
    "}\n"
    "fragment float4 present_fs(V in [[stage_in]], texture2d<float> t [[texture(0)]]) {\n"
    "    constexpr sampler s(filter::linear, address::clamp_to_edge);\n"
    "    return t.sample(s, in.uv);\n"
    "}\n"
    "fragment float4 load_fs(V in [[stage_in]], constant A &a [[buffer(0)]]) {\n"
    "    uint x = uint(in.pos.x) * 7919u + uint(in.pos.y);\n"
    "    for (uint i = 0; i < a.iters; i++) x = x * 1664525u + 1013904223u;\n"
    "    return float4(float(x & 255u) / 255.0, 0.3, 0.5, 1.0);\n"
    "}\n";

static double pct(NSMutableArray *a, double p)
{
    if (!a.count) return 0;
    NSArray *s = [a sortedArrayUsingSelector:@selector(compare:)];
    NSUInteger i = (NSUInteger)(p * (double)(s.count - 1) + 0.5);
    return [s[i] doubleValue];
}

static double mean(NSMutableArray *a)
{
    double t = 0;
    for (NSNumber *n in a) t += n.doubleValue;
    return a.count ? t / (double)a.count : 0;
}

int main(int argc, char **argv)
{
    @autoreleasepool {
        const char *mode = argc > 1 ? argv[1] : "new";
        double secs = argc > 2 ? atof(argv[2]) : 6;
        const int INLINE = !strcmp(mode, "inline"), THREAD = !strcmp(mode, "thread"), TEAR = !strcmp(mode, "tear"), NONE = !strcmp(mode, "none");
        const int NEW = INLINE || THREAD;
        if (!NEW && !TEAR && !NONE && strcmp(mode, "old")) { fprintf(stderr, "mode: old|inline|thread|tear|none\n"); return 2; }
        const unsigned ITERS = envu("ITERS", 3000), GROUPS = envu("GROUPS", 512), DISPATCHES = envu("DISPATCHES", 200);
        const unsigned NB = envu("BUFFERS", 3) < 2 ? 2 : envu("BUFFERS", 3) > 8 ? 8 : envu("BUFFERS", 3);
        const unsigned LATENCY = envu("LATENCY", 3) ? envu("LATENCY", 3) : 1, FULL = envu("FULLSCREEN", 0);
        const char *work = getenv("WORK") ? getenv("WORK") : "compute";
        const int FRAG = !strcmp(work, "frag");

        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSScreen *scr = NSScreen.mainScreen;
        NSRect r = FULL ? scr.frame : NSMakeRect(120, 120, 800, 500);
        NSWindow *w = [[NSWindow alloc] initWithContentRect:r styleMask:FULL ? NSWindowStyleMaskBorderless : NSWindowStyleMaskTitled
                                                    backing:NSBackingStoreBuffered defer:NO];
        // On top and on every Space (also over another app's full-screen Space): an occluded window's drawables are
        // throttled and never shown, which says nothing about the display.
        w.level = FULL ? NSMainMenuWindowLevel + 1 : NSFloatingWindowLevel;
        w.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
        w.title = @"presentqueue";
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        CAMetalLayer *layer = [CAMetalLayer layer];
        layer.device = dev;
        layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
        layer.framebufferOnly = NO;
        unsigned W = envu("WIDTH", (unsigned)(r.size.width * scr.backingScaleFactor));
        unsigned H = envu("HEIGHT", (unsigned)(r.size.height * scr.backingScaleFactor));
        layer.drawableSize = CGSizeMake(W, H);
        layer.maximumDrawableCount = envu("DRAWABLES", 3) == 2 ? 2 : 3;
        layer.displaySyncEnabled = !TEAR;
        w.contentView.wantsLayer = YES;
        w.contentView.layer = layer;
        [w makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];

        id<MTL4CommandQueue> main_q = [dev newMTL4CommandQueue];
        id<MTL4CommandQueue> pres_q = NEW ? [dev newMTL4CommandQueue] : main_q;
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:@(KERNEL) options:nil error:&err];
        id<MTLComputePipelineState> pso = lib ? [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"load"] error:&err] : nil;
        if (!pso) { fprintf(stderr, "pipeline: %s\n", err.localizedDescription.UTF8String); return 1; }
        // The present pass as M4DX draws it (a full-screen triangle sampling the back buffer), and WORK=frag's load.
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.vertexFunction = [lib newFunctionWithName:@"tri_vs"];
        pd.fragmentFunction = [lib newFunctionWithName:@"present_fs"];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
        id<MTLRenderPipelineState> present_pso = [dev newRenderPipelineStateWithDescriptor:pd error:&err];
        pd.fragmentFunction = [lib newFunctionWithName:@"load_fs"];
        id<MTLRenderPipelineState> frag_pso = [dev newRenderPipelineStateWithDescriptor:pd error:&err];
        if (!present_pso || !frag_pso) { fprintf(stderr, "render pipeline: %s\n", err.localizedDescription.UTF8String); return 1; }
        id<MTLBuffer> buf = [dev newBufferWithLength:64 options:MTLResourceStorageModeShared];
        id<MTLBuffer> args = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
        ((uint64_t *)args.contents)[0] = buf.gpuAddress;
        ((uint32_t *)args.contents)[2] = ITERS;
        NSMutableArray<id<MTLTexture>> *back = [NSMutableArray array];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm width:W height:H mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
        td.storageMode = MTLStorageModePrivate;
        for (unsigned i = 0; i < NB; i++) [back addObject:[dev newTextureWithDescriptor:td]];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> res = [dev newResidencySetWithDescriptor:rd error:&err];
        [res addAllocation:buf];
        [res addAllocation:args];
        for (id<MTLTexture> t in back) [res addAllocation:t];
        [res commit];
        [main_q addResidencySet:res];
        if (NEW) [pres_q addResidencySet:res];
        [pres_q addResidencySet:layer.residencySet];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
        atd.maxBufferBindCount = 1;
        id<MTL4ArgumentTable> table = [dev newArgumentTableWithDescriptor:atd error:&err];
        [table setAddress:args.gpuAddress atIndex:0];
        MTL4ArgumentTableDescriptor *ptd = [MTL4ArgumentTableDescriptor new];
        ptd.maxTextureBindCount = 1;
        id<MTL4ArgumentTable> ptable = [dev newArgumentTableWithDescriptor:ptd error:&err];

        // Timelines: one per queue (allocator reuse), plus ready/shown (new) and the latency fence.
        id<MTLSharedEvent> main_tl = [dev newSharedEvent], pres_tl = NEW ? [dev newSharedEvent] : main_tl;
        id<MTLSharedEvent> ready = [dev newSharedEvent], shown = [dev newSharedEvent], latency = [dev newSharedEvent];
        __block uint64_t main_v = 0, pres_v = 0;
        enum { RING = 8 };
        NSMutableArray *main_al = [NSMutableArray array], *pres_al = [NSMutableArray array];
        for (int i = 0; i < RING; i++) {
            [main_al addObject:[dev newCommandAllocator]];
            [pres_al addObject:[dev newCommandAllocator]];
        }
        NSLock *lock = [NSLock new];
        NSMutableArray *gpu_ms = [NSMutableArray array], *disp_ms = [NSMutableArray array], *cpu_ms = [NSMutableArray array];
        __block double last_shown = 0, measure_from = 0;
        __block unsigned not_shown = 0, backpressure = 0;

        // The present pass: back buffer `bb` of present n -> drawable d, on the present queue.
        __block unsigned dropped = 0;
        void (^present_frame)(id<CAMetalDrawable>, id<MTLTexture>, uint64_t) = ^(id<CAMetalDrawable> d, id<MTLTexture> bb, uint64_t n) {
            [pres_q waitForDrawable:d];
            uint64_t *pv = NEW ? &pres_v : &main_v;
            NSMutableArray *pal = NEW ? pres_al : main_al;
            if (*pv >= RING) [pres_tl waitUntilSignaledValue:*pv - RING + 1 timeoutMS:5000];
            id<MTL4CommandAllocator> pa = pal[*pv % RING];
            [pa reset];
            id<MTL4CommandBuffer> pcb = [dev newCommandBuffer];
            [pcb beginCommandBufferWithAllocator:pa];
            MTL4RenderPassDescriptor *pp = [MTL4RenderPassDescriptor new];
            pp.colorAttachments[0].texture = d.texture;
            pp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            pp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTL4RenderCommandEncoder> pe = [pcb renderCommandEncoderWithDescriptor:pp];
            [pe barrierAfterQueueStages:MTLStageFragment | MTLStageDispatch | MTLStageBlit beforeStages:MTLStageVertex | MTLStageFragment
                      visibilityOptions:MTL4VisibilityOptionDevice];
            [pe setRenderPipelineState:present_pso];
            [ptable setTexture:bb.gpuResourceID atIndex:0];
            [pe setArgumentTable:ptable atStages:MTLRenderStageFragment];
            [pe drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            [pe endEncoding];
            [pcb endCommandBuffer];
            [pres_q commit:&pcb count:1];
            [pres_q signalEvent:pres_tl value:++*pv];
            [pres_q signalDrawable:d];
            [d addPresentedHandler:^(id<MTLDrawable> dr) {
                double pt = dr.presentedTime;
                [lock lock];
                if (pt <= 0) {
                    if (now_s() >= measure_from) not_shown++;
                } else {
                    if (last_shown > 0 && pt >= measure_from) [disp_ms addObject:@((pt - last_shown) * 1e3)];
                    last_shown = pt;
                }
                [lock unlock];
            }];
            [d present];
            if (NEW) [pres_q signalEvent:shown value:n];
        };
        // thread: M4DX's present thread (swapchain.rs present_job): waits for the oldest frame's work, takes the newest
        // completed frame (older ones dropped), takes a drawable, takes a newer completed frame if one appeared, presents.
        NSCondition *mail = [NSCondition new];
        NSMutableArray<NSNumber *> *jobs = [NSMutableArray array];
        if (THREAD) {
            NSThread *pt = [[NSThread alloc] initWithBlock:^{
                uint64_t (^newest)(uint64_t) = ^uint64_t(uint64_t cur) {
                    [mail lock];
                    if (!cur && jobs.count) { cur = jobs[0].unsignedLongLongValue; [jobs removeObjectAtIndex:0]; }
                    while (jobs.count && jobs[0].unsignedLongLongValue <= ready.signaledValue) {
                        cur = jobs[0].unsignedLongLongValue;
                        [jobs removeObjectAtIndex:0];
                        if (now_s() >= measure_from) dropped++;
                    }
                    [mail unlock];
                    return cur;
                };
                for (;;) {
                    @autoreleasepool {
                        [mail lock];
                        while (!jobs.count) [mail wait];
                        uint64_t first = jobs[0].unsignedLongLongValue;
                        [mail unlock];
                        [ready waitUntilSignaledValue:first timeoutMS:5000];
                        uint64_t n = newest(0);
                        id<CAMetalDrawable> d = [layer nextDrawable];
                        n = newest(n);
                        if (!d) { [pres_q signalEvent:shown value:n]; continue; }
                        [pres_q waitForEvent:ready value:n];
                        present_frame(d, back[(n - 1) % NB], n);
                    }
                }
            }];
            [pt start];
        }

        NSThread *driver = [[NSThread alloc] initWithBlock:^{
            double t0 = now_s(), prev = 0;
            measure_from = t0 + 1.0;
            uint64_t n = 0;
            while (now_s() - t0 < secs + 1.0) {
                @autoreleasepool {
                    n++;
                    if (n > LATENCY) [latency waitUntilSignaledValue:n - LATENCY timeoutMS:5000];
                    double t = now_s();
                    if (prev && t >= measure_from) [cpu_ms addObject:@((t - prev) * 1e3)];
                    prev = t;
                    id<CAMetalDrawable> d = NONE || THREAD ? nil : [layer nextDrawable];
                    if (!d && !NONE && !THREAD) { fprintf(stderr, "no drawable\n"); continue; }
                    // The frame.
                    if (main_v >= RING) [main_tl waitUntilSignaledValue:main_v - RING + 1 timeoutMS:5000];
                    id<MTL4CommandAllocator> al = main_al[main_v % RING];
                    [al reset];
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:al];
                    id<MTL4ComputeCommandEncoder> ce = FRAG ? nil : [cb computeCommandEncoder];
                    // Frames are serial on the GPU (as M4DX's ExecuteCommandLists barrier makes them): MTL4 command buffers
                    // of one queue otherwise overlap.
                    [ce barrierAfterQueueStages:MTLStageDispatch | MTLStageFragment | MTLStageBlit beforeStages:MTLStageDispatch
                              visibilityOptions:MTL4VisibilityOptionDevice];
                    [ce setComputePipelineState:pso];
                    [ce setArgumentTable:table];
                    for (unsigned i = 0; i < DISPATCHES; i++)
                        [ce dispatchThreadgroups:MTLSizeMake(GROUPS, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    [ce endEncoding];
                    id<MTLTexture> bb = back[(n - 1) % NB];
                    if (FRAG) {
                        // WORK=frag: DISPATCHES full-screen draws into the back buffer, ITERS loop steps per pixel each.
                        MTL4RenderPassDescriptor *lp = [MTL4RenderPassDescriptor new];
                        lp.colorAttachments[0].texture = bb;
                        lp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                        lp.colorAttachments[0].storeAction = MTLStoreActionStore;
                        id<MTL4RenderCommandEncoder> le = [cb renderCommandEncoderWithDescriptor:lp];
                        [le barrierAfterQueueStages:MTLStageDispatch | MTLStageFragment | MTLStageBlit beforeStages:MTLStageVertex | MTLStageFragment
                                  visibilityOptions:MTL4VisibilityOptionDevice];
                        [le setRenderPipelineState:frag_pso];
                        [le setArgumentTable:table atStages:MTLRenderStageFragment];
                        for (unsigned i = 0; i < DISPATCHES; i++) [le drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                        [le endEncoding];
                    }
                    if (!FRAG) {
                        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                        rp.colorAttachments[0].texture = bb;
                        rp.colorAttachments[0].loadAction = MTLLoadActionClear;
                        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                        double c = (double)(n % 120) / 120.0;
                        rp.colorAttachments[0].clearColor = MTLClearColorMake(c, 0.3, 1 - c, 1);
                        id<MTL4RenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:rp];
                        [re endEncoding];
                    }
                    [cb endCommandBuffer];
                    MTL4CommitOptions *opts = [MTL4CommitOptions new];
                    [opts addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
                        if (now_s() < measure_from) return;
                        [lock lock];
                        [gpu_ms addObject:@((fb.GPUEndTime - fb.GPUStartTime) * 1e3)];
                        [lock unlock];
                    }];
                    [main_q commit:&cb count:1 options:opts];
                    [main_q signalEvent:main_tl value:++main_v];
                    if (NEW) {
                        [main_q signalEvent:ready value:n];
                        if (n > NB - 1 && shown.signaledValue < n - (NB - 1)) {
                            [main_q waitForEvent:shown value:n - (NB - 1)];
                            if (now_s() >= measure_from) backpressure++;
                        }
                        if (INLINE) [pres_q waitForEvent:ready value:n];
                    }
                    if (NONE) {
                        [main_q signalEvent:latency value:n];
                        continue;
                    }
                    if (THREAD) {
                        [mail lock];
                        [jobs addObject:@(n)];
                        [mail signal];
                        [mail unlock];
                    } else {
                        present_frame(d, bb, n);
                    }
                    // DXGI's frame-latency fence, on the app queue after the present.
                    [main_q signalEvent:latency value:n];
                }
            }
            [main_tl waitUntilSignaledValue:main_v timeoutMS:5000];
            if (NEW) [shown waitUntilSignaledValue:n timeoutMS:5000];
            [pres_tl waitUntilSignaledValue:*(NEW ? &pres_v : &main_v) timeoutMS:5000];
            usleep(100000);
            [lock lock];
            unsigned near8 = 0, near16 = 0, near25 = 0;
            for (NSNumber *x in disp_ms) {
                double v = x.doubleValue;
                if (fabs(v - 8.33) < 1.5) near8++;
                else if (fabs(v - 16.67) < 1.5) near16++;
                else if (fabs(v - 25.0) < 1.5) near25++;
            }
            __block int vis = -1;
            dispatch_sync(dispatch_get_main_queue(), ^{ vis = (w.occlusionState & NSWindowOcclusionStateVisible) != 0; });
            printf("presentqueue %s: visible %d, %s %ux%u, %u drawables, %u buffers, latency %u, work %s %u x %u groups x %u iters; %.1f s\n", mode, vis, FULL ? "fullscreen" : "window", W, H,
                   (unsigned)layer.maximumDrawableCount, NB, LATENCY, work, DISPATCHES, GROUPS, ITERS, secs);
            printf("  CPU frame ms: median %.2f mean %.2f p90 %.2f (%zu frames)\n", pct(cpu_ms, 0.5), mean(cpu_ms), pct(cpu_ms, 0.9), (size_t)cpu_ms.count);
            printf("  GPU frame ms: median %.2f mean %.2f\n", pct(gpu_ms, 0.5), mean(gpu_ms));
            printf("  display interval ms: median %.2f mean %.2f p90 %.2f; ~8.3 %u, ~16.7 %u, ~25 %u; %zu shown, %u not shown\n", pct(disp_ms, 0.5), mean(disp_ms),
                   pct(disp_ms, 0.9), near8, near16, near25, (size_t)disp_ms.count, not_shown);
            if (NEW) printf("  app queue waited for the present queue: %u frames; frames dropped: %u\n", backpressure, dropped);
            printf("RESULT mode=%s cpu=%.3f gpu=%.3f disp=%.3f\n", mode, mean(cpu_ms), mean(gpu_ms), mean(disp_ms));
            [lock unlock];
            fflush(stdout);
            exit(0);
        }];
        [driver start];
        [NSApp run];
    }
    return 0;
}
