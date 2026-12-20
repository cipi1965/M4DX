# SPDX-License-Identifier: LGPL-3.0-or-later
# A plain (native) PE DLL: CrossOver ships builtin d3d12/dxgi of its own, and Wine searches its
# own DLL directory before WINEDLLPATH, so ours are loaded as native with a DLL override instead.
# Only m4dxbridge.dll needs to be a builtin (it owns the unix library).
dxgi_dll = shared_library('dxgi', 'dxgi_main.cpp', 'stereo_win.cpp',
  name_prefix : '',
  dependencies : [m4dxbridge_dep],
  vs_module_defs : 'dxgi.def',
  install : true,
  install_dir : pe_install_dir,
)
