# SPDX-License-Identifier: LGPL-3.0-or-later
executable('fenceevents', 'fenceevents.cpp',
  dependencies : m4dxbridge_dep,
  link_args : ['-ld3d12'],
  install : true,
  install_dir : 'tests',
)
executable('longwait', 'longwait.cpp',
  dependencies : m4dxbridge_dep,
  link_args : ['-ld3d12'],
  install : true,
  install_dir : 'tests',
)
executable('gatepatterns', 'gatepatterns.cpp',
  dependencies : m4dxbridge_dep,
  link_args : ['-ld3d12', '-ldxgi', '-luser32'],
  install : true,
  install_dir : 'tests',
)
