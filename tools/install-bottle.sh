#!/bin/sh
# Copies M4DX's builtin PE DLLs into a CrossOver bottle's system32. Since Wine 9, a builtin DLL
# must exist as a file there; at load time ntdll then takes the real builtin and its unix library
# (out/x86_64-unix/*.so) from WINEDLLPATH, which tools/run-in-bottle.sh sets.
# Only for test bottles: never run it on a bottle you play in.
# Usage: tools/install-bottle.sh [BOTTLE]   (default m4dx-test)
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BOTTLE="${1:-m4dx-test}"
SYS32="$HOME/Library/Application Support/CrossOver/Bottles/$BOTTLE/drive_c/windows/system32"
[ -d "$SYS32" ] || { echo "no bottle $BOTTLE" >&2; exit 1; }
for dll in "$ROOT"/out/x86_64-windows/*.dll; do
  cp "$dll" "$SYS32/"
  echo "installed $(basename "$dll") -> $BOTTLE"
done
