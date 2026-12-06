// SPDX-License-Identifier: LGPL-3.0-or-later
// texcompbench: do MTLTextureUsagePixelFormatView and MTLTextureUsageShaderWrite cost lossless framebuffer
// compression (and so bandwidth) on this Apple GPU? M4DX sets PixelFormatView on every texture and ShaderWrite on every
// UNORDERED_ACCESS texture (src/unix/src/device.rs TexShape::descriptor). Apple's "Optimizing texture data" says Metal
// applies lossless compression (Apple5+) only when usage includes neither shaderWrite nor pixelFormatView.
//
// Per case (format x contents x usage), each rep runs two passes, each its own commit, timed with
// MTL4CommitFeedback GPUStartTime/GPUEndTime:
//   write  a fullscreen draw that fills the WxH target (colour), or a grid mesh that writes depth (Depth32Float);
//   read   a fullscreen draw into a (W/4)x(H/4) RGBA8 target where each pixel reads a 4x4 block of the target, so
//          every texel is read once and the pass is dominated by reading the target.
// Contents: gradient (smooth, compressible, like a lit frame), noise (incompressible: the control; usage should not
// matter there), flat (one value). Usages: RT|Read, +PixelFormatView, +ShaderWrite, +both; and for RGBA8 "srgbview":
// RT|Read without PixelFormatView, written and read through an RGBA8Unorm_sRGB view (allowed without the flag).
// Cases are interleaved per rep; median and min in us over REPS reps; the GPU clock over the whole run (gpufreq.h).
// Also prints heapTextureSizeAndAlign per usage (compressed textures carry metadata, so a size change is a hint).
//
// `texcompbench probe` instead tries, on textures WITHOUT PixelFormatView, the view reinterpretations M4DX makes
// (sRGB<->linear, uint alias, stencil/depth views) and prints which return nil. Run it with
// MTL_DEBUG_LAYER=1 MTL_DEBUG_LAYER_ERROR_MODE=nslog to see the validation layer's verdict without an abort, then
// checks texture-to-texture copies between formats without the flag.
// `texcompbench rw [trials]`: shader writes into compressed RT|Read|ShaderWrite textures vs a PixelFormatView twin.
// `texcompbench fb [trials]`: a render pass sampling its own attachment, compressed vs PixelFormatView.
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation -framework IOKit -framework CoreFoundation \
//          -lIOReport bench/texcompbench.m -o bench/texcompbench
// Run:   bench/texcompbench [reps=40] [width=3840] [height=2160]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include "gpufreq.h"

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; float2 uv; };
vertex VOut vs_main(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); o.uv = float2(p.x, 1.0 - p.y); return o;
}
static float hash(float2 p) { return fract(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453); }
// Contents: 0 gradient, 1 noise, 2 flat.
fragment float4 fs_fill(VOut in [[stage_in]], constant uint &kind [[buffer(0)]]) {
    if (kind == 1) { float2 q = in.pos.xy; return float4(hash(q), hash(q + 17.0), hash(q + 31.0), hash(q + 5.0)); }
    if (kind == 2) return float4(0.25, 0.5, 0.75, 1.0);
    float2 u = in.uv;
    return float4(u.x, u.y, 0.5 + 0.5 * sin(u.x * 6.0 + u.y * 3.0), 1.0);
}
// Depth: a GxG grid of quads covering the screen; depth smooth (kind 0), random per vertex (1), flat (2).
vertex float4 vs_grid(uint vid [[vertex_id]], constant uint &kind [[buffer(0)]]) {
    const uint G = kind == 1 ? 256 : 64;
    uint quad = vid / 6, c = vid % 6;
    uint2 q = uint2(quad % G, quad / G);
    uint2 corner = uint2(c == 1 || c == 2 || c == 4 ? 1 : 0, c == 2 || c == 4 || c == 5 ? 1 : 0);
    float2 p = float2(q + corner) / float(G);
    float z = kind == 2 ? 0.5 : kind == 1 ? 0.1 + 0.8 * hash(p * 97.0) : 0.3 + 0.2 * sin(p.x * 5.0) * cos(p.y * 4.0);
    return float4(p * 2.0 - 1.0, z, 1.0);
}
// Read: each output pixel reads a 4x4 block of the target.
fragment float4 fs_read(VOut in [[stage_in]], texture2d<float> t [[texture(0)]]) {
    uint2 b = uint2(in.pos.xy) * 4; float4 s = 0;
    for (uint y = 0; y < 4; y++) for (uint x = 0; x < 4; x++) s += t.read(b + uint2(x, y));
    return s * (1.0 / 16.0);
}
// Shader writes (UAV-style) into a texture rendered before (mode rw): 0 every texel, 1 a checkerboard (partial
// blocks), 2 read-modify-write of every texel, 3 scattered writes (a hash of the thread index).
kernel void k_write(texture2d<float, access::read_write> t [[texture(0)]], constant uint &mode [[buffer(0)]],
                    uint2 g [[thread_position_in_grid]]) {
    uint W = t.get_width(), H = t.get_height();
    if (g.x >= W || g.y >= H) return;
    if (mode == 2) { t.write(t.read(g) * 0.5 + 0.25, g); return; }
    if (mode == 3) {
        uint p = ((g.y * W + g.x) * 2654435761u) % (W * H);
        uint2 q = uint2(p % W, p / W);
        t.write(float4(float(q.x) / W, float(q.y) / H, 0.25, 1.0), q);
        return;
    }
    if (mode == 1 && ((g.x + g.y) & 1)) return;
    t.write(float4(float(g.x) / W, 1.0 - float(g.y) / H, 0.75, 1.0), g);
}
// Feedback (mode fb): the pass samples the texture it renders into (invalid in D3D12 and Metal, but an app's
// temporal pass may do it): same texel (offset 0) or one in another tile (offset 37,23).
fragment float4 fs_fb(VOut in [[stage_in]], texture2d<float> t [[texture(0)]], constant uint &off [[buffer(0)]]) {
    uint2 p = uint2(in.pos.xy);
    if (off == 2) {   // bilinear between this texel and its right/lower neighbours
        constexpr sampler ls(filter::linear, address::clamp_to_edge);
        return t.sample(ls, (in.pos.xy + 0.5) / float2(t.get_width(), t.get_height())) * 0.5 + 0.25;
    }
    uint2 q = off ? uint2((p.x + 37) % t.get_width(), (p.y + 23) % t.get_height()) : p;
    return t.read(q) * 0.5 + 0.25;
}
fragment float4 fs_readd(VOut in [[stage_in]], depth2d<float> t [[texture(0)]]) {
    uint2 b = uint2(in.pos.xy) * 4; float s = 0;
    for (uint y = 0; y < 4; y++) for (uint x = 0; x < 4; x++) s += t.read(b + uint2(x, y));
    return float4(s * (1.0 / 16.0));
}
)MSL";

