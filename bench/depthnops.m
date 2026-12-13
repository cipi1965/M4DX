// SPDX-License-Identifier: LGPL-3.0-or-later
// depthnops: what does a side-effect-free pixel shader cost in a depth-only pass (no colour attachments)?
// HZD's shadow cascades and depth prepass draw most opaque geometry with a PS that only writes SV_Target0 = 1
// while no render target is bound (research/hzd_speed.md). M4DX_DEPTH_ONLY_NO_PS builds those pipelines without a
// fragment function. This bench times the same depth-only pass three ways:
//   ps    fragment function returning float4(1) (the HZD shape: an output with no attachment)
//   nops  no fragment function (fragmentFunction = nil)
//   disc  fragment function with a data-dependent discard_fragment (alpha test; must keep its PS)
// Scene: a WxW depth target (Depth32Float, or Depth16Unorm with --d16), N draws of a G x G grid of quads at random
// depths covering random rectangles (~--cover full-target equivalents of area in total), depth test Less + write.
// Method: per sample one command buffer with one pass, preceded by ~--heat ms of ALU on the same queue so the clock
// stays up; ABBA..-style rotation per round; median per arm per round; GPU time from GPUStartTime/GPUEndTime of the
// pass's command buffer. Correctness: the depth planes of the ps and nops arms are read back and must be identical.
//
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          bench/depthnops.m -o depthnops
// Run:   depthnops [--size 2048] [--draws 300] [--grid 8] [--cover 3] [--rounds 7] [--reps 9] [--heat 2] [--d16]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static NSString *const kSrc = @
"#include <metal_stdlib>\n"
"using namespace metal;\n"
"struct VI { float2 pos [[attribute(0)]]; };\n"
"struct D { float4 rect; float z; float pad0, pad1, pad2; };\n"
"struct VO { float4 pos [[position]]; float2 uv; };\n"
"vertex VO vs(VI in [[stage_in]], constant D *d [[buffer(1)]], uint iid [[instance_id]]) {\n"
"  D q = d[iid]; VO o; float2 p = q.rect.xy + in.pos * q.rect.zw;\n"
"  o.pos = float4(p * 2 - 1, q.z, 1); o.uv = in.pos; return o; }\n"
"fragment float4 fs_one(VO in [[stage_in]]) { return float4(1); }\n"
"fragment float4 fs_disc(VO in [[stage_in]]) {\n"
"  if (fract(in.uv.x * 7.0 + in.uv.y * 3.0) < 0.05) discard_fragment(); return float4(1); }\n"
"kernel void heat(device float *b [[buffer(0)]], constant uint &n [[buffer(1)]], uint i [[thread_position_in_grid]]) {\n"
"  float x = float(i) * 1e-6; for (uint k = 0; k < n; k++) x = fma(x, 1.0001, 0.5); b[i & 1023] = x; }\n";

