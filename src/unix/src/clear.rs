// SPDX-License-Identifier: LGPL-2.1-or-later
//! Built-in compute kernels for ClearUnorderedAccessView{Uint,Float}.
//!
//! Textures are reached by `gpuResourceID` through a small argument buffer (no extra view objects);
//! one kernel per (component type, texture type).
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl};
use crate::wire;

const TYPES: [(&str, &str); 3] = [("f", "float"), ("u", "uint"), ("i", "int")];
/// (suffix, MSL texture type, coordinate expression, grid dimension)
const DIMS: [(&str, &str, &str); 5] = [
    ("1d", "texture1d", "gid.x"),
    ("1da", "texture1d_array", "gid.x, gid.y"),
    ("2d", "texture2d", "gid.xy"),
    ("2da", "texture2d_array", "gid.xy, gid.z"),
    ("3d", "texture3d", "gid"),
];

fn source() -> String {
    let mut s = String::from(
        "#include <metal_stdlib>\nusing namespace metal;\n\
         struct BufArgs { device uint *p; uint n; uint v; };\n\
         kernel void clear_buffer(constant BufArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) { if (i < a.n) a.p[i] = a.v; }\n",
    );
    for (ts, t) in TYPES {
        for (ds, tex, coord) in DIMS {
            s += &format!(
                "struct A_{ts}_{ds} {{ {tex}<{t}, access::write> t; vec<{t}, 4> v; }};\n\
                 kernel void clear_{ts}_{ds}(constant A_{ts}_{ds} &a [[buffer(0)]], uint3 gid [[thread_position_in_grid]]) {{ a.t.write(a.v, {coord}); }}\n"
            );
        }
    }
    s
}

pub struct Kernels {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    states: std::sync::Mutex<std::collections::HashMap<String, Mtl<ProtocolObject<dyn MTLComputePipelineState>>>>,
}
unsafe impl Send for Kernels {}
unsafe impl Sync for Kernels {}

impl Kernels {
    pub fn new(device: &Device) -> Result<Kernels, String> {
        let lib = device
            .mtl
            .newLibraryWithSource_options_error(&NSString::from_str(&source()), None)
            .map_err(|e| format!("clear kernels: {e:?}"))?;
        Ok(Kernels { lib, states: Default::default() })
    }

    pub fn pipeline(&self, device: &Device, name: &str) -> Option<Retained<ProtocolObject<dyn MTLComputePipelineState>>> {
        let mut m = self.states.lock().unwrap();
        if let Some(p) = m.get(name) {
            return Some(p.0.clone());
        }
        let f = self.lib.newFunctionWithName(&NSString::from_str(name))?;
        let p = device.mtl.newComputePipelineStateWithFunction_error(&f).ok()?;
        m.insert(name.into(), Mtl(p.clone()));
        Some(p)
    }
}

/// Kernel name, argument bytes (to put in an argument buffer) and grid for a clear.
pub fn plan(c: &wire::m4dx_cmd_clear_uav, tex: Option<&crate::device::Texture>) -> Option<(String, Vec<u8>, MTLSize)> {
    if c.texture == 0 {
        let n = (c.buffer_size / 4) as u32;
        let mut a = Vec::with_capacity(16);
        a.extend_from_slice(&c.buffer_va.to_le_bytes());
        a.extend_from_slice(&n.to_le_bytes());
        a.extend_from_slice(&c.values[0].to_le_bytes());
        return Some(("clear_buffer".into(), a, MTLSize { width: n as _, height: 1, depth: 1 }));
    }
    let t = tex?;
    let ts = match c.comp {
        wire::M4DX_CLEAR_UINT => "u",
        wire::M4DX_CLEAR_SINT => "i",
        _ => "f",
    };
    let (w, h, d) = ((t.width >> c.mip).max(1), (t.height >> c.mip).max(1), (t.depth >> c.mip).max(1));
    let slices = if c.slices == 0 { t.array.saturating_sub(c.first_slice).max(1) } else { c.slices };
    let (ds, grid) = match c.view_type {
        wire::M4DX_VIEW_1D => ("1d", (w, 1, 1)),
        wire::M4DX_VIEW_1D_ARRAY => ("1da", (w, slices, 1)),
        wire::M4DX_VIEW_2D_ARRAY => ("2da", (w, h, slices)),
        wire::M4DX_VIEW_3D => ("3d", (w, h, d)),
        _ => ("2d", (w, h, 1)),
    };
    let mut a = Vec::with_capacity(32);
    a.extend_from_slice(&c.view_id.to_le_bytes());
    a.extend_from_slice(&[0u8; 8]); // vec<T,4> is 16-byte aligned
    for v in c.values {
        a.extend_from_slice(&v.to_le_bytes());
    }
    Some((format!("clear_{ts}_{ds}"), a, MTLSize { width: grid.0 as _, height: grid.1 as _, depth: grid.2 as _ }))
}