static id<MTLDevice> dev;
static id<MTL4CommandQueue> q;
static id<MTL4CommandAllocator> al;

static void die(NSString *what, NSError *e) { NSLog(@"%@: %@", what, e); exit(1); }

static id<MTLRenderPipelineState> mkpipe(id<MTLLibrary> lib, NSString *vs, NSString *fs, MTLPixelFormat color, MTLPixelFormat depth) {
    NSError *e = nil;
    MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
    pd.vertexFunction = [lib newFunctionWithName:vs];
    if (fs) pd.fragmentFunction = [lib newFunctionWithName:fs];
    pd.colorAttachments[0].pixelFormat = color;
    pd.depthAttachmentPixelFormat = depth;
    id<MTLRenderPipelineState> p = [dev newRenderPipelineStateWithDescriptor:pd error:&e];
    if (!p) die(vs, e);
    return p;
}

// One render pass with one draw, committed alone; returns its GPU time in us.
static double run(id<MTLTexture> color, id<MTLTexture> depth, id<MTLRenderPipelineState> ps, id<MTLDepthStencilState> ds,
                  id<MTL4ArgumentTable> at, NSUInteger verts) {
    __block double us = 0;
    __block NSError *err = nil;
    @autoreleasepool {
        [al reset];
        id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
        [cb beginCommandBufferWithAllocator:al];
        MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
        if (color) {
            rp.colorAttachments[0].texture = color;
            rp.colorAttachments[0].loadAction = MTLLoadActionDontCare;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
        }
        if (depth) {
            rp.depthAttachment.texture = depth;
            rp.depthAttachment.loadAction = MTLLoadActionClear;
            rp.depthAttachment.clearDepth = 1.0;
            rp.depthAttachment.storeAction = MTLStoreActionStore;
        }
        id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
        [enc setRenderPipelineState:ps];
        if (ds) [enc setDepthStencilState:ds];
        [enc setArgumentTable:at atStages:MTLRenderStageVertex | MTLRenderStageFragment];
        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:verts];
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

static id<MTLTexture> mktex(MTLPixelFormat f, NSUInteger w, NSUInteger h, MTLTextureUsage u) {
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    td.storageMode = MTLStorageModePrivate;
    td.usage = u;
    return [dev newTextureWithDescriptor:td];
}

static void probe(void) {
    struct { const char *what; MTLPixelFormat base, view; MTLTextureUsage extra; } c[] = {
        { "RGBA8Unorm -> RGBA8Unorm_sRGB", MTLPixelFormatRGBA8Unorm, MTLPixelFormatRGBA8Unorm_sRGB, 0 },
        { "RGBA8Unorm_sRGB -> RGBA8Unorm", MTLPixelFormatRGBA8Unorm_sRGB, MTLPixelFormatRGBA8Unorm, 0 },
        { "BGRA8Unorm -> BGRA8Unorm_sRGB", MTLPixelFormatBGRA8Unorm, MTLPixelFormatBGRA8Unorm_sRGB, 0 },
        { "RGBA8Unorm -> BGRA8Unorm_sRGB (doc example)", MTLPixelFormatRGBA8Unorm, MTLPixelFormatBGRA8Unorm_sRGB, 0 },
        { "BC1_RGBA -> BC1_RGBA_sRGB", MTLPixelFormatBC1_RGBA, MTLPixelFormatBC1_RGBA_sRGB, 0 },
        { "BC7_RGBAUnorm -> BC7_RGBAUnorm_sRGB", MTLPixelFormatBC7_RGBAUnorm, MTLPixelFormatBC7_RGBAUnorm_sRGB, 0 },
        { "RGBA8Unorm -> RGBA8Uint", MTLPixelFormatRGBA8Unorm, MTLPixelFormatRGBA8Uint, 0 },
        { "RGBA8Unorm -> R32Uint (uint UAV clear alias)", MTLPixelFormatRGBA8Unorm, MTLPixelFormatR32Uint, MTLTextureUsageShaderWrite },
        { "R32Float -> R32Uint", MTLPixelFormatR32Float, MTLPixelFormatR32Uint, 0 },
        { "RGBA16Float -> RGBA16Uint", MTLPixelFormatRGBA16Float, MTLPixelFormatRGBA16Uint, 0 },
        { "Depth32Float_Stencil8 -> X32_Stencil8", MTLPixelFormatDepth32Float_Stencil8, MTLPixelFormatX32_Stencil8, MTLTextureUsageRenderTarget },
    };
    printf("view without PixelFormatView usage: result (run with MTL_DEBUG_LAYER=1 MTL_DEBUG_LAYER_ERROR_MODE=nslog)\n");
    for (size_t i = 0; i < sizeof c / sizeof c[0]; i++) {
        @autoreleasepool {
            id<MTLTexture> t = mktex(c[i].base, 256, 256, MTLTextureUsageShaderRead | c[i].extra);
            if (!t) { printf("  %-46s base texture not created\n", c[i].what); continue; }
            fprintf(stderr, "--- %s\n", c[i].what);
            fflush(stderr);
            id<MTLTexture> v = [t newTextureViewWithPixelFormat:c[i].view];
            printf("  %-46s %s\n", c[i].what, v ? "view created" : "nil");
            fflush(stdout);
        }
    }
}

// Texture-to-texture blit between two different formats of one size class (D3D12 CopyResource between typed
// resources of one typeless family), neither with PixelFormatView, the source compressed (rendered gradient):
// does the validation layer accept it, and do the bytes arrive intact? Compared through buffer readbacks.
static void probe_copy(id<MTLLibrary> lib) {
    struct { const char *what; MTLPixelFormat src, dst; } c[] = {
        { "RGBA8Unorm -> RGBA8Uint", MTLPixelFormatRGBA8Unorm, MTLPixelFormatRGBA8Uint },
        { "RGBA16Float -> RGBA16Uint", MTLPixelFormatRGBA16Float, MTLPixelFormatRGBA16Uint },
        { "RGBA8Unorm -> RGBA8Unorm_sRGB", MTLPixelFormatRGBA8Unorm, MTLPixelFormatRGBA8Unorm_sRGB },
    };
    const NSUInteger W = 512, H = 512;
    printf("texture copy between formats, no PixelFormatView on either side (source rendered, compressible):\n");
    for (size_t i = 0; i < sizeof c / sizeof c[0]; i++) {
        @autoreleasepool {
            id<MTLTexture> s = mktex(c[i].src, W, H, MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead);
            id<MTLTexture> d = mktex(c[i].dst, W, H, MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead);
            NSUInteger bpp = c[i].src == MTLPixelFormatRGBA16Float ? 8 : 4;
            id<MTLBuffer> bs = [dev newBufferWithLength:W * H * bpp options:MTLResourceStorageModeShared];
            id<MTLBuffer> bd = [dev newBufferWithLength:W * H * bpp options:MTLResourceStorageModeShared];
            id<MTLBuffer> kb = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
            *(uint32_t *)kb.contents = 0;
            MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
            NSError *e = nil;
            id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
            [rs addAllocation:s]; [rs addAllocation:d]; [rs addAllocation:bs]; [rs addAllocation:bd]; [rs addAllocation:kb];
            [rs commit]; [q addResidencySet:rs];
            MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
            atd.maxBufferBindCount = 1;
            id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
            [at setAddress:kb.gpuAddress atIndex:0];
            run(s, nil, mkpipe(lib, @"vs_main", @"fs_fill", c[i].src, MTLPixelFormatInvalid), nil, at, 3);
            fprintf(stderr, "--- copy %s\n", c[i].what);
            [al reset];
            id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
            [cb beginCommandBufferWithAllocator:al];
            id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
            [enc copyFromTexture:s toTexture:d];
            [enc barrierAfterEncoderStages:MTLStageBlit beforeEncoderStages:MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
            [enc copyFromTexture:s sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                        toBuffer:bs destinationOffset:0 destinationBytesPerRow:W * bpp destinationBytesPerImage:W * H * bpp];
            [enc copyFromTexture:d sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                        toBuffer:bd destinationOffset:0 destinationBytesPerRow:W * bpp destinationBytesPerImage:W * H * bpp];
            [enc endEncoding];
            [cb endCommandBuffer];
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { dispatch_semaphore_signal(sem); }];
            id<MTL4CommandBuffer> arr[1] = { cb };
            [q commit:arr count:1 options:o];
            dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
            [q removeResidencySet:rs];
            printf("  %-32s bytes %s\n", c[i].what, memcmp(bs.contents, bd.contents, W * H * bpp) ? "DIFFER" : "identical");
            fflush(stdout);
        }
    }
}

// Mode rw: shader writes into rendered (so compressed) RT|Read|ShaderWrite textures, compared byte for byte with the
// same work on a PixelFormatView (uncompressed) twin; TRIALS times each, as corruption may be intermittent.
static int probe_rw(id<MTLLibrary> lib, int trials) {
    NSError *e = nil;
    id<MTLComputePipelineState> kp = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"k_write"] error:&e];
    if (!kp) die(@"k_write", e);
    struct { const char *name; MTLPixelFormat f; NSUInteger bpp; } fm[] = {
        { "RGBA16F", MTLPixelFormatRGBA16Float, 8 }, { "RGBA8", MTLPixelFormatRGBA8Unorm, 4 },
        { "RG11B10F", MTLPixelFormatRG11B10Float, 4 }, { "R16F", MTLPixelFormatR16Float, 2 },
    };
    const char *modeName[] = { "write all", "checkerboard", "read-modify-write", "scattered" };
    MTLSize tgs[] = { MTLSizeMake(8, 8, 1), MTLSizeMake(32, 1, 1), MTLSizeMake(1, 32, 1) };
    const NSUInteger W = 1728, H = 1117;
    int bad_total = 0;
    printf("shader writes into compressed textures (%lux%lu), %d trials per case: trials whose bytes differ from the "
           "uncompressed (PixelFormatView) twin\n", (unsigned long)W, (unsigned long)H, trials);
    for (size_t f = 0; f < sizeof fm / sizeof fm[0]; f++)
        for (uint32_t mode = 0; mode < 4; mode++)
            for (size_t g = 0; g < 3; g++) @autoreleasepool {
                MTLTextureUsage u = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
                id<MTLTexture> tc = mktex(fm[f].f, W, H, u), tr = mktex(fm[f].f, W, H, u | MTLTextureUsagePixelFormatView);
                size_t len = W * H * fm[f].bpp;
                id<MTLBuffer> bc = [dev newBufferWithLength:len options:MTLResourceStorageModeShared];
                id<MTLBuffer> br = [dev newBufferWithLength:len options:MTLResourceStorageModeShared];
                id<MTLBuffer> mb = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
                *(uint32_t *)mb.contents = mode;
                id<MTLBuffer> kb = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
                *(uint32_t *)kb.contents = 0;
                MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
                id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
                for (id<MTLAllocation> a in @[ tc, tr, bc, br, mb, kb ]) [rs addAllocation:a];
                [rs commit]; [q addResidencySet:rs];
                MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
                atd.maxBufferBindCount = 1; atd.maxTextureBindCount = 1;
                id<MTL4ArgumentTable> atF = [dev newArgumentTableWithDescriptor:atd error:&e];
                [atF setAddress:kb.gpuAddress atIndex:0];
                id<MTL4ArgumentTable> atC = [dev newArgumentTableWithDescriptor:atd error:&e];
                [atC setAddress:mb.gpuAddress atIndex:0]; [atC setTexture:tc.gpuResourceID atIndex:0];
                id<MTL4ArgumentTable> atR = [dev newArgumentTableWithDescriptor:atd error:&e];
                [atR setAddress:mb.gpuAddress atIndex:0]; [atR setTexture:tr.gpuResourceID atIndex:0];
                id<MTLRenderPipelineState> fill = mkpipe(lib, @"vs_main", @"fs_fill", fm[f].f, MTLPixelFormatInvalid);
                int bad = 0;
                for (int t = 0; t < trials; t++) {
                    run(tc, nil, fill, nil, atF, 3);
                    run(tr, nil, fill, nil, atF, 3);
                    [al reset];
                    id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                    [cb beginCommandBufferWithAllocator:al];
                    id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                    [enc setComputePipelineState:kp];
                    [enc setArgumentTable:atC];
                    [enc dispatchThreads:MTLSizeMake(W, H, 1) threadsPerThreadgroup:tgs[g]];
                    [enc setArgumentTable:atR];
                    [enc dispatchThreads:MTLSizeMake(W, H, 1) threadsPerThreadgroup:tgs[g]];
                    [enc barrierAfterEncoderStages:MTLStageDispatch beforeEncoderStages:MTLStageBlit visibilityOptions:MTL4VisibilityOptionDevice];
                    [enc copyFromTexture:tc sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                                toBuffer:bc destinationOffset:0 destinationBytesPerRow:W * fm[f].bpp destinationBytesPerImage:len];
                    [enc copyFromTexture:tr sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                                toBuffer:br destinationOffset:0 destinationBytesPerRow:W * fm[f].bpp destinationBytesPerImage:len];
                    [enc endEncoding];
                    [cb endCommandBuffer];
                    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                    MTL4CommitOptions *o = [MTL4CommitOptions new];
                    [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { dispatch_semaphore_signal(sem); }];
                    id<MTL4CommandBuffer> arr[1] = { cb };
                    [q commit:arr count:1 options:o];
                    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
                    if (memcmp(bc.contents, br.contents, len)) {
                        size_t nd = 0;
                        const uint8_t *a = bc.contents, *b = br.contents;
                        for (size_t i = 0; i < len; i += fm[f].bpp) nd += memcmp(a + i, b + i, fm[f].bpp) != 0;
                        if (!bad) printf("    first bad trial: %zu of %lu texels differ\n", nd, (unsigned long)(W * H));
                        bad++;
                    }
                }
                [q removeResidencySet:rs];
                printf("  %-9s %-18s tg %2lux%-2lu  %d/%d bad\n", fm[f].name, modeName[mode], (unsigned long)tgs[g].width,
                       (unsigned long)tgs[g].height, bad, trials);
                fflush(stdout);
                bad_total += bad;
            }
    return bad_total;
}

