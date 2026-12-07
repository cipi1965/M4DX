// SPDX-License-Identifier: LGPL-3.0-or-later
//! Present pacing (research/present_pacing.md).
//!
//! **Pacer (on by default, `M4DX_PRESENT_PACE=0` off).** A display-synced CAMetalLayer holds the app to the
//! refresh rate only while the window server shows its frames: nextDrawable then waits for the drawable the
//! display releases. When it doesn't show them (window covered, display not lit, remote session...), each
//! present is dropped (presentedTime 0), its drawable comes back at once, and a GPU-light app presents
//! thousands of frames per second (D3D12HelloTriangle ~2,000/s on the M5 Max) at full CPU/GPU power. D3D12
//! with SyncInterval n >= 1 never runs faster than refresh / n (DWM keeps composing at the refresh rate,
//! shown or not). So for SyncInterval >= 1 the present thread is held to refresh / n with a leaky bucket
//! (GCRA) of `PACE_BURST` frames: a display-synced layer that is being shown is already slower on average,
//! so the bucket never fills and it adds no wait there; it only bites when presents outrun the display.
//! The refresh rate is the fastest active display's (CoreGraphics), re-read every 600 presents.
//! SyncInterval 0 isn't paced (D3D12: uncapped).
//!
//! **Layer commit (`M4DX_LAYER_COMMIT=1`, off by default).** The swapchain sets its CAMetalLayer's
//! properties on the app's Wine thread, which has no run loop to commit Core Animation's implicit
//! transaction; `commit()` flushes it (`+[CATransaction flush]`). Measured: unneeded on CrossOver's
//! WineMetalView (made and committed on the main thread by winemac): the properties the drawables depend on
//! (display sync, drawable count and size, pixel format) take effect without it, see the note.
//!
//! **`M4DX_PRESENT_TRACE=1` (diagnostic):** every 2 s one `m4dx pacing:` line per swapchain from the
//! presented handlers of its drawables (presents/s, shown vs dropped, interval between shown frames,
//! present-to-screen latency, nextDrawable wait, pacer waits) and the window's state as the main thread
//! sees it; after 60 presents and after ResizeBuffers also the layer's properties (present thread and main
//! thread; `M4DX_PRESENT_TRACE_PRES=1` adds the presentation layer).
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLDrawable;
use objc2_quartz_core::{CACurrentMediaTime, CAMetalLayer, CATransaction};

unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// `M4DX_LAYER_COMMIT=1`: flush the calling thread's Core Animation transaction after the swapchain changes
/// its layer (off by default). Read once.
pub fn layer_commit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_LAYER_COMMIT").is_ok_and(|v| v.trim() == "1"))
}

/// `M4DX_PRESENT_PACE=0` turns the pacer off. Read once.
pub fn pace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("M4DX_PRESENT_PACE").is_ok_and(|v| v.trim() == "0"))
}

/// Frames the pacer lets the app run ahead of refresh / n before it waits.
const PACE_BURST: f64 = 3.0;
/// The pacer's period is 1 % shorter than the display's, so a display-synced layer is always the slower one.
const PACE_SLACK: f64 = 0.99;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetRefreshRate(mode: *mut c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
}

/// The fastest active display's refresh rate in Hz (120 if none reports one).
fn max_refresh_hz() -> f64 {
    let mut ids = [0u32; 16];
    let mut n = 0u32;
    let mut best = 0.0f64;
    unsafe {
        if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n) == 0 {
            for &id in &ids[..(n as usize).min(16)] {
                let m = CGDisplayCopyDisplayMode(id);
                if !m.is_null() {
                    best = best.max(CGDisplayModeGetRefreshRate(m));
                    CGDisplayModeRelease(m);
                }
            }
        }
    }
    if best >= 1.0 { best } else { 120.0 }
}

/// Holds SyncInterval >= 1 presents to refresh / n (see the module doc). One per swapchain, used under the
/// swapchain's present lock.
pub struct Pacer {
    /// GCRA theoretical arrival time of the next present (seconds, CACurrentMediaTime), 0 = none yet.
    tat: f64,
    period: f64,
    presents: u64,
}