static int argi(int argc, char **argv, const char *k, int d) {
    for (int i = 1; i + 1 < argc; i++) if (!strcmp(argv[i], k)) return atoi(argv[i + 1]);
    return d;
}
static double argf(int argc, char **argv, const char *k, double d) {
    for (int i = 1; i + 1 < argc; i++) if (!strcmp(argv[i], k)) return atof(argv[i + 1]);
    return d;
}
static int has(int argc, char **argv, const char *k) {
    for (int i = 1; i < argc; i++) if (!strcmp(argv[i], k)) return 1;
    return 0;
}
static int cmpd(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}
static double median(double *v, int n) {
    qsort(v, n, sizeof(double), cmpd);
    return n % 2 ? v[n / 2] : 0.5 * (v[n / 2 - 1] + v[n / 2]);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int W = argi(argc, argv, "--size", 2048), N = argi(argc, argv, "--draws", 300), G = argi(argc, argv, "--grid", 8);
        double cover = argf(argc, argv, "--cover", 3.0), heatMs = argf(argc, argv, "--heat", 2.0);
        int rounds = argi(argc, argv, "--rounds", 7), reps = argi(argc, argv, "--reps", 9), d16 = has(argc, argv, "--d16");
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kSrc options:nil error:&err];
        if (!lib) { fprintf(stderr, "library: %s\n", err.description.UTF8String); return 1; }
        MTLPixelFormat df = d16 ? MTLPixelFormatDepth16Unorm : MTLPixelFormatDepth32Float;

        MTLVertexDescriptor *vd = [MTLVertexDescriptor vertexDescriptor];
        vd.attributes[0].format = MTLVertexFormatFloat2; vd.attributes[0].offset = 0; vd.attributes[0].bufferIndex = 0;
        vd.layouts[0].stride = 8;
        NSMutableArray<id<MTLRenderPipelineState>> *pso = [NSMutableArray array];
        const char *names[3] = {"ps", "nops", "disc"};
        for (int a = 0; a < 3; a++) {
            MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
            pd.vertexFunction = [lib newFunctionWithName:@"vs"];
            pd.fragmentFunction = a == 1 ? nil : [lib newFunctionWithName:a == 0 ? @"fs_one" : @"fs_disc"];
            pd.vertexDescriptor = vd;
            pd.depthAttachmentPixelFormat = df;
            id<MTLRenderPipelineState> ps_ = [dev newRenderPipelineStateWithDescriptor:pd error:&err];
            if (!ps_) { fprintf(stderr, "pso %s: %s\n", names[a], err.description.UTF8String); return 1; }
            [pso addObject:ps_];
        }
        MTLDepthStencilDescriptor *dsd = [MTLDepthStencilDescriptor new];
        dsd.depthCompareFunction = MTLCompareFunctionLess; dsd.depthWriteEnabled = YES;
        id<MTLDepthStencilState> dss = [dev newDepthStencilStateWithDescriptor:dsd];

        // Grid mesh G x G quads over [0,1]^2, indexed.
        int nv = (G + 1) * (G + 1), ni = G * G * 6;
        float *v = malloc(nv * 8); uint32_t *ix = malloc(ni * 4);
        for (int y = 0; y <= G; y++) for (int x = 0; x <= G; x++) { v[2 * (y * (G + 1) + x)] = (float)x / G; v[2 * (y * (G + 1) + x) + 1] = (float)y / G; }
        for (int y = 0, k = 0; y < G; y++) for (int x = 0; x < G; x++) {
            uint32_t a0 = y * (G + 1) + x, a1 = a0 + 1, b0 = a0 + G + 1, b1 = b0 + 1;
            ix[k++] = a0; ix[k++] = a1; ix[k++] = b0; ix[k++] = a1; ix[k++] = b1; ix[k++] = b0;
        }
        id<MTLBuffer> vb = [dev newBufferWithBytes:v length:nv * 8 options:MTLResourceStorageModeShared];
        id<MTLBuffer> ib = [dev newBufferWithBytes:ix length:ni * 4 options:MTLResourceStorageModeShared];
        // Draw rects: area per draw = cover / N of the target, random position and depth (fixed seed).
        float *dd = calloc(N * 8, 4);
        srand48(12345);
        double side = sqrt(cover / N);
        if (side > 1) side = 1;
        for (int i = 0; i < N; i++) {
            float w = side * (0.6 + 0.8 * drand48()), h = side * side / w;
            if (h > 1) h = 1;
            dd[8 * i] = drand48() * (1 - w); dd[8 * i + 1] = drand48() * (1 - h); dd[8 * i + 2] = w; dd[8 * i + 3] = h;
            dd[8 * i + 4] = 0.05 + 0.9 * drand48();
        }
        id<MTLBuffer> db = [dev newBufferWithBytes:dd length:N * 32 options:MTLResourceStorageModeShared];

        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:df width:W height:W mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget; td.storageMode = MTLStorageModePrivate;
        id<MTLTexture> depth = [dev newTextureWithDescriptor:td];
        id<MTLComputePipelineState> heat = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"heat"] error:&err];
        id<MTLBuffer> hb = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
        id<MTLCommandQueue> q = [dev newCommandQueue];

        // Calibrate the heat loop to ~heatMs.
        uint32_t hn = 2000;
        for (int it = 0; it < 6 && heatMs > 0; it++) {
            id<MTLCommandBuffer> cb = [q commandBuffer];
            id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
            [ce setComputePipelineState:heat]; [ce setBuffer:hb offset:0 atIndex:0]; [ce setBytes:&hn length:4 atIndex:1];
            [ce dispatchThreads:MTLSizeMake(65536, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
            [ce endEncoding]; [cb commit]; [cb waitUntilCompleted];
            double ms = (cb.GPUEndTime - cb.GPUStartTime) * 1e3;
            if (ms > 0) hn = (uint32_t)(hn * heatMs / ms);
            if (hn < 100) hn = 100;
        }

        double (^run)(int) = ^double(int a) {
            if (heatMs > 0) {
                id<MTLCommandBuffer> hcb = [q commandBuffer];
                id<MTLComputeCommandEncoder> ce = [hcb computeCommandEncoder];
                [ce setComputePipelineState:heat]; [ce setBuffer:hb offset:0 atIndex:0]; [ce setBytes:&hn length:4 atIndex:1];
                [ce dispatchThreads:MTLSizeMake(65536, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
                [ce endEncoding]; [hcb commit];
            }
            id<MTLCommandBuffer> cb = [q commandBuffer];
            MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
            rp.depthAttachment.texture = depth; rp.depthAttachment.loadAction = MTLLoadActionClear;
            rp.depthAttachment.clearDepth = 1.0; rp.depthAttachment.storeAction = MTLStoreActionStore;
            id<MTLRenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:rp];
            [re setRenderPipelineState:pso[a]]; [re setDepthStencilState:dss];
            [re setVertexBuffer:vb offset:0 atIndex:0];
            for (int i = 0; i < N; i++) {
                [re setVertexBuffer:db offset:i * 32 atIndex:1];
                [re drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:ni indexType:MTLIndexTypeUInt32 indexBuffer:ib indexBufferOffset:0];
            }
            [re endEncoding]; [cb commit]; [cb waitUntilCompleted];
            return (cb.GPUEndTime - cb.GPUStartTime) * 1e6;
        };

        // Correctness: ps and nops must give the same depth plane.
        uint64_t hash[2];
        for (int a = 0; a < 2; a++) {
            run(a);
            size_t bpp = d16 ? 2 : 4, bytes = (size_t)W * W * bpp;
            id<MTLBuffer> rb = [dev newBufferWithLength:bytes options:MTLResourceStorageModeShared];
            id<MTLCommandBuffer> cb = [q commandBuffer];
            id<MTLBlitCommandEncoder> be = [cb blitCommandEncoder];
            [be copyFromTexture:depth sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, W, 1)
                       toBuffer:rb destinationOffset:0 destinationBytesPerRow:W * bpp destinationBytesPerImage:bytes];
            [be endEncoding]; [cb commit]; [cb waitUntilCompleted];
            uint64_t h = 1469598103934665603ull; const uint8_t *p = rb.contents;
            for (size_t i = 0; i < bytes; i++) { h ^= p[i]; h *= 1099511628211ull; }
            hash[a] = h;
        }
        fprintf(stderr, "depth hash ps %016llx nops %016llx: %s\n", hash[0], hash[1], hash[0] == hash[1] ? "same" : "DIFFERENT");

        for (int a = 0; a < 3; a++) for (int i = 0; i < 3; i++) run(a);   // warm-up
        printf("case,size,draws,cover,d16,round,ps_us,nops_us,disc_us\n");
        double *acc[3]; for (int a = 0; a < 3; a++) acc[a] = calloc(rounds, sizeof(double));
        for (int r = 0; r < rounds; r++) {
            double s[3][64]; int n[3] = {0, 0, 0};
            int order[6] = {0, 1, 2, 2, 1, 0};
            for (int k = 0; k < reps; k++) for (int j = 0; j < 6; j++) {
                int a = order[(r & 1) ? 5 - j : j];
                if (n[a] < 64) s[a][n[a]++] = run(a);
            }
            for (int a = 0; a < 3; a++) acc[a][r] = median(s[a], n[a]);
            printf("R,%d,%d,%.2f,%d,%d,%.1f,%.1f,%.1f\n", W, N, cover, d16, r, acc[0][r], acc[1][r], acc[2][r]);
        }
        double m[3]; for (int a = 0; a < 3; a++) m[a] = median(acc[a], rounds);
        printf("S,%d,%d,%.2f,%d,median,%.1f,%.1f,%.1f\n", W, N, cover, d16, m[0], m[1], m[2]);
        fprintf(stderr, "%s %dx%d draws %d cover %.1f: ps %.1f us, nops %.1f us (%+.1f %%), disc %.1f us; hash %s\n",
                d16 ? "D16" : "D32", W, W, N, cover, m[0], m[1], 100 * (m[1] / m[0] - 1), m[2], hash[0] == hash[1] ? "same" : "DIFFERENT");
    }
    return 0;
}
