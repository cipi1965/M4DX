#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
# Builds Microsoft's D3D12 HelloWorld samples (MIT, DirectX-Graphics-Samples) with llvm-mingw, and
# their shaders to DXIL with DXC, into out/samples/<Sample>/. Sources are fetched to
# ~/Developer/_ref (sparse clone); nothing is committed. Run them with tools/run-in-bottle.sh.
# Usage: tools/build-samples.sh [HelloTriangle HelloTexture ...]
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/env.sh"
REF="${REF:-$HOME/Developer/_ref}"
DXC="${DXC:-$HOME/Developer/toolchains/dxc-1.10.2611/bin/x64/dxc.exe}"
fetch() { # repo [sparse path]
  [ -d "$REF/$1" ] && return
  if [ $# -gt 1 ]; then
    git clone -q --depth 1 --filter=blob:none --sparse "https://github.com/microsoft/$1.git" "$REF/$1"
    git -C "$REF/$1" sparse-checkout set "$2"
  else
    git clone -q --depth 1 "https://github.com/microsoft/$1.git" "$REF/$1"
  fi
}
fetch DirectX-Graphics-Samples Samples/Desktop/D3D12HelloWorld
fetch DirectX-Headers
fetch DirectXMath

INC="$ROOT/build/samples-include"
mkdir -p "$INC/include"
ln -sfn "$REF/DirectX-Headers/include/directx" "$INC/include/d3dx12"
# Shims for llvm-mingw: the samples include D3Dcompiler.h without using it (its mingw copy clashes
# with DirectX-Headers' d3d12shader.h), and mingw's WRL lacks Wrappers::FileHandle.
printf '#pragma once\n' > "$INC/D3Dcompiler.h"
cat > "$INC/m4dx_sample_shim.h" <<'SHIM'
#pragma once
#include <windows.h>
#include <wrl.h>
#include <type_traits>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <dxguids/dxguids.h>
/* DirectX-Headers declares struct-returning methods with an explicit return pointer under mingw
 * (the MSVC ABI); the samples call the MSVC form. Sources are patched to use this. */
#define _uuidof __uuidof
#define M4DX_AGG(p, m) ([&] { using R_ = std::remove_pointer_t<decltype((p)->m(nullptr))>; R_ r_; (p)->m(&r_); return r_; }())
namespace Microsoft { namespace WRL { namespace Wrappers {
class FileHandle {
public:
    explicit FileHandle(HANDLE h) : h_(h) {}
    ~FileHandle() { if (h_ != INVALID_HANDLE_VALUE) CloseHandle(h_); }
    HANDLE Get() const { return h_; }
private:
    HANDLE h_;
};
}}}
SHIM
SAMPLES="${*:-HelloTriangle HelloTexture HelloConstBuffers HelloFrameBuffering HelloBundles HelloWindow}"
for s in $SAMPLES; do
  ORIG="$REF/DirectX-Graphics-Samples/Samples/Desktop/D3D12HelloWorld/src/$s"
  SRC="$ROOT/build/samples-src/$s"
  OUT="$ROOT/out/samples/$s"
  rm -rf "$SRC"; mkdir -p "$SRC"; cp -R "$ORIG"/. "$SRC"/
  # p->GetDesc() and friends -> M4DX_AGG(p, GetDesc); u8 paths: char8_t vs char (C++20).
  perl -pi -e 's/([A-Za-z_][\w.\[\]]*)->(GetCPUDescriptorHandleForHeapStart|GetGPUDescriptorHandleForHeapStart|GetDesc|GetDesc1|GetAdapterLuid|GetResourceAllocationInfo)\(\)/M4DX_AGG($1, $2)/g' "$SRC"/*.cpp "$SRC"/*.h
  mkdir -p "$OUT"
  echo "== $s"
  # The mingw d3d12/dxgi import libraries are used; DirectX-Headers only for d3dx12 + newer types.
  x86_64-w64-mingw32-clang++ -std=c++20 -fno-char8_t -O1 -mwindows -DUNICODE -D_UNICODE \
    -Wno-everything -fms-extensions \
    -include "$INC/m4dx_sample_shim.h" -I"$INC" -I"$REF/DirectX-Headers/include/directx" -I"$REF/DirectX-Headers/include" -I"$REF/DirectXMath/Inc" -I"$REF/DirectX-Headers/include/dxguids" -I"$SRC" \
    "$SRC"/*.cpp -o "$OUT/D3D12$s.exe" \
    -ld3d12 -ldxgi -ldxguid -lshell32 -luser32 -static -static-libgcc -static-libstdc++
  [ -f "$SRC/shaders.hlsl" ] || continue
  for e in VSMain PSMain; do
    prof=vs_6_0; [ $e = PSMain ] && prof=ps_6_0
    "$ROOT/tools/compile-hlsl.sh" $prof $e "$SRC/shaders.hlsl" "$OUT/shaders_$e.cso"
  done
done
echo "built in $ROOT/out/samples"
