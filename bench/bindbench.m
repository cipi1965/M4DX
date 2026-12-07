// SPDX-License-Identifier: LGPL-3.0-or-later
// bindbench: GPU (and CPU encode) cost of per-draw resource binding and residency, classic Metal vs Metal 4
// (research/m3vm4_bind.md). N small draws (16x16 px quads, each with its own constants and one of 64 textures)
// onto a 1920x1080 RGBA8 target, with the binding done in different ways. Every arm draws the same image: each
// arm is checked against the others (hash of the target, covered-pixel count, one pixel against a CPU reference)
// before it is timed.
//
// Arms (c- = MTLCommandQueue + MTLRenderCommandEncoder, m- = MTL4CommandQueue + MTL4RenderCommandEncoder; both
// use the same classic-made MTLRenderPipelineState, the same heap-placed resources and the same shaders):
//   *-inst          1 draw, N instances (per-draw data and texture picked by instance_id): the floor
//   *-once          N draws, nothing rebound (data and texture picked by baseInstance)
//   *-once-idx      as -once with drawIndexedPrimitives
//   c-buf / m-buf   per-draw constants rebound: setVertexBuffer+setFragmentBuffer offset / table setAddress
//   m-buf-rebind    m-buf + setArgumentTable on every draw
//   c-tex / m-tex   per-draw texture rebound: setFragmentTexture / table setTexture(gpuResourceID)
//   *-buftex        both; m-buftex-rebind adds setArgumentTable per draw
//   c-bytes         setVertexBytes+setFragmentBytes of the 48-byte constants
//   m-ring          the MTL4 equivalent: memcpy into an upload ring + setAddress
//   MSC pattern: a top-level argument buffer (root signature) at buffer 2 per draw, uploaded per draw into a
//   ring; it points to a descriptor-table entry (IRDescriptorTableEntry with the texture's gpuResourceID), a
//   sampler-heap entry and the draw's CBV; heaps at buffers 0/1, vertex buffer at 6 with a dynamic stride.
//   Indexed draws.
//   m-msc           exactly M4DX's prepare_draw (src/unix/src/queue.rs, defaults): per draw setAddress of
//                   slots 0, 1, 2, 3, setAddress:attributeStride of the VB, setArgumentTable(V|F); everything
//                   resident through one queue residency set
//   m-msc-diet      M4DX_BIND_DIET=1: only slots 2/3 rewritten, table bound once
//   c-msc-heap      the classic equivalent (D3DMetal 3.0-like): root via setVertexBuffer/setFragmentBuffer
//                   offset, useHeap once per encoder
//   c-msc-use       same, useResource(texture) per draw (+ the buffers once)
//   c-msc-useall    same, useResources(all textures and buffers) once per encoder
//   c-msc-bytes     root via setVertexBytes/setFragmentBytes, useHeap once
//   c-msc-rs        root via buffer offsets, a residency set on the classic queue instead of useResource/useHeap
// Residency sweep (phase rs): the queue residency set holds the heap + ring (base, 2 allocations) plus 1k or 50k
// 16 KB buffers, 1k 4 MB buffers (4 GB) or 4 x 1 GB buffers; arms m-msc, m-msc-diet, m-once, c-msc-rs (the same
// set on the classic queue) and c-msc-heap (no set; control).
//
// Timing: every GPU sample is one command buffer (classic: MTLCommandBuffer GPUStartTime/GPUEndTime; MTL4:
// MTL4CommitFeedback) preceded by an ALU heater on the same queue (calibrated hot to --heat ms, lengthened to cover
// the CPU's encode time of a batch); heater and sample are serialised with an MTLSharedEvent (the sample never
// overlaps the heater), and all batches are chained through that event, so the GPU never idles between them (a
// batch's K samples are encoded first, then committed back to back, while the previous batch runs). A batch = K
// samples of one arm;
// a round = every arm once, the order reversed every other round (ABBA). GPU clock per batch from IOReport
// (bench/gpufreq.h), sampled when each batch's last sample completes.
// Build: LC_ALL=C clang -fobjc-arc -O2 -mmacosx-version-min=26.0 -framework Metal -framework Foundation \
//          -framework IOKit -framework CoreFoundation -lIOReport bench/bindbench.m -o bindbench
// Run:   bindbench [--phase main|rs|all] [--n 2000,20000] [--rounds 7] [--k 5] [--heat 1.0]
//        CSV rows on stdout ("row,..."), then a summary ("sum,..." per arm, "pair,..." per classic/MTL4 pair).
//        BIND_KEEPGOING=1 (debugging only): report failed correctness checks and go on instead of exiting.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include "gpufreq.h"
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdlib.h>

#define W 1920
#define H 1080
#define CELL 16
#define CXN (W / CELL)
#define CYN (H / CELL)
#define NCELL (CXN * CYN)
#define NT 64      // textures
#define TS 64      // texture size
#define NMAX 20000
#define DSTRIDE 256 // per-draw constants (D3D12 CBV alignment)
#define RSLOT 64    // ring bytes per draw
#define KMAX 8
#define RING_HDR 4096
#define RING_BYTES (RING_HDR + (size_t)2 * KMAX * NMAX * RSLOT)

typedef struct { float rect[4]; float color[4]; uint32_t tex, pad[3]; } DrawData;   // 48 bytes
typedef struct { uint64_t va, id, meta; } IREntry;                                  // IRDescriptorTableEntry
typedef struct { uint64_t srv, smp, cbv; } Root;                                    // top-level AB

