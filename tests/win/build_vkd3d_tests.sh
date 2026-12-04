#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Build vkd3d-proton's d3d12 test suite for x64 Windows with llvm-mingw, natively on Windows.
set -e
W=/c/Users/Administrator/Documents/m4dx-work
export PATH="$(dirname $(find $W/toolchains/glslang -name glslang.exe | head -1)):$W/toolchains/llvm-mingw-20261117-ucrt-x86_64/bin:$PATH"
python -m pip install -q --user meson ninja
export PATH="$APPDATA/Python/Python312/Scripts:$PATH"
cd $W/src/vkd3d-proton
git submodule update --init --recursive --depth 1 -q
cat > $W/llvm-mingw-native.txt <<EOT
[binaries]
c = 'x86_64-w64-mingw32-clang'
cpp = 'x86_64-w64-mingw32-clang++'
ar = 'llvm-ar'
strip = 'llvm-strip'
widl = 'x86_64-w64-mingw32-widl'
windres = 'x86_64-w64-mingw32-windres'
EOT
rm -rf $W/build/vkd3d
meson setup $W/build/vkd3d --native-file $W/llvm-mingw-native.txt --buildtype release -Denable_tests=true
ninja -C $W/build/vkd3d tests/d3d12.exe
ls -la $W/build/vkd3d/tests/*.exe
