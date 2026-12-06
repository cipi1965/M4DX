#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# wait-menu.py menu LOG: waits until the game behind an M4DX_STATS=1 log is presenting its main menu, i.e.
#   POPCHECK_MENU_SETTLE (3) consecutive stats windows with presented frames. Replaces record-hzd.sh's fixed 100 s.
#   Exit 0: menu up. Exit 2: not within POPCHECK_MENU_MAX s (default 400). Exit 3: no stats lines within 150 s
#   (not an M4DX run, or M4DX_STATS unset): the caller falls back to a fixed wait.
# wait-menu.py load LOG START_BYTE [SECS]: did a load start after Continue was pressed (at START_BYTE)? A load draws
#   far more barriers per frame than the menu (HZD on M2 Pro: menu 21-29, loading 145-370, gameplay ~550), so one
#   stats window at POPCHECK_LOAD_BPP (60) or more within SECS (default 8) s means yes (exit 0); otherwise exit 1 and
#   the caller presses Continue again (the menu ignores input for a while after it first appears).
import os, re, sys, time

mode, log = sys.argv[1], sys.argv[2]
num = lambda key, line: int(m.group(1)) if (m := re.search(rf"\| {key} n=(\d+)", line)) else 0

def windows(start, limit):
    """Yields (elapsed, stats line) for stats lines written after byte START, for at most LIMIT seconds."""
    t0, pos, buf = time.time(), start, ""
    while time.time() - t0 < limit:
        try:
            with open(log, "r", errors="replace") as f:
                f.seek(pos)
                buf += f.read()
                pos = f.tell()
        except FileNotFoundError:
            pass
        *lines, buf = buf.split("\n")
        for line in lines:
            if "m4dx stats:" in line:
                yield time.time() - t0, line
        yield time.time() - t0, None
        time.sleep(1)

if mode == "menu":
    settle = int(os.environ.get("POPCHECK_MENU_SETTLE", "3"))
    limit = float(os.environ.get("POPCHECK_MENU_MAX", "400"))
    seen = good = 0
    for el, line in windows(0, limit):
        if line is None:
            if not seen and el > 150:
                print("no M4DX stats lines: fixed wait instead")
                sys.exit(3)
            continue
        seen += 1
        good = good + 1 if num("present", line) > 0 else 0
        if good >= settle:
            print(f"menu after {el:.0f} s")
            sys.exit(0)
    print(f"no menu within {limit:.0f} s")
    sys.exit(2)
elif mode == "load":
    start = int(sys.argv[3])
    secs = float(sys.argv[4]) if len(sys.argv) > 4 else 8
    min_bpp = float(os.environ.get("POPCHECK_LOAD_BPP", "60"))
    for el, line in windows(start, secs):
        if line and (p := num("present", line)) and num("barriers", line) / p >= min_bpp:
            sys.exit(0)
    sys.exit(1)
sys.exit(64)
