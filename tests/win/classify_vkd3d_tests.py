#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Classify vkd3d-proton's d3d12 tests by D3D12 feature and by M4DX milestone (PLAN.md section 4).

Usage: classify_vkd3d_tests.py <vkd3d-proton>/tests native_results.csv out.csv
Rules: the source file gives the default feature, keywords in the test name refine it. Milestones:
  P2  = core D3D12 the samples need (device/queue/fence, resources, heaps, descriptors, root signatures, PSOs, draws,
        clears, copies, basic barriers, compute);
  P3  = the rest of the conformance suite in scope (shader instructions, SM 6.x, queries, MSAA/resolve, indirect,
        bundles, tessellation/GS/stream-out via MSC emulation, robustness, bindless, enhanced barriers, ROV);
  out = not planned (ray tracing, mesh shaders, work graphs, sampler feedback, VRS, tiled/sparse, DirectStorage,
        DXVK interop, AMD/AGS vendor extensions, video, exclusive fullscreen).
P2 gate = P2 tests that pass natively and don't depend on optional features (MSAA, typed UAV loads of exotic formats, ...).
"""
import csv, glob, os, re, sys

src, native, out = sys.argv[1:4]
nat = {r["test"]: r for r in csv.DictReader(open(native, newline=""))}
names = re.findall(r"^decl_test\((\w+)\);", open(os.path.join(src, "d3d12_tests.h")).read(), re.M)
where, body = {}, {}
for f in glob.glob(os.path.join(src, "d3d12*.c")):
    t = open(f, encoding="utf-8", errors="replace").read()
    # function bodies (top-level functions start at column 0 and end at a "}" in column 0)
    for m in re.finditer(r"^(?:static )?void (test_\w+)\(([^)]*)\)\n\{(.*?)^\}", t, re.M | re.S):
        body[m.group(1)] = m.group(3)
        if m.group(2).strip() == "void":
            where[m.group(1)] = os.path.basename(f)[6:-2] if os.path.basename(f) != "d3d12.c" else "misc"


def shader_il(n, depth=0):
    """dxil / dxbc / both / none: which shader bytecode a test uses (name suffix, else blobs referenced in its body
    and in the test_* helpers it calls)."""
    if n.endswith("_dxil") or "_sm6" in n or n.endswith("_sm66") or "dxil" in n:
        return "dxil"
    if n.endswith("_dxbc") or n.endswith("_sm51"):
        return "dxbc"
    b = body.get(n, "")
    il = set()
    if re.search(r"\w+_dxil\b", b):
        il.add("dxil")
    if re.search(r"\w+_dxbc\b|static const DWORD \w+\[\]|D3D_SHADER_BYTECODE \w+ = \{\w+_code", b):
        il.add("dxbc")
    if depth < 2:
        for h in set(re.findall(r"\b(test_\w+)\(", b)) - {n}:
            x = shader_il(h, depth + 1)
            il |= {"dxil", "dxbc"} if x == "both" else ({x} if x in ("dxil", "dxbc") else set())
    # d3d12_test_utils.h: create_pipeline_state()/init_pipeline_state_desc() and init_test_context() (unless
    # desc.no_pipeline) fall back to the default VS/PS, which are DXBC (vs_code/ps_code). The _dxil variants are DXIL.
    if re.search(r"\bcreate_pipeline_state\(|\binit_pipeline_state_desc\(", b) or (
            re.search(r"\binit_test_context\(", b) and "no_pipeline = true" not in b):
        il.add("dxbc")
    return "both" if len(il) == 2 else (il.pop() if il else "none")

FILE_FEATURE = {
    "device": "device/queue/fence", "sync": "device/queue/fence", "command": "command lists/draws",
    "descriptors": "descriptor heaps/tables", "bindless": "descriptor heaps/tables", "resource": "resources/heaps",
    "pso": "PSO/shaders", "pso_blob": "PSO/shaders", "root_signature": "root signature", "clear": "clears",
    "copy": "copies", "render_target": "render targets/blend", "depth_stencil": "depth/stencil",
    "shaders": "shader instructions", "sm_advanced": "shader model 6.x", "query": "queries",
    "tessellation": "tessellation", "geometry_shader": "geometry shader", "streamout": "stream output",
    "clip_cull_distance": "clip/cull distance", "robustness": "robustness", "enhanced_barriers": "barriers/aliasing",
    "rov": "rasterizer ordered views", "raytracing": "ray tracing", "workgraphs": "work graphs",
    "mesh_shader": "mesh shaders", "sampler_feedback": "sampler feedback", "vrs": "variable rate shading",
    "sparse": "tiled resources", "dstorage": "DirectStorage", "dxvk_interop_device": "DXVK interop",
    "win32_exclusive": "exclusive fullscreen", "va": "video", "misc": "misc",
}
OUT_FILES = {"raytracing", "workgraphs", "mesh_shader", "sampler_feedback", "vrs", "sparse", "dstorage",
             "dxvk_interop_device", "win32_exclusive", "va"}
P3_FILES = {"shaders", "sm_advanced", "query", "tessellation", "geometry_shader", "streamout", "clip_cull_distance",
            "robustness", "bindless", "enhanced_barriers", "rov"}
KW = [  # (regex on name, feature, milestone or None to keep)
    (r"raytrac|rayquery|acceleration_structure", "ray tracing", "out"),
    (r"wmma|ags_|amd_|nvapi|nv_", "vendor extensions", "out"),
    (r"mesh_shader|amplification", "mesh shaders", "out"),
    (r"tiled|tile_mapping|reserved_resource|sparse", "tiled resources", "out"),
    (r"sampler_feedback", "sampler feedback", "out"),
    (r"shading_rate|_vrs", "variable rate shading", "out"),
    (r"msaa|multisample|sample_count|resolve|sample_mask|sample_shading|_ms_|coverage", "MSAA/resolve", "P3"),
    (r"query|predicat|timestamp", "queries", "P3"),
    (r"execute_indirect|indirect", "indirect draws/dispatch", "P3"),
    (r"bundle", "bundles", "P3"),
    (r"tessellation|hull|domain", "tessellation", "P3"),
    (r"geometry_shader|_gs_", "geometry shader", "P3"),
    (r"stream_output|streamout|_so_", "stream output", "P3"),
    (r"render_pass|renderpass", "render passes", "P3"),
    (r"aliasing|alias", "barriers/aliasing", "P3"),
    (r"swapchain|present|dxgi", "swapchain/present", "P2"),
    (r"fence|queue|signal|wait", "device/queue/fence", None),
    (r"copy|copies", "copies", None),
    (r"uav|unordered_access|compute|dispatch", "UAV/compute", None),
    (r"sampler|texture|srv|mip|format", "textures/samplers", None),
    (r"cbv|constant_buffer|root_constant", "constant buffers", None),
    (r"buffer|upload|map", "buffers/upload", None),
    (r"draw|instanc|index", "command lists/draws", None),
]
GATE_EXCLUDE = r"msaa|multisample|resolve|typed_uav|_dxbc|sm51|stress|perf|invalid|edge|unaligned|large|null_|wrap|robust|64bit|depth_bounds|stencil_ref|conservative|vbv_|ib_strip|placed_|reserved|enhanced|planar|video|shared|cross_|bc|astc|mismatch|broken|undefined|uninit"

rows = []
for n in names:
    f = where.get(n, "misc")
    feat = FILE_FEATURE.get(f, "misc")
    ms = "out" if f in OUT_FILES else ("P3" if f in P3_FILES else "P2")
    for rx, ft, m in KW:
        if re.search(rx, n):
            if ms != "out" or m == "out":
                feat = ft
                if m and not (ms == "P3" and m == "P2"):
                    ms = m
            break
    r = nat.get(n, {})
    res = r.get("result", "not_run")
    gate = ms == "P2" and res == "pass" and not re.search(GATE_EXCLUDE, n)
    il = shader_il(n)
    rows.append(dict(name=n, file=f, feature=feat, milestone=ms, native_result=res, shader_il=il, p2_gate=int(gate)))

with open(out, "w", newline="") as fh:
    w = csv.DictWriter(fh, ["name", "file", "feature", "milestone", "native_result", "shader_il", "p2_gate"])
    w.writeheader()
    w.writerows(rows)
