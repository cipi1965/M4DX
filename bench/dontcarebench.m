// SPDX-License-Identifier: LGPL-3.0-or-later
// dontcarebench: does a DontCare load action make a full-coverage render pass, or the reads after it, slower than
// Load or Clear on Apple GPUs? (#211: on the M2 Pro, HZD's bloom/downsample passes got 2-4x slower in fragment time
// with DontCare.)
//
// Per case (target format x previous contents x load action), each rep runs three passes, each its own commit,
// timed with MTL4CommitFeedback GPUStartTime/GPUEndTime:
//   prefill  writes the target's "previous contents": noise, a smooth gradient, a Clear to 0, or noise into an
//            RGBA8 texture aliasing the target in a placement heap (not timed);
//   pass     the measured pass: load action Load / DontCare / Clear, one fullscreen draw that downsamples a 2x source
//            with 4 bilinear taps (like a bloom step), store Store;
//   read     a fullscreen draw into another target that point-samples every texel of the measured target.
// Cases are interleaved per rep. Reported: median and min of pass and read in us, over REPS reps.
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/dontcarebench.m -o bench/dontcarebench
// Run:   bench/dontcarebench [reps=200] [width=952] [height=618]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; float2 uv; };
vertex VOut vs_main(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); o.uv = float2(p.x, 1.0 - p.y); return o;
}
static float hash(float2 p) { return fract(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453); }
// Previous contents: 0 noise, 1 smooth gradient.
fragment half4 fs_fill(VOut in [[stage_in]], constant uint &kind [[buffer(0)]]) {
    if (kind == 0) {
        float2 q = in.pos.xy;
        return half4(hash(q), hash(q + 17.0), hash(q + 31.0), 1.0) * 8.0h;
    }
    return half4(in.uv.x, in.uv.y, 0.5, 1.0);
}
// The measured pass: a 4-tap bilinear downsample of a 2x source.
fragment half4 fs_down(VOut in [[stage_in]], texture2d<half> s [[texture(0)]]) {
    constexpr sampler ls(filter::linear, address::clamp_to_edge);
    float2 d = 0.5 / float2(s.get_width(), s.get_height());
    return (s.sample(ls, in.uv + float2(-d.x, -d.y)) + s.sample(ls, in.uv + float2(d.x, -d.y)) +
            s.sample(ls, in.uv + float2(-d.x, d.y)) + s.sample(ls, in.uv + float2(d.x, d.y))) * 0.25h;
}
// The read after it: every texel of the measured target, point-sampled 1:1.
fragment half4 fs_read(VOut in [[stage_in]], texture2d<half> t [[texture(0)]]) {
    return t.read(uint2(in.pos.xy)) * 0.5h;
}
)MSL";

static id<MTLDevice> dev;
static id<MTL4CommandQueue> q;
static id<MTL4CommandAllocator> al;

static void die(NSString *what, NSError *e) { NSLog(@"%@: %@", what, e); exit(1); }

static id<MTLRenderPipelineState> mkpipe(id<MTLLibrary> lib, NSString *fs, MTLPixelFormat f) {
    NSError *e = nil;
    MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
    pd.vertexFunction = [lib newFunctionWithName:@"vs_main"];
    pd.fragmentFunction = [lib newFunctionWithName:fs];
    pd.colorAttachments[0].pixelFormat = f;
    id<MTLRenderPipelineState> p = [dev newRenderPipelineStateWithDescriptor:pd error:&e];
    if (!p) die(fs, e);
    return p;
}

static id<MTLTexture> tex(MTLPixelFormat f, NSUInteger w, NSUInteger h) {
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    td.storageMode = MTLStorageModePrivate;
    td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    return [dev newTextureWithDescriptor:td];
}

