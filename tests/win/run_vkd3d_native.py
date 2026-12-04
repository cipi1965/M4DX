#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Run vkd3d-proton's d3d12 test suite one test per process (a crash or hang only loses that test).

Usage: run_vkd3d_native.py <d3d12.exe> <vkd3d-proton>/tests/d3d12_tests.h out.csv [timeout_s]
Each test runs with VKD3D_TEST_MATCH=<name> against whatever d3d12.dll Windows loads (native, or ours in Wine).
Result per test, from vkd3d's own summary line: pass (0 failures), fail (failures > 0), skip (nothing executed, only
skips), crash (no summary line: the process died), timeout.
"""
import csv, os, re, subprocess, sys, time

exe, hdr, out = sys.argv[1:4]
tmo = int(sys.argv[4]) if len(sys.argv) > 4 else 120
names = re.findall(r"^decl_test\((\w+)\);", open(hdr).read(), re.M)
with open(out, "w", newline="") as fh:
    w = csv.writer(fh)
    w.writerow(["test", "result", "executed", "failures", "skipped", "todo", "bugs", "rc", "seconds", "first_failure"])
    for n in names:
        env = dict(os.environ, VKD3D_TEST_MATCH=n)
        t0 = time.time()
        try:
            p = subprocess.run([exe], env=env, capture_output=True, text=True, errors="replace", timeout=tmo,
                               cwd=os.path.dirname(os.path.abspath(exe)))
            o, rc = p.stdout + p.stderr, p.returncode
        except subprocess.TimeoutExpired as e:
            o, rc = (e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or ""), "timeout"
        dt = time.time() - t0
        m = re.search(r"(\d+) tests executed \((\d+) failures, \d+ successful todo, (\d+) skipped, (\d+) todo, (\d+) bugs\)", o)
        ex, failed, skipped, todo, bugs = (int(x) for x in m.groups()) if m else (0, 0, 0, 0, 0)
        ff = next((l.strip()[:200] for l in o.splitlines() if "Test failed" in l), "")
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
        w.writerow([n, res, ex, failed, skipped, todo, bugs, rc, round(dt, 2), ff])
        fh.flush()
