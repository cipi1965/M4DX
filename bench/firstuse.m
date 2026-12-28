// SPDX-License-Identifier: LGPL-3.0-or-later
// firstuse: does the first use of a shader program in a render pass cost GPU time (fetching code and constants), beyond the pipeline change?
// N different programs of three code sizes, each drawn once or five times, against the same number of draws with one program.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/firstuse.m -o firstuse
// Run:   firstuse [reps, default 40] [N, default 100]
// Every arm is a render pass of its own, one after the other (fence from its pixel to the next pass's vertex stage), in random order in each command
// buffer, so an arm's programs have been pushed out of the caches by the others. Prints the median vertex and fragment stage time (us) per arm.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdlib.h>
#include <stdio.h>
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static double pct(double *v, int n, double p) { qsort(v, n, sizeof *v, cmpd); return v[(int)(p * (n - 1))]; }
static const int kRounds[3] = { 2, 24, 96 };
static uint32_t rnd(uint32_t *s) { *s ^= *s << 13; *s ^= *s >> 17; *s ^= *s << 5; return *s; }
static void body(NSMutableString *m, int rounds, uint32_t seed) {   // unrolled, with constants of its own in every program, so no two share code
    for (int r = 0; r < rounds; r++) {
        [m appendFormat:@"a = fma(a.yzwx, float4(%u.%03u, 0.%03u, 1.%03u, 0.%03u), b); b = b.zwxy * a + float4(0.%03u, 0.%03u, 0.%03u, 0.%03u);\n",
            rnd(&seed) % 3, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000, rnd(&seed) % 1000];
        if (r % 8 == 7) [m appendFormat:@"b += root->t[(uint(a.x) + %u) & 255];\n", rnd(&seed) % 256];
    }
}
typedef struct { const char *name; int size, progs, draws, order, kind; } Arm;   // order 0 grouped, 1 round robin; kind 0 vertex programs, 1 same vertex program in N pipelines, 2 pixel programs
int main(int argc, char **argv) { @autoreleasepool {
    int reps = argc > 1 ? atoi(argv[1]) : 40, N = argc > 2 ? atoi(argv[2]) : 100;
    id<MTLDevice> dev = MTLCreateSystemDefaultDevice(); id<MTLCommandQueue> q = [dev newCommandQueue]; NSError *err = nil;
    typedef __strong id<MTLRenderPipelineState> *Psos; Psos vp[3], pp[3], shared = NULL;
    NSString *head = @"#include <metal_stdlib>\nusing namespace metal;\nstruct Root { float4 k[16]; float4 t[256]; };\nstruct V { float4 p [[position]]; float4 c; };\n";
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new]; d.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA16Float;
    for (int s = 0; s < 3; s++) {
        NSMutableString *m = [head mutableCopy];
        for (int i = 0; i < N; i++) {
            [m appendFormat:@"vertex V v%d(uint id [[vertex_id]], constant Root *root [[buffer(0)]], device const float4 *vb [[buffer(1)]]) { float4 a = vb[id] + root->k[%d], b = vb[id + 1];\n", i, i % 16];
            body(m, kRounds[s], 0x9e3779b9u * (uint32_t)(i + 1) + (uint32_t)s); [m appendString:@"V o; o.p = float4(-9.0 - saturate(a.x), -9.0, 0.5, 1); o.c = a + b; return o; }\n"];   // outside the view: nothing is rasterised
            [m appendFormat:@"fragment float4 f%d(V i [[stage_in]], constant Root *root [[buffer(0)]]) { float4 a = i.c + root->k[%d], b = i.p * 0.01;\n", i, i % 16];
            body(m, kRounds[s], 0x7f4a7c15u * (uint32_t)(i + 1) + (uint32_t)s); [m appendString:@"return a + b; }\n"];
        }
        [m appendString:@"vertex V quad_vs(uint id [[vertex_id]], uint in [[instance_id]]) { V o; float2 q = float2(id & 1, id >> 1); o.p = float4(q * 2 - 1, 0.5, 1); o.c = float4(q, 0, 1); return o; }\nfragment float4 flat(V i [[stage_in]]) { return i.c; }\n"];
        id<MTLLibrary> lib = [dev newLibraryWithSource:m options:nil error:&err]; if (!lib) { fprintf(stderr, "%s\n", err.description.UTF8String); return 1; }
        vp[s] = (Psos)calloc(N, sizeof(id)); pp[s] = (Psos)calloc(N, sizeof(id));
        for (int i = 0; i < N; i++) {
            d.vertexFunction = [lib newFunctionWithName:[NSString stringWithFormat:@"v%d", i]]; d.fragmentFunction = [lib newFunctionWithName:@"flat"];
            vp[s][i] = [dev newRenderPipelineStateWithDescriptor:d error:&err]; if (!vp[s][i]) return 1;
            d.vertexFunction = [lib newFunctionWithName:@"quad_vs"]; d.fragmentFunction = [lib newFunctionWithName:[NSString stringWithFormat:@"f%d", i]];
            pp[s][i] = [dev newRenderPipelineStateWithDescriptor:d error:&err]; if (!pp[s][i]) return 1;
        }
        if (s == 2) { shared = (Psos)calloc(N, sizeof(id));
            for (int i = 0; i < N; i++) { d.vertexFunction = [lib newFunctionWithName:@"v0"]; d.fragmentFunction = [lib newFunctionWithName:[NSString stringWithFormat:@"f%d", i]]; shared[i] = [dev newRenderPipelineStateWithDescriptor:d error:&err]; if (!shared[i]) return 1; } }
    }
    Arm arms[64]; int na = 0; static char nm[64][64];
#define ADD(sz, pr, dr, od, kd, ...) do { snprintf(nm[na], 64, __VA_ARGS__); arms[na] = (Arm){ nm[na], sz, pr, dr, od, kd }; na++; } while (0)
    for (int s = 0; s < 3; s++) {
        ADD(s, 1, N, 0, 0, "vs%d 1 prog x %d", kRounds[s], N); ADD(s, N, N, 0, 0, "vs%d %d prog x 1", kRounds[s], N);
        ADD(s, 1, 5 * N, 0, 0, "vs%d 1 prog x %d", kRounds[s], 5 * N); ADD(s, N, 5 * N, 0, 0, "vs%d %d prog x 5", kRounds[s], N);
        ADD(s, N, 5 * N, 1, 0, "vs%d %d prog x 5 rr", kRounds[s], N); ADD(s, 10, 5 * N, 1, 0, "vs%d 10 prog x %d rr", kRounds[s], N / 2);
        ADD(s, 1, N, 0, 2, "ps%d 1 prog x %d", kRounds[s], N); ADD(s, N, N, 0, 2, "ps%d %d prog x 1", kRounds[s], N);
    }
    ADD(2, N, N, 0, 1, "vs96 same vs in %d pso x 1", N);
    int NV = 300; id<MTLBuffer> vb = [dev newBufferWithLength:16 * (NV + 1) options:0], root = [dev newBufferWithLength:4608 * 512 options:0];
    float *f = vb.contents; for (int i = 0; i < 4 * (NV + 1); i++) f[i] = (float)(i % 97) * 0.01f; f = root.contents; for (int i = 0; i < 4608 * 128; i++) f[i] = (float)(i % 89) * 0.01f;
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float width:256 height:256 mipmapped:NO]; td.usage = MTLTextureUsageRenderTarget; td.storageMode = MTLStorageModePrivate;
    id<MTLTexture> rt = [dev newTextureWithDescriptor:td]; id<MTLFence> fence = [dev newFence];
    id<MTLCounterSet> ts = nil; for (id<MTLCounterSet> c in dev.counterSets) if ([c.name isEqualToString:MTLCommonCounterSetTimestamp]) ts = c;
    MTLCounterSampleBufferDescriptor *sd = [MTLCounterSampleBufferDescriptor new]; sd.counterSet = ts; sd.storageMode = MTLStorageModeShared; sd.sampleCount = 4 * na;
    id<MTLCounterSampleBuffer> sb = [dev newCounterSampleBufferWithDescriptor:sd error:&err]; if (!sb) { fprintf(stderr, "no counters\n"); return 1; }
    double *V = malloc(sizeof(double) * na * reps), *F = malloc(sizeof(double) * na * reps); uint32_t seed = 12345; int perm[64];
    for (int r = -3; r < reps; r++) { @autoreleasepool {
        for (int i = 0; i < na; i++) perm[i] = i; for (int i = na - 1; i > 0; i--) { int j = rnd(&seed) % (i + 1), t = perm[i]; perm[i] = perm[j]; perm[j] = t; }
        id<MTLCommandBuffer> cb = [q commandBuffer];
        for (int o = 0; o < na; o++) { int a = perm[o]; Arm A = arms[a];
            MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor new]; rp.colorAttachments[0].texture = rt; rp.colorAttachments[0].loadAction = MTLLoadActionClear; rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            rp.sampleBufferAttachments[0].sampleBuffer = sb; rp.sampleBufferAttachments[0].startOfVertexSampleIndex = 4 * a; rp.sampleBufferAttachments[0].endOfVertexSampleIndex = 4 * a + 1;
            rp.sampleBufferAttachments[0].startOfFragmentSampleIndex = 4 * a + 2; rp.sampleBufferAttachments[0].endOfFragmentSampleIndex = 4 * a + 3;
            id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:rp]; [e waitForFence:fence beforeStages:MTLRenderStageVertex];
            [e setVertexBuffer:vb offset:0 atIndex:1]; [e setVertexBuffer:root offset:0 atIndex:0]; [e setFragmentBuffer:root offset:0 atIndex:0]; int cur = -1;
            for (int k = 0; k < A.draws; k++) {
                int p = A.progs == 1 ? 0 : A.order ? k % A.progs : k * A.progs / A.draws;
                if (p != cur) { [e setRenderPipelineState:A.kind == 0 ? vp[A.size][p] : A.kind == 1 ? shared[p] : pp[A.size][p]]; cur = p; }
                if (A.kind == 2) { [e setFragmentBufferOffset:4608 * k atIndex:0]; [e setScissorRect:(MTLScissorRect){ (k % 16) * 16, (k / 16 % 16) * 16, 16, 16 }]; [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4]; }
                else { [e setVertexBufferOffset:4608 * k atIndex:0]; [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:NV]; }
            }
            [e updateFence:fence afterStages:MTLRenderStageFragment]; [e endEncoding];
        }
        [cb commit]; [cb waitUntilCompleted]; if (cb.error) { printf("GPU error %s\n", cb.error.description.UTF8String); return 2; }
        NSData *D = [sb resolveCounterRange:NSMakeRange(0, 4 * na)]; const MTLCounterResultTimestamp *t = D.bytes;
        if (r >= 0) for (int a = 0; a < na; a++) { V[a * reps + r] = (double)(t[4 * a + 1].timestamp - t[4 * a].timestamp) / 1e3; F[a * reps + r] = (double)(t[4 * a + 3].timestamp - t[4 * a + 2].timestamp) / 1e3; }
    } }
    printf("%s, %d reps, %d vertices per draw\n%-28s %9s %9s %9s\n", dev.name.UTF8String, reps, NV, "arm", "V us p50", "V us p10", "F us p50");
    double m[64], fm[64]; for (int a = 0; a < na; a++) { double p10 = pct(V + a * reps, reps, .1); m[a] = pct(V + a * reps, reps, .5); fm[a] = pct(F + a * reps, reps, .5); printf("%-28s %9.1f %9.1f %9.1f\n", arms[a].name, m[a], p10, fm[a]); }
    for (int s = 0; s < 3; s++) { double *x = m + 8 * s, *y = fm + 8 * s; printf("vs%d per extra program: used once %.2f us, used five times in a row %.2f us; round robin per change %.2f us (10 programs %.2f) | ps%d: fragment %.2f us\n",
        kRounds[s], (x[1] - x[0]) / (N - 1), (x[3] - x[2]) / (N - 1), (x[4] - x[2]) / (5 * N), (x[5] - x[2]) / (5 * N), kRounds[s], (y[7] - y[6]) / (N - 1)); }
    printf("same vertex program in %d pipelines: %.2f us per change\n", N, (m[na - 1] - m[16]) / (N - 1));
} return 0; }
