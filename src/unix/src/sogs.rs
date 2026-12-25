// SPDX-License-Identifier: LGPL-3.0-or-later
//! Stream output after an application geometry shader.
//!
//! The generated pass-through GS of so.rs only covers pipelines whose last pre-raster stage is a
//! VS or DS. When the application brings its own GS, M4DX instruments that GS instead: its DXIL
//! (DXBC goes through dxilconv first) is disassembled with dxcompiler, every stream-0 emit gets
//! a store of the vertex's declared SO components into a staging buffer, and the text is
//! assembled back into a container (dxc.rs). The GS keeps running through MSC's GS emulation as
//! before; it also still rasterizes stream 0.
//!
//! The staging buffer is a root UAV (so::SPACE, register STAGING_REG):
//!   word 0  vertex-record counter, word 1 invocation counter, word 2 capacity (records), word 3 0
//!   then records of `record_bytes`: [SV_PrimitiveID, SV_GSInstanceID, invocation, seq | cut << 31,
//!   data words...], where `seq` numbers the emits of one GS invocation and `cut` marks a strip
//!   cut (CutStream) before the vertex. Records past the capacity all go to one spare record.
//! After the draw a one-thread kernel (so.rs `so_gather`) sorts the records into D3D12's order
//! (primitive, GS instance, emit order; invocations sharing a primitive ID, as after tessellation,
//! stay together in any order), assembles strips into lists, and writes whole primitives to the
//! SO buffers, advancing BufferFilledSize and the SO statistics.
use crate::wire;

/// Register (in so::SPACE) of the staging UAV.
pub const STAGING_REG: u32 = 10;
/// Bytes before the first record.
pub const HEADER_BYTES: u32 = 16;

/// Where a data word of a record goes: SO slot, byte offset within the slot's vertex, first data
/// word, component count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryLayout {
    pub slot: u32,
    pub offset: u32,
    pub data: u32,
    pub count: u32,
}

#[derive(Clone, Debug)]
pub struct Instrumented {
    pub dxil: Vec<u8>,
    pub entries: Vec<EntryLayout>,
    pub data_words: u32,
    /// Bytes per record (16-byte multiple).
    pub record_bytes: u32,
    /// Vertices per output primitive (1 point, 2 line strip, 3 triangle strip).
    pub verts: u32,
    /// Records one input primitive can append: maxvertexcount x GS instances.
    pub max_records: u32,
}

/// Numbered metadata nodes and named metadata of an LLVM assembly module.
struct Meta {
    nodes: std::collections::BTreeMap<u32, String>,
}

impl Meta {
    fn parse(text: &str) -> Meta {
        let mut nodes = std::collections::BTreeMap::new();
        for line in text.lines() {
            let Some(rest) = line.strip_prefix('!') else { continue };
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                continue;
            }
            if let Some(body) = rest[digits.len()..].strip_prefix(" = ") {
                nodes.insert(digits.parse().unwrap(), body.to_string());
            }
        }
        Meta { nodes }
    }
    fn next_id(&self) -> u32 {
        self.nodes.keys().next_back().map_or(0, |k| k + 1)
    }
    /// The operands of tuple node `id` (`!{a, b, ...}` or `distinct !{...}`).
    fn tuple(&self, id: u32) -> Option<Vec<String>> {
        tuple_items(self.nodes.get(&id)?)
    }
}

