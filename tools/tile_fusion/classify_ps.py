#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Classify how a DXIL pixel shader reads each SRV texture, for tile fusion (framebuffer fetch).

Input: `dxc -dumpbin` text of a DXIL pixel shader (SM 6.x). For every texture read (textureLoad, sample*,
textureGather*), the coordinate operands are traced back through the SSA graph to their leaves (shader inputs,
cbuffer loads, constants), recording every arithmetic op on the way. A read is OWN_PIXEL when:
  - textureLoad: coords are fptoui/fptosi of SV_Position.xy only, no arithmetic, constant mip 0, no offset;
  - sample / sampleLevel(0) / sampleBias(0): coords are an interpolated input taken unmodified, no offset;
otherwise NEIGHBOURHOOD (with the reason). Gathers, derivatives-based mips at UVs built with math, etc. are NEIGHBOURHOOD.
Usage: classify_ps.py dump.txt  -> JSON on stdout, per texture register: reads and verdicts.
"""
import json, re, sys

txt = open(sys.argv[1], encoding="utf-8", errors="replace").read()
lines = txt.splitlines()

# --- signatures and resource table (comment header) ---
def table(title):
    out, on = [], False
    for l in lines:
        if l.startswith("; " + title):
            on = True
            continue
        if on:
            if l.strip() == ";" and out:
                break
            f = l[1:].split()
            if f and not f[0].startswith("-") and f[0] not in ("Name", "Semantic", "Input", "Output"):
                out.append(f)
    return out

inputs = table("Input signature:")
outputs = table("Output signature:")
res = table("Resource Bindings:")
srv = {}  # rangeID -> (name, dim, bind)
for f in res:
    if len(f) >= 7 and f[1] == "texture":
        srv[int(f[4][1:])] = dict(name=f[0], dim=f[3], bind=f[5])
writes_depth = any(f[0].startswith("SV_Depth") for f in outputs)
discard = "@dx.op.discard" in txt or bool(re.search(r"call void @dx\.op\.discard", txt))

# --- SSA defs ---
defs = {}
for l in lines:
    m = re.match(r"\s*(%[\w.]+) = (.*)", l)
    if m:
        defs[m.group(1)] = m.group(2).split("  ;")[0]

OPS = {"textureLoad": 66, "sample": 60, "sampleBias": 61, "sampleLevel": 62, "sampleGrad": 63, "sampleCmp": 64,
       "sampleCmpLevelZero": 65, "textureGather": 73, "textureGatherCmp": 74}


def args(call):
    call = call.split("  ;")[0]  # drop dxc's trailing "; OpName(args)" comment
    m = re.search(r"\((.*)\)\s*$", call)
    a, depth, cur = [], 0, ""
    for ch in m.group(1):
        if ch == "," and depth == 0:
            a.append(cur.strip()); cur = ""
            continue
        depth += ch in "([{<"
        depth -= ch in ")]}>"
        cur += ch
    a.append(cur.strip())
    return [x.split()[-1] if x else x for x in a]


def trace(v, ops, leaves, seen, depth=0):
    if not v.startswith("%") or depth > 60:
        leaves.add("const:" + v)
        return
    if v in seen:
        return
    seen.add(v)
    d = defs.get(v, "")
    if "@dx.op.loadInput" in d:
        a = args(d)
        sig = int(a[1]); col = a[3]
        name = inputs[sig][0] + inputs[sig][1] if sig < len(inputs) else f"in{sig}"
        leaves.add(f"in:{name}.c{col}")
        return
    if "@dx.op.cbufferLoad" in d:
        leaves.add("cbuffer")
        return
    if "@dx.op." in d:
        opm = re.search(r"@dx\.op\.(\w+)", d).group(1)
        ops.add(opm)
        if opm in ("textureLoad", "sample", "sampleLevel", "bufferLoad", "textureGather"):
            leaves.add("texture_result")
            return
        for x in args(d)[1:]:
            trace(x, ops, leaves, seen, depth + 1)
        return
    m = re.match(r"(\w+)", d)
    op = m.group(1) if m else "?"
    if op == "extractvalue":
        leaves.add("texture_result")
        return
    ops.add(op)
    for x in re.findall(r"%[\w.]+", d):
        trace(x, ops, leaves, seen, depth + 1)


reads = []
for l in lines:
    m = re.search(r"call [^@]*@dx\.op\.(textureLoad|sample\w*|textureGather\w*)\.[\w.]+\(i32 (\d+), (.*)", l)
    if not m:
        continue
    op = m.group(1)
    a = args(l)
    hd = defs.get(a[1], "")
    hm = re.search(r"@dx\.op\.createHandle\(i32 57, i8 (\d), i32 (\d+), i32 ([%\w]+)", hd)
    reg = int(hm.group(2)) if hm and hm.group(1) == "0" else None
    if op == "textureLoad":
        coords, offs, mip = a[3:6], a[6:9], a[2]
    elif op.startswith("sample") or op.startswith("textureGather"):
        coords, offs = a[3:7], a[7:10]
        mip = a[10] if op in ("sampleLevel", "sampleBias") and len(a) > 10 else None
    ops, leaves = set(), set()
    for c in coords:
        if c != "undef":
            trace(c, ops, leaves, set())
    has_off = any(o not in ("undef", "0") for o in offs)
    inl = {x for x in leaves if x.startswith("in:")}
    other = leaves - inl - {"const:undef", "const:0", "const:0.000000e+00"}
    arith = ops - {"fptoui", "fptosi", "bitcast", "zext", "sext", "trunc"}
    pos = all(x.startswith("in:SV_Position") for x in inl) and inl
    if op.startswith("textureGather"):
        v, why = "NEIGHBOURHOOD", "gather"
    elif has_off:
        v, why = "NEIGHBOURHOOD", "offset " + ",".join(offs)
    elif op == "textureLoad":
        if pos and not arith and not other and mip in ("0", "undef"):
            v, why = "OWN_PIXEL", "load at SV_Position"
        else:
            v, why = "NEIGHBOURHOOD", f"load coords: inputs={sorted(inl)} ops={sorted(arith)} other={sorted(other)} mip={mip}"
    else:
        if inl and not pos and not arith and not other and (mip in (None, "0.000000e+00", "0")):
            v, why = "OWN_PIXEL?", f"{op} at unmodified {sorted(inl)} (1:1 only if the VS UV maps texel centres)"
        else:
            v, why = "NEIGHBOURHOOD", f"{op} coords: inputs={sorted(inl)} ops={sorted(arith)} other={sorted(other)} lod={mip}"
    reads.append(dict(reg=reg, op=op, verdict=v, why=why))

per = {}
for r in reads:
    k = "T%s" % r["reg"]
    e = per.setdefault(k, dict(srv=srv.get(r["reg"]), reads=0, verdicts={}, why=[]))
    e["reads"] += 1
    e["verdicts"][r["verdict"]] = e["verdicts"].get(r["verdict"], 0) + 1
    if r["why"] not in e["why"]:
        e["why"].append(r["why"])
print(json.dumps(dict(inputs=[f[0] + f[1] for f in inputs], writes_depth=writes_depth, discard=discard,
                      textures=len(srv), per_srv=per), indent=None))
