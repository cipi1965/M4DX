#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# gate.py BASE_LOG... -- NEW_LOG...: speed gate for a PR (merge-pipeline rule 2, #m4dx 2026-12-05).
# Arguments are NAME.stats files that record-hzd.sh writes (the M4DX_STATS windows logged while the clips were
# recorded), or whole M4DX_STATS logs, of which the last POPCHECK_GATE_WINDOWS (9) windows count. A run's speed is
# its presented fps over those windows. Runs with a NAME.void next to them are skipped. The gate compares the median
# of the new runs with the median of the base runs and fails when the new one is more than POPCHECK_GATE_PCT (3)
# percent slower. When the run-to-run spread on either side is as large as the limit, the verdict would be noise:
# INCONCLUSIVE, run more rounds. Runs must be uncapped, or a regression below the refresh rate is invisible: use
# record-hzd.sh's speed runs (--mode speed). Its pop runs are display-synced, and their NAME.stats are skipped.
# Exit 0 pass, 1 fail, 2 not enough valid runs (2 per side), 3 inconclusive.
import os, re, statistics, sys

pct = float(os.environ.get("POPCHECK_GATE_PCT", "3"))
last_n = int(os.environ.get("POPCHECK_GATE_WINDOWS", "9"))


def run_fps(path):
    # NAME.stats -> NAME.void (record-hzd.sh's naming); for a whole log, LOG.log -> LOG.void.
    if os.path.exists(path.rsplit(".", 1)[0] + ".void"):
        return None
    with open(path, errors="replace") as f:
        text = f.read()
    if text.startswith("# record-hzd mode=pop"):
        return "capped"
    wins = re.findall(r"m4dx stats: .*?window=(\d+)ms.*?\| present n=(\d+)", text)
    if not path.endswith(".stats"):
        wins = wins[-last_n:]
    if len(wins) < 3:
        return None
    return sum(int(p) for _, p in wins) * 1000.0 / sum(int(w) for w, _ in wins)


def side(logs):
    out = []
    for log in logs:
        v = run_fps(log)
        if v == "capped":
            print(f"  {os.path.basename(log):48} skipped: a display-synced pop run, not a speed run")
        elif v is None:
            print(f"  {os.path.basename(log):48} void")
        else:
            print(f"  {os.path.basename(log):48} {v:6.2f} fps")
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
verdict = "INCONCLUSIVE" if spread >= pct else "FAIL" if d < -pct else "PASS"
print(f"{verdict}: new {n:.2f} fps vs base {b:.2f} fps ({d:+.1f} %, limit -{pct:g} %; run-to-run spread up to {spread:.1f} %)")
if verdict == "INCONCLUSIVE":
    print("  the spread is as large as the limit: run more rounds")
sys.exit({"PASS": 0, "FAIL": 1, "INCONCLUSIVE": 3}[verdict])
