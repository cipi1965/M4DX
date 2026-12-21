# SPDX-License-Identifier: LGPL-3.0-or-later
# A plain (native) PE DLL: CrossOver ships builtin d3d12/dxgi of its own, and Wine searches its
# own DLL directory before WINEDLLPATH, so ours are loaded as native with a DLL override instead.
# Only m4dxbridge.dll needs to be a builtin (it owns the unix library).
d3d12_dll = shared_library('d3d12', 'd3d12_main.cpp', 'rootsig.cpp',
  name_prefix : '',
  dependencies : [m4dxbridge_dep],
  vs_module_defs : 'd3d12.def',
  install : true,
  install_dir : pe_install_dir,
)
