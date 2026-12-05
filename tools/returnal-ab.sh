#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Usage: tools/returnal-ab.sh LABEL=base LABEL=VAR=val,VAR2=val ...  (interleave the specs yourself, e.g. new old old new)
# Needs keysafe (swiftc -O -o ~/Developer/toolchains/keysafe tools/popcheck/keysafe.swift) and the build installed
# with tools/returnal.sh install. Holds Space on the title to reach gameplay, then reports 60 s medians.
# Returnal A/B: each arg is a label=ENV list (comma-separated VAR=val, or "base"). Measures median HUD GPU ms over 60 s of gameplay.
W="$(cd "$(dirname "$0")/.." && pwd)"; L="${M4DX_RET_LOG:-$W/out/returnal.log}"
for spec in "$@"; do
  label=${spec%%=*}; envs=${spec#*=}; extra=(); [ "$envs" != base ] && IFS=, read -ra extra <<<"$envs"
  M4DX_RET_TIMEOUT=400 $W/tools/returnal.sh launch MTL_HUD_ENABLED=1 MTL_HUD_LOG_ENABLED=1 "${extra[@]}" >/dev/null
  sleep 20; P=""; for i in $(seq 60); do P=$(pgrep -f 'Returnal-Win64-Shipping' | head -1); [ -n "$P" ] && break; sleep 2; done
  until [ "$(grep -c metal-HUD $L)" -gt 60 ]; do sleep 3; done
  osascript -e "tell application \"System Events\" to set frontmost of (first process whose unix id is $P) to true" >/dev/null 2>&1; sleep 2
  KS_FRONT_ONLY=1 ~/Developer/toolchains/keysafe $P 49 5000 1 >/dev/null 2>&1
  sleep 75; n0=$(grep -c metal-HUD $L); sleep 60
  med=$(grep metal-HUD $L | tail -n +$n0 | awk -F'metal-HUD: ' '{print $2}' | awk -F, '{for(i=5;i<=NF;i+=2)print $i}' | sort -n | awk '{a[NR]=$1}END{print a[int(NR/2)+1]}')
  fps=$(grep metal-HUD $L | tail -n +$n0 | awk -F'metal-HUD: ' '{print $2}' | awk -F, '{for(i=4;i<=NF;i+=2)print $i}' | sort -n | awk '{a[NR]=$1}END{print 1000/a[int(NR/2)+1]}')
  echo "$(date +%T) $label gpu_median_ms=$med fps_median=$fps"
  $W/tools/returnal.sh kill >/dev/null 2>&1; sleep 5
done
