#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Runs Horizon Zero Dawn (Steam app 1151640) through M4DX in a dedicated bottle (default m4dx-hzd, an APFS
# clone of the play bottle: `cp -c -R "Horizon Zero Dawn" m4dx-hzd`). Our d3d12/dxgi go in the game folder
# only, so Steam's own processes keep CrossOver's; m4dxbridge.dll goes in system32 (builtin placeholder).
# Usage: tools/hzd.sh install | launch [VAR=val ...] | kill | log
# Another bottle: M4DX_HZD_BOTTLE=<name>; another CrossOver: CX_APP=/Applications/<name>.app or CX_ROOT (tools/cx-env.sh).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BOTTLE="${M4DX_HZD_BOTTLE:-m4dx-hzd}"
. "$ROOT/tools/cx-env.sh"   # CX_APP / CX_ROOT / CX_BOTTLE_PATH: another CrossOver (default CrossOver 26)
PFX="$CX_BOTTLE_PATH/$BOTTLE"
STEAM="$PFX/drive_c/Program Files (x86)/Steam"
GAME="$STEAM/steamapps/common/Horizon Zero Dawn"
LOG="${M4DX_HZD_LOG:-$ROOT/out/hzd.log}"
case "${1:-}" in
install)
    cp "$ROOT/out/x86_64-windows/d3d12.dll" "$ROOT/out/x86_64-windows/dxgi.dll" "$ROOT/out/x86_64-windows/d3d11.dll" "$GAME/"
    cp "$ROOT/out/x86_64-windows/m4dxbridge.dll" "$PFX/drive_c/windows/system32/"
    echo "installed into $BOTTLE" ;;
launch)
    shift; for a in "$@"; do export "$a"; done
    # CrossOver's nvapi64 (made for D3DMetal) hands HZD a null function pointer: disable it.
    export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:-d3d12,dxgi,d3d11=n,b;nvapi64,nvapi=d}"
    # The PE DLLs come from the tree that ran `install`, the unix side from this tree's out/ (run-in-bottle.sh sets
    # WINEDLLPATH). Launching from another checkout mixes two builds, and M4DX may still come up, so the numbers
    # look valid (#m4dx 2026-12-05: two A/Bs measured one unix side against itself). Refuse unless they match;
    # M4DX_ALLOW_MIXED_TREES=1 skips the check. Runs with the DLLs overridden to builtin (D3DMetal) aren't checked.
    case "$WINEDLLOVERRIDES" in *d3d12*=n*)
        if [ "${M4DX_ALLOW_MIXED_TREES:-0}" != 1 ]; then
            for f in "$GAME/d3d12.dll" "$GAME/dxgi.dll" "$PFX/drive_c/windows/system32/m4dxbridge.dll"; do
                cmp -s "$f" "$ROOT/out/x86_64-windows/$(basename "$f")" || {
                    echo "hzd.sh launch: $(basename "$f") in $BOTTLE isn't this tree's build ($ROOT/out). Run '$0 install' from this tree, or launch from the tree you installed." >&2
                    exit 1; }
            done
        fi ;;
    esac
    "$0" kill >/dev/null 2>&1 || true
    # Same in-game settings on every Mac (Gioele, #m4dx 2026-12-06): 1814x1178, no upscaling, V-sync on, no FPS cap.
    # Overwrites the graphicsconfig.ini files the game reads in this bottle (cfgredirect's AppData/Local/HZD-Mac, the
    # default under Documents), but only files that really live inside the bottle: a Documents folder linked to the
    # Mac's ~/Documents is shared with other bottles (someone's play bottle), so it is left alone with a warning.
    # M4DX_HZD_SETTINGS=keep leaves the bottle's own settings alone.
    if [ "${M4DX_HZD_SETTINGS:-}" != keep ]; then
        real_pfx=$(cd "$PFX" && pwd -P); n=0
        for f in $(find -L "$PFX/drive_c/users" -name graphicsconfig.ini \( -path '*/HZD-Mac/*' -o -path '*/Documents/*' \) 2>/dev/null | tr ' ' '\001'); do
            f=$(printf '%s' "$f" | tr '\001' ' '); real=$(cd "$(dirname "$f")" && pwd -P)
            [ -L "$f" ] && real=symlink   # the file itself may point outside the bottle: never follow it
            case "$real" in
                "$real_pfx"/*) cp "$ROOT/tools/hzd-settings/graphicsconfig.ini" "$f" && n=$((n+1)) ;;
                *) echo "hzd.sh: $real is outside $BOTTLE (shared with other bottles): shared settings not written there" >&2 ;;
            esac
        done
        [ "$n" = 0 ] && echo "hzd.sh: no graphicsconfig.ini of $BOTTLE's own (start the game once, or use cfgredirect): shared settings not applied" >&2
    fi
    export WINEDEBUG="${WINEDEBUG:--all,err+module}"
    nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' "$ROOT/tools/run-in-bottle.sh" --bottle "$BOTTLE" \
        "C:\\Program Files (x86)\\Steam\\steam.exe" -silent -applaunch 1151640 > "$LOG" 2>&1 &
    echo "launched, log $LOG" ;;
kill)
    pkill -9 -f '^C:.*HorizonZeroDawn.exe' || true
    WINEPREFIX="$PFX" "$CX_ROOT/bin/wineserver" -k || true
    # wineserver -k doesn't always take Steam down under CrossOver: kill every process with files open in this
    # bottle (steam.exe, steamwebhelper, winedevice, winewrapper), then check none is left.
    bottle_pids() { for p in $(pgrep -f '(\.exe|wine)' || true); do lsof -p "$p" 2>/dev/null | grep -qF "$PFX/" && echo "$p"; done; }
    for sig in TERM KILL; do
        pids=$(bottle_pids); [ -z "$pids" ] && break
        kill -$sig $pids 2>/dev/null || true; sleep 3
    done
    left=$(bottle_pids)
    [ -z "$left" ] || { echo "hzd.sh kill: still running in $BOTTLE: $left" >&2; exit 1; } ;;
log) grep -v -E "fixme|loaddll.*(builtin|native).*system32" "$LOG" | tail -${2:-40} ;;
*) echo "usage: $0 install | launch [VAR=val ...] | kill | log [n]" >&2; exit 1 ;;
esac
