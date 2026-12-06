// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_UAV_RESOURCE=1 (where M4DX_UAV_TRACK is on): per-resource UAV barriers. Also used by
//! M4DX_DISPATCH_OVERLAP=1 (queue.rs `DispatchDeps`): which resources a dispatch may access, and by
//! M4DX_RR_NARROW=1 (queue.rs `Sync::geo_res`): which resources a draw's vertex-side stages may read.
//!
//! A D3D12 UAV barrier names a resource (`pResource`; NULL means every UAV). With this flag a UAV barrier
//! on R waits only for the shader stages that may have accessed R since the last UAV barrier on it,
//! instead of every stage that accessed any UAV (queue.rs `Sync::uav_barrier_on`). For that each
//! draw and dispatch notes which UAV resources its stages may access: the pipeline's UAV bindings
//! (`UavUse`, from the DXIL resource bindings and #209's per-stage write scan) are looked up in the
//! bound root arguments, and descriptor tables in the shader-visible heap. Anything that can't be
//! resolved cheaply (heap indexing, unbounded or large ranges, a root signature that isn't the
//! pipeline's, descriptors this registry doesn't know) counts as "may access any UAV".
//!
//! Resources are named by their unix handles, as the barriers name them. The registry maps the GPU
//! addresses of buffers and the resource IDs of textures and views back to those handles. It is only
//! filled while the flag is on.
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

/// The registry and binding resolution are on: M4DX_UAV_RESOURCE=1 (`uav_resource`) or
/// M4DX_DISPATCH_OVERLAP=1.
pub fn enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| uav_resource() || std::env::var("M4DX_DISPATCH_OVERLAP").is_ok_and(|v| v == "1"))
}

/// M4DX_UAV_RESOURCE=1: per-resource UAV barriers (queue.rs `Sync::uav_barrier_on`). Takes effect only
/// where M4DX_UAV_TRACK is (queue mode, where it is on by default; queue.rs `Sync::uav_res_on`).
pub fn uav_resource() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_UAV_RESOURCE").is_ok_and(|v| v == "1"))
}

/// M4DX_RR_NARROW=1 (queue mode with M4DX_LIST_CARRY): deferred vertex-side waits of render->render
/// transitions go only to draws whose vertex-side stages may read the resource (queue.rs `Sync::draw`,
/// research/rr_narrow.md). Off by default.
pub fn rr_narrow() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_RR_NARROW").is_ok_and(|v| v == "1"))
}

/// The registry is kept: `enabled()`, or M4DX_RR_NARROW, or M4DX_STEREO=sbs (descriptor heaps by address).
pub fn registry_on() -> bool {
    enabled() || rr_narrow() || crate::stereo_sbs::enabled()
}

/// The one buffer containing `va` as (handle, start, end, cpu pointer).
pub fn buffer_range(va: u64) -> Option<(u64, u64, u64, u64)> {
    reg().read().unwrap().buffer_at(va)
}

/// M4DX_RENDER_DEPS=1 (with M4DX_UAV_RESOURCE=1; queue mode with M4DX_LIST_CARRY and
/// M4DX_PRODUCER_NARROW): render work waits for earlier dispatches only where its draws may access what
/// they accessed (queue.rs `Sync::rd_*`).
pub fn render_deps() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| uav_resource() && std::env::var("M4DX_RENDER_DEPS").is_ok_and(|v| v == "1"))
}

/// The buffer containing GPU address `va` (vertex, index or constant buffers): its handle, ANY when
/// unknown or ambiguous, None for address 0.
pub fn buffer_key(va: u64) -> Option<u64> {
    if va == 0 {
        return None;
    }
    Some(reg().read().unwrap().buffer_at(va).map_or(ANY, |b| b.0))
}

/// Where a pipeline stage's UAV binding lives in the root arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UavSlot {
    /// A root UAV descriptor: the GPU address at this byte offset of the top-level argument buffer.
    Root(u32),
    /// A descriptor table at this byte offset; the descriptor at this index from the table's start.
    Table(u32, u32),
}

/// The UAVs one group of shader stages (vertex-side, pixel or compute) of a pipeline may access.
#[derive(Clone, Debug, Default)]
pub struct UavUse {
    /// It accesses UAVs at all.
    pub access: bool,
    /// It may write them (sig::writes_uavs, per stage).
    pub writes: bool,
    /// Which UAVs can't be told: every UAV.
    pub any: bool,
    /// The bindings, resolved against the pipeline's root signature (`any` when that failed).
    pub slots: Vec<UavSlot>,
    /// Hash of the root signature the slots belong to (msc::RootSignature's).
    pub sig_hash: u64,
}

/// Bindings beyond this many descriptors count as "any".
pub const MAX_SLOTS: usize = 64;

/// A resource key: a unix handle, or ANY.
pub const ANY: u64 = 0;

#[derive(Default)]
struct Registry {
    /// Buffers by GPU address range: start -> (end, handle, cpu pointer). Non-overlapping.
    vas: BTreeMap<u64, (u64, u64, u64)>,
    /// Buffers overlapping one in `vas` (placed buffers aliasing others): (start, end, handle, cpu).
    aliased: Vec<(u64, u64, u64, u64)>,
    /// Texture, view and buffer-view resource IDs -> the handle of the texture or buffer.
    ids: HashMap<u64, u64>,
}

