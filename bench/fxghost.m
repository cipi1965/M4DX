// SPDX-License-Identifier: LGPL-3.0-or-later
// fxghost: what Metal's temporal scaler does to edges while a camera turns, with right and with wrong inputs.
//
// A layered scene (a picture as the far background, thin tilted poles, a figure that stays put on the screen, blades that sway
// WITHOUT motion vectors of their own) is drawn at 1280x800 with the sub-pixel jitter HZD sends (Halton 2,3, 18 phases) and in the formats HZD uses
// (RGB10A2 display-coded colour, Depth32Float_Stencil8, RGBA16F motion in half clip units with scale -w/2,+h/2). MTL4FXTemporalScaler makes
// 1920x1200 of it, called as src/unix/src/upscale.rs does. The truth is the same scene at 1920x1200 with 16 samples a pixel.
//
// Per case and camera speed (output pixels a frame), over the last 24 of 48 frames ("stop": 20 a frame, then still, errors n frames after the last movement), 8-bit units (0..255) of luma:
//   bg     RMS error against the truth on the background and poles that were visible for longer
//   trail  the same where a nearer layer stood during the last 6 frames (just uncovered)
//   blade  the same on and near the blades
//   echo   % of the picture 1 frame ago that is still in this one, at its OLD place on the screen (least squares of error on
//          truth(t-1) - truth(t); 0 = no second picture)
//   fry    RMS change of the error from one frame to the next, followed along the camera's motion (0 = the error sticks to the
//          object, so it is only blur; high = edges crawl)
//   sharp  gradient energy, output / truth
//
//   clang -fobjc-arc -O2 -framework Metal -framework MetalFX -framework Foundation -framework CoreGraphics -framework ImageIO bench/fxghost.m -o /tmp/fxghost
//   /tmp/fxghost picture.png [outdir|-] [case,case,...]
#import <Metal/Metal.h>
#import <MetalFX/MetalFX.h>
#import <ImageIO/ImageIO.h>
#include <math.h>
#include <string.h>

