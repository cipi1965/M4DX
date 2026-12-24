#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""What the GPU was working on when it hung or failed, from a memory history (src/unix/src/faultlog.rs, v2).

  tools/faultlog.py <history.txt>[.stall] [-n COMMITS] [--commit QUEUE:VALUE]

Per queue, the first COMMITS (default 3) commits that didn't complete: from a `!H` line's reached value for the
stalled queue, else from the first `!E` value (the others of a stall file: no completion is recorded, so their last
commits). Each with its command buffers' passes, pipelines and dispatches. --commit: only that one.

A first `!E` can be a commit that had finished: Metal holds back completion reports behind a queue wait and turns them
into errors at a GPU reset. Trust a `.stall` file's `!H` more, and check whether the frame's present was committed.
"""
import argparse
import collections


def load(path):
    rows = []
    with open(path) as f:
        for line in f:
            if not line.startswith("#"):
                p = line.split()
                if len(p) >= 3:
                    rows.append((float(p[0]), p[1], p[2:]))
    return rows


def commits(rows):
    """(queue, value) -> [time, [per command buffer: its lines, or None when they are older than the history]]"""
    open_cb, out = {}, collections.OrderedDict()
    for t, tag, a in rows:
        if tag == "Pb":
            open_cb[a[0]] = []
        elif tag in ("Pr", "Pg", "Pd"):
            open_cb.setdefault(a[0], []).append((tag, a[1:]))
        elif tag == "Cb":
            out.setdefault((a[1], int(a[2])), [t, []])[1].append(open_cb.pop(a[0], None))
    return out


def show(key, commit, note=""):
    t, cbs = commit
    print(f"queue {key[0]} value {key[1]}, committed at {t:.6f} s{note}")
    for i, lines in enumerate(cbs):
        if len(cbs) > 1:
            print(f"  command buffer {i}")
        if lines is None:
            print("    (older than the history)")
        elif not lines:
            print("    (no passes or dispatches: barriers, copies)")
        for tag, a in lines or []:
            if tag == "Pr":
                print(f"    pass {' '.join(a)}")
            elif tag == "Pg":
                print(f"      vs {a[0]} ps {a[1]}")
            else:
                print(f"    dispatch {a[0]} groups {a[1] if a[1] != '0' else 'indirect'}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("file")
    ap.add_argument("-n", type=int, default=3)
    ap.add_argument("--commit")
    a = ap.parse_args()
    rows = load(a.file)
    cs = commits(rows)
    if not cs:
        raise SystemExit("no command buffers in this history (written before v2?)")
    if a.commit:
        q, v = a.commit.split(":")
        key = (q, int(v))
        if key not in cs:
            raise SystemExit("not in the history")
        show(key, cs[key])
        return
    first, why = {}, {}
    for t, tag, r in rows:
        if tag == "!H":
            first[r[0]], why[r[0]] = int(r[1]) + 1, "after the last completed one"
        elif tag == "!E" and why.get(r[0]) != "after the last completed one":
            v = int(r[1])
            first[r[0]], why[r[0]] = min(v, first.get(r[0], v)), "first reported as failed, may have finished"
    for q in dict.fromkeys(k[0] for k in cs):
        ks = [k for k in cs if k[0] == q]
        if q in first:
            ks = [k for k in ks if k[1] >= first[q]][: a.n]
        else:
            ks = ks[-a.n :]
        for k in ks:
            show(k, cs[k], f" ({why[q]})" if q in first and k[1] == first[q] else "" if q in first else " (completion unknown)")


if __name__ == "__main__":
    main()
