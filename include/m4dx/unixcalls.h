/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * M4DX wire format between the PE side (m4dxbridge.dll) and the unix side (m4dxbridge.so).
 *
 * This header is the single source of truth: the Rust bindings in src/unix are generated
 * from it with bindgen. Rules (see research/decisions.md, "Target platforms"):
 *   - fixed-size types only; every pointer and object handle crosses as uint64_t;
 *   - no bitfields, no enums in structs (use uint32_t), explicit padding;
 *   - struct sizes are checked with static asserts on both sides.
 *
 * Object handles are opaque uint64_t values owned by the unix side; 0 means "none".
 */
#ifndef M4DX_UNIXCALLS_H
#define M4DX_UNIXCALLS_H

#include <stdint.h>

#define M4DX_WIRE_VERSION 2u

/* Unix call codes: index into __wine_unix_call_funcs. Append only. */
enum m4dx_unix_call {
    M4DX_CALL_PROBE = 0,
    M4DX_CALL_DEVICE_CREATE,
    M4DX_CALL_OBJECT_RELEASE,
    M4DX_CALL_QUEUE_CREATE,
    M4DX_CALL_TEXTURE_CREATE,
    M4DX_CALL_SWAPCHAIN_CREATE,
    M4DX_CALL_SWAPCHAIN_PRESENT,
    M4DX_CALL_QUEUE_SUBMIT,
    M4DX_CALL_FENCE_CREATE,
    M4DX_CALL_QUEUE_SIGNAL,
    M4DX_CALL_QUEUE_WAIT,
    M4DX_CALL_FENCE_GET,
    M4DX_CALL_FENCE_WAIT,
    M4DX_CALL_DEBUG_READ_PIXEL,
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

/* M4DX_CALL_DEVICE_CREATE */
struct m4dx_device_create_params {
    uint64_t device;            /* out */
    uint64_t dedicated_video_memory; /* out: recommendedMaxWorkingSetSize */
    uint32_t metal4;            /* out */
    uint32_t pad;
    char name[128];             /* out */
};

/* M4DX_CALL_OBJECT_RELEASE: any handle. */
struct m4dx_object_release_params {
    uint64_t handle;
};

/* M4DX_CALL_QUEUE_CREATE */
struct m4dx_queue_create_params {
    uint64_t device;            /* in */
    uint32_t type;              /* in: D3D12_COMMAND_LIST_TYPE */
    uint32_t pad;
    uint64_t queue;             /* out */
};

/* M4DX_CALL_TEXTURE_CREATE: committed 2D texture. */
struct m4dx_texture_create_params {
    uint64_t device;            /* in */
    uint32_t width, height;     /* in */
    uint32_t dxgi_format;       /* in: DXGI_FORMAT */
    uint32_t flags;             /* in: M4DX_TEXTURE_* */
    uint64_t texture;           /* out */
};
#define M4DX_TEXTURE_RENDER_TARGET   0x1u
#define M4DX_TEXTURE_UNORDERED       0x2u
#define M4DX_TEXTURE_DEPTH_STENCIL   0x4u

/* M4DX_CALL_SWAPCHAIN_CREATE: also creates the back buffers (our own textures). */
#define M4DX_MAX_BACK_BUFFERS 16
struct m4dx_swapchain_create_params {
    uint64_t device;            /* in */
    uint64_t queue;             /* in */
    uint64_t hwnd;              /* in: HWND value */
    uint32_t width, height;     /* in */
    uint32_t dxgi_format;       /* in */
    uint32_t buffer_count;      /* in: 1..M4DX_MAX_BACK_BUFFERS */
    uint64_t swapchain;         /* out */
    uint64_t back_buffers[M4DX_MAX_BACK_BUFFERS]; /* out: texture handles */
};

/* M4DX_CALL_SWAPCHAIN_PRESENT: copies back buffer `index` to the next drawable and presents it. */
struct m4dx_swapchain_present_params {
    uint64_t swapchain;         /* in */
    uint32_t index;             /* in */
    uint32_t sync_interval;     /* in: 0 = no vsync */
};

/* M4DX_CALL_QUEUE_SUBMIT: one ExecuteCommandLists. `lists` points at `count` m4dx_cmd_list. */
struct m4dx_cmd_list {
    uint64_t data;              /* pointer to the recorded command stream */
    uint64_t size;              /* bytes */
};
struct m4dx_queue_submit_params {
    uint64_t queue;             /* in */
    uint64_t lists;             /* in: pointer to struct m4dx_cmd_list[count] */
    uint32_t count;             /* in */
    uint32_t pad;
};

/* M4DX_CALL_FENCE_CREATE: an ID3D12Fence (MTLSharedEvent). */
struct m4dx_fence_create_params {
    uint64_t device;            /* in */
    uint64_t initial_value;     /* in */
    uint64_t fence;             /* out */
};

/* M4DX_CALL_QUEUE_SIGNAL / M4DX_CALL_QUEUE_WAIT: GPU-timeline signal / wait. */
struct m4dx_queue_fence_params {
    uint64_t queue;             /* in */
    uint64_t fence;             /* in */
    uint64_t value;             /* in */
};

/* M4DX_CALL_FENCE_GET */
struct m4dx_fence_get_params {
    uint64_t fence;             /* in */
    uint64_t value;             /* out: completed value */
};

/* M4DX_CALL_FENCE_WAIT: blocks the calling thread until the value is reached or timeout. */
struct m4dx_fence_wait_params {
    uint64_t fence;             /* in */
    uint64_t value;             /* in */
    uint32_t timeout_ms;        /* in: 0xffffffff = infinite */
    uint32_t reached;           /* out: 1 if reached */
};

/* M4DX_CALL_DEBUG_READ_PIXEL: test hook; waits for the GPU and reads one texel as RGBA8. */
struct m4dx_debug_read_pixel_params {
    uint64_t texture;           /* in */
    uint32_t x, y;              /* in */
    uint8_t rgba[4];            /* out */
    uint32_t pad;
};

/*
 * Command stream recorded by ID3D12GraphicsCommandList, consumed by M4DX_CALL_QUEUE_SUBMIT.
 * A sequence of records; each starts with this header and is padded to 8 bytes.
 */
struct m4dx_cmd_header {
    uint16_t op;                /* M4DX_OP_* */
    uint16_t pad;
    uint32_t size;              /* total record size in bytes, including the header */
};
enum m4dx_cmd_op {
    M4DX_OP_NOP = 0,
    M4DX_OP_BARRIER,            /* struct m4dx_cmd_barrier (recorded; hazards are tracked later) */
    M4DX_OP_CLEAR_RTV,          /* struct m4dx_cmd_clear_rtv */
};
struct m4dx_cmd_barrier {
    struct m4dx_cmd_header h;
    uint64_t texture;
    uint32_t state_before, state_after; /* D3D12_RESOURCE_STATES */
};
struct m4dx_cmd_clear_rtv {
    struct m4dx_cmd_header h;
    uint64_t texture;
    float rgba[4];
    uint32_t dxgi_format;       /* RTV format */
    uint32_t mip, slice;
    uint32_t pad;
};

#ifdef __cplusplus
#define M4DX_STATIC_ASSERT(c, m) static_assert(c, m)
#else
#define M4DX_STATIC_ASSERT(c, m) _Static_assert(c, m)
#endif
M4DX_STATIC_ASSERT(sizeof(struct m4dx_probe_params) == 144, "m4dx_probe_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_swapchain_create_params) == 176, "m4dx_swapchain_create_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_header) == 8, "m4dx_cmd_header layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_clear_rtv) == 48, "m4dx_cmd_clear_rtv layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_barrier) == 24, "m4dx_cmd_barrier layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_debug_read_pixel_params) == 24, "m4dx_debug_read_pixel_params layout");

#endif /* M4DX_UNIXCALLS_H */
