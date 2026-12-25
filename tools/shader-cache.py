#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Size, age and cleanup of M4DX's shader caches (~/Library/Caches/M4DX: msc = converted shaders, pso = pipeline archives).

  tools/shader-cache.py [report] [options]         sizes per converter identity and per day written
  tools/shader-cache.py prune [options]            what could be deleted, and why (dry run)
  tools/shader-cache.py prune [options] --delete   deletes it

Entries are only ever read under a key that names their converters, so deleting one costs at most a new conversion.
prune picks:
  identity   content layout (M4DX_CACHE_ID=content): a directory whose converters aren't installed any more
  old        path-and-mtime layout: written before the oldest installed libdxilconv/MSC pair existed. The key
             holds both mtimes, so none of them can have written it (exception: keys over DXIL, which hold only
             MSC's; builds before 2026-12-05 and M4DX_PSO_CACHE=0 wrote those)
  gone-run   path-and-mtime layout, with --gone-runs: written during a launch that ran its own copy of
             libdxilconv made at launch time. A later copy has another mtime, so nothing finds them again
  os         pso: written before the installed macOS (its version is in the key)
  old-layout with --old-layout: the whole path-and-mtime layout. For when M4DX_CACHE_ID=content is the default and
             every game has been started with it once (what was needed is hard-linked into the content layout)
  size       with --max-gb: the least recently used of the rest, until the msc cache fits

Options:
  --cache DIR       default $M4DX_SHADER_CACHE or ~/Library/Caches/M4DX/msc
  --pso DIR         default ~/Library/Caches/M4DX/pso
  --root DIR        also look for installed converters below DIR (3 levels; repeatable). Always searched: this tree's
                    out/, ~/Developer/toolchains, /usr/local/lib, $M4DX_DXILCONV_PATH, $M4DX_MSC_PATH
  --ignore DIR      converters below DIR don't count as installed (repeatable)
  --gone-runs DIR   run directories <name>-YYYYmmdd-HHMMSS of such launches (repeatable; the launch lasts until the
                    directory's newest file)
"""
import argparse, bisect, concurrent.futures, datetime, os, plistlib, re, struct, subprocess, sys, time
from array import array

HOME = os.path.expanduser("~")
HEX2 = re.compile(r"^[0-9a-f]{2}$")
PAIR = re.compile(r"^[0-9a-f]{12}-([0-9a-f]{12}|none|dxil)$")


def macho_id(path):
    """The identity string src/unix/src/cache_id.rs computes; None when it isn't a 64-bit Mach-O."""
    try:
        with open(path, "rb") as f:
            size = os.fstat(f.fileno()).st_size
            magic, n = struct.unpack(">II", f.read(8))
            step = {0xCAFEBABE: 20, 0xCAFEBABF: 32}.get(magic)
            offs = [0]
            if step:
                f.seek(8)
                t = f.read(n * step)
                offs = [struct.unpack_from(">I" if step == 20 else ">Q", t, i * step + 8)[0] for i in range(n)]
            out = []
            for o in offs:
                f.seek(o)
                magic, cpu, _, _, ncmds, length, _, _ = struct.unpack("<8I", f.read(32))
                if magic != 0xFEEDFACF:
                    return None
                cmds, i, uuid = f.read(length), 0, None
                for _ in range(ncmds):
                    cmd, clen = struct.unpack_from("<II", cmds, i)
                    if cmd == 0x1B:
                        uuid = cmds[i + 8 : i + 24].hex()
                        break
                    i += clen
                if uuid is None:
                    return None
                out.append(f"{cpu:x}-{uuid}")
        s = f"{size}:" + ",".join(out)
        try:
            s += ":patch=" + open(path + ".patch-sha256").read().split()[0]
        except (OSError, IndexError):
            pass
        return s
    except (OSError, struct.error):
        return None


def tag(s):
    h = 0x6C62272E07BB014262B821756295C58D
    for b in s.encode():
        h = ((h ^ b) * 0x0000000001000000000000000000013B) & ((1 << 128) - 1)
    return f"{h & 0xFFFFFFFFFFFF:012x}"


def dir_name(msc, conv):
    return f"{tag(msc)}-" + ("dxil" if conv is None else tag(conv) if conv else "none")


def installed(roots, ignore):
    """Installed converters: {'libmetalirconverter.dylib': {path: (identity, mtime)}, 'libdxilconv.dylib': ...}."""
    found, unknown = {"libmetalirconverter.dylib": {}, "libdxilconv.dylib": {}}, []
    ignore = [os.path.realpath(i) + "/" for i in ignore]

    def add(p):
        name, real = os.path.basename(p), os.path.realpath(p)
        if name in found and os.path.isfile(p) and not any((real + "/").startswith(i) for i in ignore):
            ident = macho_id(p)
            if ident:
                found[name][p] = (ident, os.stat(p).st_mtime)
            else:
                unknown.append(p)

    for k, name in (("M4DX_DXILCONV_PATH", "libdxilconv.dylib"), ("M4DX_MSC_PATH", "libmetalirconverter.dylib")):
        p = os.environ.get(k)
        if p:
            add(os.path.join(p, name) if os.path.isdir(p) else p)
    for r in roots:
        r = os.path.abspath(r)
        for d, dirs, files in os.walk(r, followlinks=False):
            if d[len(r) :].count("/") >= 3:
                dirs[:] = []
            dirs[:] = [x for x in dirs if x not in ("target", "build", ".git", "src", "drive_c") and "-build" not in x]
            for f in files:
                if f in found:
                    add(os.path.join(d, f))
    return found, unknown


class Files:
    """One layout's entries: write time, last use (the later of write and access time), bytes, links."""

    def __init__(self):
        self.w, self.a, self.b, self.n = array("d"), array("d"), array("q"), array("H")

    def extend(self, o):
        for k in "wabn":
            getattr(self, k).extend(getattr(o, k))


def entries(d):
    try:
        with os.scandir(d) as it:
            for e in it:
                try:
                    yield e, e.stat(follow_symlinks=False)
                except FileNotFoundError:
                    pass
    except FileNotFoundError:
        return


def scan(base):
    """Every <base>/xx/<entry>."""

    def one(x):
        f = Files()
        for _, s in entries(os.path.join(base, x)):
            f.w.append(s.st_mtime)
            f.a.append(max(s.st_atime, s.st_mtime))
            f.b.append(s.st_blocks * 512)
            f.n.append(min(s.st_nlink, 65535))
        return f

    total = Files()
    try:
        subs = sorted(x for x in os.listdir(base) if HEX2.match(x))
    except FileNotFoundError:
        subs = []
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        for f in ex.map(one, subs):
            total.extend(f)
    return total


def gone_windows(dirs):
    out = []
    for d in dirs:
        for e in os.scandir(d):
            m = re.search(r"-(\d{8}-\d{6})$", e.name)
            if m and e.is_dir():
                start = time.mktime(time.strptime(m[1], "%Y%m%d-%H%M%S"))
                end = max([s.st_mtime for _, s in entries(e.path)] + [start])
                out.append((start, end))
    out.sort()
    merged = []
    for s, e in out:
        if merged and s <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], e)
        else:
            merged.append([s, e])
    return merged


