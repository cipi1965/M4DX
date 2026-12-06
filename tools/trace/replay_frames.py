#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Per-frame GPU metrics of an m4dx-replay run from its Metal System Trace, cut at the replay's real frames.

A replay presents nothing, so `metal_trace.py --frames N` can only average a window. This script lines the
trace up with the replay's own `gpu.csv` (GPU start/end of every commit, from MTL4CommitFeedback) and cuts
frames there: frame k runs from its first commit's GPU start to its last commit's GPU end (the replay's span).
Idle between frames (the replay's Present waits for every queue, then parses the next frame) is reported apart.

    tools/trace/replay_frames.py <trace> <replay out dir> [--first 5] [--cache DIR] [--json]

Per frame (median over frames first..last): span, GPU busy (union of the target's channel intervals), idle in
the span by metal_trace.py's gap classes, channel times, overlap, compute alongside V/F by command buffer,
command buffers, commits and encoders. Needs metal_trace.py next to it.
"""
import argparse, bisect, collections, csv, json, os, statistics as st, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import metal_trace as mt  # noqa: E402

NS = mt.NS


def load_commits(out):
    rows = list(csv.DictReader(open(os.path.join(out, 'gpu.csv'))))
    by = collections.defaultdict(list)
    for r in rows:
        s, e = float(r['gpu_start_ms']), float(r['gpu_end_ms'])
        if s >= 0 and e >= s:      # a commit with no GPU start time is written with a negative start
            by[int(r['frame'])].append((s, e))
    return by


def align(T, by, first):
    """Offset (ns) that maps replay ms to trace ns: the one under which most commit starts land on a trace
    interval start (+-30 us)."""
    starts = sorted(r['s'] for r in T.R)
    cs = sorted(s for k, v in by.items() if k >= first for s, _ in v)
    if not cs:
        sys.exit('no commits in gpu.csv from frame %d' % first)
    dur = (max(e for k, v in by.items() if k >= first for _, e in v) - cs[0]) * NS
    hi = max(r['e'] for r in T.R)
    sample = cs[::max(1, len(cs) // 120)]
    tol = 30e3
    best = (-1, None)
    lo_i = bisect.bisect_left(starts, hi - dur - 3e9)
    seen = set()
    for t in starts[lo_i:]:
        if t + dur > hi + 1e6:
            break
        off = t - cs[0] * NS
        key = int(off // 1e3)
        if key in seen:
            continue
        seen.add(key)
        n = 0
        for s in sample:
            x = s * NS + off
            j = bisect.bisect_left(starts, x - tol)
            if j < len(starts) and starts[j] <= x + tol:
                n += 1
        if n > best[0]:
            best = (n, off)
    return best[1], best[0] / len(sample)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('trace')
    ap.add_argument('out', help='the replay output dir of the traced run (gpu.csv)')
    ap.add_argument('--first', type=int, default=5, help='first frame (default 5: skips cold frames)')
    ap.add_argument('--process', default='replay')
    ap.add_argument('--cache')
    ap.add_argument('--json', action='store_true')
    a = ap.parse_args()
    ns = argparse.Namespace(process=a.process, run=1, window=None, frames=1, frame_rule='auto', burst_ms=1.0,
                            strict=False, min_gap_us=5.0, eps_us=1.0, submit_lat_us=100.0, driver=True,
                            cache=a.cache)
    T = mt.Trace(a.trace, ns)
    by = load_commits(a.out)
    off, hit = align(T, by, a.first)
    if off is None or hit < 0.8:
        sys.exit('could not line the trace up with gpu.csv (best match %.0f%% of commits)' % (hit * 100))
    frames = sorted(k for k in by if k >= a.first and by[k])
    span = {k: ((min(s for s, _ in by[k]) * NS + off), (max(e for _, e in by[k]) * NS + off)) for k in frames}
    # Contiguous metal_trace bounds: frame k = (start_k, start_k+1]; the last frame ends at its last commit.
    T.bounds = [span[k][0] - 1 for k in frames] + [span[frames[-1]][1]]
    T.div = 1
    S = mt.summarize(T)
    G, small = mt.gaps(T)
    conc, cch = mt.concurrency(T)
    nf = len(frames)
    cls = collections.Counter()
    for g in G:
        k = frames[g['frame'] - 1]
        c = 'between frames (Present wait, replay parsing)' if g['s'] >= span[k][1] - 1e3 else g['cls']
        cls[c] += g['gap'] / NS / nf
    cls['gaps < 5 us'] = sum(small.values()) / NS / nf
    spans = [(span[k][1] - span[k][0]) / NS for k in frames]
    res = collections.OrderedDict()
    res['frames'] = '%d-%d (%d), aligned on %.0f%% of commits' % (frames[0], frames[-1], nf, hit * 100)
    res['GPU perf state'] = mt.perf_states(T)
    m = lambda key: st.median(s[key] for s in S)  # noqa: E731
    busy = [s['busy_ms'] for s in S]
    res['span_ms'] = st.median(spans)
    res['busy_ms'] = st.median(busy)
    res['idle_in_span_ms'] = st.median([sp - b for sp, b in zip(spans, busy)])
    for key in ['V_ms', 'F_ms', 'C_ms', 'channel_sum_ms', 'hidden_ms', 'hidden_pct', 'VF_ms', 'enc2_ms',
                'C_with_VF_ms', 'cmdbufs', 'commits', 'encoders', 'render_enc', 'compute_enc']:
        res[key] = m(key)
    res['C_with_VF_by_cb'] = {k: v for k, v in conc.items()}
    res['idle_classes_ms_per_frame'] = dict(cls.most_common())
    if a.json:
        print(json.dumps(res, indent=1))
        return
    for k, v in res.items():
        if isinstance(v, dict):
            print('%s:' % k)
            for kk, vv in v.items():
                print('  %-46s %8.3f' % (kk, vv))
        elif isinstance(v, float):
            print('%-24s %8.3f' % (k, v))
        else:
            print('%-24s %s' % (k, v))


if __name__ == '__main__':
    main()
