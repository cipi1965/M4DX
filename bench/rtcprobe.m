// SPDX-License-Identifier: LGPL-3.0-or-later
// rtcprobe: what M4DX_RT_COMPRESS (src/unix/src/rtc.rs) relies on, on this Apple GPU.
//
// 1. Compression per usage. heapTextureSizeAndAlign of the RT+UAV shapes HZD creates (and a 4K RGBA16F) for
//    RT|Read (what rtc creates for a "compressed" texture), +ShaderWrite (its twin and today's RT+UAV textures,
//    without PixelFormatView), +PixelFormatView, +both (today's usage). Compressed textures carry metadata, so a
//    smaller size than RT|Read means "no compression" for that usage (MTLTexture.compressionType isn't reliable).
//    The "M4DX probe" line repeats the check rtc::active() makes (RGBA16F 1024x1024).
// 2. The twin round trip, bit for bit. A gradient is rendered into a compressed RT|Read texture A and into an
//    uncompressed reference R (RT|Read|ShaderWrite|PFV). A goes through what a mispredicted UAV use does: blit
//    A -> twin T (subresource or whole), a compute kernel modifies T, blit T -> A; R gets the same kernel directly.
//    Then a second render pass blends into both. A and R are read back and compared byte for byte (per format,
//    whole texture and one mip/slice of a 3-mip 2-slice array).
// 3. Cost of the copies: GPU time of one A -> T -> A round trip at 1280x800 and 3840x2160 RGBA16F (median of 20).
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/rtcprobe.m -o bench/rtcprobe
// Run:   bench/rtcprobe
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <string.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
vertex VOut vs_main(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}
fragment float4 fs_grad(VOut in [[stage_in]], constant float &k [[buffer(0)]]) {
    float2 q = in.pos.xy;
    return float4(fract(q.x * 0.003 * k), fract(q.y * 0.002 * k), fract((q.x + q.y) * 0.001), 1.0) * 1.5;
}
kernel void cs_mod(texture2d<float, access::read_write> t [[texture(0)]], uint2 id [[thread_position_in_grid]]) {
    if (id.x >= t.get_width() || id.y >= t.get_height()) return;
    float4 v = t.read(id);
    if (((id.x >> 3) + (id.y >> 3)) & 1) t.write(v.yzxw * 0.75 + 0.125, id);
}
)MSL";

static id<MTLDevice> dev;
static id<MTLCommandQueue> q;
static id<MTLRenderPipelineState> grad[6]; // 3 formats, then the same with blending
static id<MTLComputePipelineState> mod;

static MTLTextureDescriptor *desc(MTLPixelFormat f, NSUInteger w, NSUInteger h, NSUInteger mips, NSUInteger slices, MTLTextureUsage u)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor new];
    d.textureType = slices > 1 ? MTLTextureType2DArray : MTLTextureType2D;
    d.pixelFormat = f; d.width = w; d.height = h; d.mipmapLevelCount = mips; d.arrayLength = slices;
    d.usage = u; d.storageMode = MTLStorageModePrivate;
    return d;
}

static const MTLTextureUsage RT = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
static const MTLTextureUsage SW = MTLTextureUsageShaderWrite, PFV = MTLTextureUsagePixelFormatView;

static void sizes(void)
{
    struct { const char *name; MTLPixelFormat f; NSUInteger w, h; } s[] = {
        { "RGBA16F 1280x800", MTLPixelFormatRGBA16Float, 1280, 800 },
        { "RGBA16F 640x400", MTLPixelFormatRGBA16Float, 640, 400 },
        { "RGBA16F 320x200", MTLPixelFormatRGBA16Float, 320, 200 },
        { "RGBA16F 3840x2160", MTLPixelFormatRGBA16Float, 3840, 2160 },
        { "RGBA8 1280x800", MTLPixelFormatRGBA8Unorm, 1280, 800 },
        { "RGB10A2 1280x800", MTLPixelFormatRGB10A2Unorm, 1280, 800 },
        { "RG16F 640x400", MTLPixelFormatRG16Float, 640, 400 },
        { "RG16Unorm 1280x800", MTLPixelFormatRG16Unorm, 1280, 800 },
        { "R16F 160x100", MTLPixelFormatR16Float, 160, 100 },
        { "R8 1280x800", MTLPixelFormatR8Unorm, 1280, 800 },
    };
    MTLTextureUsage us[4] = { RT, RT | SW, RT | PFV, RT | SW | PFV };
    printf("1. heapTextureSizeAndAlign (bytes/align); '<' marks a usage that is smaller than RT|Read: no compression\n");
    printf("%-20s %18s %18s %18s %18s\n", "", "RT|Read", "+ShaderWrite", "+PFV", "+SW+PFV");
    for (size_t i = 0; i < sizeof(s) / sizeof(s[0]); i++) {
        printf("%-20s", s[i].name);
        MTLSizeAndAlign base = { 0, 0 };
        for (int k = 0; k < 4; k++) {
            MTLSizeAndAlign sa = [dev heapTextureSizeAndAlignWithDescriptor:desc(s[i].f, s[i].w, s[i].h, 1, 1, us[k])];
            if (!k) base = sa;
            char b[40];
            snprintf(b, sizeof b, "%lu/%lu%s", (unsigned long)sa.size, (unsigned long)sa.align, k && sa.size < base.size ? "<" : "");
            printf(" %18s", b);
        }
        printf("\n");
    }
    MTLSizeAndAlign a = [dev heapTextureSizeAndAlignWithDescriptor:desc(MTLPixelFormatRGBA16Float, 1024, 1024, 1, 1, RT)];
    MTLSizeAndAlign b = [dev heapTextureSizeAndAlignWithDescriptor:desc(MTLPixelFormatRGBA16Float, 1024, 1024, 1, 1, RT | SW)];
    printf("M4DX probe (rtc::active): ShaderWrite %s compression here -> M4DX_RT_COMPRESS=1 is %s\n\n",
           a.size != b.size || a.align != b.align ? "LOSES" : "keeps", a.size != b.size || a.align != b.align ? "ON" : "off (=2 forces it)");
}

