#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Per render pass: load/store of every attachment vs what the pass's draws do to it (passlog `Dz`).

    frag_audit.py PASSLOG [--frames 5-59] [--frame N]

Per pass position (frames with the modal pass count only): attachments with load/store, the union of the
draws' attachment use (depth test/write, stencil test/write, blend-with-destination, write mask, scissor),
then per plane: `unused` (no draw tests or writes it: its Load and its Store are both waste), `ro` (tested,
never written: Store is a no-op), `ovr?` (colour: no draw blends, full write mask, full scissor: an overwrite
candidate whose coverage the passlog can't prove). Bytes are uncompressed attachment sizes. Read a log taken
without M4DX_ATT_TRIM; `L1_trim` is the most the switch could save: it leaves passes alone that another list of
the call may continue, layered views, and attachments that were undefined or had a clear pending.
"""
import argparse, collections, os, statistics as st, sys
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(HERE, '..', 'trace'))
from pass_cost import parse_passlog, att_list, FMT, BPP, next_use  # noqa: E402


def passes(ev):
    P, cur = [], None
    for i, t in enumerate(ev):
        k = t[0]
        if k == 'R':
            cur = dict(i=i, w=int(t[1]), h=int(t[2]), atts=att_list(t), ro='ro' in t, use=0, wm=0, wm_all=None,
                       sc_partial=False, draws=0, end='?', dz=[], ra={})
            P.append(cur)
        elif k == 'Ra' and cur is not None:
            for a in t[1:]:
                s, rest = a.split(':', 1)
                cur['ra'][s] = rest.split(':')
        elif k == 'Dz' and cur is not None:
            use, wm, ro = int(t[1], 16), int(t[2], 16), int(t[3])
            x, y, w, h = (int(v) for v in t[4].split(','))
            # A read-only DSV turns the pipeline's writes off.
            if ro & 1: use &= ~2
            if ro & 2: use &= ~8
            cur['use'] |= use
            cur['wm_all'] = wm if cur['wm_all'] is None else (cur['wm_all'] & wm)
            cur['wm'] |= wm
            if (x, y, w, h) != (0, 0, cur['w'], cur['h']):
                cur['sc_partial'] = True
            cur['dz'].append(t[1:])
        elif k == 'r' and cur is not None:
            cur['draws'], cur['end'] = int(t[1]), t[2]
            cur = None
        elif k == 'K':
            P.append(dict(i=i, clear=True, line=' '.join(t)))
    return P


def plane_bytes(p, slot, f):
    ra = p['ra'].get(slot) or (p['ra'].get('d') if slot == 's' else None)
    w, h = p['w'], p['h']
    if f == 260:  # D32FS8: depth 4 bytes + stencil 1 byte, split per attachment
        return w * h * 4
    return w * h * BPP.get(f, 4)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('log')
    ap.add_argument('--frames', default='5-59')
    ap.add_argument('--frame', type=int)
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.frames.split('-'))
    frames = parse_passlog(a.log)
    order = sorted(frames)
    per = {}
    for fi, f in enumerate(order):
        if not lo <= f <= hi:
            continue
        P = [p for p in passes(frames[f]) if not p.get('clear')]
        for p in P:
            for (s, tex, m, sl, fmt, ld, sto) in p['atts']:
                p.setdefault('fate', {})[s] = next_use(frames, order, fi, p['i'], tex) if sto == 'S' else '-'
        per[f] = P
    counts = collections.Counter(len(v) for v in per.values())
    modal = counts.most_common(1)[0][0]
    fs = [f for f in per if len(per[f]) == modal]
    print('frames %d, modal render passes %d (%d frames)' % (len(per), modal, len(fs)))
    pick = a.frame if a.frame in per else fs[len(fs) // 2]
    tot = collections.Counter()
    rows = []
    for pos in range(modal):
        p = per[pick][pos]
        # The use union must hold in every frame at this position: take the union over frames.
        use = 0
        wm_all = 0xffffffff
        scp = False
        for f in fs:
            q = per[f][pos]
            use |= q['use']
            wm_all &= q['wm_all'] if q['wm_all'] is not None else 0
            scp |= q['sc_partial']
        notes = []
        for (s, tex, m, sl, fmt, ld, sto) in p['atts']:
            b = plane_bytes(p, s, fmt) if s != 's' else p['w'] * p['h']
            if s == 'd':
                used, written = use & 1, use & 2
            elif s == 's':
                used, written = use & 4, use & 8
            else:
                i = int(s[1:])
                used, written = (use >> (8 + i)) & 1, (wm_all >> (4 * i)) & 0xf
            cls = ''
            if s in ('d', 's'):
                if not used and not written:
                    cls = 'unused'
                elif not written:
                    cls = 'ro'
            else:
                wm_any = 0
                for f in fs:
                    wm_any |= per[f][pos]['wm']
                full = ((wm_all >> (4 * i)) & 0xf) == 0xf
                if (wm_any >> (4 * i)) & 0xf == 0:
                    cls = 'unused'
                elif not used and full and not scp and not (use & 5) and not (use & 0x30):
                    cls = 'ovr?'
            fate = p['fate'].get(s, '-')
            if ld == 'L':
                tot['load'] += b
                if cls == 'unused': tot['load_unused_' + s[0]] += b
                if cls == 'ovr?': tot['load_ovr'] += b
            if s in ('d', 's') and cls == 'unused' and not (use & 0xf):
                tot['L1_trim'] += b * ((ld == 'L') + (sto == 'S'))
            if s[0] == 'c' and cls == 'unused':
                tot['L1_trim'] += b * ((ld == 'L') + (sto == 'S'))
            if s in ('d', 's') and (use & 0xf) and cls in ('unused', 'ro'):
                tot['L2_store_dc'] += b * (sto == 'S')
                if cls == 'unused': tot['L2_load_dc'] += b * (ld == 'L')
            if sto == 'S':
                tot['store'] += b
                if cls in ('unused', 'ro'): tot['store_nowrite_' + s[0]] += b
            notes.append('%s:%s/%s%s%s%s' % (s, FMT.get(fmt, fmt), ld, sto, ('[' + cls + ']') if cls else '', '' if fate in ('read', '-') else '->' + fate))
        rows.append('%2d %4dx%-4d %3d %-12s use=%03x%s %s' % (pos, p['w'], p['h'], p['draws'], p['end'], use, ' sc' if scp else '', '  '.join(notes)))
    print('\n'.join(rows))
    print('per frame (frame %d), MB uncompressed:' % pick)
    for k in sorted(tot):
        print('  %-20s %8.1f' % (k, tot[k] / 1e6))


if __name__ == '__main__':
    main()
