// SPDX-License-Identifier: LGPL-3.0-or-later
// A kernel reads a texel of a read_write texture and then overwrites it with value + 1. Does the read ever return the new value?
// Texture buffer: 0 no fence; 1 fence before the read (what Metal Shader Converter emits); 2 a fence between read and write too;
// 3 plain device pointer; 4 fence before the read, atomic_thread_fence + simdgroup_barrier between (DeviceMemoryBarrier).
// 2D texture: 5 fence before the read; 6 fence between too. An atomic counts how often each dispatch ran.
//   clang -fobjc-arc -O2 -framework Metal -framework Foundation bench/uavorder.m -o /tmp/uavorder && /tmp/uavorder [seconds]
// Results: research/uav_order.md
#import <Metal/Metal.h>
static NSString *src = @"#include <metal_stdlib>\nusing namespace metal;\n"
"struct A { uint offset, data; };\n"
"template<int V> void body(texture_buffer<uint, access::read_write> t, device uint *p, device uint *out, device atomic_uint *runs, constant A &a) {\n"
"  uint v;\n"
"  if (V == 3) { v = p[a.offset]; p[a.offset] = a.data + 1; }\n"
"  else { if (V >= 1) t.fence(); v = t.read(a.offset).x; if (V == 2) t.fence(); if (V == 4) { atomic_thread_fence(mem_flags::mem_device | mem_flags::mem_texture, memory_order_seq_cst, thread_scope_simdgroup); simdgroup_barrier(mem_flags::mem_none); } t.write(uint4(a.data + 1), a.offset); }\n"
"  out[0] = v; atomic_fetch_add_explicit(runs, 1, memory_order_relaxed);\n}\n"
"#define K(n) kernel void k##n(texture_buffer<uint, access::read_write> t [[texture(0)]], device uint *p [[buffer(0)]], device uint *out [[buffer(1)]], device atomic_uint *runs [[buffer(2)]], constant A &a [[buffer(3)]]) { body<n>(t, p, out, runs, a); }\n"
"K(0) K(1) K(2) K(3) K(4)\n"
"template<int V> void body2(texture2d<uint, access::read_write> t, device uint *out, device atomic_uint *runs, constant A &a) { uint2 c = uint2(a.offset % 4096, a.offset / 4096 % 4096); t.fence(); uint v = t.read(c).x; if (V == 6) t.fence(); t.write(uint4(a.data + 1), c); out[0] = v; atomic_fetch_add_explicit(runs, 1, memory_order_relaxed); }\n"
"#define L(n) kernel void k##n(texture2d<uint, access::read_write> t [[texture(1)]], device uint *out [[buffer(1)]], device atomic_uint *runs [[buffer(2)]], constant A &a [[buffer(3)]]) { body2<n>(t, out, runs, a); }\n"
"L(5) L(6)\n";
int main(int argc, char **argv) { @autoreleasepool {
  double secs = argc > 1 ? atof(argv[1]) : 40;
  id<MTLDevice> d = MTLCreateSystemDefaultDevice(); NSError *e = nil;
  id<MTLLibrary> l = [d newLibraryWithSource:src options:nil error:&e]; if (!l) { NSLog(@"%@", e); return 1; }
  id<MTLCommandQueue> q = [d newCommandQueue];
  NSUInteger n = 1u << 28; // elements, 1 GiB
  id<MTLBuffer> big = [d newBufferWithLength:n * 4 options:MTLResourceStorageModePrivate];
  MTLTextureDescriptor *td = [MTLTextureDescriptor textureBufferDescriptorWithPixelFormat:MTLPixelFormatR32Uint width:n resourceOptions:MTLResourceStorageModePrivate usage:MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite];
  id<MTLTexture> t = [big newTextureWithDescriptor:td offset:0 bytesPerRow:n * 4];
  if (!t) { puts("no texture view"); return 1; }
  MTLTextureDescriptor *t2 = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Uint width:4096 height:4096 mipmapped:NO];
  t2.storageMode = MTLStorageModePrivate; t2.usage = MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite; id<MTLTexture> img = [d newTextureWithDescriptor:t2];
  enum { N = 64 };
  id<MTLBuffer> init = [d newBufferWithLength:4 * N options:0], out = [d newBufferWithLength:8 * N options:0];
  for (int v = 0; v < 7; v++) {
    id<MTLComputePipelineState> p = [d newComputePipelineStateWithFunction:[l newFunctionWithName:[NSString stringWithFormat:@"k%d", v]] error:&e];
    long total = 0, late = 0, other = 0, twice = 0; NSDate *t0 = [NSDate date];
    while (-[t0 timeIntervalSinceNow] < secs / 7) { @autoreleasepool {
      uint32_t *in = init.contents, *o = out.contents; memset(o, 0, 8 * N);
      id<MTLCommandBuffer> cb = [q commandBuffer];
      for (int i = 0; i < N; i++) {
        in[i] = 0x1000 * (i + 1); uint32_t a[2] = { (uint32_t)(n - 1 - i * 64), in[i] };
        id<MTLBlitCommandEncoder> b = [cb blitCommandEncoder];
        if (v < 5) [b copyFromBuffer:init sourceOffset:4 * i toBuffer:big destinationOffset:4ull * a[0] size:4];
        else [b copyFromBuffer:init sourceOffset:4 * i sourceBytesPerRow:4 sourceBytesPerImage:4 sourceSize:MTLSizeMake(1, 1, 1) toTexture:img destinationSlice:0 destinationLevel:0 destinationOrigin:MTLOriginMake(a[0] % 4096, a[0] / 4096 % 4096, 0)];
        [b endEncoding];
        id<MTLComputeCommandEncoder> c = [cb computeCommandEncoder];
        [c setComputePipelineState:p]; [c setTexture:t atIndex:0]; [c setTexture:img atIndex:1]; [c setBuffer:big offset:0 atIndex:0];
        [c setBuffer:out offset:8 * i atIndex:1]; [c setBuffer:out offset:8 * i + 4 atIndex:2]; [c setBytes:a length:8 atIndex:3];
        [c dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)]; [c endEncoding];
      }
      [cb commit]; [cb waitUntilCompleted];
      if (cb.error) { NSLog(@"%@", cb.error); return 1; }
      for (int i = 0; i < N; i++) { total++; late += o[2 * i] == in[i] + 1; other += o[2 * i] != in[i] && o[2 * i] != in[i] + 1; twice += o[2 * i + 1] != 1; }
    } }
    printf("variant %d: %ld dispatches, new value read %ld, other wrong %ld, not run once %ld\n", v, total, late, other, twice);
  }
} }
