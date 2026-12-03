/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * M4DX wire format between the PE side (m4dxbridge.dll) and the unix side (m4dxbridge.so).
 *
 * This header is the single source of truth: the Rust bindings in src/unix are generated
 * from it with bindgen. Rules (see research/decisions.md, "Target platforms"):
 *   - fixed-size types only; every pointer crosses as uint64_t;
 *   - no bitfields, no enums in structs (use uint32_t), explicit padding;
 *   - struct sizes are checked with static asserts on both sides.
 */
#ifndef M4DX_UNIXCALLS_H
#define M4DX_UNIXCALLS_H

#include <stdint.h>

#define M4DX_WIRE_VERSION 1u

/* Unix call codes: index into __wine_unix_call_funcs. Append only. */
enum m4dx_unix_call {
    M4DX_CALL_PROBE = 0,
    M4DX_CALL_COUNT
};

/* M4DX_CALL_PROBE: ask the unix side what it is running on. */
struct m4dx_probe_params {
    uint32_t wire_version;      /* in:  M4DX_WIRE_VERSION of the PE side */
    uint32_t unix_wire_version; /* out: M4DX_WIRE_VERSION of the unix side */
    uint32_t metal4;            /* out: 1 if MTLGPUFamilyMetal4 is supported */
    uint32_t unix_arch;         /* out: 1 = x86_64, 2 = aarch64 */
    char device_name[128];      /* out: MTLDevice.name, NUL-terminated UTF-8 */
};

#ifdef __cplusplus
#define M4DX_STATIC_ASSERT(c, m) static_assert(c, m)
#else
#define M4DX_STATIC_ASSERT(c, m) _Static_assert(c, m)
#endif
M4DX_STATIC_ASSERT(sizeof(struct m4dx_probe_params) == 144, "m4dx_probe_params layout");

#endif /* M4DX_UNIXCALLS_H */
