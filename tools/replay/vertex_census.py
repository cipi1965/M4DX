#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""vertex_census.py <capture dir>: vertex layouts and depth-stencil use of the draws in a frame capture, CPU only.

  --frame N        frame of the window to look at (default 5)
  --passes         list the render passes (runs of draws on the same targets) in submit order
  --top N          the N largest draws per class (default 5)
  --after-copy     draws on a depth buffer after it was copied in the middle of its G-buffer pass, and what they write
  --indices        read the index buffers of the G-buffer and shadow draws: unique vertices per draw, and with --check whether
                   every index lies inside every per-vertex buffer view (slow on a capture.binz; needs numpy)
  --check          consistency checks of the parsing (exit 1 on a failure)

Reads capture.bin or capture.binz. Classes: gbuffer = 3 or more colour targets and depth; shadow = depth only on a
target that no G-buffer pass uses; prepass = depth only on a G-buffer depth buffer; other = the rest.
"used" elements are those in the vertex shader's input signature (M4DX puts only these in the Metal vertex descriptor; a
declared input the shader never reads still counts). The stride is the bound buffer view's: M4DX always makes it dynamic
(MTLBufferLayoutStrideDynamic), as D3D12 has no stride in the pipeline.
Vertices are index_count (or vertex_count) x instances: invocations before the GPU's vertex reuse. ExecuteIndirect counts
live in GPU memory and are listed separately.
"""
import argparse, collections, ctypes, os, struct, sys

K_CALL, K_MEM, K_SNAP, K_TEX, K_FENCE, K_MARK, K_BBID = range(1, 8)
TEXTURE, PRESENT, SUBMIT, BUFFER, GPIPE, HEAP = 4, 6, 7, 14, 16, 20
OP = dict(PIPE=3, RTS=4, TOPO=7, VB=8, DRAW=9, IB=15, DRAWI=16, CLEAR_DSV=20, COPY_BT=18, COPY_TB=21, COPYT=22, EI=24, STREF=27, STREFS=33)
# DXGI_FORMAT: name, bytes, packed
FMT = {2: ('float4', 16, 0), 3: ('uint4', 16, 0), 4: ('int4', 16, 0), 6: ('float3', 12, 0), 7: ('uint3', 12, 0), 10: ('half4', 8, 1),
       11: ('unorm16x4', 8, 1), 12: ('ushort4', 8, 1), 13: ('snorm16x4', 8, 1), 14: ('short4', 8, 1), 16: ('float2', 8, 0),
       17: ('uint2', 8, 0), 18: ('int2', 8, 0), 24: ('unorm10-10-10-2', 4, 1), 25: ('uint10-10-10-2', 4, 1), 26: ('float11-11-10', 4, 1),
       28: ('unorm8x4', 4, 1), 29: ('srgb8x4', 4, 1), 30: ('uchar4', 4, 1), 31: ('snorm8x4', 4, 1), 32: ('char4', 4, 1), 34: ('half2', 4, 1),
       35: ('unorm16x2', 4, 1), 36: ('ushort2', 4, 1), 37: ('snorm16x2', 4, 1), 38: ('short2', 4, 1), 41: ('float', 4, 0), 42: ('uint', 4, 0),
       43: ('int', 4, 0), 49: ('unorm8x2', 2, 1), 50: ('uchar2', 2, 1), 51: ('snorm8x2', 2, 1), 54: ('half', 2, 1), 56: ('unorm16', 2, 1),
       57: ('ushort', 2, 1), 58: ('snorm16', 2, 1), 61: ('unorm8', 1, 1), 62: ('uchar', 1, 1), 87: ('bgra8', 4, 1)}


class Packed:
    """capture.binz (src/unix/src/capture_pack.rs) as a seekable stream."""
    def __init__(self, path):
        self.f = open(path, 'rb')
        magic, self.block, n = struct.unpack('<8sII', self.f.read(16))
        assert magic == b'M4DXCAPZ'
        self.idx = [struct.unpack('<IIQ', self.f.read(16)) for _ in range(n)]
        self.lib = ctypes.CDLL('/usr/lib/libcompression.dylib')
        self.lib.compression_decode_buffer.restype = ctypes.c_size_t
        self.lib.compression_decode_buffer.argtypes = [ctypes.c_char_p, ctypes.c_size_t, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_void_p, ctypes.c_int]
        self.pos, self.cur, self.buf = 0, -1, b''

    def read(self, n):
        out = []
        while n > 0:
            b = self.pos // self.block
            if b >= len(self.idx):
                break
            if b != self.cur:
                raw, stored, off = self.idx[b]
                self.f.seek(off)
                s = self.f.read(stored)
                if raw != stored:
                    d = ctypes.create_string_buffer(raw)
                    assert self.lib.compression_decode_buffer(d, raw, s, stored, None, 0x801) == raw
                    s = d.raw
                self.cur, self.buf = b, s
            o = self.pos % self.block
            part = self.buf[o:o + n]
            if not part:
                break
            out.append(part)
            self.pos += len(part)
            n -= len(part)
        return b''.join(out)

    def seek(self, n, whence=0):
        self.pos = self.pos + n if whence == 1 else n


def open_cap(d):
    p = os.path.join(d, 'capture.bin')
    f = open(p, 'rb') if os.path.exists(p) else Packed(os.path.join(d, 'capture.binz'))
    assert f.read(16)[:8] == b'M4DXCAP1'
    return f


def call(p):
    seq, status, nb, extra, plen = struct.unpack_from('<QIIQQ', p, 0)
    o, blobs = 32 + plen, []
    for _ in range(nb):
        n, = struct.unpack_from('<Q', p, o)
        blobs.append(p[o + 8:o + 8 + n])
        o += 8 + n
    assert o == len(p), 'call record length'
    return seq, status, p[32:32 + plen], blobs


def signature(dxbc):
    """Input signature of a DXBC container: {semantic+index lower case: component mask}, or None."""
    if dxbc[:4] != b'DXBC':
        return None
    n, = struct.unpack_from('<I', dxbc, 28)
    for off in struct.unpack_from(f'<{n}I', dxbc, 32):
        tag = dxbc[off:off + 4]
        if tag not in (b'ISG1', b'ISGN'):
            continue
        base = off + 8
        cnt, _ = struct.unpack_from('<II', dxbc, base)
        sz, sk = (32, 4) if tag == b'ISG1' else (24, 0)
        res = {}
        for i in range(cnt):
            nameoff, sidx, _sv, _ct, _reg, mask, _rw = struct.unpack_from('<IIIIIBB', dxbc, base + 8 + i * sz + sk)
            e = dxbc.index(b'\0', base + nameoff)
            res[dxbc[base + nameoff:e].decode().lower() + str(sidx)] = mask
        return res
    return None


class Memory:
    """Bytes at a GPU address at the window's start (buffers in default heaps; CPU-written memory may have changed since)."""
    def __init__(self, f):
        self.f, self.heaps, self.bufs, self.snaps = f, {}, [], collections.defaultdict(list)

    def heap(self, seq, prm):
        self.heaps[struct.unpack_from('<Q', prm, 24)[0]] = seq

    def buffer(self, seq, prm):
        size, = struct.unpack_from('<Q', prm, 8)
        va, _cpu, ph, off = struct.unpack_from('<4Q', prm, 32)
        self.bufs.append((va, size, self.heaps.get(ph) if ph else seq, off if ph else 0))

    def read(self, va, n):
        for b, size, seq, off in self.bufs:
            if b <= va and va + n <= b + size:
                o = off + va - b
                out = b''
                for so, sn, pos in self.snaps.get(seq, ()):
                    if so <= o < so + sn:
                        self.f.seek(pos + o - so)
                        k = min(n - len(out), so + sn - o)
                        out += self.f.read(k)
                        o += k
                        if len(out) == n:
                            return out
        return None


