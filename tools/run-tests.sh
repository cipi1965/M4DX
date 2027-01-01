#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Runs every layer test in the test bottle and the unix-side cargo tests; prints one line per
# test and exits non-zero if any failed. Build and install first:
#   tools/build.sh && tools/install-bottle.sh && tools/run-tests.sh
# Another bottle: M4DX_BOTTLE=<name>. Another CrossOver: CX_APP=/Applications/<name>.app or CX_ROOT (and
# CX_BOTTLE_PATH), see tools/cx-env.sh; on an arm64 Wine build with tools/build.sh arm64, and the unix-side
# cargo tests and the dxilconv check follow that architecture.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/cx-env.sh"
case "$M4DX_WINE_HOST" in
  aarch64) RUST_TARGET=aarch64-apple-darwin; DXILCONV_ARCH=arm64 ;;
  *) RUST_TARGET=x86_64-apple-darwin; DXILCONV_ARCH=x86_64 ;;
esac
# The libdxilconv dxilconv.rs loads: M4DX_DXILCONV_PATH (file or directory), the copy tools/build.sh staged
# next to m4dxbridge.so, or the toolchain path.
DXILCONV_LIB="$ROOT/out/$M4DX_WINE_HOST-unix/libdxilconv.dylib"
[ -f "$DXILCONV_LIB" ] || DXILCONV_LIB="$HOME/Developer/toolchains/dxilconv-$DXILCONV_ARCH"
DXILCONV_LIB="${M4DX_DXILCONV_PATH:-$DXILCONV_LIB}"
[ -d "$DXILCONV_LIB" ] && DXILCONV_LIB="$DXILCONV_LIB/libdxilconv.dylib"
RUN="$ROOT/tools/run-in-bottle.sh"
T="$ROOT/out/tests"
fail=0
check() { # name, command...
  name="$1"; shift
  out="$(timeout 120 "$@" 2>&1)"; st=$?
  if [ $st -eq 0 ] && printf '%s\n' "$out" | grep -q PASS; then
    echo "PASS  $name"
  else
    echo "FAIL  $name (exit $st)"; printf '%s\n' "$out" | grep -v fixme | tail -8 | sed 's/^/      /'; fail=1
  fi
}
check bridgeprobe   sh -c "\"$RUN\" \"$T/bridgeprobe.exe\" && echo PASS"
check cleartest     "$RUN" "$T/cleartest.exe"
check rootsigtest   "$RUN" "$T/rootsigtest.exe" "Z:$ROOT/tests/rootsig/rs_1_1.rts0"
check triangletest  "$RUN" "$T/triangletest.exe" "Z:$ROOT/tests/triangle"
[ -f "$DXILCONV_LIB" ] && check triangle-dxbc  "$RUN" "$T/triangletest.exe" "Z:$ROOT/tests/triangle" d3dcompile
check quadtest      "$RUN" "$T/quadtest.exe" "Z:$ROOT/tests/quad"
check computetest   "$RUN" "$T/computetest.exe" "Z:$ROOT/tests/compute"
# Out-of-bounds raw/structured loads, stores and atomics (D3D12 robust buffer access: MSC's start check plus the
# RAW_BOUNDS DXIL rewrite in libdxilconv), with the default `lite` form (structured accesses left to MSC's start check,
# straddling structured stores dropped whole) and M4DX_RAW_BOUNDS=full (per-component structured checks, as before).
if [ -f "$DXILCONV_LIB" ]; then
  check rawboundstest      "$RUN" "$T/rawboundstest.exe" "Z:$ROOT/tests/rawbounds"
  check rawboundstest-full env M4DX_RAW_BOUNDS=full "$RUN" "$T/rawboundstest.exe" "Z:$ROOT/tests/rawbounds"
