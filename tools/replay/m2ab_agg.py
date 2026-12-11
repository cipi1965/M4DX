# SPDX-License-Identifier: LGPL-3.0-or-later
"""Summarise a tools/replay/m2ab.sh output directory.

Per run: mean GPU busy / span / CPU ms per frame over frames >= --first (frames.csv), the GPU clock of the
run's last `m4dx stats:` window (M4DX_STATS_GPUFREQ), Mcycles/frame = busy x MHz. A round is dropped when its
arms' MHz differ by more than --mhz-tol (default 10 %), since busy time then mostly measures the clock.
Paired per-round deltas of every arm against the baseline (the first arm in runs.txt, or --base), median and IQR.
Counters (--count): summed over all of the run's `m4dx stats:` windows, per replayed frame (all frames). The stats
windows are ~2 s of wall time, so the last one covers a different share of the replay from run to run; dividing
only its count by the frames (as before) made e.g. hb1's encoders/frame read 45.5 or 56.3 for identical encodings.
Generalised from out/m3vm4/fix-gpuevent/ana.py.

usage: python3 tools/replay/m2ab_agg.py OUTDIR [--first 5] [--mhz-tol 0.10] [--base NAME] [--count KEY ...]
"""
import argparse, collections, csv, os, re, statistics as st

ap = argparse.ArgumentParser()
ap.add_argument("dir")
ap.add_argument("--first", type=int, default=5)
ap.add_argument("--mhz-tol", type=float, default=0.10)
ap.add_argument("--base")
ap.add_argument("--count", nargs="*", default=["commits", "encoders", "barriers"],
                help="stats counters reported per frame (all stats windows / all frames)")
a = ap.parse_args()

order = []
rt = os.path.join(a.dir, "runs.txt")
if os.path.exists(rt):
    for l in open(rt):
        m = re.match(r"# arm (\S+):", l)
        if m and m.group(1) not in order:
            order.append(m.group(1))

runs = collections.defaultdict(dict)
for f in sorted(os.listdir(a.dir)):
    m = re.match(r"(.+)-(\d+)\.log$", f)
    if not m:
        continue
    arm, r = m.group(1), int(m.group(2))
    fc = os.path.join(a.dir, f"{arm}-{r}", "frames.csv")
    if not os.path.exists(fc):
        continue
    allrows = list(csv.DictReader(open(fc)))
    rows = [x for x in allrows if int(x["frame"]) >= a.first]
    if not rows:
        continue
    stats = [l for l in open(os.path.join(a.dir, f), errors="replace") if l.startswith("m4dx stats")]
    mhz, cnt = None, {}
    if stats:
        mm = re.search(r"gpu_clock mhz=(\d+)", stats[-1])
        mhz = float(mm.group(1)) if mm else None
        for k in a.count:
            total = sum(int(mm.group(1)) for l in stats for mm in [re.search(r"\| " + re.escape(k) + r" n=(\d+)", l)] if mm)
            cnt[k] = total / len(allrows)
    busy = st.mean(float(x["gpu_busy_ms"]) for x in rows)
    runs[r][arm] = dict(busy=busy, span=st.mean(float(x["gpu_span_ms"]) for x in rows),
                        cpu=st.mean(float(x["cpu_ms"]) for x in rows), mhz=mhz,
                        mcyc=busy * mhz / 1000 if mhz else None, **cnt)
    if arm not in order:
        order.append(arm)

base = a.base or (order[0] if order else None)
if not base:
    raise SystemExit("no runs")
arms = order
print("round | " + " | ".join(f"{x} busy/span/MHz/Mcyc" for x in arms) + " | kept")
kept = collections.defaultdict(list)
for r in sorted(runs):
    x = runs[r]
    if not all(k in x for k in arms):
        print(r, "| incomplete:", ",".join(k for k in arms if k not in x))
        continue
    mh = [x[k]["mhz"] for k in arms]
    ok = all(mh) and max(mh) / min(mh) <= 1 + a.mhz_tol
    cells = " | ".join(f"{x[k]['busy']:.3f} {x[k]['span']:.3f} {x[k]['mhz'] or 0:.0f} {x[k]['mcyc'] or 0:.2f}" for k in arms)
    print(r, "|", cells, "|", "yes" if ok else "DROP (MHz)")
    if ok:
        for k in arms:
            kept[k].append(x[k])
n = len(kept[base])
print(f"kept {n} of {len(runs)} rounds (MHz within {a.mhz_tol:.0%})")
if not n:
    raise SystemExit(1)
for k in arms:
    v = kept[k]
    med = lambda key: st.median([t[key] for t in v])
    extra = "  ".join(f"{c}/frame {med(c):.1f}" for c in a.count)
    print(f"{k}: busy {med('busy'):.3f} ms  span {med('span'):.3f} ms  cpu {med('cpu'):.3f} ms  "
          f"MHz {med('mhz'):.0f}  Mcyc {med('mcyc'):.2f}  {extra}")
q = lambda v: (st.median(v), sorted(v)[len(v) // 4], sorted(v)[(3 * len(v)) // 4])
for k in arms:
    if k == base:
        continue
    for key in ("busy", "span", "mcyc"):
        dv = [(kept[k][i][key] / kept[base][i][key] - 1) * 100 for i in range(n)]
        m, lo, hi = q(dv)
        print(f"{k} vs {base} paired {key}: {m:+.2f}% [IQR {lo:+.2f}, {hi:+.2f}]")
