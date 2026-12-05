# SPDX-License-Identifier: LGPL-3.0-or-later
# m4dx/build_id.h: the build id of this tree (tools/build-id.sh), checked against the unix side's at
# startup. vcs_tag reruns the script on every build and rewrites the header only when the id changes.
m4dx_build_id_h = vcs_tag(
  command : [find_program(meson.project_source_root() / 'tools/build-id.sh')],
  input : 'build_id.h.in',
  output : 'build_id.h',
  fallback : 'unknown',
)
