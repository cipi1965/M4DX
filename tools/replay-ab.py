#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Compare two M4DX builds, or two settings, on recorded game frames, without starting a game (research/replay.md).

  tools/replay-ab.py -c hellblade,hzd -b "M4DX_RT_COMPRESS=0"            this tree, default against one setting
  tools/replay-ab.py -c all -a wt-main -b wt-mybranch                    two build trees
  tools/replay-ab.py -c hzd -a wt-main -b "wt-mybranch M4DX_FOO=1" --rounds 6
  tools/replay-ab.py -c all                                              the same against itself (A/A: must say "same")
  tools/replay-ab.py -c all -b wt-mybranch --cpu-only                    encode work only: no GPU work, no GPU lock
  tools/replay-ab.py -c hellblade -b wt-mybranch --psos 400              also: create 400 of the game's pipelines, cold caches

An arm is "[TREE] [VAR=VALUE ...]": TREE is a built worktree (path, or a name next to the capture folder); without one
it is this tree. Both trees need the replayer of 2026-12-24 or later (m4dx-replay --loops). -c names captures in
$M4DX_CAPTURES (default out/m3vm4/captures of the main checkout), or gives paths; "all" = every one there.

What runs, per capture: one pass per arm that writes the pictures (A twice: the noise of the pictures themselves), then
timing runs in the order A B B A A B B A ..., each repeating the recorded frames until it has --seconds of GPU work. The first
pass of a run creates the pipelines and isn't counted. GPU runs go through $M4DX_WITHGPU (default: out/m3vm4/withgpu) in
pieces of at most --hold seconds. The first GPU error stops everything.

GPU busy ms = union of the command buffers' GPU intervals of one frame; Mcycles = that x the GPU clock during the run, the number to trust
when the clock moves. CPU: instructions and cycles of the whole process per frame (all threads, the replayer's own work
included, the same in both arms); bridge ms = time inside unix calls. Verdicts are from the 95 % confidence interval of
the per-pair differences. Exit code: 0 same or faster, 1 slower or other pictures, 2 error, 3 undecided.
"""
import argparse, csv, json, math, os, re, shutil, statistics as st, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
TREE = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(HERE, "replay"))
T95 = [0, 12.71, 4.30, 3.18, 2.78, 2.57, 2.45, 2.36, 2.31, 2.26, 2.23, 2.20, 2.18, 2.16, 2.14, 2.13, 2.12, 2.11, 2.10, 2.09, 2.09]
BIN = "src/unix/target/x86_64-apple-darwin/release/m4dx-replay"
ERR = re.compile(r"m4dx: GPU error|GPU fault|page fault|fence value never reached|panicked at")


def find_m3():
    """out/m3vm4 of the main checkout, from this worktree (.../out/m3vm4/<worktree>) or $M4DX_M3."""
    for d in (os.environ.get("M4DX_M3"), os.path.dirname(TREE), os.path.join(TREE, "out", "m3vm4"), os.path.expanduser("~/Developer/M4DX/out/m3vm4")):
        if d and os.path.isdir(d) and (os.path.isdir(os.path.join(d, "captures")) or os.path.exists(os.path.join(d, "withgpu"))):
            return d
    return None


M3 = find_m3()


class Arm:
    def __init__(self, name, spec):
        self.name, self.spec, self.env, tree = name, spec, {}, TREE
        for w in spec.split():
            if re.match(r"[A-Za-z_][A-Za-z0-9_]*=", w):
                k, v = w.split("=", 1)
                self.env[k] = v
            else:
                tree = w if os.path.isdir(w) else os.path.join(M3 or "", w)
        self.tree = os.path.abspath(tree)
        self.bin = os.path.join(self.tree, BIN)
        if not os.access(self.bin, os.X_OK):
            sys.exit(f"arm {name}: {self.bin} is missing: build that tree (tools/build.sh)")
        r = subprocess.run([self.bin], capture_output=True, text=True)
        if "--loops" not in r.stderr:
            sys.exit(f"arm {name}: {self.tree} has an older m4dx-replay (no --loops): merge the branch that added tools/replay-ab.py")

    def label(self):
        return " ".join([os.path.basename(self.tree)] + [f"{k}={v}" for k, v in self.env.items()])


def base_env(arm, work):
    e = {k: v for k, v in os.environ.items() if not k.startswith("M4DX_") or k in ("M4DX_MSC_PATH", "M4DX_DXILCONV_PATH", "M4DX_SHADER_CACHE")}
    msc = os.path.join(M3 or "", "msc-4.0b3/lib/libmetalirconverter.dylib")
    if "M4DX_MSC_PATH" not in e and os.path.exists(msc):
        e["M4DX_MSC_PATH"] = msc
    e.update(M4DX_STATS="1", M4DX_STATS_GPUFREQ="1", M4DX_RT_COMPRESS_PROFILE=os.path.join(work, f"{arm.name}.rtc.txt"))
    e.update(arm.env)
    return e


# ------------------------------------------------------------------------------------------------ running

def worker(plan_file, hold):
    """Runs the plan's jobs one after another until `hold` seconds have passed. Holds the GPU lock if started by withgpu."""
    plan = json.load(open(plan_file))
    t0, longest = time.time(), 0.0
    for j in plan["jobs"]:
        if j.get("done"):
            continue
        est = max(longest, 5.0)
        if longest and time.time() - t0 + est * 1.3 > hold:
            break
        t = time.time()
        with open(j["log"], "wb") as f:
            try:
                rc = subprocess.run(j["cmd"], env=j["env"], stdout=f, stderr=f, timeout=j["timeout"]).returncode
            except subprocess.TimeoutExpired:
                rc = 124
        dt = time.time() - t
        longest = max(longest, dt)
        text = open(j["log"], errors="replace").read()
        bad = ERR.search(text)
        j.update(done=True, rc=rc, secs=round(dt, 1), error=bad.group(0) if bad else None)
        json.dump(plan, open(plan_file + ".tmp", "w"))
        os.replace(plan_file + ".tmp", plan_file)
        if rc or bad:
            break


