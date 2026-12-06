#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Barrier census between render and compute work, per frame, from an M4DX_PASSLOG file
(research/overlap2.md). Medians over frames A-B (default 20-39) of:
  Q / Q_all                  queue (consumer) barriers taken by encoders / those waiting for every stage
  Q_compute_waits_render     queue barriers on a compute encoder whose 'after' includes vertex/fragment stages
  Q_render_waits_compute     queue barriers on a render encoder whose 'after' includes Dispatch
  P_render_then_compute      producer barriers ending a render encoder that make later dispatches wait
  P_compute_then_render      producer barriers ending a compute encoder that make later render work wait
  I_full / T_full            full barriers of copies and M4DX's own passes (new encoder / inside one)
  T_narrow / Y_narrow_copy   copies that took M4DX_COPY_NARROW's rule
  u_*                        UAV-barrier waits by the stages they wait for (M4DX_UAV_TRACK); u_list_start_all:
                             a list's first one waiting for every shader stage
  v_geo / v_geo_all          deferred geometry waits taken by draws / those waiting for every stage
  f_barrier_fenced           barriers whose compute part waits for producer encoders' fences (M4DX_ENC_FENCE)
  F_fence_waits / F_encoders fences waited for by encoders / encoders that waited for any
  g_fence_updates            fences updated by render encoders
  Q_rdeps_wait               M4DX_RENDER_DEPS queue barriers on Dispatch before a draw/pass that touches a resource a
                             dispatch accessed (also in Q / Q_render_waits_compute)
  o_*                        M4DX_RENDER_DEPS barriers: o_due (left obligations), o_none (no dispatch touched the
                             resource), o_fallback_* (render work waits for Dispatch as before), o_retire
  D_*                        M4DX_RENDER_DEPS render encoders the base rules would have made wait for Dispatch:
                             D_encoders, D_waited (still waited, for a resource), D_draws_freed (draws before any wait)
and, per frame, compute encoders whose first wait includes render stages (first_wait_compute_on_render),
compute encoders whose first wait is fences only (first_wait_compute_fence_only) and render encoders whose
first wait includes Dispatch (first_wait_render_on_compute), and render encoders with any wait (queue barrier
or deferred geometry wait) that includes Dispatch (render_any_wait_on_compute).
usage: barrier_census.py LOG [A-B]"""
import sys, collections, statistics
V, F, OBJ, MESH, DISP = 1, 2, 8, 0x10, 0x8000000
REND = V | F | OBJ | MESH
ALL = 0x7fffffffffffffff
log = sys.argv[1]
a, b = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else '20-39').split('-'))
frames = collections.defaultdict(collections.Counter)
f = None
enc = None
first_in_list = False
first_wait = False
any_wait = False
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
    if k == 'L':
        first_in_list = True
    elif k == 'R':
        enc = 'R'; c['render'] += 1; first_wait = True; any_wait = False
    elif k == 'C':
        enc = 'C' if t[1] == 'd' else 'T'; c['compute' if t[1] == 'd' else 'transfer_enc'] += 1; first_wait = True
    elif k == 'Q' or k == 'q':
        aft = int(t[1], 16)
        c['Q'] += 1
        if aft == ALL: c['Q_all'] += 1
        if enc == 'C' and aft & REND: c['Q_compute_waits_render'] += 1
        if enc == 'R' and aft & DISP: c['Q_render_waits_compute'] += 1
        if t[-1] == 'd': c['Q_rdeps_wait'] += 1
        if enc == 'R' and aft & DISP and not any_wait:
            c['render_any_wait_on_compute'] += 1; any_wait = True
        if first_wait:
            if enc == 'C' and aft & REND: c['first_wait_compute_on_render'] += 1
            if enc == 'R' and aft & DISP: c['first_wait_render_on_compute'] += 1
        first_wait = False
    elif k == 'P':
        bef = int(t[1], 16); c['P'] += 1
        if enc == 'R' and bef & DISP: c['P_render_then_compute'] += 1
        if enc == 'C' and bef & REND: c['P_compute_then_render'] += 1
    elif k == 'I':
        c['I_full'] += 1; first_wait = False
    elif k == 'T':
        c['T_narrow' if t[-1] == 'n' else 'T_full'] += 1
    elif k == 'Y':
        c['Y_narrow_copy'] += 1
    elif k == 'u':
        m = int(t[1], 16)
        c['u'] += 1
        if first_in_list and m == 0x800001b: c['u_list_start_all'] += 1
        if m & REND and m & DISP: c['u_render+compute'] += 1
        elif m & REND: c['u_render_only'] += 1
        elif m & DISP: c['u_compute_only'] += 1
        else: c['u_empty'] += 1
    elif k == 'v':
        c['v_geo'] += 1
        if int(t[1], 16) == ALL: c['v_geo_all'] += 1
        if enc == 'R' and int(t[1], 16) & DISP and not any_wait:
            c['render_any_wait_on_compute'] += 1; any_wait = True
    elif k == 'o':
        if t[1] == 'retire': c['o_retire'] += 1
        elif t[1] == 'fold': c['o_fold'] += 1
        elif len(t) > 2: c['o_due'] += 1
        else: c['o_none'] += 1
    elif k == 'o*':
        c['o_fallback_' + t[1]] += 1
    elif k == 'D':
        c['D_encoders'] += 1; c['D_draws_freed'] += int(t[1]); c['D_waited'] += int(t[2])
    elif k == 'X':
        c['X_ecl'] += 1
    elif k == 'f':
        c['f_barrier_fenced'] += 1
    elif k == 'F':
        c['F_fence_waits'] += int(t[1]); c['F_encoders'] += 1
        if first_wait and enc == 'C': c['first_wait_compute_fence_only'] += 1
        first_wait = False
    elif k == 'g':
        c['g_fence_updates'] += 1
    if k in ('R', 'C'):
        first_in_list = False
keys = sorted({k for c in frames.values() for k in c})
print(f"frames {a}-{b} ({len(frames)}): per-frame median (min-max)")
for k in keys:
    v = [frames[f][k] for f in frames]
    print(f"  {k:30s} {statistics.median(v):7.1f}  ({min(v)}-{max(v)})")
