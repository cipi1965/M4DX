#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Joins two M4DX_MSC_DUMP runs (tools/msccompare/static.sh: arm dirs with dump/ and archive/) made with different
MSC dylibs on the same capture, and compares per shader and per pipeline:

- metallib bytes, and AIR instructions (LLVM IR from `metal-objdump -d`, instructions inside function bodies; skipped
  if the Metal toolchain isn't installed);
- per pipeline, the MTLBinaryArchive size (M4DX_PSO_ARCHIVE: the GPU binary Metal compiled for this GPU);
- compute pipelines: maxTotalThreadsPerThreadgroup, threadExecutionWidth, staticThreadgroupMemoryLength
  (the occupancy / register-pressure proxies Metal exposes).

Shaders are ranked by native GPU time (RX 6700 XT, bench/results/pc-rx6700xt-ridegrass-perpass.csv: each pass's
time split over its listed PS/CS by draw count) when its hashes match the dump's, else by metallib size.

Usage: static.py <base arm dir> <other arm dir> --out DIR [--top 40] [--perpass CSV]
Writes DIR/static_shaders.csv and DIR/static_pipelines.csv; prints a summary.
"""
import argparse
import collections
import concurrent.futures
import csv
import os
import re
import statistics as st
import subprocess

ap = argparse.ArgumentParser()
ap.add_argument("base")
ap.add_argument("other")
ap.add_argument("--out", required=True)
ap.add_argument("--top", type=int, default=40)
ap.add_argument("--perpass")
a = ap.parse_args()
names = (os.path.basename(a.base.rstrip("/")), os.path.basename(a.other.rstrip("/")))


def objdump():
    try:
        p = subprocess.run(["xcrun", "-f", "metal-objdump"], capture_output=True, text=True)
        return p.stdout.strip() if p.returncode == 0 and p.stdout.strip() else None
    except OSError:
        return None


OBJDUMP = objdump()


def air_count(path):
    """Instructions in the AIR functions of a metallib (None without metal-objdump)."""
    if not OBJDUMP:
        return None
    p = subprocess.run([OBJDUMP, "-d", path], capture_output=True, text=True, errors="replace")
    if p.returncode != 0:
        return None
    n, inside = 0, False
    for line in p.stdout.splitlines():
        if line.startswith("define "):
            inside = True
        elif inside and line.startswith("}"):
            inside = False
        elif inside and line[:1] in (" ", "\t") and line.strip() and not line.lstrip().startswith(";"):
            n += 1
    return n


def load(arm):
    d = os.path.join(arm, "dump")
    shaders = {}
    for r in csv.DictReader(open(os.path.join(d, "shaders.csv"))):
        shaders[(r["hash"], r["variant"])] = r
    pipes = {}
    for r in csv.DictReader(open(os.path.join(d, "pipelines.csv"))):
        k = r["pso_key"]
        f = os.path.join(arm, "archive", k[:2], k[2:]) if k else None
        r["archive"] = os.path.getsize(f) if f and os.path.exists(f) else None
        pipes.setdefault(r["ident"], r)
    keys = list(shaders)
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        counts = ex.map(lambda k: air_count(os.path.join(d, f"{k[0]}-{k[1]}.metallib")), keys)
        for k, c in zip(keys, counts):
            shaders[k]["air"] = c
    return shaders, pipes


S0, P0 = load(a.base)
S1, P1 = load(a.other)

# Native per-shader weight (ms), from the PC per-pass ground truth.
weight = collections.Counter()
if a.perpass and os.path.exists(a.perpass):
    for r in csv.DictReader(open(a.perpass)):
        parts = [p.rsplit("x", 1) for p in r["top_shaders"].split(";") if "x" in p]
        tot = sum(int(c) for _, c in parts)
        for h, c in parts:
            weight[h] += float(r["pc_ms"]) * int(c) / tot if tot else 0
hashes = {h for h, _ in S0}
matched = sum(1 for h in weight if h in hashes)
use_weight = matched >= 10


def num(x):
    return None if x in (None, "") else int(x)


def pct(new, old):
    return (new / old - 1) * 100 if new is not None and old else None


common = sorted(set(S0) & set(S1))
rows = []
for k in common:
    s0, s1 = S0[k], S1[k]
    rows.append(dict(hash=k[0], variant=k[1], stage=s0["stage"], native_ms=round(weight.get(k[0], 0.0), 4),
                     code_bytes=s0["code_bytes"], **{f"metallib_{names[0]}": int(s0["metallib_bytes"]),
                                                     f"metallib_{names[1]}": int(s1["metallib_bytes"]),
                                                     f"air_{names[0]}": s0["air"], f"air_{names[1]}": s1["air"]}))

# Pipelines: archive bytes; compute occupancy proxies.
prow = []
for ident in sorted(set(P0) & set(P1)):
    p0, p1 = P0[ident], P1[ident]
    r = dict(kind=p0["kind"], ident=ident, stages=p0["stages"])
    for n, p in zip(names, (p0, p1)):
        r[f"archive_{n}"] = p["archive"]
        for f in ("max_threads", "thread_width", "static_tg_mem"):
            r[f"{f}_{n}"] = num(p[f])
    prow.append(r)

# Per shader: median archive change of the pipelines using it.
arch_by_shader = collections.defaultdict(list)
for r in prow:
    c = pct(r[f"archive_{names[1]}"], r[f"archive_{names[0]}"])
    if c is not None:
        for s in r["stages"].split("+"):
            arch_by_shader[tuple(s.split("-"))].append(c)
for r in rows:
    v = arch_by_shader.get((r["hash"], r["variant"]))
    r["archive_change_pct"] = round(st.median(v), 2) if v else None

os.makedirs(a.out, exist_ok=True)
for fn, data in (("static_shaders.csv", rows), ("static_pipelines.csv", prow)):
    if data:
        with open(os.path.join(a.out, fn), "w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(data[0]))
            w.writeheader()
            w.writerows(data)

m0, m1 = f"metallib_{names[0]}", f"metallib_{names[1]}"
x0, x1 = f"air_{names[0]}", f"air_{names[1]}"
print(f"shaders: {len(S0)} {names[0]}, {len(S1)} {names[1]}, {len(common)} in both; pipelines in both: {len(prow)}")
print(f"AIR counts: {'metal-objdump ' + OBJDUMP if OBJDUMP else 'skipped (no Metal toolchain: xcrun -f metal-objdump)'}")
print(f"ranking: {'native GPU time (' + str(matched) + ' shaders matched the PC per-pass data)' if use_weight else 'metallib size (' + str(matched) + ' matched the PC per-pass data)'}")


def summary(label, rs):
    if not rs:
        return
    t0, t1 = sum(r[m0] for r in rs), sum(r[m1] for r in rs)
    line = f"{label} ({len(rs)}): metallib {t1 / t0 * 100 - 100:+.1f} %"
    ra = [r for r in rs if r[x0] and r[x1]]
    if ra:
        line += f", AIR instr {sum(r[x1] for r in ra) / sum(r[x0] for r in ra) * 100 - 100:+.1f} %"
        if use_weight:
            wa = [r for r in ra if r["native_ms"] > 0]
            if wa:
                line += f" (native-time weighted {sum(r['native_ms'] * r[x1] / r[x0] for r in wa) / sum(r['native_ms'] for r in wa) * 100 - 100:+.1f} %)"
    ar = [r["archive_change_pct"] for r in rs if r["archive_change_pct"] is not None]
    if ar:
        line += f", GPU binary (archive) median {st.median(ar):+.1f} %"
    print(line + f"  [{names[1]} vs {names[0]}]")


summary("all shaders", rows)
for stage in ("vs", "ps", "cs"):
    summary(f"  {stage}", [r for r in rows if r["stage"] == stage])
rank = sorted(rows, key=lambda r: (-r["native_ms"], -r[m0]) if use_weight else (-r[m0],))
top = rank[:a.top]
summary(f"top {a.top}", top)

arch = [(r[f"archive_{names[0]}"], r[f"archive_{names[1]}"]) for r in prow if r[f"archive_{names[0]}"] and r[f"archive_{names[1]}"]]
if arch:
    print(f"pipelines with archives in both ({len(arch)}): total GPU-binary archive bytes {sum(b for _, b in arch) / sum(a_ for a_, _ in arch) * 100 - 100:+.1f} %")
cs = [r for r in prow if r["kind"] == "compute" and r[f"max_threads_{names[0]}"] is not None and r[f"max_threads_{names[1]}"] is not None]
if cs:
    diff = [r for r in cs if (r[f"max_threads_{names[0]}"], r[f"static_tg_mem_{names[0]}"]) != (r[f"max_threads_{names[1]}"], r[f"static_tg_mem_{names[1]}"])]
    lower = sum(r[f"max_threads_{names[1]}"] < r[f"max_threads_{names[0]}"] for r in cs)
    higher = sum(r[f"max_threads_{names[1]}"] > r[f"max_threads_{names[0]}"] for r in cs)
    print(f"compute pipelines ({len(cs)}): maxTotalThreadsPerThreadgroup lower under {names[1]} in {lower}, higher in {higher}; "
          f"{len(diff)} differ in max threads or static TG memory")
    for r in diff[:20]:
        print(f"  {r['stages']}: max_threads {r[f'max_threads_{names[0]}']} -> {r[f'max_threads_{names[1]}']}, "
              f"tg_mem {r[f'static_tg_mem_{names[0]}']} -> {r[f'static_tg_mem_{names[1]}']}")

print(f"\ntop {a.top} ({'native ms' if use_weight else 'by metallib size'}):")
print(f"{'hash':16} {'st':2} {'native':>7} {m0:>14} {m1:>14} {x0:>9} {x1:>9} {'air %':>7} {'arch %':>7}")
for r in top:
    d = pct(r[x1], r[x0])
    ds = "" if d is None else "%+.1f" % d
    ac = "" if r["archive_change_pct"] is None else "%+.1f" % r["archive_change_pct"]
    print(f"{r['hash']} {r['stage']:2} {r['native_ms']:7.3f} {r[m0]:14d} {r[m1]:14d} {str(r[x0]):>9} {str(r[x1]):>9} {ds:>7} {ac:>7}")
