// SPDX-License-Identifier: LGPL-3.0-or-later
// gpuload: a separate process that keeps the GPU busy (~100 %) with long compute or fragment work, to test
// M4DX and native Metal synchronisation under external GPU contention (research/gpu_wait_contention.md;
// stands in for a live HZD run, which loads an M2 Pro / M5 Max GPU to ~100 %).
// Each command buffer runs about <ms> ms of ALU work; <depth> command buffers are kept in flight.
//   compute   one dispatch over the whole GPU (a dependent FMA loop per thread)
//   fragment  a full-screen triangle into a 3840x2160 RGBA16F target with the same loop per pixel
//   mixed     alternates the two
// The loop count is calibrated in the first second so a command buffer takes about <ms> ms when the GPU
// is otherwise idle. Prints the achieved GPU busy fraction (sum of GPUEnd - GPUStart / wall) every 2 s.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/gpuload.m -o gpuload
// Usage: gpuload [seconds (default 60)] [compute|fragment|mixed (default fragment)] [ms per CB (default 8)]
//                [depth (default 3)]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

static double now_s(void)
{
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom / 1e9;
}

static const char *SRC =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "static float spin(float x, uint iters) {\n"
    "  float a = x, b = x * 0.5f + 1.0f;\n"
    "  for (uint i = 0; i < iters; i++) { a = fma(a, 0.999f, b); b = fma(b, 1.0001f, -a * 1e-4f); }\n"
    "  return a + b;\n"
    "}\n"
    "kernel void load_cs(device float *out [[buffer(0)]], constant uint &iters [[buffer(1)]], uint id [[thread_position_in_grid]]) {\n"
    "  float v = spin(float(id & 1023) * 1e-3f, iters);\n"
    "  if (v == 12345.678f) out[id & 1023] = v;\n"
    "}\n"
    "struct VO { float4 pos [[position]]; };\n"
    "vertex VO load_vs(uint vid [[vertex_id]]) {\n"
    "  float2 p = float2((vid << 1) & 2, vid & 2);\n"
    "  VO o; o.pos = float4(p * 2.0f - 1.0f, 0.0f, 1.0f); return o;\n"
    "}\n"
    "fragment half4 load_fs(VO in [[stage_in]], constant uint &iters [[buffer(0)]]) {\n"
    "  float v = spin(in.pos.x * 1e-3f + in.pos.y * 1e-4f, iters);\n"
    "  return half4(half(v * 1e-6f), 0.0h, 0.0h, 1.0h);\n"
    "}\n";

static atomic_uint_fast64_t busy_ns;
static atomic_int inflight;

int main(int argc, char **argv)
{
    @autoreleasepool {
        double seconds = argc > 1 ? atof(argv[1]) : 60;
        const char *mode = argc > 2 ? argv[2] : "fragment";
        double target_ms = argc > 3 ? atof(argv[3]) : 8;
        int depth = argc > 4 ? atoi(argv[4]) : 3;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:@(SRC) options:nil error:&err];
        if (!lib) { fprintf(stderr, "gpuload: %s\n", err.localizedDescription.UTF8String); return 1; }
        id<MTLComputePipelineState> cps = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"load_cs"] error:&err];
        MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
        rd.vertexFunction = [lib newFunctionWithName:@"load_vs"];
        rd.fragmentFunction = [lib newFunctionWithName:@"load_fs"];
        rd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA16Float;
        id<MTLRenderPipelineState> rps = [dev newRenderPipelineStateWithDescriptor:rd error:&err];
        if (!cps || !rps) { fprintf(stderr, "gpuload: pipeline: %s\n", err.localizedDescription.UTF8String); return 1; }
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float width:3840 height:2160 mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget;
        td.storageMode = MTLStorageModePrivate;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        id<MTLBuffer> out = [dev newBufferWithLength:4096 options:MTLResourceStorageModePrivate];
        id<MTLCommandQueue> q = [dev newCommandQueue];
        const NSUInteger threads = 1u << 20; // compute grid
        uint32_t *iters = calloc(2, sizeof *iters); iters[0] = 256; iters[1] = 64; // [compute, fragment], calibrated below
        dispatch_semaphore_t slots = dispatch_semaphore_create(depth);
        __block uint64_t errors = 0;

        // One command buffer of kind k (0 compute, 1 fragment); returns its GPU time if `wait`.
        double (^submit)(int, BOOL) = ^double(int k, BOOL wait) {
            id<MTLCommandBuffer> cb = [q commandBuffer];
            if (k == 0) {
                id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
                [e setComputePipelineState:cps];
                [e setBuffer:out offset:0 atIndex:0];
                [e setBytes:&iters[0] length:4 atIndex:1];
                [e dispatchThreads:MTLSizeMake(threads, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
                [e endEncoding];
            } else {
                MTLRenderPassDescriptor *p = [MTLRenderPassDescriptor renderPassDescriptor];
                p.colorAttachments[0].texture = rt;
                p.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                p.colorAttachments[0].storeAction = MTLStoreActionStore;
                id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:p];
                [e setRenderPipelineState:rps];
                [e setFragmentBytes:&iters[1] length:4 atIndex:0];
                [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                [e endEncoding];
            }
            if (!wait) {
                atomic_fetch_add(&inflight, 1);
                [cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
                    if (c.error) {
                        if (errors++ < 10) fprintf(stderr, "gpuload: CB error %ld: %s\n", (long)c.error.code, c.error.localizedDescription.UTF8String);
                    }
                    atomic_fetch_add(&busy_ns, (uint64_t)((c.GPUEndTime - c.GPUStartTime) * 1e9));
                    atomic_fetch_sub(&inflight, 1);
                    dispatch_semaphore_signal(slots);
                }];
            }
            [cb commit];
            if (!wait) return 0;
            [cb waitUntilCompleted];
            return (cb.GPUEndTime - cb.GPUStartTime) * 1e3;
        };

        int kinds[2] = { strcmp(mode, "fragment") != 0, strcmp(mode, "compute") != 0 };
        for (int k = 0; k < 2; k++) {
            if (!kinds[k]) continue;
            for (int i = 0; i < 12; i++) { // scale until within 20 % of the target
                double ms = submit(k, YES);
                if (ms <= 0) break;
                double f = target_ms / ms;
                if (f > 0.8 && f < 1.25 && i > 1) break;
                double n = iters[k] * (f > 16 ? 16 : f);
                iters[k] = n < 1 ? 1 : n > 4e8 ? 4e8 : (uint32_t)n;
            }
            printf("gpuload: %s %u iterations ~ %.1f ms per command buffer (idle GPU)\n", k ? "fragment" : "compute", iters[k], submit(k, YES));
        }
        fflush(stdout);
        double t0 = now_s(), last = t0;
        uint64_t last_busy = 0, n = 0;
        while (now_s() - t0 < seconds) {
            dispatch_semaphore_wait(slots, DISPATCH_TIME_FOREVER);
            int k = kinds[0] && kinds[1] ? (int)(n & 1) : kinds[1];
            submit(k, NO);
            n++;
            double t = now_s();
            if (t - last >= 2) {
                uint64_t b = atomic_load(&busy_ns);
                printf("gpuload: t=%.0fs busy %.0f %% (%llu CBs)\n", t - t0, (double)(b - last_busy) / 1e9 / (t - last) * 100, (unsigned long long)n);
                fflush(stdout);
                last = t;
                last_busy = b;
            }
        }
        while (atomic_load(&inflight) > 0) usleep(1000);
        printf("gpuload: done, %llu command buffers, %llu errors\n", (unsigned long long)n, (unsigned long long)errors);
    }
    return 0;
}
