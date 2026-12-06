// SPDX-License-Identifier: LGPL-3.0-or-later
//! Render-target contents that D3D12 says are undefined, so a render pass needn't load them.
//!
//! At encode time, within one unit (an ExecuteCommandLists call with M4DX_ENCODE_ASYNC=queue, whose
//! lists are encoded together and in order, `Ecl`; one command list otherwise): a subresource is *undefined* from a DiscardResource
//! (`M4DX_OP_DISCARD`, kind RESOURCE) or, with `M4DX_DISCARD=2`, from an aliasing barrier that
//! makes its texture active (kind ALIAS_AFTER), until anything may write it. The first render pass
//! that attaches it then uses a DontCare load action instead of Load (`Encoder::begin_render`).
//!
//! What counts as a write (the subresource is defined again, conservatively for whole textures):
//! being attached to a render pass, a clear (RTV, DSV, UAV), a copy or resolve into the texture, a
//! transition barrier into or out of UNORDERED_ACCESS (shaders may write it through a UAV we don't
//! track; D3D12 needs the texture in that state for UAV writes), and for simultaneous-access
//! textures with ShaderWrite usage (promoted to UNORDERED_ACCESS without a barrier) any draw,
//! dispatch or ExecuteIndirect. Anything unknown forgets everything. Nothing carries over to
//! another unit. Store actions: `Scan`, `PendingStore`.
//!
//! D3D12 rules this relies on: after DiscardResource the whole subresource is undefined, so a pass
//! that covers only part of it may still skip the load. A depth-stencil discard covers both planes
//! of the subresources it names (planes are tracked separately: depth and stencil attachments have
//! their own load actions). After an aliasing barrier activates a render target or depth-stencil
//! texture, its contents are undefined until a Clear, Discard or Copy initialises it. vkd3d-proton
//! (LGPL-2.1-or-later, libs/vkd3d/command.c, aliasing barriers and DiscardResource) treats the
//! activated texture the same way, through the initialising command; this file shares no code
//! with it.
use crate::wire;
use objc2_metal::{MTLPixelFormat, MTLTexture, MTLTextureType, MTLTextureUsage};

/// `M4DX_DISCARD`: unset or 1 (default) = DiscardResource, 0 = off (Load/Store everywhere, as before),
/// 2 = also aliasing barriers.
pub fn mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_DISCARD").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        _ => 1,
    })
}

/// `M4DX_DISCARD_FORCE_LOAD=1` (debug, for bisecting): all tracking as usual (passlog `N` lines, store
/// decisions), but render passes keep the Load action instead of DontCare.
pub fn force_load() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_DISCARD_FORCE_LOAD").is_ok_and(|v| v == "1"))
}

/// `M4DX_DISCARD_STORE=1` (opt-in, with `M4DX_DISCARD` 1 or 2): DontCare *stores* too (passes that
/// attach a texture discarded later in the unit defer their store action, `Scan`). Off by default:
/// an app that discards a target before its last reader in the same call (invalid D3D12, but native
/// drivers treat the discard as a hint) then reads stale contents, and on HZD no store ever qualified.
pub fn stores() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_DISCARD_STORE").is_ok_and(|v| v == "1") && !no_defer())
}

/// `M4DX_DISCARD_NO_DEFER=1` (debug): passes never defer their store action (no MTLStoreActionUnknown,
/// always Store; so no DontCare stores either).
pub fn no_defer() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_DISCARD_NO_DEFER").is_ok_and(|v| v == "1"))
}

/// Why a subresource is undefined.
pub const SRC_DISCARD: u8 = 1;
pub const SRC_ALIAS: u8 = 2;

#[derive(Clone, Copy, PartialEq)]
struct Mark {
    tex: u64,
    /// wire::M4DX_DISCARD_ALL: every subresource and plane.
    mip: u32,
    slice: u32,
    /// Bit 0 colour/depth, bit 1 stencil.
    planes: u8,
    src: u8,
    /// Shaders may write the texture (UAV) without a barrier we see: a simultaneous-access texture
    /// with ShaderWrite usage.
    uav: bool,
}

/// Explode a whole-texture mark into per-subresource marks only up to this many subresources.
const EXPLODE_MAX: u32 = 256;

