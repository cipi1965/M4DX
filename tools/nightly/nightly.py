#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""M4DX nightly live-test runner for origin/main (one per Mac, no lockstep between Macs).

Each Mac runs on its own: launchd fires this every hour, and with --when-idle it only runs when the Mac is idle and
origin/main has commits this Mac hasn't tested yet. A run:
  1. fetches origin/main and builds it in a dedicated worktree (dxilconv rebuilt only when
     tools/dxilconv/dxilconv-unix.patch changed; outputs cached per patch hash in the state dir);
  2. runs the vkd3d-proton suite (tools/run-vkd3d.py) in a test bottle and diffs it with the last good run on this
     machine; new failures get a solo rerun, so flaky tests don't count;
  3. runs each configured game: N uncapped speed runs compared with tools/popcheck/gate.py, and separately N
     display-synced pop runs scored with tools/popcheck/popcheck.py, both against the last good run (.void = retry);
  4. on a regression, bisects the first-parent merges between the last good commit and today's main, rerunning only
     the failing check, and proposes a revert (it never pushes anything);
  5. writes <results>/<date>-<sha>/ (results.json, summary.md, raw CSVs and logs) and prints a one-paragraph summary.
A run that can't finish (Mac slept, game didn't reach gameplay twice, interrupted) is VOID: recorded, never a
failure, and retried next time. Nothing is posted anywhere; --publish (opt-in) sets a GitHub commit status.

Usage: nightly.py [--config FILE] [--when-idle] [--force] [--publish] [--accept] [--coverage] [mock/test options]
See tools/nightly/README.md.
"""
import argparse, contextlib, csv, datetime as dt, fcntl, glob, hashlib, json, os, platform, plistlib, random, re
import shlex, shutil, signal, statistics, subprocess, sys, time

try:
    import tomllib
except ImportError:  # Python < 3.11
    sys.exit("nightly.py needs Python 3.11+ (tomllib)")

HERE = os.path.dirname(os.path.abspath(__file__))
SCHEMA = 1

# ----------------------------------------------------------------------------------------------- configuration

DEFAULTS = {
    "paths": {
        "repo": "~/Developer/d3d12-metal-layer",      # a clone with an 'origin' remote; worktree added from it
        "worktree": "~/m4dx-nightly/worktree",        # detached worktree the nightly builds in (never your own)
        "state": "~/m4dx-nightly/state",              # dxilconv cache, DXC clone/build, state.json, lock
        "results": "~/m4dx-nightly",                  # <results>/<date>-<sha7>/
        "crossover": "/Applications/CrossOver.app",
        "dxc_seed": "~/Developer/_ref/DirectXShaderCompiler",  # CoW-cloned (cp -c) into <state>/dxc-src once
    },
    "git": {"remote": "origin", "branch": "main", "github_repo": "cipi1965/M4DX"},
    "machine": {"id": ""},                            # default: <chip>-<LocalHostName>
    "build": {"arch": "x86_64", "jobs_env": {},
              # Test harness kept at the tested main during a bisect, so only the layer changes between steps.
              "harness": ["tools/popcheck", "tools/hzd.sh", "tools/returnal.sh", "tools/returnal-ab.sh",
                          "tools/run-vkd3d.py", "tools/run-in-bottle.sh", "tools/install-bottle.sh",
                          "tools/bottle-watchdog.sh",
                          # build.sh before #157 ignores DXC/DXILCONV_OUT and would build in the shared trees
                          "tools/dxilconv/build.sh"]},
    "idle": {"max_load_per_cpu": 0.15,
             "busy_processes": ["HorizonZeroDawn", "Returnal", "wineloader", "wineserver", "run-vkd3d.py",
                                "cargo", "ninja", "rustc", "ffmpeg", "xcodebuild"]},
    "vkd3d": {"enabled": True, "bottle": "m4dx-nightly",
              "tests_dir": "~/Developer/m4dx-wintests/x/vkd3d-proton",
              "native_csv": "",                       # default <tests_dir>/vkd3d_native_results.csv
              "jobs": 6, "timeout": 60, "watchdog": True,
              "rerun_all_new_failures": True,         # solo rerun of every new failure, not only the known-flaky
              "max_reruns": 40,
              "solo_reruns": 3,                       # a new failure must fail every solo round to count
              "known_flaky_can_regress": False,       # known_flaky still failing after the reruns: warning only
              "known_flaky": ["^test_sdk_configuration", "^test_device_factory",
                              "^test_unused_attachments_mix_and_match$",
                              "^test_vs_instance_input_nonuniform_workarounds$"]},  # M5 Max: passes ~1 in 4 on main
    "thresholds": {"fps_drop_pct": 3.0,             # gate.py POPCHECK_GATE_PCT (also its INCONCLUSIVE spread)
                   "pop_slack": 0,                    # today's median pop tiles may exceed the baseline's max by this
                   "max_extra_runs": 3},              # extra rounds when gate.py says INCONCLUSIVE
    "bisect": {"enabled": True, "max_steps": 8},
    "games": [],
}


def expand(s, **kw):
    if not isinstance(s, str):
        return s
    for k, v in kw.items():
        s = s.replace("{" + k + "}", str(v))
    return os.path.expanduser(s)


def merge(a, b):
    out = dict(a)
    for k, v in b.items():
        out[k] = merge(a[k], v) if isinstance(v, dict) and isinstance(a.get(k), dict) else v
    return out


def load_config(path):
    cfg = DEFAULTS
    if path and os.path.exists(path):
        with open(path, "rb") as f:
            cfg = merge(DEFAULTS, tomllib.load(f))
    elif path and path != default_config_path():
        sys.exit(f"no config {path}")
    for k in list(cfg["paths"]):
        cfg["paths"][k] = expand(cfg["paths"][k])
    v = cfg["vkd3d"]
    v["tests_dir"] = expand(v["tests_dir"])
    v["native_csv"] = expand(v["native_csv"]) or os.path.join(v["tests_dir"], "vkd3d_native_results.csv")
    return cfg


def default_config_path():
    return os.path.expanduser("~/.config/m4dx-nightly/config.toml")

# ---------------------------------------------------------------------------------------------------- helpers

LOGF = None


def log(msg):
    line = f"[{dt.datetime.now():%H:%M:%S}] {msg}"
    print(line, file=sys.stderr, flush=True)
    if LOGF:
        LOGF.write(line + "\n")
        LOGF.flush()


def sh(cmd, cwd=None, env=None, logfile=None, check=True, timeout=None, capture=False):
    """Runs cmd (list or shell string). Output goes to logfile (appended) or is captured and returned."""
    shell = isinstance(cmd, str)
    shown = cmd if shell else " ".join(shlex.quote(c) for c in cmd)
    log(f"$ {shown}" + (f"   (cwd {cwd})" if cwd else ""))
    full_env = dict(os.environ, **(env or {}))
    if logfile and not capture:
        with open(logfile, "a") as lf:
            lf.write(f"\n$ {shown}\n")
            lf.flush()
            p = subprocess.run(cmd, shell=shell, cwd=cwd, env=full_env, stdout=lf, stderr=subprocess.STDOUT,
                               timeout=timeout)
        out = ""
    else:
        p = subprocess.run(cmd, shell=shell, cwd=cwd, env=full_env, capture_output=True, text=True,
                           errors="replace", timeout=timeout)
        out = p.stdout + p.stderr
        if logfile:
            with open(logfile, "a") as lf:
                lf.write(f"\n$ {shown}\n{out}")
    if check and p.returncode != 0:
        raise RuntimeError(f"command failed ({p.returncode}): {shown}" + (f"\n{out[-2000:]}" if out else ""))
    return p.returncode, out


def git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def is_ancestor(repo, a, b):
    return subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", a, b]).returncode == 0


def title(repo, sha):
    return git(repo, "log", "-1", "--format=%s", sha)


def median(xs):
    return statistics.median(xs) if xs else None


class Void(Exception):
    """The run couldn't be completed for reasons that aren't the code's fault (sleep, no gameplay, interrupt)."""

