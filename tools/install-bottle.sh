#!/bin/sh
# Copies M4DX's PE DLLs into a CrossOver bottle's system32. d3d12.dll and dxgi.dll are native DLLs
# (selected with WINEDLLOVERRIDES by run-in-bottle.sh). m4dxbridge.dll is a builtin: since Wine 9 a
# builtin must exist as a file there; at load time ntdll then takes the real builtin and its unix library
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
# Test bottle only: no crash debugger and no prompt, so a crashing test just exits. Auto MUST be 1:
# with Auto=0 the crashing program itself shows "Exception raised ... Do you wish to debug it?" on
# the desktop (kernelbase), whatever the debugger setting. Debugger is empty and run-in-bottle.sh
# disables winedbg, so nothing starts.
if [ "${M4DX_KEEP_WINEDBG:-0}" = 0 ]; then
  KEY='HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug'
  WINEDEBUG=-all "$ROOT/tools/run-in-bottle.sh" --bottle "$BOTTLE" reg add "$KEY" /v Auto /t REG_SZ /d 1 /f >/dev/null 2>&1 || true
  WINEDEBUG=-all "$ROOT/tools/run-in-bottle.sh" --bottle "$BOTTLE" reg add "$KEY" /v Debugger /t REG_SZ /d "" /f >/dev/null 2>&1 || true
fi
