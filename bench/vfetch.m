// SPDX-License-Identifier: LGPL-3.0-or-later
// vfetch: what a dynamic vertex stride costs on the GPU (research/overhead.md, idea "fixed vertex stride").
// D3D12 sets the vertex stride at draw time, so M4DX creates its pipelines with MTLBufferLayoutStrideDynamic
// (pipeline.rs). On Apple7/8 the compiler then can't assume that 32-bit attributes are aligned and reads them byte
// by byte: a float3 is one load with a fixed stride and twelve with a dynamic one (offline, metal-tt for
// applegpu_g14s). Apple9 and later don't do this, so only an Apple7/8 GPU can decide the idea.
//
// Part 1 (compile only) prints the size of the vertex code that the driver of this Mac makes, fixed and dynamic.
//   Offline values for Apple8: pos 140 / 278 bytes, full 224 / 656, packed 198 / 344.
// Part 2 draws the same meshes both ways:
//   layouts  pos     float3, 12 B (depth and shadow passes)
//            ue      float3, 12 B, plus a uint per instance (Unreal's static meshes)
//            full    float3 + float3 + float2 + uint, 36 B
//            packed  short4n + uchar4n + half2, 16 B
//   meshes   grid    1024 x 1024 vertices, indexed, very small triangles: triangle setup may be the limit
//            culled  the same grid outside the view: no triangle reaches a tile
//            unique  not indexed, three vertices per triangle: vertex work is the limit
// Every sample is one command buffer (GPUStartTime / GPUEndTime). The samples of a round run back to back behind a
// compute heater and are serialised with an event, whose wait sits in a command buffer of its own; the order is
// reversed every other round. The result is the ratio dynamic / fixed within a round, median over the rounds.
// Before that, every pair of arms draws its mesh at full size and the pictures must be equal.
//
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation -framework IOKit -framework CoreFoundation \
//          -lIOReport bench/vfetch.m -o vfetch
// Run:   vfetch [rounds, default 40]     (some seconds)
//        vfetch --code                   (part 1 only: no command queue, no GPU work)
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <mach-o/loader.h>
#include <stdlib.h>

static NSString *kShaders = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct Pos    { float3 p [[attribute(0)]]; };
struct Ue     { float3 p [[attribute(0)]]; uint i [[attribute(1)]]; };
struct Full   { float3 p [[attribute(0)]]; float3 n [[attribute(1)]]; float2 t [[attribute(2)]]; uint i [[attribute(3)]]; };
struct Packed { float4 p [[attribute(0)]]; float4 n [[attribute(1)]]; float2 t [[attribute(2)]]; };
static float4 xf(constant float4x4 &m, float3 p) {
    return fma(m[0], float4(p.x), fma(m[1], float4(p.y), fma(m[2], float4(p.z), m[3])));
}
vertex float4 v_pos(Pos v [[stage_in]], constant float4x4 &m [[buffer(0)]]) { return xf(m, v.p); }
vertex float4 v_ue(Ue v [[stage_in]], constant float4x4 *m [[buffer(0)]]) { return xf(m[v.i], v.p); }
vertex float4 v_full(Full v [[stage_in]], constant float4x4 &m [[buffer(0)]]) {
    return xf(m, fma(float3(1e-9f), v.n + v.t.xyx + float(v.i), v.p));
}
vertex float4 v_packed(Packed v [[stage_in]], constant float4x4 &m [[buffer(0)]]) {
    return xf(m, fma(float3(1e-9f), v.n.xyz + v.t.xyx, v.p.xyz));
}
fragment float4 f_id(uint t [[primitive_id]]) {
    return float4(float(t & 255), float((t >> 8) & 255), float((t >> 16) & 255), 255) / 255;
}
kernel void heat(device float4 *b [[buffer(0)]], uint i [[thread_position_in_grid]]) {
    float4 x = b[i];
    for (int k = 0; k < 400; k++) x = fma(x, 1.0001f, 0.5f);
    b[i] = x;
}
)MSL";

