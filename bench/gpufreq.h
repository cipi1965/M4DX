// SPDX-License-Identifier: LGPL-3.0-or-later
// gpufreq.h: sudoless sampler of the Apple GPU's DVFS performance states (header-only, C / Objective-C).
//
// Reads the IOReport "GPU Stats" group, the same counters `powermetrics --samplers gpu_power` prints (which needs
// sudo) and that macmon reads without sudo:
//   - "GPU Performance States" / GPUPH: residency of the GPU in OFF and P1..Pn (24 MHz ticks).
//   - "GPU Power Controller States" / PWRCTRL: which controller drives the state (IDLE_OFF, PERF, DEADLINE, PRFBOOST, ...).
// P-state i runs at the i-th entry of the pmgr IORegistry property "voltage-states9" (entry 0 = OFF = 0 Hz).
// libIOReport is a private system library (there is a .tbd in the SDK); this is a measurement tool only, never part
// of M4DX itself. Link with -lIOReport -framework IOKit -framework CoreFoundation.
#pragma once
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct __IOReportSubscriptionCF *IOReportSubscriptionRef;
CFDictionaryRef IOReportCopyChannelsInGroup(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t);
void IOReportMergeChannels(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
IOReportSubscriptionRef IOReportCreateSubscription(void *, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t,
                                                   CFTypeRef);
CFDictionaryRef IOReportCreateSamples(IOReportSubscriptionRef, CFMutableDictionaryRef, CFTypeRef);
CFDictionaryRef IOReportCreateSamplesDelta(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
CFStringRef IOReportChannelGetChannelName(CFDictionaryRef);
int32_t IOReportStateGetCount(CFDictionaryRef);
CFStringRef IOReportStateGetNameForIndex(CFDictionaryRef, int32_t);
int64_t IOReportStateGetResidency(CFDictionaryRef, int32_t);

#define GPUF_MAXS 32
typedef struct {
    int n;                          // P-states incl. OFF (index 0)
    double res[GPUF_MAXS];          // residency ticks per state
    char name[GPUF_MAXS][12];
    int nc;                         // power-controller states
    double cres[GPUF_MAXS];
    char cname[GPUF_MAXS][12];
} gpuf_delta;

typedef struct {
    IOReportSubscriptionRef sub;
    CFMutableDictionaryRef subbed;
    double mhz[GPUF_MAXS];          // per state index; 0 for OFF / unknown
    int nmhz;
} gpuf;

static inline int gpuf_read_freqs(gpuf *g) {
    io_iterator_t it;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("AppleARMIODevice"), &it) != KERN_SUCCESS)
        return 0;
    io_service_t sv;
    while ((sv = IOIteratorNext(it))) {
        io_name_t nm;
        IORegistryEntryGetName(sv, nm);
        if (!strcmp(nm, "pmgr")) {
            CFTypeRef p = IORegistryEntryCreateCFProperty(sv, CFSTR("voltage-states9"), kCFAllocatorDefault, 0);
            if (!p) p = IORegistryEntryCreateCFProperty(sv, CFSTR("voltage-states9-sram"), kCFAllocatorDefault, 0);
            if (p && CFGetTypeID(p) == CFDataGetTypeID()) {
                const uint32_t *u = (const uint32_t *)CFDataGetBytePtr((CFDataRef)p);
                int n = (int)(CFDataGetLength((CFDataRef)p) / 8);   // (freq, voltage) pairs
                for (int i = 0; i < n && i < GPUF_MAXS; i++) {
                    double f = u[2 * i];
                    g->mhz[i] = f > 1e7 ? f / 1e6 : f / 1e3;          // Hz on M5 Max; kHz on some chips
                }
                g->nmhz = n < GPUF_MAXS ? n : GPUF_MAXS;
            }
            if (p) CFRelease(p);
        }
        IOObjectRelease(sv);
    }
    IOObjectRelease(it);
    return g->nmhz;
}

static inline int gpuf_open(gpuf *g) {
    memset(g, 0, sizeof *g);
    CFDictionaryRef a = IOReportCopyChannelsInGroup(CFSTR("GPU Stats"), CFSTR("GPU Performance States"), 0, 0, 0);
    CFDictionaryRef b = IOReportCopyChannelsInGroup(CFSTR("GPU Stats"), CFSTR("GPU Power Controller States"), 0, 0, 0);
    if (!a) return 0;
    if (b) IOReportMergeChannels(a, b, NULL);
    CFMutableDictionaryRef m = CFDictionaryCreateMutableCopy(NULL, 0, a);
    g->sub = IOReportCreateSubscription(NULL, m, &g->subbed, 0, NULL);
    CFRelease(m);
    CFRelease(a);
    if (b) CFRelease(b);
    gpuf_read_freqs(g);
    return g->sub != NULL;
}

