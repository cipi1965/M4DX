#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""enckeys.py enc.csv [top]: per encoder key (kind, sig, ordinal) across frames: frames present, median vertex/fragment/
compute busy, median fragment span (first fragment interval start to last end), sorted by median fragment busy."""
import csv, collections, sys, statistics as st
R = list(csv.DictReader(open(sys.argv[1])))
top = int(sys.argv[2]) if len(sys.argv) > 2 else 40
frames = sorted({int(r['frame']) for r in R if int(r['frame']) >= 0})[1:-1]
fset = set(frames)
K = collections.defaultdict(list)
for r in R:
    if int(r['frame']) not in fset: continue
    key = (r['kind'], r['sig'], r['ordinal']) if r['kind'] == 'R' else (r['kind'], '', r['idx'])
    K[key].append(r)
nf = len(frames)
rows = []
for k, v in K.items():
    med = lambda c: st.median(int(x[c]) for x in v) / 1e3
    tot = lambda c: sum(int(x[c]) for x in v) / 1e3 / nf
    rows.append((k, len(v) / nf, med('vtx_ns'), med('frag_ns'), med('cmp_ns'), med('frag_span_ns'), tot('frag_ns'), tot('vtx_ns'), tot('cmp_ns')))
rows.sort(key=lambda x: -x[6])
print(f'{nf} frames. µs; per/frame = mean busy per frame (count x median-ish)')
print(f'{"kind":4} {"sig":26} {"ord":>3} {"n/fr":>5} {"vtx":>7} {"frag":>7} {"cmp":>7} {"fspan":>7} | {"frag/fr":>8} {"vtx/fr":>7} {"cmp/fr":>7}')
for k, n, v, f, c, fs, tf, tv, tc in rows[:top]:
    print(f'{k[0]:4} {k[1]:26} {k[2]:>3} {n:5.2f} {v:7.1f} {f:7.1f} {c:7.1f} {fs:7.1f} | {tf:8.1f} {tv:7.1f} {tc:7.1f}')
