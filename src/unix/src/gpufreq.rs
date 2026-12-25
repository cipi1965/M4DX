// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_STATS_GPUFREQ=1` (with `M4DX_STATS`): adds the GPU clock over each stats window to the
//! `m4dx stats:` line, as ` | gpu_clock mhz=<mean while not OFF> active=<% not OFF> at_max=<% of active time
//! at the top clock> ctrl=<power-controller states>`. That is how a machine without Instruments (the M4 Mac
//! mini) tells the "slow state" (ms_per_frame ~2x) from a real cost change. See research/gpu_perfstate.md.
//!
//! Source: the IOReport "GPU Stats" group ("GPU Performance States" / GPUPH residency, "GPU Power Controller
//! States" / PWRCTRL), readable without sudo, and the GPU's clock table (pmgr `voltage-states9`). libIOReport
//! is a private system library: it is loaded with dlopen only when the flag is set, so nothing changes when
//! it is off, and any failure just leaves the field out. Same counters as bench/gpufreq.c.
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Mutex, OnceLock};

type Ref = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, enc: u32) -> Ref;
    fn CFStringGetCString(s: Ref, buf: *mut c_char, len: isize, enc: u32) -> u8;
    fn CFDictionaryCreateMutableCopy(alloc: Ref, cap: isize, d: Ref) -> Ref;
    fn CFDictionaryGetValue(d: Ref, k: Ref) -> Ref;
    fn CFArrayGetCount(a: Ref) -> isize;
    fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
    fn CFDataGetBytePtr(d: Ref) -> *const u8;
    fn CFDataGetLength(d: Ref) -> isize;
    fn CFGetTypeID(r: Ref) -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFRelease(r: Ref);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> Ref;
    fn IOServiceGetMatchingServices(port: u32, matching: Ref, it: *mut u32) -> i32;
    fn IOIteratorNext(it: u32) -> u32;
    fn IORegistryEntryGetName(e: u32, name: *mut c_char) -> i32;
    fn IORegistryEntryCreateCFProperty(e: u32, key: Ref, alloc: Ref, opts: u32) -> Ref;
    fn IOObjectRelease(o: u32) -> i32;
}

const UTF8: u32 = 0x0800_0100;

struct Api {
    _lib: libloading::Library,
    sample: unsafe extern "C" fn(Ref, Ref, Ref) -> Ref,
    delta: unsafe extern "C" fn(Ref, Ref, Ref) -> Ref,
    chan_name: unsafe extern "C" fn(Ref) -> Ref,
    state_count: unsafe extern "C" fn(Ref) -> i32,
    state_name: unsafe extern "C" fn(Ref, i32) -> Ref,
    state_res: unsafe extern "C" fn(Ref, i32) -> i64,
    sub: usize,    // IOReportSubscriptionRef
    subbed: usize, // CFMutableDictionaryRef
    mhz: Vec<f64>, // per GPUPH state index (0 = OFF)
}
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn cfstr(s: &CStr) -> Ref {
    unsafe { CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), UTF8) }
}

fn to_string(s: Ref) -> String {
    if s.is_null() {
        return String::new();
    }
    let mut buf = [0 as c_char; 64];
    unsafe {
        if CFStringGetCString(s, buf.as_mut_ptr(), 64, UTF8) == 0 {
            return String::new();
        }
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

/// GPU clock steps in MHz from the pmgr node (entry 0 is OFF). Hz on the M5 Max, kHz on some chips.
fn clock_table() -> Vec<f64> {
    let mut out = Vec::new();
    unsafe {
        let mut it = 0u32;
        if IOServiceGetMatchingServices(0, IOServiceMatching(c"AppleARMIODevice".as_ptr()), &mut it) != 0 {
            return out;
        }
        loop {
            let e = IOIteratorNext(it);
            if e == 0 {
                break;
            }
            let mut name = [0 as c_char; 128];
            IORegistryEntryGetName(e, name.as_mut_ptr());
            if out.is_empty() && CStr::from_ptr(name.as_ptr()).to_bytes() == b"pmgr" {
                for key in [c"voltage-states9", c"voltage-states9-sram"] {
                    let k = cfstr(key);
                    let p = IORegistryEntryCreateCFProperty(e, k, std::ptr::null(), 0);
                    CFRelease(k);
                    if p.is_null() {
                        continue;
                    }
                    if CFGetTypeID(p) == CFDataGetTypeID() {
                        let n = CFDataGetLength(p) as usize / 8;
                        let b = std::slice::from_raw_parts(CFDataGetBytePtr(p), n * 8);
                        out = (0..n)
                            .map(|i| {
                                let f = u32::from_le_bytes(b[i * 8..i * 8 + 4].try_into().unwrap()) as f64;
                                if f > 1e7 { f / 1e6 } else { f / 1e3 }
                            })
                            .collect();
                    }
                    CFRelease(p);
                    if !out.is_empty() {
                        break;
                    }
                }
            }
            IOObjectRelease(e);
        }
        IOObjectRelease(it);
    }
    out
}

fn open() -> Option<Api> {
    unsafe {
        let lib = libloading::Library::new("/usr/lib/libIOReport.dylib").ok()?;
        let copy: unsafe extern "C" fn(Ref, Ref, u64, u64, u64) -> Ref = *lib.get(b"IOReportCopyChannelsInGroup\0").ok()?;
        let merge: unsafe extern "C" fn(Ref, Ref, Ref) = *lib.get(b"IOReportMergeChannels\0").ok()?;
        let create: unsafe extern "C" fn(Ref, Ref, *mut Ref, u64, Ref) -> Ref = *lib.get(b"IOReportCreateSubscription\0").ok()?;
        let api_sample = *lib.get(b"IOReportCreateSamples\0").ok()?;
        let delta = *lib.get(b"IOReportCreateSamplesDelta\0").ok()?;
        let chan_name = *lib.get(b"IOReportChannelGetChannelName\0").ok()?;
        let state_count = *lib.get(b"IOReportStateGetCount\0").ok()?;
        let state_name = *lib.get(b"IOReportStateGetNameForIndex\0").ok()?;
        let state_res = *lib.get(b"IOReportStateGetResidency\0").ok()?;
        let g = cfstr(c"GPU Stats");
        let s1 = cfstr(c"GPU Performance States");
        let s2 = cfstr(c"GPU Power Controller States");
        let a = copy(g, s1, 0, 0, 0);
        let b = copy(g, s2, 0, 0, 0);
        for r in [g, s1, s2] {
            CFRelease(r);
        }
        if a.is_null() {
            return None;
        }
        if !b.is_null() {
            merge(a, b, std::ptr::null());
            CFRelease(b);
        }
        let m = CFDictionaryCreateMutableCopy(std::ptr::null(), 0, a);
        CFRelease(a);
        let mut subbed: Ref = std::ptr::null();
        let sub = create(std::ptr::null(), m, &mut subbed, 0, std::ptr::null());
        CFRelease(m);
        if sub.is_null() || subbed.is_null() {
            return None;
        }
        Some(Api {
            _lib: lib,
            sample: api_sample,
            delta,
            chan_name,
            state_count,
            state_name,
            state_res,
            sub: sub as usize,
            subbed: subbed as usize,
            mhz: clock_table(),
        })
    }
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let on = std::env::var("M4DX_STATS_GPUFREQ").is_ok_and(|v| !v.is_empty() && v != "0") || crate::ab::on();
        if on { open() } else { None }
    })
    .as_ref()
}

