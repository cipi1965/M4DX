#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Usage: tools/returnal-ab.sh LABEL=base LABEL=VAR=val,VAR2=val ...  (interleave the specs yourself, e.g. new old old new)
# Needs keysafe (swiftc -O -o ~/Developer/toolchains/keysafe tools/popcheck/keysafe.swift) and the build installed
# with tools/returnal.sh install. Holds Space on the title to reach gameplay, then reports 60 s medians.
# M4DX_RET_OUT=<dir>: also write <dir>/<label>-<n>.stats per run (the M4DX_STATS windows of the 60 s measured,
# so M4DX_STATS=1 is set) for tools/popcheck/gate.py, and <label>-<n>.void when gameplay was never reached.
# Returnal A/B: each arg is a label=ENV list (comma-separated VAR=val, or "base"). Measures median HUD GPU ms over 60 s of gameplay.
W="$(cd "$(dirname "$0")/.." && pwd)"; L="${M4DX_RET_LOG:-$W/out/returnal.log}"
OUT="${M4DX_RET_OUT:-}"; [ -n "$OUT" ] && mkdir -p "$OUT"; run=0
for spec in "$@"; do
  label=${spec%%=*}; envs=${spec#*=}; extra=(); [ "$envs" != base ] && IFS=, read -ra extra <<<"$envs"
  run=$((run+1)); [ -n "$OUT" ] && extra+=(M4DX_STATS=1)
  M4DX_RET_TIMEOUT=400 $W/tools/returnal.sh launch MTL_HUD_ENABLED=1 MTL_HUD_LOG_ENABLED=1 "${extra[@]}" >/dev/null
  sleep 20; P=""; for i in $(seq 60); do P=$(pgrep -f 'Returnal-Win64-Shipping' | head -1); [ -n "$P" ] && break; sleep 2; done
  # The game sometimes never starts (Steam/launch hang): give up after 180 s, mark the run void, retry is up to the caller.
  started=0; for i in $(seq 60); do [ "$(grep -c metal-HUD $L)" -gt 60 ] && { started=1; break; }; sleep 3; done
  if [ $started = 0 ]; then
    echo "$(date +%T) $label VOID (game never started)"; [ -n "$OUT" ] && touch "$OUT/$label-$run.void"
    $W/tools/returnal.sh kill >/dev/null 2>&1; sleep 5; continue
  fi
  osascript -e "tell application \"System Events\" to set frontmost of (first process whose unix id is $P) to true" >/dev/null 2>&1; sleep 2
  KS_FRONT_ONLY=1 ~/Developer/toolchains/keysafe $P 49 5000 1 >/dev/null 2>&1
  # Wait for gameplay (GPU time per frame above M4DX_RET_GAMEPLAY_MS, default 15; title/loading are lighter),
  # at most 300 s: a cold shader cache can make the first load much slower. Then 20 s to settle.
  ok=0
  for i in $(seq 100); do
    g=$(grep metal-HUD $L | tail -1 | awk -F'metal-HUD: ' '{print $2}' | awk -F, '{s=0;n=0;for(i=5;i<=NF;i+=2){s+=$i;n++}; if(n) printf "%d", s/n}')
    [ "${g:-0}" -ge "${M4DX_RET_GAMEPLAY_MS:-15}" ] && { ok=1; break; }; sleep 3
  done
  sleep 20; n0=$(grep -c metal-HUD $L); s0=$(wc -l <$L); sleep 60
  if [ -n "$OUT" ]; then
    f="$OUT/$label-$run"; tail -n +$((s0+1)) $L | grep 'm4dx stats:' >"$f.stats" || true
    [ $ok = 1 ] || touch "$f.void"
  fi
  med=$(grep metal-HUD $L | tail -n +$n0 | awk -F'metal-HUD: ' '{print $2}' | awk -F, '{for(i=5;i<=NF;i+=2)print $i}' | sort -n | awk '{a[NR]=$1}END{print a[int(NR/2)+1]}')
  fps=$(grep metal-HUD $L | tail -n +$n0 | awk -F'metal-HUD: ' '{print $2}' | awk -F, '{for(i=4;i<=NF;i+=2)print $i}' | sort -n | awk '{a[NR]=$1}END{print 1000/a[int(NR/2)+1]}')
  echo "$(date +%T) $label gpu_median_ms=$med fps_median=$fps$([ $ok = 1 ] || echo ' VOID (no gameplay)')"
  $W/tools/returnal.sh kill >/dev/null 2>&1; sleep 5
done
