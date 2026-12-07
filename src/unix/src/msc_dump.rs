// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_MSC_DUMP=<dir>` (diagnostic, off by default): what MSC made of every shader and what Metal made of
//! every pipeline, for comparing two converters on the same workload (research/msc3_vs_msc4.md,
//! tools/msccompare/static.sh). Writes, in `<dir>`:
//!
//! - `<hash>-<variant>.metallib`: MSC's output, once per shader and conversion variant;
//! - `shaders.csv`: `hash,variant,stage,code_bytes,metallib_bytes,entry`;
//! - `pipelines.csv`: `kind,pso_key,ident,stages,max_threads,thread_width,static_tg_mem`. `pso_key` is the
//!   M4DX_PSO_CACHE key (the M4DX_PSO_ARCHIVE file name), `ident` the same key with each shader's converter
//!   identity replaced by its conversion variant, so it is equal for the same pipeline under two converters.
//!   `stages` = `hash-variant` per stage joined by `+`. The last three are set for compute pipelines only
//!   (`maxTotalThreadsPerThreadgroup`, `threadExecutionWidth`, `staticThreadgroupMemoryLength`).
//! - `failures.csv`: `hash,error,rootsig,bindings` for each failed conversion: the error (commas made `;`),
//!   the root signature (RootSigSource::describe) and the shader's declared bindings (`<class><lo>-<hi> s<space>`).
//!
//! `hash` is the FNV-1a 64 of the application's bytecode (the M4DX_SHADER_DUMP name); `variant` hashes the
//! conversion inputs that don't depend on the converter (root signature, rewrite flags, options), so both
//! files join across runs with different MSC dylibs. Nothing here runs unless the variable is set.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use objc2::runtime::ProtocolObject;
use objc2_metal::MTLComputePipelineState;

pub fn dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = PathBuf::from(std::env::var_os("M4DX_MSC_DUMP").filter(|v| !v.is_empty())?);
        std::fs::create_dir_all(&d).ok()?;
        Some(d)
    })
    .as_deref()
}

pub fn on() -> bool {
    dir().is_some()
}

/// FNV-1a 64 over length-prefixed fields.
pub fn variant(fields: &[&[u8]]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for f in fields {
        for b in (f.len() as u64).to_le_bytes().iter().chain(f.iter()) {
            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    h
}

fn append(file: &str, header: &str, line: &str) {
    let Some(d) = dir() else { return };
    static FILES: Mutex<Vec<(String, std::fs::File)>> = Mutex::new(Vec::new());
    let mut g = FILES.lock().unwrap_or_else(|e| e.into_inner());
    if !g.iter().any(|(n, _)| n == file) {
        let p = d.join(file);
        let new = !p.exists();
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) else { return };
        if new {
            let _ = writeln!(f, "{header}");
        }
        g.push((file.to_string(), f));
    }
    if let Some((_, f)) = g.iter_mut().find(|(n, _)| n == file) {
        let _ = writeln!(f, "{line}");
    }
}

fn stage_name(stage: crate::msc::IRShaderStage) -> &'static str {
    use crate::msc::*;
    match stage {
        IRShaderStageVertex => "vs",
        IRShaderStageFragment => "ps",
        IRShaderStageCompute => "cs",
        IRShaderStageGeometry => "gs",
        IRShaderStageHull => "hs",
        IRShaderStageDomain => "ds",
        _ => "other",
    }
}

/// One converted shader (from MSC or from the shader cache).
pub fn shader(hash: u64, variant: u64, code_bytes: usize, c: &crate::msc::Converted) {
    let Some(d) = dir() else { return };
    let p = d.join(format!("{hash:016x}-{variant:016x}.metallib"));
    if p.exists() {
        return;
    }
    let tmp = d.join(format!(".tmp-{hash:016x}-{variant:016x}-{}", std::process::id()));
    if std::fs::write(&tmp, &c.metallib).is_err() || std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    append(
        "shaders.csv",
        "hash,variant,stage,code_bytes,metallib_bytes,entry",
        &format!("{hash:016x},{variant:016x},{},{code_bytes},{},{}", stage_name(c.stage), c.metallib.len(), c.entry_point),
    );
}

/// `hash-variant` of each present stage, joined by `+`.
pub fn stages(s: &[(u64, u64)]) -> String {
    s.iter().map(|(h, v)| format!("{h:016x}-{v:016x}")).collect::<Vec<_>>().join("+")
}

pub fn render(kind: &str, pso_key: Option<u128>, ident: u128, stages: &str) {
    append(
        "pipelines.csv",
        "kind,pso_key,ident,stages,max_threads,thread_width,static_tg_mem",
        &format!("{kind},{},{ident:032x},{stages},,,", pso_key.map_or(String::new(), |k| format!("{k:032x}"))),
    );
}

pub fn compute(pso_key: Option<u128>, ident: u128, stages: &str, p: &ProtocolObject<dyn MTLComputePipelineState>) {
    append(
        "pipelines.csv",
        "kind,pso_key,ident,stages,max_threads,thread_width,static_tg_mem",
        &format!(
            "compute,{},{ident:032x},{stages},{},{},{}",
            pso_key.map_or(String::new(), |k| format!("{k:032x}")),
            p.maxTotalThreadsPerThreadgroup(),
            p.threadExecutionWidth(),
            p.staticThreadgroupMemoryLength()
        ),
    );
}

/// One failed conversion (once per shader hash, error and root signature).
pub fn failure(hash: u64, error: &str, rootsig: &str, bindings: &str) {
    if !on() {
        return;
    }
    static SEEN: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let line = format!("{hash:016x},{},{rootsig},{bindings}", error.replace([',', '\n'], ";"));
    let k = variant(&[line.as_bytes()]);
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if g.contains(&k) {
        return;
    }
    g.push(k);
    drop(g);
    append("failures.csv", "hash,error,rootsig,bindings", &line);
}
