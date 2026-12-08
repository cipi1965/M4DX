#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Builds Microsoft's dxilconv (DXBC -> DXIL, DirectXShaderCompiler/projects/dxilconv, NCSA) as a
# macOS dylib for M4DX's unix side, from source with dxilconv-unix.patch applied.
# Never uses the copy bundled in D3DMetal/GPTK (CLAUDE.md).
# The patch also adds m4dx_dxil_rewrite (m4dx_rewrite.cpp, m4dx_typed_pad.cpp: DXIL rewrites before MSC).
# Output: ~/Developer/toolchains/dxilconv-<arch>/libdxilconv.dylib and dxcompiler-<arch>/libdxcompiler.dylib
# (nothing goes into git), plus libdxilconv.dylib.patch-sha256: the sha256 of the dxilconv-unix.patch it was
# built from, which tools/build.sh checks before staging the library next to m4dxbridge.so.
# Usage: tools/dxilconv/build.sh [x86_64|arm64]
# Overrides (for a side build): DXC (source tree), DXC_BUILD, DXILCONV_OUT, DXCOMPILER_OUT.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
ARCH="${1:-x86_64}"
REF="${REF:-$HOME/Developer/_ref}"
DXC="${DXC:-$REF/DirectXShaderCompiler}"
COMMIT=4488d1caffcd10dc9400378a2552317b00122632   # the patch is made against this commit
BUILD="${DXC_BUILD:-$HOME/Developer/toolchains/dxc-build-$ARCH}"
OUT="${DXILCONV_OUT:-$HOME/Developer/toolchains/dxilconv-$ARCH}"

if [ ! -d "$DXC" ]; then
  git clone -q https://github.com/microsoft/DirectXShaderCompiler.git "$DXC"
fi
cd "$DXC"
if ! git apply --reverse --check "$HERE/dxilconv-unix.patch" 2>/dev/null; then
  git fetch -q --depth 1 origin "$COMMIT" && git checkout -q "$COMMIT"
  git apply "$HERE/dxilconv-unix.patch"
fi
# DXC forces SPIR-V codegen on non-Windows; it needs these submodules to configure.
git submodule update --init --depth 1 external/DirectX-Headers external/SPIRV-Headers external/SPIRV-Tools

mkdir -p "$BUILD"
cmake -G Ninja -S "$DXC" -B "$BUILD" -C "$DXC/cmake/caches/PredefinedParams.cmake" \
  -DCMAKE_BUILD_TYPE=Release -DCMAKE_OSX_ARCHITECTURES="$ARCH" -DDXILCONV_UNIX=ON \
  -DHLSL_INCLUDE_TESTS=OFF -DSPIRV_BUILD_TESTS=OFF -DLLVM_ENABLE_ASSERTIONS=OFF \
  -DCLANG_INCLUDE_TESTS=OFF -DLLVM_INCLUDE_TESTS=OFF >/dev/null
ninja -C "$BUILD" dxilconv dxcompiler
mkdir -p "$OUT"
cp "$BUILD/lib/libdxilconv.dylib" "$OUT/"
shasum -a 256 "$HERE/dxilconv-unix.patch" | cut -d' ' -f1 > "$OUT/libdxilconv.dylib.patch-sha256"
echo "built $OUT/libdxilconv.dylib (patch $(cut -c1-12 "$OUT/libdxilconv.dylib.patch-sha256"))"
# dxcompiler (HLSL -> DXIL): stream output compiles a generated pass-through GS per pipeline (dxc.rs).
OUT2="${DXCOMPILER_OUT:-$HOME/Developer/toolchains/dxcompiler-$ARCH}"
mkdir -p "$OUT2"
cp "$BUILD/lib/libdxcompiler.dylib" "$OUT2/"
echo "built $OUT2/libdxcompiler.dylib"
