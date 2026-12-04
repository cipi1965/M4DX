// SPDX-License-Identifier: Apache-2.0
//
// Copyright 2023-2025 Apple Inc.
// Modifications Copyright 2026 the M4DX contributors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
//! Draw arithmetic for geometry/tessellation emulation through mesh pipelines: a Rust port of
//! the `IRRuntime4Draw*Emulation` helpers in Metal Shader Converter 4.0b3's
//! `metal_irconverter_runtime.h` (Apple, Apache-2.0). The full text of the licence is in
//! `LICENSES/Apache-2.0.txt`.
//!
//! Changes from the header: plain functions that return what to encode (the encoding itself is
//! in queue.rs); D3D12 topologies mapped here; counts too small for one primitive give no
//! threadgroups instead of wrapping around; the draw info is placed at its own 8-byte aligned
//! offset in the scratch buffer.

/// IRRuntimePrimitiveType.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Prim {
    Point = 0,
    Line = 1,
    LineStrip = 2,
    Triangle = 3,
    TriangleStrip = 4,
    LineWithAdj = 5,
    TriangleWithAdj = 6,
    LineStripWithAdj = 7,
}

impl Prim {
    /// From D3D_PRIMITIVE_TOPOLOGY. Patch lists map to Triangle, as in the header's enum.
    pub fn from_d3d(t: u32) -> Option<Prim> {
        Some(match t {
            1 => Prim::Point,
            2 => Prim::Line,
            3 => Prim::LineStrip,
            4 => Prim::Triangle,
            5 => Prim::TriangleStrip,
            10 => Prim::LineWithAdj,
            11 => Prim::LineStripWithAdj,
            12 => Prim::TriangleWithAdj,
            33..=64 => Prim::Triangle,
            _ => return None,
        })
    }

    fn vertex_count(self) -> u32 {
        match self {
            Prim::Point => 1,
            Prim::Line | Prim::LineStrip => 2,
            Prim::Triangle | Prim::TriangleStrip => 3,
            Prim::LineWithAdj | Prim::LineStripWithAdj => 4,
            Prim::TriangleWithAdj => 6,
        }
    }

    fn vertex_overlap(self) -> u32 {
        match self {
            Prim::TriangleStrip => 2,
            Prim::LineStrip => 1,
            Prim::LineStripWithAdj => 3,
            _ => 0,
        }
    }
}

/// IRRuntimeGeometryPipelineConfig.
#[derive(Clone, Copy, Debug)]
pub struct GeometryConfig {
    pub gs_vertex_size_in_bytes: u32,
    pub gs_max_input_primitives_per_mesh_threadgroup: u32,
    /// The GS's [instance(n)] count (not in Apple's config: see gs_draw_info).
    pub gs_instance_count: u32,
}

/// IRRuntimeTessellationPipelineConfig.
#[derive(Clone, Copy, Debug)]
pub struct TessellationConfig {
    /// IRRuntimeTessellatorOutputPrimitive: 1 point, 2 line, 3 triangle CW, 4 triangle CCW.
    pub output_primitive: u32,
    pub vs_output_size_in_bytes: u32,
    pub gs_max_input_primitives_per_mesh_threadgroup: u32,
    pub hs_max_patches_per_object_threadgroup: u32,
    pub hs_input_control_point_count: u32,
    pub hs_max_object_threads_per_threadgroup: u32,
    pub hs_max_tessellation_factor: f32,
    pub gs_instance_count: u32,
}

/// IRRuntimeDrawInfo (24 bytes; the shaders read it at kIRArgumentBufferUniformsBindPoint).
#[derive(Clone, Copy, Default, Debug)]
#[repr(C)]
pub struct DrawInfo {
    pub index_type: u16,
    pub primitive_topology: u8,
    pub threads_per_patch: u8,
    pub max_input_primitives_per_mesh_threadgroup: u16,
    pub object_threadgroup_vertex_stride: u16,
    pub mesh_threadgroup_primitive_stride: u16,
    pub gs_instance_count: u16,
    pub patches_per_object_threadgroup: u16,
    pub input_control_points_per_patch: u16,
    pub index_buffer: u64,
}
const _: () = assert!(size_of::<DrawInfo>() == 24);

/// What to encode for one emulated draw.
#[derive(Clone, Copy, Debug)]
pub struct Draw {
    /// IRRuntimeDrawParams: IRRuntimeDrawArgument or IRRuntimeDrawIndexedArgument (20 bytes),
    /// read at kIRArgumentBufferDrawArgumentsBindPoint.
    pub params: [u32; 5],
    pub info: DrawInfo,
    /// Object threadgroups (x, instances).
    pub object_tg_count: (u32, u32),
    pub object_tg_size: u32,
    pub mesh_tg_size: u32,
    /// Tessellation: object-stage threadgroup memory at index 0.
    pub object_tg_memory: Option<u32>,
}