# ---------------------------------------------------------------------------------------------------- machine


def detect_machine(cfg):
    def run(*c):
        try:
            return subprocess.run(c, capture_output=True, text=True, timeout=60).stdout.strip()
        except Exception:
            return ""
    chip = run("sysctl", "-n", "machdep.cpu.brand_string")
    m = {
        "chip": chip,
        "model": run("sysctl", "-n", "hw.model"),
        "host": run("scutil", "--get", "LocalHostName") or platform.node().split(".")[0],
        "macos": run("sw_vers", "-productVersion") + " (" + run("sw_vers", "-buildVersion") + ")",
        "cpus": os.cpu_count(),
        "gpu_cores": None,
        "crossover": None,
    }
    gm = re.search(r"\b(M\d+)\b", chip)
    m["gpu_generation"] = gm.group(1) if gm else (chip or "unknown")
    try:
        sp = json.loads(run("system_profiler", "-json", "SPDisplaysDataType"))
        for g in sp.get("SPDisplaysDataType", []):
            if g.get("sppci_cores"):
                m["gpu"] = g.get("sppci_model") or g.get("_name")
                m["gpu_cores"] = int(g["sppci_cores"])
                break
    except Exception:
        pass
    try:
        with open(os.path.join(cfg["paths"]["crossover"], "Contents/Info.plist"), "rb") as f:
            m["crossover"] = plistlib.load(f).get("CFBundleShortVersionString")
    except Exception:
        pass
    slug = re.sub(r"[^A-Za-z0-9]+", "-", chip.replace("Apple ", "")).strip("-") or "mac"
    m["id"] = cfg["machine"]["id"] or f"{slug}-{m['host']}"
    return m


def machine_line(m):
    return (f"{m['id']}: {m.get('gpu') or m['chip']} ({m.get('gpu_cores') or '?'} GPU cores), macOS {m['macos']}, "
            f"CrossOver {m.get('crossover') or '?'}")


def idle_reason(cfg):
    """None if the Mac is idle enough for a nightly run, otherwise why not."""
    load1 = os.getloadavg()[0]
    lim = cfg["idle"]["max_load_per_cpu"] * (os.cpu_count() or 1)
    if load1 > lim:
        return f"load average {load1:.1f} > {lim:.1f}"
    ps = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
    me = str(os.getpid())
    for pat in cfg["idle"]["busy_processes"]:
        for line in ps.splitlines():
            pid, _, cmd = line.strip().partition(" ")
            if pid != me and pat in cmd and "nightly.py" not in cmd:
                return f"busy: {pat} running ({cmd[:80]})"
    return None

# ------------------------------------------------------------------------------------------------------ build


class Builder:
    def __init__(self, cfg, rundir, args):
        self.cfg, self.rundir, self.args = cfg, rundir, args
        self.repo, self.wt, self.state = cfg["paths"]["repo"], cfg["paths"]["worktree"], cfg["paths"]["state"]
        self.current = None
        self.harness_from = None      # set to today's main: bisect steps overlay its test harness
        self.dxil_dir = None
        self.dxil_built = []

    def env(self):
        """Environment for anything that runs the layer: the nightly's own dxilconv/dxcompiler, never the shared ones."""
        return {"M4DX_DXILCONV_PATH": self.dxil_dir, "M4DX_DXC_PATH": self.dxil_dir} if self.dxil_dir else {}

    def checkout(self, sha):
        if not os.path.isdir(os.path.join(self.wt, ".git")) and not os.path.isfile(os.path.join(self.wt, ".git")):
            os.makedirs(os.path.dirname(self.wt), exist_ok=True)
            sh(["git", "-C", self.repo, "worktree", "add", "--detach", self.wt, sha])
        else:
            sh(["git", "-C", self.wt, "checkout", "-q", "-f", "--detach", sha])
        if self.harness_from and self.harness_from != sha:
            paths = [p for p in self.cfg["build"]["harness"] if git(self.wt, "ls-tree", self.harness_from, "--", p)]
            if paths:
                sh(["git", "-C", self.wt, "checkout", "-q", self.harness_from, "--", *paths])

    def build(self, sha):
        if self.current == sha:
            return
        logf = os.path.join(self.rundir, "logs", f"build-{sha[:9]}.log")
        self.checkout(sha)
        if self.args.skip_build:
            log(f"--skip-build: not building {sha[:9]}")
            self.current = sha
            return
        self.dxilconv(sha)
        env = dict(self.cfg["build"]["jobs_env"], **({"DXILCONV_OUT": self.dxil_dir} if self.dxil_dir else {}))
        sh(["tools/build.sh", self.cfg["build"]["arch"]], cwd=self.wt, logfile=logf, env=env)  # stages that dxilconv
        self.current = sha

    def dxilconv(self, sha):
        patch = os.path.join(self.wt, "tools/dxilconv/dxilconv-unix.patch")
        h = hashlib.sha256(open(patch, "rb").read()).hexdigest()[:12]
        out = os.path.join(self.state, "dxilconv", h)
        self.dxil_dir = out
        if os.path.exists(os.path.join(out, "libdxilconv.dylib")) and os.path.exists(os.path.join(out, "libdxcompiler.dylib")):
            log(f"dxilconv patch {h} unchanged: cached build {out}")
            return
        log(f"dxilconv patch {h} not built yet: building (DXC, several minutes on a first build)")
        src = os.path.join(self.state, "dxc-src")
        seed = self.cfg["paths"]["dxc_seed"]
        if not os.path.isdir(src) and os.path.isdir(seed):
            sh(["cp", "-c", "-R", seed, src])          # APFS clone: cheap, and never touches the seed
        if os.path.isdir(src):
            commit = re.search(r"^COMMIT=(\w+)", open(os.path.join(self.wt, "tools/dxilconv/build.sh")).read(), re.M).group(1)
            # Clean tree at the patch's base commit so build.sh applies this patch (not whatever the seed had).
            sh(["git", "-C", src, "reset", "-q", "--hard"])
            sh(["git", "-C", src, "checkout", "-q", "-f", commit])
            sh(["git", "-C", src, "clean", "-q", "-fd"])
        bsh = os.path.join(self.wt, "tools/dxilconv/build.sh")
        if not all(v in open(bsh).read() for v in ("${DXC:-", "${DXC_BUILD:-", "${DXILCONV_OUT:-", "${DXCOMPILER_OUT:-")):
            # Never let a build.sh without the overrides touch ~/Developer/_ref or ~/Developer/toolchains.
            raise RuntimeError(f"{bsh} lacks the DXC/DXC_BUILD/DXILCONV_OUT/DXCOMPILER_OUT overrides: refusing to run it")
        tmp = out + ".tmp"
        shutil.rmtree(tmp, ignore_errors=True)
        env = {"DXC": src, "DXC_BUILD": os.path.join(self.state, "dxc-build"), "DXILCONV_OUT": tmp, "DXCOMPILER_OUT": tmp}
        sh(["tools/dxilconv/build.sh", self.cfg["build"]["arch"]], cwd=self.wt, env=env,
           logfile=os.path.join(self.rundir, "logs", f"dxilconv-{h}.log"))
        os.rename(tmp, out)
        self.dxil_built.append(h)

# ------------------------------------------------------------------------------------------------------ vkd3d


def read_csv(path):
    with open(path, newline="") as f:
        return {r["test"]: r for r in csv.DictReader(f)}