def run_jobs(jobs, work, a, name):
    plan_file = os.path.join(work, "plan.json")
    json.dump({"jobs": jobs}, open(plan_file, "w"))
    me = [sys.executable, "-I", os.path.abspath(__file__), "--worker", plan_file, "--hold", str(a.hold)]
    lock = os.environ.get("M4DX_WITHGPU", os.path.join(M3 or "", "withgpu"))
    use_lock = not a.cpu_only and os.path.exists(lock)
    while True:
        subprocess.run(([lock, f"replay-ab-{name}", str(a.hold + 60)] if use_lock else []) + me, stderr=subprocess.DEVNULL if use_lock else None)
        done = json.load(open(plan_file))["jobs"]
        for j in done:
            if j.get("done") and (j["rc"] or j["error"]):
                tail = open(j["log"], errors="replace").read().strip().splitlines()[-6:]
                sys.exit(f"STOPPED: {j['log']}: exit {j['rc']}, {j['error'] or 'no GPU error line'}\n  " + "\n  ".join(tail))
        if all(j.get("done") for j in done):
            return done
        if not a.quiet:
            print(f"  ... {sum(1 for j in done if j.get('done'))}/{len(done)} runs", file=sys.stderr, flush=True)


# ------------------------------------------------------------------------------------------------ results