def os_installed():
    """When the running macOS version was installed (None if unknown)."""
    try:
        v = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
        with open("/Library/Receipts/InstallHistory.plist", "rb") as f:
            t = [e["date"] for e in plistlib.load(f) if e.get("displayName", "").startswith("macOS") and e.get("displayVersion") == v]
        return max(t).replace(tzinfo=datetime.timezone.utc).timestamp() if t else None
    except (OSError, ValueError, plistlib.InvalidFileException):
        return None


def day(t, fmt="%Y-%m-%d %H:%M"):
    return time.strftime(fmt, time.localtime(t))


def gb(b):
    return f"{b / 1e9:.2f} GB"


def by_day(f, title):
    days = {}
    for i in range(len(f.w)):
        k = day(f.w[i], "%Y-%m-%d")
        d = days.setdefault(k, [0, 0, 0])
        d[0] += 1
        d[1] += f.b[i]
        d[2] += f.a[i] > f.w[i] + 120
    print(f"{title}: {len(f.w)} entries, {gb(sum(f.b))}")
    for k in sorted(days):
        n, b, r = days[k]
        print(f"  {k}  {n:8d} entries  {gb(b):>9}  read again later: {100 * r // n:3d} %")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("cmd", nargs="?", choices=["report", "prune", "self-test"], default="report")
    p.add_argument("--cache", default=os.environ.get("M4DX_SHADER_CACHE") or HOME + "/Library/Caches/M4DX/msc")
    p.add_argument("--pso", default=HOME + "/Library/Caches/M4DX/pso")
    for o in ("--root", "--ignore", "--gone-runs"):
        p.add_argument(o, action="append", default=[], metavar="DIR")
    p.add_argument("--old-layout", action="store_true")
    p.add_argument("--max-gb", type=float)
    p.add_argument("--delete", action="store_true", help="prune: really delete (default: dry run)")
    a = p.parse_args()
    if a.cmd == "self-test":
        assert dir_name("1:2-3", "4:5-6") == "be3646e4384c-b56dbe6a6061" and dir_name("1:2-3", None) == "be3646e4384c-dxil"
        print("ok")
        return
    if a.delete and a.cmd != "prune":
        p.error("--delete goes with prune")
    if a.cache == "0":
        sys.exit("M4DX_SHADER_CACHE=0: the cache is off")

    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    conv, unknown = installed([here + "/out", HOME + "/Developer/toolchains", "/usr/local/lib"] + a.root, a.ignore)
    mscs, dxcs = conv["libmetalirconverter.dylib"], conv["libdxilconv.dylib"]
    names = {}
    for m, _ in mscs.values():
        names[dir_name(m, None)] = names[dir_name(m, "")] = True
        for d, _ in dxcs.values():
            names[dir_name(m, d)] = True
    print("Installed converters (mtime, copies):")
    for kind in (mscs, dxcs):
        seen = {}
        for path, (ident, t) in kind.items():
            seen.setdefault((ident, t), []).append(path)
        for (ident, t), paths in sorted(seen.items(), key=lambda x: x[0][1]):
            print(f"  {tag(ident)}  {day(t)}  {len(paths):3d} x  {paths[0].replace(HOME, '~')}")

    for u in unknown:
        print(f"  not identified (content directories are kept): {u}")

    old, pso = scan(a.cache), scan(a.pso)
    subs = sorted(x for x in (os.listdir(a.cache) if os.path.isdir(a.cache) else []) if PAIR.match(x))
    dirs = {}
    for x in subs:
        d = os.path.join(a.cache, x)
        info = os.path.join(d, "identity")
        used = os.stat(info).st_mtime if os.path.exists(info) else os.stat(d).st_mtime
        dirs[x] = (scan(d), used, x in names)

    print()
    for x, (f, used, ok) in dirs.items():
        linked = sum(f.b[i] for i in range(len(f.b)) if f.n[i] > 1)
        print(f"msc/{x}: {len(f.w)} entries, {gb(sum(f.b))} ({gb(linked)} also in the old layout), last used {day(used)}, converters {'installed' if ok else 'NOT INSTALLED'}")
    if a.cmd == "report":
        by_day(old, "msc, path-and-mtime layout")
        by_day(pso, "pso")
        return

    # What goes, by reason.
    bound = max(min(t for _, t in mscs.values()), min(t for _, t in dxcs.values())) if mscs and dxcs else None
    windows = gone_windows(a.gone_runs)
    starts = [w[0] for w in windows]

    def why_old(w):
        if a.old_layout:
            return "old-layout"
        if bound and w < bound:
            return "old"
        i = bisect.bisect_right(starts, w) - 1
        # A few seconds' slack: an entry is written just after the run directory's last file.
        return "gone-run" if i >= 0 and w <= windows[i][1] + 5 else None

    os_t = os_installed()
    why_pso = lambda w: "os" if os_t and w < os_t else None
    reasons = {}

    def tally(why, i, f):
        r = reasons.setdefault(why, [0, 0, 0])
        r[0] += 1
        if f.n[i] > 1:
            r[2] += 1
        else:
            r[1] += f.b[i]

    keep = 0
    rest = []
    for i in range(len(old.w)):
        why = why_old(old.w[i])
        if why:
            tally(why, i, old)
        else:
            keep += old.b[i]
            rest.append(i)
    for i in range(len(pso.w)):
        if why_pso(pso.w[i]):
            tally("os", i, pso)
    gone_dirs = {x for x, (_, _, ok) in dirs.items() if not ok and mscs and not unknown}
    for x, (f, _, _) in dirs.items():
        if x in gone_dirs:
            for i in range(len(f.w)):
                tally("identity", i, f)
        else:
            keep += sum(f.b[i] for i in range(len(f.b)) if f.n[i] == 1)
    # Size limit: whole content directories and hours of the old layout, least recently used first.
    cut = 0
    if a.max_gb is not None and keep > a.max_gb * 1e9:
        steps = [(used, x, sum(f.b)) for x, (f, used, _) in dirs.items() if x not in gone_dirs]
        hours = {}
        for i in rest:
            h = old.a[i] // 3600
            hours[h] = hours.get(h, 0) + old.b[i]
        steps += [((h + 1) * 3600, None, b) for h, b in hours.items()]
        for t, x, b in sorted(steps, key=lambda s: s[0]):
            if keep <= a.max_gb * 1e9:
                break
            keep -= b
            if x:
                gone_dirs.add(x)
                for i in range(len(dirs[x][0].w)):
                    tally("size", i, dirs[x][0])
            else:
                cut = t
        for i in rest:
            if old.a[i] < cut:
                tally("size", i, old)

    print(f"\n{'Deleting' if a.delete else 'Dry run: prune would delete'}")
    if bound:
        print(f"  (old = written before {day(bound)}, when the oldest installed converter pair was complete)")
    if os_t:
        print(f"  (os = pso archives written before {day(os_t)}, when the running macOS was installed)")
    for why, (n, b, linked) in sorted(reasons.items()):
        print(f"  {why:10}  {n:8d} entries  {gb(b):>9} freed" + (f"  ({linked} of them stay in the content layout)" if linked else ""))
    print(f"  total       {sum(r[0] for r in reasons.values()):8d} entries  {gb(sum(r[1] for r in reasons.values())):>9} freed;  msc keeps {gb(keep)}")
    if not a.delete:
        print("  Only converters in the folders searched count as installed. If one is elsewhere, for example inside a launcher app, name its")
        print("  folder with --root DIR (3 levels deep), or --delete removes its entries too and they are converted again.")
        return

    def wipe(base, pick):
        def one(x):
            n = 0
            for e, s in entries(os.path.join(base, x)):
                if pick(s):
                    try:
                        os.unlink(e.path)
                        n += 1
                    except FileNotFoundError:
                        pass
            return n

        with concurrent.futures.ThreadPoolExecutor(8) as ex:
            return sum(ex.map(one, [x for x in os.listdir(base) if HEX2.match(x)]))

    n = wipe(a.cache, lambda s: why_old(s.st_mtime) or max(s.st_atime, s.st_mtime) < cut)
    if os_t and os.path.isdir(a.pso):
        n += wipe(a.pso, lambda s: why_pso(s.st_mtime))
    for x in gone_dirs:
        d = os.path.join(a.cache, x)
        n += wipe(d, lambda s: True)
        for sub in os.listdir(d):
            q = os.path.join(d, sub)
            os.rmdir(q) if os.path.isdir(q) else os.unlink(q)
        os.rmdir(d)
    print(f"deleted {n} entries")


if __name__ == "__main__":
    main()
