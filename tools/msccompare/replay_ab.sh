#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# MSC 4.0b3 vs MSC 3.0 under the same M4DX build (research/msc3_vs_msc4.md): replays a capture with each converter
# (M4DX_MSC_PATH), each with its own fresh shader cache, one image run per arm (also the cold-cache warm-up),
# compare.py on the images, then ABBA timing rounds (--no-images, M4DX_STATS=1 M4DX_STATS_GPUFREQ=1) and
# tools/msccompare/agg.py: GPU busy ms, GPU MHz and Mcycles/frame per arm.
#
# MSC 3.0 rejects some shaders that 4.0b3 converts (HZD: SRVs declared in a space the root signature doesn't cover),
# so their pipelines don't exist in the msc3 arm and its draws are lost. The image runs dump both arms' conversions
# (M4DX_MSC_DUMP); the shaders only msc4 converted go to skip.txt, and every timing run of both arms drops the
# draws and dispatches using them (M4DX_SKIP_SHADERS), so both arms do the same work. A third arm, msc4full
# (msc4 without the skip), shows how much GPU time the skipped draws are.
#
# Usage: tools/msccompare/replay_ab.sh <capture dir> <out dir> [rounds (default 6)]
# Run it from the worktree whose build you test (it uses that worktree's m4dx-replay unless BIN is set).
# Environment:
#   MSC4, MSC3      the two MSC lib dirs (default ~/Developer/toolchains/msc-4.0b3/lib and msc-3.0/lib)
#   BIN             m4dx-replay binary (default: this tree's x86_64 release build)
#   TIMEOUT_IMG     seconds for an image/warm-up run (default 900: the first run converts every shader)
#   TIMEOUT_RUN     seconds for a timing run (default 300)
#   GPU_LOCK        a lock directory taken with mkdir around every replay (M5 Max agents: $S/opt/gpu.lock)
#   QUIET_LOCK      wait while this path exists before each replay (M5 Max agents: $S/opt/quiet.lock)
#   REQUIRE_AC=1    wait until pmset reports AC power before each replay
#   EXTRA_ENV       extra VAR=val words for every replay (e.g. "M4DX_ENCODE_ASYNC=0")
#   PYTHON          python3 with numpy, for compare.py (default python3)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CAP="${1:?usage: replay_ab.sh <capture dir> <out dir> [rounds]}"
OUT="${2:?usage: replay_ab.sh <capture dir> <out dir> [rounds]}"
ROUNDS="${3:-6}"
MSC4="${MSC4:-$HOME/Developer/toolchains/msc-4.0b3/lib}"
MSC3="${MSC3:-$HOME/Developer/toolchains/msc-3.0/lib}"
BIN="${BIN:-$ROOT/src/unix/target/x86_64-apple-darwin/release/m4dx-replay}"
TIMEOUT_IMG="${TIMEOUT_IMG:-900}"
TIMEOUT_RUN="${TIMEOUT_RUN:-300}"
EXTRA_ENV="${EXTRA_ENV:-}"

die() { echo "replay_ab: $*" >&2; exit 1; }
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
{ echo "commit $(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null)"; echo "bin $BIN"; echo "capture $CAP"
  echo "msc4 $MSC4"; echo "msc3 $MSC3"; echo "extra_env $EXTRA_ENV"; echo "rounds $ROUNDS"; } >> "$OUT/machine.txt"
cat "$OUT/machine.txt"

# A replay process is one whose executable is a replay binary (not a shell whose command line mentions one).
replays() { pgrep -f '^[^ ]*(m4dx-replay|/replay-[A-Za-z0-9_.-]+) ' | wc -l | tr -d ' '; }
vkd3d() { pgrep -f 'd3d12.exe|run-vkd3d' | wc -l | tr -d ' '; }

wait_ok() {
    while :; do
        if [ -n "${QUIET_LOCK:-}" ] && [ -e "$QUIET_LOCK" ]; then sleep 60; continue; fi
        if [ "${REQUIRE_AC:-0}" = 1 ] && ! pmset -g batt | head -1 | grep -q "AC Power"; then sleep 60; continue; fi
        [ "$(vkd3d)" = 0 ] || { sleep 30; continue; }
        break
    done
}
HELD=0
lock() {
    [ -n "${GPU_LOCK:-}" ] || return 0
    until mkdir "$GPU_LOCK" 2>/dev/null; do sleep 10; done
    HELD=1; echo msccompare > "$GPU_LOCK/owner"
}
# Only a lock this script took (never another session's).
unlock() { if [ "$HELD" = 1 ]; then rm -rf "$GPU_LOCK"; HELD=0; fi; return 0; }
trap unlock EXIT INT TERM

