#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""gpienc.py intervals.csv out.csv

Per-encoder table from gpi2csv.py output for a trace taken with HZD-silicon's hzprof shim (HZPROF_LABEL=1), whose
command-buffer labels look like `Command Buffer N:R12 1920x1200 f115 n1 o3` (render), `C4` (compute), `B2` (blit).
One row per Metal encoder: frame (split where the R/C/B index restarts), kind, sig (WxH fFMT nNC[d][s]), ordinal,
first start, vertex/fragment/compute busy ns, fragment span, and gap to the previous encoder's end on the same channel."""
import csv, sys, re, collections
rows = sorted(csv.DictReader(open(sys.argv[1])), key=lambda r: int(r['start_ns']))
lab_re = re.compile(r':([RCB])(\d+)(?: (\d+x\d+ f-?\d+ n\d+\S*) o(\d+))?')
# Frame anchors: the first interval of each `R0 256x256 f115 n1 o0` group (HZD's first render encoder of a frame),
# at least 3 ms after the previous anchor.
anchors = []
for r in rows:
    if re.search(r':R0 256x256 f115 n1 o0', r['label']):
        s0 = int(r['start_ns'])
        if not anchors or s0 - anchors[-1] > 3_000_000: anchors.append(s0)
import bisect
enc = collections.OrderedDict()
for r in rows:
    m = lab_re.search(r['label'])
    if not m: continue
    kind, idx, sig, o = m.groups(); idx = int(idx)
    s, d = int(r['start_ns']), int(r['dur_ns'])
    frame = bisect.bisect_right(anchors, s) - 1
    e = enc.setdefault((frame, kind, idx, sig or '', o or ''), {'start': 1 << 62, 'end': 0, 'busy': collections.Counter(),
                                                               'first': {}, 'last': {}, 'n': 0})
    e['start'] = min(e['start'], s); e['end'] = max(e['end'], s + d); e['n'] += 1
    ch = r['channel']; e['busy'][ch] += d
    e['first'][ch] = min(e['first'].get(ch, 1 << 62), s); e['last'][ch] = max(e['last'].get(ch, 0), s + d)
frame = len(anchors) - 1
encs = sorted(enc.items(), key=lambda kv: kv[1]['start'])
with open(sys.argv[2], 'w', newline='') as f:
    w = csv.writer(f)
    w.writerow(['frame', 'seq', 'kind', 'idx', 'sig', 'ordinal', 'start_ns', 'end_ns', 'vtx_ns', 'frag_ns', 'cmp_ns',
                'frag_first_ns', 'frag_span_ns', 'intervals'])
    seq, cur = 0, -1
    for (fr, kind, idx, sig, o), e in encs:
        if fr != cur: cur, seq = fr, 0
        ff = e['first'].get('Fragment', 0)
        fs = e['last'].get('Fragment', 0) - ff if 'Fragment' in e['first'] else 0
        w.writerow([fr, seq, kind, idx, sig, o, e['start'], e['end'], e['busy']['Vertex'], e['busy']['Fragment'],
                    e['busy']['Compute'], ff, fs, e['n']])
        seq += 1
print(f'{len(encs)} encoders, {frame + 1} frames', file=sys.stderr)
