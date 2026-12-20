# SPDX-License-Identifier: LGPL-3.0-or-later
# ffx_fsr2_api_x64.dll: FSR 2 -> Metal temporal scaler (see fsr2_main.cpp). One DLL with both the API and the D3D12
# backend exports; install a copy under each name the game loads (ffx_fsr2_api_x64.dll + ffx_fsr2_api_dx12_x64.dll,
# or the game's Unreal module names). Talks to M4DX's d3d12.dll only through COM interfaces.
fsr2_dll = shared_library('ffx_fsr2_api_x64', 'fsr2_main.cpp',
  name_prefix : '',
  include_directories : m4dx_inc,
  link_args : ['-ldxguid'],
  vs_module_defs : 'fsr2.def',
  install : true,
  install_dir : windows_dir,
)
