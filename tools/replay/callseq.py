# SPDX-License-Identifier: LGPL-3.0-or-later
# seq.py <capture.bin> [frame]: prints the sequence of queue calls (submit/signal/wait/fence wait/present) of one captured frame.
import sys, struct
f = open(sys.argv[1], 'rb'); f.read(16)
want = int(sys.argv[2]) if len(sys.argv) > 2 else 10
inwin = False; frame = 0; ngets = 0
qn = {}
def q(h):
    return qn.setdefault(h, 'q%d' % len(qn))
while True:
    h = f.read(16)
    if len(h) < 16: break
    kind, aux, ln = struct.unpack('<IIQ', h)
    if kind == 6:
        f.seek(ln, 1)
        if aux == 1: inwin = True
        if aux == 2: break
        continue
    if kind != 1 or not inwin or aux not in (6, 7, 9, 10, 11, 12):
        f.seek(ln, 1); continue
    p = f.read(ln)
    seq, st, nb, extra, plen = struct.unpack_from('<QIIQQ', p, 0)
    par = p[32:32+plen]
    if aux == 6:
        if frame == want: print('PRESENT'); break
        frame += 1; continue
    if frame != want: continue
    if aux == 11: ngets += 1; continue
    if ngets: print(f'  GetCompletedValue x{ngets}'); ngets = 0
    if aux == 7:
        qh, lists, cnt = struct.unpack_from('<QQI', par, 0)
        o = 32 + plen; sizes = []
        for i in range(nb):
            (bl,) = struct.unpack_from('<Q', p, o); o += 8
            if i > 0: sizes.append(bl)
            o += bl
        print(f'ECL {q(qh)} lists={cnt} KB={sum(sizes)/1024:.0f}')
    elif aux in (9, 10):
        qh, fh, v = struct.unpack_from('<QQQ', par, 0)
        print(f"{'SIGNAL' if aux == 9 else 'WAIT  '} {q(qh) if qh else 'cpu'} fence={fh & 0xffffff:x} v={v}")
    elif aux == 12:
        fh, v, to = struct.unpack_from('<QQI', par, 0)
        print(f'FENCE_WAIT (CPU blocks) fence={fh & 0xffffff:x} v={v}')