fn reg() -> &'static RwLock<Registry> {
    static R: std::sync::OnceLock<RwLock<Registry>> = std::sync::OnceLock::new();
    R.get_or_init(|| RwLock::new(Registry::default()))
}

/// A buffer was created: [va, va + size) with CPU pointer `cpu` (0 for private memory).
pub fn add_buffer(handle: u64, va: u64, size: u64, cpu: u64) {
    if !registry_on() || va == 0 || size == 0 {
        return;
    }
    let end = va.saturating_add(size);
    let mut r = reg().write().unwrap();
    let before = r.vas.range(..=va).next_back().is_some_and(|(_, (e, _, _))| *e > va);
    let inside = r.vas.range(va..end).next().is_some();
    if before || inside {
        r.aliased.push((va, end, handle, cpu));
    } else {
        r.vas.insert(va, (end, handle, cpu));
    }
}

/// A resource ID (texture, view, buffer view) the PE side may put in descriptors, owned by `handle`.
pub fn add_id(id: u64, handle: u64) {
    if !registry_on() || id == 0 {
        return;
    }
    reg().write().unwrap().ids.insert(id, handle);
}

/// A handle was released (its object is about to go away).
pub fn remove_buffer(handle: u64, va: u64) {
    if !registry_on() {
        return;
    }
    let mut r = reg().write().unwrap();
    if r.vas.get(&va).is_some_and(|(_, h, _)| *h == handle) {
        r.vas.remove(&va);
    }
    r.aliased.retain(|(_, _, h, _)| *h != handle);
}

/// A texture, view or buffer view was released: its resource ID can't be in valid descriptors any more
/// (the Metal object, and so the ID, lives on until the GPU is done with it).
pub fn remove_id(id: u64) {
    if !registry_on() || id == 0 {
        return;
    }
    reg().write().unwrap().ids.remove(&id);
}

impl Registry {
    /// The one buffer containing `va` as (handle, start, end, cpu), None if none or several.
    fn buffer_at(&self, va: u64) -> Option<(u64, u64, u64, u64)> {
        let mut found = self.vas.range(..=va).next_back().filter(|(_, (e, _, _))| *e > va).map(|(s, (e, h, c))| (*h, *s, *e, *c));
        for &(s, e, h, c) in &self.aliased {
            if s <= va && va < e {
                if found.is_some() {
                    return None;
                }
                found = Some((h, s, e, c));
            }
        }
        found
    }
}

/// Resolves a pipeline stage group's UAV slots against the root arguments `data` (top-level argument
/// buffer of the bound root signature with hash `sig_hash`): the resources it may access, ANY in
/// `out` for anything unknown. Duplicates are skipped.
pub fn resolve(u: &UavUse, sig_hash: u64, data: &[u8], out: &mut Vec<u64>) {
    if !u.access {
        return;
    }
    let push = |out: &mut Vec<u64>, k: u64| {
        if !out.contains(&k) {
            out.push(k);
        }
    };
    if u.any || u.sig_hash != sig_hash {
        push(out, ANY);
        return;
    }
    let rd64 = |o: u32| data.get(o as usize..o as usize + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
    let r = reg().read().unwrap();
    for s in &u.slots {
        let key = match *s {
            UavSlot::Root(off) => match rd64(off) {
                Some(0) => continue,
                Some(va) => r.buffer_at(va).map_or(ANY, |b| b.0),
                None => ANY,
            },
            UavSlot::Table(off, index) => (|| {
                let table = rd64(off)?;
                let va = table.checked_add(index as u64 * 24)?;
                let (_, start, end, cpu) = r.buffer_at(va)?;
                if cpu == 0 || va + 24 > end {
                    return None;
                }
                // MSC's IRDescriptorTableEntry: GPU address, texture view ID, metadata.
                let p = (cpu + (va - start)) as *const u64;
                let (gpu_va, id) = unsafe { (std::ptr::read_unaligned(p), std::ptr::read_unaligned(p.add(1))) };
                if id != 0 {
                    return r.ids.get(&id).copied();
                }
                if gpu_va == 0 {
                    // A null descriptor: nothing.
                    return Some(u64::MAX);
                }
                r.buffer_at(gpu_va).map(|b| b.0)
            })()
            .unwrap_or(ANY),
        };
        if key == u64::MAX {
            continue;
        }
        push(out, key);
        if key == ANY {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_lookup() {
        let mut r = Registry::default();
        r.vas.insert(0x1000, (0x2000, 1, 0));
        r.vas.insert(0x3000, (0x4000, 2, 0));
        assert_eq!(r.buffer_at(0x1800).map(|b| b.0), Some(1));
        assert_eq!(r.buffer_at(0x2000), None);
        assert_eq!(r.buffer_at(0x3fff).map(|b| b.0), Some(2));
        // An aliasing buffer makes the overlap ambiguous.
        r.aliased.push((0x1800, 0x3800, 3, 0));
        assert_eq!(r.buffer_at(0x1900), None);
        assert_eq!(r.buffer_at(0x2800).map(|b| b.0), Some(3));
        assert_eq!(r.buffer_at(0x1000).map(|b| b.0), Some(1));
    }
}