enum { SIDE = 1024, SLOT = 6, LAYOUTS = 4, MESHES = 3, ARMS = LAYOUTS * MESHES * 2, DRAWS = 3, MAXR = 512 };
enum { GRID, CULLED, UNIQUE };
static const char *kMesh[MESHES] = { "grid", "culled", "unique" };
static const NSUInteger kGridIndices = (SIDE - 1) * (SIDE - 1) * 6, kUnique = 3 * 512 * 1024;
typedef struct { const char *name; int stride, n; MTLVertexFormat fmt[4]; int off[4]; } Layout;
static const Layout kLayout[LAYOUTS] = {
    { "pos", 12, 1, { MTLVertexFormatFloat3 }, { 0 } },
    { "ue", 12, 1, { MTLVertexFormatFloat3 }, { 0 } },
    { "full", 36, 4, { MTLVertexFormatFloat3, MTLVertexFormatFloat3, MTLVertexFormatFloat2, MTLVertexFormatUInt }, { 0, 12, 24, 32 } },
    { "packed", 16, 3, { MTLVertexFormatShort4Normalized, MTLVertexFormatUChar4Normalized, MTLVertexFormatHalf2 }, { 0, 8, 12 } },
};

static id<MTLDevice> D;
static id<MTLCommandQueue> Q;
static id<MTLLibrary> LIB;
static id<MTLTexture> RT;
static id<MTLBuffer> IB, INST, VB[LAYOUTS][2];          // [layout][unique]
static id<MTLRenderPipelineState> PSO[LAYOUTS][2][2];   // [layout][dynamic][with the checking pixel shader]
static id<MTLEvent> EV;
static uint64_t EVV;

static void die(const char *what, NSError *e) { fprintf(stderr, "%s: %s\n", what, e.localizedDescription.UTF8String ?: ""); exit(1); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }

static MTLRenderPipelineDescriptor *descriptor(int l, int dynamic, int check) {
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [LIB newFunctionWithName:[NSString stringWithFormat:@"v_%s", kLayout[l].name]];
    if (check) d.fragmentFunction = [LIB newFunctionWithName:@"f_id"];
    d.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
    MTLVertexDescriptor *v = [MTLVertexDescriptor new];
    for (int i = 0; i < kLayout[l].n; i++) {
        v.attributes[i].format = kLayout[l].fmt[i]; v.attributes[i].offset = kLayout[l].off[i]; v.attributes[i].bufferIndex = SLOT;
    }
    v.layouts[SLOT].stride = dynamic ? MTLBufferLayoutStrideDynamic : kLayout[l].stride;
    if (l == 1) {
        v.attributes[1].format = MTLVertexFormatUInt; v.attributes[1].bufferIndex = SLOT + 1;
        v.layouts[SLOT + 1].stride = dynamic ? MTLBufferLayoutStrideDynamic : 4;
        v.layouts[SLOT + 1].stepFunction = MTLVertexStepFunctionPerInstance;
    }
    d.vertexDescriptor = v;
    return d;
}

// Bytes of vertex machine code in a serialised binary archive: the GPU object with a __vertex metadata section.
static uint64_t vertexCode(NSData *file) {
    const uint8_t *p = file.bytes; size_t n = file.length;
    for (size_t o = 0; o + sizeof(struct mach_header_64) < n; o++) {
        struct mach_header_64 h; memcpy(&h, p + o, sizeof h);
        if (h.magic != MH_MAGIC_64 || h.ncmds > 64 || o + sizeof h + h.sizeofcmds > n) continue;
        uint64_t text = 0; int vertex = 0; size_t c = o + sizeof h, end = c + h.sizeofcmds;
        for (uint32_t i = 0; i < h.ncmds && c + sizeof(struct load_command) <= end; i++) {
            struct load_command lc; memcpy(&lc, p + c, sizeof lc);
            if (lc.cmdsize < sizeof lc) break;
            struct segment_command_64 sg;
            if (lc.cmd == LC_SEGMENT_64 && c + sizeof sg <= end) {
                memcpy(&sg, p + c, sizeof sg);
                for (uint32_t k = 0; k < sg.nsects && c + sizeof sg + (k + 1) * sizeof(struct section_64) <= end; k++) {
                    struct section_64 s; memcpy(&s, p + c + sizeof sg + k * sizeof s, sizeof s);
                    if (!strncmp(s.segname, "__TEXT", 16) && !strncmp(s.sectname, "__text", 16)) text = s.size;
                    if (!strncmp(s.segname, "__GPU_METADATA", 16) && !strncmp(s.sectname, "__vertex", 16)) vertex = 1;
                }
            }
            c += lc.cmdsize;
        }
        if (vertex && text) return text;
    }
    return 0;
}