// Mode fb: a render pass that reads the texture it writes, compressed (RT|Read) vs PixelFormatView twin; how many
// of TRIALS runs differ from the previous run of the same arm (nondeterminism) and from the other arm.
static void probe_fb(id<MTLLibrary> lib, int trials) {
    NSError *e = nil;
    const NSUInteger W = 320, H = 200, bpp = 8;
    MTLTextureUsage u = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    printf("render pass sampling its own RGBA16F attachment (%lux%lu), %d trials: runs differing from run 0 of the same arm\n",
           (unsigned long)W, (unsigned long)H, trials);
    for (uint32_t off = 0; off < 3; off++) {
        int diff[2] = { 0, 0 };
        NSMutableData *first[2] = { nil, nil };
        for (int arm = 0; arm < 2; arm++) @autoreleasepool {
            id<MTLTexture> t = mktex(MTLPixelFormatRGBA16Float, W, H, arm ? u | MTLTextureUsagePixelFormatView : u);
            id<MTLBuffer> b = [dev newBufferWithLength:W * H * bpp options:MTLResourceStorageModeShared];
            NSMutableData *ref = nil;
            id<MTLBuffer> kb = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
            *(uint32_t *)kb.contents = 0;
            id<MTLBuffer> ob = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
            *(uint32_t *)ob.contents = off;
            MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
            id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
            for (id<MTLAllocation> a in @[ t, b, kb, ob ]) [rs addAllocation:a];
            [rs commit]; [q addResidencySet:rs];
            MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
            atd.maxBufferBindCount = 1; atd.maxTextureBindCount = 1;
            id<MTL4ArgumentTable> atF = [dev newArgumentTableWithDescriptor:atd error:&e];
            [atF setAddress:kb.gpuAddress atIndex:0];
            id<MTL4ArgumentTable> atB = [dev newArgumentTableWithDescriptor:atd error:&e];
            [atB setAddress:ob.gpuAddress atIndex:0]; [atB setTexture:t.gpuResourceID atIndex:0];
            id<MTLRenderPipelineState> fill = mkpipe(lib, @"vs_main", @"fs_fill", MTLPixelFormatRGBA16Float, MTLPixelFormatInvalid);
            id<MTLRenderPipelineState> fb = mkpipe(lib, @"vs_main", @"fs_fb", MTLPixelFormatRGBA16Float, MTLPixelFormatInvalid);
            for (int i = 0; i < trials; i++) {
                run(t, nil, fill, nil, atF, 3);
                for (int k = 0; k < 4; k++) run(t, nil, fb, nil, atB, 3);   // loads (DontCare in run(): full cover)
                [al reset];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al];
                id<MTL4ComputeCommandEncoder> enc = [cb computeCommandEncoder];
                [enc copyFromTexture:t sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
                            toBuffer:b destinationOffset:0 destinationBytesPerRow:W * bpp destinationBytesPerImage:W * H * bpp];
                [enc endEncoding];
                [cb endCommandBuffer];
                dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { dispatch_semaphore_signal(sem); }];
                id<MTL4CommandBuffer> arr[1] = { cb };
                [q commit:arr count:1 options:o];
                dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
                if (!ref) ref = first[arm] = [NSMutableData dataWithBytes:b.contents length:W * H * bpp];
                else if (memcmp(ref.bytes, b.contents, W * H * bpp)) diff[arm]++;
            }
            [q removeResidencySet:rs];
        }
        printf("  %-22s compressed %d/%d differ, PixelFormatView %d/%d differ; first runs of the two arms %s\n",
               off == 2 ? "bilinear (+0.5 texel):" : off ? "read offset (37,23):" : "read same texel:", diff[0], trials - 1, diff[1],
               trials - 1, memcmp(first[0].bytes, first[1].bytes, W * H * bpp) ? "DIFFER" : "identical");
    }
}