fi
check synctest      "$RUN" "$T/synctest.exe" "Z:$ROOT/tests/sync"
check copysynctest  "$RUN" "$T/copysynctest.exe" "Z:$ROOT/tests/sync"
check rrnarrowtest   "$RUN" "$T/rrnarrowtest.exe" "Z:$ROOT/tests/sync"
check rrnarrowtest-keepl env M4DX_PASS_KEEP=l "$RUN" "$T/rrnarrowtest.exe" "Z:$ROOT/tests/sync"
# Stripped SM 5.0 DXBC (no RDEF, as Unreal Engine 4 ships it), compiled at run time: the vertex-side reads
# resolved from the declarations (M4DX_DXBC_BINDINGS=2, the default) or not (=0); the read of T in a VS or in an emulated GS.
if [ -f "$DXILCONV_LIB" ]; then
  for db in 0 2; do
    check "rrnarrowtest-dxbc-db$db" env M4DX_DXBC_BINDINGS=$db "$RUN" "$T/rrnarrowtest.exe" "Z:$ROOT/tests/sync" dxbc
    check "rrnarrowtest-dxbc-gs-db$db" env M4DX_DXBC_BINDINGS=$db "$RUN" "$T/rrnarrowtest.exe" "Z:$ROOT/tests/sync" dxbc-gs
  done
  check rrnarrowtest-dxbc-keepl-db2 env M4DX_DXBC_BINDINGS=2 M4DX_PASS_KEEP=l "$RUN" "$T/rrnarrowtest.exe" "Z:$ROOT/tests/sync" dxbc
fi
# M4DX_PASS_KEEP=1 (both rules) is the default since 2026-12-12; the `-keepl` checks run the list rule alone (`l`, the
# default before), `-nokeep` neither.
# UAV barriers between draws of one render pass, cross-pixel: without M4DX_INPASS_SPLIT=1 scenario E (write
# after read in a pass continued from the previous list) fails, so the default run leaves it out.
check inpasstest    "$RUN" "$T/inpasstest.exe" "Z:$ROOT/tests/sync" 64 ABCDFG
check inpasstest-split env M4DX_INPASS_SPLIT=1 "$RUN" "$T/inpasstest.exe" "Z:$ROOT/tests/sync"
check inpasstest-keepl env M4DX_PASS_KEEP=l "$RUN" "$T/inpasstest.exe" "Z:$ROOT/tests/sync" 64 ABCDFG
check inpasstest-nokeep env M4DX_PASS_KEEP=0 "$RUN" "$T/inpasstest.exe" "Z:$ROOT/tests/sync" 64 ABCDFG
check dispatchordertest "$RUN" "$T/dispatchordertest.exe" "Z:$ROOT/tests/sync"
# DIRECT + COMPUTE queues ordered by Signal/Wait both ways, with per-frame fences released while queue Waits on them
# are pending (UE4 async compute): with the fences' own GPU event waits and with M4DX_GPU_EVENT=0 (shared events only).
check asynccomputetest "$RUN" "$T/asynccomputetest.exe" "Z:$ROOT/tests/sync"
check asynccomputetest-nogpuevent env M4DX_GPU_EVENT=0 "$RUN" "$T/asynccomputetest.exe" "Z:$ROOT/tests/sync"
# M4DX_GPU_EVENT: a Signal followed on its queue by a Wait the app satisfies only after seeing that Signal (Metal 4 holds
# back the feedback of commits before a pending queue wait; main faulted it: 4 s per round, stale reads).
check waitfeedbacktest "$RUN" "$T/waitfeedbacktest.exe" "Z:$ROOT/tests/sync" 8
check waitfeedbacktest-nogpuevent env M4DX_GPU_EVENT=0 "$RUN" "$T/waitfeedbacktest.exe" "Z:$ROOT/tests/sync" 8
# Queue Waits still open when later work comes: no stall, and one queue's copies stay in order across them (research/queue_stall.md).
check waitordertest "$RUN" "$T/waitordertest.exe"
check waitordertest-nogpuevent env M4DX_GPU_EVENT=0 "$RUN" "$T/waitordertest.exe"
# DIRECT + COMPUTE queues ordered by Signal/Wait both ways every frame (UE4 async compute; fences kept: the fence-release
# case is a separate fix), with the fences' GPU event waits and with M4DX_GPU_EVENT=0 (shared events only).
check asynccomputetest-keep "$RUN" "$T/asynccomputetest.exe" "Z:$ROOT/tests/sync" 48 keep
check asynccomputetest-keep-nogpuevent env M4DX_GPU_EVENT=0 "$RUN" "$T/asynccomputetest.exe" "Z:$ROOT/tests/sync" 48 keep
# UE4 4.25's async translucency-lighting-volume clear: COMPUTE clears 3D UAV textures, DIRECT draws into them through a
# slice-routing GS (SM 5.0 DXBC compiled at run time); persistent fences, and pooled ones signalled by both queues.
if [ -f "$DXILCONV_LIB" ]; then
  check tlvasynctest "$RUN" "$T/tlvasynctest.exe" 32
  check tlvasynctest-pool "$RUN" "$T/tlvasynctest.exe" 32 pool heavy
