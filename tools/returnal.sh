#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Runs Returnal (Steam app 1649240) through M4DX in a dedicated bottle (default m4dx-returnal, an APFS clone of
# the play bottle). The launcher hangs under Wine, so: Steam -silent first, then the Shipping exe directly
# (steam_appid.txt sits next to it). Hold Space on the title screen to get in.
# Usage: tools/returnal.sh install | launch [VAR=val ...] | kill | log [n]
# M4DX_RET_TIMEOUT=<s> (default 600): kill the bottle after that many seconds, so a forgotten run can't keep
# the GPU. It does NOT protect against a GPU hang: never run barrier-removal experiments with this on a shared Mac.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BOTTLE="${M4DX_RET_BOTTLE:-m4dx-returnal}"
. "$ROOT/tools/cx-env.sh"   # CX_APP / CX_ROOT / CX_BOTTLE_PATH: another CrossOver (default CrossOver 26)
PFX="$CX_BOTTLE_PATH/$BOTTLE"
WIN64="$PFX/drive_c/Program Files (x86)/Steam/steamapps/common/Returnal/Returnal/Binaries/Win64"
EXE='C:\Program Files (x86)\Steam\steamapps\common\Returnal\Returnal\Binaries\Win64\Returnal-Win64-Shipping.exe'
LOG="${M4DX_RET_LOG:-$ROOT/out/returnal.log}"
case "${1:-}" in
install)
    cp "$ROOT/out/x86_64-windows/d3d12.dll" "$ROOT/out/x86_64-windows/dxgi.dll" "$ROOT/out/x86_64-windows/d3d11.dll" "$WIN64/"
    cp "$ROOT/out/x86_64-windows/m4dxbridge.dll" "$PFX/drive_c/windows/system32/"
    # The bridge loads the unix library from WINEDLLPATH=$ROOT/out of the tree that LAUNCHES (run-in-bottle.sh),
    # so record which tree installed the PE side; launch refuses a different tree.
    echo "$ROOT $(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null)" > "$PFX/drive_c/m4dx-installed.txt"
    echo "installed into $BOTTLE" ;;
launch)
    shift; for a in "$@"; do export "$a"; done
    # Also refuse when the bottle's PE DLLs aren't byte-identical to this tree's out/: catches a stale out/
    # in the right tree too (same check as hzd.sh, #181).
    if [ -z "${M4DX_ALLOW_MIXED_TREES:-}" ]; then
        for f in "$WIN64/d3d12.dll" "$WIN64/dxgi.dll" "$PFX/drive_c/windows/system32/m4dxbridge.dll"; do
            if ! cmp -s "$f" "$ROOT/out/x86_64-windows/$(basename "$f")"; then
                echo "returnal.sh: $f differs from $ROOT/out: run install from this tree (or M4DX_ALLOW_MIXED_TREES=1)." >&2; exit 1
            fi
        done
    fi
    "$0" kill >/dev/null 2>&1 || true
    export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:-d3d12,dxgi,d3d11=n,b}"
    export WINEDEBUG="${WINEDEBUG:--all,err+module}"
    nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' "$ROOT/tools/run-in-bottle.sh" --bottle "$BOTTLE" \
        "C:\\Program Files (x86)\\Steam\\steam.exe" -silent > "$LOG.steam" 2>&1 &
    sleep 15
    nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' "$ROOT/tools/run-in-bottle.sh" --bottle "$BOTTLE" \
        "$EXE" > "$LOG" 2>&1 &
    t="${M4DX_RET_TIMEOUT:-600}"
    nohup sh -c "sleep $t; '$0' kill" >/dev/null 2>&1 &
    echo "launched, log $LOG, auto-kill in ${t}s" ;;
kill)
    pkill -9 -f 'Returnal.*Shipping.exe' || true
    WINEPREFIX="$PFX" "$CX_ROOT/bin/wineserver" -k || true
    bottle_pids() { for p in $(pgrep -f '(\.exe|wine)' || true); do lsof -p "$p" 2>/dev/null | grep -qF "$PFX/" && echo "$p"; done; }
    for sig in TERM KILL; do
        pids="$(bottle_pids)"; [ -n "$pids" ] || break
        kill -$sig $pids 2>/dev/null || true; sleep 3
    done
    left="$(bottle_pids)"
    [ -z "$left" ] || { echo "returnal.sh kill: still running in $BOTTLE: $left" >&2; exit 1; } ;;
log) grep -v -E "fixme|loaddll.*(builtin|native).*system32" "$LOG" | tail -${2:-40} ;;
*) echo "usage: $0 install | launch [VAR=val ...] | kill | log [n]" >&2; exit 1 ;;
esac
