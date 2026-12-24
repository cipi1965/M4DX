// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_PASSLOG=<file>: the GPU frame structure, one line per event, in submission order (lists
//! encoded at Close are written when they are committed). For tools/replay/passlog.py.
//!
//! Lines: `S <queue> <frame>` (an ExecuteCommandLists call), `L` (a list starts), `X` (the call's
//! leading barrier), `R ...` (render encoder opened: attachments with load/store), `r <draws> <end
//! reason>` (it ended), `C`/`c <n> <end reason>` (compute encoder: dispatches and copies), `K ...`
//! (a clear pass), `k rts` (SetRenderTargets of the same views kept the pass open), `k` (the pass stays open for the next list, Carry), `kn <why>` (it can't: Interp::carry_block), `k p` (a list of only state and barriers handed the previous list's pass on, M4DX_PASS_KEEP), `kb` (a transition kept in the open pass, M4DX_PASS_KEEP; `kw <after> <before>` when a later UAV-writing draw must end the pass), `B <tex> <before> <after>` (a D3D12 barrier), `Q <after> <before>` (a queue
//! barrier taken by an encoder), `P <stages>` (a producer barrier), `W`/`G` (fence wait / signal
//! on a queue), `U <encoders>` (M4DX_QUEUE_CHUNK: the call's command buffer committed here), `F <frame>`
//! (Present), `h` (a UAV barrier applied inside the open pass, Interp::hold_uav), `A <geo access>
//! <geo writes> <ps access> <writes>` (a graphics pipeline's UAV use, at creation), `Z <tex> <kind>
//! <all|mip/slice/planes>` (a discard op), `q b|e|B <index> <in pass>` (an occlusion BeginQuery, EndQuery or binary
//! EndQuery, and whether a render pass was open), `N <attachment> <tex> <src> <MTLPixelFormat> <w>x<h> <mip>/<slice>`
//! (a load became DontCare, before the pass's `R` line, where its load shows as `D`: src 1 DiscardResource,
//! 2 aliasing), `O <attachment> <tex> <why>` (a store became DontCare: why 1 discarded
//! later in the pass, 2 discarded after the pass with nothing in between), `J b|i|k|d` (an EndQuery
//! timestamp: at command-buffer level, inside the open encoder, inside it with the encoder kept open (M4DX_ENC_FOLD's
//! ExecuteCommandLists encoder), or deferred to the next encoder: M4DX_TS_INLINE),
//! `J n <count>` (deferred timestamps written at the start of this encoder), `J e <count>` (in an encoder of their own),
//! `Ra` (after `R`: each attachment texture's sample count, storage mode, compression type, usage, size), `Dp <vs> <ps>`
//! (a draw whose shaders differ from the previous draw's in the pass), `Tc <texture> <dxgi> <flags> <usage>` (texture created),
//! `Tb <bytes> <src storage> <dst storage> <cmd flags>` (a CopyBufferRegion encoded), `te` / `tq` (a copy's encoder barrier /
//! All->All queue barrier in the open compute encoder), `tes` / `tqs` / `Qs <after> <before>` (one left out by
//! M4DX_BARRIER_RELAX c / q), `fa <n>` (M4DX_BARRIER_RELAX=f: a pass ordered all earlier fragment work, n attachments forgotten),
//! `Cm <queue> <value> <command buffers>` (a commit; `!E <queue> <value> ...` names a failed one), and GPU memory, to match
//! a gpuEvent report's fault address (hex): `Ha <address> <size> <kind>` / `Hr <address>` / `Hf <address> <size>` (a heap,
//! or a committed buffer's own: created, released by the app, freed), `Ba` / `Br` / `Bf` (the same for buffers; `Br` alone
//! is a placed one), `Ta` / `Tr` / `Tf` (committed textures, by resource ID: Metal gives them no address). faultlog.rs keeps
//! the same lines in memory without the pass log. `Dz <use> <write masks> <ro> <scissor>`
//! (what the draw's pipeline does to the attachments, Pipeline::att_use; when it changes within the pass).
//! M4DX_ATT_TRIM, <slots> in hex (bits 0-7 colour, 100 depth/stencil: Interp::pass_trim): `Nt <slots>` (after `R`:
//! attachments replaced by placeholders, which `R` shows as texture 0, like a null RTV's), `Nx <slots>` (a draw touches
//! one of them: the pass ends), `Kx trim <slots>` (the same for a draw that would have continued the previous list's pass).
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
    static LAST_PSO: std::cell::Cell<[u64; 2]> = const { std::cell::Cell::new([0, 0]) };
    static LAST_USE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// `Dp <vs> <ps>`: a draw whose pipeline's shaders (FNV-1a of the VS and PS bytecode) differ from the
/// previous draw's in this pass (tools/replay/pass_cost.py). `pass_start` resets it at each `R` line.
pub fn draw_pso(h: [u64; 2]) {
    if on() && LAST_PSO.with(|l| l.replace(h)) != h {
        ev(|| format!("Dp {:016x} {:016x}", h[0], h[1]));
    }
}

pub fn pass_start() {
    LAST_PSO.with(|l| l.set([0, 0]));
    LAST_USE.with(|l| l.borrow_mut().clear());
}

/// `Dz <att_use> <write masks> <ro> <scissor x,y,w,h>`: logged when it differs from the pass's previous draw.
pub fn draw_use(s: String) {
    if on() && LAST_USE.with(|l| *l.borrow() != s) {
        LAST_USE.with(|l| *l.borrow_mut() = s.clone());
        ev(|| s);
    }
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
