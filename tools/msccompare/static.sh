#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Per-shader static comparison of MSC 4.0b3 vs MSC 3.0 (research/msc3_vs_msc4.md). One replay per converter with
# M4DX_MSC_DUMP (every converted shader of the frames' pipelines, with the real root signatures and options, and
# for compute pipelines Metal's maxTotalThreadsPerThreadgroup / threadExecutionWidth /
# staticThreadgroupMemoryLength on this GPU) and M4DX_PSO_ARCHIVE (one MTLBinaryArchive per pipeline: the
# compiled GPU binary for this GPU), then static.py joins the two and writes CSVs and a summary.
# No GPU timing: one replay at a time, but the clock doesn't matter.
#
# Usage: tools/msccompare/static.sh <capture dir> <out dir>
# Environment: MSC4, MSC3, BIN, GPU_LOCK, QUIET_LOCK, REQUIRE_AC, EXTRA_ENV as in replay_ab.sh;
#   TOP (default 40): shaders in the ranked summary;
#   PSO_BENCH=<threads> creates every pipeline of the capture (m4dx-replay --pso-bench) instead of only the
#   ones the 60 frames use (HZD: ~25k pipelines; slow, minutes per arm).
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CAP="${1:?usage: static.sh <capture dir> <out dir>}"
OUT="${2:?usage: static.sh <capture dir> <out dir>}"
MSC4="${MSC4:-$HOME/Developer/toolchains/msc-4.0b3/lib}"
MSC3="${MSC3:-$HOME/Developer/toolchains/msc-3.0/lib}"
BIN="${BIN:-$ROOT/src/unix/target/x86_64-apple-darwin/release/m4dx-replay}"
EXTRA_ENV="${EXTRA_ENV:-}"

die() { echo "static: $*" >&2; exit 1; }
[ -x "$BIN" ] || die "no m4dx-replay at $BIN (tools/build.sh)"
[ -f "$CAP/capture.bin" ] || die "no capture at $CAP"
for d in "$MSC4" "$MSC3"; do [ -f "$d/libmetalirconverter.dylib" ] || die "no libmetalirconverter.dylib in $d"; done
MSC4="$(cd "$MSC4" && pwd)"; MSC3="$(cd "$MSC3" && pwd)"
# Only Apple's standalone MSC releases, never a converter bundled with D3DMetal/GPTK (CLAUDE.md).
case "$MSC4$MSC3" in *D3DMetal*|*GPTK*|*"Game Porting"*|*CrossOver.app*) die "use the standalone MSC installs, not a bundled converter" ;; esac
command -v timeout >/dev/null || die "needs timeout (coreutils)"
mkdir -p "$OUT" || die "cannot create $OUT"
OUT="$(cd "$OUT" && pwd)"
"$ROOT/tools/msccompare/machine.sh" > "$OUT/machine.txt"
echo "commit $(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null)" >> "$OUT/machine.txt"
cat "$OUT/machine.txt"

replays() { pgrep -f '^[^ ]*(m4dx-replay|/replay-[A-Za-z0-9_.-]+) ' | wc -l | tr -d ' '; }
wait_ok() {
    while :; do
        if [ -n "${QUIET_LOCK:-}" ] && [ -e "$QUIET_LOCK" ]; then sleep 60; continue; fi
        if [ "${REQUIRE_AC:-0}" = 1 ] && ! pmset -g batt | head -1 | grep -q "AC Power"; then sleep 60; continue; fi
        break
    done
}
HELD=0
lock() { [ -n "${GPU_LOCK:-}" ] || return 0; until mkdir "$GPU_LOCK" 2>/dev/null; do sleep 10; done; HELD=1; echo msccompare > "$GPU_LOCK/owner"; }
# Only a lock this script took (never another session's).
unlock() { if [ "$HELD" = 1 ]; then rm -rf "$GPU_LOCK"; HELD=0; fi; return 0; }
trap unlock EXIT INT TERM

for arm in msc4 msc3; do
    [ "$arm" = msc3 ] && msc="$MSC3" || msc="$MSC4"
    o="$OUT/$arm"
    rm -rf "$o"; mkdir -p "$o"
    if [ -n "${PSO_BENCH:-}" ]; then args="--pso-bench $PSO_BENCH"; else args="--uav-barriers --no-images"; fi
    wait_ok; lock
    [ "$(replays)" = 0 ] || { unlock; die "another replay is running"; }
    # Fresh shader cache (every shader goes through this arm's MSC), no stage memo, archives in a fresh dir.
    # shellcheck disable=SC2086
    env M4DX_MSC_PATH="$msc" M4DX_SHADER_CACHE="$o/cache" M4DX_MSC_DUMP="$o/dump" M4DX_PSO_ARCHIVE="$o/archive" $EXTRA_ENV \
        timeout -s KILL 1800 "$BIN" "$CAP" "$o/replay" $args > "$o/replay.log" 2>&1
    rc=$?
    while [ "$(replays)" != 0 ]; do sleep 1; done
    unlock
    grep -qF "m4dx: MSC from M4DX_MSC_PATH: $msc/libmetalirconverter.dylib" "$o/replay.log" || die "$arm: converter not confirmed in $o/replay.log"
    [ $rc = 0 ] || die "$arm: replay failed (rc=$rc), see $o/replay.log"
    echo "$arm: $(($(wc -l < "$o/dump/shaders.csv") - 1)) shaders, $(($(wc -l < "$o/dump/pipelines.csv") - 1)) pipelines"
done

python3 "$ROOT/tools/msccompare/static.py" "$OUT/msc4" "$OUT/msc3" --out "$OUT" --top "${TOP:-40}" \
    --perpass "$ROOT/bench/results/pc-rx6700xt-ridegrass-perpass.csv" | tee "$OUT/static.txt"
