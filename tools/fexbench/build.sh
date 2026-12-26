#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# build.sh <folder with zstd/ lz4/ sqlite/ sources> <output folder>: builds fexbench.exe and macro.exe for x86-64 Windows (llvm-mingw).
# Sources used so far: zstd 1.5.7 and lz4 1.10.0 (GitHub release tarballs, lib/ only), sqlite amalgamation 3.49.1.
set -e
T=$(cd "$(dirname "$0")" && pwd); S=$1; O=$2; mkdir -p "$O"
LM=${LLVM_MINGW:-$(ls -d "$HOME"/Developer/toolchains/llvm-mingw-*-ucrt-macos-universal | tail -1)}; CC=$LM/bin/x86_64-w64-mingw32-clang
"$CC++" -std=c++20 -O2 -mcx16 -static -Wall -Wno-unused-function -o "$O/fexbench.exe" "$T/fexbench.cpp" -lsynchronization
[ -d "$S/zstd" ] || { echo "no zstd/lz4/sqlite sources in $S: macro.exe not built"; exit 0; }
"$CC" -O2 -static -w -DZSTD_DISABLE_ASM -DSQLITE_THREADSAFE=0 -DSQLITE_OMIT_LOAD_EXTENSION -I"$S/zstd/lib" -I"$S/lz4/lib" -I"$S/sqlite" -o "$O/macro.exe" "$T/macro.c" \
  "$S"/zstd/lib/common/*.c "$S"/zstd/lib/compress/*.c "$S"/zstd/lib/decompress/*.c "$S/lz4/lib/lz4.c" "$S/sqlite/sqlite3.c"
