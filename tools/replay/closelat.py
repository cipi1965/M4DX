# SPDX-License-Identifier: LGPL-3.0-or-later
# closelat.py <capture dir or capture.bin>: how far ahead of ExecuteCommandLists each list was closed, in call
# order (captures hold no timestamps). For M4DX_ENCODE_EARLY: a list closed before earlier submits gets a head
# start when it is encoded at Close instead of on the queue thread. Needs a capture made with encoding at Close
# (LIST_ENCODE records; wire v27 captures such as hzd3 qualify).
import os, struct, sys
from collections import defaultdict

LIST_ENCODE, QUEUE_SUBMIT, PRESENT, SIGNAL, WAIT, FENCE_WAIT = 27, 7, 6, 9, 10, 12
path = sys.argv[1]
if os.path.isdir(path):
    path = os.path.join(path, 'capture.bin')
f = open(path, 'rb')
f.read(16)
inwin = False
frame = 0
ncall = 0
closed = {}  # enc handle -> (call index, frame, size, submits so far, closed bytes so far)
submits = 0
closed_bytes = 0
rows = []  # per submitted list
per_frame = defaultdict(lambda: [0, 0, 0])  # frame -> lists, encoded lists, ECL calls
cpu_waits = 0
while True:
    h = f.read(16)
    if len(h) < 16:
        break
    kind, aux, ln = struct.unpack('<IIQ', h)
    if kind == 6:  # MARK
        f.seek(ln, 1)
        if aux == 1:
            inwin = True
        if aux == 2:
            break
        continue
    if kind != 1 or not inwin or aux not in (LIST_ENCODE, QUEUE_SUBMIT, PRESENT):
        f.seek(ln, 1)
        continue
    p = f.read(ln)
    seq, st, nb, extra, plen = struct.unpack_from('<QIIQQ', p, 0)
    par = p[32:32 + plen]
    ncall += 1
    if aux == PRESENT:
        frame += 1
        continue
    if aux == LIST_ENCODE:
        _a, _d, size, _t, _p, enc = struct.unpack_from('<QQQIIQ', par, 0)
        if enc:
            closed[enc] = (ncall, frame, size, submits, closed_bytes)
        closed_bytes += size
        continue
    # QUEUE_SUBMIT: blob 0 is the m4dx_cmd_list array
    o = 32 + plen
    (bl,) = struct.unpack_from('<Q', p, o)
    arr = p[o + 8:o + 8 + bl]
    lists = [struct.unpack_from('<QQQ', arr, i * 24) for i in range(bl // 24)]
    per_frame[frame][2] += 1
    for (_d, size, enc) in lists:
        per_frame[frame][0] += 1
        c = closed.pop(enc, None) if enc else None
        if c is None:
            rows.append((frame, size, None, None, None, None))
            continue
        per_frame[frame][1] += 1
        ci, cf, _s, csub, cbytes = c
        rows.append((frame, size, ncall - ci, submits - csub, frame - cf, closed_bytes - cbytes - size))
    submits += 1

enc_rows = [r for r in rows if r[2] is not None]
frames = max(1, frame - 1)
print(f'window: {frame} presents, {submits} ExecuteCommandLists, {len(rows)} lists submitted, {len(enc_rows)} encoded at Close')
def pct(v, q):
    v = sorted(v)
    return v[min(len(v) - 1, int(q * len(v)))] if v else 0
for name, idx in (('calls between Close and its ECL', 2), ('ECL calls (any queue) between', 3), ('Presents between', 4), ('stream KB closed in between', 5)):
    v = [r[idx] / (1024 if idx == 5 else 1) for r in enc_rows]
    print(f'{name:36s} p10 {pct(v, .1):8.1f}  p50 {pct(v, .5):8.1f}  p90 {pct(v, .9):8.1f}  max {max(v) if v else 0:8.1f}')
ahead = [r for r in enc_rows if r[3] >= 1]
tot = sum(r[1] for r in enc_rows)
print(f'lists closed before at least one earlier ECL: {len(ahead)}/{len(enc_rows)} ({100 * len(ahead) / max(1, len(enc_rows)):.0f} %), '
      f'{sum(r[1] for r in ahead) / 1024 / frames:.0f} of {tot / 1024 / frames:.0f} KB/frame of stream')
ahead2 = [r for r in enc_rows if r[3] >= 2]
print(f'... before >= 2 earlier ECLs: {len(ahead2)} ({sum(r[1] for r in ahead2) / max(1, tot) * 100:.0f} % of bytes)')
print(f'per frame: {len(rows) / frames:.1f} lists, {submits / frames:.1f} ECL calls')