class Vkd3d:
    name = "vkd3d"

    def __init__(self, cfg, builder, rundir, args):
        self.c, self.b, self.rundir, self.args = cfg["vkd3d"], builder, rundir, args

    def install(self):
        if self.args.mock_vkd3d:
            log(f"[mock] would run: tools/install-bottle.sh {self.c['bottle']}")
            return
        sh(["tools/install-bottle.sh", self.c["bottle"]], cwd=self.b.wt,
           logfile=os.path.join(self.rundir, "logs", "install-bottle.log"))

    def run(self, out_csv, pattern="", jobs=None, tag=""):
        """Runs run-vkd3d.py (or the mock) into out_csv; returns {test: result}."""
        if self.args.mock_vkd3d:
            return self.mock(out_csv, pattern)
        cmd = [sys.executable, "tools/run-vkd3d.py", self.c["tests_dir"], out_csv, self.c["native_csv"],
               "-j", str(jobs or self.c["jobs"]), "--timeout", str(self.c["timeout"])]
        if pattern:
            cmd += ["-k", pattern]
        env = dict(self.b.env(), M4DX_BOTTLE=self.c["bottle"])
        logf = os.path.join(self.rundir, "logs", f"vkd3d{tag}.log")
        wd = None
        if self.c["watchdog"]:
            wd = subprocess.Popen(["tools/bottle-watchdog.sh", "--bottle", self.c["bottle"]], cwd=self.b.wt,
                                  stdout=open(os.path.join(self.rundir, "logs", "watchdog.log"), "a"),
                                  stderr=subprocess.STDOUT)
        try:
            sh(cmd, cwd=self.b.wt, env=env, logfile=logf)
        finally:
            if wd:
                wd.terminate()
        return {t: r["result"] for t, r in read_csv(out_csv).items()}

    def mock(self, out_csv, pattern):
        """--mock-vkd3d: takes the previous CSV (or a synthetic list) and fails --mock-test from --mock-bad-from on."""
        base = self.args.mock_vkd3d if os.path.exists(self.args.mock_vkd3d) else None
        rows = read_csv(base) if base else {f"test_mock_{i}": {"test": f"test_mock_{i}", "result": "pass"} for i in range(20)}
        res = {t: r["result"] for t, r in rows.items() if not pattern or re.search(pattern, t)}
        bad = mock_is_bad(self.b, self.args)
        for t in self.args.mock_test:
            if t in res or not pattern:
                res[t] = "fail" if bad else "pass"
        with open(out_csv, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["test", "result"])
            for t, r in res.items():
                w.writerow([t, r])
        log(f"mock vkd3d at {self.b.current[:9]}: {'BAD' if bad else 'good'} ({len(res)} tests)")
        return res

    def solo_rerun(self, names, tag):
        """Reruns names one at a time (-j 1), up to solo_reruns rounds; a test that passes in any round is "pass"
        (intermittent, not a regression). Returns {test: result of the last round}."""
        out, left = {}, names[: self.c["max_reruns"]]
        for k in range(1, (1 if self.args.mock_vkd3d else self.c["solo_reruns"]) + 1):
            if not left:
                break
            pat = "^(" + "|".join(re.escape(n) for n in left) + ")$"
            res = self.run(os.path.join(self.rundir, f"vkd3d{tag}-solo{k}.csv"), pat, jobs=1, tag=f"{tag}-solo{k}")
            out.update({t: res.get(t, "missing") for t in left})
            left = [t for t in left if out[t] != "pass"]
        return out

    def flaky(self, t):
        return any(re.search(p, t) for p in self.c["known_flaky"])

    def full(self, prev):
        """Full run at the current build, compared with prev (results.json of the baseline run, or None)."""
        self.install()
        out = os.path.join(self.rundir, "vkd3d.csv")
        res = self.run(out)
        native = {}
        if os.path.exists(self.c["native_csv"]):
            native = {t: r["result"] for t, r in read_csv(self.c["native_csv"]).items()}
        count = lambda k: sum(1 for r in res.values() if r == k)
        r = {"csv": "vkd3d.csv", "total": len(res), "pass": count("pass"), "fail": count("fail"),
             "crash": count("crash"), "timeout": count("timeout"), "skip": count("skip"),
             "native_pass": sum(1 for t, v in native.items() if v == "pass"),
             "native_pass_ok": sum(1 for t, v in native.items() if v == "pass" and res.get(t) == "pass"),
             "regressions": [], "flaky": [], "unstable": [], "improvements": [], "new_tests": [], "verdict": "baseline"}
        prev_csv = prev and prev.get("vkd3d", {}).get("csv") and os.path.join(prev["_dir"], prev["vkd3d"]["csv"])
        if not prev_csv or not os.path.exists(prev_csv):
            return r
        old = {t: row["result"] for t, row in read_csv(prev_csv).items()}
        r["prev_pass"] = sum(1 for v in old.values() if v == "pass")
        r["prev_native_pass_ok"] = prev["vkd3d"].get("native_pass_ok")
        new_fail = sorted(t for t, v in res.items() if old.get(t) == "pass" and v != "pass")
        r["improvements"] = sorted(t for t, v in res.items() if v == "pass" and t in old and old[t] != "pass")
        r["new_tests"] = sorted(t for t in res if t not in old)
        rerun = [t for t in new_fail if self.c["rerun_all_new_failures"] or self.flaky(t)]
        solo = self.solo_rerun(rerun, "")
        r["flaky_failing"] = []
        for t in new_fail:
            if solo.get(t) == "pass":
                (r["flaky"] if self.flaky(t) else r["unstable"]).append(t)
            elif self.flaky(t) and not self.c["known_flaky_can_regress"]:
                r["flaky_failing"].append(t)   # its pass rate is too low for a few reruns to tell: warn only
            else:
                r["regressions"].append({"test": t, "was": old[t], "now": res[t], "solo": solo.get(t)})
        r["verdict"] = "fail" if r["regressions"] else "pass"
        return r

    def check_at(self, sha, failing, tag):
        """Bisect step: True if any of failing (test names) still fails at sha after a solo rerun."""
        self.b.build(sha)
        self.install()
        pat = "^(" + "|".join(re.escape(t) for t in failing) + ")$"
        res = self.run(os.path.join(self.rundir, "bisect", f"vkd3d-{sha[:9]}.csv"), pat,
                       jobs=min(self.c["jobs"], len(failing)), tag=f"-bisect-{sha[:9]}")
        bad = [t for t in failing if res.get(t) != "pass"]
        if bad and not self.args.mock_vkd3d:
            solo = self.solo_rerun(bad, f"-bisect-{sha[:9]}")
            bad = [t for t in bad if solo.get(t) != "pass"]
        return bool(bad), {"failing": bad}

# ------------------------------------------------------------------------------------------------------ games

POP_RE = re.compile(r"rendered frames\s+(\d+)\s+\(\s*([\d.]+)/s\)\s+pop tiles total\s+(\d+)\s+"
                    r"frames with >=3 pop tiles\s+(\d+)\s+worst\s+(\d+)")
GATE_RE = re.compile(r"(PASS|FAIL|INCONCLUSIVE)\S*: new ([\d.]+) fps vs base ([\d.]+) fps \(([-+\d.]+) %.*?"
                     r"spread up to ([\d.]+) %")
AB_RE = re.compile(r"gpu_median_ms=([\d.]+)\s+fps_median=([\d.]+)")


def mock_is_bad(builder, args):
    return bool(args.mock_bad_from) and is_ancestor(builder.repo, args.mock_bad_from, builder.current)


