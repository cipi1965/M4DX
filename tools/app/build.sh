#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Builds the Mac app around a package made by tools/package/package.sh: build/app/M4DX.app, signed ad hoc only.
# Usage: tools/app/build.sh PACKAGE_FOLDER
#        tools/app/build.sh --test PACKAGE_FOLDER OUT_FOLDER [BOTTLE|APP]   (see test.swift; opens no window)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
S="$ROOT/tools/app"
FLAGS=(-O -swift-version 6 -parse-as-library -target arm64-apple-macos26.0)
mkdir -p "$ROOT/build/app"
if [ "${1:-}" = --test ]; then
  shift
  swiftc "${FLAGS[@]}" "$S/Model.swift" "$S/Views.swift" "$S/test.swift" -o "$ROOT/build/app/test"
  exec "$ROOT/build/app/test" "$@"
fi
P="$(cd "${1:?usage: build.sh PACKAGE_FOLDER}" && pwd)"
[ -f "$P/VERSION" ] || { echo "build: $P is no package" >&2; exit 1; }
A="$ROOT/build/app/M4DX.app"
rm -rf "${ROOT:?}/build/app/M4DX.app"
mkdir -p "$A/Contents/MacOS" "$A/Contents/Resources"
swiftc "${FLAGS[@]}" "$S/Model.swift" "$S/Views.swift" "$S/App.swift" -o "$A/Contents/MacOS/M4DX"
strip -x "$A/Contents/MacOS/M4DX"
cp "$S/Info.plist" "$A/Contents/Info.plist"
cp -R "$P" "$A/Contents/Resources/M4DX"
codesign -f -s - "$A"
codesign --verify --strict "$A"
if grep -rlF "$HOME" "$A"; then echo "build: the files above still name this Mac's user" >&2; exit 1; fi
echo "app $A ($(du -sh "$A" | cut -f1 | tr -d ' '))"