// One render pass with one fullscreen draw (none when ps is nil), committed alone; returns its GPU time in us.
static double run(id<MTLTexture> rt, MTLLoadAction load, id<MTLRenderPipelineState> ps, id<MTL4ArgumentTable> at) {
    __block double us = 0;
    __block NSError *err = nil;
    @autoreleasepool {
        [al reset];
        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:al];
        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
        rp.colorAttachments[0].texture = rt;
        rp.colorAttachments[0].loadAction = load;
        rp.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
        rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
        if (ps) {   // nil: a Clear pass with no draw
            [enc setRenderPipelineState:ps];
            [enc setArgumentTable:at atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        }
        [enc endEncoding];
        [cb endCommandBuffer];
        dispatch_semaphore_t s = dispatch_semaphore_create(0);
        MTL4CommitOptions *o = [MTL4CommitOptions new];
        [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) {
            us = (f.GPUEndTime - f.GPUStartTime) * 1e6; err = f.error; dispatch_semaphore_signal(s);
        }];
        id<MTL4CommandBuffer> arr[1] = { cb };
        [q commit:arr count:1 options:o];
        dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
    }
    if (err) die(@"GPU error", err);
    return us;
}

static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
static double median(double *v, int n) { qsort(v, n, sizeof *v, cmpd); return n % 2 ? v[n / 2] : (v[n / 2 - 1] + v[n / 2]) / 2; }
static double minv(double *v, int n) { double m = v[0]; for (int i = 1; i < n; i++) if (v[i] < m) m = v[i]; return m; }

