#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
#
# Watchdog for the test bottle: makes sure nothing a test leaves behind stays on the desktop.
# Every 2 s it looks at the processes that have files open under the bottle (and only those) and kills:
#   - winedbg (crash debugger / "Program Error" dialog);
#   - any program (*.exe) running longer than MAX_AGE seconds (a crashed test showing Wine's
#     "Exception raised ... debug it?" prompt, or a hung test), except the bottle's own services.
# Each kill is logged with the process's command line.
# Usage: tools/bottle-watchdog.sh [--bottle NAME] [--max-age SECONDS]   (runs until interrupted)
set -u
BOTTLE=m4dx-test
MAX_AGE=120
while [ $# -gt 0 ]; do
    case "$1" in
    --bottle) BOTTLE="$2"; shift 2 ;;
    --max-age) MAX_AGE="$2"; shift 2 ;;
    *) echo "usage: $0 [--bottle NAME] [--max-age SECONDS]" >&2; exit 2 ;;
    esac
done
PREFIX_MARK="Bottles/$BOTTLE"
SERVICES='services.exe|winedevice.exe|plugplay.exe|svchost.exe|rpcss.exe|explorer.exe|conhost.exe|wineboot.exe'

# Seconds since a process started (ps etime is [[dd-]hh:]mm:ss).
age_of() {
    ps -o etime= -p "$1" 2>/dev/null | awk '{
        n = split($1, a, /[-:]/); s = 0
        if (n == 4) s = a[1]*86400 + a[2]*3600 + a[3]*60 + a[4]
        else if (n == 3) s = a[1]*3600 + a[2]*60 + a[3]
        else if (n == 2) s = a[1]*60 + a[2]
        print s }'
}

echo "bottle-watchdog: watching $BOTTLE (max age ${MAX_AGE}s)"
while :; do
    for p in $(pgrep -f 'winedbg|\.exe' 2>/dev/null); do
        [ "$p" = "$$" ] && continue
        cmd=$(ps -o command= -p "$p" 2>/dev/null) || continue
        # Only processes of this bottle: they have files open under its prefix.
        lsof -p "$p" 2>/dev/null | grep -q "$PREFIX_MARK" || continue
        reason=""
        case "$cmd" in
        *winedbg*) reason="crash debugger" ;;
        *)
            if printf '%s\n' "$cmd" | grep -Eq "$SERVICES"; then continue; fi
            a=$(age_of "$p")
            [ -n "$a" ] && [ "$a" -gt "$MAX_AGE" ] && reason="running ${a}s (crash prompt or hang)"
            ;;
        esac
        if [ -n "$reason" ]; then
            kill "$p" 2>/dev/null && echo "$(date '+%H:%M:%S') killed $p ($reason): $(printf '%s\n' "$cmd" | cut -c1-120)"
        fi
    done
    sleep 2
done