/// Index type of an indexed draw: Some(false) 16-bit, Some(true) 32-bit; None = not indexed.
fn index_type(indexed: Option<bool>) -> u16 {
    match indexed {
        None => 0, // kIRNonIndexedDraw
        Some(false) => 1, // MTLIndexTypeUInt16 + 1
        Some(true) => 2,  // MTLIndexTypeUInt32 + 1
    }
}

fn object_tg_count(count: u32, stride: u32, prim: Prim, instances: u32) -> (u32, u32) {
    // For strips, the last k vertices can't start a full primitive.
    let usable = count.saturating_sub(prim.vertex_overlap());
    if stride == 0 || usable == 0 {
        return (0, instances);
    }
    (usable.div_ceil(stride), instances)
}

/// IRRuntimeCalculateDrawInfoForGSEmulation, except for `gs_instance_count`: Apple's runtime
/// header stores the draw's instance count there, but the object shader launches that many mesh
/// threadgroups per input batch (grid y = SV_GSInstanceID), so an instanced draw ran the GS once
/// per draw instance for every primitive. It takes the GS's [instance(n)] count (MSC 4.0b3).
fn gs_draw_info(prim: Prim, indexed: Option<bool>, vertex_size: u32, max_prims_per_mesh_tg: u32, gs_instance_count: u32) -> DrawInfo {
    let prim_vertices = prim.vertex_count();
    let alignment = prim_vertices;
    const TOTAL_PAYLOAD_BYTES: u32 = 16384;
    const PAYLOAD_BYTES_FOR_METADATA: u32 = 32;
    let payload_for_vertices = TOTAL_PAYLOAD_BYTES - PAYLOAD_BYTES_FOR_METADATA;
    let max_vertices_by_payload = ((payload_for_vertices / vertex_size.max(1)) / alignment) * alignment;
    const MAX_MESH_TGS_PER_OBJECT_TG: u32 = 1024;
    let max_prims_by_amplification = MAX_MESH_TGS_PER_OBJECT_TG * max_prims_per_mesh_tg;
    let mut max_prims_per_object_tg = (max_vertices_by_payload / prim_vertices).min(max_prims_by_amplification);
    const MAX_THREADS_PER_TG: u32 = 256;
    max_prims_per_object_tg = max_prims_per_object_tg.min(MAX_THREADS_PER_TG / prim_vertices);
    DrawInfo {
        index_type: index_type(indexed),
        primitive_topology: prim as u8,
        threads_per_patch: prim_vertices as u8,
        max_input_primitives_per_mesh_threadgroup: max_prims_per_mesh_tg as u16,
        object_threadgroup_vertex_stride: (max_prims_per_object_tg * prim_vertices) as u16,
        mesh_threadgroup_primitive_stride: max_prims_per_mesh_tg as u16,
        gs_instance_count: gs_instance_count.max(1) as u16,
        patches_per_object_threadgroup: max_prims_per_object_tg as u16,
        input_control_points_per_patch: prim_vertices as u16,
        index_buffer: 0,
    }
}

/// IRRuntime4DrawPrimitivesGeometryEmulation / IRRuntime4DrawIndexedPrimitivesGeometryEmulation.
/// `indexed`: Some((is_32bit, index buffer GPU address, start index, base vertex)).
pub fn geometry(cfg: &GeometryConfig, prim: Prim, indexed: Option<(bool, u64, u32, i32)>, count: u32, instance_count: u32, start_vertex: u32, start_instance: u32) -> Draw {
    let mut info = gs_draw_info(
        prim,
        indexed.map(|i| i.0),
        cfg.gs_vertex_size_in_bytes,
        cfg.gs_max_input_primitives_per_mesh_threadgroup,
        cfg.gs_instance_count,
    );
    let params = match indexed {
        Some((_, ib, start_index, base_vertex)) => {
            info.index_buffer = ib;
            [count, instance_count, start_index, base_vertex as u32, start_instance]
        }
        None => [count, instance_count, start_vertex, start_instance, 0],
    };
    let stride = info.object_threadgroup_vertex_stride as u32;
    Draw {
        params,
        info,
        object_tg_count: object_tg_count(count, stride, prim, instance_count),
        object_tg_size: stride + prim.vertex_overlap(),
        mesh_tg_size: cfg.gs_max_input_primitives_per_mesh_threadgroup,
        object_tg_memory: None,
    }
}

