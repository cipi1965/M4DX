# SPDX-License-Identifier: LGPL-3.0-or-later
# texview_census.py <capture.bin>: which textures in an M4DX capture are ever viewed (or bound, cleared, copied,
# resolved) in a Metal format other than the one they are created in, and which UNORDERED_ACCESS textures are never
# used as UAVs in the window. Input for MTLTextureUsagePixelFormatView (it turns off lossless compression on Apple
# GPUs, research/tex_compression.md).
#
# Sources of a texture's view formats:
#   VIEW_CREATE   SRV/UAV descriptors (every live view at window start, plus those created in the window);
#   streams       SET_RENDER_TARGETS (RTV/DSV formats), CLEAR_RTV, CLEAR_UAV with a packed integer alias (elem_bytes),
#                 RESOLVE format, COPY_TEXTURE between two different formats (window only).
# Metal formats follow src/unix/src/formats.rs (parsed from it), as TexShape::descriptor does: depth-stencil typeless
# resources become depth formats, colour views of depth textures read depth.
import sys, struct, collections, os, re

HERE = os.path.dirname(os.path.abspath(__file__))
FMT_RS = os.path.join(HERE, '..', '..', 'src', 'unix', 'src', 'formats.rs')

def parse_formats():
    src = open(FMT_RS).read()
    body = src[src.index('pub fn mtl_format'):]
    body = body[:body.index('\n}\n')]
    m = {}
    for line in body.splitlines():
        r = re.match(r'\s*([\d |]+)=>\s*F::(\w+)', line)
        if r:
            for n in r.group(1).split('|'):
                m[int(n)] = r.group(2)
    return m

MTL = parse_formats()
DXGI_NAMES = {1: 'R32G32B32A32_TYPELESS', 2: 'R32G32B32A32_FLOAT', 9: 'R16G16B16A16_TYPELESS', 10: 'R16G16B16A16_FLOAT',
              11: 'R16G16B16A16_UNORM', 15: 'R32G32_TYPELESS', 16: 'R32G32_FLOAT', 19: 'R32G8X24_TYPELESS',
              20: 'D32_FLOAT_S8X24_UINT', 21: 'R32_FLOAT_X8X24_TYPELESS', 22: 'X32_TYPELESS_G8X24_UINT',
              23: 'R10G10B10A2_TYPELESS', 24: 'R10G10B10A2_UNORM', 25: 'R10G10B10A2_UINT', 26: 'R11G11B10_FLOAT',
              27: 'R8G8B8A8_TYPELESS', 28: 'R8G8B8A8_UNORM', 29: 'R8G8B8A8_UNORM_SRGB', 30: 'R8G8B8A8_UINT',
              33: 'R16G16_TYPELESS', 34: 'R16G16_FLOAT', 35: 'R16G16_UNORM', 36: 'R16G16_UINT', 39: 'R32_TYPELESS',
              40: 'D32_FLOAT', 41: 'R32_FLOAT', 42: 'R32_UINT', 44: 'R24G8_TYPELESS', 45: 'D24_UNORM_S8_UINT',
              46: 'R24_UNORM_X8_TYPELESS', 47: 'X24_TYPELESS_G8_UINT', 48: 'R8G8_TYPELESS', 49: 'R8G8_UNORM',
              53: 'R16_TYPELESS', 54: 'R16_FLOAT', 55: 'D16_UNORM', 56: 'R16_UNORM', 57: 'R16_UINT', 60: 'R8_TYPELESS',
              61: 'R8_UNORM', 62: 'R8_UINT', 67: 'R9G9B9E5_SHAREDEXP', 71: 'BC1_UNORM', 72: 'BC1_UNORM_SRGB',
              77: 'BC3_UNORM', 78: 'BC3_UNORM_SRGB', 80: 'BC4_UNORM', 83: 'BC5_UNORM', 87: 'B8G8R8A8_UNORM',
              90: 'B8G8R8A8_TYPELESS', 91: 'B8G8R8A8_UNORM_SRGB', 95: 'BC6H_UF16', 98: 'BC7_UNORM', 99: 'BC7_UNORM_SRGB'}
TYPELESS = {1, 5, 9, 15, 19, 23, 27, 33, 39, 44, 48, 53, 60, 70, 73, 76, 79, 82, 90, 92, 94, 97}
DEPTH = {'Depth32Float', 'Depth16Unorm', 'Depth32Float_Stencil8', 'X32_Stencil8'}
BPP = {'RGBA32Float': 16, 'RGBA32Uint': 16, 'RGBA16Float': 8, 'RGBA16Unorm': 8, 'RGBA16Uint': 8, 'RG32Float': 8,
       'RG32Uint': 8, 'Depth32Float_Stencil8': 5, 'Depth32Float': 4, 'R32Float': 4, 'R32Uint': 4, 'RGB10A2Unorm': 4,
       'RG11B10Float': 4, 'RGBA8Unorm': 4, 'RGBA8Unorm_sRGB': 4, 'BGRA8Unorm': 4, 'RG16Float': 4, 'RG16Unorm': 4,
       'RG16Uint': 4, 'RGB9E5Float': 4, 'RG8Unorm': 2, 'R16Float': 2, 'R16Unorm': 2, 'R16Uint': 2, 'Depth16Unorm': 2,
       'R8Unorm': 1, 'R8Uint': 1}

