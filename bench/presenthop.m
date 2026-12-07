// SPDX-License-Identifier: LGPL-3.0-or-later
// presenthop: native holder for research/gpu_wait_contention.md. A window with a CAMetalLayer presents through an
// MTL4CommandQueue (nextDrawable, waitForDrawable, a clear pass into the drawable, commit, signalDrawable,
// present: M4DX's present_now) at the display rate, from one thread or from a different thread each frame (HZD
// under M4DX presents from ~14 job threads with the synchronous present path). Run bench/waitrepro next to it.
// Build: clang -O2 -fobjc-arc -framework Metal -framework QuartzCore -framework AppKit -framework Foundation
//        bench/presenthop.m -o presenthop
// Usage: presenthop <seconds> <one|hop|pool> [threads (default 14)]
//   one   every frame on the same thread
//   hop   every frame on a new thread (created and joined)
//   pool  round-robin over <threads> persistent threads, one frame each, the caller waiting for it
// LEAK=1: keep every presented drawable alive (an autoreleased drawable in a pool that is never drained).
// NOPOOL=1: no @autoreleasepool around a frame, so what Metal/CoreAnimation autorelease piles up on long-lived threads
// (the shape of M4DX's synchronous present on HZD's job threads, which never drain a pool).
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

static id<MTLDevice> dev;
static id<MTL4CommandQueue> queue;
static CAMetalLayer *layer;
static NSLock *qlock;
static id<MTLSharedEvent> timeline;
static uint64_t tl_value;
static NSMutableArray *allocs;

static NSMutableArray *leaked; // LEAK=1: every drawable is kept forever (what a never-drained pool does to it)
static int leak_mode; // LEAK=2: also the encoder, command buffer and pass descriptor; 2 = those only, 3 = all
static int no_pool; // NOPOOL=1: no autorelease pool around a frame (Wine app threads never drain one)

static void present_body(uint64_t frame)
{
    {
        id<CAMetalDrawable> d = [layer nextDrawable];
        if (!d) return;
        [qlock lock];
        [queue waitForDrawable:d];
        id<MTL4CommandAllocator> al = allocs[frame % allocs.count];
        if (tl_value >= allocs.count) [timeline waitUntilSignaledValue:tl_value - allocs.count + 1 timeoutMS:1000];
        [al reset];
        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:al];
        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
        rp.colorAttachments[0].texture = d.texture;
        rp.colorAttachments[0].loadAction = MTLLoadActionClear;
        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        double c = (frame % 120) / 120.0;
        rp.colorAttachments[0].clearColor = MTLClearColorMake(c, 0.2, 1 - c, 1);
        id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp];
        [e endEncoding];
        if (leaked && leak_mode >= 2) { [leaked addObject:e]; [leaked addObject:cb]; [leaked addObject:rp]; }
        [cb endCommandBuffer];
        [queue commit:&cb count:1];
        [queue signalEvent:timeline value:++tl_value];
        [queue signalDrawable:d];
        [d present];
        if (leaked && leak_mode != 2) [leaked addObject:d];
        [qlock unlock];
    }
}

static void present_one(uint64_t frame)
{
    if (no_pool) {
        present_body(frame);
        return;
    }
    @autoreleasepool {
        present_body(frame);
    }
}

int main(int argc, char **argv)
{
    @autoreleasepool {
        double secs = argc > 1 ? atof(argv[1]) : 30;
        const char *mode = argc > 2 ? argv[2] : "hop";
        int nthreads = argc > 3 ? atoi(argv[3]) : 14;
        no_pool = getenv("NOPOOL") && atoi(getenv("NOPOOL"));
        leak_mode = getenv("LEAK") ? atoi(getenv("LEAK")) : 0;
        if (leak_mode) leaked = [NSMutableArray array];
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSWindow *w = [[NSWindow alloc] initWithContentRect:NSMakeRect(100, 100, 800, 500)
                                                  styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        w.title = @"presenthop";
        dev = MTLCreateSystemDefaultDevice();
        layer = [CAMetalLayer layer];
        layer.device = dev;
        layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
        layer.drawableSize = CGSizeMake(1600, 1000);
        w.contentView.wantsLayer = YES;
        w.contentView.layer = layer;
        [w makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
        queue = [dev newMTL4CommandQueue];
        [queue addResidencySet:layer.residencySet];
        qlock = [NSLock new];
        timeline = [dev newSharedEvent];
        allocs = [NSMutableArray array];
        for (int i = 0; i < 4; i++) [allocs addObject:[dev newCommandAllocator]];

        NSThread *driver = [[NSThread alloc] initWithBlock:^{
            double t0 = now_s();
            uint64_t frame = 0;
            NSMutableArray *pool = [NSMutableArray array];
            NSMutableArray *sems = [NSMutableArray array], *dones = [NSMutableArray array];
            __block uint64_t pool_frame = 0;
            if (!strcmp(mode, "pool")) {
                for (int i = 0; i < nthreads; i++) {
                    dispatch_semaphore_t go = dispatch_semaphore_create(0), done = dispatch_semaphore_create(0);
                    [sems addObject:go];
                    [dones addObject:done];
                    NSThread *t = [[NSThread alloc] initWithBlock:^{
                        for (;;) {
                            dispatch_semaphore_wait(go, DISPATCH_TIME_FOREVER);
                            present_one(pool_frame);
                            dispatch_semaphore_signal(done);
                        }
                    }];
                    [pool addObject:t];
                    [t start];
                }
            }
            while (now_s() - t0 < secs) {
                if (!strcmp(mode, "one")) {
                    present_one(frame);
                } else if (!strcmp(mode, "hop")) {
                    dispatch_semaphore_t done = dispatch_semaphore_create(0);
                    uint64_t f = frame;
                    NSThread *t = [[NSThread alloc] initWithBlock:^{
                        present_one(f);
                        dispatch_semaphore_signal(done);
                    }];
                    [t start];
                    dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
                } else {
                    pool_frame = frame;
                    int i = (int)(frame % nthreads);
                    dispatch_semaphore_signal(sems[i]);
                    dispatch_semaphore_wait(dones[i], DISPATCH_TIME_FOREVER);
                }
                frame++;
            }
            printf("presenthop %s: %llu frames in %.1f s\n", mode, (unsigned long long)frame, now_s() - t0);
            fflush(stdout);
            exit(0);
        }];
        [driver start];
        [NSApp run];
    }
    return 0;
}
