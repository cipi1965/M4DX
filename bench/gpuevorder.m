// SPDX-License-Identifier: LGPL-3.0-or-later
// gpuevorder: are MTL4 cross-queue waits on a non-shared MTLEvent ordered and memory-visible as M4DX_GPU_EVENT
// assumes (src/unix/src/gpuevent.rs)? Native Metal, no Wine, no M4DX.
// Each round r: queue A runs a slow dispatch that, at its end, writes r to a buffer slot (plain store) and to every
// texel of a 256x256 R32Uint texture (texture write), then signalEvent(E, r). Queue B waits for (E, r) and runs a
// dispatch that copies the slot (plain load) and the texture's corner and centre texels (texture read) into a result
// buffer. Before the wait, B reads the same slot and texels in an earlier commit (so its caches hold the old values).
// Orders of the calls (what M4DX does in each case):
//   sigfirst   A commits and signals, then B waits and commits (Signal call encoded before the Wait)
//   waitfirst  B waits and commits, the CPU sleeps, then A commits and signals (a "promised" Wait encoded early)
//   interleave A commits, B waits and commits, A signals
//   gated      A's work sits behind a queue wait on a gate the CPU opens after B is queued
//   twocommits A commits the slow work and an empty commit, then signals
// Event: MTLEvent (non-shared, M4DX_GPU_EVENT's queue Waits) or MTLSharedEvent (M4DX_GPU_EVENT=0).
// "order": B's result shows the slot or a texel from before round r (B ran before A's work finished, or B saw stale
// memory). Run it on each GPU generation (M5 Max: clean, 2026-12-13).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/gpuevorder.m -o gpuevorder
// Usage: gpuevorder [rounds (100)] [slow iterations (200000)] [CPU sleep us for waitfirst/gated (2000)]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <sys/sysctl.h>
#include <unistd.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void slow(device uint *s [[buffer(0)]], constant uint4 &p [[buffer(1)]], texture2d<uint, access::write> t [[texture(0)]],
                 uint2 tid [[thread_position_in_grid]]) {
    float x = float(tid.x + tid.y);
    for (uint i = 0; i < p.y; i++) x = fma(x, 1.0001f, 0.5f);
    uint v = p.x + (x == -1.0f ? 1u : 0u);
    t.write(uint4(v), tid);
    if (tid.x == 0 && tid.y == 0) s[0] = v;
}
kernel void readout(device uint *s [[buffer(0)]], texture2d<uint, access::read> t [[texture(0)]], uint tid [[thread_position_in_grid]]) {
    if (tid != 0) return;
    s[1] = s[0];
    s[2] = t.read(uint2(0, 0)).x;
    s[3] = t.read(uint2(128, 128)).x;
    s[4] = t.read(uint2(255, 255)).x;
}
kernel void preread(device uint *s [[buffer(0)]], texture2d<uint, access::read> t [[texture(0)]], uint tid [[thread_position_in_grid]]) {
    if (tid != 0) return;
    s[8] = s[0] + t.read(uint2(0, 0)).x + t.read(uint2(128, 128)).x + t.read(uint2(255, 255)).x;
}
)MSL";