static uint64_t codeSize(int l, int dynamic) {
    NSError *e = nil;
    id<MTLBinaryArchive> a = [D newBinaryArchiveWithDescriptor:[MTLBinaryArchiveDescriptor new] error:&e];
    if (!a || ![a addRenderPipelineFunctionsWithDescriptor:descriptor(l, dynamic, 0) error:&e]) die("binary archive", e);
    NSURL *u = [NSURL fileURLWithPath:[NSTemporaryDirectory() stringByAppendingPathComponent:NSUUID.UUID.UUIDString]];
    if (![a serializeToURL:u error:&e]) die("serialize", e);
    NSData *f = [NSData dataWithContentsOfURL:u];
    [NSFileManager.defaultManager removeItemAtURL:u error:nil];
    return vertexCode(f);
}

static void putVertex(char *p, int l, float x, float y) {
    if (l == 3) {
        int16_t v[4] = { (int16_t)(x * 32767), (int16_t)(y * 32767), 16383, 32767 };
        memcpy(p, v, 8); memset(p + 8, 64, 8);
    } else {
        float v[3] = { x, y, 0.5f };
        memcpy(p, v, 12);
        if (l == 2) memset(p + 12, 0, 24);
    }
}

static void makeBuffers(void) {
    IB = [D newBufferWithLength:kGridIndices * 4 options:MTLResourceStorageModeShared];
    uint32_t *ix = IB.contents;
    for (uint32_t y = 0; y < SIDE - 1; y++) for (uint32_t x = 0; x < SIDE - 1; x++, ix += 6) {
        uint32_t a = y * SIDE + x, q[6] = { a, a + 1, a + SIDE, a + 1, a + SIDE + 1, a + SIDE };
        memcpy(ix, q, sizeof q);
    }
    INST = [D newBufferWithLength:64 options:MTLResourceStorageModeShared];
    memset(INST.contents, 0, 64);
    // Private vertex buffers, filled by a copy, as a game's meshes are.
    id<MTLCommandBuffer> cb = [Q commandBuffer];
    id<MTLBlitCommandEncoder> bl = [cb blitCommandEncoder];
    for (int l = 0; l < LAYOUTS; l++) for (int u = 0; u < 2; u++) {
        NSUInteger n = u ? kUnique : SIDE * SIDE, bytes = n * kLayout[l].stride;
        id<MTLBuffer> s = [D newBufferWithLength:bytes options:MTLResourceStorageModeShared];
        char *p = s.contents;
        for (NSUInteger i = 0; i < n; i++, p += kLayout[l].stride) {
            uint32_t k = u ? ((const uint32_t *)IB.contents)[i] : (uint32_t)i;
            putVertex(p, l, (k % SIDE) / (float)SIDE, (k / SIDE) / (float)SIDE);
        }
        VB[l][u] = [D newBufferWithLength:bytes options:MTLResourceStorageModePrivate];
        [bl copyFromBuffer:s sourceOffset:0 toBuffer:VB[l][u] destinationOffset:0 size:bytes];
    }
    [bl endEncoding]; [cb commit]; [cb waitUntilCompleted];
    if (cb.error) die("upload", cb.error);
}

static id<MTLRenderCommandEncoder> beginPass(id<MTLCommandBuffer> cb, MTLStoreAction store) {
    MTLRenderPassDescriptor *p = [MTLRenderPassDescriptor new];
    p.colorAttachments[0].texture = RT;
    p.colorAttachments[0].loadAction = MTLLoadActionClear;
    p.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
    p.colorAttachments[0].storeAction = store;
    return [cb renderCommandEncoderWithDescriptor:p];
}