fi
# M4DX_BARRIER_RELAX (default on since 2026-12-11; q: queue barriers an open compute encoder already took, c: encoder
# barriers between independent copies, f: render-target order already covered by a later pass's barriers): the
# default runs above cover it; these run the sync tests with it off (=0), the old encoding.
for t in synctest copysynctest rrnarrowtest dispatchordertest readbacktest; do
  check "$t-norelax" env M4DX_BARRIER_RELAX=0 "$RUN" "$T/$t.exe" "Z:$ROOT/tests/sync"
done
check computetest-norelax env M4DX_BARRIER_RELAX=0 "$RUN" "$T/computetest.exe" "Z:$ROOT/tests/compute"
check depthtest-norelax env M4DX_BARRIER_RELAX=0 "$RUN" "$T/depthtest.exe" "Z:$ROOT/tests/triangle"
check bctest-norelax env M4DX_BARRIER_RELAX=0 "$RUN" "$T/bctest.exe" "Z:$ROOT/tests/bc"
check gathertest-norelax env M4DX_BARRIER_RELAX=0 "$RUN" "$T/gathertest.exe" "Z:$ROOT/tests/gather"
check dispatchordertest-overlap env M4DX_DISPATCH_OVERLAP=1 "$RUN" "$T/dispatchordertest.exe" "Z:$ROOT/tests/sync"
# DXGI outputs, 0x0 swapchains, windowed ResizeTarget and fullscreen state (#289, #296); fs covers the screen ~1 s.
check windowtest     "$RUN" "$T/windowtest.exe" caption
check windowtest-popup "$RUN" "$T/windowtest.exe" popup
check windowtest-fs  "$RUN" "$T/windowtest.exe" caption fs
# HDR output (M4DX_HDR, opt-in, research/hdr.md): without it the outputs, swapchains and layers are SDR as before
# (hdrtest off); with it GetDesc1 reports HDR10 on a screen with EDR headroom, SetColorSpace1/SetHDRMetaData set up the
# CAMetalLayer (read back through the unix side, and in the M4DX_HDR_LOG lines). Each run shows a window ~3 s.
check hdrtest-off    env -u M4DX_HDR "$RUN" "$T/hdrtest.exe" off
check hdrtest        sh -c "o=\"\$(M4DX_HDR=1 M4DX_HDR_LOG=1 \"$RUN\" \"$T/hdrtest.exe\" on 2>&1)\"; printf '%s\n' \"\$o\" | grep -v '^PASS' | grep -E 'MISMATCH|FAIL|hdr: (output|layer)'; printf '%s\n' \"\$o\" | grep -q '^PASS' && printf '%s\n' \"\$o\" | grep -q 'colorspace ITUR_2100_PQ wantsEDR true EDRMetadata set' && printf '%s\n' \"\$o\" | grep -q 'colorspace ExtendedLinearSRGB wantsEDR true' && echo PASS"
check timestamptest "$RUN" "$T/timestamptest.exe" "Z:$ROOT/tests/sync"
check tsordertest  "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
check readbacktest  "$RUN" "$T/readbacktest.exe" "Z:$ROOT/tests/sync"
# Timestamps resolve on the CPU by default (M4DX_TS_MODE=cpu); =cb is the per-command-buffer GPU resolve.
check timestamptest-cb env M4DX_TS_MODE=cb "$RUN" "$T/timestamptest.exe" "Z:$ROOT/tests/sync"
check tsordertest-cb  env M4DX_TS_MODE=cb "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
check readbacktest-cb env M4DX_TS_MODE=cb "$RUN" "$T/readbacktest.exe" "Z:$ROOT/tests/sync"
# Timestamps are written inside encoders by default (M4DX_TS_INLINE, timestamps.rs; the checks above, and -cb
# with the GPU resolve); M4DX_TS_INLINE=0 is the command-buffer-level stamp, with the CPU and the GPU resolve.
check timestamptest-noinline env M4DX_TS_INLINE=0 "$RUN" "$T/timestamptest.exe" "Z:$ROOT/tests/sync"
check tsordertest-noinline  env M4DX_TS_INLINE=0 "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
check tsordertest-noinline-cb env M4DX_TS_INLINE=0 M4DX_TS_MODE=cb "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
# Timestamps share a stamp and don't end render passes by default (M4DX_TS_MERGE=auto; the checks above).
for m in 0 reuse; do
  check timestamptest-merge-$m env M4DX_TS_MERGE=$m "$RUN" "$T/timestamptest.exe" "Z:$ROOT/tests/sync"
  check tsordertest-merge-$m env M4DX_TS_MERGE=$m "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
  check tsordertest-merge-$m-cb env M4DX_TS_MERGE=$m M4DX_TS_MODE=cb "$RUN" "$T/tsordertest.exe" "Z:$ROOT/tests/sync"