enum { IW = 1280, IH = 800, OW = 1920, OH = 1200, NF = 48, FROM = 24, NSUM = 16 };

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
constant float IW = 1280, IH = 800, OW = 1920, OH = 1200;
struct P { float cam, pcam, t, pt; float2 jit; float2 mvk; uint flags; float maskv; float cw; };
struct S { float3 c; float2 mv; float z; uint id; };
constexpr sampler smp(filter::linear, mip_filter::linear, address::mirrored_repeat);
float hash(float n) { return fract(sin(n * 12.9898) * 43758.5453); }
float bladex(float id, float t, float up) { return (6.0 * sin(t * 0.35 + id * 1.7)) * up * up; }
// p: output pixels
S scene(float2 p, constant P &u, texture2d<float> img, float lod) {
    S s;
    float2 q = p - float2(960, 640);                                   // the figure: stays on the screen
    float r = length(q);
    bool fig = r < 70 || (abs(q.x) < 45 + 12 * sin(q.y * 0.11) && q.y > 0 && q.y < 330) || (abs(q.y - 120 - 0.4 * q.x) < 9 && abs(q.x) < 190);
    if (fig) { s.c = img.sample(smp, (p + float2(300, 500)) / float2(1814, 1178), level(lod)).rgb * 0.8 + 0.05; s.mv = 0; s.z = 0.90; s.id = 1; return s; }
    float up = clamp((1200 - p.y) / 260, 0.0, 1.0);                    // blades: no vectors of their own
    if (up < 1) {
        float x = p.x + 1.2 * u.cam;
        for (int k = -1; k <= 1; k++) {
            float id = floor(x / 17) + k;
            float cx = (id + 0.5) * 17 + 6 * hash(id) + bladex(id, u.t, up);
            float w = 2.6 * (1 - up) + 0.5;
            if (up < 0.55 + 0.45 * hash(id + 7) && abs(x - cx) < w) {
                s.c = mix(float3(0.16, 0.24, 0.08), float3(0.62, 0.70, 0.35), hash(id + 3)); s.mv = float2(1.2 * (u.cam - u.pcam), 0); s.z = 0.94; s.id = 2; return s; }
        }
    }
    float x = p.x + 1.5 * u.cam + 0.12 * p.y;                          // poles
    float id = floor(x / 173); float w = id - 3 * floor(id / 3); w = w == 0 ? 0.7 : w == 1 ? 1.6 : 5;
    if (abs(x - (id + 0.5) * 173) < w) { s.c = hash(id) > 0.4 ? float3(0.05, 0.05, 0.06) : float3(0.9, 0.88, 0.8); s.mv = float2(1.5 * (u.cam - u.pcam), 0); s.z = 0.96; s.id = 3; return s; }
    s.c = img.sample(smp, (p + float2(u.cam, 0)) / float2(1814, 1178), level(lod)).rgb; s.mv = float2(u.cam - u.pcam, 0); s.z = 0.995; s.id = 4;
    return s;
}
struct VO { float4 pos [[position]]; };
vertex VO vs(uint v [[vertex_id]]) { float2 p = float2((v << 1) & 2, v & 2); VO o; o.pos = float4(p * 2 - 1, 0.5, 1); return o; }
struct FO { float4 c [[color(0)]]; float4 mv [[color(1)]]; float m [[color(2)]]; float d [[depth(any)]]; };
// flags: 1 linear colour, 2 reversed depth, 4 jitter in the vectors
fragment FO fs(VO in [[stage_in]], constant P &u [[buffer(0)]], texture2d<float> img [[texture(0)]]) {
    // Content moves by +jitter (DLSS: jitter has the direction of the motion vectors' space, x right, y down): sampled at centre - jitter.
    S s = scene((in.pos.xy - u.jit) * float2(OW / u.cw, OH / IH), u, img, 0);
    if (in.pos.x > u.cw) s.c = 0;                                     // the unused column
    FO o; o.c = float4((u.flags & 1) ? pow(s.c, 2.2) : s.c, 1);
    float2 back = s.mv * float2(u.cw / OW, IH / OH);                      // now - before is -s.mv; back = where it was - now, input pixels
    o.mv = float4(back / (float2(-u.cw, IH) * 0.5) * u.mvk, 0, 0);
    o.d = (u.flags & 2) ? 1 - s.z : s.z; o.m = s.id == 2 ? u.maskv : 0; return o;
}
kernel void truth(texture2d<float, access::write> o [[texture(1)]], texture2d<float> img [[texture(0)]], constant P &u [[buffer(0)]], uint2 g [[thread_position_in_grid]]) {
    float3 c = 0; uint first = 0; float blade = 0;
    for (int i = 0; i < 16; i++) { S s = scene(float2(g) + (float2(i & 3, i >> 2) + 0.5) / 4, u, img, 0); c += s.c; if (s.id == 2) blade = 1; if (i == 5) first = s.id; }
    o.write(float4(c / 16, (first + 8 * blade) / 16), g);
}
float luma(float3 c) { return dot(c, float3(0.299, 0.587, 0.114)) * 255; }
// Row sums. tex: 0 truth now, 1 truth before, 2 out now, 3 out before; hist: truth of the 6 frames before (alpha = layer).
kernel void score(texture2d<float> T [[texture(0)]], texture2d<float> T1 [[texture(1)]], texture2d<float> O [[texture(2)]], texture2d<float> O1 [[texture(3)]],
                  array<texture2d<float>, 6> hist [[texture(4)]], device float *sum [[buffer(1)]], constant P &u [[buffer(0)]], uint y [[thread_position_in_grid]]) {
    float a[16] = {0};
    int dx = int(round(u.cam - u.pcam));
    bool lin = u.flags & 1;
    if (y > 8 && y < 1192) for (uint x = 72; x < 1848; x++) {
        uint2 g = uint2(x, y);
        float4 t = T.read(g); uint code = uint(round(t.a * 16)), id = code & 7; bool blade = code & 8;
        float3 oc = O.read(g).rgb; if (lin) oc = pow(max(oc, 0), 1 / 2.2);
        float tl = luma(t.rgb), e = luma(oc) - tl;
        bool fresh = false, nearb = blade;
        for (int k = 0; k < 6; k++) { uint h = uint(round(hist[k].read(g).a * 16)); if ((h & 7) < id) fresh = true; if (h & 8) nearb = true; }
        if (nearb) { a[4] += e * e; a[5] += 1; }
        else if (id == 4 && fresh) { a[2] += e * e; a[3] += 1; }
        else if (id >= 3) { a[0] += e * e; a[1] += 1; }
        float d = luma(T1.read(g).rgb) - tl;
        if (id == 4 && !fresh) { a[6] += e * d; a[7] += d * d; }
        if (id == 4 && !fresh && !nearb) {
            uint2 g1 = uint2(x + dx, y);
            float4 t1 = T1.read(g1); float3 o1 = O1.read(g1).rgb; if (lin) o1 = pow(max(o1, 0), 1 / 2.2);
            if ((uint(round(t1.a * 16)) & 7) == 4) { float e1 = luma(o1) - luma(t1.rgb); a[8] += (e - e1) * (e - e1); a[9] += 1; }
        }
        if (id == 4 && !nearb) { float3 on = O.read(g + uint2(1, 0)).rgb; if (lin) on = pow(max(on, 0), 1 / 2.2); float go = luma(on) - luma(oc), gt = luma(T.read(g + uint2(1, 0)).rgb) - tl; a[10] += go * go; a[11] += gt * gt; }
    }
    for (int i = 0; i < 16; i++) sum[y * 16 + i] = a[i];
}
struct U2 { uint mode; };
// Without the scaler: 1 = the input stretched (bilinear), 2 = drawn at full size with one sample a pixel
kernel void plain(texture2d<float> c [[texture(0)]], texture2d<float, access::write> o [[texture(1)]], texture2d<float> img [[texture(2)]], constant P &u [[buffer(0)]], constant U2 &m [[buffer(1)]], uint2 g [[thread_position_in_grid]]) {
    constexpr sampler b(filter::linear, address::clamp_to_edge);
    if (m.mode == 1) o.write(c.sample(b, (float2(g) + 0.5) / float2(OW, OH) + u.jit / float2(IW, IH)), g);
    else o.write(float4(scene(float2(g) + 0.5, u, img, 0).c, 1), g);
}
)MSL";

