#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# rec.sh name [VAR=val ...]: launch HZD (M4DX unless WINEDLLOVERRIDES says otherwise), Continue, then record the game
# window with ffmpeg at 60 fps: 10 s still camera ($n_still.mkv; POPCHECK_STILL_SEC=60 for long clips), then 8 s walking forward with W ($n_walk.mkv).
OUT=${POPCHECK_OUT:-$HOME/popcheck}; mkdir -p "$OUT"; n=$1; shift
KEYSAFE=${KEYSAFE:-keysafe}   # sends a key to the game window (any focus-safe key sender works)
cd "$(dirname "$0")/../.." && tools/hzd.sh launch "$@" >/dev/null
for i in $(seq 60); do pgrep -f '^C:.*HorizonZeroDawn.exe' >/dev/null && break; sleep 2; done
sleep 100
front() { osascript -e 'tell application "System Events" to set frontmost of (first process whose name contains "HorizonZeroDawn") to true' >/dev/null 2>&1; }
P=$(pgrep -f '^C:.*HorizonZeroDawn.exe' | head -1); front; sleep 0.5
# Continue: F. HZD's main menu can open on a different entry each launch (and wraps), so F alone may pick
# another entry. POPCHECK_SELECT=click@X,Y first moves the selection onto Continua by mouse hover (screen points;
# 180,678 at 1920x1080 fullscreen), then F confirms it. $n_menu.png shows the menu just before F.
[ -n "${POPCHECK_SELECT:-}" ] && { KS_FRONT_ONLY=1 $KEYSAFE $P "$POPCHECK_SELECT" 100 1; sleep 1; }
screencapture -x "$OUT/${n}_menu.png" 2>/dev/null || true
KS_FRONT_ONLY=1 $KEYSAFE $P 3 200 1; sleep 75; front; sleep 1
G=$(osascript -e 'tell application "System Events" to tell (first process whose name contains "HorizonZeroDawn") to get {position, size} of window 1' | tr -d ' ')
echo "$n window $G"
X=$(echo $G | cut -d, -f1); Y=$(echo $G | cut -d, -f2); W=$(echo $G | cut -d, -f3); H=$(echo $G | cut -d, -f4)
# full screen in pixels (3024x1964 Retina); drop the top 64 px (menu bar), halve to points
# Screen capture device and crop: defaults fit a 3024x1964 Retina panel (menu bar dropped, halved).
# List devices: ffmpeg -f avfoundation -list_devices true -i ""
DEV=${POPCHECK_DEV:-4}
CROP=${POPCHECK_CROP:-"crop=3024:1900:0:64,scale=1512:-2"}
ffmpeg -loglevel error -y -f avfoundation -framerate 60 -capture_cursor 0 -i "$DEV:none" -t ${POPCHECK_STILL_SEC:-10} -vf "$CROP" -c:v libx264 -qp 0 -preset ultrafast $OUT/${n}_still.mkv
front; (sleep 0.5; KS_FRONT_ONLY=1 $KEYSAFE $P 13 7000 1 >/dev/null 2>&1) &
ffmpeg -loglevel error -y -f avfoundation -framerate 60 -capture_cursor 0 -i "$DEV:none" -t 8 -vf "$CROP" -c:v libx264 -qp 0 -preset ultrafast $OUT/${n}_walk.mkv
wait; tools/hzd.sh kill >/dev/null 2>&1; sleep 5
