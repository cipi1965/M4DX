# SPDX-License-Identifier: LGPL-3.0-or-later
m4dxbridge_dll = shared_library('m4dxbridge', 'main.c',
  name_prefix : '',
  include_directories : m4dx_inc,
  dependencies : [lib_winecrt0, lib_ntdll],
  vs_module_defs : 'm4dxbridge.def',
  install : true,
  install_dir : pe_install_dir,
)

# Mark it as a Wine builtin DLL: only builtins may load a unix library.
custom_target('m4dxbridge_builtin',
  input : m4dxbridge_dll,
  output : 'm4dxbridge.dll.builtin-stamp',
  command : [winebuild, '--builtin', '@INPUT@'],
  build_by_default : true,
  capture : true,
)

m4dxbridge_dep = declare_dependency(link_with : m4dxbridge_dll, include_directories : m4dx_inc,
  sources : m4dx_build_id_h)
