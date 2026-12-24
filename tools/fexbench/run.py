#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""run.py: compare x86-64 emulators (FEX in the ARM64 Wine, CrossOver's Rosetta) and FEX settings with fexbench/macro, without a game.

  run.py --home <dir> [--micro [filter]] [--cold] [--macro] [--rounds 5] [--samples 5] [--json out.json] ARM...
  ARM = <name>=fex[,dll=<libarm64ecfex.dll>][,wine=<wine install>][,prefix=<dir>][,VAR=value...]  |  <name>=rosetta[,VAR=value...]
  default arms: fex=fex ros=rosetta.  A/A check: run.py --micro a=fex b=fex

<home> holds exe/ (build.sh), wine/ and pfx/ (a scratch copy of the ARM64 Wine and of a prefix with FEX registered),
cxbottles/fexbench (a scratch CrossOver bottle). The arms run in turn (a b, b a, ...), one process each per round. The value of a
round is the median of its samples; the table shows the median over the rounds, +- half the range, and the ratio to the first arm
(above 1 = slower than it). Ratios inside the +- of the two arms mean nothing."""
import argparse, collections, hashlib, json, os, shutil, statistics as st, subprocess, sys, time
CX = "/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/wine"

ap = argparse.ArgumentParser(formatter_class=argparse.RawDescriptionHelpFormatter, description=__doc__)
ap.add_argument("--home", default=os.environ.get("FEXBENCH_HOME", os.path.expanduser("~/Developer/_ref/fexwine/bench")))
ap.add_argument("--micro", nargs="?", const="", default=None); ap.add_argument("--cold", action="store_true"); ap.add_argument("--macro", action="store_true")
ap.add_argument("--rounds", type=int, default=5); ap.add_argument("--samples", type=int, default=5); ap.add_argument("--json"); ap.add_argument("arms", nargs="*")
a = ap.parse_args(); H = a.home
if a.micro is None and not a.cold and not a.macro: a.micro, a.cold, a.macro = "", True, True

def sha(p): return hashlib.sha1(open(p, "rb").read()).hexdigest()[:10]
arms = []
for s in a.arms or ["fex=fex", "ros=rosetta"]:
    name, spec = s.split("=", 1); kind, *kv = spec.split(","); kv = dict(x.split("=", 1) for x in kv)
    arm = dict(name=name, kind=kind, wine=kv.pop("wine", H + "/wine"), prefix=kv.pop("prefix", H + "/pfx"), dll=kv.pop("dll", None), env=kv)
    if kind == "fex": arm["dll"] = arm["dll"] or H + "/libarm64ecfex.dll"; arm["dll_sha1"] = sha(arm["dll"])
    arms.append(arm)

def command(arm, exe, args):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FEX_", "WINE"))}
    env.update(WINEDEBUG="-all", WINEDLLOVERRIDES="mscoree,mshtml="); env.update(arm["env"])
    if arm["kind"] == "rosetta": env["CX_BOTTLE_PATH"] = H + "/cxbottles"; return [CX, "--bottle", "fexbench", exe, *args], env
    sysdll = arm["prefix"] + "/drive_c/windows/system32/libarm64ecfex.dll"
    if not os.path.exists(sysdll) or sha(sysdll) != arm["dll_sha1"]: shutil.copyfile(arm["dll"], sysdll + ".new"); os.replace(sysdll + ".new", sysdll)
    env.update(WINEPREFIX=arm["prefix"], DYLD_FALLBACK_LIBRARY_PATH="/opt/homebrew/lib:/usr/local/lib:/usr/lib")
    return [arm["wine"] + "/bin/wine", exe, *args], env

def stop(arm):
    if arm["kind"] == "fex": subprocess.run([arm["wine"] + "/bin/wineserver", "-k"], env=dict(os.environ, WINEPREFIX=arm["prefix"]), stderr=subprocess.DEVNULL)
    else: subprocess.run([os.path.dirname(CX) + "/wineserver", "-k"], env=dict(os.environ, WINEPREFIX=H + "/cxbottles/fexbench"), stderr=subprocess.DEVNULL)

def launch(arm, exe, args, limit=240):
    cmd, env = command(arm, f"{H}/exe/{exe}", args)
    try: r = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=limit, text=True, errors="replace")
    except subprocess.TimeoutExpired: stop(arm); print(f"!! {arm['name']} {exe}: no end after {limit} s", file=sys.stderr); return {}
    out = collections.defaultdict(list)
    for l in r.stdout.splitlines():
        f = l.split("\t")
        if len(f) == 2:
            try: out[f[0]].append(float(f[1]))
            except ValueError: pass
    if r.returncode or (not out and args != ["list"]): print(f"!! {arm['name']} {exe} {args}: exit code {r.returncode}, {len(out)} tests, {r.stderr[-300:]}", file=sys.stderr)
    return {k: st.median(v) for k, v in out.items()}

res = {arm["name"]: collections.defaultdict(list) for arm in arms}; order = []
t0 = time.time(); load0 = os.getloadavg()[0]
for arm in arms: launch(arm, "fexbench.exe", ["list"])  # starts the prefix, not counted
for r in range(a.rounds):
    for arm in arms if r % 2 == 0 else arms[::-1]:
        jobs = []
        if a.micro is not None: jobs.append(("fexbench.exe", ["micro", a.micro, str(a.samples)]))
        if a.cold: jobs.append(("fexbench.exe", ["cold"]))
        if a.macro: jobs.append(("macro.exe", ["2"]))
        for exe, args in jobs:
            for k, v in launch(arm, exe, args).items():
                if k not in order: order.append(k)
                res[arm["name"]][k].append(v)
for arm in arms: stop(arm)

def mid(v): return st.median(v) if v else float("nan")
def half(v): return (max(v) - min(v)) / 2 / mid(v) * 100 if v and mid(v) else float("nan")
base = arms[0]["name"]; print(f"# {time.strftime('%F %T')}  rounds {a.rounds}  load {load0:.1f} -> {os.getloadavg()[0]:.1f}  {time.time() - t0:.0f} s; ns per operation, cold_* in us per function")
for arm in arms: print(f"# {arm['name']}: {arm['kind']} {arm.get('dll_sha1', '')} {' '.join(f'{k}={v}' for k, v in arm['env'].items())}")
print(f"{'test':18}" + "".join(f"{x['name']:>12}{'+-%':>6}" for x in arms) + "".join(f"{x['name'] + '/' + base:>12}" for x in arms[1:]))
for k in order:
    m = [res[x["name"]][k] for x in arms]
    print(f"{k:18}" + "".join(f"{mid(v):12.2f}{half(v):6.1f}" for v in m) + "".join(f"{mid(v) / mid(m[0]):12.2f}" if m[0] and v else f"{'-':>12}" for v in m[1:]))
if a.json:
    hw = subprocess.run("sysctl -n machdep.cpu.brand_string; sw_vers -productVersion", shell=True, capture_output=True, text=True).stdout.split("\n")
    json.dump(dict(date=time.strftime("%F %T"), machine=hw[0], macos=hw[1], exe={e: sha(f"{H}/exe/{e}") for e in ("fexbench.exe", "macro.exe") if os.path.exists(f"{H}/exe/{e}")}, arms=arms, rounds=res), open(a.json, "w"), indent=1)