typedef struct { float cam, pcam, t, pt; float jx, jy, mx, my; uint32_t flags; float maskv, cw, pad; } P;
typedef struct {
    const char *name;
    float jx, jy;       // told to the scaler: factor on the jitter
    float mx, my;       // factor on the motion vector scale
    uint32_t flags;     // scene flags (1 linear colour, 2 reversed depth)
    int told_reversed;
    float mask;         // > 0: reactive mask with this value on the blades
    int dyn;            // 1: input-content mode at full size, 2: content one column narrower than the textures (HZD in a 1814 window)
    int reset;          // 1: every frame
    int plain;          // 1, 2: no scaler
    int late;           // 1: the vectors of the frame before
    int linfmt;         // 1: RGBA16F colour
    int autoexp;
    float jscale;       // factor on the jitter really drawn (0 = none)
} Case;
static const Case cases[] = {
    { "right", 1, 1, 1, 1, .jscale = 1 },
    { "jitter-x turned", -1, 1, 1, 1, .jscale = 1 },
    { "jitter-y turned", 1, -1, 1, 1, .jscale = 1 },
    { "jitter-xy turned", -1, -1, 1, 1, .jscale = 1 },
    { "jitter not told", 0, 0, 1, 1, .jscale = 1 },
    { "no jitter at all", 0, 0, 1, 1, .jscale = 0 },
    { "vectors turned", 1, 1, -1, -1, .jscale = 1 },
    { "vectors zero", 1, 1, 0, 0, .jscale = 1 },
    { "vectors half", 1, 1, .5, .5, .jscale = 1 },
    { "vectors one frame late", 1, 1, 1, 1, .late = 1, .jscale = 1 },
    { "depth direction wrong", 1, 1, 1, 1, .told_reversed = 1, .jscale = 1 },
    { "reversed depth, told", 1, 1, 1, 1, .flags = 2, .told_reversed = 1, .jscale = 1 },
    { "mask 1.0 on blades", 1, 1, 1, 1, .mask = 1, .jscale = 1 },
    { "mask 0.5 on blades", 1, 1, 1, 1, .mask = .5, .jscale = 1 },
    { "input-content mode", 1, 1, 1, 1, .dyn = 1, .jscale = 1 },
    { "1279 of 1280 columns", 1, 1, 1, 1, .dyn = 2, .jscale = 1 },
    { "linear RGBA16F colour", 1, 1, 1, 1, .flags = 1, .linfmt = 1, .jscale = 1 },
    { "auto exposure", 1, 1, 1, 1, .autoexp = 1, .jscale = 1 },
    { "history off", 1, 1, 1, 1, .reset = 1, .jscale = 1 },
    { "stretched input", 1, 1, 1, 1, .plain = 1, .jscale = 1 },
    { "full size, no AA", 1, 1, 1, 1, .plain = 2, .jscale = 1 },
};

