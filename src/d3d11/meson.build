# SPDX-License-Identifier: LGPL-3.0-or-later
# A native PE DLL like d3d12/dxgi (selected with a DLL override): a stub that reports no D3D11
# device, so CrossOver's builtin d3d11.dll (D3DMetal) never loads next to our DXGI.
d3d11_dll = shared_library('d3d11', 'd3d11_main.cpp',
  name_prefix : '',
  dependencies : [m4dxbridge_dep],
  vs_module_defs : 'd3d11.def',
  install : true,
  install_dir : pe_install_dir,
)
