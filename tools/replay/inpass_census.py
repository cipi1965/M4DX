#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""In-pass barrier census from an M4DX_PASSLOG (research/inpass_split.md).
Usage: inpass_census.py LOG [A-B]
Per frame: in-pass barriers (q lines inside an open render pass, K-carry ones included), those with UAV-accessing
draws earlier in the pass (j lines, by site and writes flag), splits (js), and whether a later draw of the same
pass may write UAVs (the hazard that needs a split). Lists the passes (attachments) and shaders involved."""
import collections, statistics, sys
path = sys.argv[1]
a, b = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else "0-9999").split('-'))
frames = collections.defaultdict(lambda: collections.Counter())
passes = collections.Counter()
shaders_before = collections.Counter(); shaders_after = collections.Counter()
f = None; in_pass = False; R = None; draws = []; armed = None
for line in open(path):
    t = line.split()
    if not t: continue
    k = t[0]
    if k == 'S': f = int(t[2])
    if f is None or not (a <= f <= b): continue
    c = frames[f]
    if k == 'R':
        in_pass = True; R = ' '.join(x.split(':')[0] + ':' + x.split(':')[-2] if ':' in x else x for x in t[1:]); draws = []; armed = None
    elif k == 'r':
        if armed is not None:
            c['hazard_none' if not armed['w'] else 'hazard_write_after'] += 1
        in_pass = False; armed = None
    elif k == 'K':
        pass
    elif k == 'Du':
        draws.append((t[1], t[2], t[3], t[4], t[5]))
        if armed is not None:
            shaders_after[(t[1], t[2], t[3], t[4], t[5])] += 1
            if t[5] == '1': armed['w'] = True
    elif k == 'q':
        c['q_in_pass'] += 1
    elif k == 'j':
        c['j_' + t[1] + '_w' + t[2]] += 1
        passes[(R, t[1], t[2], t[3], t[4])] += 1
        for d in set(draws): shaders_before[d] += 1
        armed = {'w': False}
    elif k == 'js':
        c['split_' + (t[1] if t[1] in ('w', 'c') else 'b')] += 1
keys = sorted({k for c in frames.values() for k in c})
n = len(frames)
print(f"frames {a}-{b}: {n}")
for k in keys:
    v = [frames[f][k] for f in frames]
    print(f"  {k:22s} median {statistics.median(v):6.1f}  total {sum(v)}")
print("passes with a kept in-pass barrier after UAV-accessing draws (attachments fmt, site, writes, any, geo):")
for p, m in passes.most_common(10): print(f"  {m:4d}  {p}")
print("draws before such a barrier in the pass (vs, ps, geo access, geo writes, writes), distinct per barrier:")
for s, m in shaders_before.most_common(20): print(f"  {m:4d}  {s}")
print("draws after it, same pass:")
for s, m in shaders_after.most_common(20): print(f"  {m:4d}  {s}")