// Snapshot; release with CFRelease.
static inline CFDictionaryRef gpuf_sample(gpuf *g) { return IOReportCreateSamples(g->sub, g->subbed, NULL); }

static inline void gpuf_diff(CFDictionaryRef s0, CFDictionaryRef s1, gpuf_delta *d) {
    memset(d, 0, sizeof *d);
    CFDictionaryRef dl = IOReportCreateSamplesDelta(s0, s1, NULL);
    if (!dl) return;
    CFArrayRef arr = (CFArrayRef)CFDictionaryGetValue(dl, CFSTR("IOReportChannels"));
    for (CFIndex k = 0; arr && k < CFArrayGetCount(arr); k++) {
        CFDictionaryRef c = (CFDictionaryRef)CFArrayGetValueAtIndex(arr, k);
        CFStringRef cn = IOReportChannelGetChannelName(c);
        int pstate = cn && CFStringCompare(cn, CFSTR("GPUPH"), 0) == kCFCompareEqualTo;
        int ctrl = cn && CFStringCompare(cn, CFSTR("PWRCTRL"), 0) == kCFCompareEqualTo;
        if (!pstate && !ctrl) continue;
        int n = IOReportStateGetCount(c);
        if (n > GPUF_MAXS) n = GPUF_MAXS;
        for (int i = 0; i < n; i++) {
            CFStringRef sn = IOReportStateGetNameForIndex(c, i);
            char buf[12] = "?";
            if (sn) CFStringGetCString(sn, buf, sizeof buf, kCFStringEncodingUTF8);
            double r = (double)IOReportStateGetResidency(c, i);
            if (pstate) { d->res[i] = r; memcpy(d->name[i], buf, 12); }
            else { d->cres[i] = r; memcpy(d->cname[i], buf, 12); }
        }
        if (pstate) d->n = n; else d->nc = n;
    }
    CFRelease(dl);
}

// Fraction of time not OFF, residency-weighted mean MHz while not OFF, and fraction of active time at the top
// populated frequency.
static inline void gpuf_stats(const gpuf *g, const gpuf_delta *d, double *active, double *mhz, double *atmax) {
    double tot = 0, act = 0, w = 0, top = 0, fmax = 0;
    for (int i = 0; i < d->n; i++) tot += d->res[i];
    for (int i = 1; i < d->n; i++) {
        double f = i < g->nmhz ? g->mhz[i] : 0;
        if (f > fmax) fmax = f;
    }
    for (int i = 1; i < d->n; i++) {
        double f = i < g->nmhz ? g->mhz[i] : 0;
        act += d->res[i];
        w += d->res[i] * f;
        if (f >= fmax && fmax > 0) top += d->res[i];
    }
    *active = tot > 0 ? act / tot : 0;
    *mhz = act > 0 ? w / act : 0;
    *atmax = act > 0 ? top / act : 0;
}

// "P13:62% P10:20% ..." for the active states with >= 1 % of the active time; "DEADLINE:3% ..." for the controller.
static inline void gpuf_fmt(const gpuf *g, const gpuf_delta *d, char *out, size_t cap) {
    double act = 0;
    size_t o = 0;
    out[0] = 0;
    for (int i = 1; i < d->n; i++) act += d->res[i];
    for (int i = d->n - 1; i >= 1 && act > 0; i--) {
        double p = d->res[i] / act * 100;
        if (p >= 1 && o < cap)
            o += snprintf(out + o, cap - o, "%.0f:%.0f%% ", i < g->nmhz ? g->mhz[i] : 0.0, p);
    }
    double ctot = 0;
    for (int i = 0; i < d->nc; i++) if (strcmp(d->cname[i], "IDLE_OFF")) ctot += d->cres[i];
    if (o < cap) o += snprintf(out + o, cap - o, "| ctrl");
    for (int i = 0; i < d->nc && ctot > 0; i++) {
        double p = d->cres[i] / ctot * 100;
        if (strcmp(d->cname[i], "IDLE_OFF") && p >= 1 && o < cap)
            o += snprintf(out + o, cap - o, " %s:%.0f%%", d->cname[i], p);
    }
}
