#!/bin/sh
# Builds both sides of M4DX and stages them in Wine's layout:
#   out/<arch>-windows/*.dll   (PE side, meson + llvm-mingw)
#   out/<arch>-unix/*.so       (unix side, cargo)
#   out/tests/*.exe
# Usage: tools/build.sh [x86_64]        (aarch64/ARM64EC comes with the ARM64 Wine move)
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/env.sh"
ARCH="${1:-x86_64}"
WINE_BUILD="${WINE_BUILD:-$HOME/Developer/toolchains/wine-11.0-build}"
OUT="$ROOT/out"
BUILD="$ROOT/build/$ARCH-windows"
# One build id for both halves (tools/build-id.sh): the PE side embeds it through meson's vcs_tag, the
# unix side through src/unix/build.rs; the probe refuses mixed builds at startup.
M4DX_BUILD_ID="$("$ROOT/tools/build-id.sh")"
export M4DX_BUILD_ID
echo "build id $M4DX_BUILD_ID"

if [ ! -d "$BUILD" ]; then
  meson setup "$BUILD" "$ROOT" --cross-file "$ROOT/build-cross/$ARCH-windows.txt" \
    -Dwine_build_path="$WINE_BUILD" --prefix "$OUT"
fi
meson compile -C "$BUILD"
meson install -C "$BUILD" --quiet

# libclang for bindgen: Xcode's toolchain, or with only the Command Line Tools installed, theirs.
if [ -z "${LIBCLANG_PATH:-}" ]; then
    LIBCLANG_PATH="$(xcode-select -p)/Toolchains/XcodeDefault.xctoolchain/usr/lib"
    [ -e "$LIBCLANG_PATH/libclang.dylib" ] || LIBCLANG_PATH="$(xcode-select -p)/usr/lib"
fi
export LIBCLANG_PATH
case "$ARCH" in
  x86_64) RUST_TARGET=x86_64-apple-darwin ;;
  *) echo "unsupported arch $ARCH" >&2; exit 1 ;;
esac
cargo build --release --manifest-path "$ROOT/src/unix/Cargo.toml" --target "$RUST_TARGET"
mkdir -p "$OUT/$ARCH-unix"
cp "$ROOT/src/unix/target/$RUST_TARGET/release/libm4dxbridge.dylib" "$OUT/$ARCH-unix/m4dxbridge.so"
echo "staged in $OUT"