static void draw(id<MTLCommandBuffer> cb, id<MTLTexture> t, NSUInteger mip, NSUInteger slice, float k, bool blend)
{
    MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
    rp.colorAttachments[0].texture = t;
    rp.colorAttachments[0].level = mip;
    rp.colorAttachments[0].slice = slice;
    rp.colorAttachments[0].loadAction = blend ? MTLLoadActionLoad : MTLLoadActionDontCare;
    rp.colorAttachments[0].storeAction = MTLStoreActionStore;
    id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp];
    int fi = t.pixelFormat == MTLPixelFormatRGBA16Float ? 0 : t.pixelFormat == MTLPixelFormatRGBA8Unorm ? 1 : 2;
    [e setRenderPipelineState:grad[fi + (blend ? 3 : 0)]];
    [e setFragmentBytes:&k length:4 atIndex:0];
    [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [e endEncoding];
}

static void modify(id<MTLCommandBuffer> cb, id<MTLTexture> t, NSUInteger mip, NSUInteger slice)
{
    id<MTLTexture> v = [t newTextureViewWithPixelFormat:t.pixelFormat textureType:MTLTextureType2D levels:NSMakeRange(mip, 1) slices:NSMakeRange(slice, 1)];
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:mod];
    [e setTexture:v atIndex:0];
    [e dispatchThreads:MTLSizeMake(v.width, v.height, 1) threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
    [e endEncoding];
}

static NSData *readback(id<MTLTexture> t, NSUInteger mip, NSUInteger slice, size_t bpp)
{
    NSUInteger w = MAX(t.width >> mip, 1), h = MAX(t.height >> mip, 1);
    id<MTLBuffer> b = [dev newBufferWithLength:w * h * bpp options:MTLResourceStorageModeShared];
    id<MTLCommandBuffer> cb = [q commandBuffer];
    id<MTLBlitCommandEncoder> e = [cb blitCommandEncoder];
    [e copyFromTexture:t sourceSlice:slice sourceLevel:mip sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, 1)
              toBuffer:b destinationOffset:0 destinationBytesPerRow:w * bpp destinationBytesPerImage:w * h * bpp];
    [e endEncoding];
    [cb commit];
    [cb waitUntilCompleted];
    return [NSData dataWithBytes:b.contents length:b.length];
}

// One round trip: mip/slice < 0 = whole texture copies. Returns 1 if A matches R.
static int roundtrip(MTLPixelFormat f, size_t bpp, NSUInteger w, NSUInteger h, NSUInteger mips, NSUInteger slices, int mip, int slice)
{
    id<MTLTexture> A = [dev newTextureWithDescriptor:desc(f, w, h, mips, slices, RT)];
    id<MTLTexture> T = [dev newTextureWithDescriptor:desc(f, w, h, mips, slices, RT | SW | PFV)];
    id<MTLTexture> R = [dev newTextureWithDescriptor:desc(f, w, h, mips, slices, RT | SW | PFV)];
    NSUInteger m = mip < 0 ? 0 : (NSUInteger)mip, s = slice < 0 ? 0 : (NSUInteger)slice;
    id<MTLCommandBuffer> cb = [q commandBuffer];
    for (NSUInteger l = 0; l < mips; l++)
        for (NSUInteger z = 0; z < slices; z++) {
            draw(cb, A, l, z, 1.0f + l + z, false);
            draw(cb, R, l, z, 1.0f + l + z, false);
        }
    // A: into the twin, modified there, back.
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    if (mip < 0) [b copyFromTexture:A toTexture:T];
    else [b copyFromTexture:A sourceSlice:s sourceLevel:m toTexture:T destinationSlice:s destinationLevel:m sliceCount:1 levelCount:1];
    [b endEncoding];
    modify(cb, T, m, s);
    b = [cb blitCommandEncoder];
    if (mip < 0) [b copyFromTexture:T toTexture:A];
    else [b copyFromTexture:T sourceSlice:s sourceLevel:m toTexture:A destinationSlice:s destinationLevel:m sliceCount:1 levelCount:1];
    [b endEncoding];
    modify(cb, R, m, s);
    // Render on top of the result (load + blend), as the next pass of a frame would.
    draw(cb, A, m, s, 3.0f, true);
    draw(cb, R, m, s, 3.0f, true);
    [cb commit];
    [cb waitUntilCompleted];
    int ok = 1;
    for (NSUInteger l = 0; l < mips; l++)
        for (NSUInteger z = 0; z < slices; z++)
            ok &= [readback(A, l, z, bpp) isEqualToData:readback(R, l, z, bpp)];
    return ok;
}

