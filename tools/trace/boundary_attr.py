#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""boundary_attr.py: attributes the GPU idle gaps between encoders and command buffers of an m4dx-replay
Metal System Trace to M4DX causes (list / chunk / ExecuteCommandLists boundaries, barrier encoders, queue
barriers and their stages, M4DX's own full-barrier encoders, timestamps).

    M4DX_PASSLOG=pl.log M4DX_PASSLOG_LABELS=1 xcrun xctrace record --template 'Metal System Trace' --no-prompt \
        --output t.trace --launch -- m4dx-replay <cap> <out> --no-images --uav-barriers
    boundary_attr.py t.trace A:B FRAMES pl.log [MIN_GAP_US] [--cache DIR]

A:B is the window in trace seconds (frames 1..N of the replay; see README.md), FRAMES the number of frames in
it. M4DX_PASSLOG_LABELS=1 labels every encoder m4dx#<n> and writes `# <n> <site>` to the passlog (<site>: c/r
and the queue.rs line of the encoder's creation when the labels were added: c2928 dispatch, r3538 render pass,
c3214/c3228 copies, c1853 M4DX copy-texture helpers, c1030 ExecuteCommandLists barrier, c1043 end-of-list
barrier, r2703/r2775/r2900 clears). Only "queued" gaps are attributed (the next work was already submitted);
cpu-late gaps are the replayer's own CPU time. Gaps next to an unattributed n/a kick or a
DriverCmdBufLevelTimestamp interval are timestamp writes and resolveCounterHeap stalls."""
import sys, re, collections, importlib.util, argparse
import os
spec = importlib.util.spec_from_file_location('mt', os.path.join(os.path.dirname(os.path.abspath(__file__)), 'metal_trace.py'))
mt = importlib.util.module_from_spec(spec); spec.loader.exec_module(mt)
argv = sys.argv[1:]
cache = None
if '--cache' in argv:
    i = argv.index('--cache'); cache = argv[i + 1]; del argv[i:i + 2]
if len(argv) < 4:
    sys.exit(__doc__)
trace, window, frames, plog = argv[0], argv[1], int(argv[2]), argv[3]
mingap = float(argv[4]) if len(argv) > 4 else 0.3
a = argparse.Namespace(process='replay', run=1, window=window, frames=frames, frame_rule='auto', burst_ms=1.0,
                       strict=False, min_gap_us=mingap, eps_us=1.0, submit_lat_us=100.0, driver=True,
                       cache=cache)
T = mt.Trace(trace, a)
G, small = mt.gaps(T)
lines = open(plog).read().split('\n')
pos = {}
for i, l in enumerate(lines):
    if l.startswith('# '):
        t = l.split()
        pos[int(t[1])] = (i, t[2])
def lab(r):
    m = re.search(r'm4dx#(\d+)', r['lab'] or '')
    return int(m.group(1)) if m else None
KIND = {'c2928': 'disp', 'r3538': 'render', 'c3214': 'copy', 'c3228': 'copy', 'c1853': 'int', 'c1030': 'eclbar', 'c1043': 'tailbar',
        'ts_bar': 'tsbar', 'ts_copy': 'tscopy', 'r2703': 'clear', 'r2775': 'clear', 'r2900': 'clear'}
def kind(n):
    if n is None: return '?'
    k = pos.get(n, (None, '?'))[1]
    return KIND.get(k, k)
def ch(r):
    return 'R' if r['ch'][:4] in ('Vert', 'Frag') else 'C'
rows = []
for g in G:
    cls = g['cls']
    if cls.startswith('cpu-late') or 'just before' in cls:
        continue
    p, n = g['prev'], g['next']
    lp, ln = lab(p), lab(n)
    tsx = (p['unattr'] or n['unattr'] or 'DriverCmdBuf' in p['lab'] or 'DriverCmdBuf' in n['lab'] or kind(ln) == 'tscopy')
    toks = collections.Counter(); qnext = []; pend = None; between = []
    if lp is not None and ln is not None and lp in pos and ln in pos and pos[lp][0] < pos[ln][0]:
        i0, i1 = pos[lp][0], pos[ln][0]
        for l in lines[i0 + 1:i1]:
            t = l.split()
            if not t: continue
            if t[0] == '#': between.append(KIND.get(t[2], t[2]))
            toks[t[0]] += 1
            if t[0] == 'B' and t[1] == '0' and t[2] == '0': toks['alias'] += 1
            elif t[0] == 'B' and t[2] == '0': toks['fromcommon'] += 1
            elif t[0] == 'B' and t[1] == '0' and t[2] == '8': toks['uavb'] += 1
            if t[0] in ('r', 'c') and len(t) >= 3: pend = t[2]
        for l in lines[i1 + 1:i1 + 6]:
            t = l.split()
            if t and t[0] in ('Q', 'v', 'I'): qnext.append(' '.join(t[:3]))
            if t and t[0] in ('r', 'c', '#', 'L'): break
    if tsx:
        cause = 'timestamp write/resolve'
    elif lp is None or ln is None:
        cause = 'unlabelled'
    else:
        parts = []
        if toks['S']: parts.append('ECL call')
        if toks['U']: parts.append('chunk commit')
        if toks['L'] and not toks['S'] and not toks['U']: parts.append('list')
        if toks['w']: parts.append('ts write')
        if 'tailbar' in between: parts.append('tail barrier')
        if 'eclbar' in between: parts.append('ECL barrier enc')
        if any(x.startswith('I') for x in qnext) or kind(lp) == 'int': parts.append('internal(full)')
        q = [x for x in qnext if x.startswith('Q')]
        if q: parts.append('Q ' + ('All' if any(x.split()[1] == '7fffffffffffffff' for x in q) else 'narrow'))
        if any(x.startswith('v') for x in qnext): parts.append('geo wait')
        if toks['alias']: parts.append('ALIAS')
        if toks['fromcommon']: parts.append('fromCOMMON')
        if toks['uavb']: parts.append('UAVb')
        if not q and not parts: parts.append('no barrier')
        cause = ' + '.join(parts)
    trans = '%s>%s' % (('R' if kind(lp) in ('render', 'clear') else 'C') if lp is not None else ch(p), ('R' if kind(ln) in ('render', 'clear') else 'C') if ln is not None else ch(n))
    bnd = 'CB' if p['cb'] != n['cb'] else ('ENC' if p['enc'] != n['enc'] else 'SAME')
    rows.append(dict(gap=g['gap'] / 1e3, cls=cls, cause=cause, trans=trans, bnd=bnd, pend=pend, kp=kind(lp), kn=kind(ln)))
nf = frames
def table(key, title):
    agg = collections.defaultdict(lambda: [0, 0.0])
    for r in rows:
        k = key(r); agg[k][0] += 1; agg[k][1] += r['gap']
    print('\n' + title)
    print('  %-70s %8s %9s %8s' % ('', 'n/frame', 'ms/frame', 'mean us'))
    for k, (c, s) in sorted(agg.items(), key=lambda x: -x[1][1]):
        print('  %-70s %8.2f %9.4f %8.1f' % (k[:70], c / nf, s / 1e3 / nf, s / c))
    tot = sum(v[1] for v in agg.values()); print('  %-70s %8.2f %9.4f' % ('total', len(rows) / nf, tot / 1e3 / nf))
table(lambda r: r['cls'], 'by metal_trace class (queued only, gaps >= %.1f us)' % mingap)
table(lambda r: '%s | %s' % (r['bnd'], r['cause']), 'by boundary | cause')
table(lambda r: '%s | %s | %s>%s | prev end %s' % (r['bnd'], r['cause'], r['kp'], r['kn'], r['pend']), 'detailed')
