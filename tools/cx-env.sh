# SPDX-License-Identifier: LGPL-3.0-or-later
# Source this: picks the CrossOver install and bottle directory the bottle tools (run-in-bottle.sh,
# install-bottle.sh, run-tests.sh, run-vkd3d.py, hzd.sh, returnal.sh) work on. With nothing set, it is
# CrossOver 26 in /Applications/CrossOver.app and its default bottle directory, as before.
#   CX_APP=/Applications/<name>.app   another CrossOver (e.g. CrossOver Preview next to CrossOver 26)
#   CX_ROOT=<app>/Contents/SharedSupport/CrossOver   the same, given directly (wins over CX_APP)
#   CX_BOTTLE_PATH=<dir>                where the bottles live (default ~/Library/Application Support/CrossOver/Bottles)
#   M4DX_WINE_HOST=x86_64|aarch64       the Wine's unix architecture; by default detected like CrossOver's
#                                       bin/wine does (aarch64 when lib/wine/aarch64-unix/ntdll.so exists)
# Sets and exports CX_ROOT, CX_BOTTLE_PATH, M4DX_WINE_HOST; sets CXW (= $CX_ROOT/lib/wine).
if [ -z "${CX_ROOT:-}" ]; then
    CX_ROOT="${CX_APP:-/Applications/CrossOver.app}/Contents/SharedSupport/CrossOver"
fi
CX_BOTTLE_PATH="${CX_BOTTLE_PATH:-$HOME/Library/Application Support/CrossOver/Bottles}"
CXW="$CX_ROOT/lib/wine"
if [ -z "${M4DX_WINE_HOST:-}" ]; then
    if [ -e "$CXW/aarch64-unix/ntdll.so" ]; then M4DX_WINE_HOST=aarch64; else M4DX_WINE_HOST=x86_64; fi
fi
case "$M4DX_WINE_HOST" in
    x86_64|aarch64) ;;
    arm64) M4DX_WINE_HOST=aarch64 ;;
    *) echo "cx-env: M4DX_WINE_HOST must be x86_64 or aarch64, not $M4DX_WINE_HOST" >&2; exit 1 ;;
esac
export CX_ROOT CX_BOTTLE_PATH M4DX_WINE_HOST