#[derive(Default, Clone, PartialEq)]
pub struct Undef {
    marks: Vec<Mark>,
    /// Some mark may have `uav` set (draws and dispatches then drop those).
    has_uav: bool,
}

impl Undef {
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// An M4DX_OP_DISCARD record. `attached`: textures of the open render pass (a discard of one of
    /// them is ignored: the pass has already drawn).
    pub fn record(&mut self, c: &wire::m4dx_cmd_discard, attached: &[u64]) {
        let src = match c.kind & 0xff {
            wire::M4DX_DISCARD_RESOURCE => SRC_DISCARD,
            wire::M4DX_DISCARD_ALIAS_AFTER if mode() >= 2 => SRC_ALIAS,
            _ => return,
        };
        if c.texture == 0 || attached.contains(&c.texture) {
            return;
        }
        let Some(t) = (unsafe { crate::handles::texture(c.texture) }) else { return };
        // 3D textures: render-target layers are depth planes, not subresources. Not tracked.
        if t.ty == MTLTextureType::Type3D {
            return;
        }
        // A UAV write needs the texture in UNORDERED_ACCESS: a transition barrier we see (after_op),
        // except for simultaneous-access textures, which are promoted implicitly.
        let uav = c.kind & wire::M4DX_DISCARD_SIMULTANEOUS != 0 && t.mtl.usage().contains(MTLTextureUsage::ShaderWrite);
        self.has_uav |= uav;
        if self.marks.iter().any(|m| m.tex == c.texture && m.mip == wire::M4DX_DISCARD_ALL) {
            return;
        }
        if c.mip == wire::M4DX_DISCARD_ALL {
            self.drop_tex(c.texture);
            self.marks.push(Mark { tex: c.texture, mip: c.mip, slice: 0, planes: 3, src, uav });
            return;
        }
        let planes = (c.planes & 3) as u8;
        if planes == 0 {
            return;
        }
        if let Some(m) = self.marks.iter_mut().find(|m| m.tex == c.texture && m.mip == c.mip && m.slice == c.slice) {
            m.planes |= planes;
            m.src = m.src.min(src);
        } else {
            self.marks.push(Mark { tex: c.texture, mip: c.mip, slice: c.slice, planes, src, uav });
        }
    }

    /// Whether every plane in `planes` of slices [slice, slice + slices) of `mip` is undefined: the
    /// reason (SRC_*), or 0.
    pub fn undefined(&self, tex: u64, mip: u32, slice: u32, slices: u32, planes: u8) -> u8 {
        if self.marks.is_empty() {
            return 0;
        }
        let mut src = 0u8;
        for s in slice..slice + slices.max(1) {
            let Some(m) = self.marks.iter().find(|m| {
                m.tex == tex && (m.mip == wire::M4DX_DISCARD_ALL || (m.mip == mip && m.slice == s && m.planes & planes == planes))
            }) else {
                return 0;
            };
            src = if src == 0 { m.src } else { src.min(m.src) };
        }
        src
    }

    /// The subresources a render pass attaches are defined from now on.
    pub fn written(&mut self, tex: u64, mip: u32, slice: u32, slices: u32, planes: u8) {
        if !self.marks.iter().any(|m| m.tex == tex) {
            return;
        }
        let range = slice..slice + slices.max(1);
        if let Some(i) = self.marks.iter().position(|m| m.tex == tex && m.mip == wire::M4DX_DISCARD_ALL) {
            let all = self.marks.swap_remove(i);
            // The rest of the texture stays undefined: one mark per subresource, if that's few.
            let Some(t) = (unsafe { crate::handles::texture(tex) }) else { return };
            let stencil = t.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
            let (mips, layers) = (t.mips.max(1), t.array.max(1));
            if mips.saturating_mul(layers) > EXPLODE_MAX {
                return;
            }
            for m in 0..mips {
                for s in 0..layers {
                    self.marks.push(Mark { mip: m, slice: s, planes: if stencil { 3 } else { 1 }, ..all });
                }
            }
        }
        self.marks.retain_mut(|m| {
            if m.tex == tex && m.mip == mip && range.contains(&m.slice) {
                m.planes &= !planes;
            }
            m.planes != 0
        });
    }