// The mesh spans [0, 1] x [0, 1]; `scale` is its size in clip space, centred, or moved out of the view.
static void draw(id<MTLRenderCommandEncoder> e, int l, int dynamic, int mesh, int check, float scale) {
    float at = mesh == CULLED ? 4 : -scale / 2;
    float m[16] = { scale, 0, 0, 0, 0, scale, 0, 0, 0, 0, 1, 0, at, at, 0, 1 };
    id<MTLBuffer> vb = VB[l][mesh == UNIQUE];
    [e setRenderPipelineState:PSO[l][dynamic][check]];
    [e setVertexBytes:m length:sizeof m atIndex:0];
    if (dynamic) {
        [e setVertexBuffer:vb offset:0 attributeStride:kLayout[l].stride atIndex:SLOT];
        if (l == 1) [e setVertexBuffer:INST offset:0 attributeStride:4 atIndex:SLOT + 1];
    } else {
        [e setVertexBuffer:vb offset:0 atIndex:SLOT];
        if (l == 1) [e setVertexBuffer:INST offset:0 atIndex:SLOT + 1];
    }
    if (mesh == UNIQUE) [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:kUnique];
    else [e drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:kGridIndices indexType:MTLIndexTypeUInt32 indexBuffer:IB indexBufferOffset:0];
}

