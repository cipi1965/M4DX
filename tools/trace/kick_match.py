#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""kick_match.py: per-frame GPU channel time and a pass-by-pass match of two exported live traces (e.g. D3DMetal
vs M4DX), from per-interval TSV rows (start ns, duration ns, channel, depth, label "... 0x<id>", ...), gzipped.

    tools/trace/kick_match.py summary A.tsv.gz [B.tsv.gz ...]
    tools/trace/kick_match.py match   A.tsv.gz B.tsv.gz [--table]

The export has no encoder ids, so intervals are grouped into "kicks": a Fragment interval with id n and the Vertex
interval with id n+1 are one render kick (true for >99.9 % of fragment intervals on M2 Pro traces of both
backends); Compute intervals are kicks of their own. Frames are cut at an anchor kick whose fragment time is in
--anchor-ms LO:HI (Hellblade: the G-buffer, 2.0-3.6 ms on the M2 Pro). `match` aligns each trace's most common
frame shape (Needleman-Wunsch on kind and log V/F/C time) and sums matched/unmatched deltas (B - A).
"""
import argparse, collections, gzip, math, statistics as st, sys


def load(p):
    R = []
    for l in gzip.open(p, 'rt'):
        t = l.rstrip('\n').split('\t')
        R.append((int(t[0]), int(t[1]), t[2], int(t[3]), int(t[4].split()[-1], 16)))
    R.sort()
    return R


def kicks(R):
    ids = {}
    for r in R:
        ids.setdefault(r[4], r)
    K, used = [], set()
    for r in R:
        if r[4] in used:
            continue
        used.add(r[4])
        if r[2] in ('Fragment', 'Vertex'):
            o = ids.get(r[4] + 1 if r[2] == 'Fragment' else r[4] - 1)
            if o and o[2] != r[2] and o[2] in ('Fragment', 'Vertex') and o[4] not in used:
                used.add(o[4])
                v, f = (o, r) if r[2] == 'Fragment' else (r, o)
                K.append(dict(s=min(v[0], f[0]), e=max(v[0] + v[1], f[0] + f[1]), V=v[1], F=f[1], C=0, k='R'))
            else:
                K.append(dict(s=r[0], e=r[0] + r[1], V=r[1] if r[2] == 'Vertex' else 0,
                              F=r[1] if r[2] == 'Fragment' else 0, C=0, k='R'))
        else:
            K.append(dict(s=r[0], e=r[0] + r[1], V=0, F=0, C=r[1], k='C'))
    K.sort(key=lambda k: k['s'])
    return K


def frames(p, lo, hi):
    K = kicks(load(p))
    anc = [i for i, k in enumerate(K) if lo <= k['F'] <= hi]
    return [K[a:b] for a, b in zip(anc, anc[1:])]


def union(iv):
    t, cs, ce = 0, None, None
    for s, e in sorted(iv):
        if cs is None or s > ce:
            if cs is not None:
                t += ce - cs
            cs, ce = s, e
        else:
            ce = max(ce, e)
    return t + (ce - cs if cs is not None else 0)


def summary(p, a):
    F = frames(p, *a.anchor)
    rows = []
    for i, f in enumerate(F[:-1]):
        t0, t1 = f[0]['s'], F[i + 1][0]['s']
        rows.append(dict(period=t1 - t0, busy=union([(k['s'], min(k['e'], t1)) for k in f]),
                         V=sum(k['V'] for k in f), F=sum(k['F'] for k in f), C=sum(k['C'] for k in f),
                         nR=sum(k['k'] == 'R' for k in f), nC=sum(k['k'] == 'C' for k in f),
                         nCs=sum(k['k'] == 'C' and k['C'] < a.small_us * 1e3 for k in f),
                         Cs=sum(k['C'] for k in f if k['k'] == 'C' and k['C'] < a.small_us * 1e3)))
    m = lambda k: st.median(r[k] for r in rows)  # noqa: E731
    print('%-24s frames %4d  period %6.3f  busy %6.3f  idle %5.3f  V %5.3f F %5.3f C %5.3f sum %6.3f  kicks R %3.0f C %3.0f '
          '(%.0f small = %.3f ms)' % (p.split('/')[-1], len(rows), m('period') / 1e6, m('busy') / 1e6,
                                      (m('period') - m('busy')) / 1e6, m('V') / 1e6, m('F') / 1e6, m('C') / 1e6,
                                      (m('V') + m('F') + m('C')) / 1e6, m('nR'), m('nC'), m('nCs'), m('Cs') / 1e6))


def typical(p, a):
    F = frames(p, *a.anchor)
    best = collections.Counter(tuple(k['k'] for k in f) for f in F).most_common(1)[0][0]
    sel = [f for f in F if tuple(k['k'] for k in f) == best]
    return [dict(k=best[i], **{c: st.median(f[i][c] for f in sel) / 1e3 for c in 'VFC'},
                 off=st.median(f[i]['s'] - f[0]['s'] for f in sel) / 1e3) for i in range(len(best))], len(sel), len(F)


def align(A, B, gap=2.5):
    def cost(x, y):
        if x['k'] != y['k']:
            return 9
        return sum(abs(math.log1p(x[c]) - math.log1p(y[c])) for c in 'VFC')
    n, m = len(A), len(B)
    D = [[0.0] * (m + 1) for _ in range(n + 1)]
    P = [[''] * (m + 1) for _ in range(n + 1)]
    for i in range(1, n + 1):
        D[i][0], P[i][0] = i * gap, 'u'
    for j in range(1, m + 1):
        D[0][j], P[0][j] = j * gap, 'l'
    for i in range(1, n + 1):
        for j in range(1, m + 1):
            D[i][j], P[i][j] = min((D[i - 1][j - 1] + cost(A[i - 1], B[j - 1]), 'd'), (D[i - 1][j] + gap, 'u'),
                                   (D[i][j - 1] + gap, 'l'))
    i, j, out = n, m, []
    while i or j:
        d = P[i][j]
        if d == 'd':
            out.append((i - 1, j - 1)); i -= 1; j -= 1  # noqa: E702
        elif d == 'u':
            out.append((i - 1, None)); i -= 1  # noqa: E702
        else:
            out.append((None, j - 1)); j -= 1  # noqa: E702
    return out[::-1]


def match(pa, pb, a):
    A, na, fa = typical(pa, a)
    B, nb, fb = typical(pb, a)
    print('typical frame: A %d kicks (%d of %d frames), B %d kicks (%d of %d frames)' % (len(A), na, fa, len(B), nb, fb))
    agg = collections.Counter()
    fmt = lambda x: '%s V%7.1f F%7.1f C%7.1f' % (x['k'], x['V'], x['F'], x['C']) if x else ' ' * 33  # noqa: E731
    for ia, ib in align(A, B):
        x = A[ia] if ia is not None else None
        y = B[ib] if ib is not None else None
        if x and y:
            for c in 'VFC':
                agg['matched d' + c + ' us'] += y[c] - x[c]
        else:
            z = x or y
            k = ('A-only ' if x else 'B-only ') + z['k'] + (' small' if z['k'] == 'C' and z['C'] < a.small_us else '')
            agg[k + ' n'] += 1
            agg[k + ' us'] += z['V'] + z['F'] + z['C']
        if a.table:
            d = (y['V'] + y['F'] + y['C'] if y else 0) - (x['V'] + x['F'] + x['C'] if x else 0)
            print('%4s %s | %4s %s | %+8.1f' % (ia if ia is not None else '-', fmt(x), ib if ib is not None else '-', fmt(y), d))
    for k, v in sorted(agg.items()):
        print('  %-26s %9.1f' % (k, v))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('cmd', choices=['summary', 'match'])
    ap.add_argument('files', nargs='+')
    ap.add_argument('--anchor-ms', default='2.0:3.6')
    ap.add_argument('--small-us', type=float, default=30.0)
    ap.add_argument('--table', action='store_true')
    a = ap.parse_args()
    a.anchor = tuple(float(x) * 1e6 for x in a.anchor_ms.split(':'))
    if a.cmd == 'summary':
        for p in a.files:
            summary(p, a)
    else:
        match(a.files[0], a.files[1], a)


if __name__ == '__main__':
    sys.exit(main())
