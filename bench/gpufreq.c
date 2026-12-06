// SPDX-License-Identifier: LGPL-3.0-or-later
// gpufreq: print the Apple GPU's clock (DVFS performance state) over time, without sudo, Xcode or Instruments.
// Build (Command Line Tools are enough):
//   clang -O2 bench/gpufreq.c -o bench/gpufreq -lIOReport -framework IOKit -framework CoreFoundation
// Run:
//   bench/gpufreq [--ms 250] [--seconds N] [--quiet]
// One line per interval:  t_s  active%  MHz  at_max%  <MHz:share of active time ...> | ctrl <controller states>
//   active%  share of the interval the GPU was not OFF (power-gated); not the same as "GPU busy"
//   MHz      residency-weighted mean clock while not OFF
//   at_max%  share of the active time at the highest clock
// At the end (or Ctrl-C) it prints the same over the whole run. See research/gpu_perfstate.md.
#include "gpufreq.h"
#include <signal.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t gStop;
static void on_sig(int s) { (void)s; gStop = 1; }

static double now_s(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

static void line(const gpuf *g, CFDictionaryRef a, CFDictionaryRef b, const char *tag) {
    gpuf_delta d;
    gpuf_diff(a, b, &d);
    double act, mhz, top;
    gpuf_stats(g, &d, &act, &mhz, &top);
    char st[512];
    gpuf_fmt(g, &d, st, sizeof st);
    printf("%s %5.1f%% %6.0f MHz %5.1f%%  %s\n", tag, act * 100, mhz, top * 100, st);
    fflush(stdout);
}

int main(int argc, char **argv) {
    double ms = 250, secs = 0;
    int quiet = 0;
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--ms") && i + 1 < argc) ms = atof(argv[++i]);
        else if (!strcmp(argv[i], "--seconds") && i + 1 < argc) secs = atof(argv[++i]);
        else if (!strcmp(argv[i], "--quiet")) quiet = 1;
        else { fprintf(stderr, "usage: %s [--ms 250] [--seconds N] [--quiet]\n", argv[0]); return 2; }
    }
    gpuf g;
    if (!gpuf_open(&g)) { fprintf(stderr, "gpufreq: IOReport GPU Stats not available\n"); return 1; }
    fprintf(stderr, "gpufreq: %d clock steps:", g.nmhz);
    for (int i = 1; i < g.nmhz; i++) fprintf(stderr, " %.0f", g.mhz[i]);
    fprintf(stderr, " MHz\n");
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    printf("# t_s active MHz at_max states\n");
    CFDictionaryRef first = gpuf_sample(&g), prev = first;
    CFRetain(first);
    double t0 = now_s();
    while (!gStop && (secs <= 0 || now_s() - t0 < secs)) {
        usleep((useconds_t)(ms * 1000));
        CFDictionaryRef cur = gpuf_sample(&g);
        if (!quiet) {
            char tag[32];
            snprintf(tag, sizeof tag, "%8.2f", now_s() - t0);
            line(&g, prev, cur, tag);
        }
        CFRelease(prev);
        prev = cur;
    }
    line(&g, first, prev, "# total ");
    CFRelease(first);
    CFRelease(prev);
    return 0;
}
