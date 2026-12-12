#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""M4DX_BARRIER_RELAX census (research/barrier_relax.md): per-frame barrier counts from an M4DX passlog (frames 5..59 by the S line's frame field), medians.
Q queue barrier at encoder start/continue (emit), Qs skipped (relax q), q in-pass, P producer, p geo producer,
e encoder barrier between dispatches, te/tes copy encoder barrier issued/skipped, tq/tqs copy queue barrier
issued/skipped, fa attachment fences, v geo wait, E tail; plus Q 2 2 count; vis = Device-visibility points
(Q+q+P+p+e+te+tq+v+E+I).
Usage: relax_census.py LOG"""
import sys, collections, statistics
keys=['Q','Qs','q','P','p','e','te','tes','tq','tqs','v','E','I','fa','Q22','R','C','vis']
fr=collections.defaultdict(collections.Counter); f=None
for l in open(sys.argv[1]):
    t=l.split()
    if not t: continue
    k=t[0]
    if k=='S': f=int(t[2]); continue
    if f is None or f<5: continue
    c=fr[f]
    if k in keys: c[k]+=1
    if k=='Q' and t[1:3]==['2','2']: c['Q22']+=1
    if k in ('Q','q','P','p','e','te','tq','v','E','I'): c['vis']+=1
print(' '.join('%s=%g'%(k,statistics.median([fr[x][k] for x in fr])) for k in keys), 'frames=%d'%len(fr))