static double copy_ms(NSUInteger w, NSUInteger h)
{
    id<MTLTexture> A = [dev newTextureWithDescriptor:desc(MTLPixelFormatRGBA16Float, w, h, 1, 1, RT)];
    id<MTLTexture> T = [dev newTextureWithDescriptor:desc(MTLPixelFormatRGBA16Float, w, h, 1, 1, RT | SW | PFV)];
    double t[20];
    for (int i = 0; i < 21; i++) {
        id<MTLCommandBuffer> cb = [q commandBuffer];
        draw(cb, A, 0, 0, 1.0f, false);
        [cb commit];
        cb = [q commandBuffer];
        id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
        [b copyFromTexture:A toTexture:T];
        [b endEncoding];
        b = [cb blitCommandEncoder];
        [b copyFromTexture:T toTexture:A];
        [b endEncoding];
        [cb commit];
        [cb waitUntilCompleted];
        if (i) t[i - 1] = (cb.GPUEndTime - cb.GPUStartTime) * 1e3;
    }
    qsort_b(t, 20, sizeof(double), ^(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; });
    return (t[9] + t[10]) / 2;
}

int main(void)
{
    @autoreleasepool {
        dev = MTLCreateSystemDefaultDevice();
        q = [dev newCommandQueue];
        printf("rtcprobe on %s\n\n", dev.name.UTF8String);
        sizes();
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&err];
        if (!lib) { printf("compile: %s\n", err.description.UTF8String); return 1; }
        MTLPixelFormat fs[3] = { MTLPixelFormatRGBA16Float, MTLPixelFormatRGBA8Unorm, MTLPixelFormatRG16Float };
        for (int i = 0; i < 6; i++) {
            MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
            d.vertexFunction = [lib newFunctionWithName:@"vs_main"];
            d.fragmentFunction = [lib newFunctionWithName:@"fs_grad"];
            d.colorAttachments[0].pixelFormat = fs[i % 3];
            if (i >= 3) {
                d.colorAttachments[0].blendingEnabled = YES;
                d.colorAttachments[0].sourceRGBBlendFactor = MTLBlendFactorSourceAlpha;
                d.colorAttachments[0].destinationRGBBlendFactor = MTLBlendFactorOne;
            }
            grad[i] = [dev newRenderPipelineStateWithDescriptor:d error:&err];
            if (!grad[i]) { printf("pipeline: %s\n", err.description.UTF8String); return 1; }
        }
        mod = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_mod"] error:&err];
        printf("2. twin round trip, compressed A vs uncompressed reference, byte for byte (20 trials each)\n");
        struct { const char *name; MTLPixelFormat f; size_t bpp; } cs[] = {
            { "RGBA16F", MTLPixelFormatRGBA16Float, 8 }, { "RGBA8", MTLPixelFormatRGBA8Unorm, 4 }, { "RG16F", MTLPixelFormatRG16Float, 4 } };
        int fails = 0;
        for (int i = 0; i < 3; i++) {
            int whole = 0, sub = 0;
            for (int k = 0; k < 20; k++) {
                whole += roundtrip(cs[i].f, cs[i].bpp, 1280, 800, 1, 1, -1, -1);
                sub += roundtrip(cs[i].f, cs[i].bpp, 640, 400, 3, 2, 1, 1);
            }
            printf("  %-8s whole texture %2d/20 identical, mip 1 slice 1 of a 3-mip 2-slice array %2d/20 identical\n", cs[i].name, whole, sub);
            fails += (20 - whole) + (20 - sub);
        }
        printf("\n3. GPU time of one texture -> twin -> texture round trip (RGBA16F, median of 20)\n");
        printf("  1280x800  %.3f ms\n  3840x2160 %.3f ms\n", copy_ms(1280, 800), copy_ms(3840, 2160));
        printf("\n%s\n", fails ? "FAIL: a round trip changed the contents" : "PASS");
        return fails != 0;
    }
}