def read_run(out, log, cpu_only):
    rows = [r for r in csv.DictReader(open(os.path.join(out, "frames.csv")))]
    s = json.load(open(os.path.join(out, "summary.json")))
    warm = [r for r in rows if int(r["loop"]) >= 1]
    per = {}
    n = s["frames"] // s["loops"]
    for r in warm:
        per.setdefault(int(r["frame"]) % n, []).append(r)
    # Median over the passes for each recorded frame, then the mean frame.
    f = lambda key: st.mean(st.median(float(x[key]) for x in v) for v in per.values())
    text = open(log, errors="replace").read()
    lines = [l for l in text[max(text.find("m4dx-replay: warm from"), 0):].splitlines() if l.startswith("m4dx stats:")]
    counts, ms = {}, {}
    num = den = 0.0
    for l in lines:
        for m in re.finditer(r" \| ([a-z_]+) n=(\d+)(?: ms=([\d.]+))?", l):
            counts[m[1]] = counts.get(m[1], 0) + int(m[2])
            ms[m[1]] = ms.get(m[1], 0) + float(m[3] or 0)
        m, w = re.search(r"gpu_clock mhz=(\d+) active=(\d+)%", l), re.search(r"window=(\d+)ms", l)
        if m and w:
            weight = float(w[1]) * float(m[2])
            num, den = num + float(m[1]) * weight, den + weight
    k = max(len(warm), 1)
    r = {"bridge_ms": f("bridge_ms"), "encode_ms": f("encode_ms"), "minstr": s["warm"]["minstructions_per_frame"],
         "cpu_mcyc": s["warm"]["cpu_mcycles_per_frame"], "cpu_ms": s["warm"]["cpu_ms_per_frame"],
         "counts": {c: v / k for c, v in counts.items()}, "summary": s}
    if not cpu_only:
        r["gpu_ms"] = f("gpu_busy_ms")
        r["mhz"] = num / den if den else None
        r["mcyc"] = r["gpu_ms"] * r["mhz"] / 1000 if den else None
    return r


def compare_pairs(a, b, key):
    """Per-pair difference in % of B against A: mean, half width of the 95 % interval."""
    d = [100 * (y[key] - x[key]) / x[key] for x, y in zip(a, b) if x.get(key) and y.get(key)]
    if not d:
        return None
    m = st.mean(d)
    ci = T95[min(len(d) - 1, 20)] * st.stdev(d) / math.sqrt(len(d)) if len(d) > 1 else float("inf")
    return m, ci


def verdict(m, ci, floor):
    if abs(m) > ci and abs(m) >= floor:
        return "SLOWER" if m > 0 else "FASTER"
    if abs(m) + ci <= max(2 * floor, 1.0):
        return "same"
    return "undecided"


def picture_diff(x, y, tol):
    """(frames compared, worst share of changed pixels %, largest difference, worst frame)"""
    import numpy as np
    from compare import frames, read_png
    fx, fy = frames(x), frames(y)
    if fx != fy or not fx:
        return len(fx), 100.0, 255, f"{len(fx)} against {len(fy)} frames"
    share, big, worst = 0.0, 0, fx[0]
    for f in fx:
        p, q = read_png(os.path.join(x, f)), read_png(os.path.join(y, f))
        if p.shape != q.shape:
            return len(fx), 100.0, 255, f"{f}: other size"
        d = np.abs(p - q).max(axis=2)
        s = 100.0 * np.count_nonzero(d > tol) / d.size
        big = max(big, int(d.max()))
        if s > share:
            share, worst = s, f
    return len(fx), share, big, worst


def fmt(v, digits=2):
    return "-" if v is None else f"{v:.{digits}f}"