// Both strides must give the same picture (each triangle in its own colour).
static void checkPictures(void) {
    enum { BYTES = SIDE * SIDE * 4 };
    id<MTLBuffer> rb[2] = { [D newBufferWithLength:BYTES options:MTLResourceStorageModeShared], [D newBufferWithLength:BYTES options:MTLResourceStorageModeShared] };
    for (int l = 0; l < LAYOUTS; l++) for (int mesh = 0; mesh < MESHES; mesh++) {
        for (int d = 0; d < 2; d++) {
            id<MTLCommandBuffer> cb = [Q commandBuffer];
            id<MTLRenderCommandEncoder> e = beginPass(cb, MTLStoreActionStore);
            draw(e, l, d, mesh, 1, 1.9f);
            [e endEncoding];
            id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
            [b copyFromTexture:RT sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(SIDE, SIDE, 1)
                      toBuffer:rb[d] destinationOffset:0 destinationBytesPerRow:SIDE * 4 destinationBytesPerImage:BYTES];
            [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
            if (cb.error) die("picture check", cb.error);
        }
        long covered = 0, differ = 0;
        const uint32_t *a = rb[0].contents, *b = rb[1].contents;
        for (int i = 0; i < SIDE * SIDE; i++) { covered += a[i] != 0; differ += a[i] != b[i]; }
        if (differ || (mesh == CULLED ? covered != 0 : covered < 100000)) {
            fprintf(stderr, "picture check failed: %s %s, %ld pixels covered, %ld differ\n", kLayout[l].name, kMesh[mesh], covered, differ);
            exit(2);
        }
    }
}

int main(int argc, char **argv) { @autoreleasepool {
    int codeOnly = argc > 1 && !strcmp(argv[1], "--code"), rounds = argc > 1 && !codeOnly ? atoi(argv[1]) : 40;
    if (rounds < 1 || rounds > MAXR) rounds = 40;
    NSError *e = nil;
    D = MTLCreateSystemDefaultDevice();
    MTLCompileOptions *o = [MTLCompileOptions new];
    o.mathMode = MTLMathModeSafe;   // both variants must compute the same positions
    LIB = [D newLibraryWithSource:kShaders options:o error:&e];
    if (!LIB) die("shaders", e);
    printf("# %s (%s), macOS %s\n", D.name.UTF8String, D.architecture.name.UTF8String, NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String);
    for (int l = 0; l < LAYOUTS; l++)
        printf("code,%s,%llu,%llu\n", kLayout[l].name, codeSize(l, 0), codeSize(l, 1));
    if (codeOnly) return 0;

    Q = [D newCommandQueue]; EV = [D newEvent];
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:SIDE height:SIDE mipmapped:NO];
    td.usage = MTLTextureUsageRenderTarget; td.storageMode = MTLStorageModePrivate;
    RT = [D newTextureWithDescriptor:td];
    for (int l = 0; l < LAYOUTS; l++) for (int d = 0; d < 2; d++) for (int c = 0; c < 2; c++) {
        PSO[l][d][c] = [D newRenderPipelineStateWithDescriptor:descriptor(l, d, c) error:&e];
        if (!PSO[l][d][c]) die("pipeline", e);
    }
    id<MTLComputePipelineState> heat = [D newComputePipelineStateWithFunction:[LIB newFunctionWithName:@"heat"] error:&e];
    if (!heat) die("heater", e);
    id<MTLBuffer> hb = [D newBufferWithLength:16 << 20 options:MTLResourceStorageModePrivate];
    makeBuffers();
    checkPictures();

    static gpuf gf; int haveGF = gpuf_open(&gf);
    CFDictionaryRef s0 = NULL;
    static double us[ARMS][MAXR];
    for (int r = -3; r < rounds; r++) { @autoreleasepool {   // three rounds to warm up
        if (r == 0 && haveGF) s0 = gpuf_sample(&gf);
        id<MTLCommandBuffer> w = [Q commandBuffer], cb[ARMS];
        id<MTLComputeCommandEncoder> ce = [w computeCommandEncoder];
        [ce setComputePipelineState:heat]; [ce setBuffer:hb offset:0 atIndex:0];
        for (int k = 0; k < 12; k++) [ce dispatchThreads:MTLSizeMake(1 << 20, 1, 1) threadsPerThreadgroup:MTLSizeMake(512, 1, 1)];
        [ce endEncoding]; [w encodeSignalEvent:EV value:++EVV]; [w commit];
        for (int j = 0; j < ARMS; j++) {
            int a = r & 1 ? ARMS - 1 - j : j;
            id<MTLCommandBuffer> gate = [Q commandBuffer];
            [gate encodeWaitForEvent:EV value:EVV]; [gate commit];
            cb[a] = [Q commandBuffer];
            id<MTLRenderCommandEncoder> en = beginPass(cb[a], MTLStoreActionDontCare);
            for (int k = 0; k < DRAWS; k++) draw(en, a / (MESHES * 2), a & 1, a / 2 % MESHES, 0, 0.05f);
            [en endEncoding]; [cb[a] encodeSignalEvent:EV value:++EVV]; [cb[a] commit];
        }
        for (int a = 0; a < ARMS; a++) {
            [cb[a] waitUntilCompleted];
            if (cb[a].error) die("sample", cb[a].error);
            if (r >= 0) us[a][r] = (cb[a].GPUEndTime - cb[a].GPUStartTime) * 1e6;
        }
    } }
    if (s0) {
        CFDictionaryRef s1 = gpuf_sample(&gf);
        gpuf_delta d; double active, mhz, top;
        gpuf_diff(s0, s1, &d); gpuf_stats(&gf, &d, &active, &mhz, &top);
        printf("# GPU clock %.0f MHz, %.0f %% of the time at its highest state\n", mhz, top * 100);
        CFRelease(s0); CFRelease(s1);
    }
    printf("# %d rounds, pictures equal. ns are per vertex of the mesh\nlayout,mesh,fixed_us,dynamic_us,fixed_ns,dynamic_ns,ratio,ratio_q1,ratio_q3\n", rounds);
    for (int l = 0; l < LAYOUTS; l++) for (int mesh = 0; mesh < MESHES; mesh++) {
        double *f = us[(l * MESHES + mesh) * 2], *d = f + MAXR, q[MAXR], n = DRAWS * (mesh == UNIQUE ? (double)kUnique : SIDE * SIDE);
        for (int r = 0; r < rounds; r++) q[r] = d[r] / f[r];
        qsort(q, rounds, sizeof *q, cmpd); qsort(f, rounds, sizeof *f, cmpd); qsort(d, rounds, sizeof *d, cmpd);
        printf("%s,%s,%.1f,%.1f,%.3f,%.3f,%.3f,%.3f,%.3f\n", kLayout[l].name, kMesh[mesh], f[rounds / 2], d[rounds / 2],
               f[rounds / 2] * 1e3 / n, d[rounds / 2] * 1e3 / n, q[rounds / 2], q[rounds / 4], q[rounds * 3 / 4]);
    }
    return 0;
} }
