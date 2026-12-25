#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""ab-verdict.py <log or results>...: is the difference between two settings real?

Reads, in any mix (several files are pooled, each file's blocks are only compared with each other):
  - a game's log with the `m4dx ab:` lines of M4DX_AB (src/unix/src/ab.rs): two settings inside one launch, in blocks;
  - results.md of the live drivers (hb6.sh, live10.sh): one line per run, `s03-V`;
  - .out files of the UE drivers: `... measured: arm=S ... app fps=67.0 p50=... p99=...`.
A run counts as a block, so older series get the same verdicts.

For each metric it prints the two values, the difference in %, its 95 % interval and one of:
  REAL              the interval leaves out 0
  no difference     the whole interval lies within +-want (--want, default 1 %)
  UNDECIDED         neither; `needs ~N more blocks` (of both settings together) to see a difference of `want` 4 times
                    out of 5
Arms with the same setting are an A/A check: it must not come out REAL. If it does, the noise is not what the
interval assumes and the other verdicts of that log are worth nothing.

How: blocks that are neighbours in time (M4DX_AB's groups, each setting once) are compared with each other only, on
logarithms, so slow drift (heat, a scene that changes) cancels; what a steady drift still leaves in a pair depends on
which setting came first and is fitted and taken out; then a 10 % trimmed mean with Yuen's interval, so that one block
with a hitch doesn't decide. One look per series: when you look again after more blocks, say how many looks you allow
yourself (--looks 4), or 5 % of nothing becomes REAL each time.

  --want 1.0        the smallest difference that matters, %
  --metric a,b      metrics to print (default: a useful set; `all`)
  --base 0          the arm the others are compared with (index or letter; default the first)
  --noise 1.15      the sd of one block or run, %, known from earlier series: without it 2 runs per arm can't tell
                    anything. Measured on the M2 Pro (fps, trimmed): Hellblade 1.15 (a 5 s block: 1.13)
  --json            one JSON object instead of text
  --self-test       made-up series with known differences: checks the verdicts themselves
Exit code: 0 a verdict was printed, 2 nothing to compare, 3 the self-test failed.
"""
import argparse
import functools
import json
import math
import random
import re
import sys

ALPHA = 0.05
POWER = 0.80
KNOWN = 20
TRIM = 10  # one block in this many left out at each end
DEFAULT = ["ft", "p99", "gpu", "mcyc", "submit_cpu", "layer", "app_cpu", "fps", "still fps", "walk fps", "app fps", "Mcycles/frame", "busy ms/frame"]
UNIT = {"mcyc": "Mcycles", "Mcycles/frame": "Mcycles", "commits": "", "encoders": "", "barriers": "", "slow": "", "mhz": "MHz"}


# ---- Student's t (no numpy or scipy on the bench Macs' system Python) ---------------------------

def _betacf(a, b, x):
    c, d = 1.0, 1.0 - (a + b) * x / (a + 1)
    d = 1.0 / (d if abs(d) > 1e-300 else 1e-300)
    h = d
    for m in range(1, 300):
        for num in (m * (b - m) * x / ((a + 2 * m - 1) * (a + 2 * m)), -(a + m) * (a + b + m) * x / ((a + 2 * m) * (a + 2 * m + 1))):
            d = 1.0 + num * d
            d = 1.0 / (d if abs(d) > 1e-300 else 1e-300)
            c = 1.0 + num / c
            c = c if abs(c) > 1e-300 else 1e-300
            h *= d * c
        if abs(d * c - 1.0) < 1e-12:
            break
    return h


def _betai(a, b, x):
    if x <= 0 or x >= 1:
        return 0.0 if x <= 0 else 1.0
    f = math.exp(math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b) + a * math.log(x) + b * math.log(1 - x))
    return f * _betacf(a, b, x) / a if x < (a + 1) / (a + b + 2) else 1 - f * _betacf(b, a, 1 - x) / b


def t_p(t, df):
    """Two-sided p value."""
    return _betai(df / 2, 0.5, df / (df + t * t))


@functools.lru_cache(maxsize=None)
def t_q(p, df):
    """The value a t variable stays below with probability p (p > 0.5)."""
    lo, hi = 0.0, 1000.0
    for _ in range(80):
        m = (lo + hi) / 2
        lo, hi = (m, hi) if 1 - t_p(m, df) / 2 < p else (lo, m)
    return hi


# ---- reading ------------------------------------------------------------------------------------

class Series:
    """The blocks of one log, in time order: (group, position in the series, arm, metrics)."""

    def __init__(self, name):
        self.name, self.blocks, self.sets, self.kind = name, [], {}, "blocks"


def number(s):
    s = s.strip().rstrip("%").replace(",", ".")
    try:
        return float(s)
    except ValueError:
        return None


def read(path):
    text = open(path, errors="replace").read()
    s = Series(path)
    for m in re.finditer(r"m4dx ab: (block=.*)", text):
        kv = dict(p.split("=", 1) for p in m[1].split() if "=" in p)
        try:
            arm, k, g = int(kv["arm"]), int(kv["block"]), int(kv["group"])
        except (KeyError, ValueError):
            continue
        s.sets[arm] = kv.get("set", str(arm))
        s.blocks.append((g, k, arm, {x: number(v) for x, v in kv.items() if x not in ("block", "group", "arm", "set", "t") and number(v) is not None}))
    if s.blocks:
        return s
    s.kind = "runs"
    runs, head = {}, None
    for l in text.splitlines():
        c = [x.strip() for x in l.strip().strip("|").split("|")]
        if l.startswith("| run |"):
            head = c
        elif not l.startswith("|"):
            head = None
        m = re.match(r"s(\d+)-(\w+)$", c[0]) if l.startswith("|") else None
        if head and m:
            vals = {}
            for h, v in zip(head[1:], c[1:]):
                hs, vs = h.split(" / "), v.split(" / ")
                if len(hs) == len(vs) == 2 and hs[0].split()[-1:] == ["p50"]:
                    base = hs[0].rsplit("p50", 1)[0].strip()
                    base = f"{base} " if base else ""
                    hs = [f"{base}p50", f"{base}{hs[1]}"]
                for h1, v1 in zip(hs, vs) if len(hs) == len(vs) else [(h, v)]:
                    # A header that comes twice (still, then walking) keeps both.
                    h1 = f"walk {h1}" if h1 in vals else h1
                    if number(v1) is not None:
                        vals[h1] = number(v1)
            runs.setdefault(int(m[1]), (m[2], vals))
        m = re.search(r"\bs(\d+)-(\w+) (measured): .*?app (fps=.*)", l)
        if m:
            vals = {("app fps" if k == "fps" else k): number(v) for k, v in re.findall(r"([\w%.]+)=([\d.,]+)", m[4])}
            runs[len(runs) + 1] = (m[2], {k: v for k, v in vals.items() if v is not None})
    seen = {}
    for i, n in enumerate(sorted(runs)):
        arm, vals = runs[n]
        g = seen[arm] = seen.get(arm, -1) + 1
        s.sets[arm] = arm
        s.blocks.append((g, i, arm, vals))
    return s


# ---- the comparison -----------------------------------------------------------------------------

def pairs(series, metric, arm, control):
    """Per group: ln(arm) - mean ln(control arms), how much later the arm's block came, and the two values."""
    out = []
    groups = {}
    for g, k, a, v in series.blocks:
        if v.get(metric) is not None and v[metric] > 0:
            groups.setdefault(g, {})[a] = (k, v[metric])
    for g in sorted(groups):
        b = groups[g]
        if arm in b and all(c in b for c in control):
            n = len(control)
            base = sum(math.log(b[c][1]) for c in control) / n
            out.append((math.log(b[arm][1]) - base, b[arm][0] - sum(b[c][0] for c in control) / n, math.exp(base), b[arm][1]))
    return out


def analyse(sets_of_pairs, want, looks=1, noise=None):
    """`sets_of_pairs`: one list of pairs per log. `noise`: the known sd of one pair, %. Returns None with fewer than
    2 pairs."""
    d, params = [], 1
    for p in sets_of_pairs:
        x = [q[1] for q in p]
        y = [q[0] for q in p]
        mx = sum(x) / len(x) if x else 0
        sxx = sum((v - mx) ** 2 for v in x)
        if len(p) >= 6 and sxx > 0:
            my = sum(y) / len(y)
            slope = sum((a - mx) * (b - my) for a, b in zip(x, y)) / sxx
            y = [b - slope * a for a, b in zip(x, y)]
            params += 1
        d += y
    n = len(d)
    if n < 2:
        return None
    d.sort()
    g = n // TRIM
    df = n - 2 * g - params
    if df < 1:
        g, df = 0, max(1, n - params)
    kept = d[g : n - g]
    mean = sum(kept) / len(kept)
    w = [min(max(v, d[g]), d[n - 1 - g]) for v in d]
    mw = sum(w) / n
    sw = math.sqrt(sum((v - mw) ** 2 for v in w) / (n - 1) * (n - 1) / max(1, n - params))
    if noise:  # known from earlier series: counts as much as KNOWN pairs of this one
        sw = math.sqrt((KNOWN * (noise / 100) ** 2 * (1 - 2 * g / n) ** 2 + df * sw * sw) / (KNOWN + df))
        df += KNOWN
    se = sw / ((1 - 2 * g / n) * math.sqrt(n))
    q = t_q(1 - ALPHA / looks / 2, df)
    lo, hi, est = (100 * (math.exp(v) - 1) for v in (mean - q * se, mean + q * se, mean))
    r = {"pairs": n, "diff": est, "lo": lo, "hi": hi, "p": t_p(mean / se, df) if se > 0 else (0.0 if mean else 1.0), "sd": 100 * se * math.sqrt(n), "more": 0}
    if lo > 0 or hi < 0:
        r["verdict"] = "REAL"
    elif -want <= lo and hi <= want:
        r["verdict"] = "no difference"
    else:
        r["verdict"] = "UNDECIDED"
        need = n
        for _ in range(20):  # the t quantiles depend on n
            f = max(2, need - params) + (KNOWN if noise else 0)
            need = max(3, math.ceil(((t_q(1 - ALPHA / looks / 2, f) + t_q(POWER, f)) * r["sd"] / want) ** 2))
        if need <= n:  # enough for `want`, and still in between: what settles it if the estimate stays
            need = math.ceil((q * r["sd"] / max(abs(est), want - abs(est))) ** 2)
        r["more"] = max(2, need - n)
    return r


def compare(all_series, want=1.0, looks=1, base=None, metrics=None, noise=None):
    sets, kinds, arms = {}, {s.kind for s in all_series}, []
    for s in all_series:
        for _, _, a, _ in s.blocks:
            if a not in arms:
                arms.append(a)
        sets.update(s.sets)
    if not kinds & {"runs"}:
        arms.sort()
    if len(arms) < 2:
        return None
    base = arms[0] if base is None else next((a for a in arms if str(a) == str(base)), None)
    if base is None:
        return None
    same = [a for a in arms if sets[a] == sets[base]]
    names = []
    for s in all_series:
        for *_, v in s.blocks:
            names += [k for k in v if k not in names]
    wanted = names if metrics == ["all"] else [m for m in metrics or DEFAULT if m in names]
    out = []
    for arm in arms:
        if arm == base:
            continue
        aa = arm in same
        control = [base] if aa else same
        rows = {}
        for m in wanted:
            p = [pairs(s, m, arm, control) for s in all_series]
            r = analyse([q for q in p if q], want, looks, noise and noise * math.sqrt(1 + 1 / len(control)))
            if r:
                flat = [q for l in p for q in l]
                mid = lambda i: sorted(q[i] for q in flat)[len(flat) // 2]
                r["base"], r["value"] = mid(2), mid(3)
                rows[m] = r
        out.append({"arm": arm, "set": sets[arm], "base": base, "base_set": sets[base], "aa": aa, "metrics": rows})
    return {"arms": out, "blocks": sum(len(s.blocks) for s in all_series), "kind": "/".join(sorted(kinds)), "warnings": warnings(all_series, sets)}


def warnings(all_series, sets):
    out = []
    blocks = [b for s in all_series for b in s.blocks]
    p50 = [b[3]["p50"] for b in blocks if b[3].get("p50")]
    synced = sum(any(abs(v - t) < 0.06 for t in (8.333, 16.667, 25.0, 33.333)) for v in p50)
    if p50 and synced > 0.8 * len(p50):
        out.append("the median frame time sits on a multiple of the display's refresh: frame times show V-sync, not the cost of a frame")
    err = sum(b[3].get("gpu_errors", 0) for b in blocks)
    if err:
        out.append(f"{err:.0f} GPU errors during the blocks: nothing here is worth keeping")
    pso = sum(b[3].get("psos", 0) > 0 for b in blocks)
    if pso > 0.1 * len(blocks):
        out.append(f"pipelines were created in {pso} of {len(blocks)} blocks: the scene wasn't loaded yet")
    mhz = {}
    for b in blocks:
        if b[3].get("mhz"):
            mhz.setdefault(b[2], []).append(b[3]["mhz"])
    mid = {a: sorted(v)[len(v) // 2] for a, v in mhz.items()}
    if mid and max(mid.values()) > 1.02 * min(mid.values()):
        out.append("the GPU clock differs between the arms (" + ", ".join(f"{a}: {v:.0f}" for a, v in sorted(mid.items())) + " MHz): compare mcyc, not gpu")
    return out


HIGHER = re.compile(r"fps|1 ?% ?low")


def text(res, want, unit):
    out = []
    for a in res["arms"]:
        head = f"arm {a['arm']} ({a['set']}) against arm {a['base']} ({a['base_set']})" if str(a["set"]) != str(a["arm"]) else f"arm {a['arm']} against arm {a['base']}"
        out.append(head + (": the same setting, A/A check" if a["aa"] else ""))
        for m, r in a["metrics"].items():
            v = r["verdict"]
            if v == "REAL":
                v += ", " + ("better" if (r["diff"] > 0) == bool(HIGHER.search(m)) else "worse")
                v = "REAL?! the noise is larger than the interval assumes" if a["aa"] else v
            elif v == "no difference":
                v += f" above {want:g} %"
            else:
                v += f", needs ~{r['more'] * 2} more {unit}" if r["more"] < 1000 else ", far too noisy to tell"
            u = UNIT.get(m, "" if HIGHER.search(m) or "MHz" in m else "ms")
            out.append(f"  {m:14} {r['base']:9.3f} -> {r['value']:9.3f} {u:8} {r['diff']:+6.2f} %  ({r['lo']:+.2f} .. {r['hi']:+.2f})  {r['pairs']:3} pairs  {v}")
    out += [f"  ! {w}" for w in res["warnings"]]
    return "\n".join(out)


# ---- self-test ----------------------------------------------------------------------------------

def fake(rnd, n_pairs, effects, sd=0.0113, drift=0.05, wander=0.002, spikes=0.02):
    """A log as M4DX_AB would leave it: `effects` per arm, block noise `sd` (Hellblade: 1.13 %), a steady drift of
    `drift` over the whole series, a random walk of `wander` per block, and one block in 50 with a hitch in it."""
    s, arms = Series("fake"), list(range(len(effects)))
    walk, k, total = 0.0, 0, n_pairs * len(arms)
    order = []
    for g in range(n_pairs):
        order = order[::-1] if g % 2 else rnd.sample(arms, len(arms))
        for a in order:
            walk += rnd.gauss(0, wander)
            y = math.log(11.0) + effects[a] + drift * k / total + walk + rnd.gauss(0, sd) + (rnd.uniform(0.04, 0.12) if rnd.random() < spikes else 0)
            s.blocks.append((g, k, a, {"ft": math.exp(y)}))
            k += 1
    s.sets = {a: f"X:{e}" for a, e in enumerate(effects)}
    return s


def self_test():
    rnd, ok = random.Random(20261224), True

    def check(name, good, detail):
        nonlocal ok
        ok &= good
        print(f"{'ok  ' if good else 'FAIL'} {name}: {detail}")

    check("t quantiles", abs(t_q(0.975, 10) - 2.2281) < 1e-3 and abs(t_q(0.975, 2) - 4.3027) < 1e-3 and abs(t_q(0.8, 30) - 0.8538) < 1e-3, f"{t_q(0.975, 10):.4f} {t_q(0.975, 2):.4f} {t_q(0.8, 30):.4f}")
    runs = 600
    # (difference, pairs, least share of REAL, most, noise)
    for eff, n, lo, hi, kw in [
        (0.0, 22, 0, 0.075, {}),
        (0.0, 6, 0, 0.075, {}),
        (0.0, 22, 0, 0.075, {"drift": 0.0, "wander": 0.0, "spikes": 0.0}),
        (0.0, 22, 0, 0.075, {"drift": 0.30}),
        # 22 pairs: 77 % of the series see 1 % on Hellblade's plain block noise, 67 % with the hitches (1500 series each).
        (0.01, 22, 0.70, 1, {"spikes": 0.0}),
        (0.01, 22, 0.60, 1, {}),
        (0.01, 40, 0.90, 1, {}),
        (0.03, 6, 0.85, 1, {"spikes": 0.0}),
        (0.03, 12, 0.97, 1, {}),
    ]:
        real = cover = wrong = 0
        for _ in range(runs):
            r = analyse([pairs(fake(rnd, n, (0.0, eff), **kw), "ft", 1, [0])], 1.0)
            t = 100 * (math.exp(eff) - 1)
            real += r["verdict"] == "REAL"
            cover += r["lo"] <= t <= r["hi"]
            wrong += r["verdict"] == "no difference" and eff >= 0.02
        check(f"{100 * eff:.0f} % with {n} pairs {kw or ''}", lo <= real / runs <= hi and cover / runs >= 0.925 and wrong == 0, f"REAL in {100 * real / runs:.1f} % of {runs} series, interval holds the true value in {100 * cover / runs:.1f} %")
    hit = [sum(analyse([pairs(fake(rnd, 2, (0.0, e), spikes=0.0), "ft", 1, [0])], 1.0, 1, 1.13 * math.sqrt(2))["verdict"] == "REAL" for _ in range(runs)) / runs for e in (0.0, 0.05)]
    check("2 runs per arm with known noise", hit[0] <= 0.075 and hit[1] >= 0.90, f"0 % is REAL in {100 * hit[0]:.1f} %, 5 % in {100 * hit[1]:.1f} %")
    # The number of blocks it asks for does what it says: 1 % seen in about 4 of 5 series.
    asked = []
    for _ in range(300):
        r = analyse([pairs(fake(rnd, 8, (0.0, 0.0), spikes=0.0), "ft", 1, [0])], 1.0)
        asked.append(r["pairs"] + r["more"])
    n = sorted(asked)[len(asked) // 2]
    real = sum(analyse([pairs(fake(rnd, n, (0.0, 0.01), spikes=0.0), "ft", 1, [0])], 1.0)["verdict"] == "REAL" for _ in range(runs)) / runs
    check("blocks asked for", 0.70 <= real <= 0.95, f"after 8 pairs it wants {n}; with those 1 % is REAL in {100 * real:.0f} %")
    # Three arms, two the same: the check stays quiet, the third arm is found, both controls are used.
    c = compare([fake(rnd, 30, (0.0, 0.0, 0.02))], 1.0)
    # (fake() names arms by their effect, so arms 0 and 1 have the same setting)
    check("A/A next to the real one", [a["aa"] for a in c["arms"]] == [True, False] and c["arms"][1]["metrics"]["ft"]["verdict"] == "REAL", ", ".join(f"{a['metrics']['ft']['diff']:+.2f} % {a['metrics']['ft']['verdict']}" for a in c["arms"]))
    # Reading the lines ab.rs writes, and the drivers' tables.
    import os
    import tempfile

    with tempfile.TemporaryDirectory() as d:
        p = os.path.join(d, "a.log")
        with open(p, "w") as f:
            f.write("m4dx ab: start arms=2 0=X:0 1=X:1 block=5000ms drop=1000ms seed=1\n")
            for g, k, a, v in fake(rnd, 24, (0.0, 0.03)).blocks:
                f.write(f"noise\nm4dx ab: block={k} group={g} arm={a} set=X:{a} t=1.0 ms=5000 frames=450 ft={v['ft']:.4f} p50=11.0 mhz=1398 mcyc=12.5\n")
        s = read(p)
        r = compare([s], 1.0)["arms"][0]["metrics"]
        check("log", len(s.blocks) == 48 and r["ft"]["verdict"] == "REAL" and r["mcyc"]["verdict"] == "no difference", f"{len(s.blocks)} blocks, ft {r['ft']['diff']:+.2f} %")
        p = os.path.join(d, "results.md")
        with open(p, "w") as f:
            f.write("| run | src | still fps | p50 / p99 ms | walk fps | p50 / p99 ms |\n|---|---|---|---|---|---|\n")
            for i, (a, v) in enumerate([("P", 90.0), ("U", 80.1), ("U", 80.0), ("P", 90.2), ("P", 90.1), ("U", 79.9)]):
                f.write(f"| s{i + 1:02}-{a} | H | {v} | 11.1 / 15.0 | {v + 1} | 11.0 / 16.0 |\n")
        s = read(p)
        r = compare([s], 1.0)["arms"][0]["metrics"]["still fps"]
        check("results.md", len(s.blocks) == 6 and s.blocks[0][3]["walk p99 ms"] == 16.0 and r["verdict"] == "REAL" and r["diff"] < -10, f"{r['diff']:+.2f} %")
    return ok


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="*")
    ap.add_argument("--want", type=float, default=1.0)
    ap.add_argument("--metric")
    ap.add_argument("--base")
    ap.add_argument("--looks", type=int, default=1)
    ap.add_argument("--noise", type=float)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    if a.self_test:
        sys.exit(0 if self_test() else 3)
    series = [s for s in map(read, a.files) if s.blocks]
    res = compare(series, a.want, max(1, a.looks), a.base, a.metric and a.metric.split(","), a.noise) if series else None
    if not res or not any(x["metrics"] for x in res["arms"]):
        print("nothing to compare: no `m4dx ab:` blocks, run table or `measured:` lines with two arms", file=sys.stderr)
        sys.exit(2)
    if a.json:
        print(json.dumps(res))
        return
    print(f"{res['blocks']} {res['kind']} in {len(series)} file{'s' * (len(series) != 1)}")
    print(text(res, a.want, res["kind"]))


if __name__ == "__main__":
    main()
