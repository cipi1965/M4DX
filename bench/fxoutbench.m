// SPDX-License-Identifier: LGPL-3.0-or-later
// fxoutbench: what does it cost to hand Metal's temporal scaler (MetalFX, src/unix/src/upscale.rs) an output texture it
// can't take, so its result is copied into the game's texture? MetalFX asks for Read|Write|RenderTarget
// (outputTextureUsage). And, on GPUs where ShaderWrite turns lossless compression off (Apple8, Apple9), does the later
// full-screen read of an uncompressed output cost more than the copy saves?
//
// Arms, by the usage of the game's output texture and how the scaler's result reaches it:
//   direct    RT|Read|Write|PixelFormatView (M4DX's usage for RENDER_TARGET + UNORDERED_ACCESS): the scaler writes it
//   nopfv     RT|Read|Write: the same without PixelFormatView (M4DX doesn't create this today)
//   uavonly   Read|Write|PixelFormatView (M4DX's usage for UNORDERED_ACCESS alone; no RenderTarget): through a
//             Read|Write|RenderTarget scratch texture, copied into it (upscale.rs `scratch`)
//   rtonly    RT|Read (no UNORDERED_ACCESS): through the same scratch texture
//   twin      RT|Read, written through M4DX_RT_COMPRESS's ShaderWrite twin (rtc.rs), as a game's frame does it: texture
//             -> twin on entering UNORDERED_ACCESS, scaler, twin -> texture, and once more on leaving the state
// Each arm has its own scaler (its own history) fed the same inputs. A frame is two commits, timed with
// MTL4CommitFeedback: `fx` = scaler and copies, with M4DX's full barrier on each side; `read` = a full-screen draw
// into RGBA8 at the output size that reads five texels a pixel (as a sharpening pass would). Arms are interleaved,
// rotating their order; per arm the median and quartiles in us, and the median of the per-frame differences to `direct`.
// First, untimed, VERIFY frames whose outputs are read back and compared byte for byte with `direct`.
// Last, whether RenderTarget usage by itself costs an UNORDERED_ACCESS texture anything: a compute shader writes every
// texel of the `direct` and the `uavonly` texture (`cs write`), then the same read.
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework MetalFX -framework Foundation -framework IOKit \
//          -framework CoreFoundation -lIOReport bench/fxoutbench.m -o build/fxoutbench
// Run:   build/fxoutbench [frames=150] [out_w=1814] [out_h=1178] [in_w=1361] [in_h=884]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <MetalFX/MetalFX.h>
#include <stdlib.h>
#include "gpufreq.h"

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
vertex VOut vs_main(uint vid [[vertex_id]]) {
    VOut o; o.pos = float4(float2((vid << 1) & 2, vid & 2) * 2.0 - 1.0, 0.5, 1.0); return o;
}
struct In { float2 jitter; float2 size; };
struct FOut { float4 color [[color(0)]]; float2 motion [[color(1)]]; float depth [[depth(any)]]; };
// A lit-frame stand-in: smooth shading, hard edges and fine detail, sampled at the jittered pixel centre.
fragment FOut fs_scene(VOut in [[stage_in]], constant In &c [[buffer(0)]]) {
    float2 u = (in.pos.xy + c.jitter) / c.size;
    float edge = step(0.5, fract(u.x * 13.0 + u.y * 5.0)), fine = 0.5 + 0.5 * sin(u.x * 1900.0) * sin(u.y * 1300.0);
    FOut o;
    o.color = float4(0.2 + 0.6 * u.x * edge, 0.1 + 0.7 * u.y, 0.3 + 0.3 * fine, 1.0);
    o.motion = float2(0.0);
    o.depth = 0.2 + 0.5 * edge * u.y;
    return o;
}
fragment float4 fs_read(VOut in [[stage_in]], texture2d<float> t [[texture(0)]]) {
    int2 p = int2(in.pos.xy), m = int2(t.get_width(), t.get_height()) - 1;
    float4 s = t.read(uint2(p)) * 2.0;
    s -= 0.25 * (t.read(uint2(clamp(p + int2(1, 0), 0, m))) + t.read(uint2(clamp(p - int2(1, 0), 0, m)))
               + t.read(uint2(clamp(p + int2(0, 1), 0, m))) + t.read(uint2(clamp(p - int2(0, 1), 0, m))));
    return s;
}
kernel void k_write(texture2d<float, access::write> t [[texture(0)]], uint2 g [[thread_position_in_grid]]) {
    float2 u = float2(g) / float2(t.get_width(), t.get_height());
    t.write(float4(u.x, u.y, 0.5 + 0.5 * sin(u.x * 6.0 + u.y * 3.0), 1.0), g);
}
)MSL";

