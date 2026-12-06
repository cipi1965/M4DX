#!/bin/sh
# Builds both sides of M4DX and stages them in Wine's layout:
#   out/<arch>-windows/*.dll   (PE side, meson + llvm-mingw)
#   out/<arch>-unix/*.so       (unix side, cargo)
#   out/tests/*.exe
# Usage: tools/build.sh [x86_64]        the shipping build (CrossOver 26, x86_64 under Rosetta)
#        tools/build.sh arm64           opt-in feasibility build (research/arm64.md): the unix side and
#                                       m4dx-replay for aarch64-apple-darwin only, staged in out/aarch64-unix.
#                                       No PE side: ARM64EC needs an ARM64EC Wine build tree (not set up yet).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/env.sh"
ARCH="${1:-x86_64}"
case "$ARCH" in --arm64|aarch64) ARCH=arm64 ;; esac
WINE_BUILD="${WINE_BUILD:-$HOME/Developer/toolchains/wine-11.0-build}"
OUT="$ROOT/out"
BUILD="$ROOT/build/$ARCH-windows"
# One build id for both halves (tools/build-id.sh): the PE side embeds it through meson's vcs_tag, the
# unix side through src/unix/build.rs; the probe refuses mixed builds at startup.
M4DX_BUILD_ID="$("$ROOT/tools/build-id.sh")"
export M4DX_BUILD_ID
echo "build id $M4DX_BUILD_ID"

if [ "$ARCH" = arm64 ]; then
  echo "arm64: unix side only (no ARM64EC PE side yet, see research/arm64.md)"
elif [ ! -d "$BUILD" ]; then
  meson setup "$BUILD" "$ROOT" --cross-file "$ROOT/build-cross/$ARCH-windows.txt" \
    -Dwine_build_path="$WINE_BUILD" --prefix "$OUT"
fi
if [ "$ARCH" != arm64 ]; then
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
echo "staged in $OUT"
