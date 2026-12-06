#!/bin/sh
# Runs a Windows program in a CrossOver bottle with M4DX's build output on the builtin DLL path.
# CrossOver's `wine` script overwrites WINEDLLPATH, so this calls CrossOver's wineloader directly
# with the same environment it would set, plus our directory. Nothing inside CrossOver.app changes.
# Usage: tools/run-in-bottle.sh [--bottle NAME] program.exe [args...]
# Another CrossOver (and its bottles): CX_APP=/Applications/<name>.app or CX_ROOT, CX_BOTTLE_PATH (tools/cx-env.sh).
#
# Like CrossOver's bin/wine (CXBottle::set_environment), it exports the [EnvironmentVariables] of
# $CX_ROOT/etc/CrossOver.conf, ~/Library/Application Support/CrossOver/CrossOver.conf and the bottle's
# cxbottle.conf, in that order (e.g. "WINEMSYNC" = "1"; without it every wait goes through wineserver).
# Differences from CrossOver: a variable already set in the caller's environment wins (CrossOver lets the
# config win), and the variables this script sets itself (WINEPREFIX, WINELOADER, WINESERVER, WINEDLLPATH,
# WINEDLLOVERRIDES, CX_ROOT, CX_BOTTLE) are never taken from the config. ${VAR} and ~/ expand as in CrossOver.
# M4DX_NO_BOTTLE_ENV=1: export none of it and skip the wineserver check below (the old behaviour).
# M4DX_BOTTLE_ENV_VERBOSE=1: print what was taken from the config to stderr.
#
# msync: the wineserver and every client must agree on WINEMSYNC (CrossOver 26.3 ntdll exits either way:
# "Server is running with WINEMSYNC but this process is not" / "Failed bootstrap_look_up for wine-<ino>-msync",
# both hidden by WINEDEBUG=-all, so a run looks like a silent crash). The server is started by the first
# client and outlives the last one by a few seconds, so this script refuses to start when the prefix's
# running wineserver has a different WINEMSYNC than this run (read from the server's environment). Stop it
# first with  WINEPREFIX=<bottle> "$CX_ROOT/bin/wineserver" -k  (CrossOver itself does not check; it shuts
# a bottle down before changing its settings).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BOTTLE="${M4DX_BOTTLE:-m4dx-test}"
if [ "${1:-}" = "--bottle" ]; then BOTTLE="$2"; shift 2; fi
# CrossOver install and bottle directory: CrossOver 26 by default; CX_APP / CX_ROOT / CX_BOTTLE_PATH pick
# another one (tools/cx-env.sh), e.g. CX_APP="/Applications/CrossOver Preview.app".
. "$ROOT/tools/cx-env.sh"
[ -x "$CX_ROOT/bin/wineloader" ] || { echo "run-in-bottle: no CrossOver at $CX_ROOT (CX_APP / CX_ROOT)" >&2; exit 1; }
export WINEPREFIX="$CX_BOTTLE_PATH/$BOTTLE"
export WINELOADER="$CX_ROOT/bin/wineloader"
export WINESERVER="$CX_ROOT/bin/wineserver"
# Same order as CrossOver's bin/wine for a win64 bottle: the host's PE directory (x86_64-windows on CrossOver
# 26, aarch64-windows on an arm64 Wine), i386-windows, then lib/wine. Our PE DLLs are x86_64 either way; Wine
# takes a builtin's unix library from out/<host>-unix (out/aarch64-unix: tools/build.sh arm64).
export WINEDLLPATH="$ROOT/out:$ROOT/out/x86_64-windows:$CXW/$M4DX_WINE_HOST-windows:$CXW/i386-windows:$CXW"
if [ ! -f "$ROOT/out/$M4DX_WINE_HOST-unix/m4dxbridge.so" ]; then
    case "$M4DX_WINE_HOST" in
        aarch64) hint="tools/build.sh arm64" ;;
        *) hint="tools/build.sh" ;;
    esac
    echo "run-in-bottle: warning: $CX_ROOT runs $M4DX_WINE_HOST unix code, but $ROOT/out/$M4DX_WINE_HOST-unix/m4dxbridge.so is missing ($hint)" >&2
