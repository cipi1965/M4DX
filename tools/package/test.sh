#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Tests the m4dx command of a package in a test bottle (never one you play in): on, off, one game only, and that
# `off` leaves the bottle as it was. Programs run through CrossOver's own bin/wine, without tools/run-in-bottle.sh.
# Usage: tools/package/test.sh PACKAGE_FOLDER BOTTLE      (out/tests must be built; about a minute)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
P="$(cd "$1" && pwd)"; BOTTLE="$2"
CX="${CX_APP:-/Applications/CrossOver.app}/Contents/SharedSupport/CrossOver"
B="$HOME/Library/Application Support/CrossOver/Bottles/$BOTTLE"
W="$(mktemp -d "${TMPDIR:-/tmp}/m4dx-package.XXXXXX")"
fails=0
ok() { if [ "$1" = 0 ]; then echo "PASS $2"; else echo "FAIL $2"; fails=$((fails + 1)); fi; }
wine() { WINEDEBUG=-all "$CX/bin/wine" --bottle "$BOTTLE" --no-gui --no-update --wait "$@" 2>&1 < /dev/null; }
state() { # everything `on` touches
  for k in DllOverrides AppDefaults; do wine reg query "HKCU\Software\Wine\\$k" /s; done | tr -d '\r' > "$W/reg.$1"
  (cat "$B/cxbottle.conf"; ls -a "$B" "$B/drive_c/windows/system32"; md5 -q "$B"/drive_c/windows/system32/{d3d12,dxgi,d3d11,nvngx}.dll) > "$W/files.$1"
}
runs_m4dx() { wine "$1" "Z:$ROOT/tests/sync" > "$W/run.txt"; grep -q "^m4dx: pe .* unix " "$W/run.txt" && grep -q "Application Support/M4DX/current/x86_64-unix/libdxilconv" "$W/run.txt" && grep -q '^PASS' "$W/run.txt"; }
E1="$ROOT/out/tests/timestamptest.exe"; cp "$E1" "$W/other.exe"

"$P/m4dx" off "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "off refuses a bottle where M4DX isn't on"
state before
"$P/m4dx" on "$BOTTLE"; ok $? "on"
runs_m4dx "$E1"; ok $? "a D3D12 program runs on M4DX"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on refuses a second time"
"$P/m4dx" list > "$W/list"; grep -q "^on    $BOTTLE\$" "$W/list"; ok $? "list shows it"
"$P/m4dx" off "$BOTTLE"; ok $? "off"
state after
cmp "$W/files.before" "$W/files.after" && cmp "$W/reg.before" "$W/reg.after"; ok $? "off leaves files, settings and registry as before"

"$P/m4dx" on "$BOTTLE" --game TimestampTest.exe; ok $? "on --game"
runs_m4dx "$E1"; ok $? "the game runs on M4DX"
runs_m4dx "$W/other.exe"; ok $((1 - $?)) "another program doesn't"
# A command stopped halfway: no `on` mark. `off` still puts everything back.
mv "$B/.m4dx/on" "$W/on"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on refuses after an interrupted change"
"$P/m4dx" off "$BOTTLE"; ok $? "off after an interrupted change"
state last
cmp "$W/files.before" "$W/files.last" && diff "$W/reg.before" "$W/reg.last"; ok $? "off --game leaves everything as before"

# CrossOver's own choice of graphics layer (its bottle setting) doesn't matter while M4DX is on.
sed -i '' 's/^\[EnvironmentVariables\]$/&\
"CX_GRAPHICS_BACKEND" = "d3dmetal"/' "$B/cxbottle.conf"
"$P/m4dx" on "$BOTTLE" && runs_m4dx "$E1"; ok $? "M4DX runs in a bottle set to D3DMetal"
# A package of another version updates the bottles that use M4DX.
cp -R "$P" "$W/new"; echo "$(cat "$P/VERSION")-new" > "$W/new/VERSION"; echo x > "$B/drive_c/windows/system32/d3d12.dll"
"$W/new/m4dx" update > "$W/update.txt" 2>&1
grep -q "updated '$BOTTLE' to .*-new" "$W/update.txt" && runs_m4dx "$E1"; ok $? "update"
"$P/m4dx" update > /dev/null; "$P/m4dx" off "$BOTTLE"; ok $? "off after an update"
sed -i '' '/^"CX_GRAPHICS_BACKEND" = "d3dmetal"$/d' "$B/cxbottle.conf"
# `on` that fails (a file that can't be replaced) undoes itself.
chmod a-w "$B/drive_c/windows/system32/dxgi.dll"
"$P/m4dx" on "$BOTTLE" > /dev/null 2>&1; ok $((1 - $?)) "on reports a failure"
chmod u+w "$B/drive_c/windows/system32/dxgi.dll"
[ ! -d "$B/.m4dx" ]; ok $? "and undoes itself"
state end
cmp "$W/files.before" "$W/files.end" && diff "$W/reg.before" "$W/reg.end"; ok $? "a failed on leaves everything as before"
echo "$fails failed (logs in $W)"
[ "$fails" = 0 ]