/// IRTessellatorThreadgroupVertexOverlap.
fn tess_vertex_overlap(output_primitive: u32) -> u16 {
    match output_primitive {
        1 => 0,
        2 => 1,
        _ => 2,
    }
}

/// IRRuntime4DrawPatchesTessellationEmulation / IRRuntime4DrawIndexedPatchesTessellationEmulation.
pub fn tessellation(cfg: &TessellationConfig, prim: Prim, indexed: Option<(bool, u64, u32, i32)>, count: u32, instance_count: u32, start_vertex: u32, start_instance: u32) -> Draw {
    let info = DrawInfo {
        index_type: index_type(indexed.map(|i| i.0)),
        primitive_topology: prim as u8,
        threads_per_patch: cfg.hs_max_object_threads_per_threadgroup as u8,
        max_input_primitives_per_mesh_threadgroup: cfg.gs_max_input_primitives_per_mesh_threadgroup as u16,
        object_threadgroup_vertex_stride: (cfg.hs_max_patches_per_object_threadgroup * cfg.hs_input_control_point_count) as u16,
        mesh_threadgroup_primitive_stride: (cfg.gs_max_input_primitives_per_mesh_threadgroup as u16).wrapping_sub(tess_vertex_overlap(cfg.output_primitive)),
        gs_instance_count: cfg.gs_instance_count as u16,
        patches_per_object_threadgroup: cfg.hs_max_patches_per_object_threadgroup as u16,
        input_control_points_per_patch: cfg.hs_input_control_point_count as u16,
        index_buffer: indexed.map_or(0, |i| i.1),
    };
    let params = match indexed {
        Some((_, _, start_index, base_vertex)) => [count, instance_count, start_index, base_vertex as u32, start_instance],
        None => [count, instance_count, start_vertex, start_instance, 0],
    };
    let stride = info.object_threadgroup_vertex_stride as u32;
    Draw {
        params,
        info,
        object_tg_count: object_tg_count(count, stride, prim, instance_count),
        object_tg_size: cfg.hs_max_patches_per_object_threadgroup * cfg.hs_max_object_threads_per_threadgroup,
        mesh_tg_size: cfg.gs_max_input_primitives_per_mesh_threadgroup,
        object_tg_memory: Some(15360),
    }
}

/// IRRuntime4DrawGetScratchBufferSize, with the draw info moved to an 8-byte aligned offset.
pub const SCRATCH_SIZE: u64 = 48;
pub const SCRATCH_INFO_OFFSET: u64 = 24;

/// Writes the scratch block (draw params, then draw info) to `dst` (SCRATCH_SIZE bytes).
pub fn write_scratch(d: &Draw, dst: *mut u8) {
    unsafe {
        std::ptr::write_bytes(dst, 0, SCRATCH_SIZE as usize);
        std::ptr::copy_nonoverlapping(d.params.as_ptr() as *const u8, dst, 20);
        std::ptr::write_unaligned(dst.add(SCRATCH_INFO_OFFSET as usize) as *mut DrawInfo, d.info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_to_quads() {
        // A point-list GS with 16-byte vertices and 1 input primitive per mesh threadgroup.
        let cfg = GeometryConfig { gs_vertex_size_in_bytes: 16, gs_max_input_primitives_per_mesh_threadgroup: 1, gs_instance_count: 1 };
        let d = geometry(&cfg, Prim::Point, None, 1, 1, 0, 0);
        assert_eq!(d.object_tg_count, (1, 1));
        assert_eq!(d.info.object_threadgroup_vertex_stride, 256);
        assert_eq!(d.object_tg_size, 256);
        assert_eq!(d.mesh_tg_size, 1);
    }

    #[test]
    fn strips_and_empty_draws() {
        let cfg = GeometryConfig { gs_vertex_size_in_bytes: 32, gs_max_input_primitives_per_mesh_threadgroup: 4, gs_instance_count: 1 };
        let d = geometry(&cfg, Prim::TriangleStrip, None, 2, 1, 0, 0);
        assert_eq!(d.object_tg_count.0, 0);
        let d = geometry(&cfg, Prim::TriangleStrip, Some((true, 0x1000, 3, -1)), 7, 2, 0, 5);
        assert_eq!(d.object_tg_count, (1, 2));
        assert_eq!(d.object_tg_size, d.info.object_threadgroup_vertex_stride as u32 + 2);
        assert_eq!(d.params, [7, 2, 3, u32::MAX, 5]);
        assert_eq!(d.info.gs_instance_count, 1, "draw instances are object grid y, not GS instances");
        assert_eq!(d.info.index_type, 2);
        assert_eq!(d.info.index_buffer, 0x1000);
    }
}