impl Pacer {
    pub fn new() -> Option<Pacer> {
        pace_on().then(|| Pacer { tat: 0.0, period: PACE_SLACK / max_refresh_hz(), presents: 0 })
    }

    /// Before nextDrawable: waits if presents with this SyncInterval would outrun refresh / n. Returns the
    /// seconds waited.
    pub fn pace(&mut self, sync_interval: u32) -> f64 {
        if self.presents % 600 == 599 {
            self.period = PACE_SLACK / max_refresh_hz();
        }
        self.presents += 1;
        if sync_interval == 0 {
            self.tat = 0.0;
            return 0.0;
        }
        let t = sync_interval.min(4) as f64 * self.period;
        let mut now = CACurrentMediaTime();
        let mut waited = 0.0;
        if self.tat > 0.0 {
            let earliest = self.tat - PACE_BURST * t;
            if now < earliest {
                std::thread::sleep(std::time::Duration::from_secs_f64(earliest - now));
                let after = CACurrentMediaTime();
                waited = after - now;
                now = after;
            }
        }
        self.tat = self.tat.max(now) + t;
        waited
    }
}

/// Commits the layer property changes made on this thread (see the module doc).
pub fn commit() {
    if layer_commit() {
        CATransaction::flush();
    }
}

/// `M4DX_DRAWABLES=2|3` (default 3): the layer's maximumDrawableCount. With 2 a GPU-light app is held one
/// display frame closer to the screen (lower latency), at the risk of waiting for a drawable when the GPU
/// time is close to the refresh interval. Read once.
pub fn drawable_count() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| match std::env::var("M4DX_DRAWABLES").ok().and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(n @ 2..=3) => n,
        _ => 3,
    })
}

pub fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PRESENT_TRACE").is_ok_and(|v| v.trim() == "1"))
}

#[derive(Default)]
struct Window {
    calls: u64,
    /// Seconds between consecutive present calls.
    call_gaps: Vec<f64>,
    wait_ms: Vec<f64>,
    /// Pacer waits: count and total ms.
    paced: u64,
    paced_ms: f64,
    /// drawableID -> host time of the present call.
    issued: HashMap<usize, f64>,
    /// (drawableID, presentedTime, presentedTime - present call)
    shown: Vec<(usize, f64, f64)>,
    dropped: u64,
}

/// Per-swapchain trace state (`M4DX_PRESENT_TRACE=1`).
pub struct Trace {
    w: Arc<Mutex<Window>>,
    start: f64,
    last_call: f64,
    presents: u64,
    /// Last shown presentedTime of the previous window, to measure across windows.
    last_shown: f64,
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p).round() as usize]
}

impl Trace {
    pub fn new() -> Option<Trace> {
        if !trace_on() {
            return None;
        }
        let now = CACurrentMediaTime();
        Some(Trace { w: Default::default(), start: now, last_call: 0.0, presents: 0, last_shown: 0.0 })
    }

    /// Before `drawable.present()`: registers the presented handler. `wait_ms`: time in nextDrawable.
    pub fn on_present(&mut self, layer: &CAMetalLayer, drawable: &ProtocolObject<dyn MTLDrawable>, wait_ms: f64, paced_ms: f64) {
        let now = CACurrentMediaTime();
        self.presents += 1;
        {
            let mut w = self.w.lock().unwrap();
            w.calls += 1;
            if self.last_call > 0.0 {
                w.call_gaps.push(now - self.last_call);
            }
            w.wait_ms.push(wait_ms);
            if paced_ms > 0.0 {
                w.paced += 1;
                w.paced_ms += paced_ms;
            }
            w.issued.insert(drawable.drawableID(), now);
        }
        self.last_call = now;
        let state = self.w.clone();
        let block = block2::RcBlock::new(move |d: NonNull<ProtocolObject<dyn MTLDrawable>>| {
            let d = unsafe { d.as_ref() };
            let (id, t) = (d.drawableID(), d.presentedTime());
            let mut w = state.lock().unwrap();
            let issued = w.issued.remove(&id).unwrap_or(0.0);
            if t == 0.0 {
                w.dropped += 1;
            } else {
                w.shown.push((id, t, t - issued));
            }
        });
        unsafe { drawable.addPresentedHandler(&*block as *const _ as *mut _) };
        if self.presents == 60 {
            report_props(layer, "after 60 presents", true);
        }
        if now - self.start >= 2.0 {
            self.report(now);
            report_props(layer, "", false);
        }
    }

