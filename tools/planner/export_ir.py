#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""export_ir.py <scene>_deps.json out.ir [tile_fusion_candidates.csv tile_fusion_shaders.csv]

Turns a frame from the HZD PIX analysis (HZD-pcshaders/pc-shaders/perframe/<scene>_deps.json, built by the Windows
worker's tools/deps.py from a PIX capture exported to C++) into the planner prototype's text IR. The IR stands in for what
the PE side will record from real D3D12 command lists: one line per item, in GPU order.

  R <res> <w> <h> <depth> <mips> <bytes_per_texel> <dim> <fmt>   resource (buffers: w = bytes, h = depth = 1)
  S <kind> <queue> [...]                                           queue op: signal / wait / present (in order)
  E <ecl> <queue> <nlists>                                         ExecuteCommandLists boundary
  N <id> <kind> <queue> <ecl> <list> <ndraws>                      command node (render pass / dispatch / copy / clear / discard)
  A <id> <r|w> <res> <via> <stage> <mip_lo> <mip_hi>               access (mip -1 -1 = whole resource)
  B <id> <type> <res>                                              D3D12 barrier before the node (transition / uav / aliasing)
  F <id> <res>                                                     the node's pixel shader reads <res> only at its own pixel
"""
import json, re, sys

BPP = {'RGBA32F': 16, 'R32G32B32A32_FLOAT': 16, 'RGBA16F': 8, 'R16G16B16A16_FLOAT': 8, 'RGBA16': 8, 'RG32F': 8,
       'R32G8X24_TYPELESS': 8, 'D32_FLOAT_S8X24_UINT': 8, 'RGBA8': 4, 'RGBA8_SRGB': 4, 'BGRA8': 4, 'BGRA8_SRGB': 4,
       'RGB10A2': 4, 'R11G11B10F': 4, 'RG16F': 4, 'RG16': 4, 'R32F': 4, 'R32_TYPELESS': 4, 'D32_FLOAT': 4, 'R32_UINT': 4,
       'D24S8': 4, 'R16F': 2, 'R16': 2, 'RG8': 2, 'R8': 1, 'BC1_UNORM': 0.5, 'BC4_UNORM': 0.5, 'BC7_UNORM': 1, 'BC5_UNORM': 1,
       'BC3_UNORM': 1, 'BC6H_UF16': 1}
d = json.load(open(sys.argv[1]))
out = open(sys.argv[2], 'w')
out.write(f"# M4DX planner IR v1, scene {d['scene']}, from {sys.argv[1].split('/')[-1]}\n")
desc_re = re.compile(r'(\w+) (\d+)x(\d+)x(\d+) (\S+) mips(\d+)')
for k, v in d['resources'].items():
    m = desc_re.match(v or '')
    if not m:
        continue
    dim, w, h, dep, fmt, mips = m.groups()
    bpp = 1 if dim == 'BUFFER' else BPP.get(fmt, 4)
    out.write(f"R {k} {w} {h} {dep} {mips} {bpp} {dim} {fmt}\n")
nodes_by_ecl = {}
for n in d['nodes']:
    nodes_by_ecl.setdefault(n['ecl'], []).append(n)
ecl_idx = 0
def mip(a):
    m = a.get('mips')
    return (m[0], m[1]) if m else (-1, -1)
for s in d['submits']:
    if s['kind'] != 'ecl':
        extra = f"{s.get('fence', 0)} {s.get('value', 0)}" if s['kind'] in ('signal', 'wait') else ''
        out.write(f"S {s['kind']} {s.get('queue', 1)} {extra}\n".rstrip() + "\n")
        continue
    nodes = nodes_by_ecl.get(ecl_idx, [])
    out.write(f"E {ecl_idx} {s['queue']} {len(s['lists'])}\n")
    for n in nodes:
        lst = (n.get('list') or '-').replace(' ', '_')
        out.write(f"N {n['id']} {n['kind']} {n['queue']} {n['ecl']} {lst} {n.get('ndraws') or 0}\n")
        for b in n.get('barriers_before', []):
            out.write(f"B {n['id']} {b['type']} {b.get('res', -1)}\n")
        for rw, key in (('r', 'reads'), ('w', 'writes')):
            for a in n[key]:
                lo, hi = mip(a)
                out.write(f"A {n['id']} {rw} {a['res']} {a['via']} {a.get('stage') or 'none'} {lo} {hi}\n")
    ecl_idx += 1
# optional: own-pixel reads from shader analysis (research/data/tile_fusion_candidates.csv + tile_fusion_shaders.csv)
if len(sys.argv) > 4:
    import csv
    own = {r['key'] for r in csv.DictReader(open(sys.argv[4])) if r['verdict'] == 'OWN_PIXEL'}
    nf = 0
    for r in csv.DictReader(open(sys.argv[3])):
        if r['scene'] == d['scene'] and r['b_shaders'] in own:
            out.write(f"F {r['pass_b']} {r['sampled_res']}\n")
            nf += 1
    print(f"{d['scene']}: {nf} own-pixel reads", file=sys.stderr)
left = sum(len(v) for k, v in nodes_by_ecl.items() if k >= ecl_idx)
if left:
    print(f"warning: {left} nodes in ECLs without a submit record", file=sys.stderr)
print(f"{d['scene']}: {len(d['nodes'])} nodes, {ecl_idx} ECLs -> {sys.argv[2]}", file=sys.stderr)