    fn drop_tex(&mut self, tex: u64) {
        self.marks.retain(|m| m.tex != tex);
    }

    /// After a command was encoded (not for commands skipped by predication): forgets what it may
    /// have written.
    pub fn after_op(&mut self, op: u32, rec: &[u8]) {
        if self.marks.is_empty() {
            return;
        }
        fn rd<T: Copy>(rec: &[u8]) -> Option<T> {
            (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
        }
        let tex = match op {
            // A transition into or out of UNORDERED_ACCESS: the texture may be (or have been) written
            // through a UAV in between. UAV and aliasing barriers (texture 0) change nothing.
            wire::M4DX_OP_BARRIER => {
                const UNORDERED_ACCESS: u32 = 0x8;
                // A UAV barrier naming its resource (wire v33) is a UAV barrier all the same.
                match rd::<wire::m4dx_cmd_barrier>(rec).map(|mut b| {
                    crate::queue::uav_barrier_resource(&mut b);
                    b
                }) {
                    Some(b) if b.texture == 0 || (b.state_before | b.state_after) & UNORDERED_ACCESS == 0 => return,
                    b => b.map(|b| b.texture),
                }
            }
            wire::M4DX_OP_NOP
            | wire::M4DX_OP_DISCARD
            | wire::M4DX_OP_SET_PIPELINE
            | wire::M4DX_OP_SET_RENDER_TARGETS
            | wire::M4DX_OP_SET_VIEWPORTS
            | wire::M4DX_OP_SET_SCISSORS
            | wire::M4DX_OP_SET_TOPOLOGY
            | wire::M4DX_OP_SET_VERTEX_BUFFERS
            | wire::M4DX_OP_SET_ROOT_SIGNATURE
            | wire::M4DX_OP_SET_DESCRIPTOR_HEAPS
            | wire::M4DX_OP_SET_ROOT_TABLE
            | wire::M4DX_OP_SET_ROOT_DESCRIPTOR
            | wire::M4DX_OP_SET_ROOT_CONSTANTS
            | wire::M4DX_OP_SET_INDEX_BUFFER
            | wire::M4DX_OP_SET_BLEND_FACTOR
            | wire::M4DX_OP_SET_STENCIL_REF
            | wire::M4DX_OP_SET_STENCIL_REFS
            | wire::M4DX_OP_SET_DEPTH_BIAS
            | wire::M4DX_OP_SET_PREDICATION
            | wire::M4DX_OP_SO_SET_TARGETS
            // Buffers only (queries resolve into buffers).
            | wire::M4DX_OP_COPY_BUFFER
            | wire::M4DX_OP_COPY_TEXTURE_TO_BUFFER
            | wire::M4DX_OP_WRITE_QUERY
            | wire::M4DX_OP_WRITE_IMMEDIATE => return,
            // Render-target writes were handled when the pass began; UAV writes may hit any
            // shader-writable texture.
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED | wire::M4DX_OP_DISPATCH | wire::M4DX_OP_EXECUTE_INDIRECT => {
                if self.has_uav {
                    self.marks.retain(|m| !m.uav);
                    self.has_uav = false;
                }
                return;
            }
            wire::M4DX_OP_CLEAR_RTV => rd::<wire::m4dx_cmd_clear_rtv>(rec).map(|c| c.texture),
            wire::M4DX_OP_CLEAR_DSV => rd::<wire::m4dx_cmd_clear_dsv>(rec).map(|c| c.texture),
            wire::M4DX_OP_CLEAR_UAV => rd::<wire::m4dx_cmd_clear_uav>(rec).map(|c| c.texture),
            wire::M4DX_OP_COPY_BUFFER_TO_TEXTURE => rd::<wire::m4dx_cmd_copy_buffer_to_texture>(rec).map(|c| c.dst),
            wire::M4DX_OP_COPY_TEXTURE => rd::<wire::m4dx_cmd_copy_texture>(rec).map(|c| c.dst),
            wire::M4DX_OP_RESOLVE => rd::<wire::m4dx_cmd_resolve>(rec).map(|c| c.dst),
            _ => None,
        };
        match tex {
            Some(t) => self.drop_tex(t),
            None => self.marks.clear(),
        }
    }
}


/// Store-action candidates of one unit of encoding (an ExecuteCommandLists call in
/// M4DX_ENCODE_ASYNC=queue, a command list otherwise), found by scanning its streams before encoding.
///
/// A render pass needn't store an attachment when, after the pass ends, a discard covering the
/// attachment's subresources comes before any command that may read a texture (draws, dispatches,
/// copies, resolves, clears: shaders may sample anything through descriptors, so any of them counts).
/// Positions count every record of the unit's streams, in order (`Ecl::base` + index in the list).
#[derive(Default, Clone)]
pub struct Scan {
    /// (position, discarded subresources), in order.
    discards: Vec<(u32, Mark)>,
    /// Positions of commands that may read textures, in order.
    touch: Vec<u32>,
}

impl Scan {
    /// `streams`: the unit's command lists in submission order.
    pub fn build(streams: &[&[u8]]) -> Scan {
        if mode() == 0 || !stores() {
            return Scan::default();
        }
        Scan::scan(streams)
    }

