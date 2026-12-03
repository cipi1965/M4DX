#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""gpi2csv.py in.xml out.csv [process-substring]

Flattens an `xctrace export` of the metal-gpu-intervals table (Metal System Trace) into one CSV row per GPU interval:
start_ns, dur_ns, channel (Vertex/Fragment/Compute/Blit...), frame, label, encoder_id, state, process.
Instruments de-duplicates repeated values with id/ref attributes; this resolves them."""
import csv, sys, xml.etree.ElementTree as ET
src, dst = sys.argv[1], sys.argv[2]
want = sys.argv[3] if len(sys.argv) > 3 else ''
ids = {}
def R(e):
    if e is None: return None
    if 'ref' in e.attrib: return ids[e.attrib['ref']]
    if 'id' in e.attrib: ids[e.attrib['id']] = e
    for c in e: R(c)
    return e
n = 0
with open(dst, 'w', newline='') as f:
    w = csv.writer(f)
    w.writerow(['start_ns', 'dur_ns', 'channel', 'frame', 'label', 'encoder_id', 'state', 'process'])
    for ev, row in ET.iterparse(src):
        if row.tag != 'row': continue
        v = [R(x) for x in row]
        if len(v) < 17: continue
        proc = v[10].attrib.get('fmt', '') if v[10] is not None else ''
        if want and want not in proc: continue
        lab = v[6].attrib.get('fmt', '') if v[6] is not None else ''
        enc = ''
        if v[6] is not None:
            for c in v[6].iter():
                if c.tag == 'metal-encoder-id': enc = c.text or ''
        w.writerow([v[0].text, v[1].text, v[2].attrib.get('fmt'), v[3].text if v[3] is not None else '',
                    lab, enc, v[7].attrib.get('fmt', '') if v[7] is not None else '', proc])
        n += 1
        row.clear()
print(f'{n} intervals -> {dst}', file=sys.stderr)
