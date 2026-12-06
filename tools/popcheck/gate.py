#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# gate.py BASE_LOG... -- NEW_LOG...: speed gate for a PR (merge-pipeline rule 2, #m4dx 2026-12-05).
# Arguments are NAME.stats files that record-hzd.sh writes (the M4DX_STATS windows logged while the clips were
# recorded), or whole M4DX_STATS logs, of which the last POPCHECK_GATE_WINDOWS (9) windows count. A run's speed is
# its GPU time per presented frame over those windows when every run has the gpu field and all runs submit work
# the same way (see shape()), else its presented fps. Runs with a NAME.void next to them are skipped. The gate compares the median
# of the new runs with the median of the base runs and fails when the new one is more than POPCHECK_GATE_PCT (3)
# percent slower. When the run-to-run spread on either side is as large as the limit, the verdict would be noise:
# INCONCLUSIVE, run more rounds. Runs must be uncapped, or a regression below the refresh rate is invisible: use
# record-hzd.sh's speed runs (--mode speed). Its pop runs are display-synced, and their NAME.stats are skipped.
# Exit 0 pass, 1 fail, 2 not enough valid runs (2 per side), 3 inconclusive.
import os, re, statistics, sys

pct = float(os.environ.get("POPCHECK_GATE_PCT", "3"))
last_n = int(os.environ.get("POPCHECK_GATE_WINDOWS", "9"))


# Counters whose presence tells how a run submits its work. The gpu field is the union of each command buffer's
# GPUStart..GPUEnd, so it counts time a command buffer has started but waits (on another queue, or on the next
# chunk). With fewer, longer command buffers (M4DX_ENCODE_ASYNC=queue, M4DX_QUEUE_CHUNK) that grows while the GPU
# does less work: on the M2 Pro, =queue with chunks read 10 % slower in it and was 4 % faster in fps and in a
# Metal System Trace (#m4dx 2026-12-06). So runs that submit differently are compared on fps.
# Since 2026-12-06 queue mode is the default (submit_thread, queue_chunks) and M4DX_ENCODE_ASYNC=0 gives the old
# encode-at-Close shape (encoded_at_close), so a main build from before that change is compared on fps too.
# Likewise M4DX_QUEUE_THREADS > 1 (the default since 2026-12-06, queue_par_chunks) cuts a call into command
# buffers differently from QUEUE_THREADS=1 (plan_chunks vs M4DX_QUEUE_CHUNK), so those two are compared on fps.
SHAPE_KEYS = ("encoded_at_close", "submit_thread", "queue_chunks", "queue_par_chunks")


def shape(text):
    """Which SHAPE_KEYS counters the run's stats windows have."""
    return tuple(k for k in SHAPE_KEYS if re.search(r"\| %s n=[1-9]" % k, text))


def run_speed(path):
    """(presented fps, GPU ms per presented frame or None, shape) of one run, None when void/too short, "capped"
    for a pop run."""
    # NAME.stats -> NAME.void (record-hzd.sh's naming); for a whole log, LOG.log -> LOG.void.
    if os.path.exists(path.rsplit(".", 1)[0] + ".void"):
        return None
    with open(path, errors="replace") as f:
        text = f.read()
    if text.startswith("# record-hzd mode=pop"):
        return "capped"
    lines = [l for l in text.splitlines() if "m4dx stats:" in l]
    if not path.endswith(".stats"):
        lines = lines[-last_n:]
    wins = []
    for l in lines:
        m = re.search(r"window=(\d+)ms.*?\| present n=(\d+)", l)
        if m:
            g = re.search(r"\| gpu busy_ms=([\d.]+)", l)
            wins.append((int(m[1]), int(m[2]), float(g[1]) if g else None))
    if len(wins) < 3:
        return None
    sh = shape("\n".join(lines))
    fps = sum(p for _, p, _ in wins) * 1000.0 / sum(w for w, _, _ in wins)
    gpu = None
    if all(g is not None for _, _, g in wins):
        gpu = sum(g for _, _, g in wins) / sum(p for _, p, _ in wins)
    return fps, gpu, sh


def side(logs):
    out = []
    for log in logs:
        v = run_speed(log)
        if v == "capped":
            print(f"  {os.path.basename(log):48} skipped: a display-synced pop run, not a speed run")
            continue
        desc = "void" if v is None else f"{v[0]:6.2f} fps" + (f"  {v[1]:6.2f} GPU ms/frame" if v[1] is not None else "")
        print(f"  {os.path.basename(log):48} {desc}")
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
# GPU time per frame when every run has it (M4DX_STATS with commit feedback): it isn't capped by vsync
# or hidden by a CPU bottleneck. Otherwise presented fps. d > 0 means the new build is faster.
shapes = {r[2] for r in base + new}
if len(shapes) > 1:
    print("  the runs submit work differently (%s): comparing fps, because GPU ms/frame counts command-buffer "
          "in-flight time" % " vs ".join(sorted(",".join(x) or "none" for x in shapes)))
if len(shapes) == 1 and all(r[1] is not None for r in base + new):
    unit, B, N = "GPU ms/frame", [r[1] for r in base], [r[1] for r in new]
    b, n = statistics.median(B), statistics.median(N)
    d = (b - n) / b * 100
else:
    unit, B, N = "fps", [r[0] for r in base], [r[0] for r in new]
    b, n = statistics.median(B), statistics.median(N)
    d = (n - b) / b * 100
spread = max((max(x) - min(x)) / statistics.median(x) * 100 for x in (B, N))
verdict = "INCONCLUSIVE" if spread >= pct else "FAIL" if d < -pct else "PASS"
print(f"{verdict}: new {n:.2f} vs base {b:.2f} {unit} ({d:+.1f} % speed, limit -{pct:g} %; run-to-run spread up to {spread:.1f} %)")
if verdict == "INCONCLUSIVE":
    print("  the spread is as large as the limit: run more rounds")
sys.exit({"PASS": 0, "FAIL": 1, "INCONCLUSIVE": 3}[verdict])
