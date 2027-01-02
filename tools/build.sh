#!/bin/sh
# Builds both sides of M4DX and stages them in Wine's layout:
#   out/<arch>-windows/*.dll   (PE side, meson + llvm-mingw)
#   out/<arch>-unix/*.so       (unix side, cargo)
#   out/<arch>-unix/libdxilconv.dylib  (DXBC -> DXIL and the DXIL rewrites, built by tools/dxilconv/build.sh;
#                              staged by tools/dxilconv/stage.sh from DXILCONV_OUT or
#                              ~/Developer/toolchains/dxilconv-<arch>, checking it has the rewrites)
#   out/tests/*.exe
# Usage: tools/build.sh [x86_64]        the shipping build (CrossOver 26, x86_64 under Rosetta)
#        tools/build.sh arm64           opt-in build for an arm64 Wine (CrossOver Preview, Wine 11.23+;
#                                       research/arm64.md): the unix side and m4dx-replay for
#                                       aarch64-apple-darwin, staged in out/aarch64-unix, plus the usual x86_64
#                                       PE side (x86_64 games run emulated there and load x86_64 PE DLLs; an
#                                       ARM64EC PE side needs an ARM64EC Wine build tree, not set up yet).
#                                       M4DX_ARM64_PE=0: unix side and replay only (no Wine build tree needed).
#                                       M4DX_ARM64_PE=ec: the PE side as ARM64EC in out/arm64ec-windows instead,
#                                       linked against WINE_BUILD = an arm64ec,aarch64 Wine build tree (11.23+), so
#                                       under FEX only the game's own code is emulated.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/env.sh"
ARCH="${1:-x86_64}"
case "$ARCH" in --arm64|aarch64) ARCH=arm64 ;; esac
WINE_BUILD="${WINE_BUILD:-$HOME/Developer/toolchains/wine-11.0-build}"
OUT="$ROOT/out"
# The PE side is x86_64 in both builds (same build directory, so both arches share one PE build).
BUILD="$ROOT/build/x86_64-windows"
CROSS="$ROOT/build-cross/x86_64-windows.txt"
PE_DIR=x86_64-windows
if [ "$ARCH" = arm64 ] && [ "${M4DX_ARM64_PE:-1}" = ec ]; then
  BUILD="$ROOT/build/arm64ec-windows"; CROSS="$ROOT/build-cross/arm64ec-windows.txt"; PE_DIR=arm64ec-windows
fi
PE=1
[ "$ARCH" = arm64 ] && [ "${M4DX_ARM64_PE:-1}" = 0 ] && PE=0
# One build id for both halves (tools/build-id.sh): the PE side embeds it through meson's vcs_tag, the
# unix side through src/unix/build.rs; the probe refuses mixed builds at startup.
M4DX_BUILD_ID="$("$ROOT/tools/build-id.sh")"
export M4DX_BUILD_ID
echo "build id $M4DX_BUILD_ID"

case "$ARCH" in
  x86_64|arm64) ;;
  *) echo "unsupported arch $ARCH" >&2; exit 1 ;;
esac
if [ "$PE" = 0 ]; then
  echo "arm64: unix side only (M4DX_ARM64_PE=0)"
else
  [ "$ARCH" = arm64 ] && echo "arm64: $PE_DIR PE side + aarch64 unix side (see research/arm64.md)"
  if [ ! -d "$BUILD" ]; then
    meson setup "$BUILD" "$ROOT" --cross-file "$CROSS" \
      -Dwine_build_path="$WINE_BUILD" --prefix "$OUT"
  fi
  meson compile -C "$BUILD"
  meson install -C "$BUILD" --quiet
fi

# libclang for bindgen: Xcode's toolchain, or with only the Command Line Tools installed, theirs.
if [ -z "${LIBCLANG_PATH:-}" ]; then
    LIBCLANG_PATH="$(xcode-select -p)/Toolchains/XcodeDefault.xctoolchain/usr/lib"
    [ -e "$LIBCLANG_PATH/libclang.dylib" ] || LIBCLANG_PATH="$(xcode-select -p)/usr/lib"
fi
export LIBCLANG_PATH
case "$ARCH" in
  x86_64) RUST_TARGET=x86_64-apple-darwin; UNIX_DIR=x86_64-unix ;;
  arm64) RUST_TARGET=aarch64-apple-darwin; UNIX_DIR=aarch64-unix ;;
  *) echo "unsupported arch $ARCH" >&2; exit 1 ;;
esac
cargo build --release --manifest-path "$ROOT/src/unix/Cargo.toml" --target "$RUST_TARGET"
mkdir -p "$OUT/$UNIX_DIR"
cp "$ROOT/src/unix/target/$RUST_TARGET/release/libm4dxbridge.dylib" "$OUT/$UNIX_DIR/m4dxbridge.so"
# libdxilconv next to m4dxbridge.so: dxilconv.rs loads it from there unless M4DX_DXILCONV_PATH is set.
"$ROOT/tools/dxilconv/stage.sh" "$ARCH" "$OUT/$UNIX_DIR"
echo "$M4DX_BUILD_ID" > "$OUT/BUILD_ID" # tools/package/package.sh
echo "staged in $OUT"