done
# Timestamps between the draws of one pass: no part of it that draws may read 0.
check tspasstest "$RUN" "$T/tspasstest.exe" "Z:$ROOT/tests/triangle"
check tspasstest-cb env M4DX_TS_MODE=cb "$RUN" "$T/tspasstest.exe" "Z:$ROOT/tests/triangle"
check tspasstest-merge-0 env M4DX_TS_MERGE=0 "$RUN" "$T/tspasstest.exe" "Z:$ROOT/tests/triangle"
check readbacktest-noinline env M4DX_TS_INLINE=0 "$RUN" "$T/readbacktest.exe" "Z:$ROOT/tests/sync"
check latencytest   "$RUN" "$T/latencytest.exe" "Z:$ROOT/tests/sync"
check fenceevents   "$RUN" "$T/fenceevents.exe" 50
check fenceevents-gate env M4DX_WAIT_GATE=1 M4DX_WAIT_CHECK=1 "$RUN" "$T/fenceevents.exe" 50
# A queue Wait unresolved for 6 s: Metal 4 drops queue waits after ~4 s, so it needs M4DX_WAIT_GATE
# (research/gpu_wait_contention.md); without it the test fails.
check longwait-gate env M4DX_WAIT_GATE=1 "$RUN" "$T/longwait.exe" 6
check longwait      env -u M4DX_WAIT_GATE "$RUN" "$T/longwait.exe" 6
# The Wait patterns of Hellblade (cpu) and Satisfactory (cross), and a Present that drains a queue holding a Wait the same
# thread signals next, with the gate off, on, and by itself: that starts for the CPU's Waits and not for Waits between queues.
for m in cpu cross present; do
  n=200; [ $m = present ] && n=30
  check "gatepatterns-$m"      env M4DX_WAIT_GATE=0 "$RUN" "$T/gatepatterns.exe" $m $n
  check "gatepatterns-$m-gate" env M4DX_WAIT_GATE=1 "$RUN" "$T/gatepatterns.exe" $m $n
  starts=1; [ $m = cross ] && starts=0
  check "gatepatterns-$m-auto" bash -c 'o=$("${@:2}" 2>&1); r=$?; echo "$o"; n=$(grep -c "queues wait for the CPU" <<< "$o"); echo "started $n, expected $0"; [ $r = 0 ] && [ "$n" = "$0" ]' $starts - env -u M4DX_WAIT_GATE "$RUN" "$T/gatepatterns.exe" $m $n