static NSString *kSrc = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct DrawData { float4 rect; float4 color; uint tex; uint p0, p1, p2; };
struct VIn { float2 p [[attribute(0)]]; };
struct VOut { float4 pos [[position]]; uint iid [[flat]]; };
struct TexArr { array<texture2d<float>, 64> t; };
struct EntryT { ulong va; texture2d<float> tex; ulong meta; };
struct EntryS { ulong va; sampler smp; ulong meta; };
struct Root { constant EntryT *srv; constant EntryS *smp; constant DrawData *cbv; };
struct Slot { DrawData d; float4 pad[13]; };   // per-draw constants are 256 bytes apart (DSTRIDE)
constexpr sampler kS(coord::normalized, address::clamp_to_edge, filter::nearest);
static VOut place(float2 p, constant DrawData &d, uint iid) {
    VOut o; o.pos = float4(mix(d.rect.xy, d.rect.zw, p), 0.5, 1.0); o.iid = iid; return o;
}
static float4 shade(float4 pos, constant DrawData &d, texture2d<float> t, sampler s) {
    return d.color * t.sample(s, fract(pos.xy * (1.0 / 16.0)));
}
vertex VOut vs_a(VIn in [[stage_in]], uint iid [[instance_id]], constant Slot *data [[buffer(3)]]) { return place(in.p, data[iid].d, iid); }
fragment float4 fs_a(VOut in [[stage_in]], constant Slot *data [[buffer(3)]], constant TexArr &ta [[buffer(4)]]) {
    constant DrawData &d = data[in.iid].d; return shade(in.pos, d, ta.t[d.tex], kS);
}
vertex VOut vs_b(VIn in [[stage_in]], constant DrawData &d [[buffer(3)]]) { return place(in.p, d, 0); }
fragment float4 fs_b(VOut in [[stage_in]], constant DrawData &d [[buffer(3)]], constant TexArr &ta [[buffer(4)]]) {
    return shade(in.pos, d, ta.t[d.tex], kS);
}
fragment float4 fs_c(VOut in [[stage_in]], constant DrawData &d [[buffer(3)]], texture2d<float> t [[texture(0)]]) {
    return shade(in.pos, d, t, kS);
}
fragment float4 fs_d(VOut in [[stage_in]], constant Slot *data [[buffer(3)]], texture2d<float> t [[texture(0)]]) {
    return shade(in.pos, data[in.iid].d, t, kS);
}
vertex VOut vs_m(VIn in [[stage_in]], constant Root &r [[buffer(2)]]) { return place(in.p, *r.cbv, 0); }
fragment float4 fs_m(VOut in [[stage_in]], constant Root &r [[buffer(2)]]) { return shade(in.pos, *r.cbv, r.srv[0].tex, r.smp[0].smp); }
kernel void cs_heat(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid & 1023) * 1e-3f, y = 1.0f;
    for (uint i = 0; i < iters; i++) { x = fma(x, 1.000001f, 0.5f); y = fma(y, x, -0.25f); x = fract(x + y); }
    if (x == 12345.0f) out[tid & 1023] = y;
}
)MSL";

// ---------------------------------------------------------------- arms
enum { F_A, F_B, F_C, F_D, F_M, F_N };                // shader families (pipelines)
enum { Q_C, Q_CRS, Q_M };                             // classic queue, classic queue + residency set, MTL4 queue
enum {
    C_INST, M_INST, C_ONCE, M_ONCE, C_ONCE_IDX, M_ONCE_IDX, C_BUF, M_BUF, M_BUF_REBIND, C_TEX, M_TEX,
    C_BUFTEX, M_BUFTEX, M_BUFTEX_REBIND, C_BYTES, M_RING,
    C_MSC_HEAP, C_MSC_USE, C_MSC_USEALL, C_MSC_BYTES, C_MSC_RS, M_MSC, M_MSC_DIET, A_N
};
static const struct { const char *name; int q, fam; } kArm[A_N] = {
    { "c-inst", Q_C, F_A }, { "m-inst", Q_M, F_A }, { "c-once", Q_C, F_A }, { "m-once", Q_M, F_A },
    { "c-once-idx", Q_C, F_A }, { "m-once-idx", Q_M, F_A }, { "c-buf", Q_C, F_B }, { "m-buf", Q_M, F_B },
    { "m-buf-rebind", Q_M, F_B }, { "c-tex", Q_C, F_D }, { "m-tex", Q_M, F_D }, { "c-buftex", Q_C, F_C },
    { "m-buftex", Q_M, F_C }, { "m-buftex-rebind", Q_M, F_C }, { "c-bytes", Q_C, F_B }, { "m-ring", Q_M, F_B },
    { "c-msc-heap", Q_C, F_M }, { "c-msc-use", Q_C, F_M }, { "c-msc-useall", Q_C, F_M }, { "c-msc-bytes", Q_C, F_M },
    { "c-msc-rs", Q_CRS, F_M }, { "m-msc", Q_M, F_M }, { "m-msc-diet", Q_M, F_M },
};
// Classic / MTL4 pairs compared in the summary.
static const int kPairs[][2] = {
    { C_INST, M_INST }, { C_ONCE, M_ONCE }, { C_ONCE_IDX, M_ONCE_IDX }, { C_BUF, M_BUF }, { C_BUF, M_BUF_REBIND },
    { C_TEX, M_TEX }, { C_BUFTEX, M_BUFTEX }, { C_BUFTEX, M_BUFTEX_REBIND }, { C_BYTES, M_RING },
    { C_MSC_HEAP, M_MSC }, { C_MSC_USE, M_MSC }, { C_MSC_USEALL, M_MSC }, { C_MSC_BYTES, M_MSC }, { C_MSC_RS, M_MSC },
    { C_MSC_HEAP, M_MSC_DIET }, { C_MSC_RS, M_MSC_DIET },
};
static const int kRsArms[] = { M_MSC, C_MSC_RS, M_MSC_DIET, C_MSC_HEAP, M_ONCE };
static const struct { const char *name; int count; size_t bytes; } kRsCfg[] = {
    { "base", 0, 0 }, { "+1k*16KB", 1000, 16384 }, { "+50k*16KB", 50000, 16384 },
    { "+1k*4MB", 1000, 4u << 20 }, { "+4*1GB", 4, (size_t)1 << 30 },
};
enum { RS_N = sizeof kRsCfg / sizeof kRsCfg[0] };

// ---------------------------------------------------------------- state
static id<MTLDevice> D;
static id<MTLCommandQueue> Q3, Q3rs;
static id<MTL4CommandQueue> Q4;
static id<MTLResidencySet> RS;
static id<MTLSharedEvent> EV;
static uint64_t EVV;
static id<MTLHeap> HEAP;
static id<MTLTexture> RT, TEX[NT];
static id<MTLBuffer> VB, IB, DATA, SRV, SMP, TARR, RING, READBACK;
static id<MTLSamplerState> SAMP;
static id<MTLRenderPipelineState> PSO[F_N];
static id<MTLComputePipelineState> HEATP;
static id<MTL4ArgumentTable> TAB, TTAB, HTAB;
static id<MTL4CommandAllocator> ALLOC[2][KMAX][2];
static MTLRenderPassDescriptor *RP3;
static MTL4RenderPassDescriptor *RP4;
static DrawData *HDATA;     // CPU copy of DATA
static gpuf GF;
static int gHaveGF;
static uint32_t gHeatIters = 2000;
static int gRounds = 7, gK = 5;
static double gHeatMs = 1.0;
static double gNsPerTick;

