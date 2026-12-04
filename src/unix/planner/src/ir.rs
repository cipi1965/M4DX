// SPDX-License-Identifier: LGPL-3.0-or-later
//! The frame IR the planner works on, and a parser for its text form.
//!
//! In the layer, the PE side will record this from real command lists (see `include/m4dx/unixcalls.h`). For now it is
//! produced from PIX captures by `tools/planner/export_ir.py`. Text form, one item per line, in GPU order:
//!
//! ```text
//! R <res> <w> <h> <depth> <mips> <bytes_per_texel> <dim> <fmt>   resource (buffers: w = bytes, h = depth = 1)
//! S <kind> <queue> [...]                                           queue op: signal / wait / present
//! E <ecl> <queue> <nlists>                                         ExecuteCommandLists boundary
//! N <id> <kind> <queue> <ecl> <list> <ndraws>                      node: render / dispatch / copy / copybuf / clear_* / discard
//! A <id> <r|w> <res> <via> <stage> <mip_lo> <mip_hi>               access of node <id> (mips -1 -1 = whole resource)
//! B <id> <type> <res>                                              D3D12 barrier before node <id>: transition / uav / aliasing
//! F <id> <res>                                                     node <id>'s pixel shader reads <res> only at its own pixel
//! ```

use std::collections::HashMap;

/// Pipeline stage of an access, ordered from earliest to latest. A wait "before stage X" lets earlier stages overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Stage {
    Vertex,
    Fragment,
    Compute,
    Blit,
    None,
}

impl Stage {
    fn parse(s: &str) -> Stage {
        match s {
            "vs" | "ia" => Stage::Vertex,
            "ps" | "om" => Stage::Fragment,
            "cs" => Stage::Compute,
            "blit" => Stage::Blit,
            _ => Stage::None,
        }
    }
}

/// How a node touches a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Via {
    Srv,
    VertexBuffer,
    IndexBuffer,
    Rtv,
    RtvLoad,
    RtvBlend,
    Dsv,
    DsvLoad,
    DsvTest,
    Uav,
    UavRead,
    CopySrc,
    CopyDst,
    Discard,
    ClearRt,
    ClearDs,
    ClearUav,
    Other,
}

