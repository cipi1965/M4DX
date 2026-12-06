// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_STATS_CALLS=1 (next to M4DX_STATS): a census of the Metal calls command-list encoding makes, by
//! kind, printed in each stats report as `| mtl_calls <kind>=<n> ...` (research/metal_call_diet.md).
//! `*_same` counts the calls of a kind that set the value already set (render state on the same render
//! encoder, argument-table slots, root arguments uploaded with the bytes of the previous upload): what
//! a redundancy filter could leave out. Off: one relaxed load per call site.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;

macro_rules! kinds {
    ($($k:ident = $name:literal,)*) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[derive(Clone, Copy)]
        #[repr(usize)]
        pub enum K { $($k,)* N }
        const NAMES: [&str; K::N as usize] = [$($name,)*];
    };
}

kinds! {
    Draw = "draw",
    DrawIndexed = "draw_indexed",
    DrawIndirect = "draw_indirect",
    Dispatch = "dispatch",
    DispatchIndirect = "dispatch_indirect",
    RenderPso = "set_render_pso",
    RenderPsoSame = "set_render_pso_same",
    Dss = "set_dss",
    DssSame = "set_dss_same",
    Raster = "set_raster(cull+winding+fill+clip)",
    RasterSame = "set_raster_same",
    Bias = "set_depth_bias",
    BiasSame = "set_depth_bias_same",
    Blend = "set_blend_color",
    BlendSame = "set_blend_color_same",
    Stencil = "set_stencil_ref",
    StencilSame = "set_stencil_ref_same",
    Viewports = "set_viewports",
    ViewportsSame = "set_viewports_same",
    Scissors = "set_scissors",
    ScissorsSame = "set_scissors_same",
    OpState = "set_state_at_op(blend/stencil/bias records)",
    TableHeap = "table_heaps",
    TableHeapSame = "table_heaps_same",
    TableRoot = "table_root",
    TableRootSame = "table_root_same",
    RootUpload = "root_upload",
    RootUploadSame = "root_upload_same_bytes",
    TableVb = "table_vb",
    TableVbSame = "table_vb_same",
    TableOther = "table_other",
    BindRender = "bind_table_render",
    BindRenderSame = "bind_table_render_same",
    BindCompute = "bind_table_compute",
    BindComputeSame = "bind_table_compute_same",
    ComputePso = "set_compute_pso",
    ComputePsoSame = "set_compute_pso_same",
    ResidencyAdd = "residency_add",
    ResidencyRemove = "residency_remove",
    ResidencyCommit = "residency_commit",
    UploadChunkNew = "upload_chunk_new",
    ScratchBufferNew = "scratch_buffer_new",
    TempTextureNew = "temp_texture_new",
    TimestampWrite = "timestamp_write",
    LabelsDebug = "labels_debug",
}

static N: [AtomicU64; K::N as usize] = [const { AtomicU64::new(0) }; K::N as usize];

/// The census is on (M4DX_STATS set and M4DX_STATS_CALLS=1).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::stats::enabled() && std::env::var("M4DX_STATS_CALLS").is_ok_and(|v| !v.is_empty() && v != "0"))
}

#[inline]
pub fn n(k: K, by: u64) {
    if on() {
        N[k as usize].fetch_add(by, Relaxed);
    }
}

/// Counts a call of kind `k`, and of `same` (the next kind, `*_same`) when it set what was set already.
#[inline]
pub fn set(k: K, same: bool) {
    if on() {
        N[k as usize].fetch_add(1, Relaxed);
        if same {
            N[k as usize + 1].fetch_add(1, Relaxed);
        }
    }
}

/// The report's `mtl_calls` part (resets the window).
pub fn report() -> String {
    if !on() {
        return String::new();
    }
    let mut s = String::from(" | mtl_calls");
    for (i, c) in N.iter().enumerate() {
        let v = c.swap(0, Relaxed);
        if v > 0 {
            s += &format!(" {}={}", NAMES[i], v);
        }
    }
    s
}
