// SPDX-License-Identifier: LGPL-3.0-or-later
// vfcheck: is "vertex waits for compute" really kept? A slow compute pass writes round number r into a buffer; a render pass draws something else first, then a draw whose vertex shader counts stale values.
// Arms: no wait / queue barrier / fence, each at the start of the pass or in its middle, and a producer barrier at the compute encoder's end. A fragment wait F->F is at the pass start in every arm, as in M4DX. "no wait" must show stale values, or the test proves nothing.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation vfcheck.m -o vfcheck   Run: vfcheck [rounds] [compute loops]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
static NSString*src=@"#include <metal_stdlib>\nusing namespace metal; struct P{uint r;uint it;};struct V{float4 p [[position]];};"
"kernel void wr(device uint*o [[buffer(0)]],constant P&p [[buffer(1)]],uint i [[thread_position_in_grid]]){float x=i*1e-6;for(uint k=0;k<p.it;k++)x=fract(x*1.0001+0.37);o[i]=p.r+(x>2?1:0);}"
"vertex V v0(uint i [[vertex_id]]){float2 p=float2((i<<1)&2,i&2);V o;o.p=float4(p*2-1,0.5,1);return o;} fragment float4 f0(){return 0.5;}"
"vertex V v1(uint i [[vertex_id]],device uint*b [[buffer(0)]],constant P&p [[buffer(1)]],device atomic_uint*c [[buffer(2)]]){if(b[i&16383]!=p.r)atomic_fetch_add_explicit(c,1,memory_order_relaxed);V o;o.p=float4(2,2,0.5,1);return o;}";
#define F MTLStageFragment
#define G (MTLStageVertex|MTLStageObject|MTLStageMesh)
#define DEV MTL4VisibilityOptionDevice
int main(int c,char**v){@autoreleasepool{ setbuf(stdout,0);
 int R=c>1?atoi(v[1]):300,IT=c>2?atoi(v[2]):3000; id<MTLDevice> d=MTLCreateSystemDefaultDevice(); NSError*e=nil; id<MTL4CommandQueue> q=[d newMTL4CommandQueue]; id<MTLLibrary> L=[d newLibraryWithSource:src options:nil error:&e]; if(!L){NSLog(@"%@",e);return 1;}
 id<MTL4Compiler> comp=[d newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e]; id<MTLComputePipelineState> cp=[d newComputePipelineStateWithFunction:[L newFunctionWithName:@"wr"] error:&e];
 id<MTLRenderPipelineState>(^mk)(NSString*)=^(NSString*n){MTL4RenderPipelineDescriptor*p=[MTL4RenderPipelineDescriptor new];MTL4LibraryFunctionDescriptor*x=[MTL4LibraryFunctionDescriptor new];x.library=L;x.name=n;p.vertexFunctionDescriptor=x;x=[MTL4LibraryFunctionDescriptor new];x.library=L;x.name=@"f0";p.fragmentFunctionDescriptor=x;p.colorAttachments[0].pixelFormat=MTLPixelFormatRGBA8Unorm;NSError*er=nil;id r=[comp newRenderPipelineStateWithDescriptor:p compilerTaskOptions:nil error:&er];if(!r)NSLog(@"%@",er);return (id<MTLRenderPipelineState>)r;};
 id<MTLRenderPipelineState> p0=mk(@"v0"),p1=mk(@"v1"); MTLTextureDescriptor*td=[MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:1024 height:1024 mipmapped:NO]; td.usage=MTLTextureUsageRenderTarget; td.storageMode=MTLStorageModePrivate; id<MTLTexture> t=[d newTextureWithDescriptor:td];
 id<MTLBuffer> b=[d newBufferWithLength:65536 options:0],pb=[d newBufferWithLength:256 options:0],cb0=[d newBufferWithLength:256 options:0]; id<MTLResidencySet> rs=[d newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e]; for(id x in @[b,pb,cb0,t])[rs addAllocation:x]; [rs commit];[rs requestResidency];[q addResidencySet:rs];
 MTL4ArgumentTableDescriptor*ad=[MTL4ArgumentTableDescriptor new]; ad.maxBufferBindCount=3; id<MTL4ArgumentTable> at=[d newArgumentTableWithDescriptor:ad error:&e]; [at setAddress:b.gpuAddress atIndex:0];[at setAddress:pb.gpuAddress atIndex:1];[at setAddress:cb0.gpuAddress atIndex:2];
 id<MTL4CommandAllocator> al=[d newCommandAllocator]; id<MTLFence> fe=[d newFence]; id<MTLSharedEvent> ev=[d newSharedEvent]; uint64_t val=0; uint32_t*pp=pb.contents,*cn=cb0.contents; pp[1]=IT; uint32_t r=1;
 const char*names[]={"no wait","queue barrier at the start","queue barrier mid-pass","fence at the start","fence mid-pass","producer at the compute end"};
 for(int m=0;m<6;m++){ uint64_t stale=0; int bad=0; for(int k=0;k<R;k++){@autoreleasepool{ r++; pp[0]=r; cn[0]=0; [al reset]; id<MTL4CommandBuffer> cb=[d newCommandBuffer]; [cb beginCommandBufferWithAllocator:al];
   id<MTL4ComputeCommandEncoder> ce=[cb computeCommandEncoder]; [ce setComputePipelineState:cp];[ce setArgumentTable:at];[ce dispatchThreads:MTLSizeMake(16384,1,1) threadsPerThreadgroup:MTLSizeMake(64,1,1)]; if(m==3||m==4)[ce updateFence:fe afterEncoderStages:MTLStageDispatch]; if(m==5)[ce barrierAfterStages:MTLStageDispatch beforeQueueStages:G visibilityOptions:DEV]; [ce endEncoding];
   MTL4RenderPassDescriptor*rp=[MTL4RenderPassDescriptor new]; rp.colorAttachments[0].texture=t; rp.colorAttachments[0].loadAction=MTLLoadActionClear; rp.colorAttachments[0].storeAction=MTLStoreActionStore; id<MTL4RenderCommandEncoder> en=[cb renderCommandEncoderWithDescriptor:rp]; [en setArgumentTable:at atStages:MTLRenderStageVertex|MTLRenderStageFragment];
   [en barrierAfterQueueStages:F beforeStages:F visibilityOptions:DEV]; if(m==1)[en barrierAfterQueueStages:MTLStageDispatch beforeStages:G visibilityOptions:DEV]; if(m==3)[en waitForFence:fe beforeEncoderStages:MTLStageVertex];
   [en setRenderPipelineState:p0];[en drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3]; if(m==2)[en barrierAfterQueueStages:MTLStageDispatch beforeStages:G visibilityOptions:DEV]; if(m==4)[en waitForFence:fe beforeEncoderStages:MTLStageVertex];
   [en setRenderPipelineState:p1];[en drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:49152];[en endEncoding];[cb endCommandBuffer];
   MTL4CommitOptions*o=[MTL4CommitOptions new]; [o addFeedbackHandler:^(id<MTL4CommitFeedback> f){if(f.error)NSLog(@"GPU error %@",f.error);}]; __unsafe_unretained id<MTL4CommandBuffer> a[1]={cb}; [q commit:a count:1 options:o]; val++; [q signalEvent:ev value:val]; if(![ev waitUntilSignaledValue:val timeoutMS:5000]){printf("timeout, arm %d\n",m);return 2;} if(cn[0]){bad++;stale+=cn[0];} }}
  printf("%-30s rounds with stale values %4d of %d, stale reads %llu\n",names[m],bad,R,stale); }
}return 0;}