static id<MTLDevice> dev;
static id<MTLCommandQueue> q;
static id<MTL4CommandQueue> q4;
static id<MTL4CommandAllocator> al;
static id<MTL4CommandBuffer> cb4;
static id<MTLResidencySet> rs;
static id<MTLSharedEvent> ev;
static uint64_t evv;

static id<MTLTexture> tex(MTLPixelFormat f, int w, int h, MTLTextureUsage u)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    d.storageMode = MTLStorageModePrivate; d.usage = u | MTLTextureUsageShaderRead;
    id<MTLTexture> t = [dev newTextureWithDescriptor:d];
    [rs addAllocation:t];
    return t;
}
static void done(id<MTLCommandBuffer> cb)
{
    [cb commit]; [cb waitUntilCompleted];
    if (cb.error) { fprintf(stderr, "GPU error: %s\n", cb.error.localizedDescription.UTF8String); exit(3); }
}
static float halton(int i, int b) { float f = 1, r = 0; while (i) { f /= b; r += f * (i % b); i /= b; } return r; }
static void save(id<MTLTexture> t, bool lin, NSString *path)
{   // the middle: figure, poles, blades; 2x
    int x0 = 640, y0 = 560, w = 640, h = 560; size_t bpp = t.pixelFormat == MTLPixelFormatRGBA16Float ? 8 : 4;
    id<MTLBuffer> b = [dev newBufferWithLength:w * h * bpp options:0];
    id<MTLCommandBuffer> cb = [q commandBuffer]; id<MTLBlitCommandEncoder> e = [cb blitCommandEncoder];
    [e copyFromTexture:t sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(x0, y0, 0) sourceSize:MTLSizeMake(w, h, 1) toBuffer:b destinationOffset:0 destinationBytesPerRow:w * bpp destinationBytesPerImage:0];
    [e endEncoding]; done(cb);
    uint8_t *px = malloc(w * h * 4);
    for (int i = 0; i < w * h; i++) for (int k = 0; k < 4; k++) {
        float v = bpp == 8 ? ((__fp16 *)b.contents)[i * 4 + k] : k == 3 ? 1 : t.pixelFormat == MTLPixelFormatRGBA8Unorm ? ((uint8_t *)b.contents)[i * 4 + k] / 255.f : ((((uint32_t *)b.contents)[i] >> (10 * k)) & 1023) / 1023.f;
        if (lin && k < 3) v = powf(fmaxf(v, 0), 1 / 2.2f);
        px[i * 4 + k] = k == 3 ? 255 : (uint8_t)(fminf(fmaxf(v, 0), 1) * 255 + .5f);
    }
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef c = CGBitmapContextCreate(px, w, h, 8, w * 4, cs, (uint32_t)kCGImageAlphaPremultipliedLast); CGImageRef im = CGBitmapContextCreateImage(c);
    CGImageDestinationRef d = CGImageDestinationCreateWithURL((__bridge CFURLRef)[NSURL fileURLWithPath:path], CFSTR("public.png"), 1, NULL);
    CGImageDestinationAddImage(d, im, NULL); CGImageDestinationFinalize(d); free(px);
}