done
check fencelat      "$RUN" "$T/fencelat.exe" 8 20
check latencytest-presentasync env M4DX_PRESENT_ASYNC=1 "$RUN" "$T/latencytest.exe" "Z:$ROOT/tests/sync"
# Presented frames in order (M4DX_PRESENT_VERIFY reads back what each present shows): plain and waitable
# swapchains, one ECL call per frame with queue chunks and helper threads, sync and queued presents.
for pa in 0 1; do
  check "presentorder-async$pa" sh -c "M4DX_PRESENT_ASYNC=$pa M4DX_PRESENT_VERIFY=1 ORDER=1 DRAW=1 FRAMES=200 CPU_US=0 SYNC=0 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence' && echo PASS"
  check "presentorder-batch-async$pa" sh -c "M4DX_PRESENT_ASYNC=$pa M4DX_PRESENT_VERIFY=1 M4DX_QUEUE_THREADS=4 M4DX_QUEUE_CHUNK=1 ORDER=1 DRAW=1 BATCH=1 BB_LIST=3 DISCARD_AFTER=1 WAITABLE=1 FRAMES=200 CPU_US=0 SYNC=0 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence' && echo PASS"
done
# The same through the other present paths (M4DX_PRESENT_QUEUE: 0 = app queue and thread, inline = present queue
# from the calling thread; the default present thread may drop SyncInterval-0 frames, never show an older one), and
# SyncInterval 1 with two buffers on the present thread (every frame shown, in order).
for pq in 0 inline early auto; do
  check "presentorder-pq$pq" sh -c "M4DX_PRESENT_QUEUE=$pq M4DX_PRESENT_VERIFY=1 ORDER=1 DRAW=1 FRAMES=200 CPU_US=0 SYNC=0 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence' && echo PASS"
