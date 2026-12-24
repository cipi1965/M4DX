#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Why render passes on the same target are split: a census over an M4DX_PASSLOG (research/pass_split.md).

Usage: split_census.py LOG [--frames A-B] [--marker REGEX] [--depth-only] [--dump N]

A "split" is a render pass end whose next render pass shares an attachment texture with it (same depth
buffer, or a colour target), so the target is stored and loaded again. For each split it reports the end
reason (`r` line) and:
- barrier: the D3D12 barriers (`B tex before after`) recorded right before the pass ended, whether the
  transitioned resource is an attachment of the pass, the state classes, whether the pass's draws may have
  written UAVs (`Du ... <writes>`), and whether M4DX_PASS_KEEP's state rule (keep_states) would keep it;
- end_of_list: whether the pass was carried (`k`) and what ended it then (`Kx` adopt refusals, a barrier
  on its attachments, other work), or why it wasn't (`kn <why>`, logged since M4DX_PASS_KEEP's branch);
Kinds: `next=` the next pass has the same attachments (mergeable if nothing between needs an encoder of
its own), `next~` it shares some, `later` one of the next 5 passes shares some.
- set_rts: whether the next pass on the same target came right after (A A) or after a pass on other
  targets (A B A: reorder class).
Frames: the `S <queue> <frame>` tag by default; `--marker REGEX` starts a frame at each matching line
instead (live logs whose S tags are all 0, e.g. Hellblade: --marker '^R 8192 4096 ').
"""
import argparse
import collections
import re

STATE = [(0x1, 'VCB'), (0x2, 'IDX'), (0x4, 'RT'), (0x8, 'UAV'), (0x10, 'DW'), (0x20, 'DR'), (0x40, 'NPSR'),
         (0x80, 'PSR'), (0x100, 'SO'), (0x200, 'IND'), (0x400, 'CD'), (0x800, 'CS'), (0x1000, 'RD'), (0x2000, 'RS')]


def sname(v):
    if v == 0:
        return 'COMMON'
    return '|'.join(n for b, n in STATE if v & b) or hex(v)


def keep_states(b, a, pass_uav):
    return b != 0 and a != 0 and (b | a) & 0x100 == 0 and a & 0x8 == 0 and (b & 0x8 == 0 or not pass_uav)


def parse_R(line):
    f = line.split()
    w, h = int(f[1]), int(f[2])
    texs, depth = set(), None
    for a in f[3:]:
        p = a.split(':')
        # (texture, mip, slice): one subresource; mip chains reuse the texture, not the target.
        # Texture 0 is a placeholder (null RTV, M4DX_ATT_TRIM): no target.
        if p[0].startswith('c') and len(p) > 3 and p[1] != '0':
            texs.add((p[1], p[2], p[3]))
        elif p[0] == 'd' and p[1] != '0':
            depth = (p[1], p[2], p[3])
            texs.add(depth)
    return w, h, texs, depth, ' ro' in line


def frames_of(path, marker):
    frames = collections.OrderedDict()
    cur = None
    n = 0
    rx = re.compile(marker) if marker else None
    for line in open(path):
        line = line.rstrip('\n')
        if not line:
            continue
        if rx:
            if rx.search(line):
                n += 1
                cur = n
        elif line.startswith('S '):
            cur = int(line.split()[2])
        if cur is None:
            continue
        frames.setdefault(cur, []).append(line)
    return frames


def passes(lines):
    """Render passes in order: dict(i, w, h, texs, depth, ro, draws, end, body (lines in pass), after
    (lines from the end to the next R), uav (a draw may have written UAVs), carried)."""
    out = []
    cur = None
    for i, l in enumerate(lines):
        t = l.split(' ', 1)[0]
        if t == 'R':
            w, h, texs, depth, ro = parse_R(l)
            cur = {'i': i, 'w': w, 'h': h, 'texs': texs, 'depth': depth, 'ro': ro, 'body': [], 'uav': False,
                   'carried': False, 'kn': None, 'after': [], 'end': None, 'draws': 0}
            if out:
                out[-1]['after_end'] = i
            out.append(cur)
        elif t == 'r':
            # A carried pass ends in a later list: the last open (unended) pass.
            p = cur if cur is not None and cur['end'] is None else next((q for q in reversed(out) if q['end'] is None), None)
            if p is None:
                continue
            f = l.split()
            p['draws'], p['end'], p['end_i'] = int(f[1]), f[2], i
        elif cur is not None and cur['end'] is None:
            cur['body'].append((i, l))
            if t == 'Du' and l.split()[-1] == '1':
                cur['uav'] = True
            if l == 'k':
                cur['carried'] = True
            if t == 'kn':
                cur['kn'] = l.split()[1]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('log')
    ap.add_argument('--frames')
    ap.add_argument('--marker')
    ap.add_argument('--depth-only', action='store_true', help='only passes with a depth attachment and no colour')
    ap.add_argument('--dump', type=int, default=0, help='print the first N splits with context')
    a = ap.parse_args()
    frames = frames_of(a.log, a.marker)
    keys = list(frames)
    if a.frames:
        lo, hi = map(int, a.frames.split('-'))
        keys = [k for k in keys if lo <= k <= hi]
    else:
        keys = keys[1:-1]
    nf = len(keys)
    ends = collections.Counter()
    split = collections.Counter()
    npass = 0
    bar = collections.Counter()
    eol = collections.Counter()
    rts = collections.Counter()
    dumped = 0
    for fk in keys:
        lines = frames[fk]
        ps = passes(lines)
        npass += len(ps)
        for n, p in enumerate(ps):
            if p['end'] is None:
                continue
            ends[p['end']] += 1
            depth_only = p['depth'] is not None and p['texs'] == {p['depth']}
            if a.depth_only and not depth_only:
                continue
            nxt = ps[n + 1] if n + 1 < len(ps) else None
            same_next = nxt is not None and bool(p['texs'] & nxt['texs'])
            later = next((q for q in ps[n + 1:n + 6] if p['texs'] & q['texs']), None)
            if not same_next and later is None:
                continue
            kind = ('next=' if nxt['texs'] == p['texs'] else 'next~') if same_next else 'later'
            split[(p['end'], kind)] += 1
            tag = f"{p['w']}x{p['h']}{' D' if depth_only else ''}"
            if p['end'] == 'barrier' and same_next:
                # The barriers right before the end.
                bs = []
                for i, l in reversed(p['body']):
                    t = l.split(' ', 1)[0]
                    if t in ('B', 'u', 'n', 'gr', 'ge', 'js', 'h', 'q', 'kb'):
                        if t == 'B':
                            bs.append(l)
                        continue
                    break
                for l in bs:
                    _, tex, b, af = l.split()
                    b, af = int(b, 16), int(af, 16)
                    att = any(t[0] == tex for t in p['texs'])
                    kind_b = 'uav-barrier' if tex == '0' else ('attachment' if att else 'other')
                    ok = tex != '0' and not att and keep_states(b, af, p['uav'])
                    gap = lines[p['end_i'] + 1:nxt['i']]
                    work = 'compute-between' if any(g.startswith(('C', 'c ', 'K ', 'I')) for g in gap) else 'nothing-between'
                    bar[(tag, kind_b, f"{sname(b)}->{sname(af)}", 'uavw' if p['uav'] else '-', work, 'keep' if ok else 'split')] += 1
            if p['end'] == 'end_of_list':
                if p['carried']:
                    # What came between the carry and the end: Kx refusals, barriers on attachments, other ops.
                    ki = next(i for i, l in p['body'] if l == 'k')
                    seg = lines[ki + 1:p['end_i']]
                    why = 'carried, then: ' + (next((l.split(' ', 1)[0] + (' ' + l.split()[1] if l.startswith('Kx') else '') + (' (pass on other targets)' if l.startswith('Kx same=false') else '') for l in seg if l.split(' ', 1)[0] in ('Kx', 'C', 'K', 'I', 'U', 'S', 'X') or l.startswith('R ')), 'list/call end'))
                else:
                    why = 'not carried: ' + (p['kn'] or '?')
                eol[(tag, kind, why)] += 1
            if p['end'] == 'set_rts':
                between = ps[n + 1:ps.index(later)] if later is not None and not same_next else []
                rts[(tag, kind, len(between))] += 1
            if dumped < a.dump:
                dumped += 1
                lo = max(p['i'], p.get('end_i', p['i']) - 14)
                hi = (nxt['i'] + 1) if nxt else p.get('end_i', p['i']) + 1
                print(f"---- frame {fk} pass {n} {tag} end={p['end']} ({kind})")
                for l in lines[lo:hi]:
                    if not l.startswith(('Du ', 'T ', 'D ')):
                        print('   ', l)
    print(f"frames {nf}, render passes/frame {npass / nf:.1f}")
    print('pass end reasons/frame:', ', '.join(f"{k} {v / nf:.1f}" for k, v in ends.most_common()))
    print('\nsplits of the same target (next pass, or one of the next 5) per frame, by end reason:')
    for (e, k), v in split.most_common():
        print(f"  {e:14s} {k:6s} {v / nf:6.2f}")
    print('\nbarrier ends (same target next): barriers right before the end, per frame')
    for k, v in sorted(bar.items(), key=lambda x: -x[1]):
        print(f"  {v / nf:6.2f}  {' '.join(k)}")
    print('\nend_of_list ends of a pass whose target comes back, per frame')
    for k, v in sorted(eol.items(), key=lambda x: -x[1]):
        print(f"  {v / nf:6.2f}  {' '.join(k)}")
    print('\nset_rts ends of a pass whose target comes back (passes on other targets between), per frame')
    for k, v in sorted(rts.items(), key=lambda x: -x[1]):
        print(f"  {v / nf:6.2f}  {k[0]} {k[1]} between={k[2]}")


if __name__ == '__main__':
    main()