int main(int argc, char **argv) { @autoreleasepool {
    if (argc < 2) { fprintf(stderr, "usage: fxghost picture.png [outdir|-] [cases]\n"); return 64; }
    NSString *outdir = argc > 2 && strcmp(argv[2], "-") ? @(argv[2]) : nil;
    dev = MTLCreateSystemDefaultDevice(); q = [dev newCommandQueue]; NSError *err = nil;
    q4 = [dev newMTL4CommandQueue]; al = [dev newCommandAllocator]; cb4 = [dev newCommandBuffer]; ev = [dev newSharedEvent];
    rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&err]; [q4 addResidencySet:rs];
    id<MTL4Compiler> comp = [dev newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&err];
    printf("%s, %s\n", dev.name.UTF8String, NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String);
    id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&err]; if (!lib) { NSLog(@"%@", err); return 1; }
    // picture, with mips
    CGImageSourceRef is = CGImageSourceCreateWithURL((__bridge CFURLRef)[NSURL fileURLWithPath:@(argv[1])], NULL); CGImageRef im = is ? CGImageSourceCreateImageAtIndex(is, 0, NULL) : NULL;
    if (!im) { fprintf(stderr, "cannot read %s\n", argv[1]); return 1; }
    size_t w = CGImageGetWidth(im), h = CGImageGetHeight(im); id<MTLBuffer> pb = [dev newBufferWithLength:w * h * 4 options:0];
    CGContextRef cc = CGBitmapContextCreate(pb.contents, w, h, 8, w * 4, CGColorSpaceCreateWithName(kCGColorSpaceSRGB), (uint32_t)kCGImageAlphaPremultipliedLast); CGContextDrawImage(cc, CGRectMake(0, 0, w, h), im);
    MTLTextureDescriptor *pd = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:w height:h mipmapped:NO]; pd.storageMode = MTLStorageModePrivate;
    id<MTLTexture> img = [dev newTextureWithDescriptor:pd];
    id<MTLCommandBuffer> cb = [q commandBuffer]; id<MTLBlitCommandEncoder> be = [cb blitCommandEncoder];
    [be copyFromBuffer:pb sourceOffset:0 sourceBytesPerRow:w * 4 sourceBytesPerImage:0 sourceSize:MTLSizeMake(w, h, 1) toTexture:img destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)]; [be endEncoding]; done(cb);
    id<MTLComputePipelineState> kt = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"truth"] error:&err], ks = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"score"] error:&err], kp = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"plain"] error:&err];
    if (!kt || !ks || !kp) { NSLog(@"%@", err); return 1; }
    MTLTextureUsage RT = MTLTextureUsageRenderTarget, W = MTLTextureUsageShaderWrite;
    id<MTLTexture> depth = tex(MTLPixelFormatDepth32Float_Stencil8, IW, IH, RT), mv[2] = { tex(MTLPixelFormatRGBA16Float, IW, IH, RT | W), tex(MTLPixelFormatRGBA16Float, IW, IH, RT | W) }, mask = tex(MTLPixelFormatR8Unorm, IW, IH, RT | W);
    id<MTLTexture> T[8]; for (int i = 0; i < 8; i++) T[i] = tex(MTLPixelFormatRGBA8Unorm, OW, OH, W);
    id<MTLBuffer> sums = [dev newBufferWithLength:OH * NSUM * 4 options:0];
    const float speeds[] = { 0, 4, 12, 30, 0 };   // the last one: 20 a frame, standing still from frame 25 on
    printf("%-24s %5s %6s %6s %6s %7s %6s %6s\n", "case", "speed", "bg", "trail", "blade", "echo %", "fry", "sharp");
    for (int ci = 0; ci < (int)(sizeof cases / sizeof *cases); ci++) {
        const Case *C = &cases[ci];
        if (argc > 3) { bool hit = false; for (NSString *n in [@(argv[3]) componentsSeparatedByString:@","]) hit |= n.intValue == ci; if (!hit) continue; }
        MTLPixelFormat cf = C->linfmt ? MTLPixelFormatRGBA16Float : MTLPixelFormatRGB10A2Unorm;
        id<MTLTexture> color = tex(cf, IW, IH, RT | W), out[2] = { tex(cf, OW, OH, RT | W), tex(cf, OW, OH, RT | W) }; [rs commit];
        MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new]; rd.vertexFunction = [lib newFunctionWithName:@"vs"]; rd.fragmentFunction = [lib newFunctionWithName:@"fs"];
        rd.colorAttachments[0].pixelFormat = cf; rd.colorAttachments[1].pixelFormat = MTLPixelFormatRGBA16Float; rd.colorAttachments[2].pixelFormat = MTLPixelFormatR8Unorm; rd.depthAttachmentPixelFormat = rd.stencilAttachmentPixelFormat = MTLPixelFormatDepth32Float_Stencil8;
        id<MTLRenderPipelineState> rp = [dev newRenderPipelineStateWithDescriptor:rd error:&err]; if (!rp) { NSLog(@"%@", err); return 1; }
        MTLDepthStencilDescriptor *dd = [MTLDepthStencilDescriptor new]; dd.depthCompareFunction = MTLCompareFunctionAlways; dd.depthWriteEnabled = YES; id<MTLDepthStencilState> ds = [dev newDepthStencilStateWithDescriptor:dd];
        for (int si = 0; si < 5; si++) {
            id<MTL4FXTemporalScaler> fx = nil;
            if (!C->plain) {
                MTLFXTemporalScalerDescriptor *d = [MTLFXTemporalScalerDescriptor new];
                d.colorTextureFormat = d.outputTextureFormat = cf; d.depthTextureFormat = MTLPixelFormatDepth32Float_Stencil8; d.motionTextureFormat = MTLPixelFormatRGBA16Float;
                d.inputWidth = IW; d.inputHeight = IH; d.outputWidth = OW; d.outputHeight = OH; d.requiresSynchronousInitialization = YES; d.autoExposureEnabled = C->autoexp;
                if (C->dyn) { d.inputContentPropertiesEnabled = YES; d.inputContentMinScale = 1.5; d.inputContentMaxScale = 3; }
                if (C->mask > 0) { d.reactiveMaskTextureEnabled = YES; d.reactiveMaskTextureFormat = MTLPixelFormatR8Unorm; }
                fx = [d newTemporalScalerWithDevice:dev compiler:comp]; if (!fx) { printf("%s: refused\n", C->name); break; }
            }
            double s[NSUM] = { 0 }, stop[NF][2] = { { 0 } }; int cols = C->dyn == 2 ? IW - 1 : IW;
            for (int f = 0; f < NF; f++) { @autoreleasepool {
                P u = { .cam = speeds[si] * f + 100, .pcam = speeds[si] * (f - 1) + 100, .t = f, .pt = f - 1, .mx = 1, .my = 1, .flags = C->flags, .maskv = C->mask, .cw = cols };
                if (si == 4) { u.cam = 20 * fminf(f, 24) + 100; u.pcam = 20 * fminf(f - 1, 24) + 100; }
                u.jx = (halton(f % 18 + 1, 2) - .5f) * C->jscale; u.jy = (halton(f % 18 + 1, 3) - .5f) * C->jscale;
                cb = [q commandBuffer];
                MTLRenderPassDescriptor *r = [MTLRenderPassDescriptor new]; id<MTLTexture> at[3] = { color, mv[f & 1], mask };
                for (int i = 0; i < 3; i++) { r.colorAttachments[i].texture = at[i]; r.colorAttachments[i].loadAction = MTLLoadActionDontCare; r.colorAttachments[i].storeAction = MTLStoreActionStore; }
                r.depthAttachment.texture = depth; r.depthAttachment.storeAction = MTLStoreActionStore; r.stencilAttachment.texture = depth; r.stencilAttachment.storeAction = MTLStoreActionStore;
                id<MTLRenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:r]; [re setRenderPipelineState:rp]; [re setDepthStencilState:ds]; [re setFragmentBytes:&u length:sizeof u atIndex:0]; [re setFragmentTexture:img atIndex:0];
                [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3]; [re endEncoding];
                id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder]; [ce setComputePipelineState:kt]; [ce setBytes:&u length:sizeof u atIndex:0]; [ce setTexture:img atIndex:0]; [ce setTexture:T[f % 8] atIndex:1];
                [ce dispatchThreads:MTLSizeMake(OW, OH, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
                if (C->plain) { uint32_t m = C->plain; [ce setComputePipelineState:kp]; [ce setBytes:&m length:4 atIndex:1]; [ce setTexture:color atIndex:0]; [ce setTexture:out[f & 1] atIndex:1]; [ce setTexture:img atIndex:2]; [ce dispatchThreads:MTLSizeMake(OW, OH, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)]; }
                [ce endEncoding]; done(cb);
                if (fx) {
                    // Everything before is finished on the processor's side; the scaler's own encoders order themselves.
                    [al reset]; [cb4 beginCommandBufferWithAllocator:al];
                    fx.colorTexture = color; fx.depthTexture = depth; fx.motionTexture = mv[(f & 1) ^ (C->late && f)]; fx.outputTexture = out[f & 1]; if (C->mask > 0) fx.reactiveMaskTexture = mask;
                    fx.preExposure = 1; fx.jitterOffsetX = u.jx * C->jx; fx.jitterOffsetY = u.jy * C->jy; fx.motionVectorScaleX = -cols * .5f * C->mx; fx.motionVectorScaleY = IH * .5f * C->my;
                    fx.reset = f == 0 || C->reset; fx.depthReversed = C->told_reversed; if (C->dyn) { fx.inputContentWidth = cols; fx.inputContentHeight = IH; }
                    [fx encodeToCommandBuffer:cb4]; [cb4 endCommandBuffer];
                    __block NSError *ge = nil; MTL4CommitOptions *co = [MTL4CommitOptions new]; [co addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { ge = fb.error; }];
                    [q4 commit:&cb4 count:1 options:co]; [q4 signalEvent:ev value:++evv];
                    if (![ev waitUntilSignaledValue:evv timeoutMS:4000]) { fprintf(stderr, "GPU timeout\n"); exit(3); }
                    if (ge) { fprintf(stderr, "GPU error: %s\n", ge.localizedDescription.UTF8String); exit(3); }
                }
                if (f >= FROM) {
                    cb = [q commandBuffer]; ce = [cb computeCommandEncoder]; [ce setComputePipelineState:ks]; [ce setBytes:&u length:sizeof u atIndex:0]; [ce setBuffer:sums offset:0 atIndex:1];
                    [ce setTexture:T[f % 8] atIndex:0]; [ce setTexture:T[(f + 7) % 8] atIndex:1]; [ce setTexture:out[f & 1] atIndex:2]; [ce setTexture:out[~f & 1] atIndex:3];
                    for (int k = 0; k < 6; k++) [ce setTexture:T[(f + 7 - k) % 8] atIndex:4 + k];
                    [ce dispatchThreads:MTLSizeMake(OH, 1, 1) threadsPerThreadgroup:MTLSizeMake(8, 1, 1)]; [ce endEncoding]; done(cb);
                    for (int y = 0; y < OH; y++) for (int i = 0; i < NSUM; i++) s[i] += ((float *)sums.contents)[y * NSUM + i];
                    if (si == 4) { double b[6] = { 0 }; for (int y = 0; y < OH; y++) for (int i = 0; i < 6; i++) b[i] += ((float *)sums.contents)[y * NSUM + i];
                        stop[f][0] = sqrt(b[0] / b[1]); stop[f][1] = b[3] > 0 ? sqrt(b[2] / b[3]) : 0; }
                }
                if (outdir && f == NF - 1 && si == 2) { save(out[f & 1], C->flags & 1, [NSString stringWithFormat:@"%@/%02d.png", outdir, ci]); if (!ci) save(T[f % 8], false, [outdir stringByAppendingString:@"/truth.png"]); }
            } }
            if (si == 4) { printf("%2d %-21s stop  bg/trail", ci, C->name); for (int f = 24; f < NF; f += f < 29 ? 1 : 6) printf("  +%d %.1f/%.1f", f - 24, stop[f][0], stop[f][1]); puts(""); continue; }
            #define R(a, b) (s[b] > 0 ? sqrt(s[a] / s[b]) : 0)
            printf("%2d %-21s %5.0f %6.2f %6.2f %6.2f %7.1f %6.2f %6.2f\n", ci, C->name, speeds[si], R(0, 1), R(2, 3), R(4, 5), s[7] > 0 ? 100 * s[6] / s[7] : 0, R(8, 9), R(10, 11)); fflush(stdout);
        }
        [rs removeAllocation:color]; [rs removeAllocation:out[0]]; [rs removeAllocation:out[1]]; [rs commit];
    }
} return 0; }