done
check "presentorder-sync1-2buf" sh -c "M4DX_PRESENT_VERIFY=1 ORDER=1 DRAW=1 FRAMES=200 CPU_US=0 SYNC=1 BUFFERS=2 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence, 0 frames dropped' && echo PASS"
check "presentorder-early-sync1-2buf" sh -c "M4DX_PRESENT_QUEUE=early M4DX_PRESENT_VERIFY=1 ORDER=1 DRAW=1 FRAMES=200 CPU_US=0 SYNC=1 BUFFERS=2 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence, 0 frames dropped' && echo PASS"
check "presentorder-auto-sync1-2buf" sh -c "M4DX_PRESENT_QUEUE=auto M4DX_PRESENT_VERIFY=1 ORDER=1 DRAW=1 FRAMES=200 CPU_US=0 SYNC=1 BUFFERS=2 LISTS=6 DISPATCHES=20 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | grep -q ' 0 out of sequence, 0 frames dropped' && echo PASS"
check latencytest-early env M4DX_PRESENT_QUEUE=early "$RUN" "$T/latencytest.exe" "Z:$ROOT/tests/sync"
check latencytest-auto env M4DX_PRESENT_QUEUE=auto "$RUN" "$T/latencytest.exe" "Z:$ROOT/tests/sync"
# Present pacing (pacing.rs): SyncInterval 2 must run at <= refresh / 2 (>= 15 ms per frame at 120 Hz or slower),
# shown or not.
check presentpace-sync2 sh -c "SYNC=2 CPU_US=0 LISTS=1 DISPATCHES=10 ITERS=100 FRAMES=120 \"$RUN\" \"$T/presentbench.exe\" \"Z:$ROOT/tests/presentbench\" 2>&1 | tee /dev/stderr | sed -n 's/^RESULT frame=\\([0-9.]*\\).*/\\1/p' | awk '\$1 >= 15 { ok = 1 } END { exit !ok }' && echo PASS"
check depthtest     "$RUN" "$T/depthtest.exe" "Z:$ROOT/tests/triangle"
check heapstest     "$RUN" "$T/heapstest.exe"
check misctest      "$RUN" "$T/misctest.exe" "Z:$ROOT/tests/compute"
# Pass-through "write to slice" GS: emulated (M4DX_GS_PASSTHRU=0), and dropped for the VS (the default, gs_passthru.rs).
check layertest     env M4DX_GS_PASSTHRU=0 "$RUN" "$T/layertest.exe" "Z:$ROOT/tests/layer"
check layertest-passthru env M4DX_GS_PASSTHRU=1 "$RUN" "$T/layertest.exe" "Z:$ROOT/tests/layer"
# Null and size-0 vertex/index buffer views, direct and through ExecuteIndirect, also with an emulated geometry shader.
check nullviewtest  "$RUN" "$T/nullviewtest.exe"
# ExecuteIndirect draws with root constants in one pass: prepared together before it, and one by one.
check eihoisttest   "$RUN" "$T/eihoisttest.exe"
check eihoisttest-0 env M4DX_EI_HOIST=0 "$RUN" "$T/eihoisttest.exe"
# A Texture2D shader and a one-slice array view: defined only with M4DX_TEXTURE_ARRAYS=1 (an M5 Max is right without it too, an M2 Pro isn't).
check texarraytest  "$RUN" "$T/texarraytest.exe" same
check texarraytest-arrays env M4DX_TEXTURE_ARRAYS=1 "$RUN" "$T/texarraytest.exe"
check texarraydrawtest "$RUN" "$T/texarraydrawtest.exe" same
check texarraydrawtest-arrays env M4DX_TEXTURE_ARRAYS=1 "$RUN" "$T/texarraydrawtest.exe"
check typedtest     "$RUN" "$T/typedtest.exe" "Z:$ROOT/tests/typed"
check typedtest-unaligned env TYPED_FIRST=7 "$RUN" "$T/typedtest.exe" "Z:$ROOT/tests/typed"
# Indices -4..-1 (0xffffffff is a common "none"): out of bounds, on aligned and unaligned views.
check typedtest-oob env TYPED_OOB=1 "$RUN" "$T/typedtest.exe" "Z:$ROOT/tests/typed"
check typedtest-oob-unaligned env TYPED_OOB=1 TYPED_FIRST=7 "$RUN" "$T/typedtest.exe" "Z:$ROOT/tests/typed"
check bctest        "$RUN" "$T/bctest.exe" "Z:$ROOT/tests/bc"
check packtest      "$RUN" "$T/packtest.exe" "Z:$ROOT/tests/pack"
check gathertest    "$RUN" "$T/gathertest.exe" "Z:$ROOT/tests/gather"
check ldstest       "$RUN" "$T/ldstest.exe" "Z:$ROOT/tests/lds"
check rectcleartest "$RUN" "$T/rectcleartest.exe"
check copycleartest "$RUN" "$T/copycleartest.exe"
# M4DX_CLEAR_FOLD (opt-in): batched clear passes (b) and clears handed on to the next list (l); also with
# one queue thread and with a chunk commit after every list (the carry must hold chunk boundaries back).
check clearfoldtest env M4DX_CLEAR_FOLD=0 "$RUN" "$T/clearfoldtest.exe"
check clearfoldtest-fold env M4DX_CLEAR_FOLD=1 "$RUN" "$T/clearfoldtest.exe"
check clearfoldtest-fold-qt1 env M4DX_CLEAR_FOLD=1 M4DX_QUEUE_THREADS=1 M4DX_QUEUE_CHUNK=1 "$RUN" "$T/clearfoldtest.exe"
check rtctest       "$RUN" "$T/rtctest.exe"
check rtctest-forced env M4DX_RT_COMPRESS=3 M4DX_RT_COMPRESS_PROFILE="${TMPDIR:-/tmp}/m4dx-rtctest.profile" "$RUN" "$T/rtctest.exe"
# New targets read as zero (src/unix/src/texinit.rs); forced: RT+UAV ones created compressed.
check zeroinittest  "$RUN" "$T/zeroinittest.exe"
check zeroinittest-forced env M4DX_RT_COMPRESS=3 M4DX_RT_COMPRESS_PROFILE="${TMPDIR:-/tmp}/m4dx-zeroinittest.profile" "$RUN" "$T/zeroinittest.exe"
# Every size-dependent resource released and recreated at another size in a running GPU-driven scene: same pictures as a fresh start.
for m in committed placed; do
  check "resizetest-$m" "$RUN" "$T/resizetest.exe" "Z:$ROOT/tests/resize" $m
  check "resizetest-$m-forced" env M4DX_RT_COMPRESS=3 M4DX_RT_COMPRESS_PROFILE="${TMPDIR:-/tmp}/m4dx-resizetest.profile" "$RUN" "$T/resizetest.exe" "Z:$ROOT/tests/resize" $m
