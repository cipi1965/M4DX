// SPDX-License-Identifier: LGPL-3.0-or-later
// poolcost: CPU cost of an empty autorelease pool push/pop (what M4DX_CALL_POOL adds per unix call), and of one
// with a few autoreleased objects in it; research/gpu_wait_contention.md. x86_64 = Rosetta, like M4DX's unix side.
// Build: clang -O2 -fobjc-arc -framework Foundation bench/poolcost.m -o poolcost   (-arch x86_64 for Rosetta)
#import <Foundation/Foundation.h>
#include <mach/mach_time.h>

extern void *objc_autoreleasePoolPush(void);
extern void objc_autoreleasePoolPop(void *);

static double now_ns(void)
{
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)mach_absolute_time() * tb.numer / tb.denom;
}

int main(void)
{
    const int N = 10000000;
    for (int rep = 0; rep < 3; rep++) {
        double t0 = now_ns();
        for (int i = 0; i < N; i++) objc_autoreleasePoolPop(objc_autoreleasePoolPush());
        double empty = (now_ns() - t0) / N;
        t0 = now_ns();
        for (int i = 0; i < N / 10; i++) {
            void *p = objc_autoreleasePoolPush();
            for (int k = 0; k < 4; k++) (void)[NSString stringWithFormat:@"%d", k];
            objc_autoreleasePoolPop(p);
        }
        double four = (now_ns() - t0) / (N / 10);
        t0 = now_ns();
        for (int i = 0; i < N / 10; i++)
            for (int k = 0; k < 4; k++) @autoreleasepool { (void)[NSString stringWithFormat:@"%d", k]; }
        printf("push+pop empty %.1f ns; with 4 autoreleased NSStrings %.1f ns (baseline loop with per-object pools %.1f ns)\n", empty, four,
               (now_ns() - t0) / (N / 10));
    }
    return 0;
}