/// Top-level operands of a `!{...}` tuple.
fn tuple_items(s: &str) -> Option<Vec<String>> {
    let s = s.trim().trim_start_matches("distinct ").trim();
    let inner = s.strip_prefix("!{")?.strip_suffix('}')?;
    let mut items = Vec::new();
    let (mut depth, mut cur, mut in_str) = (0i32, String::new(), false);
    for c in inner.chars() {
        match c {
            '"' => in_str = !in_str,
            '{' | '[' | '(' | '<' if !in_str => depth += 1,
            '}' | ']' | ')' | '>' if !in_str => depth -= 1,
            ',' if depth == 0 && !in_str => {
                items.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        items.push(cur.trim().to_string());
    }
    Some(items)
}

/// `!12` -> 12.
fn node_ref(s: &str) -> Option<u32> {
    s.trim().strip_prefix('!')?.parse().ok()
}

/// `i32 5` / `i8 -1` / `i64 256` -> the integer.
fn int_operand(s: &str) -> Option<i64> {
    s.trim().split_whitespace().nth(1)?.parse().ok()
}

/// The single operand of named metadata `!name = !{!N}`.
fn named(text: &str, name: &str) -> Option<u32> {
    let prefix = format!("!{name} = ");
    let line = text.lines().find(|l| l.starts_with(&prefix))?;
    node_ref(tuple_items(&line[prefix.len()..])?.first()?)
}

struct OutElement {
    id: u32,
    name: String,
    /// DXIL component type: 4 I32, 5 U32, 9 F32 (others are not supported).
    comp_type: u32,
    sem_indices: Vec<u32>,
    stream: u32,
}

fn output_elements(m: &Meta, list: u32) -> Result<Vec<OutElement>, String> {
    let mut v = Vec::new();
    for e in m.tuple(list).ok_or("output signature list")? {
        let t = m.tuple(node_ref(&e).ok_or("signature element")?).ok_or("signature element node")?;
        if t.len() < 11 {
            return Err("short signature element".into());
        }
        let name = t[1].trim().trim_start_matches("!\"").trim_end_matches('"').to_string();
        let sem_indices = match node_ref(&t[4]) {
            Some(n) => m.tuple(n).unwrap_or_default().iter().filter_map(|x| int_operand(x)).map(|x| x as u32).collect(),
            None => vec![0],
        };
        let mut stream = 0;
        if let Some(props) = node_ref(&t[10]).and_then(|n| m.tuple(n)) {
            for pair in props.chunks(2) {
                if pair.len() == 2 && int_operand(&pair[0]) == Some(0) {
                    stream = int_operand(&pair[1]).unwrap_or(0) as u32;
                }
            }
        }
        v.push(OutElement {
            id: int_operand(&t[0]).ok_or("element id")? as u32,
            name,
            comp_type: int_operand(&t[2]).ok_or("component type")? as u32,
            sem_indices,
            stream,
        });
    }
    Ok(v)
}

/// Instruments the application GS `container` (DXBC or DXIL) for the stream-0 SO declaration.
pub fn instrument(container: &[u8], entries: &[wire::m4dx_so_entry], strides: &[u32; 4]) -> Result<Instrumented, String> {
    let dxil = if crate::dxilconv::is_dxbc_bytecode(container) { crate::dxilconv::convert(container)? } else { container.to_vec() };
    let text = crate::dxc::disassemble(&dxil)?;
    instrument_text(&text, entries, strides).and_then(|(t, mut r)| {
        if std::env::var_os("M4DX_SO_GS_DUMP").is_some() {
            eprintln!("m4dx: instrumented SO GS:\n{t}");
        }
        r.dxil = crate::dxc::assemble(&t)?;
        Ok(r)
    })
}

/// The text rewrite of `instrument` (the result's `dxil` is left empty).
pub fn instrument_text(text: &str, entries: &[wire::m4dx_so_entry], strides: &[u32; 4]) -> Result<(String, Instrumented), String> {
    let m = Meta::parse(text);
    let sm = m.tuple(named(text, "dx.shaderModel").ok_or("no shader model")?).ok_or("shader model node")?;
    if !sm.first().is_some_and(|s| s.contains("\"gs\"")) {
        return Err("not a geometry shader".into());
    }
    let minor = sm.get(2).and_then(|s| int_operand(s)).unwrap_or(0);
    if minor >= 6 {
        return Err(format!("SM 6.{minor} geometry shader (createHandleFromBinding not handled)"));
    }
    let ep_id = named(text, "dx.entryPoints").ok_or("no entry point")?;
    let ep = m.tuple(ep_id).ok_or("entry point node")?;
    if ep.len() < 5 {
        return Err("short entry point".into());
    }
    let func = ep[0].split('@').nth(1).ok_or("entry function")?.trim().to_string();
    let sigs = m.tuple(node_ref(&ep[2]).ok_or("no signatures")?).ok_or("signatures node")?;
    let outs = output_elements(&m, node_ref(&sigs[1]).ok_or("no output signature")?)?;
    // Extended properties: shader flags (tag 0) and GS state (tag 1).
    let props = node_ref(&ep[4]).and_then(|n| m.tuple(n)).unwrap_or_default();
    let mut gs_state = None;
    for pair in props.chunks(2) {
        if pair.len() == 2 && int_operand(&pair[0]) == Some(1) {
            gs_state = node_ref(&pair[1]).and_then(|n| m.tuple(n));
        }
    }
    let gs_state = gs_state.ok_or("no GS state")?;
    // {input primitive, max vertex count, stream mask, output topology, instance count}
    let verts = match gs_state.get(3).and_then(|s| int_operand(s)) {
        Some(1) => 1,
        Some(3) => 2,
        Some(5) => 3,
        t => return Err(format!("GS output topology {t:?}")),
    };
    let max_vertices = gs_state.get(1).and_then(|s| int_operand(s)).ok_or("GS maxvertexcount")? as u32;
    let instances = gs_state.get(4).and_then(|s| int_operand(s)).unwrap_or(1);

    // Data words: (element id, row, column) -> word index, in declaration order.
    let mut words: Vec<(u32, u32, u32, bool)> = Vec::new(); // (id, row, col, is_float)
    let mut layout = Vec::new();
    let mut offsets = [0u32; 4];
    for e in entries.iter().filter(|e| e.stream == 0) {
        let slot = e.output_slot as usize;
        if slot >= 4 {
            return Err(format!("SO output slot {slot}"));
        }
        let name = crate::pipeline::cstr_pub(&e.semantic);
        if !name.is_empty() {
            let el = outs
                .iter()
                .find(|o| o.stream == 0 && o.name.eq_ignore_ascii_case(name) && o.sem_indices.contains(&e.semantic_index))
                .ok_or_else(|| format!("SO entry {name}{} not in the GS's stream-0 outputs", e.semantic_index))?;
            let is_float = match el.comp_type {
                4 | 5 => false,
                9 => true,
                t => return Err(format!("SO entry {name}: component type {t}")),
            };
            let row = el.sem_indices.iter().position(|&i| i == e.semantic_index).unwrap() as u32;
            layout.push(EntryLayout { slot: slot as u32, offset: offsets[slot], data: words.len() as u32, count: e.component_count });
            for c in 0..e.component_count {
                words.push((el.id, row, e.start_component + c, is_float));
            }
        }
        offsets[slot] += 4 * e.component_count;
    }
    for (k, &s) in strides.iter().enumerate() {
        if offsets[k] > s && s != 0 {
            return Err(format!("SO slot {k}: declaration wider than the stride"));
        }
    }
    let data_words = words.len() as u32;
    let record_bytes = 16 * (1 + data_words.div_ceil(4));

    let edit = add_uav(text, &m, ep_id, &ep, STAGING_REG)?;
    let rid = edit.rid;

    // Function body.
    let h = "%dx.types.Handle %m4dx.h";
    let mut out = String::with_capacity(text.len() * 2);
    let mut in_func = false;
    let mut prologue_done = false;
    let mut n = 0u32;
    let prologue = {
        let mut s = String::new();
        s.push_str(&format!("  %m4dx.h = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 {rid}, i32 {STAGING_REG}, i1 false)\n"));
        s.push_str("  %m4dx.pid = call i32 @dx.op.primitiveID.i32(i32 108)\n");
        if instances > 1 {
            s.push_str("  %m4dx.gsi = call i32 @dx.op.gsInstanceID.i32(i32 100)\n");
        }
        s.push_str(&format!("  %m4dx.inv = call i32 @dx.op.atomicBinOp.i32(i32 78, {h}, i32 0, i32 4, i32 undef, i32 undef, i32 1)\n"));
        s.push_str(&format!("  %m4dx.capr = call %dx.types.ResRet.i32 @dx.op.bufferLoad.i32(i32 68, {h}, i32 8, i32 undef)\n"));
        s.push_str("  %m4dx.cap = extractvalue %dx.types.ResRet.i32 %m4dx.capr, 0\n");
        for v in ["seq", "cut"] {
            s.push_str(&format!("  %m4dx.{v} = alloca i32, align 4\n  store i32 0, i32* %m4dx.{v}, align 4\n"));
        }
        for k in 0..data_words {
            s.push_str(&format!("  %m4dx.d{k} = alloca i32, align 4\n  store i32 0, i32* %m4dx.d{k}, align 4\n"));
        }
        s
    };
    let gsi = if instances > 1 { "%m4dx.gsi" } else { "0" };
    let emit = |n: u32| -> String {
        let mut s = String::new();
        s.push_str(&format!("  %m4dx.i{n} = call i32 @dx.op.atomicBinOp.i32(i32 78, {h}, i32 0, i32 0, i32 undef, i32 undef, i32 1)\n"));
        s.push_str(&format!("  %m4dx.ok{n} = icmp ult i32 %m4dx.i{n}, %m4dx.cap\n"));
        s.push_str(&format!("  %m4dx.j{n} = select i1 %m4dx.ok{n}, i32 %m4dx.i{n}, i32 %m4dx.cap\n"));
        s.push_str(&format!("  %m4dx.a{n} = mul i32 %m4dx.j{n}, {record_bytes}\n"));
        s.push_str(&format!("  %m4dx.b{n} = add i32 %m4dx.a{n}, {HEADER_BYTES}\n"));
        s.push_str(&format!("  %m4dx.s{n} = load i32, i32* %m4dx.seq, align 4\n"));
        s.push_str(&format!("  %m4dx.c{n} = load i32, i32* %m4dx.cut, align 4\n"));
        s.push_str(&format!("  %m4dx.cc{n} = shl i32 %m4dx.c{n}, 31\n"));
        s.push_str(&format!("  %m4dx.w{n} = or i32 %m4dx.s{n}, %m4dx.cc{n}\n"));
        s.push_str(&format!(
            "  call void @dx.op.bufferStore.i32(i32 69, {h}, i32 %m4dx.b{n}, i32 undef, i32 %m4dx.pid, i32 {gsi}, i32 %m4dx.inv, i32 %m4dx.w{n}, i8 15)\n"
        ));
        for g in 0..data_words.div_ceil(4) {
            let mut vals = Vec::new();
            for c in 0..4 {
                let k = g * 4 + c;
                if k < data_words {
                    s.push_str(&format!("  %m4dx.v{n}.{k} = load i32, i32* %m4dx.d{k}, align 4\n"));
                    vals.push(format!("i32 %m4dx.v{n}.{k}"));
                } else {
                    vals.push("i32 undef".into());
                }
            }
            let mask = (1u32 << (data_words - g * 4).min(4)) - 1;
            s.push_str(&format!("  %m4dx.o{n}.{g} = add i32 %m4dx.b{n}, {}\n", 16 + 16 * g));
            s.push_str(&format!("  call void @dx.op.bufferStore.i32(i32 69, {h}, i32 %m4dx.o{n}.{g}, i32 undef, {}, i8 {mask})\n", vals.join(", ")));
        }
        s.push_str(&format!("  %m4dx.sn{n} = add i32 %m4dx.s{n}, 1\n"));
        s.push_str(&format!("  store i32 %m4dx.sn{n}, i32* %m4dx.seq, align 4\n"));
        s.push_str("  store i32 0, i32* %m4dx.cut, align 4\n");
        s
    };
    let stream0 = |line: &str, op: &str| line.contains(&format!("@dx.op.{op}(i32 ")) && line.contains("i8 0)");
    let mut uses_emit = false;
    for line in text.lines() {
        if !in_func {
            if line.starts_with("define ") && line.contains(&format!("@{func}(")) {
                in_func = true;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if !prologue_done {
            // After the entry block's label, if it has one.
            let t = line.trim();
            if t.ends_with(':') && !t.starts_with(';') {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            out.push_str(&prologue);
            prologue_done = true;
        }
        if line.starts_with('}') {
            in_func = false;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let code = line.split(';').next().unwrap_or("");
        if stream0(code, "emitStream") || stream0(code, "emitThenCutStream") {
            out.push_str(&emit(n));
            n += 1;
            uses_emit = true;
        }
        out.push_str(line);
        out.push('\n');
        if stream0(code, "cutStream") || stream0(code, "emitThenCutStream") {
            out.push_str("  store i32 1, i32* %m4dx.cut, align 4\n");
        }
        if let Some(args) = code.split("@dx.op.storeOutput.").nth(1) {
            // storeOutput.TYPE(i32 5, i32 id, i32 row, i8 col, TYPE value)
            let inner = args.split_once('(').map(|x| x.1).and_then(|a| a.rsplit_once(')')).map(|x| x.0).ok_or("storeOutput args")?;
            let a: Vec<&str> = inner.split(", ").collect();
            if a.len() != 5 {
                return Err(format!("storeOutput: {line}"));
            }
            let id = int_operand(a[1]).ok_or("storeOutput id")? as u32;
            if words.iter().any(|w| w.0 == id) {
                let (Some(row), Some(col)) = (int_operand(a[2]), int_operand(a[3])) else {
                    return Err("dynamically indexed GS output in the SO declaration".into());
                };
                for (k, w) in words.iter().enumerate() {
                    if (w.0, w.1, w.2) == (id, row as u32, col as u32) {
                        let (ty, val) = a[4].split_once(' ').ok_or("storeOutput value")?;
                        let v = match ty {
                            "i32" => val.to_string(),
                            "float" => {
                                out.push_str(&format!("  %m4dx.x{n}.{k} = bitcast float {val} to i32\n"));
                                format!("%m4dx.x{n}.{k}")
                            }
                            t => return Err(format!("storeOutput of {t}")),
                        };
                        out.push_str(&format!("  store i32 {v}, i32* %m4dx.d{k}, align 4\n"));
                        n += 1;
                    }
                }
            }
        }
    }
    if !uses_emit {
        return Err("no stream-0 emit in the GS".into());
    }

    let optional: &[&str] = if instances > 1 { &["gsInstanceID"] } else { &[] };
    let result = finish(text, &out, &edit, optional);
    Ok((result, Instrumented { dxil: Vec::new(), entries: layout, data_words, record_bytes, verts, max_records: max_vertices.saturating_mul(instances.max(1) as u32) }))
}

/// Metadata edits adding a raw-buffer UAV (so::SPACE, `reg`) to a module.
struct UavEdit {
    rid: u32,
    res_node: u32,
    add_named_res: bool,
    new_nodes: Vec<(u32, String)>,
    replaced: Vec<(u32, String)>,
}

const UAV_TY: &str = "%m4dx.so.staging";

fn add_uav(text: &str, m: &Meta, ep_id: u32, ep: &[String], reg: u32) -> Result<UavEdit, String> {
    let mut next = m.next_id();
    let mut new_nodes: Vec<(u32, String)> = Vec::new();
    let mut replaced: Vec<(u32, String)> = Vec::new();
    let space = crate::so::SPACE;
    let res_id = named(text, "dx.resources");
    let res = match res_id {
        Some(r) => m.tuple(r).ok_or("resources node")?,
        None => vec!["null".into(); 4],
    };
    let uavs = node_ref(&res[1]).and_then(|n| m.tuple(n)).unwrap_or_default();
    let rid = uavs.len() as u32;
    let uav = next;
    next += 1;
    new_nodes.push((uav, format!("!{{i32 {rid}, {UAV_TY}* undef, !\"\", i32 {space}, i32 {reg}, i32 1, i32 11, i1 false, i1 false, i1 false, null}}")));
    let mut list = uavs.clone();
    list.push(format!("!{uav}"));
    let list_text = format!("!{{{}}}", list.join(", "));
    let mut res = res.clone();
    match node_ref(&res[1]) {
        Some(l) => replaced.push((l, list_text)),
        None => {
            new_nodes.push((next, list_text));
            res[1] = format!("!{next}");
            next += 1;
        }
    }
    let res_text = format!("!{{{}}}", res.join(", "));
    let (res_node, add_named_res) = match res_id {
        Some(r) => {
            replaced.push((r, res_text));
            (r, false)
        }
        None => {
            let r = next;
            next += 1;
            new_nodes.push((r, res_text));
            (r, true)
        }
    };
    // The entry point refers to the resources, and its flags allow UAVs (raw buffers, every stage).
    let mut ep2 = ep.to_vec();
    ep2[3] = format!("!{res_node}");
    let props_id = node_ref(&ep[4]);
    let mut props2 = props_id.and_then(|n| m.tuple(n)).unwrap_or_default();
    let mut has_flags = false;
    for i in (0..props2.len()).step_by(2) {
        if int_operand(&props2[i]) == Some(0) && i + 1 < props2.len() {
            let f = int_operand(&props2[i + 1]).unwrap_or(0) | 0x10010;
            props2[i + 1] = format!("i64 {f}");
            has_flags = true;
        }
    }
    if !has_flags {
        props2.splice(0..0, ["i32 0".to_string(), format!("i64 {}", 0x10010)]);
    }
    let props_text = format!("!{{{}}}", props2.join(", "));
    match props_id {
        Some(p) => replaced.push((p, props_text)),
        None => {
            new_nodes.push((next, props_text));
            ep2[4] = format!("!{next}");
        }
    }
    replaced.push((ep_id, format!("!{{{}}}", ep2.join(", "))));
    Ok(UavEdit { rid, res_node, add_named_res, new_nodes, replaced })
}

/// The rewritten module: `out` (the original text with the function rewritten) plus the types,
/// declarations and metadata the instrumentation uses. `optional` names dx.op functions that are
/// declared only when listed (gsInstanceID).
fn finish(text: &str, out: &str, edit: &UavEdit, optional: &[&str]) -> String {
    let mut decls = Vec::new();
    let has = |s: &str| text.contains(s);
    let mut types = String::new();
    if !has("%dx.types.Handle = type") {
        types.push_str("%dx.types.Handle = type { i8* }\n");
    }
    if !has("%dx.types.ResRet.i32 = type") {
        types.push_str("%dx.types.ResRet.i32 = type { i32, i32, i32, i32, i32 }\n");
    }
    types.push_str(&format!("{UAV_TY} = type {{ i32 }}\n"));
    for (name, decl) in [
        ("@dx.op.createHandle(", "declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1) #9001"),
        ("@dx.op.primitiveID.i32(", "declare i32 @dx.op.primitiveID.i32(i32) #9000"),
        ("@dx.op.gsInstanceID.i32(", "declare i32 @dx.op.gsInstanceID.i32(i32) #9000"),
        ("@dx.op.atomicBinOp.i32(", "declare i32 @dx.op.atomicBinOp.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32) #9002"),
        ("@dx.op.bufferLoad.i32(", "declare %dx.types.ResRet.i32 @dx.op.bufferLoad.i32(i32, %dx.types.Handle, i32, i32) #9001"),
        ("@dx.op.bufferStore.i32(", "declare void @dx.op.bufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8) #9002"),
    ] {
        // Only what the rewritten function calls and the module doesn't declare yet.
        if !out.contains(name) || text.lines().any(|l| l.starts_with("declare") && l.contains(name)) {
            continue;
        }
        if name.contains("gsInstanceID") && !optional.contains(&"gsInstanceID") {
            continue;
        }
        decls.push(decl);
    }
    let mut result = String::with_capacity(out.len() + 4096);
    let mut types_done = false;
    for line in out.lines() {
        if !types_done && line.starts_with("define ") {
            result.push_str(&types);
            result.push('\n');
            types_done = true;
        }
        let num = line.strip_prefix('!').and_then(|r| {
            let d: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !d.is_empty() && r[d.len()..].starts_with(" = ") { d.parse::<u32>().ok() } else { None }
        });
        if let Some(r) = num.and_then(|id| edit.replaced.iter().rev().find(|(i, _)| *i == id)) {
            result.push_str(&format!("!{} = {}\n", r.0, r.1));
            continue;
        }
        result.push_str(line);
        result.push('\n');
    }
    result.push('\n');
    for d in decls {
        result.push_str(d);
        result.push('\n');
    }
    result.push_str("attributes #9000 = { nounwind readnone }\nattributes #9001 = { nounwind readonly }\nattributes #9002 = { nounwind }\n");
    if edit.add_named_res {
        result.push_str(&format!("!dx.resources = !{{!{}}}\n", edit.res_node));
    }
    for (id, body) in &edit.new_nodes {
        result.push_str(&format!("!{id} = {body}\n"));
    }
    result
}

/// SV_InstanceID of the vertex shader `container` (DXBC or DXIL) plus the info buffer's word 9
/// (so.rs INFO_INSTANCE_WORD), for SO draws split per instance: MSC's emulated VS numbers instances
/// from 0 regardless of the draw's start instance. None when the VS doesn't read SV_InstanceID.
pub fn offset_instance_id(container: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let dxil = if crate::dxilconv::is_dxbc_bytecode(container) { crate::dxilconv::convert(container)? } else { container.to_vec() };
    let text = crate::dxc::disassemble(&dxil)?;
    match offset_instance_id_text(&text)? {
        Some(t) => crate::dxc::assemble(&t).map(Some),
        None => Ok(None),
    }
}

pub fn offset_instance_id_text(text: &str) -> Result<Option<String>, String> {
    let m = Meta::parse(text);
    let sm = m.tuple(named(text, "dx.shaderModel").ok_or("no shader model")?).ok_or("shader model node")?;
    if !sm.first().is_some_and(|s| s.contains("\"vs\"")) {
        return Err("not a vertex shader".into());
    }
    let minor = sm.get(2).and_then(|s| int_operand(s)).unwrap_or(0);
    if minor >= 6 {
        return Err(format!("SM 6.{minor} vertex shader (createHandleFromBinding not handled)"));
    }
    let ep_id = named(text, "dx.entryPoints").ok_or("no entry point")?;
    let ep = m.tuple(ep_id).ok_or("entry point node")?;
    if ep.len() < 5 {
        return Err("short entry point".into());
    }
    let func = ep[0].split('@').nth(1).ok_or("entry function")?.trim().to_string();
    let sigs = m.tuple(node_ref(&ep[2]).ok_or("no signatures")?).ok_or("signatures node")?;
    // Input element with semantic kind 2 (InstanceID).
    let mut iid = None;
    for e in node_ref(&sigs[0]).and_then(|n| m.tuple(n)).unwrap_or_default() {
        let Some(t) = node_ref(&e).and_then(|n| m.tuple(n)) else { continue };
        if t.len() > 3 && int_operand(&t[3]) == Some(2) {
            iid = int_operand(&t[0]);
        }
    }
    let Some(iid) = iid else { return Ok(None) };
    let edit = add_uav(text, &m, ep_id, &ep, crate::so::INFO_REG)?;
    let rid = edit.rid;
    let h = "%dx.types.Handle %m4dx.h";
    let mut out = String::with_capacity(text.len() + 1024);
    let (mut in_func, mut prologue_done, mut n) = (false, false, 0u32);
    let needle = format!("@dx.op.loadInput.i32(i32 4, i32 {iid},");
    for line in text.lines() {
        if !in_func {
            if line.starts_with("define ") && line.contains(&format!("@{func}(")) {
                in_func = true;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if !prologue_done {
            let t = line.trim();
            if t.ends_with(':') && !t.starts_with(';') {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            out.push_str(&format!("  %m4dx.h = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 {rid}, i32 {}, i1 false)\n", crate::so::INFO_REG));
            out.push_str(&format!("  %m4dx.ioffr = call %dx.types.ResRet.i32 @dx.op.bufferLoad.i32(i32 68, {h}, i32 {}, i32 undef)\n", 4 * crate::so::INFO_INSTANCE_WORD));
            out.push_str("  %m4dx.ioff = extractvalue %dx.types.ResRet.i32 %m4dx.ioffr, 0\n");
            prologue_done = true;
        }
        if line.starts_with('}') {
            in_func = false;
        }
        let code = line.split(';').next().unwrap_or("");
        if code.contains(&needle) {
            // `%N = call ...loadInput(SV_InstanceID)` -> `%m4dx.iidK = call ...; %N = add %m4dx.iidK, ioff`
            let (lhs, rhs) = code.split_once('=').ok_or("loadInput without a result")?;
            let lhs = lhs.trim();
            out.push_str(&format!("  %m4dx.iid{n} ={rhs}\n"));
            out.push_str(&format!("  {lhs} = add i32 %m4dx.iid{n}, %m4dx.ioff\n"));
            n += 1;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(finish(text, &out, &edit, &[])))
}

/// Records the staging buffer holds for an SO draw whose bound views take at most `max_vertices`
/// vertices: strips and cut-off primitives can need more records than SO vertices.
/// `draw_max`: the most records the draw can append (None when unknown, after tessellation). It wins
/// when it is small, whatever the views hold: a small draw into a 64 MiB buffer mustn't take 168 MB of
/// staging memory, and records past the capacity are lost in any order, not from the end.
pub fn capacity(max_vertices: u64, draw_max: Option<u64>) -> u32 {
    let by_views = max_vertices.saturating_mul(2).saturating_add(1024).min(1 << 22);
    match draw_max {
        Some(d) if d <= 1 << 20 => d.max(1) as u32,
        Some(d) => d.min(by_views) as u32,
        None => by_views as u32,
    }
}

/// Bytes of a staging buffer of `cap` records (plus the spare record and the sort's index arrays).
pub fn staging_bytes(cap: u32, record_bytes: u32) -> u64 {
    HEADER_BYTES as u64 + (cap as u64 + 1) * record_bytes as u64 + 8 * cap as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const GS: &str = r#"target triple = "dxil-ms-dx"

define void @main() {
entry:
  %0 = call i32 @dx.op.loadInput.i32(i32 4, i32 0, i32 0, i8 0, i32 0)  ; LoadInput
  call void @dx.op.storeOutput.i32(i32 5, i32 0, i32 0, i8 0, i32 %0)  ; StoreOutput
  call void @dx.op.storeOutput.f32(i32 5, i32 1, i32 0, i8 1, float 1.000000e+00)  ; StoreOutput
  call void @dx.op.emitStream(i32 97, i8 0)  ; EmitStream(streamId)
  call void @dx.op.cutStream(i32 98, i8 0)  ; CutStream(streamId)
  ret void
}

declare i32 @dx.op.loadInput.i32(i32, i32, i32, i8, i32) #0
declare void @dx.op.storeOutput.i32(i32, i32, i32, i8, i32) #1
declare void @dx.op.storeOutput.f32(i32, i32, i32, i8, float) #1
declare void @dx.op.emitStream(i32, i8) #1
declare void @dx.op.cutStream(i32, i8) #1

attributes #0 = { nounwind readnone }
attributes #1 = { nounwind }

!dx.shaderModel = !{!1}
!dx.entryPoints = !{!2}

!1 = !{!"gs", i32 6, i32 0}
!2 = !{void ()* @main, !"main", !3, null, !11}
!3 = !{!4, !9, null}
!4 = !{!5}
!5 = !{i32 0, !"A", i8 5, i8 0, !6, i8 0, i32 1, i8 1, i32 0, i8 0, null}
!6 = !{i32 0}
!9 = !{!10, !13}
!10 = !{i32 0, !"PRIM", i8 5, i8 0, !6, i8 0, i32 1, i8 1, i32 0, i8 0, null}
!13 = !{i32 1, !"COLOR", i8 9, i8 0, !6, i8 0, i32 1, i8 4, i32 1, i8 0, null}
!11 = !{i32 0, i64 256, i32 1, !12}
!12 = !{i32 1, i32 4, i32 1, i32 5, i32 1}
"#;

    fn entry(name: &str, start: u32, count: u32, slot: u32) -> wire::m4dx_so_entry {
        let mut e: wire::m4dx_so_entry = unsafe { std::mem::zeroed() };
        for (i, b) in name.bytes().enumerate() {
            e.semantic[i] = b as _;
        }
        e.start_component = start;
        e.component_count = count;
        e.output_slot = slot;
        e
    }

    #[test]
    fn instruments_emits_and_outputs() {
        let entries = [entry("PRIM", 0, 1, 0), entry("", 0, 1, 0), entry("color", 1, 1, 0)];
        let (t, r) = instrument_text(GS, &entries, &[12, 0, 0, 0]).unwrap();
        assert_eq!(r.verts, 3, "triangle strip");
        assert_eq!(r.data_words, 2);
        assert_eq!(r.record_bytes, 32);
        assert_eq!(r.max_records, 4);
        assert_eq!(r.entries, vec![EntryLayout { slot: 0, offset: 0, data: 0, count: 1 }, EntryLayout { slot: 0, offset: 8, data: 1, count: 1 }]);
        assert!(t.contains("store i32 %0, i32* %m4dx.d0"));
        assert!(t.contains("bitcast float 1.000000e+00 to i32"));
        assert!(t.contains("store i32 1, i32* %m4dx.cut"));
        // The UAV is the module's first, in so::SPACE at STAGING_REG, and the entry refers to it.
        assert!(t.contains(&format!("!{{i32 0, %m4dx.so.staging* undef, !\"\", i32 {}, i32 {STAGING_REG}, i32 1, i32 11", crate::so::SPACE)));
        assert!(t.contains("!2 = !{void ()* @main, !\"main\", !3, !16, !11}"));
        assert!(t.contains("!dx.resources = !{!16}"));
        assert!(t.contains("!11 = !{i32 0, i64 65808, i32 1, !12}"));
        assert!(t.contains("declare void @dx.op.bufferStore.i32("));
        assert!(!t.contains("gsInstanceID"));
        // The record store comes before the emit.
        assert!(t.find("@dx.op.bufferStore").unwrap() < t.find("@dx.op.emitStream(i32 97").unwrap());
    }

    #[test]
    fn staging_capacity() {
        // 100 points through a GS that emits 4 vertices, into a 64 MiB buffer of 16-byte vertices.
        assert_eq!(capacity((64 << 20) / 16, Some(400)), 400);
        // Many more emits than the view holds: nothing may be lost, or the first ones could be.
        assert_eq!(capacity(16, Some(100_000)), 100_000);
        assert_eq!(capacity(1000, Some(1 << 30)), 3024);
        assert_eq!(capacity(1000, None), 3024);
        assert_eq!(capacity(u64::MAX, None), 1 << 22);
        assert_eq!(capacity(16, Some(0)), 1);
    }

    #[test]
    fn rejects_undeclared_outputs() {
        assert!(instrument_text(GS, &[entry("TEXCOORD", 0, 4, 0)], &[16, 0, 0, 0]).is_err());
    }

    #[test]
    fn offsets_instance_id() {
        let vs = r#"define void @main() {
  %0 = call i32 @dx.op.loadInput.i32(i32 4, i32 1, i32 0, i8 0, i32 undef)  ; LoadInput
  call void @dx.op.storeOutput.i32(i32 5, i32 0, i32 0, i8 0, i32 %0)  ; StoreOutput
  ret void
}

declare i32 @dx.op.loadInput.i32(i32, i32, i32, i8, i32) #0
declare void @dx.op.storeOutput.i32(i32, i32, i32, i8, i32) #1

!dx.shaderModel = !{!1}
!dx.entryPoints = !{!2}
!1 = !{!"vs", i32 6, i32 0}
!2 = !{void ()* @main, !"main", !3, null, null}
!3 = !{!4, !9, null}
!4 = !{!5, !7}
!5 = !{i32 0, !"P", i8 9, i8 0, !6, i8 0, i32 1, i8 4, i32 0, i8 0, null}
!6 = !{i32 0}
!7 = !{i32 1, !"SV_InstanceID", i8 5, i8 2, !6, i8 0, i32 1, i8 1, i32 1, i8 0, null}
!9 = !{!10}
!10 = !{i32 0, !"IID", i8 5, i8 0, !6, i8 0, i32 1, i8 1, i32 0, i8 0, null}
"#;
        let t = offset_instance_id_text(vs).unwrap().unwrap();
        assert!(t.contains("%m4dx.iid0 = call i32 @dx.op.loadInput.i32(i32 4, i32 1,"));
        assert!(t.contains("%0 = add i32 %m4dx.iid0, %m4dx.ioff"));
        assert!(t.contains(&format!("i32 {}, i32 {}, i32 1, i32 11", crate::so::SPACE, crate::so::INFO_REG)));
        assert!(t.contains("i32 0, i64 65552"));
        let no_iid = vs.replace("!4 = !{!5, !7}", "!4 = !{!5}");
        assert!(offset_instance_id_text(&no_iid).unwrap().is_none());
    }
}
