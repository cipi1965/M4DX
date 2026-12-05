// SPDX-License-Identifier: LGPL-3.0-or-later
// Fixed GPU cost of one MTL4 barrier. One command buffer holds N small passes (compute encoders
// with one dispatch, or render encoders with one full-screen triangle into a 1920x1080 RGBA16F
// target). Variants put a different barrier before each pass. Cost per barrier =
// (GPU time of the variant - GPU time without barriers) / N.
// Build: clang -fobjc-arc -framework Metal -framework Foundation barcost.m -o barcost
#import <Metal/Metal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dispatch/dispatch.h>

static id<MTLDevice> d;
static id<MTL4CommandQueue> q;
static id<MTL4CommandAllocator> alloc;

typedef void (^Body)(id<MTL4CommandBuffer> cb);

static double run(Body body) {
  double best = 1e9;
  for (int rep = 0; rep < 7; rep++) {
    [alloc reset];
    id<MTL4CommandBuffer> cb = [d newCommandBuffer];
    [cb beginCommandBufferWithAllocator:alloc];
    body(cb);
    [cb endCommandBuffer];
    __block double t = 0;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    MTL4CommitOptions *o = [MTL4CommitOptions new];
    [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { t = f.GPUEndTime - f.GPUStartTime; dispatch_semaphore_signal(sem); }];
    id<MTL4CommandBuffer> arr[1] = { cb };
    [q commit:arr count:1 options:o];
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);
    if (rep > 0 && t < best) best = t;
  }
  return best * 1e6;
}

int main(int argc, char **argv) {
  int N = argc > 1 ? atoi(argv[1]) : 400;
  d = MTLCreateSystemDefaultDevice(); NSError *e = nil;
  q = [d newMTL4CommandQueue]; alloc = [d newCommandAllocator];
  id<MTLLibrary> l = [d newLibraryWithSource:@"#include <metal_stdlib>\nusing namespace metal;\n"
    "kernel void k(device uint *o [[buffer(0)]], uint i [[thread_position_in_grid]]) { o[i] = o[i] * 3u + 1u; }\n"
    "struct V { float4 p [[position]]; };\n"
    "vertex V vs(uint id [[vertex_id]]) { V v; float2 uv = float2((id << 1) & 2, id & 2); v.p = float4(uv * 2 - 1, 0, 1); return v; }\n"
    "fragment half4 fs(V v [[stage_in]]) { return half4(0.25h, 0.5h, 0.75h, 1); }\n"
    options:nil error:&e];
  if (!l) { printf("%s\n", e.description.UTF8String); return 1; }
  id<MTL4Compiler> comp = [d newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e];
  MTL4ComputePipelineDescriptor *cpd = [MTL4ComputePipelineDescriptor new];
  MTL4LibraryFunctionDescriptor *kf = [MTL4LibraryFunctionDescriptor new]; kf.name = @"k"; kf.library = l;
  cpd.computeFunctionDescriptor = kf;
  id<MTLComputePipelineState> cp = [comp newComputePipelineStateWithDescriptor:cpd compilerTaskOptions:nil error:&e];
  MTL4RenderPipelineDescriptor *rpd = [MTL4RenderPipelineDescriptor new];
  MTL4LibraryFunctionDescriptor *vf = [MTL4LibraryFunctionDescriptor new]; vf.name = @"vs"; vf.library = l;
  MTL4LibraryFunctionDescriptor *ff = [MTL4LibraryFunctionDescriptor new]; ff.name = @"fs"; ff.library = l;
  rpd.vertexFunctionDescriptor = vf; rpd.fragmentFunctionDescriptor = ff;
  rpd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA16Float;
  id<MTLRenderPipelineState> rp = [comp newRenderPipelineStateWithDescriptor:rpd compilerTaskOptions:nil error:&e];
  if (!cp || !rp) { printf("pipeline: %s\n", e.description.UTF8String); return 1; }
  const NSUInteger W = 1920, H = 1080, threads = 65536;
  id<MTLBuffer> buf = [d newBufferWithLength:threads * 4 options:MTLResourceStorageModePrivate];
  MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float width:W height:H mipmapped:NO];
  td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
  id<MTLTexture> rt = [d newTextureWithDescriptor:td];
  id<MTLResidencySet> rs = [d newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
  [rs addAllocation:buf]; [rs addAllocation:rt]; [rs commit]; [q addResidencySet:rs];
  MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 1;
  id<MTL4ArgumentTable> at = [d newArgumentTableWithDescriptor:atd error:&e];
  [at setAddress:buf.gpuAddress atIndex:0];
  MTL4RenderPassDescriptor *pass = [MTL4RenderPassDescriptor new];
  pass.colorAttachments[0].texture = rt; pass.colorAttachments[0].loadAction = MTLLoadActionLoad;
  pass.colorAttachments[0].storeAction = MTLStoreActionStore;

  MTLStages ALL = MTLStageDispatch | MTLStageBlit | MTLStageVertex | MTLStageFragment | MTLStageObject | MTLStageMesh | MTLStageTile;
  // Barrier kinds: 0 none, 1 queue All->first stage Device, 2 queue All->first None,
  // 3 queue narrow (same-kind stage -> same-kind stage) Device, 4 queue narrow None.
  const char *names[] = { "none", "queue All->X, Device", "queue All->X, no vis", "queue narrow, Device", "queue narrow, no vis" };
  for (int kind = 0; kind < 2; kind++) {
    double base = 0;
    for (int b = 0; b < 5; b++) {
      double t = run(^(id<MTL4CommandBuffer> cb) {
        for (int i = 0; i < N; i++) {
          id<MTL4CommandEncoder> enc;
          MTLStages first = kind == 0 ? MTLStageDispatch : MTLStageVertex;
          MTLStages narrowAfter = kind == 0 ? MTLStageDispatch : MTLStageFragment;
          MTLStages narrowBefore = kind == 0 ? MTLStageDispatch : MTLStageFragment;
          if (kind == 0) enc = [cb computeCommandEncoder]; else enc = [cb renderCommandEncoderWithDescriptor:pass];
          if (b == 1) [enc barrierAfterQueueStages:ALL beforeStages:first visibilityOptions:MTL4VisibilityOptionDevice];
          if (b == 2) [enc barrierAfterQueueStages:ALL beforeStages:first visibilityOptions:MTL4VisibilityOptionNone];
          if (b == 3) [enc barrierAfterQueueStages:narrowAfter beforeStages:narrowBefore visibilityOptions:MTL4VisibilityOptionDevice];
          if (b == 4) [enc barrierAfterQueueStages:narrowAfter beforeStages:narrowBefore visibilityOptions:MTL4VisibilityOptionNone];
          if (kind == 0) {
            id<MTL4ComputeCommandEncoder> ce = (id<MTL4ComputeCommandEncoder>)enc;
            [ce setComputePipelineState:cp]; [ce setArgumentTable:at];
            [ce dispatchThreads:MTLSizeMake(threads, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
          } else {
            id<MTL4RenderCommandEncoder> re = (id<MTL4RenderCommandEncoder>)enc;
            [re setRenderPipelineState:rp];
            [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
          }
          [enc endEncoding];
        }
      });
      if (b == 0) base = t;
      printf("%s %-8s %-24s total %8.0f us  per pass %6.1f us  barrier cost %6.1f us\n", d.name.UTF8String,
             kind == 0 ? "compute" : "render", names[b], t, t / N, (t - base) / N);
    }
  }
}