int main(int argc, char **argv) {
    @autoreleasepool {
        dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) die(@"library", e);
        q = [dev newMTL4CommandQueue];
        al = [dev newCommandAllocator];
        if (argc > 1 && !strcmp(argv[1], "probe")) { probe(); probe_copy(lib); return 0; }
        if (argc > 1 && !strcmp(argv[1], "fb")) { probe_fb(lib, argc > 2 ? atoi(argv[2]) : 20); return 0; }
        if (argc > 1 && !strcmp(argv[1], "rw")) return probe_rw(lib, argc > 2 ? atoi(argv[2]) : 10) ? 1 : 0;
        int reps = argc > 1 ? atoi(argv[1]) : 40;
        NSUInteger w = argc > 2 ? atoi(argv[2]) : 3840, h = argc > 3 ? atoi(argv[3]) : 2160;
        gpuf gF;
        int haveF = gpuf_open(&gF);

        enum { NF = 4, NK = 3, NU = 5 };
        struct { const char *name; MTLPixelFormat f; } fmts[NF] = {
            { "RGBA8", MTLPixelFormatRGBA8Unorm }, { "RGBA16F", MTLPixelFormatRGBA16Float },
            { "RG11B10F", MTLPixelFormatRG11B10Float }, { "D32F", MTLPixelFormatDepth32Float },
        };
        const char *kindName[NK] = { "gradient", "noise", "flat" };
        const char *usageName[NU] = { "RT|R", "+PFV", "+SW", "+PFV+SW", "srgbview" };
        const MTLTextureUsage base = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
        const MTLTextureUsage usage[NU] = { base, base | MTLTextureUsagePixelFormatView, base | MTLTextureUsageShaderWrite,
                                            base | MTLTextureUsagePixelFormatView | MTLTextureUsageShaderWrite, base };

        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e]; if (!rs) die(@"residency set", e);
        id<MTLTexture> T[NF][NU] = {}, V[NF][NU] = {};   // V: the texture the passes use (a view for srgbview)
        printf("heapTextureSizeAndAlign (bytes) per usage, %lux%lu:\n", (unsigned long)w, (unsigned long)h);
        for (int f = 0; f < NF; f++) {
            printf("  %-9s", fmts[f].name);
            for (int u = 0; u < NU; u++) {
                if (u == 4 && f != 0) continue;
                MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmts[f].f width:w height:h mipmapped:NO];
                td.storageMode = MTLStorageModePrivate; td.usage = usage[u];
                T[f][u] = [dev newTextureWithDescriptor:td];
                MTLSizeAndAlign sa = [dev heapTextureSizeAndAlignWithDescriptor:td];
                if (!T[f][u]) { printf(" %s=unsupported", usageName[u]); continue; }
                printf(" %s=%lu", usageName[u], (unsigned long)sa.size);
                [rs addAllocation:T[f][u]];
                V[f][u] = u == 4 ? [T[f][u] newTextureViewWithPixelFormat:MTLPixelFormatRGBA8Unorm_sRGB] : T[f][u];
                if (!V[f][u]) die(@"sRGB view without PixelFormatView", nil);
            }
            printf("\n");
        }
        id<MTLTexture> out = mktex(MTLPixelFormatRGBA8Unorm, w / 4, h / 4, base);
        [rs addAllocation:out];
        id<MTLBuffer> kindBuf[NK];
        for (int k = 0; k < NK; k++) {
            kindBuf[k] = [dev newBufferWithLength:16 options:MTLResourceStorageModeShared];
            *(uint32_t *)kindBuf[k].contents = k;
            [rs addAllocation:kindBuf[k]];
        }
        [rs commit]; [q addResidencySet:rs];

        id<MTLRenderPipelineState> fill[NF], fillSrgb, readp = mkpipe(lib, @"vs_main", @"fs_read", MTLPixelFormatRGBA8Unorm, MTLPixelFormatInvalid);
        id<MTLRenderPipelineState> readd = mkpipe(lib, @"vs_main", @"fs_readd", MTLPixelFormatRGBA8Unorm, MTLPixelFormatInvalid);
        for (int f = 0; f < 3; f++) fill[f] = mkpipe(lib, @"vs_main", @"fs_fill", fmts[f].f, MTLPixelFormatInvalid);
        fill[3] = mkpipe(lib, @"vs_grid", nil, MTLPixelFormatInvalid, MTLPixelFormatDepth32Float);
        fillSrgb = mkpipe(lib, @"vs_main", @"fs_fill", MTLPixelFormatRGBA8Unorm_sRGB, MTLPixelFormatInvalid);
        MTLDepthStencilDescriptor *dsd = [MTLDepthStencilDescriptor new];
        dsd.depthCompareFunction = MTLCompareFunctionLessEqual; dsd.depthWriteEnabled = YES;
        id<MTLDepthStencilState> ds = [dev newDepthStencilStateWithDescriptor:dsd];

        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
        atd.maxBufferBindCount = 1; atd.maxTextureBindCount = 1;
        id<MTL4ArgumentTable> atFill[NK], atRead[NF][NU];
        for (int k = 0; k < NK; k++) {
            atFill[k] = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atFill[k]) die(@"arg table", e);
            [atFill[k] setAddress:kindBuf[k].gpuAddress atIndex:0];
        }
        for (int f = 0; f < NF; f++)
            for (int u = 0; u < NU; u++) {
                if (!V[f][u]) continue;
                atRead[f][u] = [dev newArgumentTableWithDescriptor:atd error:&e]; if (!atRead[f][u]) die(@"arg table", e);
                [atRead[f][u] setTexture:V[f][u].gpuResourceID atIndex:0];
            }

        double *wT = calloc((size_t)NF * NK * NU * reps, sizeof(double));
        double *rT = calloc((size_t)NF * NK * NU * reps, sizeof(double));
        // Warm up the GPU clocks.
        for (int i = 0; i < 100; i++) run(V[1][0], nil, fill[1], nil, atFill[0], 3);
        CFDictionaryRef s0 = haveF ? gpuf_sample(&gF) : NULL;
        for (int r = 0; r < reps; r++)
            for (int f = 0; f < NF; f++)
                for (int k = 0; k < NK; k++)
                    for (int uu = 0; uu < NU; uu++) {
                        int u = (uu + r) % NU;   // rotate the usage order per rep
                        if (!V[f][u]) continue;
                        size_t i = (((size_t)f * NK + k) * NU + u) * reps + r;
                        if (f == 3) {
                            NSUInteger G = k == 1 ? 256 : 64;
                            wT[i] = run(nil, V[f][u], fill[f], ds, atFill[k], G * G * 6);
                            rT[i] = run(out, nil, readd, nil, atRead[f][u], 3);
                        } else {
                            wT[i] = run(V[f][u], nil, u == 4 ? fillSrgb : fill[f], nil, atFill[k], 3);
                            rT[i] = run(out, nil, readp, nil, atRead[f][u], 3);
                        }
                    }
        char clk[256] = "n/a";
        if (s0) {
            CFDictionaryRef s1 = gpuf_sample(&gF);
            gpuf_delta d; gpuf_diff(s0, s1, &d);
            double act, mhz, top; gpuf_stats(&gF, &d, &act, &mhz, &top);
            snprintf(clk, sizeof clk, "%.0f MHz (active %.0f%%, at max %.0f%%)", mhz, act * 100, top * 100);
            CFRelease(s0); CFRelease(s1);
        }
        printf("%s, %lux%lu, %d reps, GPU clock over the run %s; GPU us per pass (median / min)\n", dev.name.UTF8String,
               (unsigned long)w, (unsigned long)h, reps, clk);
        printf("%-9s %-9s %-9s %18s %18s %10s %10s\n", "format", "contents", "usage", "write", "read", "write vs", "read vs");
        for (int f = 0; f < NF; f++)
            for (int k = 0; k < NK; k++) {
                double w0 = 0, r0 = 0;
                for (int u = 0; u < NU; u++) {
                    if (!V[f][u]) continue;
                    size_t i = (((size_t)f * NK + k) * NU + u) * reps;
                    double wm = median(wT + i, reps), wn = minv(wT + i, reps);
                    double rm = median(rT + i, reps), rn = minv(rT + i, reps);
                    if (u == 0) { w0 = wm; r0 = rm; }
                    printf("%-9s %-9s %-9s %9.1f / %6.1f %9.1f / %6.1f %+9.1f%% %+9.1f%%\n", fmts[f].name, kindName[k],
                           usageName[u], wm, wn, rm, rn, (wm / w0 - 1) * 100, (rm / r0 - 1) * 100);
                }
            }
    }
    return 0;
}