enum { DIRECT, NOPFV, UAVONLY, RTONLY, TWIN, ARMS };
static const char *armName[ARMS] = { "direct", "nopfv", "uavonly", "rtonly", "twin" };
#define PHASES 8
#define RT MTLTextureUsageRenderTarget
#define RD MTLTextureUsageShaderRead
#define WR MTLTextureUsageShaderWrite
#define PFV MTLTextureUsagePixelFormatView
#define VERIFY 12

static id<MTLDevice> dev;
static id<MTL4CommandQueue> q;
static id<MTL4CommandAllocator> al;
static id<MTLResidencySet> rs;

static void die(NSString *what, NSError *e) { NSLog(@"%@: %@", what, e); exit(1); }

static id<MTLTexture> mktex(MTLPixelFormat f, NSUInteger w, NSUInteger h, MTLTextureUsage u) {
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    td.storageMode = MTLStorageModePrivate;
    td.usage = u;
    id<MTLTexture> t = [dev newTextureWithDescriptor:td];
    if (!t) die(@"texture", nil);
    [rs addAllocation:t];
    return t;
}

static id<MTL4ArgumentTable> mktable(void) {
    MTL4ArgumentTableDescriptor *d = [MTL4ArgumentTableDescriptor new];
    d.maxBufferBindCount = 1; d.maxTextureBindCount = 1;
    NSError *e = nil;
    id<MTL4ArgumentTable> t = [dev newArgumentTableWithDescriptor:d error:&e];
    if (!t) die(@"argument table", e);
    return t;
}

// One command buffer, committed alone; returns its GPU time in us.
static double run(void (^body)(id<MTL4CommandBuffer>)) {
    __block double us = 0;
    __block NSError *err = nil;
    @autoreleasepool {
        [al reset];
        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:al];
        body(cb);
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

// M4DX's sync encoder (upscale.rs open_sync / close_sync), with one copy if `from`.
static void sync_enc(id<MTL4CommandBuffer> cb, id<MTLTexture> from, id<MTLTexture> to) {
    const MTLStages st = MTLStageDispatch | MTLStageBlit;
    id<MTL4ComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e barrierAfterQueueStages:MTLStageAll beforeStages:st visibilityOptions:MTL4VisibilityOptionDevice];
    if (from) [e copyFromTexture:from toTexture:to];
    [e barrierAfterStages:st beforeQueueStages:MTLStageAll visibilityOptions:MTL4VisibilityOptionDevice];
    [e endEncoding];
}

