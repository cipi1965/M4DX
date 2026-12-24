#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Builds the ARM64 Wine 11.23 and FEX 2612 with M4DX's patches (patches/, bases below) for running x86 games without Rosetta.
# Usage: tools/fex/build.sh fetch | fex | wine | all      fetch = get the sources and apply the patches
# Folders: SRC (sources), OUT (builds and installs). Needs llvm-mingw, Homebrew's cmake, ninja, bison and freetype, and python3 with
# setuptools. FEX's upstream doesn't accept AI-written changes: these patches stay in M4DX and must not be sent there.
set -euo pipefail
H=$(cd "$(dirname "$0")" && pwd)
SRC=${SRC:-$HOME/Developer/_ref/m4dx-fex/src} OUT=${OUT:-$HOME/Developer/_ref/m4dx-fex/out} JOBS=${JOBS:-6}
FEX_BASE=76adaa0f69d5534cd4d6978983d3a165ae39242c   # tag FEX-2612
WINE_SHA=b3eeee8837383b3eefb65e5b95851a2568d1dc54702cb100207dd0082b1a227f   # wine-11.23.tar.xz
LM=${LLVM_MINGW:-$(ls -d "$HOME"/Developer/toolchains/llvm-mingw-*-ucrt-macos-universal | tail -1)}
export PATH="$LM/bin:/opt/homebrew/opt/bison/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
PY=${PYTHON:-$(command -v python3)}

am() { git -C "$1" -c user.name=M4DX -c user.email=m4dx@localhost am -q --keep-non-patch "$2"/*.patch; }
fetch() {
  mkdir -p "$SRC"; cd "$SRC"
  if [ ! -d FEX ]; then
    git init -q FEX; git -C FEX remote add origin https://github.com/FEX-Emu/FEX.git
    git -C FEX fetch -q --depth 1 origin "$FEX_BASE"; git -C FEX checkout -q -b m4dx FETCH_HEAD; am FEX "$H/patches/fex"
  fi
  git -C FEX submodule update -q --init --depth 1 --recursive
  if [ ! -d wine-11.23 ]; then
    [ -f wine-11.23.tar.xz ] || curl -fsSLO https://dl.winehq.org/wine/source/11.x/wine-11.23.tar.xz
    echo "$WINE_SHA  wine-11.23.tar.xz" | shasum -a 256 -c - >/dev/null
    tar xf wine-11.23.tar.xz; cd wine-11.23; git init -q; git add -A -f
    git -c user.name=M4DX -c user.email=m4dx@localhost commit -q -m "Wine 11.23 (unmodified release tarball)"; am . "$H/patches/wine"
  fi
}
fex() {   # libarm64ecfex.dll for x86-64 programs, libwow64fex.dll for 32-bit ones (Steam)
  local t
  for t in arm64ec aarch64; do
    cmake -G Ninja -S "$SRC/FEX" -B "$OUT/fex-$t" -DCMAKE_TOOLCHAIN_FILE="$SRC/FEX/Data/CMake/toolchain_mingw.cmake" -DMINGW_TRIPLE=$t-w64-mingw32 \
      -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=False -DTUNE_CPU=apple-m1 -DENABLE_LTO=False -DENABLE_JEMALLOC_GLIBC_ALLOC=False \
      -DPython_EXECUTABLE="$PY" > "$OUT/fex-$t.cmake.log"
    ninja -C "$OUT/fex-$t" -j"$JOBS" > "$OUT/fex-$t.log"
  done
  mkdir -p "$OUT/dll"; cp "$OUT/fex-arm64ec/Bin/libarm64ecfex.dll" "$OUT/fex-aarch64/Bin/libwow64fex.dll" "$OUT/dll/"; ls -la "$OUT/dll"
}
wine() {
  mkdir -p "$OUT/wine-build"; cd "$OUT/wine-build"
  [ -f Makefile ] || "$SRC/wine-11.23/configure" --prefix="$OUT/wine" --enable-archs=arm64ec,aarch64,i386 --without-x --disable-tests > ../wine-configure.log
  make -j"$JOBS" > ../wine-make.log 2>&1; make install > ../wine-install.log 2>&1; "$OUT/wine/bin/wine" --version
}
mkdir -p "$OUT"
case ${1:-} in fetch) fetch;; fex) fex;; wine) wine;; all) fetch; (fex); (wine);; *) sed -n 3,7p "$0"; exit 2;; esac
