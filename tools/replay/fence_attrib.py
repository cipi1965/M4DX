#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# fence_attrib.py LOG [A-B]: for compute encoders whose first queue wait includes V/F, the barriers recorded since
# the compute slot was last taken that could have put render stages there (not fenced).
import sys, collections
REND = 1 | 2 | 8 | 0x10
def st(s):
    s = int(s, 16)
    if s == 0: return 'COMMON'
    names = {1:'VCB',2:'IB',4:'RT',8:'UAV',0x10:'DW',0x20:'DR',0x40:'NPS',0x80:'PS',0x100:'SO',0x200:'IND',0x400:'CD',0x800:'CS',0x1000:'RD',0x2000:'RS'}
    return '|'.join(v for k, v in names.items() if s & k) or hex(s)
log = sys.argv[1]
a, b = (int(x) for x in (sys.argv[2] if len(sys.argv) > 2 else '20-39').split('-'))
f = None; contrib = []; enc = None; first = False; last = None
cnt = collections.Counter(); encs = 0; per_enc = collections.Counter()
lines = open(log).read().split('\n')
for i, line in enumerate(lines):
    t = line.split()
    if not t: continue
    k = t[0]
    if k == 'S': f = int(t[2]); continue
    if k == 'B':
        last = [f"{st(t[2])}->{st(t[3])}" + (" res" if t[1] != '0' else " global"), False, None]
        contrib.append(last)
    elif k == 'u' and last is not None:
        last[2] = int(t[1], 16)
    elif k == 'f' and last is not None:
        last[1] = True
    elif k == 'C':
        enc = 'C'; first = True
    elif k == 'R':
        enc = 'R'; first = False
    elif k in ('Q', 'F') and enc == 'C' and first:
        first = False
        if k == 'Q' and int(t[1], 16) & REND and f is not None and a <= f <= b:
            encs += 1
            keys = set()
            for c in contrib:
                if c[1]: continue
                if c[2] is not None and not (c[2] & REND): continue
                bs, as_ = c[0].split()[0].split('->')
                if not any(x in as_.split('|') for x in ('COMMON','VCB','UAV','NPS','IND','CD','CS','RD','RS','SO')): continue
                if bs in ('NPS', 'CD|CS'): continue
                keys.add(c[0] + (f" u={c[2]:x}" if c[2] is not None else ''))
            for kk in keys: per_enc[kk] += 1
        contrib = []
    elif k == 'I':
        contrib = []
print(f"compute encoders with V/F first wait, frames {a}-{b}: {encs} ({encs/(b-a+1):.1f}/frame)")
print("encoders (per frame) having an unfenced contribution of each kind:")
for kk, v in per_enc.most_common(30): print(f"  {v/(b-a+1):6.1f}  {kk}")
