#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Vertex-on-fragment waits of render encoders, per frame, from an M4DX_PASSLOG file (M4DX_RR_NARROW,
research/rr_narrow.md). Medians over frames A-B (default 20-39) of:
  render                     render encoders
  vwait_enc                  render encoders whose vertex-side stages wait for earlier fragment work
                             (a queue barrier with Vertex in 'before' and Fragment in 'after': `Q`/`q`
                             at the encoder start or inside it, or a deferred geometry wait `v` at a draw)
  vwait_enc_first            ... where the first such wait comes before the encoder's first wait-free draw
                             is unknown from the log; this counts encoders whose first queue barrier is one
  Q_vf / q_vf / v_vf         those waits by kind; *_disp: their 'after' also includes Dispatch
  v_all / v_frag_only        deferred geometry waits taken / those waiting for Fragment only
  V_hit / V_miss / V_any     M4DX_RR_NARROW: draws that would have taken a deferred wait under the old
                             rule, whose vertex-side stages read a transitioned resource / none / unknown
  gr                         transitions whose deferred geometry wait became per resource
  ge                         M4DX_RR_NARROW: passes ended with such waits left deferred (Sync::in_pass)
  B_rt_*                     transitions out of RENDER_TARGET / DEPTH_WRITE (render -> later work) by the
                             'after' state: ps (PIXEL_SHADER_RESOURCE only: a Fragment wait already),
                             srv (includes NON_PIXEL_SHADER_RESOURCE: vertex-side wait deferred to draws
                             whose vertex-side stages read SRVs), strict (vertex/index buffer, COMMON, ...:
                             the whole pass waits), uav (UNORDERED_ACCESS: deferred as srv), copy, rt
                             (between RT and depth states)
usage: rr_census.py LOG [A-B]"""
import sys, collections, statistics
V, F, OBJ, MESH, DISP = 1, 2, 8, 0x10, 0x8000000
GEO = V | OBJ | MESH
log = sys.argv[1]
a, b = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else '20-39').split('-'))
frames = collections.defaultdict(collections.Counter)
f = None
enc = None
vw = False
first_q = False
for line in open(log):
    t = line.split()
    if not t:
        continue
    k = t[0]
    if k == 'S':
        f = int(t[2]); continue
    if f is None or not (a <= f <= b):
        continue
    c = frames[f]
    if k == 'R':
        enc = 'R'; vw = False; first_q = True; c['render'] += 1
    elif k == 'C':
        enc = 'C'
    elif k in ('Q', 'q', 'v') and enc == 'R':
        aft = int(t[1], 16); bef = int(t[2], 16)
        if bef & GEO and aft & F:
            c[k + '_vf'] += 1
            if aft & DISP: c[k + '_vf_disp'] += 1
            if not vw: c['vwait_enc'] += 1
            if k == 'Q' and first_q: c['vwait_enc_first'] += 1
            vw = True
        if k == 'v':
            c['v_all'] += 1
            if aft == F: c['v_frag_only'] += 1
        if k == 'Q': first_q = False
    elif k == 'V':
        c['V_' + t[1]] += 1
    elif k == 'gr':
        c['gr'] += 1
    elif k == 'ge':
        c['ge'] += 1
    elif k == 'B' and t[1] != '0':
        bs, as_ = int(t[2], 16), int(t[3], 16)
        if bs in (0x4, 0x10) and as_ != bs:
            if as_ == 0: kind = 'strict'
            elif as_ == 0x80: kind = 'ps'
            elif as_ & ~0xf8 == 0 and as_ & 0x48: kind = 'srv' if as_ & 0x40 else 'uav'
            elif as_ & ~0xc00 == 0: kind = 'copy'
            elif as_ & ~0x34 == 0: kind = 'rt'
            else: kind = 'strict'
            c['B_rt_' + kind] += 1
keys = sorted({k for c in frames.values() for k in c})
n = len(frames)
print(f'{log}: frames {a}-{b} ({n})')
for k in keys:
    vals = [frames[i][k] for i in sorted(frames)]
    print(f'  {k:18s} median {statistics.median(vals):7.1f}  min {min(vals):5d}  max {max(vals):5d}')
