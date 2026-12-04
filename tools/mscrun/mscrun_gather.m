// SPDX-License-Identifier: LGPL-2.1-or-later
// Build: clang -fobjc-arc -I/usr/local/include -framework Metal -framework Foundation tools/mscrun/mscrun_gather.m -o mscrun_gather
// Run:   metal-shaderconverter tests/gather/gather_cs.dxil -o g.metallib && ./mscrun_gather g.metallib
// Expected rows (Gather, Red, Green, Blue, Alpha): 145 161 97 81 / 145 161 97 81 / 149 165 101 85 / 153 169 105 89 / 157 173 109 93
// Runs MSC's own output for tests/gather/gather_cs.dxil natively (Metal 3 API, default TLAB layout from reflection).
#import <Metal/Metal.h>
#define IR_PRIVATE_IMPLEMENTATION
#include <metal_irconverter_runtime/metal_irconverter_runtime.h>
#include <stdio.h>
int main(int argc, char **argv) {
  id<MTLDevice> d = MTLCreateSystemDefaultDevice(); NSError *e = nil;
  id<MTLLibrary> l = [d newLibraryWithURL:[NSURL fileURLWithPath:@(argv[1])] error:&e]; if (!l) { printf("lib %s\n", e.description.UTF8String); return 1; }
  id<MTLComputePipelineState> p = [d newComputePipelineStateWithFunction:[l newFunctionWithName:@"main"] error:&e]; if (!p) { printf("pso %s\n", e.description.UTF8String); return 1; }
  MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:4 height:4 mipmapped:NO];
  id<MTLTexture> t = [d newTextureWithDescriptor:td]; uint8_t px[64]; for (int i = 0; i < 16; i++) for (int c = 0; c < 4; c++) px[i*4+c] = 16*i + 4*c + 1;
  [t replaceRegion:MTLRegionMake2D(0,0,4,4) mipmapLevel:0 withBytes:px bytesPerRow:16];
  MTLSamplerDescriptor *sd = [MTLSamplerDescriptor new]; sd.minFilter = sd.magFilter = MTLSamplerMinMagFilterLinear; sd.supportArgumentBuffers = YES;
  id<MTLSamplerState> s = [d newSamplerStateWithDescriptor:sd];
  id<MTLBuffer> o = [d newBufferWithLength:80 options:MTLResourceStorageModeShared]; memset(o.contents, 0, 80);
  id<MTLBuffer> tlab = [d newBufferWithLength:72 options:MTLResourceStorageModeShared];
  IRDescriptorTableEntry *ent = (IRDescriptorTableEntry *)tlab.contents;
  IRDescriptorTableSetTexture(&ent[0], t, 0.0f, 0);
  IRDescriptorTableSetBuffer(&ent[1], o.gpuAddress, 0);
  IRDescriptorTableSetSampler(&ent[2], s, 0.0f);
  id<MTLCommandBuffer> cb = [[d newCommandQueue] commandBuffer]; id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoder];
  [ce setComputePipelineState:p]; [ce setBuffer:tlab offset:0 atIndex:kIRArgumentBufferBindPoint];
  [ce useResource:t usage:MTLResourceUsageRead]; [ce useResource:o usage:MTLResourceUsageWrite];
  [ce dispatchThreadgroups:MTLSizeMake(1,1,1) threadsPerThreadgroup:MTLSizeMake(1,1,1)]; [ce endEncoding]; [cb commit]; [cb waitUntilCompleted];
  float *f = o.contents; for (int i = 0; i < 5; i++) printf("%d: %.0f %.0f %.0f %.0f\n", i, f[i*4]*255, f[i*4+1]*255, f[i*4+2]*255, f[i*4+3]*255);
  printf("%s, cb status %ld %s\n", d.name.UTF8String, (long)cb.status, cb.error ? cb.error.description.UTF8String : "");
}