/// Is the flag set (read once)? Starts the first sample so the first window has a baseline.
pub fn enabled() -> bool {
    if let Some(a) = api() {
        let mut last = LAST.lock().unwrap();
        if last.is_none() {
            *last = Some(unsafe { (a.sample)(a.sub as Ref, a.subbed as Ref, std::ptr::null()) } as usize);
        }
        true
    } else {
        false
    }
}

static LAST: Mutex<Option<usize>> = Mutex::new(None);

/// The GPU clock over a period: MHz (mean while not OFF), and % of the time active, and of that at the top clock.
pub struct Clock {
    pub mhz: f64,
    pub active: f64,
    pub at_max: f64,
    ctrl: Vec<(String, f64)>,
}

/// The clock since the last call with the same `last` (None at the first, or without M4DX_STATS_GPUFREQ / M4DX_AB).
pub fn measure(last: &Mutex<Option<usize>>) -> Option<Clock> {
    let a = api()?;
    let cur = unsafe { (a.sample)(a.sub as Ref, a.subbed as Ref, std::ptr::null()) };
    if cur.is_null() {
        return None;
    }
    let prev = last.lock().unwrap().replace(cur as usize)?;
    let mut res: Vec<f64> = Vec::new();
    let mut ctrl: Vec<(String, f64)> = Vec::new();
    unsafe {
        let d = (a.delta)(prev as Ref, cur, std::ptr::null());
        CFRelease(prev as Ref);
        if d.is_null() {
            return None;
        }
        let key = cfstr(c"IOReportChannels");
        let arr = CFDictionaryGetValue(d, key);
        CFRelease(key);
        for i in 0..if arr.is_null() { 0 } else { CFArrayGetCount(arr) } {
            let c = CFArrayGetValueAtIndex(arr, i);
            let name = to_string((a.chan_name)(c));
            let n = (a.state_count)(c).max(0);
            if name == "GPUPH" {
                res = (0..n).map(|k| (a.state_res)(c, k) as f64).collect();
            } else if name == "PWRCTRL" {
                ctrl = (0..n).map(|k| (to_string((a.state_name)(c, k)), (a.state_res)(c, k) as f64)).collect();
            }
        }
        CFRelease(d);
    }
    let tot: f64 = res.iter().sum();
    let act: f64 = res.iter().skip(1).sum();
    if tot <= 0.0 {
        return None;
    }
    let f = |k: usize| a.mhz.get(k).copied().unwrap_or(0.0);
    let fmax = (1..res.len()).map(f).fold(0.0, f64::max);
    let mhz = if act > 0.0 { (1..res.len()).map(|k| res[k] * f(k)).sum::<f64>() / act } else { 0.0 };
    let top: f64 = (1..res.len()).filter(|&k| fmax > 0.0 && f(k) >= fmax).map(|k| res[k]).sum();
    Some(Clock { mhz, active: act / tot * 100.0, at_max: if act > 0.0 { top / act * 100.0 } else { 0.0 }, ctrl })
}

/// ` | gpu_clock mhz=.. active=..% at_max=..% ctrl=..` for the time since the previous call, or "".
pub fn report() -> String {
    let Some(Clock { mhz, active, at_max, ctrl }) = measure(&LAST) else { return String::new() };
    let mut s = format!(" | gpu_clock mhz={mhz:.0} active={active:.0}% at_max={at_max:.0}%");
    let ctot: f64 = ctrl.iter().filter(|c| c.0 != "IDLE_OFF").map(|c| c.1).sum();
    if ctot > 0.0 {
        s += " ctrl=";
        let mut first = true;
        for (n, r) in ctrl.iter().filter(|c| c.0 != "IDLE_OFF" && c.1 / ctot >= 0.01) {
            s += &format!("{}{}:{:.0}%", if first { "" } else { "," }, n, r / ctot * 100.0);
            first = false;
        }
    }
    s
}
