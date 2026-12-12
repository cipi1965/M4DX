# SPDX-License-Identifier: LGPL-3.0-or-later
# census.py <capture.bin>: per-frame census of unix calls and command-stream ops in an M4DX capture window.
import sys, struct, collections
CALLS = ["PROBE","DEVICE_CREATE","OBJECT_RELEASE","QUEUE_CREATE","TEXTURE_CREATE","SWAPCHAIN_CREATE","SWAPCHAIN_PRESENT",
 "QUEUE_SUBMIT","FENCE_CREATE","QUEUE_SIGNAL","QUEUE_WAIT","FENCE_GET","FENCE_WAIT","DEBUG_READ_PIXEL","BUFFER_CREATE",
 "ROOTSIG_CREATE","PIPELINE_CREATE_GRAPHICS","SAMPLER_CREATE","VIEW_CREATE","PIPELINE_CREATE_COMPUTE","HEAP_CREATE",
 "ALLOCATION_INFO","BUFFER_VIEW_CREATE","SWAPCHAIN_RESIZE","TEXTURE_RW","ALLOCATOR_CREATE","ALLOCATOR_RESET","LIST_ENCODE",
 "LIST_RELEASE","GPU_TIMESTAMP","FENCE_NOTIFY","FENCE_NOTIFY_WAIT","STEREO_OUTPUT",
 "OUTPUT_HDR","SWAPCHAIN_COLORSPACE"]
OPS = ["NOP","BARRIER","CLEAR_RTV","SET_PIPELINE","SET_RENDER_TARGETS","SET_VIEWPORTS","SET_SCISSORS","SET_TOPOLOGY",
 "SET_VERTEX_BUFFERS","DRAW","SET_ROOT_SIGNATURE","SET_DESCRIPTOR_HEAPS","SET_ROOT_TABLE","SET_ROOT_DESCRIPTOR",
 "SET_ROOT_CONSTANTS","SET_INDEX_BUFFER","DRAW_INDEXED","COPY_BUFFER","COPY_BUFFER_TO_TEXTURE","DISPATCH","CLEAR_DSV",
 "COPY_TEXTURE_TO_BUFFER","COPY_TEXTURE","WRITE_QUERY","EXECUTE_INDIRECT","CLEAR_UAV","SET_BLEND_FACTOR","SET_STENCIL_REF",
 "RESOLVE","WRITE_IMMEDIATE","SET_PREDICATION","SO_SET_TARGETS","SET_DEPTH_BIAS","SET_STENCIL_REFS","DISCARD"]
f = open(sys.argv[1], 'rb')
hdr = f.read(16)
assert hdr[:8] == b'M4DXCAP1'
inwin = False
frames = 0
calls = collections.Counter(); ops = collections.Counter(); opbytes = collections.Counter()
lists = 0; streambytes = 0; nsub = 0; listsizes = []
vbcount = collections.Counter(); vpcount = collections.Counter(); sccount = collections.Counter(); rcn = collections.Counter()
while True:
    h = f.read(16)
    if len(h) < 16: break
    kind, aux, ln = struct.unpack('<IIQ', h)
    if kind == 6:
        f.seek(ln, 1)
        if aux == 1: inwin = True
        if aux == 2: break
        continue
    if kind != 1 or not inwin:
        f.seek(ln, 1); continue
    if aux == 6 and inwin: frames += 1
    calls[aux] += 1
    if aux not in (7, 27):
        f.seek(ln, 1); continue
    p = f.read(ln)
    seq, st, nb, extra, plen = struct.unpack_from('<QIIQQ', p, 0)
    o = 32 + plen
    blobs = []
    for i in range(nb):
        (bl,) = struct.unpack_from('<Q', p, o); o += 8
        blobs.append(p[o:o+bl]); o += bl
    streams = blobs[1:] if aux == 7 else []  # LIST_ENCODE streams are submitted too
    if aux == 7: nsub += 1
    for s in streams:
        if not s: continue
        lists += 1; streambytes += len(s); listsizes.append(len(s))
        q = 0
        while q + 8 <= len(s):
            op, fl, sz = struct.unpack_from('<HHI', s, q)
            ops[op] += 1; opbytes[op] += sz
            if op == 8: vbcount[struct.unpack_from('<I', s, q+12)[0]] += 1
            if op == 5: vpcount[struct.unpack_from('<I', s, q+8)[0]] += 1
            if op == 6: sccount[struct.unpack_from('<I', s, q+8)[0]] += 1
            if op == 14: rcn[struct.unpack_from('<I', s, q+20)[0]] += 1
            if sz == 0: break
            q += sz
F = max(frames, 1)
print(f"frames {frames}")
print("unix calls per frame:")
for c, n in sorted(calls.items(), key=lambda x: -x[1]):
    print(f"  {CALLS[c] if c < len(CALLS) else c:28s} {n/F:9.1f}")
print(f"submits/frame {nsub/F:.1f}  lists/frame {lists/F:.1f}  stream KB/frame {streambytes/F/1024:.1f}  mean list {streambytes/max(lists,1)/1024:.1f} KB")
print("ops per frame (count, KB):")
for o_, n in sorted(ops.items(), key=lambda x: -x[1]):
    print(f"  {OPS[o_] if o_ < len(OPS) else o_:24s} {n/F:9.1f} {opbytes[o_]/F/1024:8.1f}")
print("VB counts", dict(vbcount.most_common(6)))
print("viewport counts", dict(vpcount.most_common(4)), "scissor counts", dict(sccount.most_common(4)))
print("root const counts", dict(rcn.most_common(8)))
