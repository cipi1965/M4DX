#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Run Metal Shader Converter (Windows, 4.0b3) over every HZD shader of the captured frames.

Inputs (all local to the Windows PC that made the HZD captures, nothing is committed):
  --hashes   HZD-silicon pc-shaders/perframe/shader_hashes.csv (fnv64, stage, il, ..., scenes)
  --blobdirs dirs holding <fnv64>.<stage>.bin (psodump / replay dumps)
  --psodump  the game's psodump dir: psos.csv (shader -> root signature hash) and rootsigs/<hash>.rs.bin
  --batch    msc_batch.exe (tools/msc_hzd/msc_batch.cpp), next to metalirconverter.dll
  --dxc      dxc.exe from the Windows SDK, only to read the declared resource dimensions (-dumpbin)
Writes: <out>.csv (one row per shader, small text) and <out>_raw.tsv (msc_batch output, not committed).
Every DXIL shader runs twice through MSC: with its captured root signature (if any) and with the default
(no root signature: MSC's per-shader layout), each with compatibility flags 0 and ForceTextureArray (0x100).
"""
import argparse, collections, concurrent.futures as cf, csv, os, re, struct, subprocess, sys

ap = argparse.ArgumentParser()
ap.add_argument("--hashes", required=True)
ap.add_argument("--blobdirs", required=True, help="';'-separated")
ap.add_argument("--psodump", required=True)
ap.add_argument("--batch", required=True)
ap.add_argument("--dxc", required=True)
ap.add_argument("--work", required=True)
ap.add_argument("--out", required=True)
ap.add_argument("--reps", default="3")
a = ap.parse_args()
os.makedirs(a.work, exist_ok=True)


def container_parts(data):
    if data[:4] != b"DXBC":
        return {}
    n = struct.unpack_from("<I", data, 28)[0]
    out = {}
    for k in range(n):
        off = struct.unpack_from("<I", data, 32 + 4 * k)[0]
        out[data[off:off + 4].decode("ascii", "replace")] = struct.unpack_from("<I", data, off + 4)[0]
    return out


# 1. corpus
rows = list(csv.DictReader(open(a.hashes, newline="")))
dirs = a.blobdirs.split(";")
shaders = []
for r in rows:
    h, st = r["fnv64"], r["stage"]
    path = None
    for d in dirs:
        for s in ([st] if st else ["vs", "ps", "cs", "gs", "hs", "ds"]):
            p = os.path.join(d, f"{h}.{s}.bin")
            if os.path.isfile(p):
                path, st = p, s
                break
        if path:
            break
    data = open(path, "rb").read() if path else b""
    parts = container_parts(data)
    il = "DXIL" if "DXIL" in parts else ("DXBC" if parts else "missing")
    shaders.append(dict(hash=h, stage=st or "?", path=path, il=il, size=len(data), scenes=r["scenes"],
                        has_rts0="RTS0" in parts))

# 2. shader -> root signature (most common in psos.csv)
rsmap = collections.defaultdict(collections.Counter)
want = {s["hash"] for s in shaders}
with open(os.path.join(a.psodump, "psos.csv"), newline="") as fh:
    rd = csv.reader(fh)
    hdr = next(rd)
    cols = [hdr.index(c) for c in ("vs", "ps", "ds", "hs", "gs", "cs", "as", "ms")]
    rsc = hdr.index("rootsig")
    for row in rd:
        for c in cols:
            if row[c] in want:
                rsmap[row[c]][row[rsc]] += 1
for s in shaders:
    cnt = rsmap.get(s["hash"])
    s["rootsigs_seen"] = len(cnt) if cnt else 0
    s["rootsig"] = ""
    if cnt:
        rs = cnt.most_common(1)[0][0]
        if os.path.isfile(os.path.join(a.psodump, "rootsigs", rs + ".rs.bin")):
            s["rootsig"] = rs


# 3. declared resource dimensions (dxc -dumpbin "Resource Bindings" table)
def dims(s):
    if s["il"] != "DXIL":
        return s["hash"], {}
    p = subprocess.run([a.dxc, "-dumpbin", s["path"]], capture_output=True, text=True, errors="replace")
    out = collections.Counter()
    sm = re.search(r"target triple = \"dxil-ms-dx\"|; shader model|^!\d+ = !\{!\"(\w+)\", i32 (\d+), i32 (\d+)\}", p.stdout, re.M)
    inb = False
    for line in p.stdout.splitlines():
        if line.startswith("; Resource Bindings:"):
            inb = True
            continue
        if inb:
            if not line.startswith(";") or line.strip() == ";":
                if out or "----" in line:
                    pass
                if line.strip() == ";" and out:
                    break
                continue
            f = line[1:].split()
            if len(f) >= 6 and f[1] in ("texture", "UAV", "sampler", "cbuffer") and f[0] != "Name":
                out[f"{f[1]}:{f[3]}"] += 1
    m = re.search(r'!\{!"([pvcgdh]s)", i32 (\d+), i32 (\d+)\}', p.stdout)
    out["_sm"] = f"{m.group(2)}.{m.group(3)}" if m else ""
    return s["hash"], out


with cf.ThreadPoolExecutor(16) as ex:
    D = dict(ex.map(dims, shaders))

# 4. MSC batch (single process, so the timings are not perturbed by parallel conversions)
lst = os.path.join(a.work, "list.tsv")
with open(lst, "w") as f:
    for s in shaders:
        if s["il"] != "DXIL":
            continue
        if s["rootsig"]:
            f.write(f"{s['hash']}\t{s['stage']}\t{s['path']}\t{os.path.join(a.psodump, 'rootsigs', s['rootsig'] + '.rs.bin')}\n")
        f.write(f"{s['hash']}\t{s['stage']}\t{s['path']}\t-\n")
raw = a.out + "_raw.tsv"
with open(raw, "w") as fo:
    subprocess.run([a.batch, lst, a.reps], stdout=fo, check=True, cwd=os.path.dirname(a.batch))
res = collections.defaultdict(dict)
for r in csv.DictReader(open(raw, newline=""), delimiter="\t"):
    res[r["id"]][(r["rootsig"], r["flags"])] = r

# 5. merge
cols = ["hash", "stage", "il", "sm", "scenes", "blob_bytes", "rootsig", "rootsigs_seen", "rs_params", "rs_resources",
        "ok_rs", "err_rs", "ms_rs", "metallib_rs", "tlab_rs", "refl_rs",
        "ok_def", "err_def", "ms_def", "metallib_def", "tlab_def", "used_resources",
        "ok_arr", "err_arr", "metallib_arr", "arr_changes_output",
        "tex2d", "tex2darray", "texcube", "tex3d", "tex_other", "uav_tex2d", "uav_tex2darray", "uav_buf", "samplers", "cbuffers"]
with open(a.out + ".csv", "w", newline="") as fh:
    w = csv.DictWriter(fh, cols)
    w.writeheader()
    for s in shaders:
        d = D.get(s["hash"], {})
        R = res.get(s["hash"], {})
        main = "captured" if ("captured", "0x0") in R else None
        if main is None:
            main = next((k[0] for k in R if k[0].startswith("rs_")), None)
        rs0 = R.get((main, "0x0"), {}) if main else {}
        rsA = R.get((main, "0x100"), {}) if main else {}
        df0 = R.get(("default", "0x0"), {})
        dfA = R.get(("default", "0x100"), {})
        arr = rsA or dfA
        tex = {k.split(":")[1]: v for k, v in d.items() if k.startswith("texture:")}
        uav = {k.split(":")[1]: v for k, v in d.items() if k.startswith("UAV:")}
        w.writerow(dict(
            hash=s["hash"], stage=s["stage"], il=s["il"], sm=d.get("_sm", ""), scenes=s["scenes"].replace(" ", "+"),
            blob_bytes=s["size"], rootsig=s["rootsig"] or ("rs_missing" if s["rootsigs_seen"] else "none"),
            rootsigs_seen=s["rootsigs_seen"], rs_params=rs0.get("rs_params", ""), rs_resources=rs0.get("rs_resources", ""),
            ok_rs=rs0.get("ok", ""), err_rs=rs0.get("error", "") or (main if main and main != "captured" else ""),
            ms_rs=rs0.get("ms_median", ""), metallib_rs=rs0.get("metallib_bytes", ""), tlab_rs=rs0.get("tlab_bytes", ""),
            refl_rs=rs0.get("refl_resources", ""),
            ok_def=df0.get("ok", ""), err_def=df0.get("error", ""), ms_def=df0.get("ms_median", ""),
            metallib_def=df0.get("metallib_bytes", ""), tlab_def=df0.get("tlab_bytes", ""),
            used_resources=df0.get("refl_resources", ""),
            ok_arr=arr.get("ok", ""), err_arr=arr.get("error", ""), metallib_arr=arr.get("metallib_bytes", ""),
            arr_changes_output=("" if not arr else ("0" if arr.get("same_as_flag0") == "1" else "1")),
            tex2d=tex.get("2d", 0), tex2darray=tex.get("2darray", 0), texcube=tex.get("cube", 0) + tex.get("cubearray", 0),
            tex3d=tex.get("3d", 0),
            tex_other=sum(v for k, v in tex.items() if k not in ("2d", "2darray", "cube", "cubearray", "3d")),
            uav_tex2d=uav.get("2d", 0), uav_tex2darray=uav.get("2darray", 0),
            uav_buf=sum(v for k, v in uav.items() if k in ("buf", "rawbuf", "structbuf", "buffer")),
            samplers=sum(v for k, v in d.items() if k.startswith("sampler:")),
            cbuffers=sum(v for k, v in d.items() if k.startswith("cbuffer:")),
        ))
print("wrote", a.out + ".csv")