    /// `build` without the mode checks.
    fn scan(streams: &[&[u8]]) -> Scan {
        let mut s = Scan::default();
        if !Scan::any_discard(streams) {
            return s;
        }
        let mut pos = 0u32;
        for bytes in streams {
            let mut b = *bytes;
            while b.len() >= size_of::<wire::m4dx_cmd_header>() {
                let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const _) };
                let size = h.size as usize;
                if size < size_of::<wire::m4dx_cmd_header>() || size > b.len() {
                    return Scan::default();
                }
                match h.op as u32 {
                    // Predicated discards may not happen: no store candidates in this unit at all.
                    wire::M4DX_OP_SET_PREDICATION => return Scan::default(),
                    wire::M4DX_OP_DISCARD if size >= size_of::<wire::m4dx_cmd_discard>() => {
                        let c: wire::m4dx_cmd_discard = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const _) };
                        let ok = match c.kind & 0xff {
                            wire::M4DX_DISCARD_RESOURCE => true,
                            wire::M4DX_DISCARD_ALIAS_BEFORE => mode() >= 2,
                            _ => false,
                        };
                        let planes = if c.mip == wire::M4DX_DISCARD_ALL { 3 } else { (c.planes & 3) as u8 };
                        if ok && c.texture != 0 && planes != 0 {
                            s.discards.push((pos, Mark { tex: c.texture, mip: c.mip, slice: c.slice, planes, src: 0, uav: false }));
                        }
                    }
                    op if !no_texture_access(op) => s.touch.push(pos),
                    _ => {}
                }
                pos += 1;
                b = &b[size..];
            }
        }
        if s.discards.is_empty() {
            s.touch = Vec::new();
        }
        s
    }

    pub fn is_empty(&self) -> bool {
        self.discards.is_empty()
    }

    /// Some stream has a DISCARD record and none a SET_PREDICATION (build returns an empty Scan
    /// otherwise): most calls have no discard, and finding that needs no touch list.
    fn any_discard(streams: &[&[u8]]) -> bool {
        let mut any = false;
        for bytes in streams {
            let mut b = *bytes;
            while b.len() >= size_of::<wire::m4dx_cmd_header>() {
                let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const _) };
                let size = h.size as usize;
                if size < size_of::<wire::m4dx_cmd_header>() || size > b.len() {
                    return false;
                }
                match h.op as u32 {
                    wire::M4DX_OP_SET_PREDICATION => return false,
                    wire::M4DX_OP_DISCARD => any = true,
                    _ => {}
                }
                b = &b[size..];
            }
        }
        any
    }

    /// Some discard of `tex` comes after `pos`: a pass beginning there defers its store action.
    pub fn later(&self, tex: u64, pos: u32) -> bool {
        let i = self.discards.partition_point(|d| d.0 <= pos);
        self.discards[i..].iter().any(|d| d.1.tex == tex)
    }

    /// A pass that ends at `pos` (the command at `pos` comes after it) needn't store these
    /// subresources: discards cover all of them before the next command that may read a texture.
    pub fn killed(&self, tex: u64, mip: u32, slice: u32, slices: u32, planes: u8, pos: u32) -> bool {
        let end = self.touch[self.touch.partition_point(|&t| t < pos)..].first().copied().unwrap_or(u32::MAX);
        let i = self.discards.partition_point(|d| d.0 < pos);
        let window: Vec<&Mark> = self.discards[i..].iter().take_while(|d| d.0 < end).map(|d| &d.1).filter(|m| m.tex == tex).collect();
        if window.is_empty() {
            return false;
        }
        if window.iter().any(|m| m.mip == wire::M4DX_DISCARD_ALL) {
            return true;
        }
        // Planes may come from different records (one per subresource).
        (slice..slice + slices.max(1)).all(|s| {
            let got = window.iter().filter(|m| m.mip == mip && m.slice == s).fold(0u8, |a, m| a | m.planes);
            got & planes == planes
        })
    }
}