    fn report(&mut self, now: f64) {
        let secs = now - self.start;
        self.start = now;
        let mut w = std::mem::take(&mut *self.w.lock().unwrap());
        // Drawables still waiting for their handler carry over to the next window.
        self.w.lock().unwrap().issued = std::mem::take(&mut w.issued);
        w.shown.sort_by_key(|s| s.0);
        let mut gaps = Vec::with_capacity(w.shown.len());
        let mut prev = self.last_shown;
        for s in &w.shown {
            if prev > 0.0 {
                gaps.push((s.1 - prev) * 1000.0);
            }
            prev = s.1;
        }
        if let Some(s) = w.shown.last() {
            self.last_shown = s.1;
        }
        let mut lat: Vec<f64> = w.shown.iter().map(|s| s.2 * 1000.0).filter(|l| *l > 0.0 && *l < 1000.0).collect();
        let mut calls: Vec<f64> = w.call_gaps.iter().map(|g| g * 1000.0).collect();
        eprintln!(
            "m4dx pacing: {:.1} presents/s, shown {} dropped {} ({:.1} shown/s); shown interval ms p10 {:.2} med {:.2} p90 {:.2} max {:.2}; \
             present->screen ms med {:.2} p90 {:.2}; call interval ms med {:.3} p90 {:.3}; nextDrawable ms med {:.3} p90 {:.3}; \
             paced {} ({:.1} ms)",
            w.calls as f64 / secs,
            w.shown.len(),
            w.dropped,
            w.shown.len() as f64 / secs,
            pct(&mut gaps, 0.1),
            pct(&mut gaps, 0.5),
            pct(&mut gaps, 0.9),
            pct(&mut gaps, 1.0),
            pct(&mut lat, 0.5),
            pct(&mut lat, 0.9),
            pct(&mut calls, 0.5),
            pct(&mut calls, 0.9),
            pct(&mut w.wait_ms, 0.5),
            pct(&mut w.wait_ms, 0.9),
            w.paced,
            w.paced_ms,
        );
    }
}

fn props(l: &CAMetalLayer) -> String {
    let s = l.drawableSize();
    let b = l.bounds();
    format!(
        "displaySync {} maxDrawables {} drawableSize {}x{} contentsScale {} pixelFormat {} framebufferOnly {} opaque {} bounds {}x{} hidden {} superlayer {}",
        l.displaySyncEnabled(),
        l.maximumDrawableCount(),
        s.width,
        s.height,
        l.contentsScale(),
        l.pixelFormat().0,
        l.framebufferOnly(),
        l.isOpaque(),
        b.size.width,
        b.size.height,
        l.isHidden(),
        l.superlayer().is_some(),
    )
}

