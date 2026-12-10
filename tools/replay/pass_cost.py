#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""GPU time per render pass and compute encoder of an m4dx-replay run, joined with its M4DX_PASSLOG.

    tools/replay/pass_cost.py <trace> <replay out dir> <passlog> [--first 5] [--top 15] [--cache DIR] [--csv F]

The run must have been recorded with the Metal System Trace template (tools/trace/README.md) *and*
M4DX_PASSLOG set, in the same process. Frames are cut at the replay's own commits (tools/trace/replay_frames.py).
In each frame the trace's render encoders (those with vertex or fragment time), in GPU start order, are matched
one to one with the passlog's render passes (`R` lines and `K c|d|g` clear passes) in submission order; the
frame is skipped if the counts differ. Compute-channel encoders are matched the same way against `C` lines only
when the counts agree (the replay's untraced helper encoders usually make them differ), else they are summed.

Per render pass position (the same position in every frame, which holds when the frame structure repeats):
median V/F time and encoder span, attachments (format, size, samples, load/store, storage, compression), draws,
end reason, the shaders it draws with (`Dp` lines: FNV-1a of VS/PS bytecode, the M4DX_SHADER_DUMP names), and
for each stored attachment what happens to it next (`read`: a later pass loads it or a barrier moves it out of
a write state; `dead`: the next event is a clear, a DontCare/Clear load or a discard, so the store was not
needed). Loads (L) of an attachment whose previous writer stored nothing useful are flagged the same way.
Only Metal API-level data of our own process is used; the trace's table of contents is never exported.
"""
import argparse, collections, csv, os, statistics as st, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, '..', 'trace'))
import metal_trace as mt  # noqa: E402
import replay_frames as rf  # noqa: E402

NS = mt.NS
FMT = {10: 'R8', 20: 'R16Un', 25: 'R16F', 30: 'RG8', 53: 'R32U', 54: 'R32I', 55: 'R32F', 60: 'RG16Un', 65: 'RG16F',
       70: 'RGBA8', 71: 'RGBA8s', 80: 'BGRA8', 81: 'BGRA8s', 90: 'RGB10A2', 92: 'RG11B10F', 93: 'RGB9E5',
       103: 'RG32U', 105: 'RG32F', 110: 'RGBA16Un', 113: 'RGBA16U', 115: 'RGBA16F', 123: 'RGBA32U', 125: 'RGBA32F',
       250: 'D16', 252: 'D32F', 253: 'S8', 260: 'D32FS8', 255: 'D24S8'}
BPP = {10: 1, 20: 2, 25: 2, 30: 2, 53: 4, 54: 4, 55: 4, 60: 4, 65: 4, 70: 4, 71: 4, 80: 4, 81: 4, 90: 4, 92: 4,
       93: 4, 103: 8, 105: 8, 110: 8, 113: 8, 115: 8, 123: 16, 125: 16, 250: 2, 252: 4, 253: 1, 260: 5, 255: 4}
STORAGE = {0: 'shared', 1: 'managed', 2: 'private', 3: 'memoryless'}
# D3D12 states that write an attachment; anything else after a transition out of them counts as a read.
WRITE_STATES = 0x4 | 0x10


def parse_passlog(path):
    frames = collections.defaultdict(list)
    cur = None
    for line in open(path):
        t = line.split()
        if not t:
            continue
        if t[0] == 'S':
            cur = int(t[2])
        if cur is not None:
            frames[cur].append(t)
    return frames


def att_list(t):
    """R line -> [(slot, tex, mip, slice, fmt, load, store)]; the stencil entry `s:LS` uses the depth texture."""
    out, dtex = [], None
    for a in t[3:]:
        p = a.split(':')
        if a.startswith('c') or a.startswith('d:'):
            out.append((p[0], p[1], p[2], p[3], int(p[4]), p[5][0], p[5][1]))
            if p[0] == 'd':
                dtex = p
        elif a.startswith('s:') and dtex is not None:
            out.append(('s', dtex[1], dtex[2], dtex[3], 253, p[1][0], p[1][1]))
    return out


def passes(ev):
    """The passlog's render passes and compute encoders of one frame, in order, with their events' indices."""
    P, C = [], []
    cur = None
    for i, t in enumerate(ev):
        k = t[0]
        if k == 'R':
            cur = dict(kind='R', i=i, w=int(t[1]), h=int(t[2]), atts=att_list(t), ro='ro' in t, ra={}, pso=[],
                       draws=0, end='?')
            P.append(cur)
        elif k == 'Ra' and cur is not None:
            for a in t[1:]:
                s, rest = a.split(':', 1)
                cur['ra'][s] = rest.split(':')
        elif k == 'Dp' and cur is not None:
            if (t[1], t[2]) not in cur['pso']:
                cur['pso'].append((t[1], t[2]))
        elif k == 'r' and cur is not None:
            cur['draws'], cur['end'] = int(t[1]), t[2]
            cur = None
        elif k == 'K' and len(t) > 2 and t[1] in 'cdg':
            if t[1] == 'g':
                P.append(dict(kind='K', i=i, w=0, h=0, atts=[], what='clear group ' + ' '.join(t[2:]), draws=0,
                              end='clear', pso=[], ra={}))
            else:
                tex, mip, sl, f = t[2].split(':')
                w, h = (int(x) for x in t[3].split('x'))
                P.append(dict(kind='K', i=i, w=w, h=h, what='clear-' + t[1], draws=0, end='clear', pso=[], ra={},
                              atts=[('c0' if t[1] == 'c' else 'd', tex, mip, sl, int(f), 'C', 'S')]))
        elif k == 'C':
            C.append(dict(kind='C' + t[1], i=i, disp=[], n=0, end='?'))
        elif k == 'D' and C and len(t) == 3:
            C[-1]['disp'].append((t[1], int(t[2])))
        elif k == 'c' and C:
            C[-1]['n'], C[-1]['end'] = int(t[1]), t[2]
    return P, C


def next_use(frames, order, fi, i, tex):
    """What happens to `tex` after event i of frame order[fi]: 'read', 'dead' or 'none' (two frames scanned)."""
    for k in range(fi, min(fi + 3, len(order))):
        ev = frames[order[k]]
        for t in ev[(i + 1 if k == fi else 0):]:
            c = t[0]
            if c == 'B' and len(t) >= 4 and t[1] == tex:
                b, a = int(t[2], 16), int(t[3], 16)
                if b & WRITE_STATES and a & ~WRITE_STATES:
                    return 'read'
            elif c == 'Z' and t[1] == tex:
                return 'dead'
            elif c == 'K' and len(t) > 2 and t[1] in 'cd' and t[2].split(':')[0] == tex:
                return 'dead'
            elif c == 'R':
                for s, tx, m, sl, f, ld, sto in att_list(t):
                    if tx == tex:
                        return 'read' if ld == 'L' else 'dead'
    return 'none'


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('trace')
    ap.add_argument('out')
    ap.add_argument('passlog')
    ap.add_argument('--first', type=int, default=5)
    ap.add_argument('--top', type=int, default=15)
    ap.add_argument('--process', default='replay')
    ap.add_argument('--cache')
    ap.add_argument('--csv')
    a = ap.parse_args()
    ns = argparse.Namespace(process=a.process, run=1, window=None, frames=1, frame_rule='auto', burst_ms=1.0,
                            strict=False, min_gap_us=5.0, eps_us=1.0, submit_lat_us=100.0, driver=False,
                            cache=a.cache)
    T = mt.Trace(a.trace, ns)
    by = rf.load_commits(a.out)
    off, hit = rf.align(T, by, a.first)
    if off is None or hit < 0.8:
        sys.exit('could not line the trace up with gpu.csv (best match %.0f%% of commits)' % (hit * 100))
    PL = parse_passlog(a.passlog)
    order = sorted(PL)
    frames = sorted(k for k in by if k >= a.first and by[k] and k in PL)
    # Trace encoders per frame.
    enc = collections.OrderedDict()
    for r in T.R:
        key = r['enc'] or ('i%d' % id(r))
        e = enc.get(key)
        if e is None:
            e = enc[key] = dict(s=r['s'], e=r['e'], V=0, F=0, C=0)
        e['e'] = max(e['e'], r['e'])
        c = r['ch'][:1]
        e[c if c in 'VF' else 'C'] += r['d']
    E = sorted(enc.values(), key=lambda e: e['s'])
    span = {k: (min(s for s, _ in by[k]) * NS + off - 2e3, max(x for _, x in by[k]) * NS + off + 2e3) for k in frames}
    rows = collections.defaultdict(lambda: dict(V=[], F=[], span=[], frames=0))
    crows = collections.defaultdict(lambda: dict(C=[], span=[]))
    skipped, cmatched, busy, comp_tot = [], 0, [], []
    for k in frames:
        lo, hi = span[k]
        FE = [e for e in E if lo <= e['s'] < hi]
        RE = [e for e in FE if e['V'] or e['F']]
        CE = [e for e in FE if not (e['V'] or e['F'])]
        P, C = passes(PL[k])
        busy.append(sum(e['V'] + e['F'] + e['C'] for e in FE) / 1e3)
        comp_tot.append(sum(e['C'] for e in CE) / 1e3)
        if len(RE) != len(P):
            skipped.append((k, len(RE), len(P)))
            continue
        for j, (e, p) in enumerate(zip(RE, P)):
            r = rows[j]
            r['V'].append(e['V'] / 1e3)
            r['F'].append(e['F'] / 1e3)
            r['span'].append((e['e'] - e['s']) / 1e3)
            r['frames'] += 1
            r.setdefault('p', p)
            r.setdefault('fi', order.index(k))
        CE2 = [e for e in CE if e['C'] > 3e3]      # drop the ~2.5 us event kicks
        if len(CE2) == len(C):
            cmatched += 1
            for j, (e, c) in enumerate(zip(CE2, C)):
                cr = crows[j]
                cr['C'].append(e['C'] / 1e3)
                cr['span'].append((e['e'] - e['s']) / 1e3)
                cr.setdefault('c', c)
    print('frames %d-%d (%d), aligned on %.0f%% of commits; render-pass count mismatch in %d frames %s' % (
        frames[0], frames[-1], len(frames), hit * 100, len(skipped), skipped[:4]))
    print('channel-time sum per frame (median) %.1f us; compute-channel encoders %.1f us; compute matched in %d '
          'frames' % (st.median(busy), st.median(comp_tot), cmatched))
    if not rows:
        return
    tot = []
    for j, r in rows.items():
        r['Vm'], r['Fm'] = st.median(r['V']), st.median(r['F'])
        r['Sm'] = st.median(r['span'])
        tot.append((r['Vm'] + r['Fm'], j))
    allrt = sum(x for x, _ in tot)
    print('render passes: %d per frame, V+F %.1f us per frame' % (len(rows), allrt))
    tot.sort(reverse=True)
    out = []
    for rank, (vf, j) in enumerate(tot):
        r = rows[j]
        p = r['p']
        atts = []
        bytes_ld = bytes_st = 0
        dead = []
        for s, tex, mip, sl, f, ld, sto in p['atts']:
            ra = p['ra'].get(s if s != 's' else 'd', [])
            samples = int(ra[0]) if ra else 1
            stor = STORAGE.get(int(ra[1]), ra[1]) if ra else '?'
            comp = ('lossy' if ra[2] == '1' else 'lossless') if ra else '?'
            usage = ra[3] if ra else '?'
            w, h = (p['w'], p['h'])
            px = w * h * samples * BPP.get(f, 4)
            bytes_ld += px if ld == 'L' else 0
            fate = ''
            if sto == 'S':
                bytes_st += px
                fate = next_use(PL, order, r['fi'], p['i'], tex)
                if fate == 'dead':
                    dead.append('%s %s' % (s, FMT.get(f, f)))
            atts.append('%s:%s%s%s%s/%s%s %s %s u%s' % (s, FMT.get(f, f), '' if samples == 1 else 'x%d' % samples,
                                                      ' m%s' % mip if mip != '0' else '', ' z%s' % sl if sl != '0' else '',
                                                      ld, sto, stor, comp, usage) + (' ->' + fate if fate else ''))
        row = dict(rank=rank + 1, pos=j, kind=p['kind'], V=round(r['Vm'], 1), F=round(r['Fm'], 1),
                   span=round(r['Sm'], 1), size='%dx%d' % (p['w'], p['h']), draws=p['draws'], end=p['end'],
                   load_MB=round(bytes_ld / 1e6, 2), store_MB=round(bytes_st / 1e6, 2), dead_stores=';'.join(dead),
                   atts=' | '.join(atts), pso=' '.join('%s/%s' % (v[:8], q[:8]) for v, q in p['pso'][:6]) +
                   (' +%d' % (len(p['pso']) - 6) if len(p['pso']) > 6 else ''), npso=len(p['pso']))
        out.append(row)
    for row in out[:a.top]:
        print('#%-2d pos %-3d %s V %7.1f F %7.1f span %7.1f us  %s draws %-4d end %-14s ld %.1f st %.1f MB%s' % (
            row['rank'], row['pos'], row['kind'], row['V'], row['F'], row['span'], row['size'], row['draws'],
            row['end'], row['load_MB'], row['store_MB'], '  DEAD STORE ' + row['dead_stores'] if row['dead_stores'] else ''))
        print('      %s' % row['atts'])
        print('      pso(%d) %s' % (row['npso'], row['pso']))
    dl = [r for r in out if r['dead_stores']]
    print('passes with a dead store: %d of %d (V+F %.1f us), stored MB in them %.1f' % (
        len(dl), len(out), sum(r['V'] + r['F'] for r in dl), sum(r['store_MB'] for r in dl)))
    if crows:
        cl = sorted(crows.items(), key=lambda kv: -st.median(kv[1]['C']))
        print('compute encoders (matched frames), top:')
        for j, cr in cl[:a.top]:
            c = cr['c']
            ds = collections.Counter(h for h, _ in c['disp'])
            print('  pos %-3d %-3s C %7.1f us span %7.1f  dispatches %d  %s' % (
                j, c['kind'], st.median(cr['C']), st.median(cr['span']), len(c['disp']),
                ' '.join('%s x%d' % (h[:8], n) for h, n in ds.most_common(4))))
    if a.csv:
        with open(a.csv, 'w', newline='') as f:
            w = csv.DictWriter(f, fieldnames=list(out[0].keys()))
            w.writeheader()
            w.writerows(out)


if __name__ == '__main__':
    main()
