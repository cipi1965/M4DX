#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Runs vkd3d-proton's d3d12 test binary under M4DX, one test per process, in parallel, and compares
with a native reference CSV (tests/win/run_vkd3d_native.py format).

Usage: run-vkd3d.py <dir with d3d12.exe + d3d12_tests.h> <out.csv> [native.csv] [-j N] [-k regex] [-x regex] [--stop-on-gpu-error]
Result per test: pass / fail / skip / crash / timeout (same rules as the native runner).

<out.csv>.journal gets a line when a test starts and when it ends, flushed to the disk each time. After a kernel panic,
the tests that started and never ended are the ones that were running. --stop-on-gpu-error starts no new test once M4DX
has printed a GPU error or macOS has written a gpuEvent report; the tests not run are listed as "notrun".
"""
import argparse, concurrent.futures as cf, csv, fcntl, glob, os, re, subprocess, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RUN = os.path.join(ROOT, "tools", "run-in-bottle.sh")
SUMMARY = re.compile(r"(\d+) tests executed \((\d+) failures, \d+ successful todo, (\d+) skipped, (\d+) todo, (\d+) bugs\)")

REPORTS = "/Library/Logs/DiagnosticReports/gpuEvent-*"

class Journal:
    def __init__(self, path):
        self.f, self.lock = open(path, "w"), threading.Lock()
    def write(self, text):
        with self.lock:
            self.f.write(time.strftime("%F %T ") + text + "\n")
            self.f.flush()
            try:
                fcntl.fcntl(self.f, fcntl.F_FULLFSYNC)  # macOS: fsync alone may leave it in the drive's cache
            except (AttributeError, OSError):
                os.fsync(self.f.fileno())

class GpuError:
    """Set by the first GPU error seen; `on` False = never set."""
    def __init__(self, on):
        self.on, self.hit, self.before = on, threading.Event(), set(glob.glob(REPORTS))
    def check(self, out):
        if self.on and ("m4dx: GPU error" in out or set(glob.glob(REPORTS)) - self.before):
            self.hit.set()

def run_test(exe, name, timeout, journal, gpu):
    if gpu.hit.is_set():
        return [name, "notrun", 0, 0, 0, 0, 0, "", 0, "", ""]
    journal.write(f"start {name}")
    row, out = run_one(exe, name, timeout)
    gpu.check(out)
    journal.write(f"end   {name} {row[1]} {row[8]} s")
    return row

def run_one(exe, name, timeout):
    env = dict(os.environ, VKD3D_TEST_MATCH=name, WINEDEBUG="-all")
    t0 = time.time()
    try:
        p = subprocess.run([RUN, exe], env=env, capture_output=True, text=True, errors="replace", timeout=timeout,
                           cwd=os.path.dirname(exe))
        out, rc = p.stdout + p.stderr, p.returncode
    except subprocess.TimeoutExpired as e:
        out, rc = "".join(b.decode(errors="replace") for b in (e.stdout, e.stderr) if b), "timeout"
    m = SUMMARY.search(out)
    ex, failed, skipped, todo, bugs = (int(x) for x in m.groups()) if m else (0, 0, 0, 0, 0)
    first = next((l.strip()[:200] for l in out.splitlines() if "Test failed" in l), "")
    stub = sorted(set(re.findall(r"m4dx: stub (\S+)", out)))
    if rc == "timeout":
        res = "timeout"
    elif not m:
        res = "crash"
    elif failed:
        res = "fail"
    elif ex == 0 and skipped:
        res = "skip"
    else:
        res = "pass"
    return [name, res, ex, failed, skipped, todo, bugs, rc, round(time.time() - t0, 2), first, " ".join(stub[:6])], out

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("out")
    ap.add_argument("native", nargs="?")
    ap.add_argument("-j", type=int, default=6)
    ap.add_argument("-k", default="")
    ap.add_argument("-x", default="", help="leave out the tests that match this regular expression")
    ap.add_argument("--stop-on-gpu-error", action="store_true")
    ap.add_argument("--timeout", type=int, default=60)
    a = ap.parse_args()
    exe = os.path.join(os.path.abspath(a.dir), "d3d12.exe")
    names = re.findall(r"^decl_test\((\w+)\);", open(os.path.join(a.dir, "d3d12_tests.h")).read(), re.M)
    names = [n for n in names if re.search(a.k, n)]  # -k is a regular expression
    if a.x:
        names = [n for n in names if not re.search(a.x, n)]
    rows, journal, gpu = {}, Journal(a.out + ".journal"), GpuError(a.stop_on_gpu_error)
    with cf.ThreadPoolExecutor(a.j) as pool:
        futs = {pool.submit(run_test, exe, n, a.timeout, journal, gpu): n for n in names}
        for i, f in enumerate(cf.as_completed(futs), 1):
            r = f.result()
            rows[r[0]] = r
            if i % 50 == 0:
                print(f"  {i}/{len(names)}", flush=True)
    with open(a.out, "w", newline="") as fh:
        w = csv.writer(fh)
        w.writerow(["test", "result", "executed", "failures", "skipped", "todo", "bugs", "rc", "seconds", "first_failure", "stubs"])
        for n in names:
            w.writerow(rows[n])
    count = lambda rs, k: sum(1 for r in rs if r[1] == k)
    rs = list(rows.values())
    print(f"M4DX: {count(rs,'pass')} pass / {count(rs,'fail')} fail / {count(rs,'crash')} crash / "
          f"{count(rs,'timeout')} timeout / {count(rs,'skip')} skip of {len(rs)}")
    if gpu.hit.is_set():
        print(f"STOPPED at a GPU error: {count(rs,'notrun')} tests not run; see {a.out}.journal")
    if a.native:
        nat = {r["test"]: r["result"] for r in csv.DictReader(open(a.native))}
        both = [n for n in names if nat.get(n) == "pass"]
        ok = [n for n in both if rows[n][1] == "pass"]
        print(f"of the {len(both)} tests passing natively: {len(ok)} pass on M4DX")

main()
