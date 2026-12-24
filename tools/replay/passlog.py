#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Summarises an M4DX_PASSLOG file (src/unix/src/passlog.rs) per frame.

Usage: passlog.py LOG [--frames A-B] [--gpu OUT/gpu.csv] [--dump FRAME]
Per frame: render encoders (and their load/store), clear passes, compute encoders, queue and
producer barriers, ECL barrier encoders (ecl_folded: calls without one, M4DX_ECL_FOLD, whose first encoders wait
instead: in queue_barriers, where the encoder's own wait never was), fence waits/signals, carried passes (K), UAV barriers kept inside a
pass (h), pipelines created (A lines, with how many only read UAVs from vertex-side stages); consecutive render encoders with identical
attachments and what separated them; clears whose target is the next pass's attachment.
"""
import argparse
import collections
import statistics
import sys

BPP = {  # MTLPixelFormat -> bytes per pixel (common ones)
    10: 1, 30: 2, 25: 2, 53: 4, 54: 4, 55: 4, 60: 4, 62: 4, 65: 4, 70: 4, 71: 4, 80: 4, 81: 4, 90: 4, 92: 4, 93: 4,
    94: 4, 103: 8, 105: 8, 110: 8, 112: 8, 113: 8, 115: 8, 123: 16, 124: 16, 125: 16, 252: 4, 253: 4, 260: 5, 250: 2,
    20: 2, 22: 2, 23: 2, 24: 2, 40: 2, 43: 2, 13: 1, 12: 1, 11: 1, 14: 1, 64: 4,
}


def parse(path):
    frames = collections.defaultdict(list)
    cur = None
    for line in open(path):
        t = line.split()
        if not t:
            continue
        if t[0] == 'S':
            cur = int(t[2])
        if cur is None:
            continue
        frames[cur].append(t)
    return frames


def atts(r):
    """(key set, list of (slot, tex, mip, slice, fmt, ls), w, h) from an R line."""
    w, h = int(r[1]), int(r[2])
    out = []
    for a in r[3:]:
        if a.startswith('c') or a.startswith('d:'):
            p = a.split(':')
            slot = p[0]
            out.append((slot, p[1], p[2], p[3], int(p[4]), p[5]))
    key = tuple(sorted((s, t, m, sl) for s, t, m, sl, f, ls in out))
    return key, out, w, h


def analyse(ev):
    st = collections.Counter()
    seq = []  # render-ish encoders with what came before them
    between = set()
    last_r = None
    clears = []  # (index in seq, tex)
    for t in ev:
        k = t[0]
        if k == 'S':
            st['submits'] += 1
            between.add('submit')
        elif k == 'X' and t[1:] == ['f']:
            st['ecl_folded'] += 1
        elif k == 'X':
            st['ecl_barriers'] += 1
            if t[1:] == ['k']:  # this call's `X f` got an encoder after all
                st['ecl_folded'] -= 1
        elif k == 'L':
            st['lists'] += 1
            between.add('list')
        elif k == 'R':
            st['render'] += 1
            key, out, w, h = atts(t)
            for s, tex, m, sl, f, ls in out:
                st['att_' + ls] += 1
            seq.append(('R', key, out, w, h, frozenset(between)))
            between = set()
        elif k == 'r':
            st['draws'] += int(t[1])
            if seq and seq[-1][0] == 'R':
                seq[-1] = seq[-1] + (t[2], int(t[1]))
        elif k == 'K' and len(t) == 1:
            st['carried'] += 1
        elif k == 'h':
            st['uav_barriers_kept_in_pass'] += 1
        elif k == 'A':
            # A <geo access> <geo writes> <ps access> <writes>: a pipeline created in this frame.
            st['pipelines_created'] += 1
            st['pipelines_geo_uav_read_only'] += t[1] == '1' and t[2] == '0'
        elif k == 'K':
            st['clear_' + t[1]] += 1
            if t[1] in 'cd':
                tex = t[2].split(':')[0]
                seq.append(('K', t[1], tex, t[2], t[3], frozenset(between)))
            between = set()
            between.add('clear')
        elif k == 'C':
            st['compute'] += 1
            between.add('compute' if t[1] == 'd' else 'copy')
        elif k == 'T':
            between.add('copy')
        elif k == 'I':
            st['internal_full_barrier'] += 1
        elif k == 'B':
            st['d3d_barriers'] += 1
            between.add('barrier')
        elif k == 'Q':
            st['queue_barriers'] += 1
        elif k == 'q':
            st['inpass_barriers'] += 1
        elif k == 'P':
            st['producer_barriers'] += 1
        elif k == 'W':
            st['fence_waits'] += 1
            between.add('wait')
        elif k == 'G':
            st['signals'] += 1
        elif k == 'Z':
            st['discard_op_kind' + t[2]] += 1
        elif k == 'N':
            st['dontcare_load_src' + t[3]] += 1
        elif k == 'O':
            st['dontcare_store_why' + t[3]] += 1
    # same-attachment consecutive render encoders
    same = collections.Counter()
    prevR = None
    for i, e in enumerate(seq):
        if e[0] == 'R':
            if prevR is not None and prevR[1] == e[1] and e[1]:
                why = '+'.join(sorted(e[5])) or 'none'
                same[why] += 1
                st['same_att_pairs'] += 1
                bytes_ = sum(BPP.get(f, 4) for s, tex, m, sl, f, ls in e[2]) * e[3] * e[4]
                st['same_att_bytes'] += bytes_
            prevR = e
        else:
            prevR = None if e[0] == 'K' else prevR
    # clears followed (next render encoder using the texture) by a pass
    fold = collections.Counter()
    for i, e in enumerate(seq):
        if e[0] != 'K':
            continue
        for j in range(i + 1, min(i + 6, len(seq))):
            n = seq[j]
            if n[0] == 'R' and any(tex == e[2] for s, tex, m, sl, f, ls in n[2]):
                fold['next_pass' if j == i + 1 else 'later_pass'] += 1
                gap = '+'.join(sorted(n[5])) or 'none'
                fold['gap:' + gap] += 1
                break
            if n[0] == 'K' and n[2] == e[2]:
                fold['recleared'] += 1
                break
        else:
            fold['no_pass_soon'] += 1
    return st, same, fold, seq


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('log')
    ap.add_argument('--frames', default='1-59')
    ap.add_argument('--dump', type=int)
    a = ap.parse_args()
    frames = parse(a.log)
    lo, hi = map(int, a.frames.split('-'))
    if a.dump is not None:
        st, same, fold, seq = analyse(frames[a.dump])
        for e in seq:
            if e[0] == 'R':
                print('R', e[3], 'x', e[4], ' '.join(f'{s}:{tex[-5:]}:{m}:{sl}:f{f}:{ls}' for s, tex, m, sl, f, ls in e[2]),
                      '| after', ','.join(sorted(e[5])), '| draws', e[7] if len(e) > 7 else '?', 'end', e[6] if len(e) > 6 else '?')
            else:
                print('K', e[1], e[3], e[4], '| after', ','.join(sorted(e[5])))
        return
    per = collections.defaultdict(list)
    sames = collections.Counter()
    folds = collections.Counter()
    n = 0
    for f in range(lo, hi + 1):
        if f not in frames:
            continue
        st, same, fold, _ = analyse(frames[f])
        n += 1
        for k in set(st) | set(per):
            per[k].append(st.get(k, 0))
        sames.update(same)
        folds.update(fold)
    print(f'frames {lo}-{hi} ({n}); per-frame median (min-max)')
    for k in sorted(per):
        v = per[k]
        print(f'  {k:24s} {statistics.median(v):10.0f}  ({min(v)}-{max(v)})')
    print('same-attachment consecutive render encoders, per frame, by what separated them:')
    for k, v in sames.most_common():
        print(f'  {v / n:6.1f}  {k}')
    print('clears (K c/d) and the next pass using the cleared texture, per frame:')
    for k, v in folds.most_common():
        print(f'  {v / n:6.1f}  {k}')


if __name__ == '__main__':
    sys.exit(main())
