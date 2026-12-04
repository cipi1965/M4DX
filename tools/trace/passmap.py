#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""passmap.py underfill.csv fixed_cost.json enckeys_source_enc.csv out.csv

Joins HZD's D3D12 render passes (PC PIX capture: <scene>_underfill.csv + <scene>_fixed_cost.json from the HZD-pcshaders
worker) to the Mac encoder keys of a labelled Metal System Trace (gpienc.py output).
- Each D3D12 pass gets the Mac signature D3DMetal would use: `WxH f<MTLPixelFormat of RT0, or -depth format> n<RTs>[d][s]`.
- Ordinals are assigned per signature in pass order. Consecutive same-attachment passes are NOT merged here, so
  signatures whose D3D12 pass count differs from the Mac's per-frame encoder count are flagged `count_mismatch`.
- A Mac key with a matching count is joined to the D3D12 pass with the same ordinal."""
import csv, json, sys, collections, statistics as st
MTL = {'R16G16B16A16_FLOAT': 115, 'R8G8B8A8_UNORM': 70, 'R8G8B8A8_UNORM_SRGB': 71, 'R16G16_UNORM': 60,
       'R16G16_FLOAT': 65, 'R16_FLOAT': 25, 'R8_UNORM': 10, 'R10G10B10A2_UNORM': 90, 'R32G32B32A32_FLOAT': 125,
       'R11G11B10_FLOAT': 92, 'R32_FLOAT': 55, 'D32_FLOAT': 252, 'D32_FLOAT_S8X24_UINT': 260, 'D24_UNORM_S8_UINT': 260}
uf = list(csv.DictReader(open(sys.argv[1])))
fc = json.load(open(sys.argv[2]))
passev = {e['pass_idx']: e for e in fc['events'] if e['kind'] == 'pass'}
def sig(r):
    col, _, dep = r['fmts'].partition('|')
    cols = [c for c in col.split('+') if c]
    d = s = ''
    if dep: d = 'd'; s = 's' if 'S8' in dep else ''
    f0 = MTL.get(cols[0], cols[0]) if cols else -MTL.get(dep, 0)
    return f"{r['dims']} f{f0} n{len(cols)}{d}{s}"
bysig = collections.defaultdict(list)
for r in uf:
    r['sig'] = sig(r); bysig[r['sig']].append(r)
# Mac side: per-frame counts and medians per key
E = list(csv.DictReader(open(sys.argv[3])))
frames = sorted({int(r['frame']) for r in E if int(r['frame']) >= 0})[1:-1]; fset = set(frames); nf = len(frames)
cnt = collections.defaultdict(collections.Counter); val = collections.defaultdict(list)
for r in E:
    if r['kind'] != 'R' or int(r['frame']) not in fset: continue
    cnt[r['sig']][int(r['frame'])] += 1; val[(r['sig'], int(r['ordinal']))].append(r)
macn = {s: st.median([c[f] for f in frames]) for s, c in cnt.items()}
with open(sys.argv[4], 'w', newline='') as f:
    w = csv.writer(f)
    w.writerow(['sig', 'ordinal', 'pass', 'mac_present', 'mac_vtx_us', 'mac_frag_us', 'd3d_passes_in_sig', 'mac_encoders_in_sig',
                'join', 'draws', 'prims', 'ps_invocations', 'coverage', 'depth_test', 'stencil', 'fullscreen1', 'pc_ms',
                'first_ps', 'merge_with_prev', 'attachments'])
    keys = sorted(set(list(bysig) + list(macn)))
    for s_ in keys:
        dl = bysig.get(s_, []); mn = macn.get(s_, 0)
        n = max(len(dl), int(mn))
        for o in range(n):
            v = val.get((s_, o), [])
            mv = st.median(int(x['vtx_ns']) for x in v) / 1e3 if v else ''
            mf = st.median(int(x['frag_ns']) for x in v) / 1e3 if v else ''
            p = dl[o] if o < len(dl) else None
            join = 'ok' if len(dl) == mn and p else ('mac_only' if not dl else ('count_mismatch'))
            atts = ''
            if p:
                pe = passev.get(int(p['pass']))
                if pe: atts = ' '.join(f"{a['fmt']}:{a['load']}/{a['store']}" for a in pe['attachments'])
            w.writerow([s_, o, p['pass'] if p else '', round(len(v) / nf, 2), mv, mf, len(dl), mn, join] +
                       ([p['draws'], p['prims'], p['psinv'], p['coverage'], p['depth_test'], p['stencil'], p['fullscreen1'],
                         p['pc_ms'], p['first_ps'], p['merge_with_prev'], atts] if p else [''] * 11))
