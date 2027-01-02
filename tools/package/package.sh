#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Makes the package users get from the current build (run tools/build.sh first): build/package/M4DX-<version>.zip
# with the m4dx command (tools/package/m4dx), both halves of M4DX and the licences.
# The files are stripped, and this Mac's home folder is blanked out of them; the script fails if any is left.
# Usage: tools/package/package.sh [--with-msc DIR]
#   --with-msc DIR   also puts Apple's libmetalirconverter.dylib and its licence from DIR (lib/, LICENSE*) into the
#                    package. Only for tests on our own Macs until the licence question in research/licenses.md is settled.
# The files are signed ad hoc only: a downloaded package also needs a Developer ID signature and notarization.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
. "$ROOT/tools/env.sh"
MSC=""
if [ "${1:-}" = --with-msc ]; then MSC="${2:?--with-msc needs a folder}"; fi
OUT="$ROOT/out"
[ -f "$OUT/BUILD_ID" ] || { echo "package: run tools/build.sh first" >&2; exit 1; }
V="$(cat "$OUT/BUILD_ID")"
mkdir -p "$ROOT/build/package"
P="$(mktemp -d "$ROOT/build/package/work.XXXXXX")/M4DX"
mkdir -p "$P/x86_64-windows" "$P/x86_64-unix" "$P/licenses"

STRIP="$(command -v llvm-strip || ls "$HOME"/Developer/toolchains/llvm-mingw*/bin/llvm-strip | head -1)"
for d in d3d12 dxgi d3d11 nvngx m4dxbridge; do
  cp "$OUT/x86_64-windows/$d.dll" "$P/x86_64-windows/"
  "$STRIP" --strip-debug "$P/x86_64-windows/$d.dll"
done
cp "$OUT/x86_64-unix/m4dxbridge.so" "$OUT/x86_64-unix/libdxilconv.dylib" "$P/x86_64-unix/"
install_name_tool -id @rpath/m4dxbridge.so "$P/x86_64-unix/m4dxbridge.so" 2>/dev/null
strip -x -S "$P/x86_64-unix/m4dxbridge.so" "$P/x86_64-unix/libdxilconv.dylib" 2>/dev/null
# Source paths in panic and assertion messages: the home folder becomes as many underscores.
HOME_RE="$HOME" perl -0777 -pi -e 'BEGIN { $h = $ENV{HOME_RE}; $b = "/" . "_" x (length($h) - 1) } s/\Q$h\E/$b/g' "$P"/x86_64-unix/*
codesign -f -s - "$P/x86_64-unix/m4dxbridge.so" "$P/x86_64-unix/libdxilconv.dylib" 2>/dev/null

cp "$ROOT/tools/package/m4dx" "$P/"
cp "$ROOT/tools/package/README.txt" "$P/"
cp "$ROOT/LICENSE" "$ROOT/COPYING" "$ROOT/COPYING.LESSER" "$ROOT"/LICENSES/* "$P/licenses/"
cp "${DXC:-$HOME/Developer/_ref/DirectXShaderCompiler}/LICENSE.TXT" "$P/licenses/dxilconv-NCSA.txt"
if [ -n "$MSC" ]; then
  cp -p "$MSC/lib/libmetalirconverter.dylib" "$P/x86_64-unix/" # unmodified, as its licence asks
  cp "$MSC"/LICENSE* "$P/licenses/"
fi
echo "$V" > "$P/VERSION"

if grep -rlF "$HOME" "$P" || grep -rlF "$(id -un)" "$P"; then echo "package: the files above still name this Mac's user" >&2; exit 1; fi
ZIP="$ROOT/build/package/M4DX-$V.zip"
ditto -c -k --norsrc --keepParent "$P" "$ZIP"
echo "package $P"
echo "zip     $ZIP ($(du -h "$ZIP" | cut -f1 | tr -d ' '))"