class Pipe:
    def __init__(self, prm, blobs):
        u = lambda o, n=1: struct.unpack_from(f'<{n}I', prm, o)
        assert len(prm) == 816, 'graphics pipeline params size (wire changed?)'
        self.n_in, self.topo, self.rt_count = u(144, 3)
        self.dsv_fmt, = u(188)
        self.depth_en, self.depth_wr, self.depth_func, self.st_en, self.st_rd, self.st_wr = u(484, 6)
        self.st_front, self.st_back = u(508, 4), u(524, 4)
        self.has_ps, self.emu = struct.unpack_from('<Q', prm, 40)[0] > 0, any(struct.unpack_from('<Q', prm, o)[0] for o in (56, 72))
        self.ok = True
        ia = blobs[6] if len(blobs) > 6 else b''
        assert len(ia) == 56 * self.n_in, 'input layout size'
        self.sig = signature(blobs[0])
        self.elems = []  # (name, format, slot, offset, per_instance, used)
        for i in range(self.n_in):
            name = ia[i * 56:i * 56 + 32].split(b'\0')[0].decode()
            f, slot, off, inst, rate, _si = struct.unpack_from('<6I', ia, i * 56 + 32)
            self.elems.append((name, f, slot, off, inst, bool(self.sig is None or name.lower() in self.sig)))

    def writes_depth(self):
        return bool(self.depth_en and self.depth_wr)

    def writes_stencil(self):
        if not self.st_en:
            return False
        m = self.st_wr & 0xff
        mb = (self.st_wr >> 8) & 0xff if self.st_wr & 0x10000 else m
        keep = lambda s: all(x in (0, 1) for x in s[:3])  # 1 = KEEP
        return bool((m and not keep(self.st_front)) or (mb and not keep(self.st_back)))