class Game:
    """One game from [[games]]. Two kinds of run, never mixed (#175):
    speed runs (record_speed): uncapped, nothing recorded; stats = the M4DX_STATS windows of the measured stretch,
      compared with tools/popcheck/gate.py;
    pop runs (record_pop, when pops = true): display-synced as the game asks (tearing alone scores hundreds of pop
      tiles), clip = the still-camera video for popcheck.py.
    Each record command does one run and leaves its files in {gamedir} (passed in the out_env variable), with a void
    marker when gameplay was never reached. record-hzd.sh --mode speed|pop (POPCHECK_OUT) and returnal-ab.sh
    (M4DX_RET_OUT, speed only) follow that contract."""

    def __init__(self, gcfg, cfg, builder, rundir, args):
        self.g, self.cfg, self.b, self.rundir, self.args = gcfg, cfg, builder, rundir, args
        self.name = "game:" + gcfg["name"]
        self.th = cfg["thresholds"]
        self.mock = args.mock_games
        self.stats_t = gcfg.get("stats", "{run}.stats")
        self.void_t = gcfg.get("void", "{run}.void")
        self.clip_t = gcfg.get("clip", "{run}_still.mkv")

    def gamedir(self, sub=""):
        d = os.path.join(self.rundir, "games", self.g["name"], sub).rstrip("/")
        os.makedirs(d, exist_ok=True)
        return d

    def cmd(self, key, **kw):
        return expand(self.g[key], **kw)

    def env(self, out, run):
        e = dict(self.b.env())
        e.update({k: expand(v, gamedir=out, run=run, root=self.b.wt) for k, v in self.g.get("env", {}).items()})
        e[self.g.get("out_env", "POPCHECK_OUT")] = out
        return e

    def busy(self):
        pat = self.g.get("busy_pattern")
        if pat and subprocess.run(["pgrep", "-f", pat], capture_output=True).returncode == 0:
            return f"{pat} already running (someone else is using the game): skipped, not killed"
        return None

    def install(self):
        if self.mock:
            log(f"[mock] would run in {self.b.wt}: {self.cmd('install')}")
            return
        sh(self.cmd("install"), cwd=self.b.wt, logfile=os.path.join(self.rundir, "logs", f"{self.g['name']}-install.log"),
           env=self.b.env())

    def kill(self):
        if self.mock:
            log(f"[mock] would run: {self.cmd('kill')}")
        else:
            sh(self.cmd("kill"), cwd=self.b.wt, check=False, logfile=os.path.join(self.rundir, "logs", f"{self.g['name']}-kill.log"))

    def record_cmd(self, mode):
        key = "record_speed" if mode == "speed" else "record_pop"
        if key not in self.g and not (mode == "speed" and "record" in self.g):
            raise RuntimeError(f"{self.name}: no {key} command configured")
        return self.g.get(key) or self.g["record"]

    def do_pops(self):
        return bool(self.g.get("pops", False) and self.g.get("record_pop"))

    def one_run(self, out, run, mode):
        """One run of the given mode (speed/pop). Returns a dict; void=True if gameplay wasn't reached."""
        cmd = expand(self.record_cmd(mode), run=run, gamedir=out, root=self.b.wt)
        env = self.env(out, run)
        stats = os.path.join(out, expand(self.stats_t, run=run))
        if self.mock:
            log(f"[mock] would run in {self.b.wt}: {' '.join(f'{k}={shlex.quote(v)}' for k, v in env.items())} {cmd}")
            rc, text = self.mock_run(out, run, stats, mode, cmd)
        else:
            try:
                rc, text = sh(cmd, cwd=self.b.wt, env=env, check=False, timeout=self.g.get("run_timeout", 1500),
                              logfile=os.path.join(out, f"{run}.record.log"), capture=True)
            except subprocess.TimeoutExpired:
                rc, text = -1, "timeout"
                self.kill()
        r = {"run": run, "mode": mode, "rc": rc}
        m = AB_RE.search(text or "")
        if m:                                       # returnal-ab.sh also prints the Metal HUD's GPU ms (informational)
            r["gpu_ms"], r["hud_fps"] = float(m.group(1)), float(m.group(2))
        # Void: the script's marker, or no stats at all (crash, timeout). A void run is retried, never a failure.
        r["void"] = os.path.exists(os.path.join(out, expand(self.void_t, run=run))) or rc in (2, -1) \
            or not os.path.exists(stats) or os.path.getsize(stats) == 0
        if r["void"]:
            return r
        r["stats"] = os.path.relpath(stats, self.rundir)
        clip = os.path.join(out, expand(self.clip_t, run=run))
        if mode == "pop" and (os.path.exists(clip) or self.mock):
            if self.mock:
                text = self.mock_pop(run)
            else:
                _, text = sh([sys.executable, "tools/popcheck/popcheck.py", clip], cwd=self.b.wt, capture=True,
                             logfile=os.path.join(out, f"{run}.popcheck.log"), check=False)
            m = POP_RE.search(text)
            if m:
                r.update(rendered_fps=float(m.group(2)), pops=int(m.group(3)), pop_frames=int(m.group(4)),
                         pop_worst=int(m.group(5)))
            if not self.g.get("keep_clips", False):
                for f in glob.glob(os.path.join(out, f"{run}_*.mkv")) + glob.glob(os.path.join(out, f"{run}-*.mkv")):
                    os.remove(f)                     # lossless clips are large; the _popK.png strips stay
        return r

    # --- mock: same files and output formats as the real scripts, synthetic numbers -------------------------
    def mock_run(self, out, run, stats, mode, cmd):
        bad = mock_is_bad(self.b, self.args)
        if self.args.mock_void_first and not getattr(self, "_voided", False):
            self._voided = True
            open(os.path.join(out, expand(self.void_t, run=run)), "w").write(f"{run} VOID: no gameplay (mock)\n")
            open(stats, "w").close()
            return 2, f"{run} VOID: no gameplay"
        rnd = random.Random(f"{self.b.current}{run}")
        fps = 62.0 * (0.9 if bad and self.args.mock_bad_kind == "fps" else 1.0) * (1 + rnd.uniform(-0.004, 0.004))
        if mode == "pop":
            fps = min(fps, 60.0)                    # display-synced
        with open(stats, "w") as f:
            if "record-hzd.sh" in cmd:
                f.write(f"# record-hzd mode={mode}\n")   # as record-hzd.sh writes it; gate.py skips mode=pop
            for i in range(9):
                f.write(f"m4dx stats: t={100 + 2 * i:.1f}s window=2000ms | submit n=400 ms=30.0 max=1.00 | "
                        f"present n={round(fps * 2)} ms=5.0 max=0.30 | barriers n=70000\n")
        return 0, f"00:00:00 {run} gpu_median_ms={1000 / fps:.2f} fps_median={fps:.1f}"

    def mock_pop(self, run):
        bad = mock_is_bad(self.b, self.args) and self.args.mock_bad_kind == "pops"
        n = 400 if bad else random.Random(f"{self.b.current}{run}p").randint(0, 2)
        return (f"{run}_still        rendered frames  600 (60.0/s)  pop tiles total {n:5}  "
                f"frames with >=3 pop tiles {min(n, 3):3}  worst {n}")

    # --- measuring -------------------------------------------------------------------------------------------
    def series(self, out, prefix, n, mode, results=None):
        """Runs of one mode until n valid ones (each void run retried once; a second void in a row makes the whole
        check void)."""
        results = results if results is not None else []
        i = len(results)
        while sum(1 for r in results if not r["void"]) < n:
            i += 1
            r = self.one_run(out, f"{prefix}{i}", mode)
            results.append(r)
            if r["void"]:
                log(f"{self.name} {r['run']}: VOID (no gameplay), retrying once")
                i += 1
                r2 = self.one_run(out, f"{prefix}{i}", mode)
                results.append(r2)
                if r2["void"]:
                    self.kill()
                    raise Void(f"{self.name}: two void runs in a row ({r['run']}, {r2['run']})")
        self.kill()
        return results

    def speed(self, base_runs, base_dir, runs, out):
        """tools/popcheck/gate.py on speed runs only, baseline's .stats vs today's.
        Returns (pass/fail/inconclusive/None, info)."""
        is_speed = lambda r: r.get("mode", "speed") == "speed"
        runs = [r for r in runs if is_speed(r)]
        new = [os.path.join(self.rundir, r["stats"]) for r in runs if not r["void"]]
        old = [os.path.join(base_dir, r["stats"]) for r in base_runs if is_speed(r) and not r.get("void") and r.get("stats")]
        old = [p for p in old if os.path.exists(p)]
        info = {"gpu_ms_median": median([r["gpu_ms"] for r in runs if not r["void"] and "gpu_ms" in r])}
        if len(old) < 2:
            return None, info
        env = {"POPCHECK_GATE_PCT": str(self.th["fps_drop_pct"])}
        rc, text = sh([sys.executable, os.path.join(self.b.wt, "tools/popcheck/gate.py"), *old, "--", *new],
                      env=env, capture=True, check=False, logfile=os.path.join(out, "gate.log"))
        m = GATE_RE.search(text)
        verdict_line = next((l for l in text.splitlines() if re.match(r"(PASS|FAIL|INCONCLUSIVE|NOT ENOUGH)", l)), "")
        info.update(gate_rc=rc, gate=verdict_line)
        if m:
            info.update(fps_median=float(m.group(2)), prev_fps_median=float(m.group(3)),
                        fps_delta_pct=float(m.group(4)), spread_pct=float(m.group(5)))
        return {0: "pass", 1: "fail", 3: "inconclusive"}.get(rc), info

    def pops(self, base, runs):
        p = [r["pops"] for r in runs if not r["void"] and "pops" in r]
        info = {"pops_median": median(p), "pops_max": max(p) if p else None}
        bp = [r["pops"] for r in (base or {}).get("runs", []) if not r.get("void") and "pops" in r]
        if not p or not bp:
            return None, info
        info["prev_pops_max"] = max(bp)
        return ("fail" if median(p) > max(bp) + self.th["pop_slack"] else "pass"), info

    def measure(self, base, base_dir, out, prefix, n, n_pop, criteria):
        """Speed runs (gate.py, extra rounds while INCONCLUSIVE), then separate pop runs (popcheck)."""
        runs, sv, sinfo = [], None, {}
        if "speed" in criteria:
            runs = self.series(out, prefix + "s", n, "speed")
            extra = 0
            while True:
                sv, sinfo = self.speed(base.get("runs", []), base_dir, runs, out) if base else (None, {})
                if sv != "inconclusive" or extra >= self.th["max_extra_runs"]:
                    break
                extra += 1  # gate.py: spread as large as the limit -> measure more instead of deciding on noise
                log(f"{self.name}: gate INCONCLUSIVE (spread {sinfo.get('spread_pct')} %), extra round {extra}")
                runs = self.series(out, prefix + "s", n + extra, "speed", runs)
        pv, pinfo = None, {}
        if "pops" in criteria and self.do_pops():
            pop_runs = self.series(out, prefix + "p", n_pop, "pop")
            runs += pop_runs
            pv, pinfo = self.pops(base, pop_runs)
        return runs, sv, pv, dict(sinfo, **pinfo)

    def full(self, prev):
        why = self.busy() if not self.mock else None
        if why:
            raise Void(f"{self.name}: {why}")
        self.install()
        base = (prev or {}).get("games", {}).get(self.g["name"])
        runs, sv, pv, info = self.measure(base, (prev or {}).get("_dir", ""), self.gamedir(), "", self.g.get("runs", 3),
                                          self.g.get("pop_runs", self.g.get("runs", 3)), ("speed", "pops"))
        verdicts = [v for v in (sv, pv) if v]
        r = {"runs": runs, "speed_verdict": sv, "pops_verdict": pv, **info,
             "verdict": "fail" if "fail" in verdicts else ("inconclusive" if "inconclusive" in verdicts else
                                                           ("pass" if verdicts else "baseline"))}
        r["failed_criteria"] = [c for c, v in (("speed", sv), ("pops", pv)) if v == "fail"]
        return r

    def check_at(self, sha, failing, tag, prev):
        self.b.build(sha)
        self.install()
        base = (prev or {}).get("games", {}).get(self.g["name"])
        out = self.gamedir(f"bisect-{sha[:9]}")
        n = self.g.get("bisect_runs", self.g.get("runs", 3))
        runs, sv, pv, info = self.measure(base, prev["_dir"], out, "b", n, n, failing)
        bad = ("speed" in failing and sv == "fail") or ("pops" in failing and pv == "fail")
        if "speed" in failing and sv in ("inconclusive", None):
            bad = None
        info = {k: v for k, v in info.items() if k in ("fps_median", "fps_delta_pct", "spread_pct", "pops_median", "gate")}
        return bad, info