def name(d): return DXGI_NAMES.get(d, str(d))

def texture_format(dxgi, ds):
    if ds:
        if dxgi == 39: return 'Depth32Float'
        if dxgi == 53: return 'Depth16Unorm'
        if dxgi in (44, 19): return 'Depth32Float_Stencil8'
    return MTL.get(dxgi)

def view_format(base, dxgi):
    if base in DEPTH:
        return 'X32_Stencil8' if dxgi in (22, 47) else base
    return MTL.get(dxgi)

def strip_srgb(f): return f.replace('_sRGB', '') if f else f

def relation(base, v):
    if v is None or v == base: return 'same'
    if strip_srgb(v) == strip_srgb(base): return 'srgb'
    return 'other'

class Tex:
    def __init__(s, seq, p):
        (_, s.w, s.h, s.dxgi, s.flags, s.handle, s.mips, s.array, _, s.dim, s.samples, s.heap, s.off) = \
            struct.unpack_from('<QIIIIQIIQIIQQ', p, 0)
        s.seq = seq
        s.base = texture_format(s.dxgi, s.flags & 4 != 0)
        if s.flags & 2 and s.dxgi == 39 and s.base == 'R32Float': s.base = 'R32Uint'
        s.views = collections.Counter()      # (source, dxgi format) -> count
        s.uav_used = False
        s.rt_used = False
        s.cleared_alias = 0

    def bytes(s): return s.w * max(s.h, 1) * max(s.array, 1) * BPP.get(s.base, 4) * max(s.samples, 1)