/// The position (Scan) of each stream's first record when `streams` are one unit, as `Scan::build`
/// counts them (`Ecl::base` for a list encoded apart from the ones before it, M4DX_QUEUE_THREADS).
pub fn list_bases(streams: &[&[u8]]) -> Vec<u32> {
    let mut out = Vec::with_capacity(streams.len());
    let mut pos = 0u32;
    for bytes in streams {
        out.push(pos);
        let mut b = *bytes;
        while b.len() >= size_of::<wire::m4dx_cmd_header>() {
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > b.len() {
                break;
            }
            pos += 1;
            b = &b[size..];
        }
    }
    out
}

/// Commands that read or write no texture (state, barriers, discards, buffer-only work).
pub fn no_texture_access(op: u32) -> bool {
    matches!(
        op,
        wire::M4DX_OP_NOP
            | wire::M4DX_OP_BARRIER
            | wire::M4DX_OP_DISCARD
            | wire::M4DX_OP_SET_PIPELINE
            | wire::M4DX_OP_SET_RENDER_TARGETS
            | wire::M4DX_OP_SET_VIEWPORTS
            | wire::M4DX_OP_SET_SCISSORS
            | wire::M4DX_OP_SET_TOPOLOGY
            | wire::M4DX_OP_SET_VERTEX_BUFFERS
            | wire::M4DX_OP_SET_ROOT_SIGNATURE
            | wire::M4DX_OP_SET_DESCRIPTOR_HEAPS
            | wire::M4DX_OP_SET_ROOT_TABLE
            | wire::M4DX_OP_SET_ROOT_DESCRIPTOR
            | wire::M4DX_OP_SET_ROOT_CONSTANTS
            | wire::M4DX_OP_SET_INDEX_BUFFER
            | wire::M4DX_OP_SET_BLEND_FACTOR
            | wire::M4DX_OP_SET_STENCIL_REF
            | wire::M4DX_OP_SET_STENCIL_REFS
            | wire::M4DX_OP_SET_DEPTH_BIAS
            | wire::M4DX_OP_SO_SET_TARGETS
            | wire::M4DX_OP_COPY_BUFFER
            | wire::M4DX_OP_WRITE_QUERY
            | wire::M4DX_OP_WRITE_IMMEDIATE
    )
}

/// Attachment slots of a PendingStore besides colour 0-7.
pub const SLOT_DEPTH: u8 = 8;
pub const SLOT_STENCIL: u8 = 9;

/// An attachment of the open render pass whose store action is decided when the pass ends (it began
/// with MTLStoreActionUnknown because the unit discards the texture later, `Scan::later`).
#[derive(Clone, Copy)]
pub struct PendingStore {
    pub slot: u8,
    pub tex: u64,
    pub mip: u32,
    pub slice: u32,
    pub slices: u32,
    /// Bit 0 colour/depth, bit 1 stencil.
    pub plane: u8,
    /// A DiscardResource covering it came while the pass was open, and no draw since.
    pub discarded: bool,
    /// That record's kind (M4DX_DISCARD_SIMULTANEOUS).
    pub kind: u32,
}

impl PendingStore {
    /// An M4DX_OP_DISCARD record (kind RESOURCE) while the pass is open.
    pub fn on_discard(&mut self, c: &wire::m4dx_cmd_discard) {
        if c.kind & 0xff != wire::M4DX_DISCARD_RESOURCE || c.texture != self.tex {
            return;
        }
        if c.mip == wire::M4DX_DISCARD_ALL
            || (c.mip == self.mip && self.slices <= 1 && c.slice == self.slice && c.planes as u8 & self.plane == self.plane)
        {
            self.discarded = true;
            self.kind = c.kind;
        }
    }

