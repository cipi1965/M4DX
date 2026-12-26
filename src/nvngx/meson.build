# SPDX-License-Identifier: LGPL-3.0-or-later
# nvngx.dll: DLSS Super Resolution -> Metal temporal scaler (see nvngx_main.cpp). A plain PE DLL that only talks to
# M4DX's d3d12.dll through COM interfaces (no unix calls of its own). Selected with the DLL override nvngx=n.
nvngx_dll = shared_library('nvngx', 'nvngx_main.cpp',
  name_prefix : '',
  include_directories : m4dx_inc,
  link_args : ['-ldxguid'],
  vs_module_defs : 'nvngx.def',
  install : true,
  install_dir : pe_install_dir,
)
