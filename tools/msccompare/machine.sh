#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Prints the machine line every measurement records: "<chip> <n>-core GPU, macOS <version>, CrossOver <version>".
chip="$(sysctl -n machdep.cpu.brand_string 2>/dev/null | sed 's/^Apple //')"
cores="$(system_profiler SPDisplaysDataType 2>/dev/null | awk -F': ' '/Total Number of Cores/ {print $2; exit}')"
os="$(sw_vers -productVersion 2>/dev/null)"
cx=""
for app in "${CX_APP:-/Applications/CrossOver.app}"; do
    [ -f "$app/Contents/Info.plist" ] && cx="$(defaults read "$app/Contents/Info" CFBundleShortVersionString 2>/dev/null)"
done
echo "machine ${chip:-unknown} ${cores:-?}-core GPU, macOS ${os:-?}, CrossOver ${cx:-not installed}"