done
# RT_COMPRESS's feedback check with stripped SM 5.0 DXBC: a draw sampling its own render target is a feedback
# target with M4DX_DXBC_BINDINGS (declarations) and without it (unresolved = any); with it, one sampling another
# texture is not. A fresh profile per run.
if [ -f "$DXILCONV_LIB" ]; then
  RTCFB="${TMPDIR:-/tmp}/m4dx-rtcfeedback.profile"
  for db in 0 1 2; do
    [ $db = 0 ] && want=any || want=decl
    rm -f "$RTCFB"
    check "rtcfeedbacktest-db$db" env M4DX_RT_COMPRESS=2 M4DX_RT_COMPRESS_SELF=0 M4DX_RT_COMPRESS_PROFILE="$RTCFB" M4DX_DXBC_BINDINGS=$db "$RUN" "$T/rtcfeedbacktest.exe" "Z:$RTCFB" $want
  done
  rm -f "$RTCFB"
fi
check discardtest   "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
check discardtest-queue env M4DX_ENCODE_ASYNC=queue "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
check discardtest-off env M4DX_DISCARD=0 "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
check discardtest-store env M4DX_DISCARD_STORE=1 "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
check discardtest-store-queue env M4DX_DISCARD_STORE=1 M4DX_ENCODE_ASYNC=queue "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
# Occlusion queries with exact counts, summed by one GPU thread per query (occlusion.rs); again by the old one-thread
# kernel, with few query records per pass, with few counters per region, and with all query work outside the pass. The
# counts are also right if queries end their render pass, only slowly, so the first run's passes are counted: thousands then.
OCCLOG="${TMPDIR:-/tmp}/m4dx-occlusion.passlog"
rm -f "$OCCLOG"
check occlusiontest env M4DX_PASSLOG="$OCCLOG" "$RUN" "$T/occlusiontest.exe" "Z:$ROOT/tests/triangle"
check occlusiontest-passes sh -c "n=\$(grep -c '^R ' \"$OCCLOG\"); echo \"\$n render passes\"; [ \"\$n\" -gt 0 ] && [ \"\$n\" -lt 500 ] && echo PASS"
rm -f "$OCCLOG"
check occlusiontest-serial env M4DX_QOPS=serial "$RUN" "$T/occlusiontest.exe" "Z:$ROOT/tests/triangle"
check occlusiontest-split env M4DX_VIS_SLOTS=16 M4DX_QOPS_CAP=5 "$RUN" "$T/occlusiontest.exe" "Z:$ROOT/tests/triangle" 300
check occlusiontest-region env M4DX_VIS_SLOTS=17 "$RUN" "$T/occlusiontest.exe" "Z:$ROOT/tests/triangle" 300
check occlusiontest-outside env M4DX_QUERY_IN_PASS=0 "$RUN" "$T/occlusiontest.exe" "Z:$ROOT/tests/triangle" 100
check d3d11probe    "$RUN" "$T/d3d11probe.exe"
# M4DX_ENC_FOLD, M4DX_TS_INLINE, M4DX_GPU_EVENT and M4DX_TEX_USAGE_NARROW=1 are on by default (2026-12-07); the
# sync, copy, clear, fence and texture tests again with all four off (the paths from before that date).
OFF4="M4DX_ENC_FOLD=0 M4DX_TS_INLINE=0 M4DX_GPU_EVENT=0 M4DX_TEX_USAGE_NARROW=0"
check synctest-off4      env $OFF4 "$RUN" "$T/synctest.exe" "Z:$ROOT/tests/sync"
check copysynctest-off4  env $OFF4 "$RUN" "$T/copysynctest.exe" "Z:$ROOT/tests/sync"
check readbacktest-off4  env $OFF4 "$RUN" "$T/readbacktest.exe" "Z:$ROOT/tests/sync"
check latencytest-off4   env $OFF4 "$RUN" "$T/latencytest.exe" "Z:$ROOT/tests/sync"
check fenceevents-off4   env $OFF4 "$RUN" "$T/fenceevents.exe" 50
check fenceevents-gate-off4 env $OFF4 M4DX_WAIT_GATE=1 M4DX_WAIT_CHECK=1 "$RUN" "$T/fenceevents.exe" 50
check longwait-gate-off4 env $OFF4 M4DX_WAIT_GATE=1 "$RUN" "$T/longwait.exe" 6
check fencelat-off4      env $OFF4 "$RUN" "$T/fencelat.exe" 8 20
check cleartest-off4     env $OFF4 "$RUN" "$T/cleartest.exe"
check rectcleartest-off4 env $OFF4 "$RUN" "$T/rectcleartest.exe"
check typedtest-off4     env $OFF4 "$RUN" "$T/typedtest.exe" "Z:$ROOT/tests/typed"
check depthtest-off4     env $OFF4 "$RUN" "$T/depthtest.exe" "Z:$ROOT/tests/triangle"
check discardtest-off4   env $OFF4 "$RUN" "$T/discardtest.exe" "Z:$ROOT/tests/triangle"
# M4DX_IDLE_PROBE (diagnostic): a run that idles the GPU 2 ms per submission on the app's CPU must be
# attributed to cpu_late with nothing in flight and the app thread outside M4DX after its Signal.
check idlegaptest   sh -c "M4DX_IDLE_PROBE=1 \"$RUN\" \"$T/idlegaptest.exe\" \"Z:$ROOT/tests/sync\" cpu 2>&1 | tee /dev/stderr | grep 'm4dx idle:' | grep -q 'top \\[out_after_signal|idle|inflight=0|cpu_late\\]' && echo PASS"
check cargo-unix    sh -c "cd \"$ROOT/src/unix\" && cargo test --release --target $RUST_TARGET -q 2>&1 && echo PASS"
check cargo-planner sh -c "cd \"$ROOT/src/unix/planner\" && cargo test -q 2>&1 && echo PASS"
# Microsoft's D3D12 HelloWorld samples, if built (tools/build-samples.sh): capture frame 30 and
# check the clear colour and that something was drawn in the middle.
CAP="${TMPDIR:-/tmp}/m4dx-sample.bmp"
for s in HelloTriangle HelloTexture HelloConstBuffers HelloFrameBuffering HelloBundles; do
  [ -f "$ROOT/out/samples/$s/D3D12$s.exe" ] || continue
  rm -f "$CAP"
  check "sample $s" sh -c "cd \"$ROOT/out/samples/$s\" && M4DX_CAPTURE_FRAME=30 M4DX_CAPTURE_PATH=\"$CAP\" timeout 8 \"$RUN\" ./D3D12$s.exe >/dev/null 2>&1; \"$ROOT/tools/check-capture.py\" \"$CAP\" 5,5,0,51,102 640,400,!0,51,102"
done
exit $fail
