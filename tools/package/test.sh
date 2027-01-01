#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Tests the m4dx command of a package in a test bottle or a Sikarugir test app (never one you play in): on, off, one game only, and that
# `off` leaves the bottle as it was. Programs run through CrossOver's own bin/wine or the app's own launcher, without tools/run-in-bottle.sh.
# Usage: tools/package/test.sh PACKAGE_FOLDER BOTTLE|PATH/TO/Test.app      (out/tests must be built; about a minute)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
P="$(cd "$1" && pwd)"; BOTTLE="$2"
CX="${CX_APP:-/Applications/CrossOver.app}/Contents/SharedSupport/CrossOver"
B="$HOME/Library/Application Support/CrossOver/Bottles/$BOTTLE"; CONF="$B/cxbottle.conf"; APP=""
case "$BOTTLE" in */*.app) APP="$BOTTLE"; B="$APP/Contents/SharedSupport/prefix"; CONF="$APP/Contents/Info.plist" ;; esac
W="$(mktemp -d "${TMPDIR:-/tmp}/m4dx-package.XXXXXX")"
fails=0
ok() { if [ "$1" = 0 ]; then echo "PASS $2"; else echo "FAIL $2"; fails=$((fails + 1)); fi; }
wine() {
  local a n=0
  [ -n "$APP" ] || { WINEDEBUG=-all "$CX/bin/wine" --bottle "$BOTTLE" --no-gui --no-update --wait "$@" 2>&1 < /dev/null; return; }
  rm -f "$B/drive_c/m4dx-test.txt" # the launcher passes neither arguments nor output: a batch file does
  { printf '@echo off\r\n'; for a in "$@"; do [ $n = 0 ] && a="Z:$(printf '%s' "$a" | tr / '\\')"; n=1; printf '"%s" ' "$a"; done; printf '> C:\\m4dx-test.txt 2>&1\r\n'; } > "$B/drive_c/m4dx-test.bat"
  "$APP/Contents/MacOS/wineskinlauncher" WSS-installer "$B/drive_c/m4dx-test.bat" > /dev/null 2>&1 < /dev/null
  cat "$B/drive_c/m4dx-test.txt"; rm -f "$B/drive_c/m4dx-test.txt" "$B/drive_c/m4dx-test.bat"
}
state() { # everything `on` touches
  if [ -n "$APP" ]; then # user.reg without the time stamps and the order Wine gives it
    awk '/^\[/ { k = $1 } !/^#time/ && k ~ /DllOverrides|AppDefaults/ && /^["@]/ { print k, $0 }' "$B/user.reg" | sort > "$W/reg.$1"
  else for k in DllOverrides AppDefaults; do wine reg query "HKCU\Software\Wine\\$k" /s; done | tr -d '\r' > "$W/reg.$1"; fi
  (cat "$CONF"; ls -a "$B" "$B/drive_c/windows/system32"; md5 -q "$B"/drive_c/windows/system32/{d3d12,dxgi,d3d11,nvngx}.dll) > "$W/files.$1"
}
loads_bridge() { # PROGRAM: Sikarugir throws M4DX's log away, so look at what the running program has loaded
  local p i
  for i in $(seq 1 600); do
    for p in $(pgrep -f "tests.$1|m4dx-package.*$1" || true); do
      lsof -p "$p" 2>/dev/null | grep -q "Application Support/M4DX/current/x86_64-unix/m4dxbridge.so" && { touch "$W/bridge"; return; }
    done
    [ ! -e "$W/ran" ] || return
    sleep 0.05
  done
}
runs_m4dx() {
  if [ -n "$APP" ]; then
    rm -f "$W/bridge" "$W/ran"; loads_bridge "$(basename "$1")" &
    wine "$1" "Z:$ROOT/tests/sync" > "$W/run.txt"; touch "$W/ran"; wait
    [ -e "$W/bridge" ] && grep -q '^PASS' "$W/run.txt"; return
  fi
  wine "$1" "Z:$ROOT/tests/sync" > "$W/run.txt"; grep -q "^m4dx: pe .* unix " "$W/run.txt" && grep -q "Application Support/M4DX/current/x86_64-unix/libdxilconv" "$W/run.txt" && grep -q '^PASS' "$W/run.txt"
}
E1="$ROOT/out/tests/timestamptest.exe"; cp "$E1" "$W/other.exe"

"$P/m4dx" off "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "off refuses a bottle where M4DX isn't on"
state before
"$P/m4dx" on "$BOTTLE"; ok $? "on"
runs_m4dx "$E1"; ok $? "a D3D12 program runs on M4DX"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on refuses a second time"
"$P/m4dx" list > "$W/list"; grep -qxF "on    $BOTTLE" "$W/list"; ok $? "list shows it"
"$P/m4dx" off "$BOTTLE"; ok $? "off"
state after
cmp "$W/files.before" "$W/files.after" && cmp "$W/reg.before" "$W/reg.after"; ok $? "off leaves files, settings and registry as before"

"$P/m4dx" on "$BOTTLE" --game TimestampTest.exe; ok $? "on --game"
runs_m4dx "$E1"; ok $? "the game runs on M4DX"
runs_m4dx "$W/other.exe"; ok $((1 - $?)) "another program doesn't"
[ -z "$APP" ] || { [ -s "$W/run.txt" ]; ok $? "but it did run"; }
# A command stopped halfway: no `on` mark. `off` still puts everything back.
mv "$B/.m4dx/on" "$W/on"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on refuses after an interrupted change"
"$P/m4dx" off "$BOTTLE"; ok $? "off after an interrupted change"
state last
cmp "$W/files.before" "$W/files.last" && diff "$W/reg.before" "$W/reg.last"; ok $? "off --game leaves everything as before"

# The app's own choice of graphics layer (a bottle setting; in Sikarugir a switch) doesn't matter while M4DX is on.
if [ -n "$APP" ]; then plutil -replace D3DMETAL -bool YES "$CONF"
else sed -i '' 's/^\[EnvironmentVariables\]$/&\
"CX_GRAPHICS_BACKEND" = "d3dmetal"/' "$CONF"; fi
"$P/m4dx" on "$BOTTLE" && runs_m4dx "$E1"; ok $? "M4DX runs in a bottle set to D3DMetal"
# A package of another version updates the bottles that use M4DX.
cp -R "$P" "$W/new"; echo "$(cat "$P/VERSION")-new" > "$W/new/VERSION"; echo x > "$B/drive_c/windows/system32/d3d12.dll"
"$W/new/m4dx" update > "$W/update.txt" 2>&1
grep -q "updated '$(basename "$BOTTLE" .app)' to .*-new" "$W/update.txt" && runs_m4dx "$E1"; ok $? "update"
"$P/m4dx" update > /dev/null; "$P/m4dx" off "$BOTTLE"; ok $? "off after an update"
if [ -n "$APP" ]; then plutil -replace D3DMETAL -integer 0 "$CONF"; else sed -i '' '/^"CX_GRAPHICS_BACKEND" = "d3dmetal"$/d' "$CONF"; fi
# `on` that fails (a file that can't be replaced) undoes itself.
chmod a-w "$B/drive_c/windows/system32/dxgi.dll"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on reports a failure"
chmod u+w "$B/drive_c/windows/system32/dxgi.dll"
[ ! -d "$B/.m4dx" ]; ok $? "and undoes itself"
state end
cmp "$W/files.before" "$W/files.end" && diff "$W/reg.before" "$W/reg.end"; ok $? "a failed on leaves everything as before"
echo "$fails failed (logs in $W)"
[ "$fails" = 0 ]
