#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""metal_trace.py: per-frame GPU busy/idle, overlap and idle-gap analysis of an Instruments Metal trace.

    metal_trace.py summary <trace> [options]
    metal_trace.py gaps    <trace> [options]
    metal_trace.py compare <traceA> <traceB> [options]
    metal_trace.py passes  <traceA> <traceB> [options]

Works on traces recorded with the 'Metal System Trace' or 'Game Performance' template (see README.md).
Only the tables listed in TABLES are exported (`xcrun xctrace export --xpath ...table[@schema=...]`). The trace's
table of contents carries the recording shell's environment (secrets): it is never written to disk or printed.
recording_info() reads it from a pipe into memory and keeps only the whitelisted fields in RUN_INFO.

Python 3 stdlib only. Times in the output are ms unless marked us. All numbers come from Metal API-level data
that Instruments records (GPU intervals per channel, submissions, presents); nothing inside the driver or the
game is inspected.
"""
import argparse, bisect, hashlib, collections, json, os, shutil, statistics as st, subprocess, sys, tempfile
import xml.etree.ElementTree as ET

TABLES = {
    'gpu': 'metal-gpu-intervals',                           # GPU work per channel (required)
    'sub': 'metal-gpu-submission-to-command-buffer-id',     # submission -> cmdbuffer/encoder/process, CPU submit time
    'present': 'ca-client-present-request',                 # CPU present calls
    'bufwait': 'ca-client-buffer-wait-interval',            # CPU waiting for a drawable (nextDrawable)
    'perf': 'gpu-performance-state-intervals',              # GPU performance state (Minimum/Medium/Maximum)
    'driver': 'metal-driver-intervals',                     # CPU-side driver processing per segment
}
RUN_INFO = ('template-name', 'recording-mode', 'duration', 'time-limit', 'end-reason')   # nothing else
NS = 1e6  # ns per ms


def recording_info(trace, run):
    """Template / recording mode / duration of a run. The TOC is piped into memory, never written, and only the
    RUN_INFO fields of <run><info><summary> are kept (the TOC also holds the recording environment)."""
    try:
        r = subprocess.run(['xcrun', 'xctrace', 'export', '--input', trace, '--toc'], stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL)
        root = ET.fromstring(r.stdout)
    except (OSError, ET.ParseError):
        return {}
    out = {}
    for rn in root.iter('run'):
        if rn.get('number') != str(run):
            continue
        sm = rn.find('info/summary')
        for k in RUN_INFO:
            e = sm.find(k) if sm is not None else None
            if e is not None and e.text:
                out[k] = e.text.strip()[:80]
    del root, r
    return out


# ---------------------------------------------------------------------------------------------------------------
# Export + parse
# ---------------------------------------------------------------------------------------------------------------
class Exporter:
    """Exports single tables of a trace into a private directory (temporary unless --cache is given)."""

    def __init__(self, trace, run, cache):
        self.trace, self.run = trace, run
        if cache:
            ap = os.path.abspath(trace)
            tag = hashlib.sha1(ap.encode()).hexdigest()[:10]
            self.dir = os.path.join(cache, '%s-%s.run%d' % (os.path.basename(os.path.normpath(ap)), tag, run))
            os.makedirs(self.dir, exist_ok=True)
            self.tmp = None
        else:
            self.tmp = tempfile.mkdtemp(prefix='metal_trace.')
            self.dir = self.tmp

    def close(self):
        if self.tmp:
            shutil.rmtree(self.tmp, ignore_errors=True)

    def table(self, schema):
        """Path of the exported XML, or None if the trace has no such table."""
        path = os.path.join(self.dir, schema + '.xml')
        if os.path.exists(path) and os.path.getsize(path) > 0:
            return path
        if os.path.exists(path + '.missing'):
            return None
        xp = '/trace-toc/run[@number="%d"]/data/table[@schema="%s"]' % (self.run, schema)
        with open(path + '.part', 'wb') as fh:
            r = subprocess.run(['xcrun', 'xctrace', 'export', '--input', self.trace, '--xpath', xp],
                               stdout=fh, stderr=subprocess.PIPE)
        if r.returncode != 0:
            os.remove(path + '.part')
            msg = r.stderr.decode(errors='replace')
            if 'did not match anything' in msg:
                open(path + '.missing', 'w').close()
                return None
            sys.exit('xctrace export of %s failed (rc %d): %s' % (schema, r.returncode, msg.strip()[:300]))
        os.replace(path + '.part', path)
        return path


def rows(path, want):
    """Stream rows of an xctrace table export as dicts {mnemonic: (fmt, raw)} for the columns in `want`.
    Instruments de-duplicates repeated values with id=/ref=; refs are resolved (also to nested elements)."""
    if path is None:
        return
    ids = {}
    cols = []

    def reg(e):
        if 'ref' in e.attrib:
            return ids.get(e.attrib['ref'], (None, None))
        if e.tag == 'sentinel':
            v = (None, None)
        else:
            for k in e:
                reg(k)
            v = (e.attrib.get('fmt'), e.text)
        if 'id' in e.attrib:
            ids[e.attrib['id']] = v
        return v

    node = None
    n = 0
    for ev, e in ET.iterparse(path, events=('start', 'end')):
        if ev == 'start':
            if e.tag == 'node':
                node = e
            continue
        if e.tag == 'mnemonic':
            cols.append(e.text)
        elif e.tag == 'row':
            out = {}
            for c, k in zip(cols, e):
                v = reg(k)
                if c in want:
                    out[c] = v
            e.clear()
            n += 1
            if node is not None and n % 20000 == 0:
                node.clear()        # drop finished rows (long deferred-mode traces)
            yield out


def ival(v):
    try:
        return int(v[1])
    except (TypeError, ValueError):
        return None


def fmt(v):
    return v[0] if v else None


# ---------------------------------------------------------------------------------------------------------------
# Model
# ---------------------------------------------------------------------------------------------------------------
class Trace:
    def __init__(self, path, args):
        self.path = path
        self.args = args
        self.info = recording_info(path, args.run)
        ex = Exporter(path, args.run, args.cache)
        try:
            self._load(ex)
        finally:
            ex.close()

    def _load(self, ex):
        a = self.args
        # Submissions: gpu-submission-id -> (CPU submit time, cmdbuffer, encoder, process, segment, commit).
        sub = {}
        for r in rows(ex.table(TABLES['sub']), {'timestamp', 'gpu-submission-id', 'cmdbuffer-id', 'encoder-id',
                                                 'process', 'segment-id', 'commit-id'}):
            k = ival(r.get('gpu-submission-id'))
            if k is not None and k not in sub:
                sub[k] = (ival(r['timestamp']), fmt(r['cmdbuffer-id']), fmt(r['encoder-id']), fmt(r['process']),
                          fmt(r.get('segment-id')), ival(r.get('commit-id')))
        self.has_sub = bool(sub)
        # GPU intervals.
        gp = ex.table(TABLES['gpu'])
        if gp is None:
            sys.exit('%s: no metal-gpu-intervals table; record with the Metal System Trace or Game Performance '
                     'template' % self.path)
        R = []
        self.gpu_name = None
        for r in rows(gp, {'start', 'duration', 'channel-name', 'start-latency', 'event-label', 'process', 'gpu',
                           'cmdbuffer-id', 'encoder-id', 'gpu-submission-id', 'event-depth'}):
            s, d = ival(r['start']), ival(r['duration'])
            if s is None or d is None:
                continue
            proc = fmt(r.get('process'))
            sid = ival(r.get('gpu-submission-id'))
            cb, enc = fmt(r.get('cmdbuffer-id')), fmt(r.get('encoder-id'))
            lat = ival(r.get('start-latency'))
            sm = sub.get(sid)
            na = not proc                       # Instruments shows Metal 4 work as "GPU Execution (n/a)"
            if na and sm:                       # ... but the submission table still knows whose it is
                proc, cb, enc = sm[3], sm[1], sm[2]
            submit = sm[0] if sm and sm[0] is not None else (s - lat if lat is not None else None)
            if cb in (None, '0x0'):
                cb = None
            if enc in (None, '0x0', '0xffffffffffffffff'):
                enc = None
            self.gpu_name = self.gpu_name or fmt(r.get('gpu'))
            R.append(dict(s=s, e=s + d, d=d, ch=(fmt(r['channel-name']) or '?'), proc=proc, na=na,
                          unattr=na and not sm, cb=cb, enc=enc, submit=submit,
                          seg=sm[4] if sm else None, commit=sm[5] if sm else None,
                          lab=(fmt(r.get('event-label')) or '').split('  (')[0].strip(),
                          depth=ival(r.get('event-depth')) or 0))
        R.sort(key=lambda r: (r['s'], r['e']))
        # Target process.
        busy = collections.Counter(r['proc'] for r in R if r['proc'])
        if a.process:
            cand = [p for p in busy if a.process.lower() in p.lower()]
            if not cand:
                sys.exit('%s: no GPU work from a process matching %r; seen: %s' % (
                    self.path, a.process, ', '.join(p for p, _ in busy.most_common(8))))
            self.proc = max(cand, key=lambda p: busy[p])
        else:
            cand = [(n, p) for p, n in busy.items() if 'WindowServer' not in p]
            if not cand:
                sys.exit('%s: no attributed GPU work' % self.path)
            self.proc = max(cand)[1]
        self.pname = self.proc.rsplit(' (', 1)[0]
        n = 0
        for r in R:
            if r['unattr']:
                r['own'] = not a.strict    # unattributed n/a kicks: counted as the target's by default
                n += 1
                r['enc'] = 'u%d' % n       # each is its own encoder
            else:
                r['own'] = r['proc'] == self.proc
        self.R = [r for r in R if r['own']]
        self.other = [r for r in R if not r['own']]
        # Presents and drawable waits of the target.
        self.presents = sorted(ival(r['timestamp']) for r in rows(ex.table(TABLES['present']), {'timestamp', 'process'})
                               if self.pname in (fmt(r.get('process')) or ''))
        self.bufwait = sorted((ival(r['start']), ival(r['start']) + ival(r['duration']))
                              for r in rows(ex.table(TABLES['bufwait']), {'start', 'duration', 'thread'})
                              if self.pname in (fmt(r.get('thread')) or ''))
        self.perf = [(ival(r['start']), ival(r['duration']), fmt(r['gpu-performance-state']), fmt(r.get('is-induced')))
                     for r in rows(ex.table(TABLES['perf']), {'start', 'duration', 'gpu-performance-state', 'is-induced'})]
        # Driver processing of each segment (CPU side), keyed by segment id ("Segment 0x...").
        self.drv = {}
        if a.driver:
            for r in rows(ex.table(TABLES['driver']), {'start', 'duration', 'event-label'}):
                lab = fmt(r.get('event-label')) or ''
                if lab.startswith('Segment '):
                    self.drv[lab.split()[1]] = (ival(r['start']), ival(r['start']) + ival(r['duration']))
        self._frames()

    # -----------------------------------------------------------------------------------------------------------
    def _frames(self):
        a, R = self.args, self.R
        if not R:
            sys.exit('%s: no GPU work for %s' % (self.path, self.proc))
        lo, hi = R[0]['s'], max(r['e'] for r in R)
        if a.window:
            rel = a.window.startswith('+')
            w0, w1 = (float(x) * 1e9 for x in a.window.lstrip('+').split(':'))
            if rel:     # relative to the target's first GPU interval
                w0, w1 = w0 + R[0]['s'], w1 + R[0]['s']
            lo, hi = max(lo, w0), min(hi, w1)
        P = [p for p in self.presents if lo <= p <= hi]
        self.mode = None
        bounds = []
        if a.frames is None and len(P) >= 3:
            rule = a.frame_rule
            if rule != 'submit':
                bounds = self._burst_bounds(P)
                self.mode = 'burst-with-present'
                if len(bounds) < 0.6 * len(P):
                    msg = 'only %d burst frame boundaries for %d presents (GPU never idle >= %.1f ms between ' \
                          'frames?)' % (len(bounds), len(P), a.burst_ms)
                    if rule == 'auto':
                        self.warn(msg + ': using --frame-rule submit')
                        rule = 'submit'
                    else:
                        self.warn(msg + '; try --frame-rule submit')
            if rule == 'submit':
                # boundary k = end of the last GPU work the CPU submitted before present k
                subs = sorted((r['submit'], r['e']) for r in R if r['submit'] is not None)
                pm, j = [], 0
                ends = []
                for p in P:
                    while j < len(subs) and subs[j][0] <= p:
                        pm.append(subs[j][1] if not pm else max(pm[-1], subs[j][1]))
                        j += 1
                    if pm:
                        ends.append(pm[-1])
                bounds = sorted(set(ends))
                self.mode = 'submit-before-present'
        self.div = 1
        if len(bounds) < 2:
            nf = a.frames or 1
            if a.frames is None:
                self.warn('no presents from %s in the window: whole window counted as 1 frame (use --frames N '
                          'and --window A:B for a replay)' % self.pname)
            t0 = min(r['s'] for r in R if r['s'] >= lo) if any(r['s'] >= lo for r in R) else lo
            t1 = max(r['e'] for r in R if r['s'] < hi)
            # one aggregate over the window; per-frame numbers are its totals / N (means, not medians)
            bounds = [t0 - 1, t1]
            self.div = nf
            self.mode = 'window totals / %d' % nf
        self.bounds = bounds
        self.P = P
        self.window = (lo, hi)

    def _burst_bounds(self, P):
        """#195's rule: GPU bursts (idle <= --burst-ms merges them); a frame ends at the end of the burst that
        contains a present (or, if the present falls between bursts, of the burst before it)."""
        thr = self.args.burst_ms * NS
        bursts = []
        for r in self.R:
            if bursts and r['s'] - bursts[-1][1] <= thr:
                bursts[-1][1] = max(bursts[-1][1], r['e'])
            else:
                bursts.append([r['s'], r['e']])
        bs = [b[0] for b in bursts]
        ends = set()
        for p in P:
            i = bisect.bisect_right(bs, p) - 1
            if i >= 0:
                ends.add(bursts[i][1])
        return sorted(ends)

    def warn(self, m):
        print('warning: %s: %s' % (os.path.basename(os.path.normpath(self.path)), m), file=sys.stderr)


# ---------------------------------------------------------------------------------------------------------------
# Metrics
# ---------------------------------------------------------------------------------------------------------------
def union(iv):
    tot = 0
    cs = ce = None
    for s, e in sorted(iv):
        if cs is None or s > ce:
            if cs is not None:
                tot += ce - cs
            cs, ce = s, e
        elif e > ce:
            ce = e
    return tot + (ce - cs if cs is not None else 0)


def chk(ch):
    return 'V' if ch.startswith('Vert') else 'F' if ch.startswith('Frag') else 'C'


def overlap(R):
    """Concurrency metrics over a set of intervals (ns): V&F at once, >=2 encoders at once, compute with V/F."""
    ev = []
    for r in R:
        ev.append((r['s'], 1, r['enc'] or r['cb'] or id(r), chk(r['ch'])))
        ev.append((r['e'], -1, r['enc'] or r['cb'] or id(r), chk(r['ch'])))
    ev.sort(key=lambda x: (x[0], x[1]))
    ae = collections.Counter()
    ac = collections.Counter()
    nact = 0
    last = None
    o2e = oVF = oCR = 0
    for t, dl, enc, c in ev:
        if last is not None and t > last:
            dt = t - last
            if nact >= 2:
                o2e += dt
            if ac['V'] > 0 and ac['F'] > 0:
                oVF += dt
            if ac['C'] > 0 and (ac['V'] > 0 or ac['F'] > 0):
                oCR += dt
        before = ae[enc] > 0
        ae[enc] += dl
        after = ae[enc] > 0
        nact += (after - before)
        ac[c] += dl
        last = t
    return o2e, oVF, oCR


def concurrency(T):
    """Splits 'compute alongside V/F' (per frame, ms) by where the compute work came from: the same command buffer
    as the render work it ran with, a command buffer with no render work (a compute or copy queue, or compute-only
    lists of the direct queue), or another command buffer with render work; and how much of it ran with render
    work submitted before the latest present (the previous frame's)."""
    b0, b1 = T.bounds[0], T.bounds[-1]
    R = [r for r in T.R if b0 < r['s'] <= b1]
    render_cbs = {r['cb'] for r in R if r['cb'] and chk(r['ch']) in 'VF'}
    ev = []
    for i, r in enumerate(R):
        ev.append((r['s'], 1, i))
        ev.append((r['e'], -1, i))
    ev.sort(key=lambda x: (x[0], x[1]))
    act = set()
    out = collections.Counter()
    last = None
    pres = T.presents
    for t, dl, i in ev:
        if last is not None and t > last and act:
            C = [R[j] for j in act if chk(R[j]['ch']) == 'C']
            G = [R[j] for j in act if chk(R[j]['ch']) != 'C']
            if C and G:
                dt = t - last
                gcb = {g['cb'] for g in G}
                if any(c['cb'] and c['cb'] in gcb for c in C):
                    k = 'same command buffer'
                elif all(c['cb'] and c['cb'] not in render_cbs for c in C):
                    k = 'compute-only command buffer'
                else:
                    k = 'other command buffer with render work'
                out[k] += dt
                # Cross-frame: a present between the render work's submit and the compute work's submit.
                cs = max((c['submit'] or 0) for c in C)
                gs = min((g['submit'] or 0) for g in G)
                if pres and gs and cs and bisect.bisect_left(pres, cs) > bisect.bisect_left(pres, gs):
                    out['... with the previous frame\'s render work'] += dt
                out['total'] += dt
        for_ = act.add if dl > 0 else act.discard
        for_(i)
        last = t
    cc = collections.Counter()
    for r in R:
        if chk(r['ch']) == 'C':
            cc['compute-only command buffer' if r['cb'] and r['cb'] not in render_cbs else 'command buffer with render work'] += r['d']
    nf = max(len(T.bounds) - 1, 1) * T.div
    return {k: v / NS / nf for k, v in out.items()}, {k: v / NS / nf for k, v in cc.items()}


def print_concurrency(T, js):
    o, cc = concurrency(T)
    if js:
        print(json.dumps(dict(alongside=o, compute=cc), indent=1))
        return
    print('compute-channel time per frame (ms):')
    for k, v in sorted(cc.items()):
        print('  %-44s %8.3f' % (k, v))
    print('compute alongside V/F per frame (ms), by where the compute work came from:')
    for k in ['total', 'same command buffer', 'compute-only command buffer', 'other command buffer with render work',
              "... with the previous frame's render work"]:
        print('  %-44s %8.3f' % (k, o.get(k, 0.0)))


def frame_rows(T):
    """Assign each target interval to a frame k (bounds[k-1], bounds[k]] by its start time."""
    b = T.bounds
    F = collections.defaultdict(list)
    for r in T.R:
        k = bisect.bisect_left(b, r['s'] + 1)
        if 1 <= k < len(b):
            F[k].append(r)
    return F


def summarize(T):
    F = frame_rows(T)
    out = []
    encfirst = {}
    for r in T.R:
        if r['enc'] and r['enc'] not in encfirst:
            encfirst[r['enc']] = r
    for k in range(1, len(T.bounds)):
        R = F.get(k, [])
        span = T.bounds[k] - T.bounds[k - 1]
        if not R:
            continue
        ch = collections.Counter()
        for r in R:
            ch[chk(r['ch'])] += r['d']
        busy = union([(r['s'], r['e']) for r in R])
        o2e, oVF, oCR = overlap(R)
        encs = {r['enc'] for r in R if r['enc'] and encfirst[r['enc']] is r} | \
            {r['enc'] for r in R if r['enc'] and r['enc'].startswith('u')}
        kinds = collections.Counter()
        ekind = collections.defaultdict(set)
        for r in R:
            if r['enc']:
                ekind[r['enc']].add(chk(r['ch']))
        for e in encs:
            kinds['render' if ekind[e] & {'V', 'F'} else 'compute'] += 1
        csum = sum(ch.values())
        out.append(dict(
            frame=k, frame_ms=span / NS, busy_ms=busy / NS, idle_ms=(span - busy) / NS,
            V_ms=ch['V'] / NS, F_ms=ch['F'] / NS, C_ms=ch['C'] / NS, channel_sum_ms=csum / NS,
            hidden_ms=(csum - busy) / NS, hidden_pct=(csum - busy) / csum * 100 if csum else 0,
            VF_ms=oVF / NS, enc2_ms=o2e / NS, C_with_VF_ms=oCR / NS,
            cmdbufs=len({r['cb'] for r in R if r['cb']}), commits=len({r['commit'] or r['cb'] for r in R if r['commit'] or r['cb']}),
            encoders=len(encs), render_enc=kinds['render'], compute_enc=kinds['compute'],
            na_ms=sum(r['d'] for r in R if r['na']) / NS,
            unattr_ms=sum(r['d'] for r in R if r['unattr']) / NS, unattr_n=sum(1 for r in R if r['unattr'])))
    if T.div > 1:
        for o in out:
            for k in o:
                if k not in ('frame', 'hidden_pct'):
                    o[k] /= T.div
    return out


GAP_CLASSES = [
    'cpu-late: present/drawable wait in gap',
    'cpu-late: frame boundary',
    'cpu-late: mid-frame',
    'cpu-late: in driver',
    'queued: submitted just before idle',
    'queued: other process on GPU',
    'queued: unattributed kick (event/commit?)',
    'queued: command-buffer boundary',
    'queued: encoder boundary',
    'queued: same encoder',
    'unknown: no submit time',
]


def gaps(T, F=None):
    """Every idle interval of the target's GPU work inside frames, with its class and context."""
    a = T.args
    eps = a.eps_us * 1e3
    mn = a.min_gap_us * 1e3
    b = T.bounds
    R = T.R
    oth = sorted((r['s'], r['e']) for r in T.other)
    os_ = [o[0] for o in oth]
    # running max of other-process ends, to bound the scan
    G = []
    small = collections.Counter()
    cur_e = None
    last = None
    i = 0
    n = len(R)
    while i < n:
        r = R[i]
        if cur_e is not None and r['s'] > cur_e:
            gs, ge = cur_e, r['s']
            k = bisect.bisect_left(b, gs + 1)
            if 1 <= k < len(b) and ge <= b[-1]:
                if ge - gs < mn:
                    small[k] += ge - gs
                else:
                    # all intervals starting at ge are "next"; take the one submitted last (it was the blocker)
                    nxt = [x for x in R[i:i + 64] if x['s'] == ge]
                    # next is only an unattributed kick: judge by the attributed work right behind it
                    ahead = None
                    if all(x['unattr'] for x in nxt):
                        ahead = next((x for x in R[i:i + 64] if not x['unattr'] and x['submit'] is not None
                                      and x['s'] <= max(y['e'] for y in nxt) + 20e3), None)
                    G.append(classify(T, gs, ge, k, last, nxt, ahead, oth, os_, eps))
        if cur_e is None or r['e'] >= cur_e:
            cur_e, last = r['e'], r
        i += 1
    return G, small


def classify(T, gs, ge, k, prev, nxt, ahead, oth, os_, eps):
    gap = ge - gs
    subm = [x['submit'] for x in nxt if x['submit'] is not None]
    if not subm and ahead is not None:
        subm = [ahead['submit']]
    nx = max(nxt, key=lambda x: x['submit'] if x['submit'] is not None else -1)
    nsub = max(subm) if subm else None
    # other processes' GPU work inside the gap
    j = bisect.bisect_left(os_, gs - 50 * NS)
    ocov = 0
    while j < len(oth) and oth[j][0] < ge:
        s, e = oth[j]
        if e > gs:
            ocov += min(e, ge) - max(s, gs)
        j += 1
    pres = [p for p in T.P if gs <= p <= max(nsub or ge, gs)]
    bw = [w for w in T.bufwait if w[0] < max(nsub or ge, gs) and w[1] > gs]
    drv = T.drv.get(nx['seg']) if nx.get('seg') else None
    if nsub is not None and nsub >= gs - eps:
        if pres or bw:
            c = 'cpu-late: present/drawable wait in gap'
        elif drv and drv[0] < gs:
            c = 'cpu-late: in driver'
        elif gs == T.bounds[k - 1]:
            c = 'cpu-late: frame boundary'
        else:
            c = 'cpu-late: mid-frame'
    elif nsub is not None and nsub >= gs - T.args.submit_lat_us * 1e3:
        c = 'queued: submitted just before idle'
    elif ocov >= 0.5 * gap:
        c = 'queued: other process on GPU'
    elif nsub is None and not all(x['unattr'] for x in nxt):
        c = 'unknown: no submit time'
    elif prev['unattr'] or any(x['unattr'] for x in nxt):
        # Metal 4 work with no submission record: on M4DX one ~2.5 us compute kick per commit, most likely the
        # queue's MTLEvent signal/wait (not confirmed; Instruments exposes no event table)
        c = 'queued: unattributed kick (event/commit?)'
    elif prev['cb'] != nx['cb']:
        c = 'queued: command-buffer boundary'
    elif prev['enc'] != nx['enc']:
        c = 'queued: encoder boundary'
    else:
        c = 'queued: same encoder'
    return dict(s=gs, e=ge, gap=gap, frame=k, off=gs - T.bounds[k - 1], cls=c, prev=prev, next=nx, ahead=ahead,
                late=(nsub - gs) if nsub is not None else None,
                lat=(ge - nsub) if nsub is not None else None, presents=len(pres), bufwait=len(bw),
                other_us=ocov / 1e3)


# ---------------------------------------------------------------------------------------------------------------
# Output
# ---------------------------------------------------------------------------------------------------------------
SUMMARY_KEYS = [
    ('frame_ms', 'frame (GPU window)'), ('busy_ms', 'GPU busy (union)'), ('idle_ms', 'GPU idle'),
    ('V_ms', 'Vertex channel'), ('F_ms', 'Fragment channel'), ('C_ms', 'Compute channel'),
    ('channel_sum_ms', 'channel-time sum'), ('hidden_ms', 'hidden by overlap (sum - busy)'),
    ('hidden_pct', '  ... as % of channel sum'), ('VF_ms', 'Vertex & Fragment at once'),
    ('enc2_ms', '>= 2 encoders at once'), ('C_with_VF_ms', 'compute alongside V/F'),
    ('cmdbufs', 'command buffers with GPU work'), ('commits', 'commits (Metal 3: = cmdbufs)'),
    ('encoders', 'encoders'), ('render_enc', '  render (V/F channels)'), ('compute_enc', '  compute-channel only'),
    ('na_ms', 'Metal 4 "n/a" work (ms)'), ('unattr_ms', 'unattributed n/a (ms)'), ('unattr_n', 'unattributed n/a (count)'),
]


def med(v):
    return st.median(v) if v else float('nan')


def perf_states(T):
    lo, hi = T.bounds[0], T.bounds[-1]
    c = collections.Counter()
    ind = set()
    for s, d, state, induced in T.perf:
        if s is None or d is None:
            continue
        ov = min(s + d, hi) - max(s, lo)
        if ov > 0:
            c[state] += ov
            if induced == 'Yes':
                ind.add(state)
    tot = sum(c.values())
    if not tot:
        return 'n/a (no gpu-performance-state-intervals)'
    return ', '.join('%s %.0f%%%s' % (k, v / tot * 100, ' (induced)' if k in ind else '') for k, v in c.most_common())


def header(T, S):
    lo, hi = T.bounds[0], T.bounds[-1]
    pi = [(T.P[i + 1] - T.P[i]) / NS for i in range(len(T.P) - 1)]
    h = collections.OrderedDict()
    h['trace'] = T.path
    h['gpu'] = T.gpu_name
    h['process'] = T.proc
    h['frames'] = '%d (%s), %.3f-%.3f s' % (len(S) * T.div, T.mode, lo / 1e9, hi / 1e9)
    if pi:
        h['present interval'] = 'mean %.2f ms (%.1f fps), median %.2f, min %.2f, max %.2f (%d presents)' % (
            st.mean(pi), 1e3 / st.mean(pi), med(pi), min(pi), max(pi), len(T.P))
    elif S:
        h['frame rate'] = '%.1f fps (window / frames; no presents)' % (1e3 / st.mean([s['frame_ms'] for s in S]))
    i = T.info
    if i:
        h['recording'] = '%s, %s, %s s (limit %s, %s)' % (i.get('template-name'), i.get('recording-mode'),
                                                         i.get('duration'), i.get('time-limit'), i.get('end-reason'))
        if 'Windowed' in i.get('recording-mode', ''):
            T.warn('windowed recording: Instruments keeps only the last part of the Metal data (~0.25 s for a '
                   'Game Performance 5 s window on HZD). Record in deferred mode (see README.md)')
    m4 = [r['s'] for r in T.R]
    if m4:
        h['Metal data'] = '%.3f-%.3f s of the trace' % (min(m4) / 1e9, max(r['e'] for r in T.R) / 1e9)
    h['GPU perf state'] = perf_states(T)
    if not T.has_sub:
        h['note'] = 'no submission table: Metal 4 "n/a" work cannot be attributed and submit times are missing'
    return h


def print_summary(T, S, js):
    h = header(T, S)
    if js:
        json.dump(dict(header=h, frames=S), sys.stdout, indent=1)
        print()
        return
    for k, v in h.items():
        print('%-17s %s' % (k + ':', v))
    print('\nper frame                          %s' % ('median        min        max' if T.div == 1 else
                                                      'mean over the window'))
    for k, name in SUMMARY_KEYS:
        v = [s[k] for s in S]
        if not v:
            continue
        print('  %-30s %10.3f %10.3f %10.3f' % (name, med(v), min(v), max(v)))


def desc(r):
    if r is None:
        return '-'
    who = 'unattributed n/a' if r['unattr'] else ('cb %s enc %s' % ((r['cb'] or '?')[-5:], (r['enc'] or '?')[-5:]))
    lab = r['lab'] if r['lab'] and not r['lab'].startswith('GPU Execution') else ''
    return '%s %6.1fus %s%s%s' % (r['ch'][:4], r['d'] / 1e3, who, ' n/a' if r['na'] and not r['unattr'] else '',
                                   (' "%s"' % lab[:40]) if lab else '')


def print_gaps(T, top, js, csv_path):
    S = summarize(T)
    G, small = gaps(T)
    nf = (len(S) * T.div) or 1
    fset = {s['frame'] for s in S}
    G = [g for g in G if g['frame'] in fset]
    idle_pf = st.mean(s['idle_ms'] for s in S) if S else 0.0    # S is already per frame
    cls = collections.OrderedDict((c, [0, 0.0, collections.Counter(), 0.0]) for c in GAP_CLASSES)
    buckets = [(10, '<10us'), (50, '10-50us'), (200, '50-200us'), (1000, '0.2-1ms'), (5000, '1-5ms'), (1e18, '>5ms')]
    for g in G:
        c = cls[g['cls']]
        c[0] += 1
        c[1] += g['gap'] / NS
        us = g['gap'] / 1e3
        c[2][next(n for lim, n in buckets if us < lim)] += 1
        if g['cls'].startswith('cpu-late'):
            c[3] += max(0, min(g['late'], g['gap'])) / NS    # the CPU part; the rest is submit -> start
    sm = sum(v for k, v in small.items() if k in fset) / NS
    if csv_path:
        import csv
        with open(csv_path, 'w', newline='') as fh:
            w = csv.writer(fh)
            w.writerow(['frame', 'start_s', 'offset_ms', 'gap_us', 'class', 'next_submit_after_idle_us',
                        'submit_to_start_us', 'presents', 'other_proc_us', 'prev', 'next'])
            for g in G:
                w.writerow([g['frame'], '%.6f' % (g['s'] / 1e9), '%.3f' % (g['off'] / NS), '%.1f' % (g['gap'] / 1e3),
                            g['cls'], '' if g['late'] is None else '%.1f' % (g['late'] / 1e3),
                            '' if g['lat'] is None else '%.1f' % (g['lat'] / 1e3), g['presents'],
                            '%.1f' % g['other_us'], desc(g['prev']), desc(g['next'])])
    if js:
        json.dump(dict(header=header(T, S), idle_ms_per_frame=idle_pf, below_min_ms_per_frame=sm / nf,
                       classes={k: dict(count=v[0], ms_per_frame=v[1] / nf, sizes=dict(v[2]),
                                        cpu_part_ms_per_frame=v[3] / nf) for k, v in cls.items()},
                       top=[dict(frame=g['frame'], start_s=g['s'] / 1e9, gap_us=g['gap'] / 1e3, cls=g['cls'],
                                 prev=desc(g['prev']), next=desc(g['next']),
                                 next_submit_after_idle_us=None if g['late'] is None else g['late'] / 1e3)
                            for g in sorted(G, key=lambda g: -g['gap'])[:top]]), sys.stdout, indent=1)
        print()
        return
    for k, v in header(T, S).items():
        print('%-17s %s' % (k + ':', v))
    print('min gap %.1f us; GPU idle per frame (mean) %.3f ms over %d frames; gaps below min: %.3f ms/frame' % (
        T.args.min_gap_us, idle_pf, nf, sm / nf))
    print('\nclass                                       count/frame  ms/frame  share   sizes (count over all frames)')
    late = 0.0
    for k, (cnt, ms, hb, lt) in cls.items():
        late += lt
        if not cnt:
            continue
        print('  %-42s %9.1f %9.3f %5.1f%%   %s' % (k, cnt / nf, ms / nf, ms / nf / idle_pf * 100 if idle_pf else 0,
                                                ' '.join('%s:%d' % (n, hb[n]) for _, n in buckets if hb[n])))
    cl = sum(v[1] for k, v in cls.items() if k.startswith('cpu-late'))
    if cl:
        print('  cpu-late split: CPU submitted late %.3f ms/frame, then submit -> GPU start %.3f ms/frame' % (
            late / nf, (cl - late) / nf))
    print('\n"cpu-late": the next work reached the driver (submit time) after the GPU had gone idle, so the CPU side')
    print('was late. "queued": the next work was already submitted, so the GPU waited on something else (dependency,')
    print('event wait, barrier, scheduling). late = next submit - idle start; lat = submit -> GPU start.')
    print('\ntop %d gaps' % top)
    for g in sorted(G, key=lambda g: -g['gap'])[:top]:
        print('  %8.1fus  frame %d +%6.3fms  t=%.6fs  %s' % (g['gap'] / 1e3, g['frame'], g['off'] / NS, g['s'] / 1e9,
                                                          g['cls']))
        extra = []
        if g['late'] is not None:
            extra.append('late %+.1fus lat %.1fus' % (g['late'] / 1e3, g['lat'] / 1e3))
        if g['presents']:
            extra.append('%d present(s) in gap' % g['presents'])
        if g['bufwait']:
            extra.append('drawable wait')
        if g['other_us']:
            extra.append('other procs on GPU %.1fus' % g['other_us'])
        print('      prev: %s' % desc(g['prev']))
        print('      next: %s%s' % (desc(g['next']), ('  [' + ', '.join(extra) + ']') if extra else ''))
        if g['ahead'] is not None:
            print('      then: %s' % desc(g['ahead']))


def print_compare(TA, TB, js):
    SA, SB = summarize(TA), summarize(TB)
    if js:
        json.dump(dict(A=dict(header=header(TA, SA), frames=SA), B=dict(header=header(TB, SB), frames=SB)),
                  sys.stdout, indent=1)
        print()
        return
    for tag, T, S in (('A', TA, SA), ('B', TB, SB)):
        for k, v in header(T, S).items():
            print('%s %-17s %s' % (tag, k + ':', v))
        print()
    GA, _ = gaps(TA)
    GB, _ = gaps(TB)
    print('per frame (median)                         A          B      B/A')
    for k, name in SUMMARY_KEYS:
        a, b = med([s[k] for s in SA]), med([s[k] for s in SB])
        print('  %-34s %10.3f %10.3f %8s' % (name, a, b, ('%.3f' % (b / a)) if a else '-'))
    print('\nidle by gap class (ms/frame, mean)')
    for c in GAP_CLASSES:
        fa = {s['frame'] for s in SA}
        fb = {s['frame'] for s in SB}
        a = sum(g['gap'] for g in GA if g['cls'] == c and g['frame'] in fa) / NS / max(len(SA) * TA.div, 1)
        b = sum(g['gap'] for g in GB if g['cls'] == c and g['frame'] in fb) / NS / max(len(SB) * TB.div, 1)
        if a or b:
            print('  %-42s %8.3f %10.3f' % (c, a, b))


def encoders(T):
    """The target's encoders in GPU order: dict(s, V, F, C) with channel time in ns."""
    E = collections.OrderedDict()
    for r in T.R:
        key = r['enc'] or ('i%d' % id(r))
        e = E.get(key)
        if e is None:
            e = E[key] = dict(s=r['s'], V=0, F=0, C=0)
        c = r['ch'][:1]
        e[c if c in 'VF' else 'C'] += r['d']
    return list(E.values())


def pass_frames(T, anchor):
    """Render passes per frame: lists of (V, F) ns. With anchor (lo, hi) in ns, a frame starts at each render
    pass whose fragment time is in [lo, hi]; otherwise frames are the usual frame rule's."""
    R = [e for e in encoders(T) if e['V'] or e['F']]
    if anchor:
        cut = [i for i, e in enumerate(R) if anchor[0] <= e['F'] <= anchor[1]]
        segs = [R[a:b] for a, b in zip(cut, cut[1:])]
    else:
        b = T.bounds
        F = collections.defaultdict(list)
        for e in R:
            k = bisect.bisect_left(b, e['s'] + 1)
            if 1 <= k < len(b):
                F[k].append(e)
        segs = [F[k] for k in sorted(F)]
    return [[(e['V'], e['F']) for e in s] for s in segs if s]


def auto_anchor(FA, FB):
    """A fragment-time range that marks exactly one render pass in >= 80 % of both traces' frames. Candidates are
    trace A's passes, longest fragment time first. None if no candidate works."""
    if not FA or not FB:
        return None
    A, _, _ = typical(FA)
    for _, f in sorted(A, key=lambda p: -p[1])[:20]:
        lo, hi = 0.85 * f, 1.15 * f
        if all(sum(1 for s in S if sum(1 for _, x in s if lo <= x <= hi) == 1) >= 0.8 * len(S) for S in (FA, FB)):
            return lo, hi
    return None


def typical(S):
    """The most common render-pass count among the frames, and the pass-wise median (V, F) over those frames."""
    n, k = collections.Counter(len(s) for s in S).most_common(1)[0]
    use = [s for s in S if len(s) == n]
    return [(st.median(s[i][0] for s in use), st.median(s[i][1] for s in use)) for i in range(n)], k, len(S)


def align(A, B, gap):
    """Needleman-Wunsch over two pass sequences; the cost compares log fragment and vertex time."""
    import math
    lg = lambda x: math.log(x / 1e3 + 3)
    cost = lambda a, b: abs(lg(a[1]) - lg(b[1])) + 0.5 * abs(lg(a[0]) - lg(b[0]))
    n, m = len(A), len(B)
    D = [[0.0] * (m + 1) for _ in range(n + 1)]
    P = [[''] * (m + 1) for _ in range(n + 1)]
    for i in range(1, n + 1):
        D[i][0], P[i][0] = i * gap, 'a'
    for j in range(1, m + 1):
        D[0][j], P[0][j] = j * gap, 'b'
    for i in range(1, n + 1):
        for j in range(1, m + 1):
            D[i][j], P[i][j] = min((D[i - 1][j - 1] + cost(A[i - 1], B[j - 1]), 'm'), (D[i - 1][j] + gap, 'a'),
                                   (D[i][j - 1] + gap, 'b'))
    i, j, path = n, m, []
    while i or j:
        p = P[i][j]
        path.append((i - 1 if p in 'ma' else None, j - 1 if p in 'mb' else None))
        i, j = (i - 1 if p in 'ma' else i), (j - 1 if p in 'mb' else j)
    return path[::-1]


def print_passes(TA, TB, a):
    anchor = tuple(float(x) * 1e3 for x in a.anchor_us.split(':')) if a.anchor_us else None
    FA, FB = pass_frames(TA, anchor), pass_frames(TB, anchor)
    how = 'anchor %.0f-%.0f us (--anchor-us)' % (anchor[0] / 1e3, anchor[1] / 1e3) if anchor else None
    if not anchor:
        anchor = auto_anchor(FA, FB)
        if anchor:
            FA, FB = pass_frames(TA, anchor), pass_frames(TB, anchor)
            how = 'anchor %.0f-%.0f us (auto)' % (anchor[0] / 1e3, anchor[1] / 1e3)
        else:
            how = 'frame rule (no auto anchor found; pass --anchor-us if the alignment looks rotated)'
    if not FA or not FB:
        sys.exit('passes: no render passes in one of the traces')
    A, ka, na = typical(FA)
    B, kb, nb = typical(FB)
    path = align(A, B, a.gap)
    print('frames:  %s' % how)
    for tag, T, X, k, n in (('A', TA, A, ka, na), ('B', TB, B, kb, nb)):
        print('%s %s: %d render passes (median of %d/%d frames with that count)  V %.3f  F %.3f ms' % (
            tag, T.path, len(X), k, n, sum(v for v, _ in X) / NS, sum(f for _, f in X) / NS))
    rows = []
    for i, j in path:
        va, fa = A[i] if i is not None else (0, 0)
        vb, fb = B[j] if j is not None else (0, 0)
        rows.append((i, j, va, fa, vb, fb))
    thr = a.thr_us * 1e3
    bad = [k for k, r in enumerate(rows) if r[0] is None or r[1] is None or
           abs(r[3] - r[5]) > thr or abs(r[2] - r[4]) > thr]
    regions = []
    for k in bad:
        if regions and k - regions[-1][1] <= 3:
            regions[-1][1] = k
        else:
            regions.append([k, k])
    print('\nregions that differ (|dV| or |dF| > %.0f us, or a pass on one side only), largest |dF| first' % a.thr_us)
    print('  %-11s %-11s %5s %5s %9s %9s %9s %9s %9s %9s' % ('A passes', 'B passes', 'nA', 'nB', 'V A', 'V B',
                                                           'F A', 'F B', 'dV', 'dF'))
    out = []
    for lo, hi in regions:
        rr = rows[lo:hi + 1]
        ia = [r[0] for r in rr if r[0] is not None]
        ib = [r[1] for r in rr if r[1] is not None]
        t = [sum(r[c] for r in rr) / NS for c in (2, 4, 3, 5)]
        out.append((ia, ib, t))
    for ia, ib, t in sorted(out, key=lambda o: -abs(o[2][3] - o[2][2]))[:a.top]:
        rng = lambda v: ('%d-%d' % (v[0], v[-1])) if v else '-'
        print('  %-11s %-11s %5d %5d %9.3f %9.3f %9.3f %9.3f %+9.3f %+9.3f' % (
            rng(ia), rng(ib), len(ia), len(ib), t[0], t[1], t[2], t[3], t[1] - t[0], t[3] - t[2]))
    inside = sum(o[2][3] - o[2][2] for o in out)
    tot = (sum(f for _, f in B) - sum(f for _, f in A)) / NS
    print('  dF in these regions %+.3f ms of %+.3f ms in all (B - A)' % (inside, tot))
    if a.all:
        print('\n  %4s %4s  %8s %8s  %8s %8s  %8s %9s' % ('A', 'B', 'V A us', 'F A us', 'V B us', 'F B us', 'dF us',
                                                        'cum dF us'))
        cum = 0
        for i, j, va, fa, vb, fb in rows:
            cum += fb - fa
            print('  %4s %4s  %8.0f %8.0f  %8.0f %8.0f  %+8.0f %+9.0f' % (
                '-' if i is None else i, '-' if j is None else j, va / 1e3, fa / 1e3, vb / 1e3, fb / 1e3,
                (fb - fa) / 1e3, cum / 1e3))


def print_timeline(T, bucket_ms):
    """Target GPU busy and presents per time bucket over the whole trace, to choose a --window."""
    bk = bucket_ms * NS
    busy = collections.Counter()
    for r in T.R:
        s = r['s']
        while s < r['e']:
            b = int(s // bk)
            e = min(r['e'], (b + 1) * bk)
            busy[b] += e - s
            s = e
    pres = collections.Counter(int(p // bk) for p in T.presents)
    print('process: %s (busy = sum of channel time, may exceed the bucket when channels overlap)' % T.proc)
    for b in range(min(busy), max(busy) + 1):
        print('  %8.3f s  busy %8.2f ms  presents %d' % (b * bk / 1e9, busy[b] / NS, pres[b]))


def merged(iv):
    """Union of (s, e) intervals as a sorted list of disjoint intervals."""
    out = []
    for s, e in sorted(iv):
        if out and s <= out[-1][1]:
            if e > out[-1][1]:
                out[-1][1] = e
        else:
            out.append([s, e])
    return out


def print_perfstate(T, bucket_ms, min_gap_us, js, window, min_seg_ms=5.0):
    """GPU performance state over time next to the target's GPU busy fraction and idle-gap pattern
    (research/gpu_perfstate.md). Covers the target's first to last GPU work, or the --window frames."""
    B = merged((r['s'], r['e']) for r in T.R)
    lo, hi = B[0][0], B[-1][1]
    if window:
        lo, hi = T.bounds[0], T.bounds[-1]
        B = [[max(s, lo), min(e, hi)] for s, e in B if e > lo and s < hi]
    G = [(B[i][1], B[i + 1][0]) for i in range(len(B) - 1) if B[i + 1][0] - B[i][1] >= min_gap_us * 1e3]
    P = sorted((s, s + d, st_, ind) for s, d, st_, ind in T.perf if s is not None and d)
    order = {'Minimum': 0, 'Medium': 1, 'Maximum': 2}

    def state_at(t0, t1):
        c = collections.Counter()
        for s, e, name, _ in P:
            ov = min(e, t1) - max(s, t0)
            if ov > 0:
                c[name] += ov
        return c

    def stats(t0, t1):
        span = t1 - t0
        busy = sum(max(0, min(e, t1) - max(s, t0)) for s, e in B)
        g = [min(e, t1) - max(s, t0) for s, e in G if e > t0 and s < t1]
        g = [x for x in g if x > 0]
        return dict(ms=span / NS, busy_pct=busy / span * 100 if span else 0, gaps=len(g),
                    gaps_per_ms=len(g) / (span / NS) if span else 0, gap_med_us=med(g) / 1e3 if g else 0,
                    gap_max_us=max(g) / 1e3 if g else 0, idle_in_short_pct=(sum(x for x in g if x < 1e6) /
                                                                           max(1, span - busy) * 100))

    segs = []
    for s, e, name, ind in P:
        s, e = max(s, lo), min(e, hi)
        if e <= s:
            continue
        d = stats(s, e)
        d.update(start_s=s / 1e9, state=name, induced=ind == 'Yes')
        segs.append(d)
    per_state = collections.OrderedDict()
    for name in sorted({x['state'] for x in segs}, key=lambda n: order.get(n, -1)):
        ss = [x for x in segs if x['state'] == name]
        tot = sum(x['ms'] for x in ss)
        per_state[name] = dict(ms=tot, pct=tot / ((hi - lo) / NS) * 100, segments=len(ss),
                               busy_pct=sum(x['busy_pct'] * x['ms'] for x in ss) / tot,
                               gaps_per_ms=sum(x['gaps'] for x in ss) / tot)
    bk = bucket_ms * NS
    buckets = []
    t = lo
    while t < hi:
        c = state_at(t, t + bk)
        d = stats(t, min(hi, t + bk))
        d.update(t_s=t / 1e9, state=c.most_common(1)[0][0] if c else '-')
        buckets.append(d)
        t += bk
    if js:
        json.dump(dict(process=T.proc, segments=segs, per_state=per_state, buckets=buckets), sys.stdout, indent=1)
        print()
        return
    print('process: %s, target GPU work %.3f-%.3f s; idle gaps >= %.0f us' % (T.proc, lo / 1e9, hi / 1e9, min_gap_us))
    if not P:
        print('no gpu-performance-state-intervals in this trace')
        return
    print('\nper state                 ms   %% of run  segments  busy %%  gaps/ms')
    for name, d in per_state.items():
        print('  %-12s %12.1f %9.1f %9d %8.1f %8.2f' % (name, d['ms'], d['pct'], d['segments'], d['busy_pct'],
                                                      d['gaps_per_ms']))
    print('\nstate segments (in order)\n    start s     ms  state         busy %%  gaps/ms  med gap us  max gap us  idle in <1ms gaps %%')
    for x in segs:
        print('  %9.3f %7.1f  %-12s %7.1f %8.2f %11.1f %11.1f %10.1f%s' % (
            x['start_s'], x['ms'], x['state'], x['busy_pct'], x['gaps_per_ms'], x['gap_med_us'], x['gap_max_us'],
            x['idle_in_short_pct'], ' (induced)' if x['induced'] else ''))
    print('\ntimeline (%g ms buckets)\n    t s      state         busy %%  gaps  med gap us  max gap us' % bucket_ms)
    for x in buckets:
        print('  %8.3f  %-12s %7.1f %5d %11.1f %11.1f' % (x['t_s'], x['state'], x['busy_pct'], x['gaps'],
                                                         x['gap_med_us'], x['gap_max_us']))
    # Before each drop to a lower state: what the preceding bucket looked like.
    # Segments shorter than min_seg_ms are ignored (Instruments reports a state only while the GPU is active,
    # so short idle-time segments come and go between frames).
    long_ = [x for x in segs if x['ms'] >= min_seg_ms]
    drops = [(i, long_[i], long_[i - 1]) for i in range(1, len(long_))
             if order.get(long_[i]['state'], 9) < order.get(long_[i - 1]['state'], 9)]
    if drops:
        print('\ndrops to a lower state (segments >= %g ms; previous -> new):' % min_seg_ms)
        for i, x, p in drops:
            pre = stats(max(lo, x['start_s'] * 1e9 - bk), x['start_s'] * 1e9)
            print('  %.3f s %s -> %s; the %g ms before: busy %.1f %%, %d gaps (med %.0f us, max %.0f us)' % (
                x['start_s'], p['state'], x['state'], bucket_ms, pre['busy_pct'], pre['gaps'], pre['gap_med_us'],
                pre['gap_max_us']))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('cmd', choices=['summary', 'gaps', 'compare', 'passes', 'timeline', 'concurrency', 'perfstate'])
    ap.add_argument('traces', nargs='+')
    ap.add_argument('--process', help='target process (substring); default: the non-WindowServer process with '
                    'the most GPU time')
    ap.add_argument('--run', type=int, default=1, help='trace run number (default 1)')
    ap.add_argument('--window', help='only frames inside START:END, trace seconds (as Instruments shows them); '
                    '+START:END is relative to the target\'s first GPU interval')
    ap.add_argument('--frames', type=int, help='no presents (e.g. m4dx-replay): split the window into N equal '
                    'frames; per-frame numbers are then window totals / N')
    ap.add_argument('--frame-rule', choices=['auto', 'burst', 'submit'], default='auto',
                    help='burst (as #195): a frame ends at the end of the GPU burst containing a present; submit: '
                    'at the end of the last GPU work submitted before the present (for a GPU that never idles '
                    '>= --burst-ms between frames); auto (default): burst, or submit if burst finds too few frames')
    ap.add_argument('--burst-ms', type=float, default=1.0, help='idle that splits GPU bursts (default 1 ms)')
    ap.add_argument('--strict', action='store_true', help='do not count unattributed n/a work as the target\'s')
    ap.add_argument('--min-gap-us', type=float, default=5.0, help='smaller idle intervals are summed, not listed')
    ap.add_argument('--eps-us', type=float, default=1.0, help='tolerance for "submitted after the GPU went idle"')
    ap.add_argument('--submit-lat-us', type=float, default=100.0,
                    help='work submitted less than this before the GPU went idle is "submitted just before idle" '
                    '(a new commit takes ~100 us from submit to GPU start on an idle M5 Max)')
    ap.add_argument('--bucket-ms', type=float, default=100.0, help='timeline, perfstate: bucket size')
    ap.add_argument('--top', type=int, default=20)
    ap.add_argument('--csv', help='gaps: write every gap to this CSV')
    ap.add_argument('--json', action='store_true')
    ap.add_argument('--anchor-us', help='passes: LO:HI, a frame starts at a render pass whose fragment time is in '
                    'this range (default: found automatically, else the frame rule)')
    ap.add_argument('--gap', type=float, default=0.9, help='passes: alignment cost of a pass on one side only')
    ap.add_argument('--thr-us', type=float, default=60.0, help='passes: smallest per-pass difference reported')
    ap.add_argument('--all', action='store_true', help='passes: also print the whole aligned table')
    ap.add_argument('--no-driver', dest='driver', action='store_false',
                    help='skip metal-driver-intervals (faster; loses the "cpu-late: in driver" class)')
    ap.add_argument('--cache', help='keep exported tables in this directory (only the tables listed in TABLES)')
    a = ap.parse_args(argv)
    if a.cmd in ('compare', 'passes'):
        if len(a.traces) != 2:
            ap.error('%s needs two traces' % a.cmd)
        TA, TB = Trace(a.traces[0], a), Trace(a.traces[1], a)
        print_compare(TA, TB, a.json) if a.cmd == 'compare' else print_passes(TA, TB, a)
        return
    if len(a.traces) != 1:
        ap.error('%s takes one trace' % a.cmd)
    T = Trace(a.traces[0], a)
    if a.cmd == 'summary':
        print_summary(T, summarize(T), a.json)
    elif a.cmd == 'timeline':
        print_timeline(T, a.bucket_ms)
    elif a.cmd == 'concurrency':
        print_concurrency(T, a.json)
    elif a.cmd == 'perfstate':
        print_perfstate(T, a.bucket_ms, a.min_gap_us, a.json, a.window)
    else:
        print_gaps(T, a.top, a.json, a.csv)


if __name__ == '__main__':
    main()
