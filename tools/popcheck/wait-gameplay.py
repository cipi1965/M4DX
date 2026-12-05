#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# wait-gameplay.py LOG [START_BYTE]: waits until the game behind an M4DX_STATS=1 log is in gameplay, judged from the
# stats lines written after START_BYTE (the log size when Continue was pressed). Gameplay = POPCHECK_SETTLE (3)
# consecutive stats windows with no pipeline or shader compiles and at least POPCHECK_MIN_BPP (100) barriers per
# presented frame. Menus and loading screens draw a few dozen barriers per frame (HZD: 30-50), gameplay hundreds
# (HZD: ~560 on M2 Pro and M5 Max alike), so the rule doesn't depend on the machine's speed.
# Exit 0: gameplay. Exit 2: not reached within POPCHECK_LOAD_MAX seconds (default 600): the run is void.
# Exit 3: no stats lines at all within 60 s (not an M4DX run, or M4DX_STATS unset): the caller falls back to a fixed wait.
# Exit 2 as well when Wine says M4DX's bridge failed to initialise: the game then runs on another D3D12 (e.g.
# CrossOver's), which a fixed wait would silently measure (it happens when hzd.sh runs from a tree without a build).
import os, re, sys, time

log, start = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 0
settle = int(os.environ.get("POPCHECK_SETTLE", "3"))
min_bpp = float(os.environ.get("POPCHECK_MIN_BPP", "100"))
limit = float(os.environ.get("POPCHECK_LOAD_MAX", "600"))
compile_re = re.compile(r"\| (pso_graphics|pso_compute|msc) n=")
num = lambda key, line: int(m.group(1)) if (m := re.search(rf"\| {key} n=(\d+)", line)) else 0

t0, seen, good, pos, buf = time.time(), 0, 0, start, ""
BRIDGE_FAIL = '"m4dxbridge.dll" failed to initialize'
def bridge_failed():
    print("VOID: M4DX's bridge failed to initialise (m4dxbridge.dll): the game isn't running on M4DX")
    sys.exit(2)
try:
    # The bridge fails at launch, before START_BYTE (Continue).
    with open(log, "r", errors="replace") as f:
        if BRIDGE_FAIL in f.read(start):
            bridge_failed()
except FileNotFoundError:
    pass
while True:
    try:
        with open(log, "r", errors="replace") as f:
            f.seek(pos)
            buf += f.read()
            pos = f.tell()
    except FileNotFoundError:
        pass
    *lines, buf = buf.split("\n")
    for line in lines:
        if BRIDGE_FAIL in line:
            bridge_failed()
        if "m4dx stats:" not in line:
            continue
        seen += 1
        presents, barriers = num("present", line), num("barriers", line)
        ok = presents > 0 and not compile_re.search(line) and barriers / presents >= min_bpp
        good = good + 1 if ok else 0
        if good >= settle:
            print(f"gameplay after {time.time() - t0:.0f} s ({presents} presents, {barriers / presents:.0f} barriers per frame)")
            sys.exit(0)
    el = time.time() - t0
    if not seen and el > 60:
        print("no M4DX stats lines: fixed wait instead")
        sys.exit(3)
    if el > limit:
        print(f"VOID: no gameplay within {limit:.0f} s ({seen} stats windows)")
        sys.exit(2)
    time.sleep(1)
