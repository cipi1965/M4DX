#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""shexscan.py <capture.bin> [MiB prefix]: the distinct DXBC containers in a capture (or any file), and whether
M4DX_DXBC_BINDINGS can read their bindings: a port of src/unix/src/dxbc_scan.rs `scan_decls` (keep the two in
step). Prints one count per outcome:
  decl ok      SM 4/5.0 without RDEF whose declarations dxbc_scan::bindings reads (stand-in for RDEF)
  rdef         has an RDEF part (bindings from RDEF; the declarations aren't needed)
  dxil/psv0    DXIL or PSV0 part (not SM 4/5 bytecode)
  sm51 / sm6   shader model 5.1 or later (not read: arrays, spaces)
  <reason>     a stripped SM 4/5.0 container the reader refuses (then: "reads anything", as without the flag)
With --strict, exits 1 if any stripped SM 4/5.0 container is refused.
"""
import collections
import mmap
import struct
import sys

CUSTOMDATA = 53
DCL_SRV = (88, 161, 162)
DCL_CB, DCL_SAMPLER = 89, 90
DCL_UAV = (156, 157, 158)
CLASS_LINKAGE = (120, 144, 145, 146)
WANT = {DCL_CB: 8, DCL_SAMPLER: 6, **{o: 7 for o in DCL_SRV}, **{o: 30 for o in DCL_UAV}}


def parts(c):
    n = struct.unpack_from('<I', c, 28)[0]
    out = {}
    for i in range(n):
        o = struct.unpack_from('<I', c, 32 + 4 * i)[0]
        size = struct.unpack_from('<I', c, o + 4)[0]
        out[bytes(c[o:o + 4])] = c[o + 8:o + 8 + size]
    return out


def scan(code):
    """(outcome, registers): mirrors scan_decls; outcome 'decl ok' or why it returns None."""
    n = len(code) // 4

    def rd(i):
        if i >= n:
            raise IndexError
        return struct.unpack_from('<I', code, 4 * i)[0]

    try:
        ver = rd(0)
        major, minor = (ver >> 4) & 0xf, ver & 0xf
        if major > 5:
            return 'sm6', None
        if major == 5 and minor >= 1:
            return 'sm51', None
        total = min(rd(1), n)
        regs = []
        i = 2
        while i < total:
            tok = rd(i)
            op = tok & 0x7ff
            ln = rd(i + 1) if op == CUSTOMDATA else (tok >> 24) & 0x7f
            if ln == 0:
                return 'length 0 (op %d)' % op, None
            if op in CLASS_LINKAGE:
                return 'class linkage (op %d)' % op, None
            if op in WANT:
                o = i + 1
                if tok & 0x80000000:
                    while rd(o) & 0x80000000:
                        o += 1
                    o += 1
                t = rd(o)
                k = o
                while rd(k) & 0x80000000:
                    k += 1
                dims = (t >> 20) & 3
                ty = (t >> 12) & 0xff
                immediate = all((t >> (22 + 3 * d)) & 7 == 0 for d in range(dims))
                if ty != WANT[op]:
                    return 'op %d operand type %d' % (op, ty), None
                if not (dims == 1 or (op == DCL_CB and dims == 2)):
                    return 'op %d %d-D' % (op, dims), None
                if not immediate:
                    return 'op %d not immediate' % op, None
                if k + dims >= i + ln:
                    return 'op %d index outside the instruction' % op, None
                regs.append((op, rd(k + 1)))
            i += ln
        if i != total:
            return 'walk ends past the program', None
        return 'decl ok', regs
    except IndexError:
        return 'truncated', None


def main():
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    strict = '--strict' in sys.argv
    if not args:
        sys.exit(__doc__)
    f = open(args[0], 'rb')
    mm = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
    lim = (int(args[1]) << 20) if len(args) > 1 else len(mm)
    seen = set()
    why = collections.Counter()
    kinds = collections.Counter()
    pos = 0
    while True:
        pos = mm.find(b'DXBC', pos, lim)
        if pos < 0:
            break
        try:
            size = struct.unpack_from('<I', mm, pos + 24)[0]
            if size > 1 << 24 or pos + size > len(mm):
                pos += 4
                continue
            c = mm[pos:pos + size]
            pos += 4
            if c in seen:
                continue
            p = parts(c)
        except (struct.error, IndexError):
            pos += 4
            continue
        seen.add(c)
        code = p.get(b'SHEX') or p.get(b'SHDR')
        if b'DXIL' in p or b'PSV0' in p:
            why['dxil/psv0'] += 1
            continue
        if not code:
            why['no code part'] += 1
            continue
        if b'RDEF' in p:
            why['rdef'] += 1
            continue
        res, regs = scan(code)
        prog = struct.unpack_from('<I', code, 0)[0] >> 16 if len(code) >= 4 else -1
        kinds[prog] += 1
        why[res] += 1
    print(len(seen), 'distinct containers; stripped SM 4/5 by program type (0 PS, 1 VS, 2 GS, 3 HS, 4 DS, 5 CS):',
          dict(sorted(kinds.items())))
    for k, v in why.most_common():
        print('%7d  %s' % (v, k))
    refused = sum(v for k, v in why.items() if k not in ('decl ok', 'rdef', 'dxil/psv0', 'no code part', 'sm51', 'sm6'))
    if strict and refused:
        sys.exit(1)


if __name__ == '__main__':
    main()
