// SPDX-License-Identifier: LGPL-3.0-or-later
// descheap: what it costs to WRITE descriptors into a shader-visible heap, and for the GPU to read them, in write-combined and in
// cached shared memory (bench/descread.m has the CPU's reads). Each round the CPU writes every table (24 bytes a slot, copied
// from plain memory, as CopyDescriptors does), then a compute pass reads 8 slots of a table per thread, tables in random order.
// Build: clang -arch x86_64 -O2 -fobjc-arc -framework Metal -framework Foundation bench/descheap.m -o descheap    (Rosetta; or -arch arm64)
// Run:   descheap      (a few seconds)
#import <Metal/Metal.h>
#include <mach/mach_time.h>
enum { TABLES = 65536, SLOTS = 16, SLOT = 24, ROUNDS = 41, THREADS = 1 << 20 };
static double ns(void) { static mach_timebase_info_data_t tb; if (!tb.denom) mach_timebase_info(&tb); return (double)mach_absolute_time() * tb.numer / tb.denom; }
static double mid(double *v, int n, double q) { qsort_b(v, n, sizeof *v, ^int(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }); return v[(int)(q * (n - 1))]; }
int main(void) { @autoreleasepool {
    id<MTLDevice> D = MTLCreateSystemDefaultDevice(); NSError *e = nil;
    id<MTLLibrary> L = [D newLibraryWithSource:@"#include <metal_stdlib>\nusing namespace metal;\n"
        "kernel void k(device const packed_uint3 *h [[buffer(0)]], device atomic_uint *o [[buffer(1)]], uint i [[thread_position_in_grid]]) {\n"
        "  uint t = (i * 2654435761u) % 65536u, s = 0; for (uint j = 0; j < 8; j++) s += h[(t * 16 + j) * 2].y; if (s == 12345u) atomic_fetch_add_explicit(o, 1, memory_order_relaxed); }"
        options:nil error:&e];
    if (!L) { NSLog(@"%@", e); return 1; }
    id<MTLComputePipelineState> P = [D newComputePipelineStateWithFunction:[L newFunctionWithName:@"k"] error:&e];
    id<MTLCommandQueue> Q = [D newCommandQueue]; id<MTLBuffer> O = [D newBufferWithLength:16 options:0];
    NSUInteger bytes = (NSUInteger)TABLES * SLOTS * SLOT;
    id<MTLBuffer> B[2] = { [D newBufferWithLength:bytes options:MTLResourceStorageModeShared | MTLResourceCPUCacheModeWriteCombined], [D newBufferWithLength:bytes options:MTLResourceStorageModeShared] };
    uint64_t *src = malloc(1024 * SLOT);
    static double w[2][ROUNDS], g[2][ROUNDS];
    for (int r = -2; r < ROUNDS; r++) for (int m = 0; m < 2; m++) {
        int k = (r & 1) ? 1 - m : m;
        for (int i = 0; i < 1024 * 3; i++) src[i] = i + r;
        uint8_t *p = B[k].contents; double t = ns();
        for (int i = 0; i < TABLES * SLOTS; i++) memcpy(p + (size_t)i * SLOT, (uint8_t *)src + (i & 1023) * SLOT, SLOT);
        t = (ns() - t) / (TABLES * SLOTS);
        id<MTLCommandBuffer> cb = [Q commandBuffer]; id<MTLComputeCommandEncoder> c = [cb computeCommandEncoder];
        [c setComputePipelineState:P]; [c setBuffer:B[k] offset:0 atIndex:0]; [c setBuffer:O offset:0 atIndex:1];
        [c dispatchThreads:MTLSizeMake(THREADS, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)]; [c endEncoding]; [cb commit]; [cb waitUntilCompleted];
        if (r >= 0) { w[k][r] = t; g[k][r] = (cb.GPUEndTime - cb.GPUStartTime) * 1e3; }
    }
    printf("# %s, %s\n", D.name.UTF8String, NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String);
    const char *n[] = { "write-combined", "cached" };
    for (int k = 0; k < 2; k++) { double a = mid(w[k], ROUNDS, .5), b = mid(g[k], ROUNDS, .5);
        printf("%-15s write %.2f ns a slot (quartiles %.2f-%.2f), GPU reads %.3f ms (%.3f-%.3f)\n", n[k], a, mid(w[k], ROUNDS, .25), mid(w[k], ROUNDS, .75), b, mid(g[k], ROUNDS, .25), mid(g[k], ROUNDS, .75)); }
} }
