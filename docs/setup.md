<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Setting up a second Mac (what it took on the M2 Pro, 2026-12-04)

Starting point: Xcode, Homebrew, CrossOver 26, and MSC 4.0b3 installed from Apple's pkg into `/usr/local`
(`build.rs` and `msc.rs` fall back to it when `~/Developer/toolchains/msc-4.0b3` is missing).

```sh
brew install meson ninja bison coreutils cmake rustup
rustup default stable && rustup target add x86_64-apple-darwin
mkdir -p ~/Developer/toolchains && cd ~/Developer/toolchains
curl -fLO https://github.com/mstorsjo/llvm-mingw/releases/download/20261202/llvm-mingw-20261202-ucrt-macos-universal.tar.xz
tar xf llvm-mingw-20261202-ucrt-macos-universal.tar.xz
curl -fLO https://dl.winehq.org/wine/source/11.0/wine-11.0.tar.xz && tar xf wine-11.0.tar.xz
mkdir wine-11.0-build && cd wine-11.0-build
export PATH="/opt/homebrew/opt/bison/bin:$HOME/Developer/toolchains/llvm-mingw-20261202-ucrt-macos-universal/bin:$PATH"
../wine-11.0/configure --enable-archs=x86_64 --without-x --without-freetype --without-gstreamer --without-gnutls \
  --without-sdl --without-cups --without-vulkan --without-opencl --without-pcap --without-usb --without-v4l2 \
  --without-krb5 --without-netapi --without-unwind --without-inotify --disable-tests
make -j8 tools/winebuild/winebuild dlls/winecrt0/x86_64-windows/libwinecrt0.a dlls/ntdll/x86_64-windows/libntdll.a
cd ~/Developer/M4DX
tools/dxilconv/build.sh x86_64                     # DXBC -> DXIL + DXIL rewrites (rerun when the patch changes)
/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/cxbottle --create --bottle m4dx-test --template win10_64
tools/build.sh && tools/install-bottle.sh
PATH="/opt/homebrew/opt/coreutils/libexec/gnubin:$PATH" tools/run-tests.sh     # needs GNU timeout
```

Notes:
- macOS's bison 2.3 is too old for Wine, so use Homebrew's. macOS has no `timeout`; `run-tests.sh` and the vkd3d runner
  need coreutils' `gnubin` on `PATH`.
- Only three Wine artefacts are needed: winebuild, winecrt0, and the ntdll import lib. Configure plus that make takes
  ~5 min on an M2 Pro.
- libdxilconv is not only DXBC -> DXIL: its `m4dx_dxil_rewrite` fixes what MSC gets wrong, including the typed-buffer
  element pad (without it typed buffer views at unaligned elements read the wrong elements: HZD's disappearing and
  flickering objects). `tools/dxilconv/build.sh` writes `libdxilconv.dylib` plus a `.patch-sha256` stamp of the
  `tools/dxilconv/dxilconv-unix.patch` it was built from; `tools/build.sh` then copies it next to `m4dxbridge.so`
  (`out/x86_64-unix/libdxilconv.dylib`, `tools/dxilconv/stage.sh`) after checking it has the rewrite exports, and warns
  when the stamp is missing or differs from this tree's patch. Rebuild dxilconv whenever the patch changes. A side
  build (`DXC=<src> DXC_BUILD=<dir> DXILCONV_OUT=<dir> DXCOMPILER_OUT=<dir> tools/dxilconv/build.sh`) is staged with
  `DXILCONV_OUT=<dir> tools/build.sh`.
- At runtime the unix side loads libdxilconv from `$M4DX_DXILCONV_PATH`, else next to `m4dxbridge.so`, else
  `~/Developer/toolchains/dxilconv-<arch>`, and logs `m4dx: dxilconv: <path> caps 0x... (typed_pad yes/no, rewrite yes/no)`.
  A library without the rewrites (built before 2026-12-05) is skipped for the next candidate unless named by
  `M4DX_DXILCONV_PATH`; when it is used anyway the log has a `WARNING` line. Check that line after setting up a machine.
  Nothing extra goes into the bottle: `tools/run-in-bottle.sh` loads the unix side from `out/`.