static void die(const char *m, NSError *e) { fprintf(stderr, "FATAL: %s %s\n", m, e ? e.localizedDescription.UTF8String : ""); exit(1); }
static double now_us(void) { return mach_absolute_time() * gNsPerTick / 1000.0; }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double med(double *v, int n) {
    if (n <= 0) return 0;
    double *t = malloc(n * sizeof *t); memcpy(t, v, n * sizeof *t); qsort(t, n, sizeof *t, cmpd);
    double r = n & 1 ? t[n / 2] : 0.5 * (t[n / 2 - 1] + t[n / 2]); free(t); return r;
}
static int texOf(int i) { return (i * 7) % NT; }
static uint32_t hash32(uint32_t x) { x ^= x >> 16; x *= 0x7feb352d; x ^= x >> 15; x *= 0x846ca68b; x ^= x >> 16; return x; }

static void upload(id<MTLBuffer> dst, const void *src, size_t n) {
    id<MTLBuffer> st = [D newBufferWithBytes:src length:n options:MTLResourceStorageModeShared];
    id<MTLCommandBuffer> cb = [Q3 commandBuffer];
    id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
    [b copyFromBuffer:st sourceOffset:0 toBuffer:dst destinationOffset:0 size:n];
    [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
}

static void setup(void) {
    NSError *e = nil;
    D = MTLCreateSystemDefaultDevice();
    if (![D supportsFamily:MTLGPUFamilyMetal4]) die("no Metal 4", nil);
    Q3 = [D newCommandQueue]; Q3rs = [D newCommandQueue]; Q4 = [D newMTL4CommandQueue];
    EV = [D newSharedEvent];
    id<MTLLibrary> lib = [D newLibraryWithSource:kSrc options:nil error:&e]; if (!lib) die("library", e);

    // One private, untracked heap holds every resource the draws use (RT included).
    MTLTextureDescriptor *rtd = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:W height:H mipmapped:NO];
    rtd.usage = MTLTextureUsageRenderTarget; rtd.storageMode = MTLStorageModePrivate; rtd.hazardTrackingMode = MTLHazardTrackingModeUntracked;
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:TS height:TS mipmapped:NO];
    td.usage = MTLTextureUsageShaderRead; td.storageMode = MTLStorageModePrivate; td.hazardTrackingMode = MTLHazardTrackingModeUntracked;
    MTLResourceOptions bo = MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked;
    size_t bl[] = { 64, 64, (size_t)NMAX * DSTRIDE, NT * sizeof(IREntry), 256, NT * 8 };
    NSUInteger total = 0;
    MTLSizeAndAlign sa = [D heapTextureSizeAndAlignWithDescriptor:rtd]; total += sa.size + sa.align;
    sa = [D heapTextureSizeAndAlignWithDescriptor:td]; total += NT * (sa.size + sa.align);
    for (int i = 0; i < 6; i++) { sa = [D heapBufferSizeAndAlignWithLength:bl[i] options:bo]; total += sa.size + sa.align; }
    MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
    hd.size = total + (1 << 20); hd.storageMode = MTLStorageModePrivate; hd.hazardTrackingMode = MTLHazardTrackingModeUntracked;
    hd.type = MTLHeapTypeAutomatic;
    HEAP = [D newHeapWithDescriptor:hd]; if (!HEAP) die("heap", nil);
    RT = [HEAP newTextureWithDescriptor:rtd];
    for (int t = 0; t < NT; t++) TEX[t] = [HEAP newTextureWithDescriptor:td];
    VB = [HEAP newBufferWithLength:bl[0] options:bo]; IB = [HEAP newBufferWithLength:bl[1] options:bo];
    DATA = [HEAP newBufferWithLength:bl[2] options:bo]; SRV = [HEAP newBufferWithLength:bl[3] options:bo];
    SMP = [HEAP newBufferWithLength:bl[4] options:bo]; TARR = [HEAP newBufferWithLength:bl[5] options:bo];
    if (!RT || !VB || !IB || !DATA || !SRV || !SMP || !TARR) die("heap allocation", nil);
    for (int t = 0; t < NT; t++) if (!TEX[t]) die("heap texture", nil);
    RING = [D newBufferWithLength:RING_BYTES options:MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked];
    READBACK = [D newBufferWithLength:(size_t)W * H * 4 options:MTLResourceStorageModeShared];

    // Contents.
    uint8_t *px = malloc(TS * TS * 4);
    for (int t = 0; t < NT; t++) {
        for (int y = 0; y < TS; y++) for (int x = 0; x < TS; x++) {
            uint8_t *p = px + (y * TS + x) * 4;
            p[0] = (x * 4 + t * 3) & 255; p[1] = (y * 4 + t * 5) & 255; p[2] = (t * 37) & 255; p[3] = 255;
        }
        id<MTLBuffer> st = [D newBufferWithBytes:px length:TS * TS * 4 options:MTLResourceStorageModeShared];
        id<MTLCommandBuffer> cb = [Q3 commandBuffer];
        id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
        [b copyFromBuffer:st sourceOffset:0 sourceBytesPerRow:TS * 4 sourceBytesPerImage:TS * TS * 4 sourceSize:MTLSizeMake(TS, TS, 1)
                toTexture:TEX[t] destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
        [b endEncoding]; [cb commit]; [cb waitUntilCompleted];
    }
    free(px);
    float vb[12] = { 0, 0, 1, 0, 0, 1, 1, 0, 1, 1, 0, 1 };
    uint16_t ib[6] = { 0, 1, 2, 3, 4, 5 };
    upload(VB, vb, sizeof vb); upload(IB, ib, sizeof ib);
    HDATA = calloc(NMAX, DSTRIDE);
    for (int i = 0; i < NMAX; i++) {
        DrawData *d = (DrawData *)((uint8_t *)HDATA + (size_t)i * DSTRIDE);
        int c = i % NCELL, cx = c % CXN, cy = c / CXN;
        d->rect[0] = cx * CELL * 2.0f / W - 1; d->rect[1] = 1 - cy * CELL * 2.0f / H;
        d->rect[2] = (cx + 1) * CELL * 2.0f / W - 1; d->rect[3] = 1 - (cy + 1) * CELL * 2.0f / H;
        uint32_t h = hash32(i + 1);
        d->color[0] = 0.25f + 0.75f * ((h & 255) / 255.0f); d->color[1] = 0.25f + 0.75f * (((h >> 8) & 255) / 255.0f);
        d->color[2] = 0.25f + 0.75f * (((h >> 16) & 255) / 255.0f); d->color[3] = 1;
        d->tex = texOf(i);
    }
    upload(DATA, HDATA, (size_t)NMAX * DSTRIDE);
    MTLSamplerDescriptor *sd = [MTLSamplerDescriptor new];
    sd.minFilter = sd.magFilter = MTLSamplerMinMagFilterNearest;
    sd.sAddressMode = sd.tAddressMode = MTLSamplerAddressModeClampToEdge;
    sd.normalizedCoordinates = YES; sd.supportArgumentBuffers = YES;
    SAMP = [D newSamplerStateWithDescriptor:sd];
    IREntry srv[NT], smp = { 0, SAMP.gpuResourceID._impl, 0 };
    uint64_t tarr[NT];
    for (int t = 0; t < NT; t++) { srv[t] = (IREntry){ 0, TEX[t].gpuResourceID._impl, 0 }; tarr[t] = TEX[t].gpuResourceID._impl; }
    upload(SRV, srv, sizeof srv); upload(SMP, &smp, sizeof smp); upload(TARR, tarr, sizeof tarr);

    // Pipelines (classic-made, used by both APIs, as M4DX does). Vertex buffer at 6 with a dynamic stride.
    const char *fn[F_N][2] = { { "vs_a", "fs_a" }, { "vs_b", "fs_b" }, { "vs_b", "fs_c" }, { "vs_a", "fs_d" }, { "vs_m", "fs_m" } };
    for (int f = 0; f < F_N; f++) {
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.vertexFunction = [lib newFunctionWithName:@(fn[f][0])];
        pd.fragmentFunction = [lib newFunctionWithName:@(fn[f][1])];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        MTLVertexDescriptor *vd = [MTLVertexDescriptor new];
        vd.attributes[0].format = MTLVertexFormatFloat2; vd.attributes[0].offset = 0; vd.attributes[0].bufferIndex = 6;
        vd.layouts[6].stride = MTLBufferLayoutStrideDynamic; vd.layouts[6].stepFunction = MTLVertexStepFunctionPerVertex;
        pd.vertexDescriptor = vd;
        PSO[f] = [D newRenderPipelineStateWithDescriptor:pd error:&e]; if (!PSO[f]) die("pipeline", e);
    }
    HEATP = [D newComputePipelineStateWithFunction:[lib newFunctionWithName:@"cs_heat"] error:&e]; if (!HEATP) die("heat pipeline", e);

    // MTL4: M4DX's table (31 buffers, attribute strides, no textures); one with a texture slot; the heater's.
    MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new];
    atd.maxBufferBindCount = 31; atd.supportAttributeStrides = YES;
    TAB = [D newArgumentTableWithDescriptor:atd error:&e]; if (!TAB) die("table", e);
    atd.maxTextureBindCount = 1;
    TTAB = [D newArgumentTableWithDescriptor:atd error:&e]; if (!TTAB) die("table", e);
    MTL4ArgumentTableDescriptor *htd = [MTL4ArgumentTableDescriptor new]; htd.maxBufferBindCount = 2;
    HTAB = [D newArgumentTableWithDescriptor:htd error:&e]; if (!HTAB) die("table", e);
    [HTAB setAddress:RING.gpuAddress + 1024 atIndex:0]; [HTAB setAddress:RING.gpuAddress atIndex:1];
    for (int s = 0; s < 2; s++) for (int k = 0; k < KMAX; k++) for (int j = 0; j < 2; j++) ALLOC[s][k][j] = [D newCommandAllocator];

    MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new]; rd.initialCapacity = 64;
    RS = [D newResidencySetWithDescriptor:rd error:&e]; if (!RS) die("residency set", e);
    [RS addAllocation:HEAP]; [RS addAllocation:RING]; [RS commit]; [RS requestResidency];
    [Q4 addResidencySet:RS]; [Q3rs addResidencySet:RS];

    RP3 = [MTLRenderPassDescriptor new];
    RP3.colorAttachments[0].texture = RT; RP3.colorAttachments[0].loadAction = MTLLoadActionClear;
    RP3.colorAttachments[0].storeAction = MTLStoreActionStore; RP3.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
    RP4 = [MTL4RenderPassDescriptor new];
    RP4.colorAttachments[0].texture = RT; RP4.colorAttachments[0].loadAction = MTLLoadActionClear;
    RP4.colorAttachments[0].storeAction = MTLStoreActionStore; RP4.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
    RP4.renderTargetWidth = W; RP4.renderTargetHeight = H;
}

