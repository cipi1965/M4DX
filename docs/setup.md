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
tools/dxilconv/build.sh x86_64                     # DXBC -> DXIL (needed by ~100 vkd3d tests)
/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/cxbottle --create --bottle m4dx-test --template win10_64
tools/build.sh && tools/install-bottle.sh
PATH="/opt/homebrew/opt/coreutils/libexec/gnubin:$PATH" tools/run-tests.sh     # needs GNU timeout
```

Notes:
- macOS's bison 2.3 is too old for Wine, so use Homebrew's. macOS has no `timeout`; `run-tests.sh` and the vkd3d runner
  need coreutils' `gnubin` on `PATH`.
- Only three Wine artefacts are needed: winebuild, winecrt0, and the ntdll import lib. Configure plus that make takes
  ~5 min on an M2 Pro.
