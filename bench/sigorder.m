// SPDX-License-Identifier: LGPL-3.0-or-later
// sigorder: the last step of vkd3d's test_fence_ping_pong_deadlock_stress, in native Metal 4 (no Wine, no M4DX).
// Queue A: slow work, then signalEvent(ALT, 2r), signalEvent(B, 2r). Queue C: waitForEvent(B, 2r), then
// signalEvent(ALT, 2r + 1). D3D12 ordering says ALT ends at 2r + 1. If Metal can fire A's two signals out of
// order, C's 2r + 1 can land before A's 2r, and if a GPU signal can lower a shared event, ALT ends at 2r
// (vkd3d: "Threads deadlocked at fence value of 4095").
// Part 1 also checks directly whether a queue signalEvent lowers a shared event's value.
// B: MTLEvent (M4DX_GPU_EVENT: queue Waits use the fence's non-shared GPU event) or MTLSharedEvent.
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/sigorder.m -o sigorder
// Usage: sigorder [rounds (2000)] [slow iterations (20000)]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <sys/sysctl.h>
#include <unistd.h>

static NSString *src = @R"MSL(
#include <metal_stdlib>
using namespace metal;
kernel void slow(device float *s [[buffer(0)]], uint tid [[thread_position_in_grid]]) {
    float x = float(tid);
    for (uint i = 0; i < 20000; i++) x = fma(x, 1.0001f, 0.5f);
    if (x == -1.0f) s[0] = x;
}
)MSL";

int main(int argc, char **argv) {
    @autoreleasepool {
        int rounds = argc > 1 ? atoi(argv[1]) : 2000;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        char model[128] = ""; size_t ml = sizeof(model); sysctlbyname("hw.model", model, &ml, NULL, 0);
        NSOperatingSystemVersion os = [[NSProcessInfo processInfo] operatingSystemVersion];
        printf("machine: %s, %s, macOS %ld.%ld.%ld\n", model, dev.name.UTF8String, (long)os.majorVersion, (long)os.minorVersion, (long)os.patchVersion);
        NSError *e = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:src options:nil error:&e]; if (!lib) { NSLog(@"%@", e); return 1; }
        id<MTLComputePipelineState> slow = [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"slow"] error:&e];
        id<MTL4CommandQueue> qa = [dev newMTL4CommandQueue], qc = [dev newMTL4CommandQueue];
        id<MTLBuffer> buf = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
        id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&e];
        [rs addAllocation:buf]; [rs commit]; [qa addResidencySet:rs]; [qc addResidencySet:rs];
        MTL4ArgumentTableDescriptor *atd = [MTL4ArgumentTableDescriptor new]; atd.maxBufferBindCount = 1;
        id<MTL4ArgumentTable> at = [dev newArgumentTableWithDescriptor:atd error:&e];
        [at setAddress:buf.gpuAddress atIndex:0];

        // Part 1: does a GPU signal lower a shared event?
        {
            id<MTLSharedEvent> s = [dev newSharedEvent], d = [dev newSharedEvent];
            s.signaledValue = 10;
            [qa signalEvent:s value:5];
            [qa signalEvent:d value:1];
            [d waitUntilSignaledValue:1 timeoutMS:2000];
            printf("part 1: shared event at 10, queue signalEvent(5) -> %llu (%s)\n", s.signaledValue,
                   s.signaledValue == 5 ? "GPU signals CAN lower" : "not lowered");
        }

        int total_bad = 0;
        for (int bshared = 0; bshared < 2; bshared++) {
            id<MTLSharedEvent> alt = [dev newSharedEvent];
            id<MTLEvent> b = bshared ? (id<MTLEvent>)[dev newSharedEvent] : [dev newEvent];
            int bad = 0, stuck = 0;
            for (int r = 1; r <= rounds; r++) @autoreleasepool {
                uint64_t lo = 2 * (uint64_t)r, hi = lo + 1;
                id<MTL4CommandAllocator> aa = [dev newCommandAllocator];
                id<MTL4CommandBuffer> ca = [dev newCommandBuffer]; [ca beginCommandBufferWithAllocator:aa];
                id<MTL4ComputeCommandEncoder> ea = [ca computeCommandEncoder];
                [ea setComputePipelineState:slow]; [ea setArgumentTable:at];
                [ea dispatchThreads:MTLSizeMake(64 * 64, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                [ea endEncoding]; [ca endCommandBuffer];
                id<MTL4CommandBuffer> pa[1] = { ca };
                // C's wait and signal are queued first (as in the test, the waiting queue is ahead).
                [qc waitForEvent:b value:lo];
                [qc signalEvent:alt value:hi];
                [qa commit:pa count:1];
                [qa signalEvent:alt value:lo];
                [qa signalEvent:b value:lo];
                if (![alt waitUntilSignaledValue:hi timeoutMS:2000]) { stuck++; }
                usleep(200); // let a late lower signal land
                uint64_t v = alt.signaledValue;
                if (v != hi) {
                    if (bad < 5) printf("  B=%s round %d: ALT = %llu, expected %llu\n", bshared ? "shared" : "MTLEvent", r, v, hi);
                    bad++;
                    alt.signaledValue = hi; // keep later rounds meaningful
                }
            }
            total_bad += bad;
            printf("B=%-8s rounds %d: ALT wrong %d, never reached 2r+1 within 2 s %d\n", bshared ? "shared" : "MTLEvent", rounds, bad, stuck);
        }
        printf("%s\n", total_bad ? "MISORDER" : "ORDERED");
        return 0;
    }
}