/// Main thread: the window showing the layer (its delegate view's window), as AppKit sees it.
fn window_state(l: &CAMetalLayer) -> String {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2::sel;
    unsafe {
        let d: *mut AnyObject = msg_send![l, delegate];
        if d.is_null() {
            return "no delegate view".into();
        }
        let answers: bool = msg_send![d, respondsToSelector: sel!(window)];
        if !answers {
            return format!("delegate {} has no window", (*d).class().name().to_string_lossy());
        }
        let w: *mut AnyObject = msg_send![d, window];
        if w.is_null() {
            return format!("view {} not in a window", (*d).class().name().to_string_lossy());
        }
        let occl: usize = msg_send![w, occlusionState];
        let visible: bool = msg_send![w, isVisible];
        let mini: bool = msg_send![w, isMiniaturized];
        let space: bool = msg_send![w, isOnActiveSpace];
        let key: bool = msg_send![w, isKeyWindow];
        let num: isize = msg_send![w, windowNumber];
        let level: isize = msg_send![w, level];
        let frame: objc2_core_foundation::CGRect = msg_send![w, frame];
        let screen: *mut AnyObject = msg_send![w, screen];
        let sf: objc2_core_foundation::CGRect = if screen.is_null() { Default::default() } else { msg_send![screen, frame] };
        format!(
            "view {} window #{num} level {level} occlusion {:#x} ({}) visible {visible} miniaturized {mini} onActiveSpace {space} key {key} \
             frame {:.0},{:.0} {:.0}x{:.0} screen {:.0},{:.0} {:.0}x{:.0}",
            (*d).class().name().to_string_lossy(),
            occl,
            if occl & 2 != 0 { "visible" } else { "occluded" },
            frame.origin.x, frame.origin.y, frame.size.width, frame.size.height,
            sf.origin.x, sf.origin.y, sf.size.width, sf.size.height,
        )
    }
}

/// Logs the layer's properties as this thread sees them (`props`), then (asynchronously) as the main thread
/// sees them, with the state of its window. `M4DX_PRESENT_TRACE_PRES=1` also reads the presentation layer.
pub fn report_props(layer: &CAMetalLayer, when: &str, props_too: bool) {
    if props_too {
        eprintln!("m4dx pacing: layer {when} (present thread): {}", props(layer));
    }
    let ctx = Box::into_raw(Box::new((Retained::into_raw(layer.retain()), props_too))) as *mut c_void;
    extern "C" fn on_main(ctx: *mut c_void) {
        let (l, props_too) = *unsafe { Box::from_raw(ctx as *mut (*mut CAMetalLayer, bool)) };
        let l = unsafe { Retained::from_raw(l) }.unwrap();
        if props_too {
            eprintln!("m4dx pacing: layer (main thread, model): {}", props(&l));
        }
        eprintln!("m4dx pacing: window (main thread): {}", window_state(&l));
        if props_too && std::env::var_os("M4DX_PRESENT_TRACE_PRES").is_some() {
            eprintln!("m4dx pacing: reading the presentation layer");
            match unsafe { l.presentationLayer() } {
                Some(p) => match p.downcast::<CAMetalLayer>() {
                    Ok(p) => eprintln!("m4dx pacing: layer (main thread, presentation): {}", props(&p)),
                    Err(p) => eprintln!("m4dx pacing: layer (main thread, presentation, {}): bounds {:?}", p.class().name().to_string_lossy(), p.bounds()),
                },
                None => eprintln!("m4dx pacing: layer (main thread): no presentation layer"),
            }
        }
    }
    unsafe { dispatch_async_f(&raw const _dispatch_main_q as *mut c_void, ctx, on_main) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` back-to-back presents with SyncInterval `si` against a 100 Hz display: seconds taken.
    fn run(si: u32, n: u32) -> f64 {
        let mut p = Pacer { tat: 0.0, period: 0.01, presents: 0 };
        let t0 = CACurrentMediaTime();
        for _ in 0..n {
            p.pace(si);
        }
        CACurrentMediaTime() - t0
    }

    #[test]
    fn pacer_caps_rate() {
        // The first PACE_BURST + 1 presents pass at once, then one per n periods.
        let t = run(1, 34);
        assert!((0.29..0.36).contains(&t), "SyncInterval 1: {t} s");
        let t = run(2, 19);
        assert!((0.29..0.36).contains(&t), "SyncInterval 2: {t} s");
        assert!(run(0, 200) < 0.05, "SyncInterval 0 is never paced");
    }

    #[test]
    fn pacer_no_wait_below_rate() {
        // Presents slower than the display (here 1.5 periods apart) never wait.
        let mut p = Pacer { tat: 0.0, period: 0.01, presents: 0 };
        for _ in 0..20 {
            assert_eq!(p.pace(1), 0.0);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
}