def one_capture(cap, arms, a, root):
    name = os.path.basename(cap.rstrip("/"))
    work = os.path.join(root, name)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    jobs = []

    def job(arm, tag, args, timeout=110):
        out = os.path.join(work, tag)
        jobs.append(dict(arm=arm.name, tag=tag, out=out, log=out + ".log", cmd=[arm.bin, cap, out] + args, env=base_env(arm, work), timeout=timeout))
        return jobs[-1]

    A, B = arms
    extra = ["--cpu-only"] if a.cpu_only else []
    if a.layout:
        extra += ["--layout", a.layout]
    learn = any(k in x.env for x in arms for k in ("M4DX_RT_COMPRESS",)) or a.layout == "natural"
    if a.cpu_only:
        job(A, "warmA", extra + ["--no-images"]), job(B, "warmB", extra + ["--no-images"])
    else:
        if learn:  # the compression profile is learned in one run and used from the next
            job(A, "learnA", extra + ["--no-images"]), job(B, "learnB", extra + ["--no-images"])
        job(A, "imgA", extra), job(B, "imgB", extra), job(A, "imgA2", extra)
    t0 = time.time()
    run_jobs(jobs, work, a, name)
    # How many passes: from the first run's GPU (or CPU) time per frame.
    first = jobs[0]["out"]
    rows = list(csv.DictReader(open(os.path.join(first, "frames.csv"))))
    per_pass = sum(max(float(r["gpu_busy_ms"]), float(r["cpu_ms"])) for r in rows) / 1e3
    loops = a.loops or max(3, min(400, math.ceil(a.seconds / max(per_pass, 1e-3))) + 1)
    done = jobs
    jobs = []
    order = "".join("ABBA" if i % 2 == 0 else "BAAB" for i in range((a.rounds + 1) // 2))[: 2 * a.rounds]
    n = {"A": 0, "B": 0}
    for o in order:
        n[o] += 1
        job(A if o == "A" else B, f"t{o}{n[o]}", extra + ["--no-images", "--loops", str(loops)])
    done += run_jobs(jobs, work, a, name)
    ra, rb = ([read_run(j["out"], j["log"], a.cpu_only) for j in done if j["tag"].startswith("t" + k)] for k in "AB")

    print(f"\n== {name}: {rows and len(rows)} frames x {loops - 1} passes x {a.rounds} runs per arm, {time.time() - t0:.0f} s")
    keys = [("gpu_ms", "GPU busy ms/frame", 3), ("mcyc", "GPU Mcycles/frame", 3)] if not a.cpu_only else []
    keys += [("minstr", "CPU Minstructions/frame", 2), ("cpu_mcyc", "CPU Mcycles/frame", 2), ("bridge_ms", "bridge ms/frame", 3), ("encode_ms", "encode-at-Close ms/frame", 3)]
    res = {"capture": cap, "a": A.label(), "b": B.label(), "metrics": {}}
    main = {}
    for k, label, digits in keys:
        c = compare_pairs(ra, rb, k)
        if not c:
            continue
        floor = a.floor if k in ("gpu_ms", "mcyc", "minstr", "cpu_mcyc") else 2 * a.floor
        v = verdict(*c, floor)
        main[k] = v
        ma, mb = st.mean(x[k] for x in ra), st.mean(x[k] for x in rb)
        res["metrics"][k] = dict(a=ma, b=mb, delta_pct=c[0], ci95_pct=c[1], verdict=v)
        print(f"  {label:<26} A {ma:9.{digits}f}  B {mb:9.{digits}f}   {c[0]:+6.2f} % +- {c[1]:.2f}   {v}")
    if not a.cpu_only:
        mh = [st.mean(x["mhz"] for x in r) if all(x["mhz"] for x in r) else None for r in (ra, rb)]
        print(f"  {'GPU clock MHz':<26} A {fmt(mh[0], 0):>9}  B {fmt(mh[1], 0):>9}")
        res["mhz"] = mh
    ca, cb = ({k: st.mean(x["counts"].get(k, 0) for x in r) for k in {k for x in r for k in x["counts"]}} for r in (ra, rb))
    show = ["encoders", "commits", "barriers", "dontcare_load", "dontcare_store"]
    diff = [k for k in sorted(set(ca) | set(cb)) if k not in show and abs(ca.get(k, 0) - cb.get(k, 0)) > max(0.02 * max(ca.get(k, 0), cb.get(k, 0)), 0.05)]
    print("  per frame: " + ", ".join(f"{k} {ca.get(k, 0):.1f}" + ("" if abs(ca.get(k, 0) - cb.get(k, 0)) < 0.05 else f" -> {cb.get(k, 0):.1f}") for k in show if ca.get(k) or cb.get(k)))
    if diff:
        print("  also differs: " + ", ".join(f"{k} {ca.get(k, 0):.1f} -> {cb.get(k, 0):.1f}" for k in diff[:12]))
    res["counts"] = {k: [ca.get(k, 0), cb.get(k, 0)] for k in sorted(set(ca) | set(cb))}
    s = [x[0]["summary"] for x in (ra, rb)]
    print(f"  pipelines on first use: A {s[0]['pipelines_on_first_use']} in {s[0]['pipeline_secs']:.2f} s, B {s[1]['pipelines_on_first_use']} in {s[1]['pipeline_secs']:.2f} s (caches warm)")
    issues = {k: s[1][k] for k in ("unknown_handles", "unknown_gpu_addresses", "indirect_with_root_patches", "failed_calls") if s[1][k] or s[0][k]}
    if issues or s[0]["textures_relaid"] or s[1]["textures_relaid"]:
        print(f"  replay notes: {issues or 'none'}; textures with another layout than the capture: A {s[0]['textures_relaid']}, B {s[1]['textures_relaid']}")
    same_pictures = True
    if not a.cpu_only:
        noise = picture_diff(os.path.join(work, "imgA"), os.path.join(work, "imgA2"), a.tol)
        change = picture_diff(os.path.join(work, "imgA"), os.path.join(work, "imgB"), a.tol)
        live = picture_diff(os.path.join(cap, "live"), os.path.join(work, "imgA"), a.tol) if os.path.isdir(os.path.join(cap, "live")) else None
        limit = max(a.max_changed, 3 * noise[1])
        same_pictures = change[1] <= limit
        print(f"  pictures (> {a.tol}/255 in a channel): B against A {change[1]:.4f} % of the worst frame, max {change[2]} ({change[3]}); A against itself {noise[1]:.4f} %, max {noise[2]}: "
              + ("same" if same_pictures else "PICTURES DIFFER"))
        if live:
            print(f"  A against the game's own frames: {live[1]:.4f} %, max {live[2]} ({live[3]})")
        res["pictures"] = dict(changed_pct=change[1], max=change[2], worst=change[3], noise_pct=noise[1], live_pct=live and live[1], same=same_pictures)
        if not same_pictures:
            print(f"    look at {work}/imgA/{change[3]} and {work}/imgB/{change[3]}")
    if a.psos:
        res["psos"] = pso_bench(cap, arms, a, work, name)
    key = "minstr" if a.cpu_only else "mcyc" if "mcyc" in main else "gpu_ms"
    res["verdict"] = "pictures differ" if not same_pictures else main.get(key, "undecided")
    print(f"  VERDICT {name}: {res['verdict']} ({key} {res['metrics'][key]['delta_pct']:+.2f} % +- {res['metrics'][key]['ci95_pct']:.2f})")
    json.dump(res, open(os.path.join(work, "result.json"), "w"), indent=1, default=lambda v: v.item())   # numpy scalars
    if not a.keep:
        for j in done:
            if same_pictures or not j["tag"].startswith("img"):
                shutil.rmtree(j["out"], ignore_errors=True)
    return res


def pso_bench(cap, arms, a, work, name):
    """Creates the same pipelines in both arms with cold caches: own MSC cache folder, and a copy of the replayer under a new
    name, because Metal keeps one compile cache per program."""
    cache_root = subprocess.run(["getconf", "DARWIN_USER_CACHE_DIR"], capture_output=True, text=True).stdout.strip()
    out = {"A": [], "B": []}
    jobs, tmp = [], []
    for i, o in enumerate("ABBA" if a.rounds > 1 else "AB"):
        arm = arms["AB".index(o)]
        tag = f"pso{o}{i}"
        exe = os.path.join(work, f"m4dxreplay-{os.getpid()}-{i}")
        shutil.copy2(arm.bin, exe)
        env = base_env(arm, work)
        env.update(M4DX_SHADER_CACHE=os.path.join(work, tag + ".cache"), M4DX_MSC_CACHE=os.path.join(work, tag + ".cache"))
        tmp += [exe, env["M4DX_SHADER_CACHE"], os.path.join(cache_root, os.path.basename(exe))]
        jobs.append(dict(arm=o, tag=tag, out=os.path.join(work, tag), log=os.path.join(work, tag + ".log"), env=env, timeout=110,
                         cmd=[exe, cap, os.path.join(work, tag), "--no-images", "--pso-bench", f"{a.pso_threads}:{a.psos}"]))
    done = run_jobs(jobs, work, a, name)
    for j in done:
        m = re.search(r"pipelines=(\d+) failed=(\d+) wall_s=([\d.]+)", open(j["log"], errors="replace").read())
        if m:
            out[j["arm"]].append((float(m[3]), int(m[1]), int(m[2])))
    for t in tmp:
        shutil.rmtree(t, ignore_errors=True) if os.path.isdir(t) else os.path.exists(t) and os.remove(t)
    if out["A"] and out["B"]:
        ma, mb = (st.mean(x[0] for x in out[k]) for k in "AB")
        print(f"  creating {out['A'][0][1]} pipelines on {a.pso_threads} threads, cold caches: A {ma:.2f} s, B {mb:.2f} s ({100 * (mb - ma) / ma:+.1f} %); runs A {[x[0] for x in out['A']]} B {[x[0] for x in out['B']]}"
              + (f"; FAILED A {out['A'][0][2]} B {out['B'][0][2]}" if out["A"][0][2] or out["B"][0][2] else ""))
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("-c", "--captures", default="all")
    ap.add_argument("-a", default="", metavar="ARM", help='"[TREE] [VAR=VALUE ...]" (default: this tree)')
    ap.add_argument("-b", default="", metavar="ARM", help="the same for B")
    ap.add_argument("--rounds", type=int, default=4, help="timing runs per arm (default 4)")
    ap.add_argument("--seconds", type=float, default=2.5, help="GPU work per timing run (default 2.5 s)")
    ap.add_argument("--loops", type=int, help="passes per timing run instead of --seconds")
    ap.add_argument("--cpu-only", action="store_true")
    ap.add_argument("--psos", type=int, default=0, metavar="N", help="also time creating N pipelines with cold caches")
    ap.add_argument("--pso-threads", type=int, default=4)
    ap.add_argument("--layout", choices=["captured", "natural"], help="texture layouts (m4dx-replay --layout); natural when a build changes them")
    ap.add_argument("--tol", type=int, default=8)
    ap.add_argument("--max-changed", type=float, default=0.02, help="%% of pixels that may differ (or 3 x A's own noise)")
    ap.add_argument("--floor", type=float, default=0.5, help="smallest difference in %% worth calling (default 0.5)")
    ap.add_argument("--hold", type=int, default=100, help="longest time in seconds to keep the GPU lock")
    ap.add_argument("--out", default=os.path.join(M3 or TREE, "replay-ab-out"))
    ap.add_argument("--keep", action="store_true", help="keep the runs' files")
    ap.add_argument("--quiet", action="store_true")
    ap.add_argument("--worker", help=argparse.SUPPRESS)
    a = ap.parse_args()
    if a.worker:
        return worker(a.worker, a.hold)
    root = os.environ.get("M4DX_CAPTURES", os.path.join(M3 or "", "captures"))
    has = lambda d: any(os.path.exists(os.path.join(d, f)) for f in ("capture.bin", "capture.binz"))
    caps = sorted(os.path.join(root, d) for d in os.listdir(root) if has(os.path.join(root, d))) if a.captures == "all" else [c if has(c) else os.path.join(root, c) for c in a.captures.split(",")]
    for c in caps:
        if not has(c):
            sys.exit(f"no capture in {c}")
    arms = [Arm("A", a.a), Arm("B", a.b)]
    hw = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
    osv = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
    print(f"A: {arms[0].label()}\nB: {arms[1].label()}\n{hw}, macOS {osv}, {time.strftime('%F %T')}" + (", CPU only" if a.cpu_only else ""))
    out = os.path.join(a.out, time.strftime("%Y%m%d-%H%M%S"))
    results = [one_capture(os.path.abspath(c), arms, a, out) for c in caps]
    print("\n" + "\n".join(f"{os.path.basename(r['capture'])}: {r['verdict']}" for r in results) + f"\nfiles: {out}")
    v = [r["verdict"] for r in results]
    sys.exit(1 if any(x in ("SLOWER", "pictures differ") for x in v) else 3 if "undecided" in v else 0)


if __name__ == "__main__":
    main()
