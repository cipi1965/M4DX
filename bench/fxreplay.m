// SPDX-License-Identifier: LGPL-3.0-or-later
// fxreplay: runs the inputs a game gave the temporal scaler (M4DX_FX_DUMP, src/unix/src/fx_dump.rs) through MetalFX again, with other settings,
// and scores each result against the game's own current picture. There is no truth here, so the measure is: does the output, sampled where
// this frame's input pixels were sampled, show what this frame's input shows? Old picture content that is no longer there is error.
// The floor is the case "history off" (it can only show the current picture). In 8-bit units (0..255) of luma, moving pixels (> 1 input pixel) only:
//   now    RMS difference to the input             fresh  the same where something nearer stood one frame ago
//   mask   the same where the game's mask is > 0.5
//   echo   % of the picture one frame ago left at its old place on the screen (all moving / fresh / mask pixels), as in fxghost.m
//   fry    RMS change of that difference from frame to frame, followed along the game's motion vectors
// "recorded" is the output the game got; "as sent" must reproduce it (its last column: mean difference to the recorded output).
//
//   clang -fobjc-arc -O2 -framework Metal -framework MetalFX -framework Foundation -framework CoreGraphics -framework ImageIO bench/fxreplay.m -o /tmp/fxreplay
//   /tmp/fxreplay <folder with f0000.bin...> [outdir|-] [case,case,...]
#import <Metal/Metal.h>
#import <MetalFX/MetalFX.h>
#import <ImageIO/ImageIO.h>
#include <math.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct U { float2 jit, pjit, mvs, size, osize; uint reversed, hasmask; };
float luma(float3 c) { return dot(clamp(c, 0, 1), float3(0.299, 0.587, 0.114)) * 255; }
constexpr sampler b(filter::linear, address::clamp_to_edge);
float err(texture2d<float> O, texture2d<float> C, float2 i, float2 jit, float2 size) { return luma(O.sample(b, (i + 0.5 - jit) / size).rgb) - luma(C.read(uint2(i)).rgb); }
kernel void score(texture2d<float> C [[texture(0)]], texture2d<float> C1 [[texture(1)]], texture2d<float> Z [[texture(2)]], texture2d<float> Z1 [[texture(3)]], texture2d<float> V [[texture(4)]],
                  texture2d<float> M [[texture(5)]], texture2d<float> O [[texture(6)]], texture2d<float> O1 [[texture(7)]], texture2d<float> R [[texture(8)]],
                  constant U &u [[buffer(0)]], device float *sum [[buffer(1)]], uint y [[thread_position_in_grid]]) {
    float a[24] = {0};
    for (uint x = 0; x < uint(u.size.x); x++) {
        uint2 g = uint2(x, y); float2 mv = V.read(g).xy * u.mvs, at = float2(g) + mv;
        bool in = all(at >= 0) && all(at < u.size - 1);
        a[20] += 1; if (u.hasmask) { float m = M.read(g).x; a[21] += m > 0.5; a[22] += m > 0.02 && m <= 0.5; }
        { float2 uv = (float2(g) + 0.5) / u.size; a[23] += abs(luma(O.sample(b, uv).rgb) - luma(R.sample(b, uv).rgb)); }
        if (length(mv) < 1 || !in) continue;
        a[19] += 1;
        float z = Z.read(g).x, z1 = Z1.read(uint2(at + 0.5)).x; if (!u.reversed) { z = 1 - z; z1 = 1 - z1; }   // larger = nearer
        bool fresh = z1 > z * 1.1 + 1e-6, masked = u.hasmask && M.read(g).x > 0.5;
        float e = err(O, C, float2(g), u.jit, u.size), d = luma(C1.read(g).rgb) - luma(C.read(g).rgb);
        a[0] += e * e; a[1] += 1; a[2] += e * d; a[3] += d * d;
        if (fresh) { a[4] += e * e; a[5] += 1; a[6] += e * d; a[7] += d * d; }
        if (masked) { a[8] += e * e; a[9] += 1; a[10] += e * d; a[11] += d * d; }
        if (!fresh) { float e1 = err(O1, C1, floor(at + 0.5), u.pjit, u.size); a[12] += (e - e1) * (e - e1); a[13] += 1; }
    }
    for (int i = 0; i < 24; i++) sum[y * 24 + i] = a[i];
}
kernel void show(texture2d<float> t [[texture(0)]], texture2d<float, access::write> o [[texture(1)]], uint2 g [[thread_position_in_grid]]) { float4 c = t.read(g); o.write(float4(clamp(c.rgb, 0, 1), 1), g); }
)MSL";
typedef struct { float jx, jy, pjx, pjy, mx, my, w, h, ow, oh; uint32_t reversed, hasmask; } U;
enum { COLOR, DEPTH, MOTION, OUTPUT, MASK, KINDS };
static const char *names[KINDS] = { "color", "depth", "motion", "output", "mask" };
typedef struct { int fmt, w, h, texel; size_t off; } T;
typedef struct { int iw, ih, ow, oh, cw, ch, reset; uint32_t flags; float jx, jy, mx, my, pre; T t[KINDS]; } F;
typedef struct { const char *name; float jx, jy, mv; int mask, reset, recorded; } Case;
static const Case cases[] = {
    { "recorded", 1, 1, 1, .recorded = 1 }, { "as sent", 1, 1, 1 }, { "with the game's mask", 1, 1, 1, .mask = 1 }, { "history off", 1, 1, 1, .reset = 1 },
    { "jitter turned", -1, -1, 1 }, { "jitter-x turned", -1, 1, 1 }, { "jitter-y turned", 1, -1, 1 }, { "vectors turned", 1, 1, -1 }, { "vectors zero", 1, 1, 0 },
};
static id<MTLDevice> dev; static id<MTLCommandQueue> q; static id<MTLResidencySet> rs; static id<MTLComputePipelineState> show;
static id<MTLTexture> tex(int f, int w, int h, MTLTextureUsage u)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO]; d.storageMode = MTLStorageModePrivate; d.usage = u | MTLTextureUsageShaderRead;
    id<MTLTexture> t = [dev newTextureWithDescriptor:d]; [rs addAllocation:t]; return t;
}
static void done(id<MTLCommandBuffer> cb) { [cb commit]; [cb waitUntilCompleted]; if (cb.error) { fprintf(stderr, "GPU error: %s\n", cb.error.localizedDescription.UTF8String); exit(3); } }
static bool parse(const char *p, F *f)
{
    memset(f, 0, sizeof *f); char h[4097]; memcpy(h, p, 4096); h[4096] = 0; if (strncmp(h, "fxdump 1", 8)) return false;
    for (char *l = strtok(h, "\n"); l; l = strtok(NULL, "\n")) {
        char n[16]; T t;
        sscanf(l, "size %d %d %d %d content %d %d", &f->iw, &f->ih, &f->ow, &f->oh, &f->cw, &f->ch); sscanf(l, "jitter %f %f", &f->jx, &f->jy); sscanf(l, "mvscale %f %f", &f->mx, &f->my);
        sscanf(l, "preexposure %f", &f->pre); sscanf(l, "flags %u reset %d", &f->flags, &f->reset);
        if (sscanf(l, "texture %15s format %d %d %d texel %d offset %zu", n, &t.fmt, &t.w, &t.h, &t.texel, &t.off) == 6) for (int k = 0; k < KINDS; k++) if (!strcmp(n, names[k])) f->t[k] = t;
    }
    // As upscale.rs: 0 = the texture's size; a frame larger than the size at creation = the whole texture.
    if (!f->iw || f->cw > f->iw || f->ch > f->ih) { f->iw = f->t[COLOR].w; f->ih = f->t[COLOR].h; }
    if (!f->ow) { f->ow = f->t[OUTPUT].w; f->oh = f->t[OUTPUT].h; }
    if (!f->cw) { f->cw = f->iw; f->ch = f->ih; }
    return f->t[COLOR].fmt && f->t[DEPTH].fmt && f->t[MOTION].fmt && f->t[OUTPUT].fmt;
}
static void save(id<MTLTexture> t, NSString *path)
{
    NSUInteger w = t.width, h = t.height; id<MTLTexture> o = tex(MTLPixelFormatRGBA8Unorm, (int)w, (int)h, MTLTextureUsageShaderWrite); id<MTLBuffer> b = [dev newBufferWithLength:w * h * 4 options:0];
    id<MTLCommandBuffer> cb = [q commandBuffer]; id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder]; [e setComputePipelineState:show]; [e setTexture:t atIndex:0]; [e setTexture:o atIndex:1];
    [e dispatchThreads:MTLSizeMake(w, h, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)]; [e endEncoding]; id<MTLBlitCommandEncoder> l = [cb blitCommandEncoder];
    [l copyFromTexture:o sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, 1) toBuffer:b destinationOffset:0 destinationBytesPerRow:w * 4 destinationBytesPerImage:0]; [l endEncoding]; done(cb);
    CGContextRef c = CGBitmapContextCreate(b.contents, w, h, 8, w * 4, CGColorSpaceCreateWithName(kCGColorSpaceSRGB), (uint32_t)kCGImageAlphaPremultipliedLast);
    CGImageDestinationRef d = CGImageDestinationCreateWithURL((__bridge CFURLRef)[NSURL fileURLWithPath:path], CFSTR("public.png"), 1, NULL); CGImageDestinationAddImage(d, CGBitmapContextCreateImage(c), NULL); CGImageDestinationFinalize(d);
}
int main(int argc, char **argv) { @autoreleasepool {
    if (argc < 2) { fprintf(stderr, "usage: fxreplay folder [outdir|-] [cases]\n"); return 64; }
    NSString *dir = @(argv[1]), *outdir = argc > 2 && strcmp(argv[2], "-") ? @(argv[2]) : nil; NSError *err = nil;
    NSMutableArray<NSData *> *data = [NSMutableArray new]; for (int i = 0;; i++) { NSData *d = [NSData dataWithContentsOfFile:[NSString stringWithFormat:@"%@/f%04d.bin", dir, i] options:NSDataReadingMappedAlways error:nil]; if (!d) break; [data addObject:d]; }
    int n = (int)data.count; F *fr = calloc(n + 1, sizeof(F)); for (int i = 0; i < n; i++) if (data[i].length < 4096 || !parse(data[i].bytes, &fr[i])) { fprintf(stderr, "frame %d: unreadable\n", i); return 1; }
    if (n < 8) { fprintf(stderr, "only %d frames\n", n); return 1; }
    for (int i = 1; i < n; i++) if (memcmp(&fr[i].iw, &fr[0].iw, 4 * sizeof(int)) || fr[i].t[MASK].fmt != fr[0].t[MASK].fmt) { fprintf(stderr, "sizes change at frame %d: only the frames before it\n", i); n = i; }
    F *f0 = &fr[0]; bool hasmask = f0->t[MASK].fmt && f0->t[MASK].w == f0->iw && f0->t[MASK].h == f0->ih;
    dev = MTLCreateSystemDefaultDevice(); q = [dev newCommandQueue]; id<MTL4CommandQueue> q4 = [dev newMTL4CommandQueue]; id<MTL4CommandAllocator> al = [dev newCommandAllocator]; id<MTL4CommandBuffer> cb4 = [dev newCommandBuffer]; id<MTLSharedEvent> ev = [dev newSharedEvent]; uint64_t evv = 0;
    rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&err]; [q4 addResidencySet:rs]; id<MTL4Compiler> comp = [dev newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&err];
    printf("%s, %s; %d frames, %dx%d (content %dx%d) -> %dx%d, flags %u, mask %s (format %d, %dx%d)\n", dev.name.UTF8String, NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String, n, f0->iw, f0->ih, f0->cw, f0->ch, f0->ow, f0->oh, f0->flags, f0->t[MASK].fmt ? hasmask ? "yes" : "other size" : "none", f0->t[MASK].fmt, f0->t[MASK].w, f0->t[MASK].h);
    id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&err]; if (!lib) { NSLog(@"%@", err); return 1; }
    id<MTLComputePipelineState> ks = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"score"] error:&err]; show = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"show"] error:&err]; if (!ks || !show) { NSLog(@"%@", err); return 1; }
    MTLTextureUsage W = MTLTextureUsageShaderWrite, RT = MTLTextureUsageRenderTarget; id<MTLTexture> in[KINDS][2], out[2];
    for (int k = 0; k < KINDS; k++) for (int j = 0; j < 2; j++) in[k][j] = k == MASK && !hasmask ? nil : tex(f0->t[k].fmt, f0->t[k].w, f0->t[k].h, k == DEPTH ? RT : RT | W);
    for (int j = 0; j < 2; j++) out[j] = tex(f0->t[OUTPUT].fmt, f0->ow, f0->oh, RT | W);
    [rs commit]; id<MTLBuffer> sums = [dev newBufferWithLength:f0->ih * 24 * 4 options:0];
    bool shrinks = false; for (int i = 0; i < n; i++) shrinks |= fr[i].cw != f0->iw || fr[i].ch != f0->ih;
    printf("%-22s %7s %7s %7s %8s %8s %8s %7s %9s\n", "case", "now", "fresh", "mask", "echo %", "e.fresh", "e.mask", "fry", "to game");
    for (int ci = 0; ci < (int)(sizeof cases / sizeof *cases); ci++) {
        const Case *C = &cases[ci]; if (C->mask && !hasmask) continue;
        if (argc > 3) { bool hit = false; for (NSString *s in [@(argv[3]) componentsSeparatedByString:@","]) hit |= s.intValue == ci; if (!hit) continue; }
        MTLFXTemporalScalerDescriptor *d = [MTLFXTemporalScalerDescriptor new]; d.colorTextureFormat = f0->t[COLOR].fmt; d.depthTextureFormat = f0->t[DEPTH].fmt; d.motionTextureFormat = f0->t[MOTION].fmt; d.outputTextureFormat = f0->t[OUTPUT].fmt;
        d.inputWidth = f0->iw; d.inputHeight = f0->ih; d.outputWidth = f0->ow; d.outputHeight = f0->oh; d.requiresSynchronousInitialization = YES; d.outputResolutionMotionVectorsEnabled = !(f0->flags & 2); d.jitteredMotionVectorsEnabled = (f0->flags & 4) != 0;
        if (shrinks) { float lo = (float)f0->ow / f0->iw; d.inputContentPropertiesEnabled = YES; d.inputContentMinScale = fmaxf(lo, 1); d.inputContentMaxScale = 3; }
        if (C->mask) { d.reactiveMaskTextureEnabled = YES; d.reactiveMaskTextureFormat = f0->t[MASK].fmt; }
        id<MTL4FXTemporalScaler> fx = [d newTemporalScalerWithDevice:dev compiler:comp]; if (!fx) { printf("%s: refused\n", C->name); continue; }
        double s[24] = { 0 };
        for (int i = 0; i < n; i++) { @autoreleasepool {
            F *f = &fr[i]; int j = i & 1; id<MTLCommandBuffer> cb = [q commandBuffer]; id<MTLBlitCommandEncoder> be = [cb blitCommandEncoder];
            for (int k = 0; k < KINDS; k++) { if (!in[k][j]) continue; T *t = &f->t[k]; size_t len = (size_t)t->w * t->h * t->texel; if (t->off + len > data[i].length) { fprintf(stderr, "frame %d is cut off\n", i); return 1; }
                id<MTLBuffer> up = [dev newBufferWithBytes:(const char *)data[i].bytes + t->off length:len options:0];
                [be copyFromBuffer:up sourceOffset:0 sourceBytesPerRow:t->w * t->texel sourceBytesPerImage:len sourceSize:MTLSizeMake(t->w, t->h, 1) toTexture:in[k][j] destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0) options:t->fmt == MTLPixelFormatDepth32Float_Stencil8 ? MTLBlitOptionDepthFromDepthStencil : MTLBlitOptionNone]; }
            [be endEncoding]; done(cb); id<MTLTexture> now = in[OUTPUT][j], before = in[OUTPUT][j ^ 1];
            if (!C->recorded) {
                now = out[j]; before = out[j ^ 1]; [al reset]; [cb4 beginCommandBufferWithAllocator:al];
                fx.colorTexture = in[COLOR][j]; fx.depthTexture = in[DEPTH][j]; fx.motionTexture = in[MOTION][j]; fx.outputTexture = now; if (C->mask) fx.reactiveMaskTexture = in[MASK][j];
                fx.preExposure = f->pre; fx.jitterOffsetX = f->jx * C->jx; fx.jitterOffsetY = f->jy * C->jy; fx.motionVectorScaleX = f->mx * C->mv; fx.motionVectorScaleY = f->my * C->mv; fx.reset = i == 0 || f->reset || C->reset; fx.depthReversed = (f->flags & 8) != 0;
                if (shrinks) { fx.inputContentWidth = f->cw; fx.inputContentHeight = f->ch; }
                [fx encodeToCommandBuffer:cb4]; [cb4 endCommandBuffer]; __block NSError *ge = nil; MTL4CommitOptions *co = [MTL4CommitOptions new]; [co addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { ge = fb.error; }];
                [q4 commit:&cb4 count:1 options:co]; [q4 signalEvent:ev value:++evv]; if (![ev waitUntilSignaledValue:evv timeoutMS:4000] || ge) { fprintf(stderr, "GPU error or timeout %s\n", ge.localizedDescription.UTF8String); exit(3); }
            }
            if (i >= n / 4 && i) {   // the first quarter fills the history
                U u = { f->jx, f->jy, fr[i - 1].jx, fr[i - 1].jy, f->mx, f->my, f->cw, f->ch, f->ow, f->oh, (f->flags & 8) != 0, hasmask };
                memset(sums.contents, 0, sums.length); cb = [q commandBuffer]; id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder]; [e setComputePipelineState:ks]; [e setBytes:&u length:sizeof u atIndex:0]; [e setBuffer:sums offset:0 atIndex:1];
                id<MTLTexture> all[] = { in[COLOR][j], in[COLOR][j ^ 1], in[DEPTH][j], in[DEPTH][j ^ 1], in[MOTION][j], hasmask ? in[MASK][j] : in[COLOR][j], now, before, in[OUTPUT][j] }; for (int k = 0; k < 9; k++) [e setTexture:all[k] atIndex:k];
                [e dispatchThreads:MTLSizeMake(f->ch, 1, 1) threadsPerThreadgroup:MTLSizeMake(8, 1, 1)]; [e endEncoding]; done(cb); for (int y = 0; y < f->ch; y++) for (int k = 0; k < 24; k++) s[k] += ((float *)sums.contents)[y * 24 + k];
            }
            if (outdir && i == n / 2) { save(now, [NSString stringWithFormat:@"%@/r%d.png", outdir, ci]); if (!ci) { save(in[COLOR][j], [outdir stringByAppendingString:@"/in.png"]); if (hasmask) save(in[MASK][j], [outdir stringByAppendingString:@"/mask.png"]); } }
        } }
        #define RMS(a) (s[(a) + 1] > 0 ? sqrt(s[a] / s[(a) + 1]) : 0)
        #define ECHO(a) (s[(a) + 1] > 0 ? 100 * s[a] / s[(a) + 1] : 0)
        printf("%d %-20s %7.2f %7.2f %7.2f %8.1f %8.1f %8.1f %7.2f %9.3f\n", ci, C->name, RMS(0), RMS(4), RMS(8), ECHO(2), ECHO(6), ECHO(10), RMS(12), s[23] / s[20]);
        if (C->recorded) printf("  moving %.1f %% of the pixels, fresh %.2f %% of them; mask > 0.5: %.2f %% of all pixels, 0.02..0.5: %.2f %%\n", 100 * s[19] / s[20], 100 * s[5] / fmax(s[1], 1), 100 * s[21] / s[20], 100 * s[22] / s[20]);
        fflush(stdout);
    }
} return 0; }