fi
if [ "${M4DX_NO_BOTTLE_ENV:-0}" != 1 ]; then
    # One NAME=VALUE line per variable to export (CXConfig syntax: "Name" = "Value" with \" and \\ escapes,
    # or Name = Value; ';' comments; "<undef>" removes a variable set by an earlier file).
    BOTTLE_ENV="$(for f in "$CX_ROOT/etc/CrossOver.conf" "$HOME/Library/Application Support/CrossOver/CrossOver.conf" "$WINEPREFIX/cxbottle.conf"; do
            [ -f "$f" ] && { echo "[next file]"; cat "$f"; }  # a new file starts outside any section
        done | awk -v home="$HOME" '
        function unq(s,   r, i, c) { r = ""; for (i = 1; i <= length(s); i++) { c = substr(s, i, 1); if (c == "\\" && i < length(s)) { i++; c = substr(s, i, 1) } r = r c } return r }
        # A quoted field: sets qv to its unescaped text and returns the rest of the line, or -1.
        function quoted(s,   i, c) { if (substr(s, 1, 1) != "\"") return -1; for (i = 2; i <= length(s); i++) { c = substr(s, i, 1); if (c == "\\") { i++; continue } if (c == "\"") { qv = unq(substr(s, 2, i - 2)); return substr(s, i + 1) } } return -1 }
        function val(k) { return (k in ENVIRON) ? ENVIRON[k] : ((tolower(k) in v) ? v[tolower(k)] : "") }
        function expand(s,   out, j, k) {
            if (s ~ /^~\//) s = home substr(s, 2); while ((j = index(s, ":~/")) > 0) s = substr(s, 1, j) home substr(s, j + 2)
            out = ""; while (match(s, /\$\{[^}]*\}/)) { k = substr(s, RSTART + 2, RLENGTH - 3); out = out substr(s, 1, RSTART - 1) val(k); s = substr(s, RSTART + RLENGTH) }
            return out s }
        { sub(/^[ \t]+/, ""); sub(/[ \t\r]+$/, "") }
        /^;/ || $0 == "" { next }
        /^\[/ { sec = tolower($0); env = (sec ~ /^\[environmentvariables\][ \t]*(;.*)?$/); next }
        !env { next }
        {
            name = ""; value = ""; ok = 0
            if ((rest = quoted($0)) != -1) { name = qv; sub(/^[ \t]*=[ \t]*/, "", rest); if ((tail = quoted(rest)) != -1 && tail ~ /^[ \t]*(;.*)?$/) { value = qv; ok = 1 } }
            if (!ok && (j = index($0, "=")) > 1) { name = substr($0, 1, j - 1); sub(/[ \t]+$/, "", name); value = substr($0, j + 1); sub(/^[ \t]+/, "", value); ok = 1 }
            if (!ok || name !~ /^[A-Za-z_][A-Za-z0-9_]*$/) next
            k = tolower(name)
            if (value == "<undef>") { delete v[k]; delete nm[k]; next }
            v[k] = expand(value); nm[k] = name
        }
        END {
            split("WINEPREFIX WINELOADER WINESERVER WINEDLLPATH WINEDLLOVERRIDES CX_ROOT CX_BOTTLE", sk, " ")
            for (i in sk) skip[tolower(sk[i])] = 1
            for (k in v) if (!(k in skip) && !(nm[k] in ENVIRON)) print nm[k] "=" v[k]
        }' || true)"
    while IFS= read -r kv; do
        [ -n "$kv" ] && export "$kv"
    done <<EOF
$BOTTLE_ENV
EOF
    if [ "${M4DX_BOTTLE_ENV_VERBOSE:-0}" = 1 ] && [ -n "$BOTTLE_ENV" ]; then
        printf '%s\n' "$BOTTLE_ENV" | sed 's/^/run-in-bottle: from the CrossOver config: /' >&2
    fi
    # Refuse a running wineserver of this prefix whose WINEMSYNC differs from ours (see the header).
    # On/off as Wine reads it (atoi(getenv("WINEMSYNC"))).
    msync_mode() { n="${1%%[!0-9]*}"; if [ -n "$n" ] && [ "$n" -gt 0 ]; then echo on; else echo off; fi; }
    PIDS="$(pgrep -x wineserver 2>/dev/null | paste -sd, - || true)"
    if [ -n "$PIDS" ] && [ -d "$WINEPREFIX" ]; then
        SERVER_DIR="$(printf '/private/tmp/.wine-%s/server-%x-%x' "$(id -u)" $(stat -f '%d %i' "$WINEPREFIX"))"
        SPID="$(lsof -a -d cwd -Fn -p "$PIDS" 2>/dev/null | awk -v d="$SERVER_DIR" '/^p/ { p = substr($0, 2) } $0 == "n" d { print p; exit }')"
        if [ -n "$SPID" ]; then
            SMSYNC="$(ps -E -ww -o command= -p "$SPID" 2>/dev/null | tr ' ' '\n' | sed -n 's/^WINEMSYNC=//p' | tail -1)"
            if [ "$(msync_mode "$SMSYNC")" != "$(msync_mode "${WINEMSYNC:-}")" ]; then
                echo "run-in-bottle: the wineserver of bottle $BOTTLE (pid $SPID) runs with WINEMSYNC=${SMSYNC:-<unset>}, this run wants WINEMSYNC=${WINEMSYNC:-<unset>}." >&2
                echo "  Stop it first:  WINEPREFIX=\"$WINEPREFIX\" \"$WINESERVER\" -k   (or set WINEMSYNC to match)" >&2
                exit 1
            fi
        fi
    fi
fi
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