# ----------------------------------------------------------------------------------------------------- bisect


def bisect(repo, good, bad, is_bad, max_steps):
    """First-parent merges in good..bad; is_bad(sha) -> (bool|None, info). bad is known bad. Returns (culprit, steps)."""
    commits = git(repo, "rev-list", "--first-parent", "--reverse", f"{good}..{bad}").split()
    steps = []
    if not commits:
        return None, steps
    lo, hi = -1, len(commits) - 1                  # commits[lo] good (lo=-1: the good commit), commits[hi] bad
    while hi - lo > 1:
        if len(steps) >= max_steps:
            log("bisect: step limit reached")
            return None, steps
        mid = (lo + hi) // 2
        sha = commits[mid]
        verdict, info = is_bad(sha)
        steps.append({"sha": sha, "title": title(repo, sha), "bad": verdict, **info})
        log(f"bisect: {sha[:9]} {'BAD' if verdict else 'good' if verdict is False else 'UNDECIDED'}  {title(repo, sha)}")
        if verdict is None:
            return None, steps                     # can't decide (void/inconclusive): report the range instead
        if verdict:
            hi = mid
        else:
            lo = mid
    return commits[hi], steps

# -------------------------------------------------------------------------------------------- results, state


def load_runs(cfg, machine_id, mock=False):
    """Runs on this machine; mock/test runs only ever see other mock runs, real runs only real ones."""
    runs = []
    for p in glob.glob(os.path.join(cfg["paths"]["results"], "*", "results.json")):
        try:
            r = json.load(open(p))
        except Exception:
            continue
        if r.get("machine", {}).get("id") == machine_id and bool(r.get("mock")) == mock:
            r["_dir"] = os.path.dirname(p)
            runs.append(r)
    return sorted(runs, key=lambda r: r.get("started", ""))


def baseline(runs):
    """The last good run on this machine (status ok or accepted): numbers to compare with, and the bisect's good end."""
    good = [r for r in runs if r.get("status") in ("ok", "accepted")]
    return good[-1] if good else None


def last_tested(runs):
    """The last main commit this machine finished testing (a void run doesn't count: it's retried)."""
    done = [r for r in runs if r.get("status") in ("ok", "accepted", "regression", "error")]
    return done[-1]["commits"]["main"] if done else None


