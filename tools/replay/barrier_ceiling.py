#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Barrier ceiling census (research/barrier_ceiling.md) from an M4DX_PASSLOG written with
M4DX_BARRIER_CENSUS=1 (every barrier where the application put it) or M4DX_DIAG_NEEDED_ONLY=1
(D3D12 barriers held back until work needs them). Per frame, medians over frames A-B (default 20-39):

1. Metal barriers M4DX issued (`M <site> <after> <before> <origin bits>` lines, needed.rs WHY_*), by site
   and by the class that keeps them:
     needed      a D3D12 barrier that the next command (resolved resources) actually depends on
     unknown     a D3D12 barrier kept because a command's resources (or earlier UAV accesses) are unknown,
                 or at a list end (held barriers no command of the list needed)
     alias       an aliasing barrier (or another NULL barrier that is not a UAV barrier)
     internal    M4DX's own work: copies, clears, resolves, internal passes, query/timestamp resolves
     rt-order    render-target / depth write order between passes (M4DX's pass rule)
     list-start  the list-start rule (render-target order across lists)
     carry       pending from the previous list without its origin
     UNNEEDED    only D3D12 barriers that no command needed at this point: provably unnecessary here
     none        no origin recorded (should not happen)
   A barrier made of several origins counts under the first class in that order.
   Sites: Q queue barrier at an encoder's start, q/qc queue barrier inside a render pass / continued pass,
   qe fragment->fragment encoder barrier inside a pass, e encoder barrier between dispatches, P producer
   barrier at an encoder's end, v/p deferred geometry wait at a draw / its producer, I full barrier of an
   internal encoder, Tc copy after dispatches, Yc narrow copy barrier, E list-end tail, ts timestamp
   resolve, X ExecuteCommandLists barrier command buffer.
2. D3D12 barrier records: held (`Nd u|t`), UAV barriers that order nothing (`N0`), recorded for a
   reason (`Nf <reason> <n>`: t transition hit, u UAV hit, m another resource of the same heap (possible aliasing), a command may access anything, d earlier UAV
   access unknown, o aliasing barrier, l list end: needed by nothing in the list, recorded for safety).
usage: barrier_ceiling.py LOG [A-B] [--json]"""
import sys, json, statistics, collections

UAV_D, UAV_N, UAV_U, TR_D, TR_N, TR_U = 0x1, 0x2, 0x4, 0x8, 0x10, 0x20
ALIAS, INT, LSTART, RT, CARRY, TS = 0x40, 0x80, 0x100, 0x200, 0x400, 0x800
CLASSES = ['needed', 'unknown', 'alias', 'internal', 'rt-order', 'list-start', 'carry', 'UNNEEDED', 'none']
SITES = ['Q', 'q', 'qc', 'qe', 'e', 'P', 'v', 'p', 'I', 'Tc', 'Yc', 'E', 'ts', 'X']


def cls(why):
    if why & (UAV_N | TR_N):
        return 'needed'
    if why & (UAV_U | TR_U):
        return 'unknown'
    if why & ALIAS:
        return 'alias'
    if why & (INT | TS):
        return 'internal'
    if why & RT:
        return 'rt-order'
    if why & LSTART:
        return 'list-start'
    if why & CARRY:
        return 'carry'
    if why & (UAV_D | TR_D):
        return 'UNNEEDED'
    return 'none'


def parse(path, a, b):
    frames = collections.defaultdict(collections.Counter)
    f = None
    for line in open(path):
        t = line.split()
        if not t:
            continue
        k = t[0]
        if k == 'S':
            f = int(t[2])
            continue
        if f is None or not (a <= f <= b):
            continue
        c = frames[f]
        if k == 'M':
            site, why = t[1], int(t[4], 16)
            cl = cls(why)
            c[('m', site, cl)] += 1
            c[('m', '*', cl)] += 1
            c[('m', site, '*')] += 1
            c[('m', '*', '*')] += 1
            # Which D3D12 kinds took part (for the UAV / transition split).
            if why & (UAV_D | UAV_N | UAV_U):
                c[('kind', 'uav', cl)] += 1
            if why & (TR_D | TR_N | TR_U):
                c[('kind', 'transition', cl)] += 1
        elif k == 'X' and t[1:] != ['f']:  # `X f`: a call without the barrier encoder (M4DX_ECL_FOLD)
            c[('m', 'X', 'internal')] += 1
            c[('m', 'X', '*')] += 1
            c[('m', '*', 'internal')] += 1
            c[('m', '*', '*')] += 1
        elif k == 'Nd':
            c[('held', t[1])] += 1
        elif k == 'N0':
            c[('noop',)] += 1
        elif k == 'Nf':
            c[('flush', t[1])] += int(t[2])
            c[('flushes', t[1])] += 1
        elif k == 'B':
            tex, bef, aft = int(t[1], 16), int(t[2], 16), int(t[3], 16)
            kind = 'uav' if tex == 0 and bef == 8 and aft == 8 else ('alias' if tex == 0 else 'transition')
            c[('B', kind)] += 1
        elif k == 'B0':
            c[('B0',)] += 1
        elif k in ('R', 'C'):
            c[('enc', k)] += 1
    return frames


def med(frames, key):
    return statistics.median([frames[f][key] for f in frames]) if frames else 0


def main():
    args = [x for x in sys.argv[1:] if not x.startswith('--')]
    a, b = (int(x) for x in (args[1] if len(args) > 1 else '20-39').split('-'))
    frames = parse(args[0], a, b)
    n = len(frames)
    out = {'frames': n, 'range': [a, b]}
    sites = [s for s in SITES if med(frames, ('m', s, '*')) or any(frames[f][('m', s, '*')] for f in frames)]
    tab = {s: {c: med(frames, ('m', s, c)) for c in CLASSES + ['*']} for s in sites + ['*']}
    out['metal'] = tab
    out['kinds'] = {k: {c: med(frames, ('kind', k, c)) for c in CLASSES} for k in ('uav', 'transition')}
    held = {k: med(frames, ('held', k)) for k in ('u', 't')}
    flush = {r: med(frames, ('flush', r)) for r in 'tumadol'}
    flushes = {r: med(frames, ('flushes', r)) for r in 'tumadol'}
    dropped = statistics.median([frames[f][('held', 'u')] + frames[f][('held', 't')] - sum(frames[f][('flush', r)] for r in 'tumadol') for f in frames]) if n else 0
    out['d3d12'] = {
        'B_recorded': {k: med(frames, ('B', k)) for k in ('uav', 'transition', 'alias')},
        'held': held, 'noop_uav': med(frames, ('noop',)), 'recorded_by_reason': flush, 'flushes_by_reason': flushes,
        'dropped_at_call_end': dropped, 'B0_dropped': med(frames, ('B0',)),
    }
    out['encoders'] = {'render': med(frames, ('enc', 'R')), 'compute': med(frames, ('enc', 'C'))}
    if '--json' in sys.argv:
        print(json.dumps(out, indent=1))
        return
    print(f'frames {a}-{b} ({n}), medians per frame')
    print('Metal barriers by site and the class that keeps them:')
    hdr = ['site'] + CLASSES + ['total']
    print(' | '.join(f'{h:>10}' for h in hdr))
    for s in sites + ['*']:
        r = tab[s]
        print(' | '.join([f'{s if s != "*" else "all":>10}'] + [f'{r[c]:>10g}' for c in CLASSES] + [f'{r["*"]:>10g}']))
    print('D3D12 kinds taking part (by class):')
    for k, r in out['kinds'].items():
        print(f'  {k:>10}: ' + ', '.join(f'{c} {v:g}' for c, v in r.items() if v))
    d = out['d3d12']
    print(f"D3D12 barrier records: B lines {d['B_recorded']}, held {held}, UAV barriers ordering nothing {d['noop_uav']}")
    print(f"  recorded because: {flush} (in {flushes} groups); held but never recorded: {dropped}; B0 dropped: {d['B0_dropped']}")
    print(f"encoders: {out['encoders']}")


if __name__ == '__main__':
    main()
