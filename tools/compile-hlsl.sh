#!/bin/sh
# Compiles HLSL to DXIL with Microsoft's official DXC (Windows build) running under Wine in the
# test bottle. There is no macOS DXC; this is for test shaders only.
# Usage: tools/compile-hlsl.sh <profile> <entry> <in.hlsl> <out.dxil>   e.g. vs_6_0 VSMain t.hlsl t_vs.dxil
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DXC="${DXC:-$HOME/Developer/toolchains/dxc-1.10.2611/bin/x64/dxc.exe}"
abs() { case "$1" in /*) echo "$1" ;; *) echo "$PWD/$1" ;; esac; }
IN="$(abs "$3")"; OUT="$(abs "$4")"
WINEDEBUG=-all "$ROOT/tools/run-in-bottle.sh" "$DXC" -nologo -T "$1" -E "$2" -Fo "Z:$OUT" "Z:$IN"
