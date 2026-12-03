// fvbarrier: is a Fragment->Vertex barrier inside ONE Metal 4 render encoder honoured?
// Draw 0's fragment shader writes 1 to buf[0]. Draw 1's vertex shader copies buf[0] to buf[1].
// With a working barrier, buf[1] == 1. Without one (or if ignored), buf[1] is usually 0 on TBDR.
// Also tests Vertex->Vertex (draw 0's VS writes buf[2] = 1, draw 1's VS copies it to buf[3]).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/fvbarrier.m -o bench/fvbarrier
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; uint iid [[flat]]; };
vertex VOut vs_main(uint vid [[vertex_id]], uint iid [[instance_id]], device atomic_uint *buf [[buffer(0)]]) {
    if (iid == 0 && vid == 0) atomic_store_explicit(&buf[2], 1u, memory_order_relaxed);
    if (iid == 1 && vid == 0) {
        atomic_store_explicit(&buf[1], atomic_load_explicit(&buf[0], memory_order_relaxed), memory_order_relaxed);
        atomic_store_explicit(&buf[3], atomic_load_explicit(&buf[2], memory_order_relaxed), memory_order_relaxed);
    }
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); o.iid = iid; return o;
}
fragment half4 fs_main(VOut in [[stage_in]], device atomic_uint *buf [[buffer(0)]]) {
    if (in.iid == 0) atomic_store_explicit(&buf[0], 1u, memory_order_relaxed);
    return half4(1);
}
)MSL";

int main(void) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.vertexFunction = [lib newFunctionWithName:@"vs_main"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_main"];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        id<MTLRenderPipelineState> ps = [dev newRenderPipelineStateWithDescriptor:pd error:&e]; if (!ps) { NSLog(@"%@", e); return 1; }
        id<MTL4CommandQueue> q = [dev newMTL4CommandQueue];
        id<MTL4CommandAllocator> al = [dev newCommandAllocator];
        id<MTLBuffer> buf = [dev newBufferWithLength:64 options:MTLResourceStorageModeShared];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:256 height:256 mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageRenderTarget;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:&e];
        [rs addAllocation:buf]; [rs addAllocation:rt]; [rs commit]; [q addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 1;
        id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
        [at setAddress:buf.gpuAddress atIndex:0];

        struct { const char *name; MTLStages after, before; } cases[] = {
            { "no barrier", 0, 0 },
            { "Fragment->Vertex", MTLStageFragment, MTLStageVertex },
            { "Vertex->Vertex", MTLStageVertex, MTLStageVertex },
            { "Fragment|Vertex->Vertex|Fragment", MTLStageFragment | MTLStageVertex, MTLStageVertex | MTLStageFragment },
        };
        const int TRIALS = 200;
        for (int c = 0; c < 4; c++) {
            int fv = 0, vv = 0;
            for (int t = 0; t < TRIALS; t++) @autoreleasepool {
                memset(buf.contents, 0, 64);
                [al reset];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer];
                [cb beginCommandBufferWithAllocator:al];
                MTL4RenderPassDescriptor *rp = [MTL4RenderPassDescriptor new];
                rp.colorAttachments[0].texture = rt;
                rp.colorAttachments[0].loadAction = MTLLoadActionClear;
                rp.colorAttachments[0].storeAction = MTLStoreActionStore;
                id<MTL4RenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rp];
                [enc setRenderPipelineState:ps];
                [enc setArgumentTable:at atStages:MTLRenderStageVertex | MTLRenderStageFragment];
                [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3 instanceCount:1 baseInstance:0];
                if (cases[c].after)
                    [enc barrierAfterEncoderStages:cases[c].after beforeEncoderStages:cases[c].before visibilityOptions:MTL4VisibilityOptionDevice];
                [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3 instanceCount:1 baseInstance:1];
                [enc endEncoding];
                [cb endCommandBuffer];
                dispatch_semaphore_t s = dispatch_semaphore_create(0);
                __block NSError *err = nil;
                MTL4CommitOptions *o = [MTL4CommitOptions new];
                [o addFeedbackHandler:^(id<MTL4CommitFeedback> f) { err = f.error; dispatch_semaphore_signal(s); }];
                id<MTL4CommandBuffer> arr[1] = { cb };
                [q commit:arr count:1 options:o];
                dispatch_semaphore_wait(s, DISPATCH_TIME_FOREVER);
                if (err) { NSLog(@"GPU error: %@", err); return 1; }
                uint32_t *b = buf.contents;
                fv += b[1] == 1; vv += b[3] == 1;
            }
            printf("%-34s  FS(draw0)->VS(draw1) visible: %3d/%d   VS(draw0)->VS(draw1) visible: %3d/%d\n",
                   cases[c].name, fv, TRIALS, vv, TRIALS);
        }
    }
    return 0;
}
