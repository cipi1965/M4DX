#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Checks an M4DX frame capture (BMP from M4DX_CAPTURE_FRAME): pixel (x,y) must equal r,g,b (or
differ from it with '!'). Usage: check-capture.py file.bmp x,y,r,g,b [x,y,!r,g,b ...]"""
import struct
import sys

d = open(sys.argv[1], 'rb').read()
w, h = struct.unpack('<ii', d[18:26])
h = -h
ok = True
for spec in sys.argv[2:]:
    x, y, r, g, b = spec.split(',')
    neg = r.startswith('!')
    want = (int(r.lstrip('!')), int(g), int(b))
    o = 54 + (int(y) * w + int(x)) * 4
    got = (d[o + 2], d[o + 1], d[o])
    match = all(abs(a - c) <= 2 for a, c in zip(got, want))
    good = match != neg
    ok &= good
    print(f"  ({x},{y}) = {got} {'!=' if neg else '=='} {want}: {'ok' if good else 'BAD'}")
print('PASS' if ok else 'FAIL')
sys.exit(0 if ok else 1)