# run <arm> <run name> [VAR=val...] <command...>: one replay, alone on the GPU.
run() {
    local arm="$1" name="$2"; shift 2
    local conv; case "$arm" in msc3*) conv=msc3 ;; *) conv=msc4 ;; esac
    local msc; [ "$conv" = msc3 ] && msc="$MSC3" || msc="$MSC4"
    local o="$OUT/$name"
    rm -rf "$o"
    if [ "$(replays)" != 0 ]; then echo "$name: another replay is running, abort" >&2; unlock; exit 3; fi
    # One shader cache per converter.
    # shellcheck disable=SC2086
    env M4DX_MSC_PATH="$msc" M4DX_SHADER_CACHE="$OUT/cache-$conv" $EXTRA_ENV "$@" > "$o.log" 2>&1
    local rc=$?
    while [ "$(replays)" != 0 ]; do sleep 1; done
    # The arm must have loaded the converter it names (msc.rs logs M4DX_MSC_PATH loads once).
    grep -qF "m4dx: MSC from M4DX_MSC_PATH: $msc/libmetalirconverter.dylib" "$o.log" || { echo "$name: converter not confirmed in $o.log" >&2; rc=97; }
    if grep -qE "fence value never reached|GPU fault|command buffer.*error|MSC error" "$o.log"; then
        echo "$name: errors in log (grep 'fence value never reached|GPU fault|MSC error' $o.log)" >&2
    fi
    echo "$name rc=$rc vkd3d=$(vkd3d)" >> "$OUT/runs.txt"
    return $rc
}

# 1. Fresh caches; image runs (cold: every shader converted by this arm's MSC) with conversion dumps.
rm -rf "$OUT/cache-msc4" "$OUT/cache-msc3" "$OUT"/*-img.dump
for arm in msc4 msc3; do
    wait_ok; lock
    run "$arm" "$arm-img" M4DX_MSC_DUMP="$OUT/$arm-img.dump" timeout -s KILL "$TIMEOUT_IMG" "$BIN" "$CAP" "$OUT/$arm-img" --uav-barriers
    rc=$?
    unlock
    [ $rc = 0 ] || die "$arm image run failed (rc=$rc), see $OUT/$arm-img.log"
done
# Shaders of which MSC 3 didn't convert some variant (hash,variant) that msc4 did: skipped in both arms' timing runs.
keys() { tail -n +2 "$1/shaders.csv" | cut -d, -f1,2 | sort -u; }
comm -23 <(keys "$OUT/msc4-img.dump") <(keys "$OUT/msc3-img.dump") | cut -d, -f1 | sort -u > "$OUT/skip.txt"
comm -13 <(keys "$OUT/msc4-img.dump") <(keys "$OUT/msc3-img.dump") | cut -d, -f1 | sort -u > "$OUT/only-msc3.txt"
SKIP="$(paste -sd, "$OUT/skip.txt")"
echo "shaders converted by msc4 only (skipped in timing runs): $(wc -l < "$OUT/skip.txt" | tr -d ' '); by msc3 only: $(wc -l < "$OUT/only-msc3.txt" | tr -d ' ')"
grep -h "MSC error" "$OUT/msc3-img.log" | sed -E 's/[0-9a-f]{16}/H/g' | sort | uniq -c | sort -rn | head -5
ARMS="msc4 msc3"
if [ -n "$SKIP" ]; then
    ARMS="msc4 msc3 msc4full"
    # The images to compare: msc4 with the same draws dropped as msc3 lost.
    wait_ok; lock
    run msc4 msc4skip-img M4DX_SKIP_SHADERS="$SKIP" timeout -s KILL "$TIMEOUT_IMG" "$BIN" "$CAP" "$OUT/msc4skip-img" --uav-barriers
    rc=$?
    unlock
    [ $rc = 0 ] || die "msc4skip image run failed (rc=$rc)"
    BASEIMG="$OUT/msc4skip-img"
else
    BASEIMG="$OUT/msc4-img"
fi
"${PYTHON:-python3}" "$ROOT/tools/replay/compare.py" "$BASEIMG" "$OUT/msc3-img" > "$OUT/compare.txt" 2>&1
rc=$?
echo "compare.py $(basename "$BASEIMG") msc3-img: exit $rc (see $OUT/compare.txt; GPU times of image runs are not timing)"
tail -5 "$OUT/compare.txt"

# 2. Rotated timing rounds (order reversed every other round), all arms of a round under one lock hold.
for r in $(seq 0 $((ROUNDS - 1))); do
    set -- $ARMS
    n=$#
    order=""
    for i in $(seq 0 $((n - 1))); do
        idx=$(( (i + r / 2) % n + 1 ))
        order="$order ${!idx}"
    done
    if [ $((r % 2)) = 1 ]; then order="$(echo $order | tr ' ' '\n' | tail -r | tr '\n' ' ')"; fi
    wait_ok; lock
    for arm in $order; do
        skipenv="M4DX_SKIP_SHADERS=$SKIP"
        [ "$arm" = msc4full ] && skipenv="M4DX_SKIP_SHADERS="
        run "$arm" "$arm-r$r" "$skipenv" M4DX_STATS=1 M4DX_STATS_GPUFREQ=1 \
            timeout -s KILL "$TIMEOUT_RUN" "$BIN" "$CAP" "$OUT/$arm-r$r" --uav-barriers --no-images
    done
    unlock
    sleep 2
done

python3 "$ROOT/tools/msccompare/agg.py" "$OUT" | tee "$OUT/result.txt"
