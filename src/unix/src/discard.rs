// SPDX-License-Identifier: LGPL-3.0-or-later
//! Render-target contents that D3D12 says are undefined, so a render pass needn't load them.
//!
//! Within one command list, at encode time: a subresource is *undefined* from a DiscardResource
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
//! another list.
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

/// `M4DX_DISCARD`: 0 = off (Load everywhere, as before), 1 (default) = DiscardResource,
/// 2 = also aliasing barriers.
pub fn mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_DISCARD").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        _ => 1,
    })
}

/// Why a subresource is undefined.
pub const SRC_DISCARD: u8 = 1;
pub const SRC_ALIAS: u8 = 2;

#[derive(Clone, Copy)]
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

#[derive(Default)]
pub struct Undef {
    marks: Vec<Mark>,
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
                match rd::<wire::m4dx_cmd_barrier>(rec) {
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
                self.marks.retain(|m| !m.uav);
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