def fmt(f):
    return FMT.get(f, (f'dxgi{f}', 0, 0))


def layout(d, only_used=True):
    p, vb = d['pipe'], d['vb']
    return tuple((n, fmt(f)[0], s, o, vb.get(s, (0, 0, 0))[2], 'inst' if i else '') for n, f, s, o, i, used in p.elems if used or not only_used)


def kind(d):
    e = [x for x in d['pipe'].elems if x[5]]
    if not e:
        return 'no vertex inputs (fetched in the shader)'
    v = [x for x in e if not x[4]]
    pos = [x for x in v if 'pos' in x[0].lower()] or v[:1]
    wide = [x for x in v if not fmt(x[1])[2]]
    p = ('position ' + '+'.join(fmt(x[1])[0] for x in pos)) if pos else 'instance data only'
    rest = [x for x in v if x not in pos]
    if rest:
        p += ', rest ' + ('packed' if not [x for x in rest if x in wide] else 'wide' if all(x in wide for x in rest) else 'mixed')
    return p


def load(cap, want):
    f, tex, pipes, win, frame, frames = open_cap(cap), {}, {}, False, 0, []
    events, fails, mem, at = [], collections.Counter(), Memory(f), 16
    while True:
        f.seek(at)
        h = f.read(16)
        if len(h) < 16:
            break
        k, aux, ln = struct.unpack('<IIQ', h)
        assert 1 <= k <= 7, f'record kind {k}'
        body, at = at + 16, at + 16 + ln
        if k == K_SNAP:
            s, o = struct.unpack('<QQ', f.read(16))
            mem.snaps[s].append((o, ln - 16, body + 16))
            continue
        if k == K_MARK:
            if aux == 1:
                win = True
            elif aux == 2:
                break
            continue
        if k != K_CALL or aux not in (TEXTURE, PRESENT, SUBMIT, GPIPE, BUFFER, HEAP):
            continue
        seq, status, prm, blobs = call(f.read(ln))
        if aux == TEXTURE:
            w, hh, fm, fl = struct.unpack_from('<4I', prm, 8)
            t, = struct.unpack_from('<Q', prm, 24)
            tex[t] = (w, hh, fm, fl)
        elif aux == GPIPE:
            pipes[struct.unpack_from('<Q', prm, 552)[0]] = Pipe(prm, blobs)
        elif aux == HEAP:
            mem.heap(seq, prm)
        elif aux == BUFFER:
            mem.buffer(seq, prm)
        elif aux == PRESENT:
            frame += 1
        elif aux == SUBMIT and frame == want:
            q, = struct.unpack_from('<Q', prm, 0)
            for li, s in enumerate(blobs[1:]):
                walk(s, (seq, li, q), tex, pipes, events, fails)
    return events, tex, fails, mem