impl Via {
    fn parse(s: &str) -> Via {
        match s {
            "srv" => Via::Srv,
            "vb" => Via::VertexBuffer,
            "ib" => Via::IndexBuffer,
            "rtv" => Via::Rtv,
            "rtv_load" => Via::RtvLoad,
            "rtv_blend" => Via::RtvBlend,
            "dsv" => Via::Dsv,
            "dsv_load" => Via::DsvLoad,
            "dsv_test" => Via::DsvTest,
            "uav" => Via::Uav,
            "uav_read" => Via::UavRead,
            "copy_src" => Via::CopySrc,
            "copy_dst" => Via::CopyDst,
            "discard" => Via::Discard,
            "clear_rt" => Via::ClearRt,
            "clear_ds" => Via::ClearDs,
            "clear_uav" => Via::ClearUav,
            _ => Via::Other,
        }
    }
    /// Written as a render-pass attachment.
    pub fn is_attachment_write(self) -> bool {
        matches!(self, Via::Rtv | Via::Dsv)
    }
    /// Read through tile memory by the render pass that has it attached (load, blend, depth test).
    pub fn is_tile_read(self) -> bool {
        matches!(
            self,
            Via::RtvLoad | Via::DsvLoad | Via::RtvBlend | Via::DsvTest
        )
    }
    /// Overwrites the whole subresource without reading it.
    pub fn is_full_overwrite(self) -> bool {
        matches!(
            self,
            Via::ClearRt | Via::ClearDs | Via::Discard | Via::CopyDst | Via::ClearUav
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Render,
    Dispatch,
    Copy,
    CopyBuffer,
    ClearRt,
    ClearDs,
    ClearUav,
    Discard,
}

#[derive(Clone, Debug, Default)]
pub struct Resource {
    pub width: u64,
    pub height: u64,
    pub depth: u32,
    pub mips: u32,
    pub bytes_per_texel: f64,
    pub dim: String,
    pub format: String,
}

#[derive(Clone, Debug)]
pub struct Access {
    pub write: bool,
    pub res: u32,
    pub via: Via,
    pub stage: Stage,
    /// Inclusive mip range; `None` = every mip.
    pub mips: Option<(u32, u32)>,
}

impl Access {
    pub fn first_mip(&self) -> u32 {
        self.mips.map_or(0, |m| m.0)
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: u32,
    pub kind: NodeKind,
    pub queue: u32,
    pub ecl: u32,
    pub list: String,
    pub draws: u32,
    pub accesses: Vec<Access>,
    /// Resources with a D3D12 aliasing barrier right before this node.
    pub aliasing: Vec<u32>,
    /// Resources this node's pixel shader reads only at its own pixel (from shader analysis): candidates for
    /// tile fusion with the pass that rendered them.
    pub own_pixel: Vec<u32>,
    /// Planning window: queue ops (signal / wait / present) separate windows; nothing is merged or moved across them.
    pub window: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub scene: String,
    pub resources: HashMap<u32, Resource>,
    pub nodes: Vec<Node>,
    pub queue_ops: u32,
}

impl Frame {
    /// Mips covered by an access (capped at 16).
    pub fn mips_of(&self, a: &Access) -> std::ops::RangeInclusive<u32> {
        let n = self
            .resources
            .get(&a.res)
            .map_or(1, |r| r.mips.clamp(1, 16));
        match a.mips {
            None => 0..=n - 1,
            Some((lo, hi)) => lo..=hi.min(15),
        }
    }
}

fn field<'a, T: std::str::FromStr>(
    it: &mut impl Iterator<Item = &'a str>,
    line: usize,
    what: &str,
) -> Result<T, String> {
    it.next()
        .ok_or_else(|| format!("line {line}: missing {what}"))?
        .parse()
        .map_err(|_| format!("line {line}: bad {what}"))
}

/// Parses the text IR.
pub fn parse(text: &str) -> Result<Frame, String> {
    let mut f = Frame::default();
    let mut window = 0;
    let mut index: HashMap<u32, usize> = HashMap::new();
    for (ln, line) in text.lines().enumerate() {
        let ln = ln + 1;
        let mut it = line.split_whitespace();
        let Some(tag) = it.next() else { continue };
        match tag {
            "#" => {
                let words: Vec<&str> = it.collect();
                if let Some(p) = words.iter().position(|w| *w == "scene")
                    && let Some(s) = words.get(p + 1)
                {
                    f.scene = s.trim_end_matches(',').to_string();
                }
            }
            "R" => {
                let id: u32 = field(&mut it, ln, "resource id")?;
                let r = Resource {
                    width: field(&mut it, ln, "width")?,
                    height: field(&mut it, ln, "height")?,
                    depth: field(&mut it, ln, "depth")?,
                    mips: field(&mut it, ln, "mips")?,
                    bytes_per_texel: field(&mut it, ln, "bytes per texel")?,
                    dim: it.next().unwrap_or("").to_string(),
                    format: it.next().unwrap_or("").to_string(),
                };
                f.resources.insert(id, r);
            }
            "S" => {
                window += 1;
                f.queue_ops += 1;
            }
            "E" => {}
            "N" => {
                let id: u32 = field(&mut it, ln, "node id")?;
                let kind = match it.next() {
                    Some("render") => NodeKind::Render,
                    Some("dispatch") => NodeKind::Dispatch,
                    Some("copy") => NodeKind::Copy,
                    Some("copybuf") => NodeKind::CopyBuffer,
                    Some("clear_rt") => NodeKind::ClearRt,
                    Some("clear_ds") => NodeKind::ClearDs,
                    Some("clear_uav") => NodeKind::ClearUav,
                    Some("discard") => NodeKind::Discard,
                    k => return Err(format!("line {ln}: unknown node kind {k:?}")),
                };
                let node = Node {
                    id,
                    kind,
                    queue: field(&mut it, ln, "queue")?,
                    ecl: field(&mut it, ln, "ecl")?,
                    list: it.next().unwrap_or("").to_string(),
                    draws: field(&mut it, ln, "draws")?,
                    accesses: Vec::new(),
                    aliasing: Vec::new(),
                    own_pixel: Vec::new(),
                    window,
                };
                index.insert(id, f.nodes.len());
                f.nodes.push(node);
            }
            "A" => {
                let id: u32 = field(&mut it, ln, "node id")?;
                let write = it.next() == Some("w");
                let res = field(&mut it, ln, "resource")?;
                let via = Via::parse(it.next().unwrap_or(""));
                let stage = Stage::parse(it.next().unwrap_or(""));
                let lo: i64 = field(&mut it, ln, "mip_lo")?;
                let hi: i64 = field(&mut it, ln, "mip_hi")?;
                let mips = if lo < 0 {
                    None
                } else {
                    Some((lo as u32, hi.max(lo) as u32))
                };
                let n = *index
                    .get(&id)
                    .ok_or_else(|| format!("line {ln}: access for unknown node {id}"))?;
                f.nodes[n].accesses.push(Access {
                    write,
                    res,
                    via,
                    stage,
                    mips,
                });
            }
            "B" => {
                let id: u32 = field(&mut it, ln, "node id")?;
                let ty = it.next().unwrap_or("");
                let res: u32 = field(&mut it, ln, "resource")?;
                let n = *index
                    .get(&id)
                    .ok_or_else(|| format!("line {ln}: barrier for unknown node {id}"))?;
                if ty == "aliasing" {
                    f.nodes[n].aliasing.push(res);
                }
            }
            "F" => {
                let id: u32 = field(&mut it, ln, "node id")?;
                let res: u32 = field(&mut it, ln, "resource")?;
                let n = *index
                    .get(&id)
                    .ok_or_else(|| format!("line {ln}: own-pixel read for unknown node {id}"))?;
                f.nodes[n].own_pixel.push(res);
            }
            t => return Err(format!("line {ln}: unknown tag {t}")),
        }
    }
    Ok(f)
}
