// SPDX-License-Identifier: LGPL-3.0-or-later
// vfover: which Metal 4 barriers keep the next pass's vertex work from overlapping this pass's fragment work, when both share the depth buffer (depth prepass, then G-buffer)?
// K pairs: A_i depth-only pass with heavy fragment shader (discard), B_i vertex-heavy pass with colour targets and the same depth buffer (Load/Store). GPU time of all pairs, median of R. Full overlap: about max(V,F) per pair, none: V + F.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation vfover.m -o vfover
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
static NSString *src=@"#include <metal_stdlib>\nusing namespace metal; struct V{float4 p [[position]];}; struct P{uint it;uint vit;};"
"vertex V vf(uint i [[vertex_id]]){float2 p=float2((i<<1)&2,i&2);V o;o.p=float4(p*2-1,0.5,1);return o;}"
"fragment void fd(V in [[stage_in]],constant P&p [[buffer(0)]]){float x=in.p.x*1e-4;for(uint i=0;i<p.it;i++)x=fract(x*1.0001+0.37);if(x>2)discard_fragment();}"
"vertex V vh(uint i [[vertex_id]],constant P&p [[buffer(0)]]){float x=float(i)*1e-6;for(uint k=0;k<p.vit;k++)x=fract(x*1.0001+0.37);V o;o.p=float4(2+x,2,0.5,1);return o;}"
"struct O{float4 a [[color(0)]];float4 b [[color(1)]];}; fragment O fc(V in [[stage_in]]){O o;o.a=0.5;o.b=0.25;return o;}";
#define F MTLStageFragment
#define G (MTLStageVertex|MTLStageObject|MTLStageMesh)
#define REN (G|F|MTLStageTile)
#define REST (F|MTLStageTile|MTLStageDispatch|MTLStageBlit)
#define DEV MTL4VisibilityOptionDevice
int main(int c,char**v){@autoreleasepool{
 id<MTLDevice> d=MTLCreateSystemDefaultDevice(); NSError*e=nil; id<MTL4CommandQueue> q=[d newMTL4CommandQueue];
 MTLCompileOptions*mo=[MTLCompileOptions new]; id<MTLLibrary> L=[d newLibraryWithSource:src options:mo error:&e]; if(!L){NSLog(@"%@",e);return 1;}
 id<MTL4Compiler> comp=[d newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&e];
 id<MTLRenderPipelineState>(^mk)(NSString*,NSString*,int)=^(NSString*a,NSString*b,int col){MTL4RenderPipelineDescriptor*p=[MTL4RenderPipelineDescriptor new];MTL4LibraryFunctionDescriptor*x=[MTL4LibraryFunctionDescriptor new];x.library=L;x.name=a;p.vertexFunctionDescriptor=x;x=[MTL4LibraryFunctionDescriptor new];x.library=L;x.name=b;p.fragmentFunctionDescriptor=x;
  for(int i=0;i<col;i++)p.colorAttachments[i].pixelFormat=MTLPixelFormatRGBA8Unorm; NSError*er=nil; id r=[comp newRenderPipelineStateWithDescriptor:p compilerTaskOptions:nil error:&er]; if(!r)NSLog(@"%@",er); return (id<MTLRenderPipelineState>)r;};
 id<MTLRenderPipelineState> pA=mk(@"vf",@"fd",0),pV=mk(@"vh",@"fc",2),pC=mk(@"vf",@"fc",2);
 int W=1814,H=1020; MTLTextureDescriptor*td=[MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatDepth32Float_Stencil8 width:W height:H mipmapped:NO]; td.usage=MTLTextureUsageRenderTarget|MTLTextureUsageShaderRead; td.storageMode=MTLStorageModePrivate; id<MTLTexture> dz=[d newTextureWithDescriptor:td],dz2=[d newTextureWithDescriptor:td];
 td.pixelFormat=MTLPixelFormatRGBA8Unorm; id<MTLTexture> t0=[d newTextureWithDescriptor:td],t1=[d newTextureWithDescriptor:td];
 id<MTLBuffer> b=[d newBufferWithLength:256 options:0]; uint32_t*pp=b.contents; pp[0]=c>1?atoi(v[1]):60; pp[1]=c>2?atoi(v[2]):60; int VN=c>3?atoi(v[3]):300000;
 MTLResidencySetDescriptor*rd=[MTLResidencySetDescriptor new]; id<MTLResidencySet> rs=[d newResidencySetWithDescriptor:rd error:&e]; for(id x in @[dz,dz2,t0,t1,b])[rs addAllocation:x]; [rs commit]; [rs requestResidency]; [q addResidencySet:rs];
 MTL4ArgumentTableDescriptor*ad=[MTL4ArgumentTableDescriptor new]; ad.maxBufferBindCount=1; id<MTL4ArgumentTable> at=[d newArgumentTableWithDescriptor:ad error:&e]; [at setAddress:b.gpuAddress atIndex:0];
 MTLDepthStencilDescriptor*dd=[MTLDepthStencilDescriptor new]; dd.depthCompareFunction=MTLCompareFunctionAlways; dd.depthWriteEnabled=YES; id<MTLDepthStencilState> ds=[d newDepthStencilStateWithDescriptor:dd];
 const char*names[]={"A only (F)","B only (V)","no barrier","Q F->F at B's start","P render->rest at A's end","P F->rest at A's end","p geo->geo at A's end","p geo->geo + P render->rest","p geo->geo + P F->rest","p + P render->rest + Q F->F  (M4DX)","p + P F->rest + Q F->F","P F->F only, at A's end","M4DX set, own depth buffer for B","M4DX set, A and B in two command buffers","P render->rest, visibility None","Q F->F, visibility None","P all->all (full)","M4DX set, separate commits","p geo->geo None + P F->rest","M4DX set, B depth read-only load/dontcare","P at A + consumer q geo->geo at B","P at A + q geo->geo and Q F->F at B","p at A + Q F->F at B (no P)","p at A + Q (render->F) at B","q geo->geo and Q F->F at B, nothing at A","one Q (geo|F)->F at B + p at A","P at A, Q F->F at B, no geo order","p at A's end, P in an empty encoder after A","p at A's end, P as compute encoder after A","P at A, q geo->geo before B's draw 2 only"};
 int N=sizeof names/sizeof*names,K=6,R=15; NSMutableArray*als=[NSMutableArray new]; for(int i=0;i<4*K;i++)[als addObject:[d newCommandAllocator]]; id<MTLSharedEvent> ev=[d newSharedEvent]; __block uint64_t val=0;
 double res[32][64];
 for(int r=0;r<R+2;r++)for(int m=0;m<N;m++){ @autoreleasepool{
  for(id<MTL4CommandAllocator> a in als)[a reset]; NSMutableArray*cbs=[NSMutableArray new]; __block id<MTL4CommandBuffer> cb=nil; __block int ai=0;
  void(^beg)(void)=^{cb=[d newCommandBuffer];[cb beginCommandBufferWithAllocator:als[ai++]];}; void(^fin)(void)=^{[cb endCommandBuffer];[cbs addObject:cb];cb=nil;};
  beg(); BOOL two=m==13||m==17;
  for(int k=0;k<K;k++){
   if(m!=1){ MTL4RenderPassDescriptor*rp=[MTL4RenderPassDescriptor new]; rp.depthAttachment.texture=dz; rp.depthAttachment.loadAction=MTLLoadActionLoad; rp.depthAttachment.storeAction=MTLStoreActionStore; rp.stencilAttachment.texture=dz; rp.stencilAttachment.loadAction=MTLLoadActionLoad; rp.stencilAttachment.storeAction=MTLStoreActionStore;
    id<MTL4RenderCommandEncoder> en=[cb renderCommandEncoderWithDescriptor:rp]; if(k)[en barrierAfterQueueStages:MTLStageAll beforeStages:REN visibilityOptions:DEV];   // pairs never overlap each other
    [en setRenderPipelineState:pA];[en setDepthStencilState:ds];[en setArgumentTable:at atStages:MTLRenderStageVertex|MTLRenderStageFragment];[en drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    if(m==22||m==23||m==25||m==27||m==28||m==6||m==7||m==8||m==9||m==10||m==12||m==13||m==17||m==19)[en barrierAfterStages:G beforeQueueStages:G visibilityOptions:DEV];
    if(m==18)[en barrierAfterStages:G beforeQueueStages:G visibilityOptions:MTL4VisibilityOptionNone];
    if(m==20||m==21||m==26||m==29||m==4||m==7||m==9||m==12||m==13||m==17||m==19)[en barrierAfterStages:REN beforeQueueStages:REST visibilityOptions:DEV];
    if(m==14)[en barrierAfterStages:REN beforeQueueStages:REST visibilityOptions:MTL4VisibilityOptionNone];
    if(m==5||m==8||m==10||m==18)[en barrierAfterStages:F beforeQueueStages:REST visibilityOptions:DEV];
    if(m==11)[en barrierAfterStages:F beforeQueueStages:F visibilityOptions:DEV];
    if(m==16)[en barrierAfterStages:MTLStageAll beforeQueueStages:MTLStageAll visibilityOptions:DEV];
    [en endEncoding]; }
   if(two){fin();beg();}
   if(m==28){id<MTL4ComputeCommandEncoder> ce=[cb computeCommandEncoder];[ce barrierAfterQueueStages:REN beforeStages:MTLStageDispatch|MTLStageBlit visibilityOptions:DEV];[ce barrierAfterStages:MTLStageDispatch|MTLStageBlit beforeQueueStages:REST visibilityOptions:DEV];[ce endEncoding];}
   if(m==27){MTL4RenderPassDescriptor*rp=[MTL4RenderPassDescriptor new];rp.renderTargetWidth=16;rp.renderTargetHeight=16;rp.defaultRasterSampleCount=1;id<MTL4RenderCommandEncoder> en=[cb renderCommandEncoderWithDescriptor:rp];[en barrierAfterQueueStages:REN beforeStages:F visibilityOptions:DEV];[en barrierAfterStages:F beforeQueueStages:REST visibilityOptions:DEV];[en endEncoding];}
   if(m!=0){ id<MTLTexture> z=m==12?dz2:dz; MTL4RenderPassDescriptor*rp=[MTL4RenderPassDescriptor new]; rp.depthAttachment.texture=z; rp.depthAttachment.loadAction=MTLLoadActionLoad; rp.depthAttachment.storeAction=m==19?MTLStoreActionDontCare:MTLStoreActionStore; rp.stencilAttachment.texture=z; rp.stencilAttachment.loadAction=MTLLoadActionLoad; rp.stencilAttachment.storeAction=MTLStoreActionStore;
    rp.colorAttachments[0].texture=t0; rp.colorAttachments[1].texture=t1; for(int i=0;i<2;i++){rp.colorAttachments[i].loadAction=MTLLoadActionLoad;rp.colorAttachments[i].storeAction=MTLStoreActionStore;}
    id<MTL4RenderCommandEncoder> en=[cb renderCommandEncoderWithDescriptor:rp];
    if(m==1&&k)[en barrierAfterQueueStages:MTLStageAll beforeStages:REN visibilityOptions:DEV];
    if(m==3||m==9||m==10||m==12||m==13||m==17||m==19)[en barrierAfterQueueStages:F beforeStages:F visibilityOptions:DEV];
    if(m==21||m==22||m==24||m==26)[en barrierAfterQueueStages:F beforeStages:F visibilityOptions:DEV];
    if(m==23||m==25)[en barrierAfterQueueStages:G|F beforeStages:F visibilityOptions:DEV];
    if(m==20||m==21||m==24)[en barrierAfterQueueStages:G beforeStages:G visibilityOptions:DEV];
    if(m==15)[en barrierAfterQueueStages:F beforeStages:F visibilityOptions:MTL4VisibilityOptionNone];
    [en setDepthStencilState:ds];[en setArgumentTable:at atStages:MTLRenderStageVertex|MTLRenderStageFragment];[en setRenderPipelineState:pV];[en drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:VN];[en setRenderPipelineState:pC];[en drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];[en endEncoding]; }
   if(two&&k<K-1){fin();beg();}
  }
  fin(); int n=(int)cbs.count; __block double s=1e30,en=0; dispatch_group_t g=dispatch_group_create();
  void(^ci)(NSArray*)=^(NSArray*a){MTL4CommitOptions*o=[MTL4CommitOptions new];dispatch_group_enter(g);[o addFeedbackHandler:^(id<MTL4CommitFeedback> f){@synchronized(ev){if(f.error)NSLog(@"GPU error %@",f.error);s=MIN(s,f.GPUStartTime);en=MAX(en,f.GPUEndTime);}dispatch_group_leave(g);}];
   __unsafe_unretained id<MTL4CommandBuffer> arr[64]; for(NSUInteger i=0;i<a.count;i++)arr[i]=a[i]; [q commit:arr count:a.count options:o];};
  if(m==17)for(int i=0;i<n;i++)ci(@[cbs[i]]); else ci(cbs);
  val++; [q signalEvent:ev value:val]; if(![ev waitUntilSignaledValue:val timeoutMS:5000]){printf("timeout in case %d\n",m);return 2;} dispatch_group_wait(g,DISPATCH_TIME_FOREVER);
  if(r>=2)res[m][r-2]=(en-s)*1e3/K; } }
 for(int m=0;m<N;m++){ for(int i=0;i<R;i++)for(int j=i+1;j<R;j++)if(res[m][j]<res[m][i]){double t=res[m][i];res[m][i]=res[m][j];res[m][j]=t;} printf("%-46s %6.3f ms per pair (%.3f-%.3f)\n",names[m],res[m][R/2],res[m][1],res[m][R-2]); }
}return 0;}
