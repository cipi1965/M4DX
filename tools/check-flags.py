#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Checks that docs/flags.md lists exactly the M4DX_* environment variables M4DX reads.

Usage: tools/check-flags.py [--root <repository>]     exit code 0: they match, 1: they don't

Read: every string literal in src/ (and in the lines tools/dxilconv/*.patch adds) that is exactly one M4DX_ name,
outside comments. That covers getenv and env::var as well as names passed to helper functions, tables and macros.
Listed: the first column of the grid's tables and the bullets of the old flags, once each.
A name put together at run time can't be found this way, so such a piece ("M4DX_", "M4DX_FX_{}") fails unless it is in BUILT.
"""
import argparse
import re
import sys
from pathlib import Path

DOC = "docs/flags.md"

# Literals that look like a flag but aren't one a user can set, each with the reason.
NOT_FLAGS = {
    "M4DX_BUILD_ID": "read while building (build.rs), not at run time",
    "M4DX_IR_DIR": "read by one of the planner's tests only",
    "M4DX_RTAI": "name of a shader input (converter patch), not an environment variable",
    "M4DX_VPAI": "name of a shader input (converter patch), not an environment variable",
}

# (file, literal) of names put together at run time, each with the reason why nothing is missed.
BUILT = {
    ("src/unix/src/capture.rs", "M4DX_"): "saves all M4DX_ variables with a capture, reads none of its own",
}

SOURCES = {".rs", ".c", ".cpp", ".h", ".m", ".mm", ".metal"}
# Comments, char literals and strings, in one pattern, so that a // in a string or a quote in a comment doesn't confuse it.
TOKEN = re.compile(
    r"""//[^\n]*|/\*.*?\*/|'(?:\\.[^']*|[^'\\\n])'|r(?P<h>#*)"(?P<raw>.*?)"(?P=h)|"(?P<str>(?:\\.|[^"\\])*)\"""", re.S
)
NAME = re.compile(r"M4DX_[A-Z0-9_]*[A-Z0-9]")
PIECE = re.compile(r"M4DX_[A-Z0-9_]*(?:_|\{[^}]*\}|%s)(?:[A-Z0-9_]|\{[^}]*\}|%s)*|M4DX_")


def literals(text):
    for m in TOKEN.finditer(text):
        s = m.group("raw") if m.group("raw") is not None else m.group("str")
        if s is not None:
            yield s, text.count("\n", 0, m.start()) + 1


def scan(root):
    """({flag: first place that has it}, {(file, piece): place})"""
    names, pieces = {}, {}
    files = [p for p in (root / "src").rglob("*") if p.suffix in SOURCES and "target" not in p.relative_to(root).parts]
    files += (root / "tools/dxilconv").glob("*.patch")
    for p in sorted(files):
        rel = p.relative_to(root).as_posix()
        text = p.read_text(errors="replace")
        if p.suffix == ".patch":  # added lines only; the others stay empty, to keep the line numbers
            text = "\n".join(l[1:] if l.startswith("+") and not l.startswith("+++") else "" for l in text.split("\n"))
        for s, line in literals(text):
            if NAME.fullmatch(s):
                names.setdefault(s, f"{rel}:{line}")
            elif PIECE.fullmatch(s):
                pieces.setdefault((rel, s), f"{rel}:{line}")
    return names, pieces


def listed(doc):
    """(flags with a row or a bullet of their own, in order; every M4DX_ name in the text)"""
    grid = doc.split("\n## All flags", 1)[-1]
    rows = re.findall(r"^(?:\| |- )`(M4DX_[A-Z0-9_]+)`(?: \||[ (])", grid, re.M)
    return rows, set(NAME.findall(doc))


def check(root):
    names, pieces = scan(root)
    rows, mentioned = listed((root / DOC).read_text())
    read = {n: at for n, at in names.items() if n not in NOT_FLAGS}
    bad = [f"{n} is read at {read[n]}, but has no row in {DOC}" for n in sorted(set(read) - set(rows))]
    bad += [f"{n} is in {DOC}, but nothing in src reads it" for n in sorted((mentioned | set(rows)) - set(read))]
    bad += [f"{n} has more than one row in {DOC}" for n in sorted({n for n in rows if rows.count(n) > 1})]
    bad += [f'"{s}" at {at} builds a flag name at run time: write the names out, or add it to BUILT with a reason'
            for (f, s), at in sorted(pieces.items()) if (f, s) not in BUILT]
    bad += [f"{n} is in NOT_FLAGS, but no longer in the source" for n in sorted(set(NOT_FLAGS) - set(names))]
    bad += [f'"{s}" in {f} is in BUILT, but no longer in the source' for f, s in sorted(set(BUILT) - set(pieces))]
    return bad, len(read)


def main():
    ap = argparse.ArgumentParser(description="Checks docs/flags.md against the flags M4DX reads.")
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    bad, n = check(ap.parse_args().root)
    for b in bad:
        print(f"check-flags: {b}")
    print(f"check-flags: {len(bad)} problem(s)" if bad else f"check-flags: ok, {n} flags")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
