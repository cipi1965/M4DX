#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Copy census from an M4DX_PASSLOG (src/unix/src/passlog.rs `Qt` and `y` lines): copies per frame by queue, kind
(b buffer->buffer, u buffer->texture upload, t texture->texture, r texture->buffer readback) and source/destination
heap (D DEFAULT, U UPLOAD, R READBACK; committed textures count as D), with their sizes and the barrier rule each
copy took: full (waits for everything, everything after waits for it), narrow (M4DX_COPY_NARROW's Sync::copy), or
deferred (a timestamp ResolveQueryData copy moved to the command buffer's end).

Usage: copies.py LOG [--frames A-B]
See research/copies.md.
"""
import argparse
import collections

QT = {'0': 'direct', '2': 'compute', '3': 'copy'}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('log')
    ap.add_argument('--frames', help='A-B (inclusive) of the S lines\' frame numbers')
    a = ap.parse_args()
    lo, hi = (int(x) for x in a.frames.split('-')) if a.frames else (0, 1 << 30)
    qtype, q, frame, pend = {}, None, None, None
    cnt, byts, sizes = collections.Counter(), collections.Counter(), collections.defaultdict(list)
    rule, shapes, frames = collections.Counter(), collections.Counter(), set()
    for line in open(a.log):
        t = line.split()
        if not t:
            continue
        if t[0] == 'Qt':
            qtype.setdefault(t[1], QT.get(t[2], 'type' + t[2]))
        elif t[0] == 'S':
            q, frame = qtype.get(t[1], t[1]), int(t[2])
            if lo <= frame <= hi:
                frames.add(frame)
        if frame is None or not lo <= frame <= hi:
            continue
        if t[0] == 'y':
            kind, nb, heaps = t[1], int(t[2]), t[3] + '>' + t[4]
            key = (q, kind, heaps + (' query' if kind == 'b' and t[5] == 'q' else ''))
            cnt[key] += 1
            byts[key] += nb
            sizes[key].append(nb)
            if kind != 'b':
                shapes[(q, kind, t[5])] += 1
            pend = key
        elif pend and t[0] in ('T', 'C', 'I'):
            rule[pend + ('narrow' if t[-1] == 'n' else 'full',)] += 1
            pend = None
        elif pend and t[0] in ('L', 'S', 'G', 'W', 'y', 'U'):
            rule[pend + ('deferred',)] += 1
            pend = None
    F = max(len(frames), 1)
    print('frames %d' % F)
    print('%-8s %-4s %-12s %8s %12s %10s %10s   rule' % ('queue', 'kind', 'heaps', 'per frame', 'bytes/frame', 'median B', 'max B'))
    for k in sorted(cnt, key=lambda k: -cnt[k]):
        s = sorted(sizes[k])
        rr = ' '.join('%s %.2f' % (r[3], n / F) for r, n in sorted(rule.items()) if r[:3] == k)
        print('%-8s %-4s %-12s %8.2f %12.0f %10d %10d   %s' % (k[0], k[1], k[2], cnt[k] / F, byts[k] / F, s[len(s) // 2], s[-1], rr))
    print('total %.2f copies, %.0f bytes per frame' % (sum(cnt.values()) / F, sum(byts.values()) / F))
    print('\ntexture copies per frame by shape (WxHxD:MTLPixelFormat:mip, or :whole-subresource for t):')
    for k in sorted(shapes, key=lambda k: -shapes[k])[:30]:
        print('  %-8s %s %-28s %.2f' % (k[0], k[1], k[2], shapes[k] / F))


if __name__ == '__main__':
    main()