def write_json(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump({k: v for k, v in obj.items() if not k.startswith("_")}, f, indent=1, default=str)
    os.replace(tmp, path)


def summarize(res):
    m, c = res["machine"], res["commits"]
    parts = [f"M4DX nightly on {m['id']} ({m.get('gpu') or m['chip']}, macOS {m['macos']}, CrossOver {m.get('crossover')})"
             f" for main {c['main'][:9]} ({len(c.get('merges', []))} new merges since {(c.get('baseline') or 'nothing')[:9]}):"
             f" {res['status'].upper()}."]
    if res.get("mock"):
        parts.append("[MOCK/TEST RUN]")
    if res.get("void_reason"):
        parts.append(f"VOID: {res['void_reason']} (will retry, not a failure).")
    if res.get("error"):
        parts.append(f"Error: {res['error'].splitlines()[0][:200]}.")
    v = res.get("vkd3d")
    if v:
        s = f"vkd3d {v['pass']}/{v['total']} pass ({v['native_pass_ok']}/{v['native_pass']} of native)"
        if "prev_pass" in v:
            s += f", was {v['prev_pass']}"
            if v["regressions"]:
                s += "; regressions: " + ", ".join(x["test"] for x in v["regressions"][:8])
            if v["improvements"]:
                s += f"; {len(v['improvements'])} newly passing"
            if v["flaky"] or v["unstable"]:
                s += f"; {len(v['flaky']) + len(v['unstable'])} passed on solo rerun"
            if v.get("flaky_failing"):
                s += "; known flaky still failing: " + ", ".join(v["flaky_failing"])
        parts.append(s + ".")
    for name, g in res.get("games", {}).items():
        if "fps_median" in g:
            s = f"{name} {g['fps_median']:.1f} fps"
            if g.get("prev_fps_median"):
                s += f" (was {g['prev_fps_median']:.1f}, {g['fps_delta_pct']:+.1f} %)"
        elif "gpu_ms_median" in g and g["gpu_ms_median"]:
            s = f"{name} {g['gpu_ms_median']:.2f} GPU ms/frame"
            if g.get("prev_gpu_ms_median"):
                s += f" (was {g['prev_gpu_ms_median']:.2f}, {g['gpu_ms_delta_pct']:+.1f} %)"
        else:
            s = f"{name} {g.get('verdict')}"
        if g.get("pops_median") is not None:
            s += f", pop tiles median {g['pops_median']}" + (f" (prev max {g['prev_pops_max']})" if g.get("prev_pops_max") is not None else "")
        parts.append(s + f": {g.get('verdict')}.")
    culprits = {}
    for b in res.get("bisect", []):
        if b.get("culprit"):
            culprits.setdefault(b["culprit"]["sha"], [b["culprit"]["title"], []])[1].append(b["check"])
        else:
            parts.append(f"{b['check']}: no single culprit ({b.get('note', '')}).")
    for sha, (t, chks) in culprits.items():
        parts.append(f"Bisect ({', '.join(chks)}) -> proposed revert: {sha[:9]} {t}")
    return " ".join(parts)


def dash(v):
    return "-" if v is None else v


def markdown(res):
    m, c = res["machine"], res["commits"]
    L = [f"# M4DX nightly {res['date']} on {m['id']}", "",
         f"- **Status: {res['status'].upper()}**" + (" (mock/test run)" if res.get("mock") else ""),
         f"- Machine: {machine_line(m)}, {m['model']}, {m['cpus']} CPUs",
         f"- main: `{c['main'][:9]}` {c.get('main_title', '')}",
         f"- baseline (last good run here): `{(c.get('baseline') or 'none')[:9]}`" +
         (f" ({c.get('baseline_run')})" if c.get("baseline_run") else ""),
         f"- Started {res['started']}, finished {res.get('finished')}"]
    if res.get("void_reason"):
        L.append(f"- VOID: {res['void_reason']} (retried next time; not a failure)")
    if res.get("error"):
        L += ["", "## Error", "```", res["error"][-3000:], "```"]
    if c.get("merges"):
        L += ["", "## New merges", *[f"- `{x['sha'][:9]}` {x['title']}" for x in c["merges"]]]
    b = res.get("build", {})
    if b:
        L += ["", "## Build", f"- dxilconv patch {b.get('dxilconv_patch')} ({'rebuilt' if b.get('dxilconv_built') else 'cached'}): `{b.get('dxilconv_dir')}`"]
    v = res.get("vkd3d")
    if v:
        L += ["", "## vkd3d-proton",
              f"{v['pass']} pass / {v['fail']} fail / {v['crash']} crash / {v['timeout']} timeout / {v['skip']} skip of {v['total']}; "
              f"{v['native_pass_ok']} of the {v['native_pass']} natively-passing tests pass." +
              (f" Previous: {v['prev_pass']} pass, {v.get('prev_native_pass_ok')} of native." if "prev_pass" in v else " (no baseline)")]
        for x in v["regressions"]:
            L.append(f"- REGRESSION `{x['test']}`: {x['was']} -> {x['now']} (solo rerun: {x['solo']})")
        for t in v["flaky"]:
            L.append(f"- known flaky, passed solo: `{t}`")
        for t in v.get("flaky_failing", []):
            L.append(f"- known flaky, still failing after the solo reruns (warning, not counted): `{t}`")
        for t in v["unstable"]:
            L.append(f"- failed in the full run, passed solo (not counted): `{t}`")
        if v["improvements"]:
            L.append(f"- newly passing ({len(v['improvements'])}): " + ", ".join(f"`{t}`" for t in v["improvements"]))
        if v["new_tests"]:
            L.append(f"- new tests ({len(v['new_tests'])}): " + ", ".join(f"`{t}`" for t in v["new_tests"][:20]))
    if res.get("games"):
        L += ["", "## Games", "| game | verdict | speed | prev | delta | spread | pop tiles (median / max) | prev max | runs speed+pop (void) |",
              "|---|---|---|---|---|---|---|---|---|"]
        for name, g in res["games"].items():
            if "fps_median" in g:
                sp, pr, d = f"{g['fps_median']:.2f} fps", g.get("prev_fps_median"), g.get("fps_delta_pct")
            else:
                sp, pr, d = (f"{g['gpu_ms_median']:.2f} GPU ms" if g.get("gpu_ms_median") else "-"), g.get("prev_gpu_ms_median"), g.get("gpu_ms_delta_pct")
            runs = g.get("runs", [])
            L.append(f"| {name} | {g.get('verdict')} | {sp} | {pr if pr is not None else '-'} | "
                     f"{f'{d:+.1f} %' if d is not None else '-'} | {dash(g.get('spread_pct'))} | "
                     f"{dash(g.get('pops_median'))} / {dash(g.get('pops_max'))} | {dash(g.get('prev_pops_max'))} | "
                     f"{sum(1 for r in runs if r.get('mode', 'speed') == 'speed')}+{sum(1 for r in runs if r.get('mode') == 'pop')} "
                     f"({sum(1 for r in runs if r['void'])}) |")
    for name, g in res.get("games", {}).items():
        if g.get("gate"):
            L.append(f"\n`{name}` gate.py: {g['gate']}")
        if g.get("note"):
            L.append(f"\n`{name}`: {g['note']}")
    for bs in res.get("bisect", []):
        L += ["", f"## Bisect: {bs['check']}", f"Range `{bs['good'][:9]}..{bs['bad'][:9]}` (first-parent merges)."]
        for s in bs["steps"]:
            L.append(f"- `{s['sha'][:9]}` {'BAD' if s['bad'] else 'good' if s['bad'] is False else 'undecided'}: {s['title']}"
                     + (f" ({json.dumps({k: v for k, v in s.items() if k not in ('sha', 'title', 'bad')})})" if len(s) > 3 else ""))
        if bs.get("culprit"):
            L += ["", f"**Culprit: `{bs['culprit']['sha'][:9]}` {bs['culprit']['title']}**", "",
                  "```", f"proposed revert: {bs['culprit']['sha'][:9]} {bs['culprit']['title']}", "```",
                  "(Not reverted: open a revert PR by hand, e.g. `git revert -m 1` for a merge commit, plain `git revert` for a squash merge.)"]
        else:
            L.append(f"No single culprit: {bs.get('note', '')}")
    L += ["", "## Summary", "", res.get("summary", "")]
    return "\n".join(L) + "\n"

# --------------------------------------------------------------------------------------------- publish/coverage


def publish(cfg, res):
    st = {"ok": "success", "accepted": "success", "regression": "failure", "error": "error"}.get(res["status"])
    if not st or res.get("mock"):
        log(f"--publish: nothing to publish for status {res['status']}")
        return
    v = res.get("vkd3d") or {}
    desc = [f"{res['machine']['id']}"]
    if v:
        desc.append(f"vkd3d {v['pass']}/{v['total']}")
    for name, g in res.get("games", {}).items():
        if g.get("fps_delta_pct") is not None:
            desc.append(f"{name} {g['fps_delta_pct']:+.1f}%")
        elif g.get("gpu_ms_delta_pct") is not None:
            desc.append(f"{name} gpu {g['gpu_ms_delta_pct']:+.1f}%")
    for b in res.get("bisect", []):
        if b.get("culprit") and f"culprit {b['culprit']['sha'][:7]}" not in desc:
            desc.append(f"culprit {b['culprit']['sha'][:7]}")
    ctx = f"m4dx-nightly/{res['machine']['gpu_generation']}"
    sh(["gh", "api", "-X", "POST", f"repos/{cfg['git']['github_repo']}/statuses/{res['commits']['main']}",
        "-f", f"state={st}", "-f", f"context={ctx}", "-f", f"description={', '.join(desc)[:139]}"])


def coverage(cfg, args):
    """Reads the m4dx-nightly/* statuses of recent main commits; alerts when nobody tested main for ~24 h or a GPU
    generation for ~48 h. Exit 1 when there's an alert."""
    repo = cfg["git"]["github_repo"]
    now = dt.datetime.now(dt.timezone.utc)
    since = (now - dt.timedelta(hours=args.coverage_window)).strftime("%Y-%m-%dT%H:%M:%SZ")
    commits = json.loads(subprocess.run(["gh", "api", f"repos/{repo}/commits?sha={cfg['git']['branch']}&since={since}&per_page=100"],
                                        capture_output=True, text=True, check=True).stdout)
    if not commits:   # no merges in the window: look at the newest few anyway
        commits = json.loads(subprocess.run(["gh", "api", f"repos/{repo}/commits?sha={cfg['git']['branch']}&per_page=5"],
                                            capture_output=True, text=True, check=True).stdout)
    latest = {}
    for c in commits:
        sts = json.loads(subprocess.run(["gh", "api", f"repos/{repo}/commits/{c['sha']}/statuses?per_page=100"],
                                        capture_output=True, text=True, check=True).stdout)
        for s in sts:
            if s["context"].startswith("m4dx-nightly/"):
                t = dt.datetime.fromisoformat(s["created_at"].replace("Z", "+00:00"))
                gen = s["context"].split("/", 1)[1]
                if gen not in latest or t > latest[gen][0]:
                    latest[gen] = (t, c["sha"][:9], s["state"], s.get("description", ""))
    alerts, lines = [], []
    for gen, (t, sha, state, d) in sorted(latest.items()):
        lines.append(f"  {gen}: {sha} {state} {(now - t).total_seconds() / 3600:.0f} h ago ({d})")
    newest = max((v[0] for v in latest.values()), default=None)
    if not newest or (now - newest) > dt.timedelta(hours=args.any_hours):
        alerts.append(f"no Mac has tested main in the last {args.any_hours} h")
    for gen in args.generations.split(","):
        if gen not in latest or (now - latest[gen][0]) > dt.timedelta(hours=args.gen_hours):
            alerts.append(f"no {gen} Mac has tested main in the last {args.gen_hours} h")
    print(f"M4DX nightly coverage ({repo}, main, last {args.coverage_window} h): " +
          ("ALERT: " + "; ".join(alerts) if alerts else "OK"))
    print("\n".join(lines) or "  no m4dx-nightly statuses found")
    return 1 if alerts else 0

# ------------------------------------------------------------------------------------------------------- main


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--config", default=default_config_path())
    ap.add_argument("--force", action="store_true", help="run even if main was already tested here")
    ap.add_argument("--when-idle", action="store_true", help="exit quietly unless the Mac is idle (for launchd)")
    ap.add_argument("--publish", action="store_true", help="opt-in: set a GitHub commit status on the tested commit")
    ap.add_argument("--accept", action="store_true", help="mark the latest run as the new baseline (accepted change)")
    ap.add_argument("--coverage", action="store_true", help="report Macs/GPU generations that haven't tested main lately")
    ap.add_argument("--coverage-window", type=int, default=96)
    ap.add_argument("--any-hours", type=int, default=24)
    ap.add_argument("--gen-hours", type=int, default=48)
    ap.add_argument("--generations", default="M2,M4,M5")
    ap.add_argument("--no-fetch", action="store_true")
    ap.add_argument("--only", default="", help="comma list of checks to run: vkd3d, game:NAME")
    g = ap.add_argument_group("testing the runner itself (results are tagged mock; real runs never use them as a baseline)")
    g.add_argument("--main", help="pretend origin/main is this commit")
    g.add_argument("--good", help="bisect only: the good end (with --bisect-only)")
    g.add_argument("--bisect-only", metavar="CHECK", help="skip the full run: bisect CHECK (vkd3d or game:NAME) over --good..--main")
    g.add_argument("--skip-build", action="store_true", help="don't build (checkout only)")
    g.add_argument("--mock-games", action="store_true", help="don't launch games: print the commands, synthesize their outputs")
    g.add_argument("--mock-vkd3d", metavar="CSV", help="don't run vkd3d: reuse CSV as results (or a synthetic list)")
    g.add_argument("--mock-bad-from", metavar="SHA", help="mocks regress from this commit on")
    g.add_argument("--mock-bad-kind", choices=("fps", "pops"), default="fps")
    g.add_argument("--mock-test", action="append", default=[], help="vkd3d test the mock fails (with --mock-bad-from)")
    g.add_argument("--mock-void-first", action="store_true", help="the first game run of each game is void")
    g.add_argument("--rundir", help="results dir for this run (default <results>/<date>-<sha7>)")
    args = ap.parse_args()
    cfg = load_config(args.config)
    mock = bool(args.mock_games or args.mock_vkd3d or args.main or args.bisect_only or args.skip_build or args.mock_bad_from)

    if args.coverage:
        return coverage(cfg, args)
    machine = detect_machine(cfg)
    runs = load_runs(cfg, machine["id"], mock)
    if args.accept:
        if not runs:
            sys.exit("no run to accept")
        r = runs[-1]
        r["status"], r["accepted_at"] = "accepted", dt.datetime.now().isoformat(timespec="seconds")
        write_json(os.path.join(r["_dir"], "results.json"), r)
        print(f"accepted {r['_dir']} (main {r['commits']['main'][:9]}) as the baseline on {machine['id']}")
        return 0

    state = cfg["paths"]["state"]
    os.makedirs(state, exist_ok=True)
    lockf = open(os.path.join(state, "lock"), "w")
    try:
        fcntl.flock(lockf, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("m4dx-nightly: another nightly run is in progress; exiting")
        return 0
    if args.when_idle:
        why = idle_reason(cfg)
        if why:
            print(f"m4dx-nightly: not idle ({why}); will try again next time")
            return 0

    repo = cfg["paths"]["repo"]
    remote, branch = cfg["git"]["remote"], cfg["git"]["branch"]
    if not args.no_fetch:
        subprocess.run(["git", "-C", repo, "fetch", "-q", remote, branch], check=True)
    main_sha = git(repo, "rev-parse", args.main or f"{remote}/{branch}")
    tested = last_tested(runs)
    if not args.force and not mock and tested == main_sha:
        print(f"m4dx-nightly on {machine['id']}: main {main_sha[:9]} already tested; nothing to do (--force to rerun)")
        return 0

    base = baseline(runs)
    date = dt.date.today().isoformat()
    rundir = args.rundir or os.path.join(cfg["paths"]["results"], f"{date}-{main_sha[:7]}")
    k = 2
    while not args.rundir and os.path.exists(rundir):
        rundir = os.path.join(cfg["paths"]["results"], f"{date}-{main_sha[:7]}-{k}")
        k += 1
    os.makedirs(os.path.join(rundir, "logs"), exist_ok=True)
    os.makedirs(os.path.join(rundir, "bisect"), exist_ok=True)
    global LOGF
    LOGF = open(os.path.join(rundir, "logs", "nightly.log"), "a")
    good_sha = args.good or (base and base["commits"]["main"])
    merges = []
    if good_sha and is_ancestor(repo, good_sha, main_sha):
        merges = [{"sha": s, "title": title(repo, s)} for s in git(repo, "rev-list", "--first-parent", f"{good_sha}..{main_sha}").split()]
    res = {"schema": SCHEMA, "date": date, "started": dt.datetime.now().isoformat(timespec="seconds"), "mock": mock,
           "status": "running", "machine": machine,
           "commits": {"main": main_sha, "main_title": title(repo, main_sha), "baseline": good_sha,
                       "baseline_run": base and os.path.basename(base["_dir"]), "last_tested": tested, "merges": merges},
           "games": {}, "bisect": []}
    res_path = os.path.join(rundir, "results.json")
    write_json(res_path, res)
    log(f"nightly {rundir}: {machine_line(machine)}; main {main_sha[:9]}; baseline {(good_sha or 'none')[:9]}")

    # Sleep detection: on macOS time.monotonic() stops while the Mac sleeps; wall time doesn't.
    t_wall, t_mono = time.time(), time.monotonic()

    def slept():
        return (time.time() - t_wall) - (time.monotonic() - t_mono) > 120

    def on_term(sig, frm):
        raise Void(f"interrupted (signal {sig})")
    signal.signal(signal.SIGTERM, on_term)

    builder = Builder(cfg, rundir, args)
    builder.harness_from = main_sha
    checks = []
    if cfg["vkd3d"]["enabled"]:
        checks.append(Vkd3d(cfg, builder, rundir, args))
    for gc in cfg["games"]:
        if gc.get("enabled", True):
            checks.append(Game(gc, cfg, builder, rundir, args))
    if args.only:
        want = args.only.split(",")
        checks = [c for c in checks if c.name in want]
    prev = dict(base) if base else None

    try:
        if args.bisect_only:
            chk = next((c for c in checks if c.name == args.bisect_only), None)
            if not chk or not good_sha:
                raise RuntimeError(f"--bisect-only needs a configured check {args.bisect_only} and --good")
            failing = args.mock_test if chk.name == "vkd3d" else ["pops"] if args.mock_bad_kind == "pops" else ["speed"]
            if prev is None and chk.name != "vkd3d":
                raise RuntimeError("--bisect-only for a game needs a baseline run (results with that game) on this machine")
            res["bisect"].append(run_bisect(chk, failing, good_sha, main_sha, prev, cfg, repo))
            res["status"] = "regression" if res["bisect"][-1].get("culprit") else "ok"
        else:
            builder.build(main_sha)
            res["build"] = {"dxilconv_patch": builder.dxil_dir and os.path.basename(builder.dxil_dir),
                            "dxilconv_dir": builder.dxil_dir, "dxilconv_built": bool(builder.dxil_built)}
            failed = []
            for chk in checks:
                if slept():
                    raise Void("the Mac slept during the run")
                if chk.name == "vkd3d":
                    res["vkd3d"] = chk.full(prev)
                    write_json(res_path, res)
                    if res["vkd3d"]["verdict"] == "fail":
                        failed.append((chk, [x["test"] for x in res["vkd3d"]["regressions"]]))
                else:
                    gname = chk.g["name"]
                    try:
                        res["games"][gname] = chk.full(prev)
                    except Void as e:
                        res["games"][gname] = {"verdict": "void", "note": str(e), "runs": []}
                        res.setdefault("void_checks", []).append(str(e))
                        continue
                    finally:
                        write_json(res_path, res)
                    if res["games"][gname]["verdict"] == "fail":
                        failed.append((chk, res["games"][gname]["failed_criteria"]))
            if slept():
                raise Void("the Mac slept during the run")
            if failed and cfg["bisect"]["enabled"] and good_sha and good_sha != main_sha:
                for chk, failing in failed:
                    res["bisect"].append(run_bisect(chk, failing, good_sha, main_sha, prev, cfg, repo))
                    write_json(res_path, res)
                    if slept():
                        raise Void("the Mac slept during the bisect")
            if failed:
                res["status"] = "regression"
            elif res.get("void_checks"):
                res["status"], res["void_reason"] = "void", "; ".join(res["void_checks"])
            else:
                res["status"] = "ok"
    except Void as e:
        res["status"], res["void_reason"] = "void", str(e)
    except KeyboardInterrupt:
        res["status"], res["void_reason"] = "void", "interrupted"
    except Exception as e:
        import traceback
        res["status"], res["error"] = "error", f"{e}\n{traceback.format_exc()}"
    res["finished"] = dt.datetime.now().isoformat(timespec="seconds")
    res["summary"] = summarize(res)
    write_json(res_path, res)
    with open(os.path.join(rundir, "summary.md"), "w") as f:
        f.write(markdown(res))
    if not mock and not args.rundir:
        link = os.path.join(cfg["paths"]["results"], "latest")
        with contextlib.suppress(OSError):
            os.remove(link)
        with contextlib.suppress(OSError):
            os.symlink(os.path.basename(rundir), link)
    if args.publish:
        try:
            publish(cfg, res)
        except Exception as e:
            log(f"--publish failed: {e}")
    log(f"done: {res['status']} -> {rundir}")
    print(res["summary"])
    print(f"(details: {os.path.join(rundir, 'summary.md')})")
    return {"ok": 0, "accepted": 0, "void": 0, "regression": 1}.get(res["status"], 2)


def run_bisect(chk, failing, good, bad, prev, cfg, repo):
    log(f"bisecting {chk.name} ({', '.join(failing)}) over {good[:9]}..{bad[:9]}")
    if chk.name == "vkd3d":
        is_bad = lambda sha: chk.check_at(sha, failing, "")
    else:
        is_bad = lambda sha: chk.check_at(sha, failing, "", prev)
    out = {"check": chk.name, "failing": failing, "good": good, "bad": bad}
    if not is_ancestor(repo, good, bad):
        out.update(steps=[], note=f"{good[:9]} is not an ancestor of {bad[:9]} (history rewritten?)")
        return out
    try:
        culprit, steps = bisect(repo, good, bad, is_bad, cfg["bisect"]["max_steps"])
    except Void as e:
        out.update(steps=[], note=f"void during bisect: {e}")
        return out
    out["steps"] = steps
    if culprit:
        out["culprit"] = {"sha": culprit, "title": title(repo, culprit)}
        out["proposed_revert"] = f"proposed revert: {culprit[:9]} {out['culprit']['title']}"
    else:
        out["note"] = "a step was void/inconclusive or the step limit was hit; see steps"
    return out


if __name__ == "__main__":
    sys.exit(main())