def walk(s, where, tex, pipes, ev, fails):
    st = dict(pipe=None, vb={}, rts=(), depth=None, ro=0, topo=0, ib=None)
    q = 0
    while q < len(s):
        op, _fl, sz = struct.unpack_from('<HHI', s, q)
        if sz < 8 or sz % 8 or q + sz > len(s) or op > 35:
            fails['bad op record'] += 1
            return
        a = q + 8
        if op == OP['PIPE']:
            h, = struct.unpack_from('<Q', s, a)
            st['pipe'] = pipes.get(h)
            if h not in pipes:
                st['pipe'] = None  # a compute pipeline, or unknown: checked at the draw
        elif op == OP['RTS']:
            n, hd = struct.unpack_from('<II', s, a)
            v = [struct.unpack_from('<Q4I', s, a + 8 + 24 * i) for i in range(9)]
            st['rts'], st['depth'], st['ro'] = tuple(v[:n]), v[8] if hd & 1 else None, hd >> 1 & 3
            for x in list(st['rts']) + [st['depth']]:
                if x and x[0] and x[0] not in tex:
                    fails['target not a known texture (back buffers are not listed)'] += 1
        elif op == OP['TOPO']:
            st['topo'], = struct.unpack_from('<I', s, a)
        elif op == OP['VB']:
            b, n = struct.unpack_from('<II', s, a)
            st['vb'] = dict(st['vb'])
            for i in range(n):
                st['vb'][b + i] = struct.unpack_from('<QII', s, a + 8 + 16 * i)
        elif op == OP['IB']:
            st['ib'] = struct.unpack_from('<QII', s, a)
        elif op in (OP['DRAW'], OP['DRAWI'], OP['EI']):
            if op == OP['DRAW']:
                n, inst = struct.unpack_from('<II', s, a)
            elif op == OP['DRAWI']:
                n, inst = struct.unpack_from('<II', s, a)
            else:
                k, _st, mx = struct.unpack_from('<3I', s, a + 32)
                if k == 3:
                    q += sz
                    continue
                n, inst = 0, mx
            if st['pipe'] is None:
                fails['draw without a known graphics pipeline'] += 1
            else:
                d = dict(st, ev='draw', op=op, n=n, inst=inst, where=where, args=struct.unpack_from('<5I', s, a) if op == OP['DRAWI'] else None)
                ev.append(d)
        elif op == OP['CLEAR_DSV']:
            t, dep, sten, fl = struct.unpack_from('<QfII', s, a)
            ev.append(dict(ev='cleards', t=t, flags=fl, where=where))
        elif op == OP['COPYT']:
            src, dst = struct.unpack_from('<QQ', s, a)
            planes, = struct.unpack_from('<I', s, a + 16 + 52)
            ev.append(dict(ev='copy', src=src, dst=dst, planes=planes, where=where))
        elif op == OP['COPY_TB']:
            # copy_buffer_to_texture with the direction reversed: 'dst' is the texture
            t, = struct.unpack_from('<Q', s, a + 24)
            ev.append(dict(ev='copy', src=t, dst=0, planes=0, where=where))
        q += sz


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('cap')
    ap.add_argument('--frame', type=int, default=5)
    ap.add_argument('--top', type=int, default=5)
    for o in ('--passes', '--after-copy', '--indices', '--check'):
        ap.add_argument(o, action='store_true')
    a = ap.parse_args()
    ev, tex, fails, mem = load(a.cap, a.frame)
    draws = [e for e in ev if e['ev'] == 'draw']
    gdepth = {d['depth'][0] for d in draws if len(d['rts']) >= 3 and d['depth']}

    def cls(d):
        if d['depth'] and len(d['rts']) >= 3:
            return 'gbuffer'
        if d['depth'] and not d['rts']:
            return 'prepass' if d['depth'][0] in gdepth else 'shadow'
        return 'other'
    tname = lambda t: '%s %dx%d fmt%d' % ((hex(t & 0xffffff),) + tex[t][:3]) if t in tex else hex(t)

    if a.passes:
        last, run = None, None
        def flush():
            if run:
                print(f"{run['c']:8s} draws {run['d']:5d} ei {run['ei']:3d} verts {run['v']:9d} writes_z {run['wz']:4d} writes_s {run['ws']:4d} | {run['t']}")
        for e in ev:
            if e['ev'] != 'draw':
                flush(); run = None; last = None
                if e['ev'] == 'copy' and e['src'] in tex and tex[e['src']][3] & 4:
                    print(f"  COPY depth {tname(e['src'])} -> {tname(e['dst'])} planes {e['planes']:#x}")
                elif e['ev'] == 'cleards':
                    print(f"  CLEAR depth {tname(e['t'])} flags {e['flags']}")
                continue
            key = (tuple((r[0], r[2], r[3]) for r in e['rts']), e['depth'] and (e['depth'][0], e['depth'][3]))
            if key != last:
                flush()
                last = key
                run = dict(c=cls(e), d=0, ei=0, v=0, wz=0, ws=0, t=f"{len(e['rts'])} rts {tname(e['rts'][0][0]) if e['rts'] else '-'}; depth {tname(e['depth'][0]) if e['depth'] else '-'} slice {e['depth'][3] if e['depth'] else 0} ro {e['ro']}")
            run['d'] += 1; run['ei'] += e['op'] == OP['EI']; run['v'] += e['n'] * e['inst']
            run['wz'] += e['pipe'].writes_depth(); run['ws'] += e['pipe'].writes_stencil()
        flush()

    if a.indices:
        import numpy as np
        cache, seen = {}, collections.Counter()
        for d in draws:
            if cls(d) not in ('gbuffer', 'shadow', 'prepass') or d['op'] != OP['DRAWI'] or not d['n']:
                continue
            w = 2 if d['ib'][2] == 57 else 4
            key = (d['ib'][0] + d['args'][2] * w, d['n'], w)
            if key not in cache:
                b = mem.read(key[0], d['n'] * w)
                x = np.frombuffer(b, '<u%d' % w) if b else None
                if x is not None:
                    x = x[x != (1 << 8 * w) - 1] if d['topo'] == 5 else x
                cache[key] = (len(np.unique(x)), int(x.min()), int(x.max())) if x is not None and len(x) else None
            d['uniq'] = cache[key]
            seen['read' if cache[key] else 'contents not found'] += 1
            if cache[key]:
                base = d['args'][3] - (1 << 32 if d['args'][3] >> 31 else 0)
                for n, fm, s, o, i, used in d['pipe'].elems:
                    va, size, stride = d['vb'].get(s, (0, 0, 0))
                    if used and not i and stride:
                        seen['element ranges checked'] += 1
                        if (base + cache[key][2]) * stride + o + fmt(fm)[1] > size:
                            fails['index past a vertex buffer'] += 1
        print('index buffers:', dict(seen))
    print(f"frame {a.frame}: {len(draws)} draws")
    for c in ('gbuffer', 'prepass', 'shadow', 'other'):
        ds = [d for d in draws if cls(d) == c]
        if not ds:
            continue
        tot = sum(d['n'] * d['inst'] for d in ds)
        print(f"\n== {c}: {len(ds)} draws ({sum(d['op'] == OP['EI'] for d in ds)} ExecuteIndirect), {tot} vertices")
        if a.indices:
            k = [d for d in ds if d.get('uniq')]
            print(f"  {sum(d['uniq'][0] * d['inst'] for d in k)} unique vertices x instances in the {len(k)} draws with known indices ({sum(d['n'] * d['inst'] for d in k)} indices)")
        by = collections.defaultdict(lambda: [0, 0])
        for d in ds:
            by[kind(d)][0] += 1
            by[kind(d)][1] += d['n'] * d['inst']
        for k, (n, v) in sorted(by.items(), key=lambda x: -x[1][1]):
            print(f"  {v:9d} vertices {100 * v / max(tot, 1):5.1f} %  {n:5d} draws  {k}")
        if c == 'other':
            continue
        for d in sorted(ds, key=lambda d: -d['n'] * d['inst'])[:a.top]:
            print(f"  -- {d['n'] * d['inst']} = {d['n']} x {d['inst']} {'indexed' if d['op'] == OP['DRAWI'] else 'plain'} topo {d['topo']} ps {d['pipe'].has_ps} emulated {d['pipe'].emu} ib {hex(d['ib'][0]) if d['ib'] else 0} unique {d['uniq'][0] if d.get('uniq') else '?'}")
            print('     used  :', '; '.join(f"{n} {f} s{s}+{o}/{st}{' ' + i if i else ''}" for n, f, s, o, st, i in layout(d)))
            un = [x for x in layout(d, False) if x not in layout(d)]
            if un:
                print('     unused:', '; '.join(f"{n} {f} s{s}+{o}/{st}{' ' + i if i else ''}" for n, f, s, o, st, i in un))

    if a.after_copy:
        for t in gdepth:
            cp = [i for i, e in enumerate(ev) if e['ev'] == 'copy' and e['src'] == t]
            sets = collections.Counter(e['rts'] for e in draws if e['depth'] and e['depth'][0] == t and cls(e) == 'gbuffer')
            main_set = sets.most_common(1)[0][0]  # the target set with the most draws; others are later passes
            gb = [i for i, e in enumerate(ev) if e['ev'] == 'draw' and e['depth'] and e['depth'][0] == t and e['rts'] == main_set]
            mid = [i for i in cp if gb and gb[0] < i < gb[-1]]
            print(f"\ndepth {tname(t)}: {len(cp)} copies, {len(mid)} inside the G-buffer pass; {len(gb)} G-buffer draws")
            for m in mid:
                for name, idx in (('before', [i for i in gb if i < m]), ('after', [i for i in gb if i > m])):
                    c = collections.Counter()
                    for i in idx:
                        p = ev[i]['pipe']
                        c[(f"depth {'on' if p.depth_en else 'off'} write {p.depth_wr} func {p.depth_func} | stencil {'on' if p.st_en else 'off'} wmask {p.st_wr:#x} front {p.st_front} | dsv read-only {ev[i]['ro']}",
                           '+'.join(w for w, x in (('depth', p.writes_depth() and not ev[i]['ro'] & 1), ('stencil', p.writes_stencil() and not ev[i]['ro'] & 2)) if x) or '-')] += 1
                    print(f' {name} the copy: {len(idx)} draws')
                    for (s, w), n in c.most_common():
                        print(f'   {n:5d}  writes {w:14s} {s}')

    if a.check:
        bad = collections.Counter(fails)
        note = {k: bad.pop(k) for k in list(bad) if '(' in k}  # legal cases
        for d in draws:
            p = d['pipe']
            for n, f, s, o, i, used in p.elems:
                if f not in FMT:
                    bad[f'unknown vertex format {f}'] += 1
                elif used and s not in d['vb']:
                    bad['used slot without a vertex buffer'] += 1
                elif used and d['vb'][s][2] and o + fmt(f)[1] > d['vb'][s][2]:
                    bad['element reaches past the stride'] += 1
            if p.sig is None:
                bad['no input signature'] += 1
            elif any(m and not k.startswith('sv_') and k not in {e[0].lower() for e in p.elems} for k, m in p.sig.items()):
                bad['shader input not in the layout'] += 1
            if p.rt_count != len(d['rts']):
                note['pipeline and bound target counts differ (legal in D3D12)'] = note.get('pipeline and bound target counts differ (legal in D3D12)', 0) + 1
            if d['op'] == OP['DRAWI'] and d['ib'] and d['n'] and (d['args'][2] + d['n']) * (2 if d['ib'][2] == 57 else 4) > d['ib'][1]:
                bad['indices past the index buffer'] += 1
        print('\ncheck:', dict(bad) or 'clean', f'({len(draws)} draws)', note or '')
        return 1 if bad else 0


if __name__ == '__main__':
    sys.exit(main())
