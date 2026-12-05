#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# rec.sh name [VAR=val ...]: launch HZD (M4DX unless WINEDLLOVERRIDES says otherwise), Continue, then record the game
# window with ffmpeg at 60 fps once the game is in gameplay (wait-gameplay.py): 10 s still camera ($n_still.mkv; POPCHECK_STILL_SEC=60 for long clips), then 8 s walking forward with W ($n_walk.mkv).
OUT=${POPCHECK_OUT:-$HOME/popcheck}; mkdir -p "$OUT"; n=$1; shift
KEYSAFE=${KEYSAFE:-keysafe}   # sends a key to the game window (any focus-safe key sender works)
# M4DX_STATS=1 first, so a caller's own M4DX_STATS still wins: the stats windows tell when gameplay starts
# (wait-gameplay.py) and give the run's speed for the gate (NAME.stats, gate.py).
# M4DX_ALLOW_TEARING=1 likewise: since #151 SyncInterval 0 stays display-synced, which would cap presents at the
# refresh rate and hide a regression under it from the gate. This is how popchecks ran before #151.
LOG="${M4DX_HZD_LOG:-$(cd "$(dirname "$0")/../.." && pwd)/out/hzd.log}"
cd "$(dirname "$0")/../.." && tools/hzd.sh launch M4DX_STATS=1 M4DX_ALLOW_TEARING=1 "$@" >/dev/null
for i in $(seq 60); do pgrep -f '^C:.*HorizonZeroDawn.exe' >/dev/null && break; sleep 2; done
sleep 100
front() { osascript -e 'tell application "System Events" to set frontmost of (first process whose name contains "HorizonZeroDawn") to true' >/dev/null 2>&1; }
P=$(pgrep -f '^C:.*HorizonZeroDawn.exe' | head -1); front; sleep 0.5
# Continue: F. HZD's main menu can open on a different entry each launch (and wraps), so F alone may pick
# another entry. POPCHECK_SELECT=click@X,Y first moves the selection onto Continua by mouse hover (screen points;
# 180,678 at 1920x1080 fullscreen), then F confirms it. $n_menu.png shows the menu just before F.
[ -n "${POPCHECK_SELECT:-}" ] && { KS_FRONT_ONLY=1 $KEYSAFE $P "$POPCHECK_SELECT" 100 1; sleep 1; }
screencapture -x "$OUT/${n}_menu.png" 2>/dev/null || true
OFF=$(wc -c < "$LOG" 2>/dev/null || echo 0)
KS_FRONT_ONLY=1 $KEYSAFE $P 3 200 1
# Wait for real gameplay instead of a fixed time: a first load after a shader-cache change can take minutes.
# Never reached (POPCHECK_LOAD_MAX, default 600 s): the run is void (NAME.void), nothing is recorded.
rm -f "$OUT/${n}.void"
python3 tools/popcheck/wait-gameplay.py "$LOG" "$OFF"; rc=$?
if [ $rc = 2 ]; then echo "$n VOID: no gameplay" | tee "$OUT/${n}.void"; tools/hzd.sh kill >/dev/null 2>&1; sleep 5; exit 2; fi
[ $rc = 3 ] && sleep 75   # no M4DX stats (e.g. D3DMetal): the old fixed wait
sleep 2; front; sleep 1
G=$(osascript -e 'tell application "System Events" to tell (first process whose name contains "HorizonZeroDawn") to get {position, size} of window 1' | tr -d ' ')
echo "$n window $G"
X=$(echo $G | cut -d, -f1); Y=$(echo $G | cut -d, -f2); W=$(echo $G | cut -d, -f3); H=$(echo $G | cut -d, -f4)
# full screen in pixels (3024x1964 Retina); drop the top 64 px (menu bar), halve to points
# Screen capture device and crop: defaults fit a 3024x1964 Retina panel (menu bar dropped, halved).
# List devices: ffmpeg -f avfoundation -list_devices true -i ""
REC=$(wc -c < "$LOG" 2>/dev/null || echo 0)
DEV=${POPCHECK_DEV:-4}
CROP=${POPCHECK_CROP:-"crop=3024:1900:0:64,scale=1512:-2"}
ffmpeg -loglevel error -y -f avfoundation -framerate 60 -capture_cursor 0 -i "$DEV:none" -t ${POPCHECK_STILL_SEC:-10} -vf "$CROP" -c:v libx264 -qp 0 -preset ultrafast $OUT/${n}_still.mkv
front; (sleep 0.5; KS_FRONT_ONLY=1 $KEYSAFE $P 13 7000 1 >/dev/null 2>&1) &
ffmpeg -loglevel error -y -f avfoundation -framerate 60 -capture_cursor 0 -i "$DEV:none" -t 8 -vf "$CROP" -c:v libx264 -qp 0 -preset ultrafast $OUT/${n}_walk.mkv
wait
# The stats windows logged while recording: the run's speed for gate.py.
tail -c +$((REC + 1)) "$LOG" 2>/dev/null | grep "m4dx stats:" > "$OUT/${n}.stats" || true
tools/hzd.sh kill >/dev/null 2>&1; sleep 5
