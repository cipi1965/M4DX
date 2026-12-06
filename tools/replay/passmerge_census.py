#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Pass-merge census over an M4DX_PASSLOG (research/pass_merge.md).

Usage: passmerge_census.py <passlog>

For each render pass end (first and last frame skipped): is the next render pass on the same attachments, and
what separates them (sync boundaries, compute/copy/clear, barriers on the attachments, other barriers)? Then the
reorder class: a pass whose attachments were used by an earlier pass with only passes on other attachments and
no-op separators (UAV barriers, list starts) in between. Bytes are store+load of the split attachments, an
uncompressed upper bound. Run on a log of the baseline (the parked-pass events of M4DX_PASS_MERGE confuse it).
"""
import sys, collections
BPP = {10:1,13:1,20:2,23:2,25:2,30:2,53:4,54:4,55:4,60:4,62:4,63:4,65:4,70:4,71:4,72:4,80:4,81:4,90:4,92:4,93:4,
       103:8,105:8,110:8,112:8,113:8,115:8,123:16,125:16,250:2,252:4,253:5,260:5,261:5}
WRITE = 0x4 | 0x8 | 0x10 | 0x100 | 0x400 | 0x1000  # RT, UAV, DEPTH_WRITE, SO, COPY_DEST, RESOLVE_DEST
def parse_R(l):
    f = l.split(); w, h = int(f[1]), int(f[2]); atts = []
    for a in f[3:]:
        p = a.split(':')
        if p[0] == "ro": atts.append(("ro", None, None, None, None, "LS")); continue
        if p[0] == "s": atts.append(('s', None, None, None, None, p[1])); continue
        atts.append((p[0], p[1], p[2], p[3], int(p[4]), p[5]))
    return w, h, atts
def key(p):
    return (p['w'], p['h'], tuple((a[0], a[1], a[2], a[3], a[4]) for a in p['atts']))
def texset(p):
    return {(a[1], a[2], a[3]) for a in p['atts'] if a[1]}
frames = collections.defaultdict(list)  # frame -> list of items (passes and between-events)
frame = None
cur = None
for l in open(sys.argv[1]):
    l = l.rstrip('\n'); t = l.split(' ', 1)[0]
    if t == 'S':
        frame = int(l.split()[2])
    if frame is None: continue
    items = frames[frame]
    if t == 'R':
        w, h, atts = parse_R(l)
        cur = {'kind': 'pass', 'w': w, 'h': h, 'atts': atts, 'ev': [], 'draws': 0, 'end': None}
        items.append(cur)
    elif t == 'r':
        f = l.split(); cur['draws'] = int(f[1]); cur['end'] = f[2]; cur = None
    elif cur is not None:
        cur['ev'].append(l)
    else:
        items.append({'kind': 'ev', 'l': l})
fs = sorted(frames)
fs = [f for f in fs if f not in (fs[0], fs[-1])]
tot = collections.Counter(); byreason = collections.defaultdict(collections.Counter); bytes_saved = collections.Counter()
npass = 0
for f in fs:
    items = frames[f]
    passes = [i for i, it in enumerate(items) if it['kind'] == 'pass']
    npass += len(passes)
    for n, i in enumerate(passes):
        A = items[i]
        if n + 1 >= len(passes):
            tot['last'] += 1; continue
        j = passes[n + 1]; B = items[j]
        between = [items[x]['l'] for x in range(i + 1, j)]
        ops = collections.Counter(l.split(' ', 1)[0] for l in between)
        same = key(A) == key(B)
        ta, tb = texset(A), texset(B)
        sub = (A['w'], A['h']) == (B['w'], B['h']) and (ta < tb or tb < ta)
        # barriers between that touch A's or B's attachments, or whose before-state is a write by A
        att_tex = {a[1] for a in A['atts'] + B['atts'] if a[1]}
        bar_att = [l for l in between if l.startswith('B ') and l.split()[1] in att_tex]
        bar_other = [l for l in between if l.startswith('B ') and l.split()[1] not in att_tex and l.split()[1] != '0']
        uavb = [l for l in between if l.startswith('B 0 ')]
        compute = ops['C'] + ops['I'] + ops['K']
        hard = ops['U'] + ops['W'] + ops['F'] + ops['G']
        loadchg = any(b[5][0] != 'L' for b in B['atts'])
        if same:
            if hard: c = 'same/sync-boundary(U,W,G,F)'
            elif compute: c = 'same/compute-copy-clear-between'
            elif bar_att: c = 'same/barrier-on-attachment'
            elif loadchg: c = 'same/load-change'
            elif bar_other or uavb: c = 'same/barriers-other(legal?)'
            else: c = 'same/nothing-between'
        elif sub:
            c = 'subset-superset' + ('/hard' if hard or compute else '/plain')
        else:
            c = 'different'
        tot[c] += 1; byreason[c][A['end']] += 1
        if same:
            bsum = 0
            for a, b in zip(A['atts'], B['atts']):
                if a[0] == 's' or a[5][1] != 'S' or b[5][0] != 'L': continue
                bsum += 2 * A['w'] * A['h'] * BPP.get(a[4], 4)
            bytes_saved[c] += bsum
    # toggles: pass A, later pass with the same key within 4 passes, only different-key passes between
    for n, i in enumerate(passes):
        for m in range(n + 2, min(n + 6, len(passes))):
            if key(items[passes[m]]) == key(items[i]):
                tot['toggle-candidate(A..X..A within 4)'] += 1; break
            if key(items[passes[m]]) == key(items[passes[m-1]]): break
nf = len(fs)
print(f"frames {nf}, render passes/frame {npass/nf:.1f}")
for c, v in sorted(tot.items(), key=lambda x: -x[1]):
    print(f"{c:45s} {v/nf:6.1f}/frame  ends: " + ", ".join(f"{k} {n/nf:.1f}" for k, n in byreason[c].most_common()) + (f"  bytes {bytes_saved[c]/nf/1e6:.0f} MB/frame" if bytes_saved[c] else ''))

# Reorder class: B merges into the most recent earlier pass A with the same key when everything between
# them is passes on disjoint attachments plus no-op separators (UAV barriers that found no UAV access,
# list starts), i.e. nothing that can create a dependency. 'hard' variants: a chunk commit (U) between.
NOOP = {'u', 'L', 't', 'k', 'K', 'Kx', 'Q', 'q', 'P', 'p', 'v', 'h', 'X', 'S', 'N', 'O', 'Z', 'A'}
res = collections.Counter(); rbytes = collections.Counter(); runs = collections.Counter()
for f in fs:
    items = frames[f]
    passes = [i for i, it in enumerate(items) if it['kind'] == 'pass']
    for n, j in enumerate(passes):
        B = items[j]; kb = key(B)
        ok = True; commit = False; others = set()
        for m in range(n - 1, -1, -1):
            i = passes[m]; A = items[i]
            seps = [items[x]['l'] for x in range(i + 1, passes[m + 1])] + (A['ev'] if m < n - 1 else [])
            for l in seps:
                t = l.split(' ', 1)[0]
                if t == 'B':
                    p = l.split()
                    if p[1] != '0': ok = False
                elif t == 'u':
                    pass
                elif t == 'U':
                    commit = True
                elif t not in NOOP:
                    ok = False
            # passes between must be disjoint from B's attachments
            if not ok: break
            if key(A) == kb:
                if m == n - 1: break  # adjacent: counted above
                c = 'reorder' + ('/across-commit' if commit else '')
                res[c] += 1
                for a in A['atts']:
                    if a[0] in ('s', 'ro') or a[5][1] != 'S': continue
                    rbytes[c] += 2 * A['w'] * A['h'] * BPP.get(a[4], 4)
                runs[(A['w'], A['h'], len(A['atts']))] += 1
                break
            if texset(A) & texset(B): break
            # B's own events are only checked against items before it: also its pass events
print('reorder-merge class (independent passes between, only no-op separators):')
for c, v in res.items():
    print(f"  {c:30s} {v/nf:5.1f} encoders/frame saved, {rbytes[c]/nf/1e6:.0f} MB/frame store+load avoided")
for k, v in runs.most_common(8):
    print(f"  {k[0]}x{k[1]} {k[2]} att: {v/nf:.1f}/frame")
