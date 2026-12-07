#!/bin/zsh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Interleaved headless replay A/B for a shared Mac (built for the M2 Pro, works on any Mac): N rounds of every arm,
# rotated order (reversed on odd rounds), one gpu.lock hold per round, AC power required, no other replay running.
# Merged from the out/m3vm4/fix-*/ab.sh and fix-pfv/abba2.sh scripts (M5 Max session agents, 2026-12-07).
#
# usage: m2ab.sh -c CAPTURE -o OUTDIR [-r ROUNDS] [-f FIRST] [-t TIMEOUT_S] [-l LOCKDIR] [-x 'COMMON ARGS']
#                -a 'NAME BINARY [VAR=VAL ...] [-- REPLAY ARGS]' -a ...
#   -a      one arm: a name, an m4dx-replay binary, optional env assignments, optional extra replay args after --.
#           The first arm is the baseline for tools/replay/m2ab_agg.py.
#   -x      replay args for every arm (default: --no-images --uav-barriers)
#   -r/-f   rounds (default 6) / first round number (default 1, to continue a series)
#   -t      per-run timeout in seconds (default 300)
#   -l      lock directory (default $M4DX_GPU_LOCK or ~/Developer/M4DX/out/m3vm4/gpu.lock)
# Env for every arm (export before running): M4DX_MSC_PATH, M4DX_SHADER_CACHE, ...; M4DX_STATS=1 and
# M4DX_STATS_GPUFREQ=1 are set here, because the aggregator needs the GPU clock.
# Output: OUTDIR/<arm>-<round>/ (replay output), OUTDIR/<arm>-<round>.log, OUTDIR/runs.txt.
# Then: python3 tools/replay/m2ab_agg.py OUTDIR
#
# example (M4DX_GPU_EVENT off/on against main):
#   M4DX_MSC_PATH=$M3/msc-4.0b3/lib/libmetalirconverter.dylib tools/replay/m2ab.sh -c $M3/captures/hzd4 -o /tmp/ab \
#     -a "main $M3/fix-gpuevent/replay-main-98dcb4b" -a "off $M3/fix-gpuevent/replay-gpuevent M4DX_GPU_EVENT=0" \
#     -a "on $M3/fix-gpuevent/replay-gpuevent M4DX_GPU_EVENT=1"
export LC_ALL=C
CAP="" OUT="" ROUNDS=6 FIRST=1 TMO=300 LOCK=${M4DX_GPU_LOCK:-$HOME/Developer/M4DX/out/m3vm4/gpu.lock}
COMMON="--no-images --uav-barriers"
typeset -a SPECS
while getopts "c:o:r:f:t:l:x:a:h" opt; do
  case $opt in
    c) CAP=$OPTARG ;; o) OUT=$OPTARG ;; r) ROUNDS=$OPTARG ;; f) FIRST=$OPTARG ;; t) TMO=$OPTARG ;;
    l) LOCK=$OPTARG ;; x) COMMON=$OPTARG ;; a) SPECS+=("$OPTARG") ;;
    *) sed -n '3,23p' "$0"; exit 2 ;;
  esac
done
[ -n "$CAP" ] && [ -n "$OUT" ] && [ ${#SPECS} -ge 2 ] || { sed -n '3,23p' "$0"; exit 2; }
[ -e "$CAP" ] || { echo "no capture $CAP" >&2; exit 2; }

# Parse arms: name, binary, env words, replay args.
typeset -a NAMES; typeset -A BIN ENVS ARGS
for s in $SPECS; do
  w=(${(z)s}); n=$w[1]; b=$w[2]; e=(); x=(); seen=0
  for t in $w[3,-1]; do
    if [ $seen = 1 ]; then x+=($t); elif [ "$t" = -- ]; then seen=1; else e+=($t); fi
  done
  [ -n "${BIN[$n]}" ] && { echo "arm $n given twice" >&2; exit 2; }
  [ -x "$b" ] || { echo "arm $n: $b is not executable" >&2; exit 2; }
  for t in $e; do [[ $t == [A-Za-z_]*=* ]] || { echo "arm $n: '$t' is not VAR=VAL (replay args go after --)" >&2; exit 2; }; done
  NAMES+=($n); BIN[$n]=$b; ENVS[$n]="${e[*]}"; ARGS[$n]="${x[*]}"
done
export M4DX_STATS=1 M4DX_STATS_GPUFREQ=1
mkdir -p "$OUT" || exit 2
{ echo "# m2ab $(date '+%F %T') $(sysctl -n machdep.cpu.brand_string) macOS $(sw_vers -productVersion)"
  echo "# capture $CAP common '$COMMON'"
  for n in $NAMES; do echo "# arm $n: ${BIN[$n]} env '${ENVS[$n]}' args '${ARGS[$n]}'"; done; } >> "$OUT/runs.txt"

on_ac() { pmset -g batt | head -1 | grep -q 'AC Power'; }
replays() { pgrep -f '^[^ ]*(m4dx-replay|/replay-[A-Za-z0-9_.-]+) ' | wc -l | tr -d ' '; }
HELD=0
release() { [ $HELD = 1 ] && rm -rf "$LOCK"; HELD=0; }
trap 'release; exit 130' INT TERM
trap release EXIT

na=${#NAMES}
for ((r = FIRST; r < FIRST + ROUNDS; r++)); do
  order=(); for ((i = 0; i < na; i++)); do order+=($NAMES[$(( (i + r) % na + 1 ))]); done
  (( r % 2 )) && order=(${(Oa)order})
  until on_ac; do echo "round $r: waiting for AC" >&2; sleep 60; done
  until mkdir "$LOCK" 2>/dev/null; do sleep 30; done
  HELD=1; echo "m2ab $OUT round $r pid $$ $(date)" > "$LOCK/owner"
  for a in $order; do
    on_ac || { echo "round $r: lost AC, stop" | tee -a "$OUT/runs.txt" >&2; exit 3; }
    [ "$(replays)" = 0 ] || { echo "round $r: another replay is running, stop" | tee -a "$OUT/runs.txt" >&2; exit 5; }
    o=$OUT/$a-$r; t0=$(date +%s)
    env ${=ENVS[$a]} perl -e 'alarm shift; exec @ARGV' "$TMO" "${BIN[$a]}" "$CAP" "$o" ${=COMMON} ${=ARGS[$a]} > "$o.log" 2>&1
    rc=$?
    echo "round $r $a rc=$rc $(( $(date +%s) - t0 ))s $(date +%T)" | tee -a "$OUT/runs.txt"
    while [ "$(replays)" != 0 ]; do sleep 1; done
  done
  release
  sleep 5
done
