#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""How far back is the encoder a needed transition waits for? (research/res_waits.md)
Input: an M4DX_PASSLOG of the diagnostic branch res-waits-census (barrier-ceiling-diag + an `Nx <op> w:<keys>
r:<keys>` line per command) run with M4DX_BARRIER_CENSUS=1 M4DX_CENSUS_ACCESS=1.
A needed transition is one whose `Nf t` flush was caused by the next command accessing its resource. Its
dependency is the encoder that last wrote the resource in the same ExecuteCommandLists call on that queue (plus,
when the consumer writes it, the encoders that read it since). Per needed transition: encoder distance and the
writer/consumer kinds (R render incl. clear passes, C dispatch, T copy, I internal). Per consumer encoder: its
nearest such dependency is the same encoder, the previous encoder of the writer's kind ("adjacent": a queue
barrier in the writer's stages waits for nothing else), or further back with same-kind work between ("far":
only these can gain from a resource-scoped wait). Medians per frame over frames A-B (default 20-39).
usage: writer_census.py LOG [A-B]"""
import sys, collections, statistics
log = sys.argv[1]
fa, fb = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else '20-39').split('-'))
per = collections.defaultdict(collections.Counter)  # frame -> counter
encs_per = collections.defaultdict(collections.Counter)

class Q:
    def __init__(s):
        s.frame = None; s.call = 0; s.enc = -1; s.kinds = []; s.work = []  # work items (draws/dispatches) per encoder
        s.lastw = {}; s.lastr = {}; s.full = -10**9; s.pending = []; s.held = []; s.need_next = None
        s.near = {}; s.why = collections.defaultdict(int)
qs = collections.defaultdict(Q)
q = None; frame = None

def kind_of(t):
    if t[0] in ('R', 'K'): return 'R'
    if t[0] == 'C': return 'C' if t[1] == 'd' else 'T'
    return 'I'

def resolve(st, enc):
    # assign pending commands to encoder enc
    for cmd in st.pending:
        w, r, need = cmd
        if need is not None:
            classify(st, enc, need, w, r)
        for k in r:
            if k not in w:
                st.lastr.setdefault(k, set()).add((st.call, enc))
        for k in w:
            st.lastw[k] = (st.call, enc); st.lastr.pop(k, None)
    st.pending = []

def classify(st, cenc, need, w, r):
    if frame is None or not (fa <= frame <= fb): return
    c = per[frame]
    ck = st.kinds[cenc] if 0 <= cenc < len(st.kinds) else '?'
    best = None  # nearest dependency (encoder index) over the needed transitions of this command
    for res in need:
        deps = []
        if res in st.lastw: deps.append(st.lastw[res])
        if res in w:  # write after read: earlier readers too
            deps += list(st.lastr.get(res, ()))
        deps = [d for d in deps if d[0] == st.call]
        c['needed_tr'] += 1
        if not deps:
            c['dep_earlier_call_or_none'] += 1; continue
        d = max(e for _, e in deps)
        if d < st.full:
            c['dep_ordered_by_full_barrier'] += 1; continue
        if d == cenc:
            c['dep_same_encoder'] += 1; best = max(best if best is not None else -1, d); continue
        wk = st.kinds[d]
        between = st.kinds[d + 1:cenc]
        same = sum(1 for k in between if (k == wk) or (wk in 'TI') or (k in 'TI'))
        dist = cenc - d
        c['dist_%s' % ('1' if dist == 1 else '2' if dist == 2 else '3-4' if dist <= 4 else '5-9' if dist <= 9 else '10+')] += 1
        c['pair_%s%s' % (wk, ck)] += 1
        if same == 0:
            c['nothing_same_kind_between'] += 1
        else:
            c['same_kind_between'] += 1
            c['pair_far_%s%s' % (wk, ck)] += 1
            c['work_between'] += sum(st.work[i] for i in range(d + 1, cenc) if st.kinds[i] == wk)
        best = max(best if best is not None else -1, d)
    if best is not None:
        key = (st.call, cenc)
        st.near[key] = max(st.near.get(key, -1), best)

encsum = collections.defaultdict(collections.Counter)
FAR = []  # (encoder distance, draws/dispatches between, consumer's draws/dispatches)
def enc_summary(st, fr):
    if fr is None or not (fa <= fr <= fb): st.near = {}; st.why.clear(); return
    c = encsum[fr]
    for (call, cenc), d in st.near.items():
        if call != st.call: continue
        c['enc_with_needed_tr'] += 1
        if d == cenc: c['enc_nearest_same_encoder'] += 1; continue
        wk = st.kinds[d]
        same = sum(1 for k in st.kinds[d + 1:cenc] if k == wk or wk in 'TI' or k in 'TI')
        other = st.why[(call, cenc)] & ~0x18  # anything but transition bits in its waits
        if same == 0:
            c['enc_nearest_adjacent_same_kind'] += 1
        else:
            c['enc_nearest_far'] += 1
            c['enc_nearest_far_%s%s' % (wk, st.kinds[cenc])] += 1
            if other & 0x2: c['enc_far_but_uav_needed_too'] += 1
            if other & 0x200: c['enc_far_but_rt_order_too'] += 1
            if other & ~(0x2 | 0x200): c['enc_far_but_other_origin_%x' % (other & ~(0x2|0x200))] += 1
            c['enc_far_same_kind_encoders_between'] += same
            FAR.append((cenc - d, sum(st.work[i] for i in range(d + 1, cenc)), st.work[cenc]))
    st.near = {}; st.why.clear()

for line in open(log):
    t = line.split()
    if not t: continue
    k = t[0]
    if k == 'S':
        if q is not None: resolve(qs[q], qs[q].enc)
        if t[1] in qs: enc_summary(qs[t[1]], qs[t[1]].frame)
        q = t[1]; frame = int(t[2]); st = qs[q]; st.frame = frame
        st.call += 1; st.enc = -1; st.kinds = []; st.work = []; st.full = -10**9; st.held = []; st.need_next = None
        continue
    if q is None: continue
    st = qs[q]
    if k in ('R', 'K') or (k == 'C') or k == 'I':
        st.enc += 1; st.kinds.append(kind_of(t)); st.work.append(0)
        resolve(st, st.enc)
        if k == 'I' or (k == 'C' and t[1] == 't' and t[-1] != 'n'):
            st.full = st.enc
        if frame is not None and fa <= frame <= fb: encs_per[frame][st.kinds[-1]] += 1
    elif k == 'T' and t[-1] != 'n':
        st.full = st.enc
    elif k == 'M' and t[1] in ('Q', 'q', 'v', 'e'):
        st.why[(st.call, st.enc)] |= int(t[4], 16)
    elif k == 'D':
        if st.enc >= 0: st.work[st.enc] += 1
    elif k == 'r':
        if st.enc >= 0: st.work[st.enc] += int(t[1])
    elif k == 'B' and t[1] != '0':
        st.held.append(int(t[1], 16))
    elif k == 'Nf':
        if t[1] == 't': st.need_next = set(st.held)
        st.held = []
    elif k == 'Nx':
        resolve(st, st.enc)  # the previous command stayed in the open encoder
        w = set(int(x, 16) for x in t[2][2:].split(',') if x)
        r = set(int(x, 16) for x in t[3][2:].split(',') if x)
        need = None
        if st.need_next is not None:
            need = st.need_next & r
            st.need_next = None
        st.pending.append((w, r, need))

for qq in qs.values(): enc_summary(qq, getattr(qq, 'frame', None))
for k in sorted({k for c in encsum.values() for k in c}):
    print('%-40s %8.1f' % (k, statistics.median(encsum[f][k] for f in sorted(per))))
if FAR:
    print('far encoders: distance median %s max %s; draws/dispatches between median %s; consumer draws median %s' % (
        statistics.median(x[0] for x in FAR), max(x[0] for x in FAR), statistics.median(x[1] for x in FAR), statistics.median(x[2] for x in FAR)))
keys = sorted({k for c in per.values() for k in c})
fr = sorted(per)
print('frames', fr[0], '-', fr[-1], len(fr))
for k in keys:
    print('%-32s %8.1f' % (k, statistics.median(per[f][k] for f in fr)))
for k in 'RCTI':
    print('encoders_%s %8.1f' % (k, statistics.median(encs_per[f][k] for f in fr)))
