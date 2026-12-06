#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Census of ID3D12CommandQueue::Wait calls: which queue waits, on whose fence, and whether the value was already
reached when the app called Wait (a wait on a reached value costs nothing on the GPU, bench/kickbench.m).

  queuewaits.py capture <capture>/capture.bin   from the capture: had the app already seen the value (a
                                                GetCompletedValue result or a completed CPU fence wait) when it
                                                called Wait? Then the value was reached in the live run too.
  queuewaits.py passlog <M4DX_PASSLOG file> [frames]   from a replay's pass log (W lines with the fence value at the
                                                call): reached or pending, and whether the waiting queue was idle.
The replay waits for every fence value the app read, so in a replay nearly every wait is reached; use the capture
mode for the live picture. See research/xqueue_kick.md.
"""
import collections
import struct
import sys

CALL, MARK = 1, 6
C_QUEUE_CREATE, C_PRESENT, C_FENCE_CREATE, C_SIGNAL, C_WAIT, C_FENCE_GET, C_FENCE_WAIT = 3, 6, 8, 9, 10, 11, 12
QTYPE = ['direct', 'bundle', 'compute', 'copy']


def records(path, want):
    """(call id, params) of the capture's calls in `want`, plus window marks as (None, None)."""
    with open(path, 'rb') as f:
        f.read(16)
        while True:
            h = f.read(16)
            if len(h) < 16:
                return
            kind, aux, ln = struct.unpack('<IIQ', h)
            if kind == MARK:
                f.seek(ln, 1)
                if aux == 1:
                    yield None, None
                continue
            if kind != CALL or aux not in want:
                f.seek(ln, 1)
                continue
            p = f.read(ln)
            _seq, _status, _nb, _extra, plen = struct.unpack_from('<QIIQQ', p)
            yield aux, p[32:32 + plen]


def capture(path):
    qn, fn = {}, {}
    seen = collections.defaultdict(int)       # fence -> highest value the CPU has observed
    lastsig = collections.defaultdict(int)    # fence -> highest value a queue Signal has submitted
    sigq = {}
    inwin, frames = False, 0
    cls = collections.Counter()
    for call, prm in records(path, {C_QUEUE_CREATE, C_PRESENT, C_FENCE_CREATE, C_SIGNAL, C_WAIT, C_FENCE_GET, C_FENCE_WAIT}):
        if call is None:
            inwin = True
        elif call == C_QUEUE_CREATE:
            _dev, typ, _pad, q = struct.unpack_from('<QIIQ', prm)
            qn[q] = 'q%d %s' % (len(qn), QTYPE[typ] if typ < 4 else typ)
        elif call == C_FENCE_CREATE:
            _dev, init, fe = struct.unpack_from('<QQQ', prm)
            fn[fe] = 'f%d' % len(fn)
            seen[fe] = init
        elif call == C_PRESENT:
            frames += inwin
        elif call == C_SIGNAL:
            q, fe, v = struct.unpack_from('<QQQ', prm)
            if q == 0:
                seen[fe] = max(seen[fe], v)
            else:
                sigq[fe] = qn.get(q, '?')
                lastsig[fe] = max(lastsig[fe], v)
        elif call == C_FENCE_GET:
            fe, v = struct.unpack_from('<QQ', prm)
            seen[fe] = max(seen[fe], v)
        elif call == C_FENCE_WAIT:
            fe, v, _to, reached = struct.unpack_from('<QQII', prm)
            if reached:
                seen[fe] = max(seen[fe], v)
        elif call == C_WAIT and inwin:
            q, fe, v = struct.unpack_from('<QQQ', prm)
            st = ('reached: seen by the CPU before Wait' if seen[fe] >= v else
                  'pending: signal submitted, not yet seen' if lastsig[fe] >= v else 'pending: signal not yet submitted')
            cls[(qn.get(q, '?'), '%s (signalled by %s)' % (fn.get(fe, '?'), sigq.get(fe, 'CPU')), st)] += 1
    report(cls, frames)


def passlog(path, nframes=None):
    qid = collections.Counter()
    sigq = collections.defaultdict(collections.Counter)
    frames = 0
    cls = collections.Counter()
    for line in open(path):
        t = line.split()
        if not t:
            continue
        if t[0] == 'F':
            frames += 1
        elif t[0] == 'S':
            qid[t[1]] += 1
        elif t[0] == 'G' and len(t) >= 5:
            sigq[t[2]][t[4]] += 1
        elif t[0] == 'W' and len(t) >= 7:
            _, _h, fe, v, cur, q, idle = t[:7]
            st = 'reached at the call' if int(cur) >= int(v) else (
                'pending, waiting queue idle' if idle == '1' else 'pending, waiting queue busy')
            cls[(q, fe, st)] += 1
    frames = nframes or frames   # the replay writes no F lines: pass the frame count
    F = max(frames, 1)
    name = lambda q: 'queue %.1fecl' % (qid[q] / F)   # queues by ExecuteCommandLists calls per frame
    out = collections.Counter()
    for (q, fe, st), n in cls.items():
        out[(name(q), 'fence %s (by %s)' % (fe[-4:], '+'.join(name(x) for x in sigq[fe]) or 'CPU'), st)] += n
    report(out, frames)


def report(cls, frames):
    F = max(frames, 1)
    print('frames %d; queue waits %.2f per frame' % (frames, sum(cls.values()) / F))
    for (q, fe, st), n in sorted(cls.items(), key=lambda x: -x[1]):
        print('  %-11s %-34s %-42s %6.2f/frame' % (q, fe, st, n / F))


if __name__ == '__main__':
    if len(sys.argv) not in (3, 4) or sys.argv[1] not in ('capture', 'passlog'):
        sys.exit(__doc__)
    if sys.argv[1] == 'capture':
        capture(sys.argv[2])
    else:
        passlog(sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else None)
