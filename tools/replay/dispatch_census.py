#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Dispatch-level census of compute encoders, per frame, from an M4DX_PASSLOG file (research/dispatch_overlap.md).

Needs the passlog's `D <cs hash> <threadgroups>` lines (one per dispatch) and `e <after>` lines (an encoder
barrier Dispatch|Blit -> Dispatch before the next dispatch of an open compute encoder). With a log of a run with
M4DX_UAV_RESOURCE=1 (#219: `a <stages> <write> <keys>` and `s <keys>` after each dispatch) it also says which of
those barriers order dispatches that touch common resources.

Medians over frames A-B (default 20-39):
  compute_enc / dispatches / dispatches_per_enc   app compute encoders ("C d", or a copy encoder that dispatches)
  pairs            consecutive dispatches in one encoder
  pairs_ebar       ... with an encoder barrier between them (Sync::app_continue)
  ebar_<why>       ... by the D3D12 barriers recorded between them: uav (NULL UAV barrier), from_uav (a transition
                   out of UNORDERED_ACCESS), trans (another transition), copy (a copy in between), none
  ebar_after_<s>   ... by the barrier's 'after' stages: dispatch (includes Dispatch/Blit), render_only (no
                   compute stage: the earlier dispatches of the encoder aren't producers)
  ebar_indep       ... (#219 log) the dispatches before the barrier (since the last encoder barrier) and the
                   one after share no resource that either writes, and no transitioned resource: the barrier
                   only orders independent work. ebar_conflict / ebar_unknown (some binding resolved to "any").
  lazy_ebar        encoder barriers a lazy rule would keep: a barrier is issued only before the first dispatch
                   (until the next one issued) that conflicts with a dispatch before a recorded D3D12 barrier.
  split_<why>      a compute encoder ended and the next encoder is a compute encoder again (no render pass in
                   between): why the first ended (c line), and whether a list (L) or call (S) boundary
                   separates them.
usage: dispatch_census.py LOG [A-B]"""
import sys, collections, statistics

DISP, BLIT = 0x8000000, 0x10000000  # MTLStageDispatch, MTLStageBlit
log = sys.argv[1]
a, b = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else '20-39').split('-'))
frames = collections.defaultdict(collections.Counter)
per_enc = []
sizes = []


class Disp:
    def __init__(self, h, g):
        self.h, self.g = h, g
        self.uav = set()      # resources it may access through UAVs
        self.wr = set()       # ... and may write
        self.srv = set()
        self.known = False    # an `a` or `s` line came


def conflict(d, pre, trans):
    """'any' if unknown, True if d and the dispatches in pre touch a common resource one of them writes
    (or one a transition named), False if independent."""
    keys_d = d.uav | d.srv
    if 0 in keys_d or any(0 in (p.uav | p.srv) for p in pre):
        return 'any'
    for p in pre:
        if d.wr & (p.uav | p.srv) or p.wr & keys_d:
            return True
        if trans & (p.uav | p.srv) and trans & keys_d:
            return True
    return False


f = None
enc = None            # dispatches of the open compute encoder
last_end = None       # (reason, boundary) of the last compute encoder end, if nothing rendered since
boundary = ''
between = []          # events since the last dispatch in the open encoder
pend = None           # the last dispatch, until its a/s lines are in: (dispatch, events before it, frame counter)
seg = []              # dispatches since the last encoder barrier M4DX emitted
lz_seg, lz_pre, lz_trans = [], [], set()   # the lazy rule's state


def finalize():
    """Classifies the last dispatch (its a/s lines are in) against the earlier ones of its encoder."""
    global pend, seg, lz_seg, lz_pre, lz_trans
    if pend is None:
        return
    d, btw, c, first = pend
    pend = None
    if first:
        seg, lz_seg, lz_pre, lz_trans = [d], [d], [], set()
        return
    ebar = any(e[0] == 'e' for e in btw)
    copy = any(e[0] in ('T', 'Y') for e in btw)
    trans = {e[1] for e in btw if e[0] == 'B' and e[1] != 0}
    if ebar:
        r = 'any' if copy else conflict(d, seg, trans)
        c['ebar_' + {True: 'conflict', False: 'indep', 'any': 'unknown'}[r]] += 1
        seg = [d]
    else:
        seg.append(d)
    if copy:
        c['lazy_ebar'] += 1
        lz_seg, lz_pre, lz_trans = [d], [], set()
        return
    if ebar:
        lz_pre = list(lz_seg)
        lz_trans |= trans
    if lz_pre:
        if conflict(d, lz_pre, lz_trans) is not False:
            c['lazy_ebar'] += 1
            lz_seg, lz_pre, lz_trans = [d], [], set()
            return
    lz_seg.append(d)


for line in open(log):
    t = line.split()
    if not t:
        continue
    k = t[0]
    if k not in ('a', 's', 'x'):
        finalize()
    if k == 'S':
        f = int(t[2])
        boundary = 'call'
        continue
    if f is None or not (a <= f <= b):
        continue
    c = frames[f]
    if k == 'L':
        if boundary != 'call':
            boundary = 'list'
    elif k == 'R' or k == 'K':
        last_end = None
    elif k == 'C':
        if last_end is not None and t[1] == 'd':
            why, bd = last_end
            c['split_' + why + ('_' + bd if bd else '')] += 1
            c['split'] += 1
        last_end = None
        enc, between = [], []
        boundary = ''
    elif k == 'c':
        if enc:
            c['compute_enc'] += 1
            per_enc.append(len(enc))
            last_end = (t[2], boundary)
        else:
            last_end = None
        enc = None
        boundary = ''
    elif enc is None:
        continue
    elif k == 'D':
        d = Disp(t[1], int(t[2]))
        sizes.append(d.g)
        c['dispatches'] += 1
        if enc:
            c['pairs'] += 1
            if any(e[0] == 'e' for e in between):
                c['pairs_ebar'] += 1
                bs = [e for e in between if e[0] == 'B']
                if any(e[0] in ('T', 'Y') for e in between):
                    why = 'copy'
                elif any(e[1] == 0 and e[2] == 8 and e[3] == 8 for e in bs):
                    why = 'uav'
                elif any(e[1] != 0 and e[2] == 8 for e in bs):
                    why = 'from_uav'
                elif bs:
                    why = 'trans'
                else:
                    why = 'none'
                c['ebar_' + why] += 1
                aft = [e[1] for e in between if e[0] == 'e'][-1]
                c['ebar_after_' + ('dispatch' if aft & (DISP | BLIT) else 'render_only')] += 1
        pend = (d, between, c, not enc)
        enc.append(d)
        between = []
    elif k == 'a' and pend is not None:
        d = pend[0]
        keys = {int(x, 16) for x in t[3:]}
        d.uav |= keys
        if t[2] == '1':
            d.wr |= keys
    elif k == 's' and pend is not None:
        pend[0].srv |= {int(x, 16) for x in t[1:]}
    elif k == 'e':
        between.append(('e', int(t[1], 16)))
    elif k == 'B':
        between.append(('B', int(t[1], 16), int(t[2], 16), int(t[3], 16)))
    elif k in ('T', 'Y'):
        between.append((k,))
finalize()

rows = sorted(set(k for fr in frames.values() for k in fr))
print(f'frames {a}-{b} ({len(frames)}), medians per frame:')
for r in rows:
    print(f'  {r:32s} {statistics.median(frames[fr][r] for fr in frames):8.1f}')
if per_enc:
    hist = collections.Counter(min(n, 33) for n in per_enc)
    print('dispatches per compute encoder (all frames in range):', ' '.join(f'{k}{"+" if k == 33 else ""}:{v}' for k, v in sorted(hist.items())))
if sizes:
    q = statistics.quantiles(sizes, n=10)
    print('threadgroups per dispatch: deciles', ' '.join(str(int(x)) for x in q), ' median', statistics.median(sizes))