def main():
    f = open(sys.argv[1], 'rb')
    assert f.read(16)[:8] == b'M4DXCAP1'
    live = {}             # handle -> Tex
    every = []
    inwin = False
    frames = 0
    while True:
        h = f.read(16)
        if len(h) < 16: break
        kind, aux, ln = struct.unpack('<IIQ', h)
        if kind == 6:
            f.seek(ln, 1)
            if aux == 1: inwin = True
            if aux == 2: break
            continue
        if kind != 1 or aux not in (2, 4, 6, 7, 18):
            f.seek(ln, 1); continue
        p = f.read(ln)
        seq, st, nb, extra, plen = struct.unpack_from('<QIIQQ', p, 0)
        params = p[32:32 + plen]
        o = 32 + plen
        blobs = []
        for i in range(nb):
            (bl,) = struct.unpack_from('<Q', p, o); o += 8
            blobs.append(p[o:o + bl]); o += bl
        if aux == 6:
            if inwin: frames += 1
        elif aux == 4:
            t = Tex(seq, params)
            if st == 0 and t.handle:
                live[t.handle] = t; every.append(t)
        elif aux == 2:
            live.pop(struct.unpack_from('<Q', params, 0)[0], None)
        elif aux == 18:
            tex, fmt = struct.unpack_from('<QI', params, 0)
            t = live.get(tex)
            if t and st == 0: t.views[('view', fmt or t.dxgi)] += 1
        elif aux == 7 and inwin:
            for s in blobs[1:]:
                q = 0
                while q + 8 <= len(s):
                    op, fl, sz = struct.unpack_from('<HHI', s, q)
                    if sz == 0: break
                    if op == 4:   # SET_RENDER_TARGETS
                        count, hasd = struct.unpack_from('<II', s, q + 8)
                        for i in range(min(count, 8)):
                            tex, fmt = struct.unpack_from('<QI', s, q + 16 + 24 * i)
                            t = live.get(tex)
                            if t: t.views[('rtv', fmt)] += 1; t.rt_used = True
                        if hasd & 1:
                            tex, fmt = struct.unpack_from('<QI', s, q + 16 + 24 * 8)
                            t = live.get(tex)
                            if t: t.views[('dsv', fmt)] += 1; t.rt_used = True
                    elif op == 2:   # CLEAR_RTV
                        tex, = struct.unpack_from('<Q', s, q + 8)
                        fmt, = struct.unpack_from('<I', s, q + 32)
                        t = live.get(tex)
                        if t: t.views[('clear_rtv', fmt)] += 1
                    elif op == 25:  # CLEAR_UAV
                        tex, = struct.unpack_from('<Q', s, q + 8)
                        vals = struct.unpack_from('<4I', s, q + 40)
                        eb, = struct.unpack_from('<I', s, q + 76)
                        t = live.get(tex)
                        if t:
                            t.uav_used = True
                            if eb in (2, 4, 8):
                                t.cleared_alias += 1
                                t.views[('clear_uav_alias%s' % ('0' if not any(vals) else 'X'),
                                         {2: 57, 4: 42, 8: 17}[eb])] += 1
                    elif op == 1:   # BARRIER
                        tex, before, after = struct.unpack_from('<QII', s, q + 8)
                        t = live.get(tex)
                        if t and (after & 0x8 or before & 0x8): t.uav_used = True
                    elif op == 22:  # COPY_TEXTURE
                        src, dst = struct.unpack_from('<QQ', s, q + 8)
                        a, b = live.get(src), live.get(dst)
                        if a and b and a.base != b.base:
                            a.views[('copy_to', b.dxgi)] += 1; b.views[('copy_from', a.dxgi)] += 1
                    elif op == 28:  # RESOLVE
                        src, dst = struct.unpack_from('<QQ', s, q + 8)
                        fmt, = struct.unpack_from('<I', s, q + 36)
                        for t in (live.get(src), live.get(dst)):
                            if t: t.views[('resolve', fmt)] += 1
                    q += sz
    alive = list(live.values())
    print(f'capture {sys.argv[1]}: {frames} frames, textures live at window end {len(alive)} (created in total {len(every)})')

    def cls(t):
        rels = {relation(t.base, view_format(t.base, fmt)) for (src, fmt) in t.views}
        return 'other' if 'other' in rels else 'srgb' if 'srgb' in rels else 'same'
    groups = collections.defaultdict(list)
    for t in alive:
        kind = 'depth' if t.base in DEPTH else 'rt' if t.flags & 1 else 'uav' if t.flags & 2 else 'static'
        if kind == 'rt' and t.flags & 2: kind = 'rt+uav'
        groups[(kind, 'typeless' if t.dxgi in TYPELESS else 'typed', cls(t))].append(t)
    print('\ntextures by kind / resource format type / views in another Metal format (count, MiB of mip 0)')
    print('%-8s %-9s %-6s %6s %9s' % ('kind', 'format', 'views', 'count', 'MiB'))
    for k in sorted(groups):
        v = groups[k]
        print('%-8s %-9s %-6s %6d %9.1f' % (k + (len(v), sum(t.bytes() for t in v) / 2**20)))

    print('\nRT/UAV/depth textures, by resource format (count; the Metal formats they are viewed in, other than their own):')
    byfmt = collections.defaultdict(lambda: [0, 0, collections.Counter(), collections.Counter()])
    for t in alive:
        if not t.flags & 7: continue
        e = byfmt[(name(t.dxgi), t.base, t.flags & 7)]
        e[0] += 1; e[1] += t.bytes()
        for (src, fmt), n in t.views.items():
            vf = view_format(t.base, fmt)
            if vf != t.base: e[2]['%s:%s' % (src, vf)] += 1
            e[3][src] += 1
    for (dn, base, fl), (n, by, other, srcs) in sorted(byfmt.items(), key=lambda x: -x[1][1]):
        flags = '+'.join(x for b, x in ((1, 'RT'), (2, 'UAV'), (4, 'DS')) if fl & b)
        print('  %-26s %-22s %-9s %4d %8.1f MiB  %s' % (dn, base, flags, n, by / 2**20,
              ', '.join('%s x%d' % kv for kv in sorted(other.items())) or '-'))

    uav = [t for t in alive if t.flags & 2]
    unused = [t for t in uav if not t.uav_used]
    print('\nUNORDERED_ACCESS textures: %d (%.1f MiB); never in a UAV barrier state or UAV-cleared in the window: %d (%.1f MiB)'
          % (len(uav), sum(t.bytes() for t in uav) / 2**20, len(unused), sum(t.bytes() for t in unused) / 2**20))
    c = collections.Counter((name(t.dxgi), t.base, t.flags & 7) for t in unused)
    for (dn, base, fl), n in c.most_common(20):
        print('  %-26s %-22s flags %d x%d' % (dn, base, fl, n))
    al = [t for t in alive if t.cleared_alias]
    print('\nUAV clears through a packed-integer alias view (ClearUnorderedAccessViewUint on float16/R11G11B10/RGB9E5):'
          ' %d textures' % len(al))
    for t in al:
        print('  %-26s %-14s %dx%d clears %s' % (name(t.dxgi), t.base, t.w, t.h,
              dict((k[0], n) for k, n in t.views.items() if k[0].startswith('clear_uav'))))

if __name__ == '__main__':
    main()