static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
static double pct(const double *v, int n, double p) {
    double *t = malloc(n * sizeof *t);
    memcpy(t, v, n * sizeof *t);
    qsort(t, n, sizeof *t, cmpd);
    double x = p * (n - 1);
    int i = (int)x;
    double r = i + 1 < n ? t[i] + (x - i) * (t[i + 1] - t[i]) : t[i];
    free(t);
    return r;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        setvbuf(stdout, NULL, _IOLBF, 0);
        int frames = argc > 1 ? atoi(argv[1]) : 150;
        NSUInteger W = argc > 2 ? atoi(argv[2]) : 1814, H = argc > 3 ? atoi(argv[3]) : 1178;
        NSUInteger w = argc > 4 ? atoi(argv[4]) : 1361, h = argc > 5 ? atoi(argv[5]) : 884;
        if (frames < 1) frames = 1;
        NSError *e = nil;
        dev = MTLCreateSystemDefaultDevice();
        q = [dev newMTL4CommandQueue];
        al = [dev newCommandAllocator];
        id<MTL4Compiler> comp = [dev newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e];
        if (!comp) die(@"compiler", e);
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e];
        if (!lib) die(@"library", e);
        printf("# %s, macOS %s; %lux%lu -> %lux%lu, %d frames per arm, us of GPU time\n", dev.name.UTF8String,
               NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String, (unsigned long)w, (unsigned long)h,
               (unsigned long)W, (unsigned long)H, frames);
        if (![MTLFXTemporalScalerDescriptor supportsMetal4FX:dev]) die(@"no MetalFX for Metal 4", nil);

        static const struct { const char *name; MTLPixelFormat f; NSUInteger bpp; } fm[] = {
            { "RGBA16F", MTLPixelFormatRGBA16Float, 8 },
            { "RGB10A2", MTLPixelFormatRGB10A2Unorm, 4 },
            { "RG11B10F", MTLPixelFormatRG11B10Float, 4 },
        };
        static float jit[PHASES][2] = { { 0, -.167f }, { -.25f, .167f }, { .25f, -.389f }, { -.375f, -.056f },
                                        { .125f, .278f }, { -.125f, -.278f }, { .375f, .056f }, { -.4375f, .389f } };
        id<MTLComputePipelineState> kp = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"k_write"] error:&e];
        if (!kp) die(@"k_write", e);
        gpuf gf;
        int haveFreq = gpuf_open(&gf);
        int bad = 0;
        for (size_t k = 0; k < sizeof fm / sizeof fm[0]; k++) @autoreleasepool {
            const MTLPixelFormat F = fm[k].f;
            rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
            // Inputs: one set per jitter phase, as the game renders them (colour in the output's format).
            static id<MTLTexture> color[PHASES], depth[PHASES], motion[PHASES];
            for (int p = 0; p < PHASES; p++) {
                color[p] = mktex(F, w, h, RT | RD);
                depth[p] = mktex(MTLPixelFormatDepth32Float, w, h, RT | RD);
                motion[p] = mktex(MTLPixelFormatRG16Float, w, h, RT | RD);
            }
            MTLFXTemporalScalerDescriptor *sd = [MTLFXTemporalScalerDescriptor new];
            sd.colorTextureFormat = F; sd.outputTextureFormat = F;
            sd.depthTextureFormat = MTLPixelFormatDepth32Float; sd.motionTextureFormat = MTLPixelFormatRG16Float;
            sd.inputWidth = w; sd.inputHeight = h; sd.outputWidth = W; sd.outputHeight = H;
            sd.requiresSynchronousInitialization = YES;
            static id<MTL4FXTemporalScaler> fx[ARMS];
            static id<MTLTexture> out[ARMS], tmp[ARMS];
            for (int a = 0; a < ARMS; a++) {
                fx[a] = [sd newTemporalScalerWithDevice:dev compiler:comp];
                if (!fx[a]) break;
                static const MTLTextureUsage usage[ARMS] = { RT | RD | WR | PFV, RT | RD | WR, RD | WR | PFV, RT | RD, RT | RD };
                out[a] = mktex(F, W, H, usage[a]);
                tmp[a] = a == TWIN ? mktex(F, W, H, RT | RD | WR | PFV) : a == UAVONLY || a == RTONLY ? mktex(F, W, H, RT | RD | WR) : nil;
            }
            if (!fx[ARMS - 1]) { printf("%-8s MetalFX refuses the format\n", fm[k].name); continue; }
            printf("%-8s scaler usage (1 read, 2 write, 4 target): colour %lu depth %lu motion %lu output %lu; heap size", fm[k].name,
                   (unsigned long)fx[0].colorTextureUsage, (unsigned long)fx[0].depthTextureUsage,
                   (unsigned long)fx[0].motionTextureUsage, (unsigned long)fx[0].outputTextureUsage);
            for (int a = 0; a < TWIN; a++) printf(" %s %lu", armName[a], (unsigned long)out[a].allocatedSize);
            printf("\n");
            id<MTLTexture> dst = mktex(MTLPixelFormatRGBA8Unorm, W, H, RT | RD);
            const size_t len = W * H * fm[k].bpp;
            static id<MTLBuffer> rb[ARMS];
            id<MTLBuffer> jb = [dev newBufferWithLength:PHASES * 256 options:MTLResourceStorageModeShared];
            [rs addAllocation:jb];
            for (int a = 0; a < ARMS; a++) { rb[a] = [dev newBufferWithLength:len options:MTLResourceStorageModeShared]; [rs addAllocation:rb[a]]; }
            [rs commit];
            [q addResidencySet:rs];

            MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
            pd.vertexFunction = [lib newFunctionWithName:@"vs_main"];
            pd.fragmentFunction = [lib newFunctionWithName:@"fs_scene"];
            pd.colorAttachments[0].pixelFormat = F;
            pd.colorAttachments[1].pixelFormat = MTLPixelFormatRG16Float;
            pd.depthAttachmentPixelFormat = MTLPixelFormatDepth32Float;
            id<MTLRenderPipelineState> scene = [dev newRenderPipelineStateWithDescriptor:pd error:&e];
            if (!scene) die(@"scene", e);
            pd = [MTLRenderPipelineDescriptor new];
            pd.vertexFunction = [lib newFunctionWithName:@"vs_main"];
            pd.fragmentFunction = [lib newFunctionWithName:@"fs_read"];
            pd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
            id<MTLRenderPipelineState> reader = [dev newRenderPipelineStateWithDescriptor:pd error:&e];
            if (!reader) die(@"read", e);
            MTLDepthStencilDescriptor *dd = [MTLDepthStencilDescriptor new];
            dd.depthCompareFunction = MTLCompareFunctionAlways; dd.depthWriteEnabled = YES;
            id<MTLDepthStencilState> ds = [dev newDepthStencilStateWithDescriptor:dd];
            for (int p = 0; p < PHASES; p++) {
                float *c = (float *)((char *)jb.contents + p * 256);
                c[0] = jit[p][0]; c[1] = jit[p][1]; c[2] = w; c[3] = h;
                id<MTL4ArgumentTable> at = mktable();
                [at setAddress:jb.gpuAddress + p * 256 atIndex:0];
                run(^(id<MTL4CommandBuffer> cb) {
                    MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                    rp.colorAttachments[0].texture = color[p]; rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                    rp.colorAttachments[1].texture = motion[p]; rp.colorAttachments[1].storeAction = MTLStoreActionStore;
                    rp.depthAttachment.texture = depth[p]; rp.depthAttachment.storeAction = MTLStoreActionStore;
                    id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                    [enc setRenderPipelineState:scene];
                    [enc setDepthStencilState:ds];
                    [enc setArgumentTable:at atStages:MTLRenderStageFragment];
                    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                    [enc endEncoding];
                });
            }
            static id<MTL4ArgumentTable> rt[ARMS];
            for (int a = 0; a < ARMS; a++) { rt[a] = mktable(); [rt[a] setTexture:out[a].gpuResourceID atIndex:0]; }

            double (^upscale)(int, int) = ^double(int a, int f) {
                int p = f % PHASES;
                id<MTL4FXTemporalScaler> s = fx[a];
                s.colorTexture = color[p]; s.depthTexture = depth[p]; s.motionTexture = motion[p];
                s.outputTexture = tmp[a] ? tmp[a] : out[a];
                s.jitterOffsetX = -jit[p][0]; s.jitterOffsetY = -jit[p][1];
                s.motionVectorScaleX = 1; s.motionVectorScaleY = 1;
                s.preExposure = 1; s.depthReversed = NO; s.reset = f == 0;
                return run(^(id<MTL4CommandBuffer> cb) {
                    if (a == TWIN) sync_enc(cb, out[a], tmp[a]);   // entering UNORDERED_ACCESS (rtc_barrier)
                    sync_enc(cb, nil, nil);
                    [s encodeToCommandBuffer:cb];
                    sync_enc(cb, tmp[a], out[a]);
                    if (a == TWIN) sync_enc(cb, tmp[a], out[a]);   // leaving it
                });
            };
            double (^readback)(int) = ^double(int a) {
                return run(^(id<MTL4CommandBuffer> cb) {
                    MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                    rp.colorAttachments[0].texture = dst;
                    rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                    rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                    id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                    [enc barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageFragment visibilityOptions:MTL4VisibilityOptionDevice];
                    [enc setRenderPipelineState:reader];
                    [enc setArgumentTable:rt[a] atStages:MTLRenderStageFragment];
                    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                    [enc endEncoding];
                });
            };
            // The same pixels? Every arm's output after each of the first VERIFY frames.
            int diff[ARMS] = { 0 }, blank = 0;
            for (int f = 0; f < VERIFY; f++) {
                for (int a = 0; a < ARMS; a++) {
                    upscale(a, f);
                    run(^(id<MTL4CommandBuffer> cb) {
                        id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                        [enc barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
                        [enc copyFromTexture:out[a] sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                                    toBuffer:rb[a] destinationOffset:0 destinationBytesPerRow:W * fm[k].bpp destinationBytesPerImage:len];
                        [enc endEncoding];
                    });
                    if (a && memcmp(rb[DIRECT].contents, rb[a].contents, len)) diff[a]++;
                }
                const uint32_t *px = rb[DIRECT].contents;
                size_t distinct = 0;
                for (size_t i = 1; i < len / 4; i++) distinct += px[i] != px[i - 1];
                if (distinct < len / 64) blank++;
            }
            printf("%-8s pixels: frames of %d that differ from direct: nopfv %d, uavonly %d, rtonly %d, twin %d%s\n",
                   fm[k].name, VERIFY, diff[NOPFV], diff[UAVONLY], diff[RTONLY], diff[TWIN], blank ? "; OUTPUT LOOKS BLANK" : "");
            bad += diff[NOPFV] + diff[UAVONLY] + diff[RTONLY] + diff[TWIN] + blank;

            double *t[ARMS][3];   // fx, read, sum
            for (int a = 0; a < ARMS; a++) for (int j = 0; j < 3; j++) t[a][j] = malloc(frames * sizeof(double));
            CFDictionaryRef s0 = haveFreq ? gpuf_sample(&gf) : NULL;
            for (int f = -10; f < frames; f++)   // 10 frames of warm-up
                for (int i = 0; i < ARMS; i++) {
                    int a = (i + f + 10) % ARMS;
                    double x = upscale(a, VERIFY + 10 + f), y = readback(a);
                    if (f >= 0) { t[a][0][f] = x; t[a][1][f] = y; t[a][2][f] = x + y; }
                }
            CFDictionaryRef s1 = haveFreq ? gpuf_sample(&gf) : NULL;
            static const char *what[] = { "fx", "read", "fx+read" };
            double *d = malloc(frames * sizeof *d);
            for (int a = 0; a < ARMS; a++) {
                printf("%-8s %-8s", fm[k].name, armName[a]);
                for (int j = 0; j < 3; j++) {
                    for (int f = 0; f < frames; f++) d[f] = t[a][j][f] - t[DIRECT][j][f];
                    printf(" | %s %7.1f [%.1f %.1f] %+7.1f", what[j], pct(t[a][j], frames, .5), pct(t[a][j], frames, .25),
                           pct(t[a][j], frames, .75), pct(d, frames, .5));
                }
                printf("\n");
            }
            for (int f = -10; f < frames; f++)
                for (int i = 0; i < 2; i++) {
                    int a = (i + f + 10) % 2 ? UAVONLY : DIRECT;
                    double x = run(^(id<MTL4CommandBuffer> cb) {
                        id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                        [enc barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageDispatch visibilityOptions:MTL4VisibilityOptionDevice];
                        [enc setComputePipelineState:kp];
                        [enc setArgumentTable:rt[a]];
                        [enc dispatchThreads:MTLSizeMake(W, H, 1) threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                        [enc endEncoding];
                    });
                    double y = readback(a);
                    if (f >= 0) { t[a][0][f] = x; t[a][1][f] = y; }
                }
            for (int j = 0; j < 2; j++) {
                for (int f = 0; f < frames; f++) d[f] = t[UAVONLY][j][f] - t[DIRECT][j][f];
                printf("%-8s %-8s direct %.1f [%.1f %.1f], uavonly %.1f [%.1f %.1f], paired %+.1f\n", fm[k].name, j ? "  read" : "cs write",
                       pct(t[DIRECT][j], frames, .5), pct(t[DIRECT][j], frames, .25), pct(t[DIRECT][j], frames, .75),
                       pct(t[UAVONLY][j], frames, .5), pct(t[UAVONLY][j], frames, .25), pct(t[UAVONLY][j], frames, .75), pct(d, frames, .5));
            }
            free(d);
            for (int a = 0; a < ARMS; a++) for (int j = 0; j < 3; j++) free(t[a][j]);
            if (s0 && s1) {
                gpuf_delta gd;
                char buf[512];
                gpuf_diff(s0, s1, &gd);
                gpuf_fmt(&gf, &gd, buf, sizeof buf);
                printf("%-8s GPU MHz: %s\n", fm[k].name, buf);
            }
            if (s0) CFRelease(s0);
            if (s1) CFRelease(s1);
            [q removeResidencySet:rs];
        }
        printf("%s\n", bad ? "FAIL: outputs differ" : "PASS: outputs identical");
        return bad != 0;
    }
}
