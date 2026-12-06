#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Upper-bound estimate for per-resource UAV barriers on a capture whose UAV barriers name no resource
(wire < v31: every one is global). Input: an M4DX_PASSLOG of a replay with M4DX_UAV_TRACK=1
M4DX_UAV_RESOURCE=1 (it logs UAV/SRV accesses 'a'/'s', needs 'n', slot takes 'x'); research/uav_resource.md.
For each global UAV barrier, H = resources with a true hazard between the accesses it covered and those after
it (until the next UAV or full barrier); ideal per-resource barriers on H make dispatches wait only for the
stages that wrote H (or read what later dispatches write). Prints per frame: compute encoders whose first wait
includes vertex/fragment stages (now_VF), with ideal per-resource UAV barriers (a_...), and also with
transitions that only work touching the resource waits for (b_...), plus what still causes the waits.
--render: the same for render encoders waiting for Dispatch (b_ is optimistic there: draws' SRVs aren't logged).
usage: uav_estimate.py LOG [A-B] [--render]"""
import sys, collections
RENDER_SIDE = '--render' in sys.argv
args = [a for a in sys.argv[1:] if a != '--render']
LOG = args[0]
lo, hi = (int(x) for x in (args[1] if len(args) > 1 else '20-39').split('-'))
REND = 0x1b; COMP = 0x8000000 | 0x4000000; DISP = 0x8000000
ev = [l.split() for l in open(LOG) if l.strip()]
# UAV-barrier hazard estimate per global 'u' (as estimate.py)
seg = 0; seg_of = []; segs = collections.defaultdict(list)
for t in ev:
    k = t[0]
    if (k == 'u' and len(t) == 2) or k == 'I' or (k == 'T' and t[-1] != 'n') or k == 'L':
        seg += 1
    seg_of.append(seg)
    if k == 'a':
        segs[seg].append((int(t[1], 16), t[2] == '1', set(int(x, 16) for x in t[3:])))
def ov(a, b): return 0 in a or 0 in b or bool(a & b)
def est(before, after):
    H = set()
    for s, w, k in before:
        for s2, w2, k2 in after:
            if (w or w2) and ov(k, k2):
                H |= (k & k2) if (0 not in k and 0 not in k2) else (k | k2)
    wd = set().union(*[k for s, w, k in after if w and s & DISP]) if after else set()
    st = 0
    for s, w, k in before:
        if H and ov(k, H) and (w or ov(k, wd)):
            st |= s
    return st
f = None; contrib = []; prev = None; lastB = None; cur = None; uest = 0
res = collections.Counter()
def close(c):
    if c is None or c['f'] is None or not (lo <= c['f'] <= hi): return
    keys = c['keys']; con = c['con']
    res['encoders'] += 1
    if con: res['now_VF'] += 1
    a = [x for x in con if not (x[0] == 'u' and not x[2])]
    if a: res['a_perres_uav_VF'] += 1
    b = [x for x in a if not (x[0] == 't' and x[1] not in keys and 0 not in keys)]
    if b: res['b_plus_perres_transitions_VF'] += 1
    for x in b: res['  left: ' + x[3]] += 1
for i, t in enumerate(ev):
    k = t[0]
    if k == 'S': f = int(t[2]); continue
    if k == 'B': lastB = t
    if k == 'u' and len(t) == 2:
        s = seg_of[i]; uest = est(segs[s - 1], segs[s])
    if k == 'n':
        a, b = int(t[1], 16), int(t[2], 16)
        if (b & 0x1b and a & DISP) if RENDER_SIDE else (b & COMP and a & REND):
            if len(t) > 3: contrib.append(('i', None, True, 'internal'))
            elif prev == 'u': contrib.append(('u', None, bool(uest & (DISP if RENDER_SIDE else REND)), 'UAV barrier'))
            elif prev == 'B' and lastB[1] != '0': contrib.append(('t', int(lastB[1], 16), True, 'transition %s->%s' % (lastB[2], lastB[3])))
            else: contrib.append(('o', None, True, str(prev)))
    elif k == 'x' and t[1] == ('1' if RENDER_SIDE else '0'): contrib = []
    elif k == 'I' or (k == 'T' and t[-1] != 'n'): contrib = []
    elif k == 't' and t[1] == '-': contrib = []
    if k in ('R', 'C', 'I', 'L') or (k == 'T' and t[-1] != 'n'):
        close(cur); cur = None
        if (k == 'R') if RENDER_SIDE else (k == 'C' and t[1] == 'd'):
            cur = {'f': f, 'con': list(contrib), 'keys': set()}
    if cur and k in ('a', 's'):
        cur['keys'] |= set(int(x, 16) for x in t[(3 if k == 'a' else 1):])
    if k == 'u': prev = 'u'
    elif k not in ('n', 'a', 'x', 'w', 's'): prev = k
close(cur)
fr = hi - lo + 1
for key, v in sorted(res.items()): print(f"  {key:45s} {v/fr:6.1f}")
