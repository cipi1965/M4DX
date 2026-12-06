// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_PASSLOG=<file>: the GPU frame structure, one line per event, in submission order (lists
//! encoded at Close are written when they are committed). For tools/replay/passlog.py.
//!
//! Lines: `S <queue> <frame>` (an ExecuteCommandLists call), `L` (a list starts), `X` (the call's
//! leading barrier), `R ...` (render encoder opened: attachments with load/store), `r <draws> <end
//! reason>` (it ended), `C`/`c <n> <end reason>` (compute encoder: dispatches and copies), `K ...`
//! (a clear pass), `k rts` (SetRenderTargets of the same views kept the pass open), `k` (the pass stays open for the next list, Carry), `B <tex> <before> <after>` (a D3D12 barrier), `Q <after> <before>` (a queue
//! barrier taken by an encoder), `P <stages>` (a producer barrier), `W`/`G` (fence wait / signal
//! on a queue), `U <encoders>` (M4DX_QUEUE_CHUNK: the call's command buffer committed here), `F <frame>`
//! (Present), `h` (a UAV barrier applied inside the open pass, Interp::hold_uav), `A <geo access>
//! <geo writes> <ps access> <writes>` (a graphics pipeline's UAV use, at creation), `Z <tex> <kind>
//! <all|mip/slice/planes>` (a discard op), `N <attachment> <tex> <src> <MTLPixelFormat> <w>x<h> <mip>/<slice>`
//! (a load became DontCare, before the pass's `R` line, where its load shows as `D`: src 1 DiscardResource,
//! 2 aliasing), `O <attachment> <tex> <why>` (a store became DontCare: why 1 discarded
//! later in the pass, 2 discarded after the pass with nothing in between).
use std::cell::RefCell;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

fn file() -> Option<&'static Mutex<std::fs::File>> {
    static F: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    F.get_or_init(|| std::env::var_os("M4DX_PASSLOG").and_then(|p| std::fs::File::create(p).ok()).map(Mutex::new)).as_ref()
}

pub fn on() -> bool {
    file().is_some()
}

thread_local! {
    static BUF: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Adds a line to the list being encoded on this thread.
pub fn ev(f: impl FnOnce() -> String) {
    if on() {
        let s = f();
        BUF.with(|b| b.borrow_mut().push(s));
    }
}

/// The lines of the list just encoded on this thread.
pub fn take() -> Vec<String> {
    if !on() {
        return Vec::new();
    }
    BUF.with(|b| std::mem::take(&mut *b.borrow_mut()))
}

/// Writes lines to the log now.
pub fn write(lines: &[String]) {
    let Some(f) = file() else { return };
    let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
    for l in lines {
        let _ = writeln!(f, "{l}");
    }
}

pub fn line(s: impl FnOnce() -> String) {
    if on() {
        write(&[s()]);
    }
}

/// M4DX_PASSLOG_LABELS=1 (with M4DX_PASSLOG): every encoder gets the label `m4dx#<n>` (a process-wide
/// counter) and the log a `# <n> <kind>` line where it begins, so an Instruments Metal trace's encoders
/// (their `event-label`) map to the log's events: which barrier, list or chunk boundary, timestamp or
/// pass end lies between two encoders. Debug only (one NSString per encoder).
pub fn label(enc: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTL4CommandEncoder>, kind: &str) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| on() && std::env::var("M4DX_PASSLOG_LABELS").is_ok_and(|v| v == "1")) {
        return;
    }
    use objc2_metal::MTL4CommandEncoder;
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    enc.setLabel(Some(&objc2_foundation::NSString::from_str(&format!("m4dx#{n}"))));
    ev(|| format!("# {n} {kind}"));
}