// ---------------------------------------------------------------- encoding
static inline Root rootOf(int i) {
    return (Root){ SRV.gpuAddress + (uint64_t)texOf(i) * sizeof(IREntry), SMP.gpuAddress, DATA.gpuAddress + (uint64_t)i * DSTRIDE };
}

// Encodes one sample (render pass with N draws) of a classic arm. ring: CPU/GPU offset of this sample's ring region.
static void encodeClassic(id<MTLCommandBuffer> cb, int arm, int N, size_t ring) {
    id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:RP3];
    [e setRenderPipelineState:PSO[kArm[arm].fam]];
    [e setVertexBuffer:VB offset:0 attributeStride:8 atIndex:6];
    const MTLRenderStages VF = MTLRenderStageVertex | MTLRenderStageFragment;
    uint8_t *rc = (uint8_t *)RING.contents + ring;
    switch (arm) {
    case C_INST: case C_ONCE: case C_ONCE_IDX:
        [e setVertexBuffer:DATA offset:0 atIndex:3]; [e setFragmentBuffer:DATA offset:0 atIndex:3];
        [e setFragmentBuffer:TARR offset:0 atIndex:4];
        [e useHeap:HEAP stages:VF];
        if (arm == C_INST) [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:N baseInstance:0];
        else if (arm == C_ONCE) for (int i = 0; i < N; i++) [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        else for (int i = 0; i < N; i++)
            [e drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:6 indexType:MTLIndexTypeUInt16 indexBuffer:IB indexBufferOffset:0 instanceCount:1 baseVertex:0 baseInstance:i];
        break;
    case C_BUF:
        [e setFragmentBuffer:TARR offset:0 atIndex:4];
        [e useHeap:HEAP stages:VF];
        for (int i = 0; i < N; i++) {
            [e setVertexBuffer:DATA offset:(NSUInteger)i * DSTRIDE atIndex:3]; [e setFragmentBuffer:DATA offset:(NSUInteger)i * DSTRIDE atIndex:3];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case C_TEX:
        [e setVertexBuffer:DATA offset:0 atIndex:3]; [e setFragmentBuffer:DATA offset:0 atIndex:3];
        for (int i = 0; i < N; i++) {
            [e setFragmentTexture:TEX[texOf(i)] atIndex:0];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case C_BUFTEX:
        for (int i = 0; i < N; i++) {
            [e setVertexBuffer:DATA offset:(NSUInteger)i * DSTRIDE atIndex:3]; [e setFragmentBuffer:DATA offset:(NSUInteger)i * DSTRIDE atIndex:3];
            [e setFragmentTexture:TEX[texOf(i)] atIndex:0];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case C_BYTES:
        [e setFragmentBuffer:TARR offset:0 atIndex:4];
        [e useHeap:HEAP stages:VF];
        for (int i = 0; i < N; i++) {
            const void *d = (const uint8_t *)HDATA + (size_t)i * DSTRIDE;
            [e setVertexBytes:d length:sizeof(DrawData) atIndex:3]; [e setFragmentBytes:d length:sizeof(DrawData) atIndex:3];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    default: {   // MSC pattern
        [e setVertexBuffer:SRV offset:0 atIndex:0]; [e setFragmentBuffer:SRV offset:0 atIndex:0];
        [e setVertexBuffer:SMP offset:0 atIndex:1]; [e setFragmentBuffer:SMP offset:0 atIndex:1];
        if (arm == C_MSC_HEAP || arm == C_MSC_BYTES) [e useHeap:HEAP stages:VF];
        if (arm == C_MSC_USE) {
            id<MTLResource> bufs[3] = { SRV, SMP, DATA };
            [e useResources:bufs count:3 usage:MTLResourceUsageRead stages:VF];
        }
        if (arm == C_MSC_USEALL) {
            id<MTLResource> all[NT + 3];
            for (int t = 0; t < NT; t++) all[t] = TEX[t];
            all[NT] = SRV; all[NT + 1] = SMP; all[NT + 2] = DATA;
            [e useResources:all count:NT + 3 usage:MTLResourceUsageRead stages:VF];
        }
        for (int i = 0; i < N; i++) {
            Root r = rootOf(i);
            if (arm == C_MSC_BYTES) {
                [e setVertexBytes:&r length:sizeof r atIndex:2]; [e setFragmentBytes:&r length:sizeof r atIndex:2];
            } else {
                memcpy(rc + (size_t)i * RSLOT, &r, sizeof r);
                NSUInteger off = ring + (size_t)i * RSLOT;
                [e setVertexBuffer:RING offset:off atIndex:2]; [e setFragmentBuffer:RING offset:off atIndex:2];
            }
            if (arm == C_MSC_USE) [e useResource:TEX[texOf(i)] usage:MTLResourceUsageRead stages:MTLRenderStageFragment];
            [e drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:6 indexType:MTLIndexTypeUInt16 indexBuffer:IB indexBufferOffset:0 instanceCount:1 baseVertex:0 baseInstance:0];
        }
    } }
    [e endEncoding];
}

static void encodeM4(id<MTL4CommandBuffer> cb, int arm, int N, size_t ring) {
    id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:RP4];
    [e setRenderPipelineState:PSO[kArm[arm].fam]];
    const MTLRenderStages VF = MTLRenderStageVertex | MTLRenderStageFragment;
    uint64_t data = DATA.gpuAddress, rg = RING.gpuAddress + ring;
    uint8_t *rc = (uint8_t *)RING.contents + ring;
    id<MTL4ArgumentTable> t = (kArm[arm].fam == F_C || kArm[arm].fam == F_D) ? TTAB : TAB;
    [t setAddress:VB.gpuAddress attributeStride:8 atIndex:6];
    switch (arm) {
    case M_INST: case M_ONCE: case M_ONCE_IDX:
        [t setAddress:data atIndex:3]; [t setAddress:TARR.gpuAddress atIndex:4];
        [e setArgumentTable:t atStages:VF];
        if (arm == M_INST) [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:N baseInstance:0];
        else if (arm == M_ONCE) for (int i = 0; i < N; i++) [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        else for (int i = 0; i < N; i++)
            [e drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:6 indexType:MTLIndexTypeUInt16 indexBuffer:IB.gpuAddress indexBufferLength:12 instanceCount:1 baseVertex:0 baseInstance:i];
        break;
    case M_BUF: case M_BUF_REBIND: case M_RING:
        [t setAddress:TARR.gpuAddress atIndex:4];
        [e setArgumentTable:t atStages:VF];
        for (int i = 0; i < N; i++) {
            if (arm == M_RING) {
                memcpy(rc + (size_t)i * RSLOT, (const uint8_t *)HDATA + (size_t)i * DSTRIDE, sizeof(DrawData));
                [t setAddress:rg + (uint64_t)i * RSLOT atIndex:3];
            } else {
                [t setAddress:data + (uint64_t)i * DSTRIDE atIndex:3];
            }
            if (arm == M_BUF_REBIND) [e setArgumentTable:t atStages:VF];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case M_TEX:
        [t setAddress:data atIndex:3];
        [e setArgumentTable:t atStages:VF];
        for (int i = 0; i < N; i++) {
            [t setTexture:TEX[texOf(i)].gpuResourceID atIndex:0];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case M_BUFTEX: case M_BUFTEX_REBIND:
        [e setArgumentTable:t atStages:VF];
        for (int i = 0; i < N; i++) {
            [t setAddress:data + (uint64_t)i * DSTRIDE atIndex:3];
            [t setTexture:TEX[texOf(i)].gpuResourceID atIndex:0];
            if (arm == M_BUFTEX_REBIND) [e setArgumentTable:t atStages:VF];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6 instanceCount:1 baseInstance:i];
        }
        break;
    case M_MSC: case M_MSC_DIET: {
        uint64_t srv = SRV.gpuAddress, smp = SMP.gpuAddress, vb = VB.gpuAddress;
        if (arm == M_MSC_DIET) {
            [t setAddress:srv atIndex:0]; [t setAddress:smp atIndex:1];
            [e setArgumentTable:t atStages:VF];
        }
        for (int i = 0; i < N; i++) {
            // prepare_draw: VB slots (tset_stride), bind_root (heaps 0/1, root uploaded to the ring at 2 and 3),
            // bind_render_table; M4DX_BIND_DIET leaves out the unchanged ones.
            Root r = rootOf(i);
            memcpy(rc + (size_t)i * RSLOT, &r, sizeof r);
            uint64_t ra = rg + (uint64_t)i * RSLOT;
            if (arm == M_MSC) {
                [t setAddress:vb attributeStride:8 atIndex:6];
                [t setAddress:srv atIndex:0]; [t setAddress:smp atIndex:1];
            }
            [t setAddress:ra atIndex:2]; [t setAddress:ra atIndex:3];
            if (arm == M_MSC) [e setArgumentTable:t atStages:VF];
            [e drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexCount:6 indexType:MTLIndexTypeUInt16 indexBuffer:IB.gpuAddress indexBufferLength:12 instanceCount:1 baseVertex:0 baseInstance:0];
        }
    } break;
    default: die("bad MTL4 arm", nil);
    }
    [e endEncoding];
}

// ---------------------------------------------------------------- batches
typedef struct {
    int arm, N, K, round;
    double gpu[KMAX], cpu[KMAX], heat[KMAX];
    CFDictionaryRef fend;              // IOReport sample at the last sample's completion
    dispatch_semaphore_t sem;
    _Atomic int errs;
} Batch;

// Heater loop counts live in the ring header, one per batch slot (offset 16 * slot), so a batch can size its
// heater while the previous slot's batch is still running.
static void classicHeater(id<MTLCommandQueue> q, int slot, Batch *b, int k) {
    id<MTLCommandBuffer> w = [q commandBufferWithUnretainedReferences];
    [w encodeWaitForEvent:EV value:EVV]; [w commit];
    id<MTLCommandBuffer> cb = [q commandBufferWithUnretainedReferences];
    id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
    [ce setComputePipelineState:HEATP];
    [ce setBuffer:RING offset:1024 atIndex:0]; [ce setBuffer:RING offset:16 * slot atIndex:1];
    [ce dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [ce endEncoding];
    [cb encodeSignalEvent:EV value:++EVV];
    if (b) [cb addCompletedHandler:^(id<MTLCommandBuffer> c) { b->heat[k] = (c.GPUEndTime - c.GPUStartTime) * 1e6; }];
    [cb commit];
}

static void m4Heater(int slot, Batch *b, int k) {
    id<MTL4CommandAllocator> a = ALLOC[slot][k][1]; [a reset];
    id<MTL4CommandBuffer> cb = [D newCommandBuffer];
    [cb beginCommandBufferWithAllocator:a];
    id<MTL4ComputeCommandEncoder> ce = [cb computeCommandEncoder];
    [ce setComputePipelineState:HEATP];
    [HTAB setAddress:RING.gpuAddress + 16 * slot atIndex:1];
    [ce setArgumentTable:HTAB];
    [ce dispatchThreads:MTLSizeMake(64 * 1024, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
    [ce endEncoding]; [cb endCommandBuffer];
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    if (b) [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) { b->heat[k] = (fb.GPUEndTime - fb.GPUStartTime) * 1e6; }];
    [Q4 waitForEvent:EV value:EVV];
    id<MTL4CommandBuffer> arr[1] = { cb };
    [Q4 commit:arr count:1 options:o];
    [Q4 signalEvent:EV value:++EVV];
}

static double gEncMaxUs;   // longest sample encode of the current N (from the verification pass)

// Encodes K samples of one arm (CPU-timed), then commits K (heater, sample) pairs back to back, chained after
// everything committed before. The heater covers the CPU's encode time of the next batch, so the GPU never idles.
static Batch *runBatch(int arm, int N, int K, int slot, int heat) {
    Batch *b = calloc(1, sizeof *b);
    b->arm = arm; b->N = N; b->K = K; b->sem = dispatch_semaphore_create(0);
    int q = kArm[arm].q;
    id<MTLCommandQueue> cq = q == Q_CRS ? Q3rs : Q3;
    id<MTL4CommandBuffer> m4[KMAX];
    id<MTLCommandBuffer> c3[KMAX];
    for (int k = 0; k < K; k++) {
        size_t ring = RING_HDR + ((size_t)slot * KMAX + k) * NMAX * RSLOT;
        if (q == Q_M) {
            id<MTL4CommandAllocator> a = ALLOC[slot][k][0]; [a reset];
            m4[k] = [D newCommandBuffer];
            [m4[k] beginCommandBufferWithAllocator:a];
            double t0 = now_us();
            encodeM4(m4[k], arm, N, ring);
            b->cpu[k] = now_us() - t0;
            [m4[k] endCommandBuffer];
        } else {
            c3[k] = [cq commandBufferWithUnretainedReferences];
            double t0 = now_us();
            encodeClassic(c3[k], arm, N, ring);
            b->cpu[k] = now_us() - t0;
        }
    }
    if (heat) {
        double ms = gHeatMs, enc = gEncMaxUs * 1.3 / 1000;
        if (enc > ms) ms = enc;
        ((uint32_t *)RING.contents)[4 * slot] = (uint32_t)(gHeatIters * ms / gHeatMs);
    }
    for (int k = 0; k < K; k++) {
        BOOL last = k == K - 1;
        if (q == Q_M) {
            if (heat) m4Heater(slot, b, k);
            MTL4CommitOptions *o = [MTL4CommitOptions new];
            [o addFeedbackHandler:^(id<MTL4CommitFeedback> fb) {
                b->gpu[k] = (fb.GPUEndTime - fb.GPUStartTime) * 1e6;
                if (fb.error) { fprintf(stderr, "GPU error (%s): %s\n", kArm[arm].name, fb.error.localizedDescription.UTF8String); atomic_fetch_add(&b->errs, 1); }
                if (last && gHaveGF) b->fend = gpuf_sample(&GF);
                dispatch_semaphore_signal(b->sem);
            }];
            [Q4 waitForEvent:EV value:EVV];
            id<MTL4CommandBuffer> arr[1] = { m4[k] };
            [Q4 commit:arr count:1 options:o];
            [Q4 signalEvent:EV value:++EVV];
        } else {
            if (heat) classicHeater(cq, slot, b, k);
            id<MTLCommandBuffer> w = [cq commandBufferWithUnretainedReferences];
            [w encodeWaitForEvent:EV value:EVV]; [w commit];
            id<MTLCommandBuffer> cb = c3[k];
            [cb encodeSignalEvent:EV value:++EVV];
            [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
                b->gpu[k] = (c.GPUEndTime - c.GPUStartTime) * 1e6;
                if (c.error) { fprintf(stderr, "GPU error (%s): %s\n", kArm[arm].name, c.error.localizedDescription.UTF8String); atomic_fetch_add(&b->errs, 1); }
                if (last && gHaveGF) b->fend = gpuf_sample(&GF);
                dispatch_semaphore_signal(b->sem);
            }];
            [cb commit];
        }
    }
    return b;
}

static void waitBatch(Batch *b) {
    for (int k = 0; k < b->K; k++) dispatch_semaphore_wait(b->sem, DISPATCH_TIME_FOREVER);
    if (atomic_load(&b->errs)) die("GPU error in batch", nil);
}

// ---------------------------------------------------------------- correctness
typedef struct { uint64_t hash; long covered; int ok; } Check;

static Check checkArm(int arm, int N) {
    Batch *b = runBatch(arm, N, 1, 0, 0);
    waitBatch(b);
    if (b->cpu[0] > gEncMaxUs) gEncMaxUs = b->cpu[0];
    if (b->fend) CFRelease(b->fend);
    free(b);
    id<MTLCommandBuffer> cb = [Q3 commandBuffer];
    id<MTLBlitCommandEncoder> bl = [cb blitCommandEncoder];
    [bl copyFromTexture:RT sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(W, H, 1)
               toBuffer:READBACK destinationOffset:0 destinationBytesPerRow:W * 4 destinationBytesPerImage:(NSUInteger)W * H * 4];
    [bl endEncoding]; [cb commit]; [cb waitUntilCompleted];
    const uint8_t *p = READBACK.contents;
    Check c = { 1469598103934665603ull, 0, 1 };
    for (size_t i = 0; i < (size_t)W * H * 4; i++) { c.hash ^= p[i]; c.hash *= 1099511628211ull; }
    for (size_t i = 0; i < (size_t)W * H; i++) c.covered += p[i * 4 + 3] != 0;
    long want = (long)(N < NCELL ? N : NCELL) * CELL * CELL;
    if (c.covered != want) { fprintf(stderr, "%s N=%d: %ld covered pixels, want %ld\n", kArm[arm].name, N, c.covered, want); c.ok = 0; }
    // The last draw's cell, pixel (5, 9) inside it, against a CPU reference.
    int i = N - 1, cell = i % NCELL, x = (cell % CXN) * CELL + 5, y = (cell / CXN) * CELL + 9;
    const DrawData *d = (const DrawData *)((const uint8_t *)HDATA + (size_t)i * DSTRIDE);
    int tx = 5 * 4 + 2, ty = 9 * 4 + 2, t = texOf(i);
    float texel[3] = { ((tx * 4 + t * 3) & 255) / 255.0f, ((ty * 4 + t * 5) & 255) / 255.0f, ((t * 37) & 255) / 255.0f };
    const uint8_t *q = p + ((size_t)y * W + x) * 4;
    for (int ch = 0; ch < 3; ch++) {
        int want8 = (int)(d->color[ch] * texel[ch] * 255.0f + 0.5f);
        if (abs(q[ch] - want8) > 1) { fprintf(stderr, "%s N=%d: pixel ch%d = %d, want %d\n", kArm[arm].name, N, ch, q[ch], want8); c.ok = 0; }
    }
    return c;
}

// ---------------------------------------------------------------- runs
typedef struct { int rs, N, round, arm; double gpu, gmin, cpu, heat, mhz; } Row;
static Row *gRows; static int gNRows, gCapRows;

static void warm(double secs) {
    ((uint32_t *)RING.contents)[0] = gHeatIters;
    double t0 = now_us();
    while (now_us() - t0 < secs * 1e6) { for (int i = 0; i < 20; i++) classicHeater(Q3, 0, NULL, 0); [EV waitUntilSignaledValue:EVV timeoutMS:10000]; }
}

static void calibrateHeater(void) {
    static Batch hb;
    for (int it = 0; it < 12; it++) {
        ((uint32_t *)RING.contents)[0] = ((uint32_t *)RING.contents)[4] = gHeatIters;
        hb.heat[0] = 0;
        m4Heater(it & 1, &hb, 0);
        [EV waitUntilSignaledValue:EVV timeoutMS:10000];
        for (int spin = 0; spin < 10000 && hb.heat[0] == 0; spin++) usleep(100);   // feedback handler
        double ms = hb.heat[0] / 1000.0;
        if (ms <= 0) continue;
        double s = gHeatMs / ms; if (s > 8) s = 8; if (s < 0.125) s = 0.125;
        gHeatIters = (uint32_t)(gHeatIters * s); if (gHeatIters < 1) gHeatIters = 1;
        if (it >= 6 && ms > gHeatMs * 0.8 && ms < gHeatMs * 1.25) break;
    }
    ((uint32_t *)RING.contents)[0] = ((uint32_t *)RING.contents)[4] = gHeatIters;
    fprintf(stderr, "heater: %u iterations for ~%.2f ms\n", gHeatIters, gHeatMs);
}

// Runs `rounds` rounds over `arms` (ABBA order), pipelined, and records one Row per batch.
static void runRounds(const int *arms, int na, int N, int rs) {
    int total = gRounds * na;
    warm(1.0);
    Batch **bs = calloc(total, sizeof *bs);
    CFDictionaryRef f0 = gHaveGF ? gpuf_sample(&GF) : NULL;
    for (int j = 0; j <= total; j++) {
        if (j < total) {
            int r = j / na, a = j % na;
            int arm = arms[r & 1 ? na - 1 - a : a];
            bs[j] = runBatch(arm, N, gK, j & 1, 1);
            bs[j]->round = r;
        }
        if (j >= 1) {
            Batch *b = bs[j - 1];
            waitBatch(b);
            double mhz = 0;
            CFDictionaryRef s0 = j >= 2 ? bs[j - 2]->fend : f0;
            if (s0 && b->fend) {
                gpuf_delta d; gpuf_diff(s0, b->fend, &d);
                double act, top; gpuf_stats(&GF, &d, &act, &mhz, &top);
            }
            if (gNRows == gCapRows) { gCapRows = gCapRows ? gCapRows * 2 : 1024; gRows = realloc(gRows, gCapRows * sizeof *gRows); }
            double mn = b->gpu[0]; for (int k = 1; k < b->K; k++) if (b->gpu[k] < mn) mn = b->gpu[k];
            Row row = { rs, N, b->round, b->arm, med(b->gpu, b->K), mn, med(b->cpu, b->K), med(b->heat, b->K), mhz };
            gRows[gNRows++] = row;
            printf("row,%s,%d,%d,%s,%.2f,%.2f,%.2f,%.2f,%.0f\n", kRsCfg[rs].name, N, row.round, kArm[row.arm].name,
                   row.gpu, row.gmin, row.cpu, row.heat, row.mhz);
            fflush(stdout);
        }
    }
    if (f0) CFRelease(f0);
    for (int j = 0; j < total; j++) { if (bs[j]->fend) CFRelease(bs[j]->fend); free(bs[j]); }
    free(bs);
}

static void verifyArms(const int *arms, int na, int N, const char *what) {
    Check ref = { 0, 0, 0 };
    gEncMaxUs = 0;
    for (int a = 0; a < na; a++) {
        Check c = checkArm(arms[a], N);
        if (!c.ok && !getenv("BIND_KEEPGOING")) die("correctness check failed", nil);
        if (a == 0) ref = c;
        else if (c.hash != ref.hash && getenv("BIND_KEEPGOING")) fprintf(stderr, "%s: hash differs\n", kArm[arms[a]].name);
        else if (c.hash != ref.hash) { fprintf(stderr, "%s: hash %016llx != %s's %016llx\n", kArm[arms[a]].name, c.hash, kArm[arms[0]].name, ref.hash); die("arms disagree", nil); }
    }
    fprintf(stderr, "verified %s N=%d: %d arms, identical image %016llx, %ld px covered; longest encode %.0f us\n", what, N, na, ref.hash, ref.covered, gEncMaxUs);
    printf("check,%s,%d,%d,%016llx,%ld\n", what, N, na, ref.hash, ref.covered);
}

static NSMutableArray *gExtra;
static void setRsCfg(int c) {
    if (gExtra.count) { for (id<MTLBuffer> b in gExtra) [RS removeAllocation:b]; [RS commit]; [gExtra removeAllObjects]; }
    gExtra = gExtra ?: [NSMutableArray array];
    for (int i = 0; i < kRsCfg[c].count; i++) {
        id<MTLBuffer> b = [D newBufferWithLength:kRsCfg[c].bytes options:MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked];
        if (!b) die("residency filler allocation", nil);
        [gExtra addObject:b];
    }
    double t0 = now_us();
    for (id<MTLBuffer> b in gExtra) [RS addAllocation:b];
    [RS commit]; [RS requestResidency];
    fprintf(stderr, "residency set %s: %lu allocations, %.1f MB, commit %.1f ms\n", kRsCfg[c].name, (unsigned long)RS.allocationCount,
            RS.allocatedSize / 1048576.0, (now_us() - t0) / 1000);
}

// ---------------------------------------------------------------- summary
static void summary(const int *ns, int nn) {
    printf("# sum,rs,N,arm,rounds,gpu_us,mhz,mcycles,cpu_us,cpu_ns_per_draw\n");
    for (int rs = 0; rs < RS_N; rs++) for (int ni = 0; ni < nn; ni++) for (int a = 0; a < A_N; a++) {
        int N = ns[ni];
        double g[64], m[64], mc[64], c[64]; int n = 0;
        for (int i = 0; i < gNRows && n < 64; i++) {
            Row *r = &gRows[i];
            if (r->rs != rs || r->N != N || r->arm != a) continue;
            g[n] = r->gpu; m[n] = r->mhz; mc[n] = r->gpu * r->mhz / 1e6; c[n] = r->cpu; n++;
        }
        if (!n) continue;
        printf("sum,%s,%d,%s,%d,%.1f,%.0f,%.4f,%.1f,%.1f\n", kRsCfg[rs].name, N, kArm[a].name, n, med(g, n), med(m, n), med(mc, n),
               med(c, n), med(c, n) * 1000 / N);
    }
    printf("# pair,rs,N,classic,mtl4,rounds_kept,rounds,c_us,m_us,c_mcyc,m_mcyc,ratio_m_over_c,ratio_min,ratio_max\n");
    int npairs = sizeof kPairs / sizeof kPairs[0];
    for (int rs = 0; rs < RS_N; rs++) for (int ni = 0; ni < nn; ni++) for (int p = 0; p < npairs; p++) {
        int N = ns[ni];
        int ca = kPairs[p][0], ma = kPairs[p][1];
        double cu[64], mu[64], cm[64], mm[64], ra[64]; int n = 0, tot = 0;
        for (int r = 0; r < 64; r++) {
            Row *rc = NULL, *rm = NULL;
            for (int i = 0; i < gNRows; i++) {
                Row *x = &gRows[i];
                if (x->rs != rs || x->N != N || x->round != r) continue;
                if (x->arm == ca) rc = x;
                if (x->arm == ma) rm = x;
            }
            if (!rc || !rm) continue;
            tot++;
            double hi = rc->mhz > rm->mhz ? rc->mhz : rm->mhz, lo = rc->mhz < rm->mhz ? rc->mhz : rm->mhz;
            if (hi > 0 && (hi - lo) / hi > 0.10) continue;
            cu[n] = rc->gpu; mu[n] = rm->gpu; cm[n] = rc->gpu * rc->mhz / 1e6; mm[n] = rm->gpu * rm->mhz / 1e6;
            ra[n] = hi > 0 ? mm[n] / cm[n] : mu[n] / cu[n];
            n++;
        }
        if (!tot) continue;
        double rmin = 1e9, rmax = 0; for (int i = 0; i < n; i++) { if (ra[i] < rmin) rmin = ra[i]; if (ra[i] > rmax) rmax = ra[i]; }
        printf("pair,%s,%d,%s,%s,%d,%d,%.1f,%.1f,%.4f,%.4f,%.3f,%.3f,%.3f\n", kRsCfg[rs].name, N, kArm[ca].name, kArm[ma].name, n, tot,
               med(cu, n), med(mu, n), med(cm, n), med(mm, n), med(ra, n), n ? rmin : 0, rmax);
    }
}

int main(int argc, char **argv) {
    @autoreleasepool {
        mach_timebase_info_data_t tb; mach_timebase_info(&tb); gNsPerTick = (double)tb.numer / tb.denom;
        const char *phase = "all";
        int ns[8] = { 2000, 20000 }, nn = 2;
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--phase") && i + 1 < argc) phase = argv[++i];
            else if (!strcmp(argv[i], "--rounds") && i + 1 < argc) gRounds = atoi(argv[++i]);
            else if (!strcmp(argv[i], "--k") && i + 1 < argc) { gK = atoi(argv[++i]); if (gK > KMAX) gK = KMAX; }
            else if (!strcmp(argv[i], "--heat") && i + 1 < argc) gHeatMs = atof(argv[++i]);
            else if (!strcmp(argv[i], "--n") && i + 1 < argc) {
                nn = 0; for (char *s = strtok(argv[++i], ","); s && nn < 8; s = strtok(NULL, ",")) { ns[nn] = atoi(s); if (ns[nn] > NMAX) ns[nn] = NMAX; nn++; }
            } else { fprintf(stderr, "usage: %s [--phase main|rs|all] [--n 2000,20000] [--rounds 7] [--k 5] [--heat 1.0]\n", argv[0]); return 2; }
        }
        setup();
        gHaveGF = gpuf_open(&GF);
        fprintf(stderr, "device: %s; gpufreq %s\n", D.name.UTF8String, gHaveGF ? "on" : "unavailable");
        printf("device,%s\n", D.name.UTF8String);
        warm(2.0);            // at the default loop count, then calibrate hot
        calibrateHeater();
        printf("# row,rs,N,round,arm,gpu_us_med,gpu_us_min,cpu_encode_us_med,heater_us,mhz\n");
        if (!strcmp(phase, "main") || !strcmp(phase, "all")) {
            int arms[A_N]; for (int a = 0; a < A_N; a++) arms[a] = a;
            for (int i = 0; i < nn; i++) { verifyArms(arms, A_N, ns[i], "main"); runRounds(arms, A_N, ns[i], 0); }
        }
        if (!strcmp(phase, "rs") || !strcmp(phase, "all")) {
            int na = sizeof kRsArms / sizeof kRsArms[0];
            for (int c = 1; c < RS_N; c++) {
                setRsCfg(c);
                for (int i = 0; i < nn; i++) { verifyArms(kRsArms, na, ns[i], kRsCfg[c].name); runRounds(kRsArms, na, ns[i], c); }
            }
            setRsCfg(0);
        }
        summary(ns, nn);
    }
    return 0;
}
