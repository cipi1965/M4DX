# SPDX-License-Identifier: LGPL-3.0-or-later
# PE side of M4DX (Windows DLLs), cross-built with llvm-mingw.
# The unix side is the Rust crate in src/unix; tools/build.sh builds both and stages them.
project('m4dx', ['c', 'cpp'],
  version : '0.0.1',
  license : 'LGPL-3.0-or-later',
  meson_version : '>= 1.4',
  default_options : ['c_std=c17', 'cpp_std=c++20', 'warning_level=2', 'buildtype=debugoptimized'],
)

cc = meson.get_compiler('c')
cpu_family = host_machine.cpu_family()
if cpu_family == 'x86_64'
  windows_dir = 'x86_64-windows'
elif cpu_family == 'aarch64'
  # ARM64EC (build-cross/arm64ec-windows.txt): an arm64ec,aarch64 Wine build puts ARM64X import libs (aarch64 and EC
  # symbols) in the aarch64-windows dirs.
  windows_dir = 'aarch64-windows'
else
  error('unsupported cpu family: ' + cpu_family)
endif

# Where tools/build.sh stages the DLLs (out/<dir>): ARM64EC gets its own, next to x86_64-windows.
pe_install_dir = host_machine.cpu() == 'arm64ec' ? 'arm64ec-windows' : windows_dir

compiler_args = ['-DNOMINMAX', '-D_WIN32_WINNT=0xa00', '-DWINE_NO_TRACE_MSGS']
if get_option('debug')
  compiler_args += ['-gdwarf-4']   # Wine's backtraces only understand DWARF 4
endif
link_args = [
  '-static',
  '-Wl,--file-alignment=4096',   # section alignment the Wine loader can map without copying
]
# Struct-returning COM methods must use the MSVC ABI (hidden return pointer), see tools/gen_stubs.py.
compiler_args += ['-DWIDL_EXPLICIT_AGGREGATE_RETURNS']
add_project_arguments(compiler_args, language : ['c', 'cpp'])
add_project_arguments(['-Wno-unused-parameter', '-Wno-missing-field-initializers'], language : ['c', 'cpp'])
add_project_link_arguments(link_args, language : ['c', 'cpp'])

# Wine build tree (see tools/build.sh): winecrt0 and ntdll import libs plus winebuild.
wine_build = get_option('wine_build_path')
if wine_build == ''
  error('-Dwine_build_path=<Wine build tree> is required')
endif
# winecrt0 moved from dlls/ to libs/ in later Wine trees (11.23).
lib_winecrt0 = cc.find_library('winecrt0', dirs : [wine_build / 'dlls/winecrt0' / windows_dir, wine_build / 'libs/winecrt0' / windows_dir])
lib_ntdll = cc.find_library('ntdll', dirs : [wine_build / 'dlls/ntdll' / windows_dir], static : true)
winebuild = find_program(wine_build / 'tools/winebuild/winebuild')

m4dx_inc = include_directories('include', 'src/bridge', 'src/common')
subdir('include/m4dx')   # m4dx/build_id.h (M4DX_BUILD_ID), regenerated on every build

subdir('src/bridge')
subdir('src/d3d12')
subdir('src/dxgi')
subdir('src/d3d11')
subdir('src/nvngx')
subdir('tests/bridge')
subdir('tests/clear')
subdir('tests/rootsig')
subdir('tests/triangle')
subdir('tests/quad')
subdir('tests/compute')
subdir('tests/sync')
subdir('tests/readback')
subdir('tests/latency')
subdir('tests/timestamp')
subdir('tests/depth')
subdir('tests/heaps')
subdir('tests/misc')
subdir('tests/layer')
subdir('tests/nullview')
subdir('tests/eihoist')
subdir('tests/texarray')
subdir('tests/typed')
subdir('tests/bc')
subdir('tests/pack')
subdir('tests/gather')
subdir('tests/lds')
subdir('tests/rectclear')
subdir('tests/copyclear')
subdir('tests/clearfold')
subdir('tests/rtc')
subdir('tests/resize')
subdir('tests/discard')
subdir('tests/occlusion')
subdir('tests/d3d11')
subdir('tests/fenceevents')
subdir('tests/fencelat')
subdir('tests/cpubench')
subdir('tests/window')
subdir('tests/hdr')
subdir('tests/presentbench')
subdir('tests/idlegap')
subdir('tests/rawbounds')
