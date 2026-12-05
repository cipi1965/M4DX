#!/bin/sh
# Runs a Windows program in a CrossOver bottle with M4DX's build output on the builtin DLL path.
# CrossOver's `wine` script overwrites WINEDLLPATH, so this calls CrossOver's wineloader directly
# with the same environment it would set, plus our directory. Nothing inside CrossOver.app changes.
# Usage: tools/run-in-bottle.sh [--bottle NAME] program.exe [args...]
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BOTTLE="${M4DX_BOTTLE:-m4dx-test}"
if [ "${1:-}" = "--bottle" ]; then BOTTLE="$2"; shift 2; fi
CX_ROOT="${CX_ROOT:-/Applications/CrossOver.app/Contents/SharedSupport/CrossOver}"
CXW="$CX_ROOT/lib/wine"
export CX_ROOT
export WINEPREFIX="$HOME/Library/Application Support/CrossOver/Bottles/$BOTTLE"
export WINELOADER="$CX_ROOT/bin/wineloader"
export WINESERVER="$CX_ROOT/bin/wineserver"
export WINEDLLPATH="$ROOT/out:$ROOT/out/x86_64-windows:$CXW/x86_64-windows:$CXW/i386-windows:$CXW"
export WINEDEBUG="${WINEDEBUG:--all,err+module}"
# Our d3d12/dxgi/d3d11 are native DLLs in system32 (tools/install-bottle.sh); prefer them over CrossOver's builtins.
# winedbg disabled: a crashing app exits instead of hanging in the crash debugger (M4DX_WINEDBG=1 keeps it).
if [ "${M4DX_WINEDBG:-0}" = 1 ]; then DBG=""; else DBG=";winedbg.exe=d"; fi
export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:-d3d12,dxgi,d3d11=n,b}$DBG"
[ -d "$WINEPREFIX" ] || { echo "no bottle $WINEPREFIX" >&2; exit 1; }
# Never let a crashing test open a window on the desktop: winedbg prints the backtrace to the log and
# exits (HKCU\Software\Wine\WineDbg ShowCrashDialog=0). Set once per bottle; the marker file records it.
MARK="$WINEPREFIX/.m4dx-no-crash-dialog"
if [ ! -f "$MARK" ]; then
    WINEDLLOVERRIDES="winedbg.exe=d" "$WINELOADER" reg add 'HKCU\Software\Wine\WineDbg' /v ShowCrashDialog /t REG_DWORD /d 0 /f >/dev/null 2>&1 &&
        touch "$MARK"
fi
exec "$WINELOADER" "$@"