int main(int argc, char **argv) {
    @autoreleasepool {
        int reps = argc > 1 ? atoi(argv[1]) : 200;
        NSUInteger w = argc > 2 ? atoi(argv[2]) : 952, h = argc > 3 ? atoi(argv[3]) : 618;
        dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) die(@"library", e);
        q = [dev newMTL4CommandQueue];
        al = [dev newCommandAllocator];

        struct { const char *name; MTLPixelFormat f; } fmts[] = {
            { "RGBA16F", MTLPixelFormatRGBA16Float }, { "R16F", MTLPixelFormatR16Float },
        };
        const char *prevName[] = { "noise", "gradient", "cleared", "aliased" };
        struct { const char *name; MTLLoadAction a; } loads[] = {
            { "Load", MTLLoadActionLoad }, { "DontCare", MTLLoadActionDontCare }, { "Clear", MTLLoadActionClear },
        };

        // The 2x source the measured pass downsamples (gradient content, like a lit frame).
        id<MTLTexture> srcTex = tex(MTLPixelFormatRGBA16Float, w * 2, h * 2);
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e]; if (!rs) die(@"residency set", e);
        [rs addAllocation:srcTex];
        id<MTLTexture> target[2], out[2];
        id<MTLRenderPipelineState> fill[2], down[2], readp[2];
        for (int f = 0; f < 2; f++) {
            target[f] = tex(fmts[f].f, w, h); out[f] = tex(fmts[f].f, w, h);
            [rs addAllocation:target[f]]; [rs addAllocation:out[f]];
            fill[f] = mkpipe(lib, @"fs_fill", fmts[f].f);
            down[f] = mkpipe(lib, @"fs_down", fmts[f].f);
            readp[f] = mkpipe(lib, @"fs_read", fmts[f].f);
        }
        // "aliased": the measured target lives in a placement heap at the same offset as an RGBA8 texture (twice as
        // wide) that the prefill writes noise into, as HZD's transient targets alias other resources.
        id<MTLTexture> aliasT[2], aliasRt[2];
        id<MTLRenderPipelineState> fill8 = mkpipe(lib, @"fs_fill", MTLPixelFormatRGBA8Unorm);
        for (int f = 0; f < 2; f++) {
            MTLTextureDescriptor *a = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmts[f].f width:w height:h mipmapped:NO];
            a.storageMode = MTLStorageModePrivate; a.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
            MTLTextureDescriptor *b = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:w * 2 height:h mipmapped:NO];
            b.storageMode = MTLStorageModePrivate; b.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
            MTLSizeAndAlign sa = [dev heapTextureSizeAndAlignWithDescriptor:a], sb = [dev heapTextureSizeAndAlignWithDescriptor:b];
            MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
            hd.type = MTLHeapTypePlacement; hd.storageMode = MTLStorageModePrivate;
            hd.size = sa.size > sb.size ? sa.size : sb.size;
            id<MTLHeap> heap = [dev newHeapWithDescriptor:hd];
            aliasT[f] = [heap newTextureWithDescriptor:a offset:0];
            aliasRt[f] = [heap newTextureWithDescriptor:b offset:0];
            if (!heap || !aliasT[f] || !aliasRt[f]) die(@"placement heap", nil);
            [rs addAllocation:heap];
        }
        id<MTLBuffer> kindBuf[2];
        for (int k = 0; k < 2; k++) {
            kindBuf[k] = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
            *(uint32_t *)kindBuf[k].contents = k;
            [rs addAllocation:kindBuf[k]];
        }
        [rs commit]; [q addResidencySet:rs];

        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
        atd.maxBufferBindCount = 1; atd.maxTextureBindCount = 1;
        id<MTL4ArgumentTable> atFill[2], atDown, atRead[2], atReadA[2];
        for (int k = 0; k < 2; k++) {
            atFill[k] = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atFill[k]) die(@"arg table", e);
            [atFill[k] setAddress:kindBuf[k].gpuAddress atIndex:0];
        }
        atDown = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atDown) die(@"arg table", e);
        [atDown setTexture:srcTex.gpuResourceID atIndex:0];
        for (int f = 0; f < 2; f++) {
            atRead[f] = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atRead[f]) die(@"arg table", e);
            [atRead[f] setTexture:target[f].gpuResourceID atIndex:0];
            atReadA[f] = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atReadA[f]) die(@"arg table", e);
            [atReadA[f] setTexture:aliasT[f].gpuResourceID atIndex:0];
        }
        // Source contents: a smooth gradient.
        id<MTLRenderPipelineState> fillSrc = mkpipe(lib, @"fs_fill", MTLPixelFormatRGBA16Float);
        run(srcTex, MTLLoadActionDontCare, fillSrc, atFill[1]);

        enum { NF = 2, NP = 4, NL = 3 };
        double *passT = calloc((size_t)NF * NP * NL * reps, sizeof(double));
        double *readT = calloc((size_t)NF * NP * NL * reps, sizeof(double));
        // Warm up the GPU clocks.
        for (int i = 0; i < 200; i++) run(target[0], MTLLoadActionLoad, down[0], atDown);
        for (int r = 0; r < reps; r++)
            for (int f = 0; f < NF; f++)
                for (int p = 0; p < NP; p++)
                    for (int l = 0; l < NL; l++) {
                        id<MTLTexture> t = p == 3 ? aliasT[f] : target[f];
                        if (p < 2) run(t, MTLLoadActionDontCare, fill[f], atFill[p]);
                        else if (p == 2) run(t, MTLLoadActionClear, nil, nil);
                        else run(aliasRt[f], MTLLoadActionDontCare, fill8, atFill[0]);
                        size_t i = (((size_t)f * NP + p) * NL + l) * reps + r;
                        passT[i] = run(t, loads[l].a, down[f], atDown);
                        readT[i] = run(out[f], MTLLoadActionDontCare, readp[f], p == 3 ? atReadA[f] : atRead[f]);
                    }
        printf("%s, %lux%lu, %d reps; GPU us per pass (median / min)\n", dev.name.UTF8String, (unsigned long)w,
               (unsigned long)h, reps);
        printf("%-8s %-9s %-9s %18s %18s\n", "format", "previous", "load", "measured pass", "read after");
        for (int f = 0; f < NF; f++)
            for (int p = 0; p < NP; p++)
                for (int l = 0; l < NL; l++) {
                    size_t i = (((size_t)f * NP + p) * NL + l) * reps;
                    double pm = median(passT + i, reps), pn = minv(passT + i, reps);
                    double rm = median(readT + i, reps), rn = minv(readT + i, reps);
                    printf("%-8s %-9s %-9s %9.1f / %6.1f %9.1f / %6.1f\n", fmts[f].name, prevName[p], loads[l].name,
                           pm, pn, rm, rn);
                }
    }
    return 0;
}
