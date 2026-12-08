#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Stages libdxilconv.dylib next to m4dxbridge.so (tools/build.sh runs this), where dxilconv.rs looks
# for it right after $M4DX_DXILCONV_PATH. A libdxilconv without m4dx_dxil_typed_pad/m4dx_dxil_rewrite
# (built before 2026-12-05) silently drops the DXIL rewrites: typed buffer views at unaligned elements
# then read the wrong elements (HZD's disappearing and flickering objects), so this checks the exports
# and the patch stamp tools/dxilconv/build.sh writes (libdxilconv.dylib.patch-sha256) before copying.
# Usage: tools/dxilconv/stage.sh <x86_64|arm64> <out/<arch>-unix dir>
# Source: DXILCONV_OUT (as for tools/dxilconv/build.sh: the dylib, its directory, or a DXC build dir with
# lib/libdxilconv.dylib; a bad one is an error), else ~/Developer/toolchains/dxilconv-<arch> (read only).
# Nothing usable there: the staged copy is removed and a warning printed (the build still succeeds).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
ARCH="$1"
DEST="$2"
case "$ARCH" in arm64|aarch64) ARCH=arm64 ;; *) ARCH=x86_64 ;; esac
NAME=libdxilconv.dylib

warn() {
  echo "" >&2
  echo "******** dxilconv: WARNING: $* ********" >&2
  echo "" >&2
}

if [ -n "${DXILCONV_OUT:-}" ]; then
  EXPLICIT=1
  SRC="$DXILCONV_OUT"
  [ -d "$SRC" ] && { if [ -f "$SRC/$NAME" ]; then SRC="$SRC/$NAME"; else SRC="$SRC/lib/$NAME"; fi; }
else
  EXPLICIT=0
  SRC="$HOME/Developer/toolchains/dxilconv-$ARCH/$NAME"
fi

fail() {
  if [ "$EXPLICIT" = 1 ]; then
    echo "dxilconv: $SRC (DXILCONV_OUT): $*" >&2
    exit 1
  fi
  rm -f "$DEST/$NAME" "$DEST/$NAME.patch-sha256"
  warn "not staging $SRC: $*. M4DX will fall back to M4DX_DXILCONV_PATH or the toolchain copy and warn at startup.
Build the matching one with tools/dxilconv/build.sh (DXILCONV_OUT=<dir> for a side build) and rerun tools/build.sh"
  exit 0
}

[ -f "$SRC" ] || fail "missing"
lipo -archs "$SRC" 2>/dev/null | tr ' ' '\n' | grep -qx "$ARCH" || fail "no $ARCH slice"
SYMS="$(nm -gU -arch "$ARCH" "$SRC" 2>/dev/null || true)"
for s in m4dx_dxbc_to_dxil m4dx_dxil_typed_pad m4dx_dxil_rewrite m4dx_dxil_rewrite_caps; do
  echo "$SYMS" | grep -q " _$s\$" || fail "an old build without $s (typed buffer views at unaligned offsets would read wrong data)"
done

WANT="$(shasum -a 256 "$HERE/dxilconv-unix.patch" | cut -d' ' -f1)"
HAVE="$(cat "$SRC.patch-sha256" 2>/dev/null || true)"
if [ -z "$HAVE" ]; then
  warn "$SRC has no patch stamp (built before stamps): can't tell whether it matches tools/dxilconv/dxilconv-unix.patch; staging it anyway"
elif [ "$HAVE" != "$WANT" ]; then
  warn "$SRC was built from another dxilconv-unix.patch ($(echo "$HAVE" | cut -c1-12), this tree $(echo "$WANT" | cut -c1-12)); staging it anyway. Rebuild with tools/dxilconv/build.sh if the patch changed"
fi

mkdir -p "$DEST"
# Same bytes: keep the staged file (and its mtime: dxilconv::identity() keys shader caches on it).
if ! cmp -s "$SRC" "$DEST/$NAME"; then
  cp -p "$SRC" "$DEST/$NAME"
fi
if [ -n "$HAVE" ]; then echo "$HAVE" > "$DEST/$NAME.patch-sha256"; else rm -f "$DEST/$NAME.patch-sha256"; fi
echo "dxilconv: staged $SRC -> $DEST/$NAME${HAVE:+ (patch $(echo "$HAVE" | cut -c1-12))}"
