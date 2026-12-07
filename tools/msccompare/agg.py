#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Aggregates tools/msccompare/replay_ab.sh runs: per arm (msc4 = base, msc3), per run the median over frames 5.. of
GPU busy ms (frames.csv), the GPU clock of the run's last `m4dx stats:` window (M4DX_STATS_GPUFREQ, covers frames
5..end) and Mcycles/frame = busy ms x MHz / 1000. Prints medians [min-max], the paired per-round change of msc3 vs
msc4 over all rounds and over clock-matched rounds (MHz within 10 %), and one markdown row for
research/msc3_vs_msc4.md.

Usage: agg.py <replay_ab out dir> [--base msc4] [--frames-from 5]
"""
import argparse
import csv
import glob
import json
import os
import re
import statistics as st

ap = argparse.ArgumentParser()
ap.add_argument("out")
ap.add_argument("--base", default="msc4")
ap.add_argument("--frames-from", type=int, default=5)
a = ap.parse_args()

runs = {}  # arm -> round -> dict
for d in sorted(glob.glob(os.path.join(a.out, "*-r*"))):
    if not os.path.isdir(d) or not os.path.exists(os.path.join(d, "frames.csv")):
        continue
    arm, rnd = os.path.basename(d).rsplit("-r", 1)
    rows = list(csv.DictReader(open(os.path.join(d, "frames.csv"))))[a.frames_from:]
    if len(rows) < 10:
        continue
    busy = st.median(float(r["gpu_busy_ms"]) for r in rows)
    span = st.median(float(r["gpu_span_ms"]) for r in rows)
    log = open(d + ".log", errors="replace").read() if os.path.exists(d + ".log") else ""
    m = re.findall(r"gpu_clock mhz=(\d+)", log)
    mhz = float(m[-1]) if m else float("nan")
    failed = None
    try:
        failed = json.load(open(os.path.join(d, "summary.json"))).get("failed_calls")
    except (OSError, ValueError):
        pass
    runs.setdefault(arm, {})[int(rnd)] = dict(busy=busy, span=span, mhz=mhz, mcyc=busy * mhz / 1000, failed=failed)

if a.base not in runs:
    raise SystemExit(f"no runs of the base arm {a.base} in {a.out}")


def rng(v, f="%.3f"):
    return (f + " [" + f + "-" + f + "]") % (st.median(v), min(v), max(v)) if v else "-"


machine = ""
mf = os.path.join(a.out, "machine.txt")
if os.path.exists(mf):
    machine = open(mf).readline().strip().removeprefix("machine ")
print(machine)
print("%-6s %3s %-26s %-24s %-22s %-26s %s" % ("arm", "n", "GPU busy ms", "MHz", "Mcycles/frame", "span ms", "failed_calls"))
for arm in sorted(runs, key=lambda x: (x != a.base, x)):
    R = runs[arm].values()
    print("%-6s %3d %-26s %-24s %-22s %-26s %s" % (arm, len(R), rng([r["busy"] for r in R]), rng([r["mhz"] for r in R], "%.0f"),
                                                    rng([r["mcyc"] for r in R], "%.2f"), rng([r["span"] for r in R]),
                                                    sorted({r["failed"] for r in R})))
base = runs[a.base]
for arm in sorted(runs):
    if arm == a.base:
        continue
    common = sorted(set(runs[arm]) & set(base))
    matched = [r for r in common if abs(runs[arm][r]["mhz"] / base[r]["mhz"] - 1) <= 0.10]

    def paired(rounds, k):
        return [(runs[arm][r][k] / base[r][k] - 1) * 100 for r in rounds]

    for label, rounds in (("all rounds", common), ("clock-matched", matched)):
        if not rounds:
            print(f"{arm} vs {a.base}, {label}: no rounds")
            continue
        b, c = paired(rounds, "busy"), paired(rounds, "mcyc")
        faster = sum(runs[arm][r]["busy"] < base[r]["busy"] for r in rounds)
        print(f"{arm} vs {a.base}, {label} ({len(rounds)}): GPU busy {st.median(b):+.1f} % [{min(b):+.1f}, {max(b):+.1f}], "
              f"Mcycles/frame {st.median(c):+.1f} % [{min(c):+.1f}, {max(c):+.1f}], {arm} faster in {faster}/{len(rounds)}")
    bb, ab = st.median(base[r]["busy"] for r in common), st.median(runs[arm][r]["busy"] for r in common)
    bm, am = st.median(base[r]["mhz"] for r in common), st.median(runs[arm][r]["mhz"] for r in common)
    bc, ac = st.median(base[r]["mcyc"] for r in common), st.median(runs[arm][r]["mcyc"] for r in common)
    c = paired(matched or common, "mcyc")
    print("\nmarkdown row (machine | rounds | msc4 busy / MHz / Mcyc | msc3 busy / MHz / Mcyc | msc3 vs msc4 Mcycles, paired):")
    print(f"| {machine} | {len(common)} ({len(matched)} matched) | {bb:.3f} / {bm:.0f} / {bc:.2f} | {ab:.3f} / {am:.0f} / {ac:.2f} | "
          f"{st.median(c):+.1f} % [{min(c):+.1f}, {max(c):+.1f}] |")