int main(int argc, char **argv) {
    @autoreleasepool {
        int rounds = argc > 1 ? atoi(argv[1]) : 100;
        unsigned iters = argc > 2 ? (unsigned)atoi(argv[2]) : 200000;
        int sleep_us = argc > 3 ? atoi(argv[3]) : 2000;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        char model[128] = ""; size_t ml = sizeof(model); sysctlbyname("hw.model", model, &ml, NULL, 0);
        NSOperatingSystemVersion os = [[NSProcessInfo processInfo] operatingSystemVersion];
        printf("machine: %s, %s, macOS %ld.%ld.%ld\n", model, dev.name.UTF8String, (long)os.majorVersion, (long)os.minorVersion, (long)os.patchVersion);
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> slow = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"slow"] error:&e];
        id<MTLComputePipelineState> readout = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"readout"] error:&e];
        id<MTLComputePipelineState> preread = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"preread"] error:&e];
        id<MTL4CommandQueue> qa = [dev newMTL4CommandQueue], qb = [dev newMTL4CommandQueue];
        id<MTLBuffer> buf = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Uint width:256 height:256 mipmapped:NO];
        td.storageMode = MTLStorageModePrivate; td.usage = MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
        id<MTLTexture> tex = [dev newTextureWithDescriptor:td];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:buf]; [rs addAllocation:tex]; [rs commit]; [qa addResidencySet:rs]; [qb addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 2; atd.maxTextureBindCount = 1;
        id<MTL4ArgumentTable> ata = [dev newArgumentTableWithDescriptor:atd error:&e], atb = [dev newArgumentTableWithDescriptor:atd error:&e];
        [ata setAddress:buf.gpuAddress atIndex:0]; [ata setAddress:buf.gpuAddress + 256 atIndex:1]; [ata setTexture:tex.gpuResourceID atIndex:0];
        [atb setAddress:buf.gpuAddress atIndex:0]; [atb setTexture:tex.gpuResourceID atIndex:0];
        uint32_t *s = (uint32_t *)buf.contents;
        id<MTLSharedEvent> gate = [dev newSharedEvent], done = [dev newSharedEvent];
        uint64_t gv = 0, dv = 0;
        const char *orders[] = { "sigfirst", "waitfirst", "interleave", "gated", "twocommits" };
        int total_bad = 0;
        for (int shared = 0; shared < 2; shared++)
        for (int o = 0; o < 5; o++) {
            id<MTLEvent> ev = shared ? (id<MTLEvent>)[dev newSharedEvent] : [dev newEvent];
            int bad = 0; double ms = 0;
            for (int r = 1; r <= rounds; r++) @autoreleasepool {
                uint32_t p[4] = { (uint32_t)(r + 1000 * o + 10000 * shared), iters, 0, 0 };
                uint32_t want = p[0];
                memcpy((char *)buf.contents + 256, p, 16);
                id<MTL4CommandAllocator> aa = [dev newCommandAllocator], ab = [dev newCommandAllocator], ap = [dev newCommandAllocator], ae = [dev newCommandAllocator];
                id<MTL4CommandBuffer> ca = [dev newCommandBuffer]; [ca beginCommandBufferWithAllocator:aa];
                id<MTL4ComputeCommandEncoder> ea = [ca computeCommandEncoder];
                [ea setComputePipelineState:slow]; [ea setArgumentTable:ata];
                [ea dispatchThreads:MTLSizeMake(256, 256, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
                [ea endEncoding]; [ca endCommandBuffer];
                id<MTL4CommandBuffer> cp = [dev newCommandBuffer]; [cp beginCommandBufferWithAllocator:ap];
                id<MTL4ComputeCommandEncoder> ep = [cp computeCommandEncoder];
                [ep setComputePipelineState:preread]; [ep setArgumentTable:atb];
                [ep dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                [ep endEncoding]; [cp endCommandBuffer];
                id<MTL4CommandBuffer> cb = [dev newCommandBuffer]; [cb beginCommandBufferWithAllocator:ab];
                id<MTL4ComputeCommandEncoder> eb = [cb computeCommandEncoder];
                [eb setComputePipelineState:readout]; [eb setArgumentTable:atb];
                [eb dispatchThreads:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                [eb endEncoding]; [cb endCommandBuffer];
                id<MTL4CommandBuffer> ce = [dev newCommandBuffer]; [ce beginCommandBufferWithAllocator:ae]; [ce endCommandBuffer];
                id<MTL4CommandBuffer> pa[1] = { ca }, pb[1] = { cb }, pp[1] = { cp }, pe[1] = { ce };
                [qb commit:pp count:1];
                NSDate *t = [NSDate date];
                switch (o) {
                case 0: [qa commit:pa count:1]; [qa signalEvent:ev value:r]; [qb waitForEvent:ev value:r]; [qb commit:pb count:1]; break;
                case 1: [qb waitForEvent:ev value:r]; [qb commit:pb count:1]; usleep(sleep_us); [qa commit:pa count:1]; [qa signalEvent:ev value:r]; break;
                case 2: [qa commit:pa count:1]; [qb waitForEvent:ev value:r]; [qb commit:pb count:1]; [qa signalEvent:ev value:r]; break;
                case 3: gv++; [qa waitForEvent:gate value:gv]; [qa commit:pa count:1]; [qa signalEvent:ev value:r];
                        [qb waitForEvent:ev value:r]; [qb commit:pb count:1]; usleep(sleep_us); gate.signaledValue = gv; break;
                default: [qa commit:pa count:1]; [qa commit:pe count:1]; [qa signalEvent:ev value:r]; [qb waitForEvent:ev value:r]; [qb commit:pb count:1]; break;
                }
                dv++;
                [qb signalEvent:done value:dv];
                if (![done waitUntilSignaledValue:dv timeoutMS:10000]) { printf("timeout (order %s)\n", orders[o]); return 2; }
                ms += -[t timeIntervalSinceNow] * 1e3;
                if (s[1] != want || s[2] != want || s[3] != want || s[4] != want) {
                    if (bad < 4) printf("  %s %s round %d: slot %u texels %u %u %u, expected %u\n", shared ? "shared" : "MTLEvent", orders[o], r, s[1], s[2], s[3], s[4], want);
                    bad++;
                }
            }
            total_bad += bad;
            printf("%-8s %-10s rounds %d bad %d  (%.2f ms per round)\n", shared ? "shared" : "MTLEvent", orders[o], rounds, bad, ms / rounds);
        }
        printf("%s\n", total_bad ? "FAIL" : "PASS");
        return total_bad ? 1 : 0;
    }
}