    /// Why the store can be skipped when the pass ends at `pos` (1: discarded later in the pass, 2:
    /// discarded after it, `Scan::killed`), or 0 (store).
    pub fn decide(&self, scan: &Scan, pos: u32) -> u8 {
        if self.discarded {
            1
        } else if scan.killed(self.tex, self.mip, self.slice, self.slices, self.plane, pos) {
            2
        } else {
            0
        }
    }
}

/// Discard state handed from one command list to the next of an ExecuteCommandLists call
/// (M4DX_ENCODE_ASYNC=queue: the call's lists are encoded together, in order).
#[derive(Default, Clone)]
pub struct Ecl {
    pub undef: Undef,
    pub scan: Scan,
    /// Position (Scan) of the next list's first record.
    pub base: u32,
}

impl Undef {
    /// A pass ended right after a DiscardResource of one of its attachments (PendingStore::discarded):
    /// the attached subresources are undefined from here on.
    pub fn mark(&mut self, p: &PendingStore) {
        for s in p.slice..p.slice + p.slices.max(1) {
            let c = wire::m4dx_cmd_discard {
                h: wire::m4dx_cmd_header { op: wire::M4DX_OP_DISCARD as _, flags: 0, size: size_of::<wire::m4dx_cmd_discard>() as _ },
                texture: p.tex,
                kind: p.kind,
                mip: p.mip,
                slice: s,
                planes: p.plane as u32,
            };
            self.record(&c, &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(op: u32, size: usize) -> Vec<u8> {
        let mut v = vec![0u8; size];
        let h = wire::m4dx_cmd_header { op: op as _, flags: 0, size: size as _ };
        unsafe { std::ptr::write_unaligned(v.as_mut_ptr() as *mut wire::m4dx_cmd_header, h) };
        v
    }

    fn discard(tex: u64) -> Vec<u8> {
        let c = wire::m4dx_cmd_discard {
            h: wire::m4dx_cmd_header { op: wire::M4DX_OP_DISCARD as _, flags: 0, size: size_of::<wire::m4dx_cmd_discard>() as _ },
            texture: tex,
            kind: wire::M4DX_DISCARD_RESOURCE,
            mip: wire::M4DX_DISCARD_ALL,
            slice: 0,
            planes: 3,
        };
        let mut v = vec![0u8; size_of::<wire::m4dx_cmd_discard>()];
        unsafe { std::ptr::write_unaligned(v.as_mut_ptr() as *mut wire::m4dx_cmd_discard, c) };
        v
    }

    #[test]
    fn list_bases_count_records() {
        let h = size_of::<wire::m4dx_cmd_header>();
        let a = [rec(wire::M4DX_OP_NOP, h), rec(wire::M4DX_OP_DRAW, h + 16)].concat();
        let b = rec(wire::M4DX_OP_DISPATCH, h + 8);
        let c = [rec(wire::M4DX_OP_NOP, h), rec(wire::M4DX_OP_NOP, h), rec(wire::M4DX_OP_NOP, h)].concat();
        assert_eq!(list_bases(&[&a, &b, &c, &[]]), vec![0, 2, 3, 6]);
    }

    #[test]
    fn scan_without_discard_is_empty() {
        let h = size_of::<wire::m4dx_cmd_header>();
        let a = [rec(wire::M4DX_OP_DRAW, h + 16), rec(wire::M4DX_OP_DISPATCH, h + 8)].concat();
        let s = Scan::scan(&[&a]);
        assert!(s.is_empty() && s.touch.is_empty());
        // With a discard: positions of the discard and of the texture-touching commands around it.
        let b = [rec(wire::M4DX_OP_DRAW, h + 16), discard(7), rec(wire::M4DX_OP_DISPATCH, h + 8)].concat();
        let s = Scan::scan(&[&a, &b]);
        assert_eq!(s.discards.iter().map(|d| d.0).collect::<Vec<_>>(), vec![3]);
        assert_eq!(s.touch, vec![0, 1, 2, 4]);
        assert!(s.later(7, 2) && !s.later(7, 3));
    }
}
