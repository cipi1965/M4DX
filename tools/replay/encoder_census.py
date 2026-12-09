#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Encoders per frame from an M4DX_PASSLOG file, by kind and by why compute encoders start and end
(research/clear_fold.md).

Usage: encoder_census.py LOG [--frames A-B] [--marker REGEX]

Means per frame over frames A-B (default 5-59; the `S <queue> <frame>` tag, or a new frame at each line matching
--marker for live logs whose S tags are all 0):
  render             drawing render passes (`R`)
  clear_pass         clear-only passes: `K c`/`K d` (one view), `K l` (layered, M4DX_CLEAR_FOLD=b), `K g` (batched)
  clear_load         attachments of drawing passes with a Clear load action (folded clears)
  clears_carried     clears handed to the next list (`kc`, M4DX_CLEAR_FOLD=l)
  cenc               compute encoders the passlog shows: `C d` (dispatch), `C t <op>` (copy, clear, ...), and the
                     ExecuteCommandLists barrier's encoder (`X`, then `c` with no `C`: M4DX_ENC_FOLD)
  cstart_<src>       ... by what opened them; cend_<why> by what ended them (`c <n> <why>`); cempty_<src> ended with
                     no work in them
  c_after_c          a compute encoder that directly follows another one (no render encoder between), and what
                     separates them: L (list boundary), U (chunk commit), S (ExecuteCommandLists), WG (fence
                     wait/signal), ts (timestamp at command-buffer level)
  tail_barrier       tail-barrier encoders (`E`; only without queue mode, e.g. with M4DX_CAPTURE)
Not in the passlog: occlusion-query helper encoders (`qops`, `query_write`, `query_add`) and present encoders;
M4DX_STATS `cenc prev>src=n` counts every compute encoder.
"""
import argparse
import collections
import re
import statistics

ap = argparse.ArgumentParser()
ap.add_argument('log')
ap.add_argument('--frames', default='5-59')
ap.add_argument('--marker')
a = ap.parse_args()
lo, hi = (int(x) for x in a.frames.split('-'))
marker = re.compile(a.marker) if a.marker else None

fr = collections.defaultdict(collections.Counter)
cur = None
open_c = None
prev_enc = None
between = set()
for line in open(a.log):
    t = line.split()
    if not t:
        continue
    k = t[0]
    if marker:
        if marker.search(line):
            cur = 0 if cur is None else cur + 1
    elif k == 'S':
        cur = int(t[2])
    if k == 'S':
        between.add('S')
        continue
    if cur is None:
        continue
    f = fr[cur]
    if k == 'L':
        between.add('L')
    elif k == 'U':
        between.add('U')
    elif k in ('W', 'G'):
        between.add('WG')
    elif k == 'J' and len(t) > 1 and t[1] == 'b':
        between.add('ts')
    elif k == 'E':
        f['tail_barrier'] += 1
    elif k == 'C':
        lab = 'dispatch' if t[1] == 'd' else 'copy_' + t[2] + ('_n' if len(t) > 3 and t[3] == 'n' else '')
        open_c = lab
        f['cenc'] += 1
        f['cstart_' + lab] += 1
        if prev_enc == 'C':
            f['c_after_c'] += 1
            f['c_after_c_sep_' + ('+'.join(sorted(between)) or 'none')] += 1
        between = set()
    elif k == 'c':
        if open_c is None:  # the ExecuteCommandLists barrier's encoder, continued by the list (ENC_FOLD)
            open_c = 'ecl'
            f['cenc'] += 1
            f['cstart_ecl'] += 1
        f['cend_' + t[2]] += 1
        if t[1] == '0':
            f['cempty_' + open_c] += 1
        open_c = None
        prev_enc = 'C'
        between = set()
    elif k == 'R':
        f['render'] += 1
        f['clear_load'] += sum(1 for x in t[3:] if re.match(r'[cd]\d?:.*:C', x) or x == 's:CS')
        between = set()
    elif k == 'r':
        f['rend_' + t[2]] += 1
        prev_enc = 'R'
        between = set()
    elif k == 'K' and len(t) > 1 and t[1] in ('c', 'd', 'l', 'g'):
        f['clear_pass'] += 1
        f['clear_pass_' + t[1]] += 1
        prev_enc = 'K'
        between = set()
    elif k == 'kc':
        f['clears_carried'] += int(t[1])
    elif k == 'k' and len(t) == 1:
        f['carried_pass'] += 1

frames = [i for i in sorted(fr) if lo <= i <= hi]
print('frames', len(frames))
for kk in sorted(set(k for i in frames for k in fr[i])):
    v = [fr[i][kk] for i in frames]
    print('%-36s %8.2f  (median %g)' % (kk, sum(v) / len(v), statistics.median(v)))
