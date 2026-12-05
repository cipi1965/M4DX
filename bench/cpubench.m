// SPDX-License-Identifier: LGPL-3.0-or-later
// cpubench: CPU cost of Metal 4 encoder opens and submits, the parts of M4DX's unix-side CPU time spent in the driver.
// Build (x86_64, like the unix side under Rosetta):
//   clang -arch x86_64 -O2 -fobjc-arc -framework Metal -framework Foundation bench/cpubench.m -o bench/cpubench
// Run:   bench/cpubench [reps] [res]   (one line per case: µs per operation, median over reps; "res": residency-set commits)
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static double now_us(void) {
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1000.0;
}
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double median(double *v, int n) { qsort(v, n, sizeof *v, cmpd); return v[n / 2]; }

static id<MTLDevice> dev;
static id<MTL4CommandQueue> q;
static id<MTLSharedEvent> ev;
static uint64_t evv;
static id<MTL4CommandAllocator> alloc;
static id<MTLResidencySet> rs;

static id<MTLTexture> tex(MTLPixelFormat f, int w, int h) {
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    d.storageMode = MTLStorageModePrivate;
    id<MTLTexture> t = [dev newTextureWithDescriptor:d];
    [rs addAllocation:t];
    return t;
}

static void finish(id<MTL4CommandBuffer> cb) {
    [cb endCommandBuffer];
    id<MTL4CommandBuffer> cbs[1] = {cb};
    [q commit:cbs count:1];
    [q signalEvent:ev value:++evv];
    [ev waitUntilSignaledValue:evv timeoutMS:5000];
}

typedef struct { int colors; BOOL depth, stencil, vis, reuse; MTLLoadAction load; } PassCase;

// µs per renderCommandEncoderWithDescriptor (+ separately endEncoding), N encoders per command buffer.
static void bench_open(const char *name, PassCase c, NSArray<id<MTLTexture>> *rts, id<MTLTexture> ds, id<MTLBuffer> visb, int reps) {
    const int N = 145;
    double open[64], end[64], setup[64];
    MTL4RenderPassDescriptor *shared = nil;
    for (int r = 0; r < reps + 4; r++) {
        [alloc reset];
        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:alloc];
        double to = 0, te = 0, ts = 0;
        for (int i = 0; i < N; i++) {
            double t0 = now_us();
            MTL4RenderPassDescriptor *rp = (c.reuse && shared) ? shared : [MTL4RenderPassDescriptor new];
            if (!(c.reuse && shared)) {
                for (int k = 0; k < c.colors; k++) {
                    rp.colorAttachments[k].texture = rts[k];
                    rp.colorAttachments[k].loadAction = c.load;
                    rp.colorAttachments[k].storeAction = MTLStoreActionStore;
                }
                if (c.depth) {
                    rp.depthAttachment.texture = ds;
                    rp.depthAttachment.loadAction = c.load;
                    rp.depthAttachment.storeAction = MTLStoreActionStore;
                }
                if (c.stencil) {
                    rp.stencilAttachment.texture = ds;
                    rp.stencilAttachment.loadAction = c.load;
                    rp.stencilAttachment.storeAction = MTLStoreActionStore;
                }
                rp.renderTargetWidth = rts[0].width;
                rp.renderTargetHeight = rts[0].height;
                if (c.vis) { rp.visibilityResultBuffer = visb; rp.visibilityResultType = MTLVisibilityResultTypeAccumulate; }
                if (c.reuse) shared = rp;
            }
            double t1 = now_us();
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp];
            double t2 = now_us();
            [e endEncoding];
            double t3 = now_us();
            ts += t1 - t0; to += t2 - t1; te += t3 - t2;
        }
        finish(cb);
        if (r >= 4) { setup[r - 4] = ts / N; open[r - 4] = to / N; end[r - 4] = te / N; }
    }
    printf("%-44s setup %6.2f  open %6.2f  end %6.2f us\n", name, median(setup, reps), median(open, reps), median(end, reps));
}

// µs per commit, M command buffers each with one compute encoder; variants of what M4DX does around each commit.
typedef struct { BOOL feedback, signal, residency_commit, wait_signalled; int cbs; } CommitCase;
static void bench_commit(const char *name, CommitCase c, int reps) {
    const int N = 15;
    double tc[64], tb[64];
    NSMutableArray *allocs = [NSMutableArray array];
    for (int i = 0; i < N * c.cbs; i++) [allocs addObject:[dev newCommandAllocator]];
    id<MTLSharedEvent> other = [dev newSharedEvent];
    other.signaledValue = 100;
    for (int r = 0; r < reps + 4; r++) {
        double sum = 0, sumb = 0;
        for (int i = 0; i < N; i++) {
            id<MTL4CommandBuffer> cbs[8];
            double t0 = now_us();
            for (int k = 0; k < c.cbs; k++) {
                id<MTL4CommandAllocator> a = allocs[i * c.cbs + k];
                [a reset];
                cbs[k] = [dev newCommandBuffer];
                [cbs[k] beginCommandBufferWithAllocator:a];
                id<MTL4ComputeCommandEncoder> e = [cbs[k] computeCommandEncoder];
                [e barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                [e endEncoding];
                [cbs[k] endCommandBuffer];
            }
            double t1 = now_us();
            if (c.wait_signalled) [q waitForEvent:other value:50];
            if (c.residency_commit) [rs commit];
            if (c.feedback) {
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { if (fb.error) fprintf(stderr, "err\n"); }];
                [q commit:cbs count:c.cbs options:o];
            } else {
                [q commit:cbs count:c.cbs];
            }
            if (c.signal) [q signalEvent:ev value:++evv];
            double t2 = now_us();
            sumb += t1 - t0; sum += t2 - t1;
        }
        [q signalEvent:ev value:++evv];
        [ev waitUntilSignaledValue:evv timeoutMS:5000];
        if (r >= 4) { tc[r - 4] = sum / N; tb[r - 4] = sumb / N; }
    }
    printf("%-44s build %6.2f  commit %6.2f us\n", name, median(tb, reps), median(tc, reps));
}

