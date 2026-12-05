#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# gate.py BASE_LOG... -- NEW_LOG...: speed gate for a PR (merge-pipeline rule 2, #m4dx 2026-12-05).
# Arguments are NAME.stats files that record-hzd.sh writes (the M4DX_STATS windows logged while the clips were
# recorded), or whole M4DX_STATS logs, of which the last POPCHECK_GATE_WINDOWS (9) windows count. A run's speed is
# its presented fps over those windows. Runs with a NAME.void next to them are skipped. The gate compares the median
# of the new runs with the median of the base runs and fails when the new one is more than POPCHECK_GATE_PCT (3)
# percent slower. Exit 0 pass, 1 fail, 2 not enough valid runs (2 per side).
import os, re, statistics, sys

pct = float(os.environ.get("POPCHECK_GATE_PCT", "3"))
last_n = int(os.environ.get("POPCHECK_GATE_WINDOWS", "9"))


def run_fps(path):
    if os.path.exists(path.rsplit(".", 1)[0] + ".void"):
        return None
    with open(path, errors="replace") as f:
        wins = re.findall(r"m4dx stats: .*?window=(\d+)ms.*?\| present n=(\d+)", f.read())
    if not path.endswith(".stats"):
        wins = wins[-last_n:]
    if len(wins) < 3:
        return None
    return sum(int(p) for _, p in wins) * 1000.0 / sum(int(w) for w, _ in wins)


def side(logs):
    out = []
    for log in logs:
        v = run_fps(log)
        print(f"  {os.path.basename(log):48} {'void' if v is None else f'{v:6.2f} fps'}")
        if v is not None:
            out.append(v)
    return out


args = sys.argv[1:]
if "--" not in args:
    sys.exit("usage: gate.py BASE_LOG... -- NEW_LOG...")
i = args.index("--")
print("base:")
base = side(args[:i])
print("new:")
new = side(args[i + 1 :])
if len(base) < 2 or len(new) < 2:
    print(f"NOT ENOUGH RUNS: {len(base)} base, {len(new)} new valid (need 2 each)")
    sys.exit(2)
b, n = statistics.median(base), statistics.median(new)
d = (n - b) / b * 100
spread = max((max(x) - min(x)) / statistics.median(x) * 100 for x in (base, new))
verdict = "FAIL" if d < -pct else "PASS"
print(f"{verdict}: new {n:.2f} fps vs base {b:.2f} fps ({d:+.1f} %, limit -{pct:g} %; run-to-run spread up to {spread:.1f} %)")
sys.exit(1 if verdict == "FAIL" else 0)