// µs per residency-set commit after adding or removing one allocation, for a set of n allocations.
static void bench_residency(int n, int reps) {
    MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
    rd.initialCapacity = n + 64;
    id<MTLResidencySet> set = [dev newResidencySetWithDescriptor:rd error:nil];
    NSMutableArray *keep = [NSMutableArray array];
    for (int i = 0; i < n; i++) { id<MTLBuffer> b = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate]; [keep addObject:b]; [set addAllocation:b]; }
    [set commit];
    [q addResidencySet:set];
    double ta[64], tr[64], tn[64];
    for (int r = 0; r < reps + 4; r++) {
        id<MTLBuffer> b = [dev newBufferWithLength:65536 options:MTLResourceStorageModePrivate];
        double t0 = now_us();
        [set addAllocation:b];
        [set commit];
        double t1 = now_us();
        [set removeAllocation:b];
        [set commit];
        double t2 = now_us();
        [set commit];
        double t3 = now_us();
        if (r >= 4) { ta[r - 4] = t1 - t0; tr[r - 4] = t2 - t1; tn[r - 4] = t3 - t2; }
    }
    [q removeResidencySet:set];
    printf("residency set of %6d: add+commit %7.2f  remove+commit %7.2f  commit unchanged %6.2f us\n", n, median(ta, reps), median(tr, reps), median(tn, reps));
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int reps = argc > 1 ? atoi(argv[1]) : 30;
        if (reps > 64) reps = 64;
        dev = MTLCreateSystemDefaultDevice();
        q = [dev newMTL4CommandQueue];
        ev = [dev newSharedEvent];
        alloc = [dev newCommandAllocator];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        rs = [dev newResidencySetWithDescriptor:rd error:nil];
        NSMutableArray *rts = [NSMutableArray array];
        for (int i = 0; i < 4; i++) [rts addObject:tex(i == 0 ? MTLPixelFormatRGBA16Float : MTLPixelFormatRGBA8Unorm, 1728, 1117)];
        id<MTLTexture> ds = tex(MTLPixelFormatDepth32Float_Stencil8, 1728, 1117);
        id<MTLBuffer> visb = [dev newBufferWithLength:65536 options:MTLResourceStorageModeShared];
        [rs addAllocation:visb];
        // Filler allocations so the residency set looks like a game's (thousands of resources).
        for (int i = 0; i < 3000; i++) [rs addAllocation:[dev newBufferWithLength:65536 options:MTLResourceStorageModePrivate]];
        [rs commit];
        [q addResidencySet:rs];
        printf("arch %s\n",
#if defined(__x86_64__)
               "x86_64"
#else
               "arm64"
#endif
        );
        if (argc > 2 && !strcmp(argv[2], "res")) {
            for (int n = 10; n <= 40000; n *= 4) bench_residency(n, reps);
            return 0;
        }
        PassCase base = {1, NO, NO, NO, NO, MTLLoadActionLoad};
        bench_open("1 colour, load", base, rts, ds, visb, reps);
        PassCase p = base; p.reuse = YES;
        bench_open("1 colour, load, descriptor reused", p, rts, ds, visb, reps);
        p = base; p.load = MTLLoadActionDontCare;
        bench_open("1 colour, dontcare", p, rts, ds, visb, reps);
        p = base; p.depth = YES; p.stencil = YES;
        bench_open("1 colour + depth/stencil", p, rts, ds, visb, reps);
        p = base; p.colors = 0; p.depth = YES; p.stencil = YES;
        bench_open("depth/stencil only", p, rts, ds, visb, reps);
        p = base; p.colors = 0; p.depth = YES;
        bench_open("depth only (no stencil attachment)", p, rts, ds, visb, reps);
        p = base; p.colors = 4; p.depth = YES; p.stencil = YES;
        bench_open("4 colours + depth/stencil", p, rts, ds, visb, reps);
        p.reuse = YES;
        bench_open("4 colours + depth/stencil, reused", p, rts, ds, visb, reps);
        p = base; p.depth = YES; p.stencil = YES; p.vis = YES;
        bench_open("1 colour + d/s + visibility buffer", p, rts, ds, visb, reps);

        CommitCase cc = {NO, NO, NO, NO, 1};
        bench_commit("commit 1 cb", cc, reps);
        cc.signal = YES;
        bench_commit("commit 1 cb + signal", cc, reps);
        cc.feedback = YES;
        bench_commit("commit 1 cb + signal + feedback", cc, reps);
        cc.residency_commit = YES;
        bench_commit("... + residency commit (unchanged)", cc, reps);
        cc.residency_commit = NO; cc.wait_signalled = YES;
        bench_commit("... + waitForEvent already signalled", cc, reps);
        cc = (CommitCase){YES, YES, NO, NO, 2};
        bench_commit("commit 2 cbs + signal + feedback", cc, reps);
        cc.cbs = 4;
        bench_commit("commit 4 cbs + signal + feedback", cc, reps);
    }
    return 0;
}
