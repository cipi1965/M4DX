/* SPDX-License-Identifier: LGPL-3.0-or-later */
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

#define M4DX_WIRE_VERSION 36u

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
    M4DX_CALL_BUFFER_CREATE,
    M4DX_CALL_ROOTSIG_CREATE,
    M4DX_CALL_PIPELINE_CREATE_GRAPHICS,
    M4DX_CALL_SAMPLER_CREATE,
    M4DX_CALL_VIEW_CREATE,
    M4DX_CALL_PIPELINE_CREATE_COMPUTE,
    M4DX_CALL_HEAP_CREATE,
    M4DX_CALL_ALLOCATION_INFO,
    M4DX_CALL_BUFFER_VIEW_CREATE,
    M4DX_CALL_SWAPCHAIN_RESIZE,
    M4DX_CALL_TEXTURE_RW,
    M4DX_CALL_ALLOCATOR_CREATE,
    M4DX_CALL_ALLOCATOR_RESET,
    M4DX_CALL_LIST_ENCODE,
    M4DX_CALL_LIST_RELEASE,
    M4DX_CALL_GPU_TIMESTAMP,
    M4DX_CALL_FENCE_NOTIFY,         /* wire v29 */
    M4DX_CALL_FENCE_NOTIFY_WAIT,    /* wire v29 */
    M4DX_CALL_STEREO_OUTPUT,        /* wire v32 */
    M4DX_CALL_OUTPUT_HDR,           /* wire v33 */
    M4DX_CALL_SWAPCHAIN_COLORSPACE, /* wire v33 */
    M4DX_CALL_HOST_MEMORY_IN_USE,   /* wire v35 */
    M4DX_CALL_UPSCALE_RELEASE,      /* wire v36 */
    M4DX_CALL_COUNT
};

/* M4DX_CALL_PROBE: ask the unix side what it is running on, and check that both halves come from the
 * same build (d3d12.dll and dxgi.dll probe once before their first device/factory). The fields up to
 * device_name keep their wire v27 layout, so a unix side of another wire version can still report its
 * own version (it then returns STATUS_NOT_SUPPORTED and touches nothing after device_name).
 * Build ids are tools/build-id.sh's string (`git describe --always --dirty`, plus a diff hash when
 * dirty), compared as whole strings. A mismatch returns M4DX_STATUS_MIXED_BUILDS unless the process
 * has M4DX_ALLOW_MIXED_BUILDS=1. */
#define M4DX_BUILD_ID_LEN 64
#define M4DX_STATUS_MIXED_BUILDS 0xC0000059u /* STATUS_REVISION_MISMATCH */
struct m4dx_probe_params {
    uint32_t wire_version;      /* in:  M4DX_WIRE_VERSION of the PE side */
    uint32_t unix_wire_version; /* out: M4DX_WIRE_VERSION of the unix side */
    uint32_t metal4;            /* out: 1 if MTLGPUFamilyMetal4 is supported */
    uint32_t unix_arch;         /* out: 1 = x86_64, 2 = aarch64 */
    char device_name[128];      /* out: MTLDevice.name, NUL-terminated UTF-8 */
    /* wire v28 */
    char pe_build_id[M4DX_BUILD_ID_LEN];   /* in:  M4DX_BUILD_ID of the calling PE DLL */
    char pe_path[260];          /* in:  that DLL's path (GetModuleFileName), for the mismatch message */
    uint32_t mixed;             /* out: 1 if the ids differ (refused, or allowed by M4DX_ALLOW_MIXED_BUILDS=1) */
    char unix_build_id[M4DX_BUILD_ID_LEN]; /* out: M4DX_BUILD_ID of the unix side */
    char unix_path[512];        /* out: path of the loaded unix library */
};

/* M4DX_CALL_DEVICE_CREATE */
/* m4dx_device_create_params.flags: features the unix side turned on for this device. */
/* Shaders bound typed buffer accesses by the element count in the descriptor (DXIL rewrite
 * M4DX_REWRITE_TYPED_BOUNDS), so small typed views may share one Metal texture-buffer view. */
#define M4DX_DEVICE_TYPED_BOUNDS (1u << 0)
#define M4DX_DEVICE_CUSTOM_BORDER (1u << 1) /* custom sampler border colours (M4DX_CUSTOM_BORDER=1) */
/* Shaders get the typed-pad rewrite (M4DX_REWRITE_TYPED_PAD): without it (an old libdxilconv, or
 * M4DX_TYPED_PAD=0) typed buffer views at an unaligned element read the wrong elements. */
#define M4DX_DEVICE_TYPED_PAD (1u << 2)
struct m4dx_device_create_params {
    uint64_t device;            /* out */
    uint64_t dedicated_video_memory; /* out: recommendedMaxWorkingSetSize */
    uint32_t metal4;            /* out */
    uint32_t flags;             /* out: M4DX_DEVICE_* */
    char name[128];             /* out */
    uint64_t timestamp_frequency; /* out: GPU timestamp ticks per second (query timestamps) */
};

/* M4DX_CALL_GPU_TIMESTAMP: the GPU timestamp now (clock calibration). */
struct m4dx_gpu_timestamp_params {
    uint64_t device;
    uint64_t gpu;               /* out */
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
    uint32_t mip_levels;        /* in: 0 = 1 */
    uint32_t array_size;        /* in: 0 = 1 (array texture when > 1); depth for 3D */
    uint64_t resource_id;       /* out: MTLTexture.gpuResourceID (for SRV/UAV descriptors) */
    uint32_t dimension;         /* in: D3D12_RESOURCE_DIMENSION (0 = TEXTURE2D) */
    uint32_t sample_count;      /* in: 0 = 1 */
    uint64_t heap;              /* in: placed resource: heap handle (0 = committed) */
    uint64_t heap_offset;       /* in */
};
#define M4DX_TEXTURE_RENDER_TARGET   0x1u
#define M4DX_TEXTURE_UNORDERED       0x2u
#define M4DX_TEXTURE_DEPTH_STENCIL   0x4u
#define M4DX_TEXTURE_CPU_ACCESS      0x8u /* custom heap with a CPU page property: shared storage (Read/WriteToSubresource) */
#define M4DX_TEXTURE_SIMULTANEOUS    0x10u /* D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS (may reach UNORDERED_ACCESS
                                            * without a barrier: never M4DX_RT_COMPRESS, src/unix/src/rtc.rs) */

/* M4DX_CALL_TEXTURE_RW: ID3D12Resource::WriteToSubresource / ReadFromSubresource on a texture
 * created with M4DX_TEXTURE_CPU_ACCESS. `data` is a PE pointer; pitches are in bytes. */
struct m4dx_texture_rw_params {
    uint64_t texture;           /* in */
    uint64_t data;              /* in: source (write) or destination (read) */
    uint32_t row_pitch, depth_pitch;
    uint32_t mip, slice;
    uint32_t x, y, z, w, h, d;  /* in: box */
    uint32_t write;             /* in: 1 = write to the texture, 0 = read from it */
    uint32_t pad;
};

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

/* M4DX_CALL_STEREO_OUTPUT (wire v32; research/stereo.md): dxgi.dll tells the unix side that the stereo
 * output geometry is on (M4DX_STEREO set and the user32 hooks installed for a side-by-side monitor), before
 * its first swapchain. Only then are drawables `eyes` back buffers wide; without this call they stay one
 * back buffer wide whatever M4DX_STEREO says, so the two sides cannot disagree. Never made with
 * M4DX_STEREO unset. Not recorded by frame capture. */
struct m4dx_stereo_output_params {
    uint32_t eyes;              /* in: 2 */
    uint32_t hooks;             /* in: user32 imports patched (for the log) */
    int32_t monitor_x, monitor_y; /* in: the SBS monitor (real coordinates, for the log) */
    uint32_t monitor_w, monitor_h;
    uint32_t eye_w;             /* in: the width the game is told */
    uint32_t pad;
};

/* M4DX_CALL_OUTPUT_HDR (wire v33, research/hdr.md): the EDR capabilities of the macOS screen showing a DXGI
 * output, for IDXGIOutput6::GetDesc1 with M4DX_HDR=1 (never made without it). The screen is the NSScreen whose
 * frame, in Wine's virtual-screen coordinates (points or pixels), is `x, y, w, h`; else the main screen. Without
 * AppKit in the process (frame replay) nothing is found. Not recorded by frame capture. */
#define M4DX_OUTPUT_HDR_FOUND 1u        /* a screen was found */
#define M4DX_OUTPUT_HDR_MATCHED 2u      /* ... by its frame (else the main screen) */
#define M4DX_OUTPUT_HDR_EDR 4u          /* it can show EDR values above 1.0 (max_potential_edr > 1) */
#define M4DX_OUTPUT_HDR_PRIMARIES 8u    /* primaries/white come from the screen's ICC profile */
struct m4dx_output_hdr_params {
    int32_t x, y;               /* in: the monitor rect */
    uint32_t w, h;
    uint32_t flags;             /* out: M4DX_OUTPUT_HDR_* */
    float max_potential_edr;    /* out: NSScreen maximumPotentialExtendedDynamicRangeColorComponentValue */
    float max_reference_edr;    /* out: maximumReferenceExtendedDynamicRangeColorComponentValue (0: no reference preset) */
    float max_edr;              /* out: maximumExtendedDynamicRangeColorComponentValue (the headroom right now) */
    float primaries[8];         /* out: CIE 1931 xy of red, green, blue, white */
    uint32_t screen_index;      /* out: index in NSScreen.screens */
    uint32_t pad;
};

/* M4DX_CALL_SWAPCHAIN_COLORSPACE (wire v33, research/hdr.md): IDXGISwapChain3::SetColorSpace1 and
 * IDXGISwapChain4::SetHDRMetaData with M4DX_HDR=1 (never made without it). Configures the swapchain's
 * CAMetalLayer: G22_NONE_P709 = SDR (no EDR, and the colorspace CAMetalLayer itself picks for the pixel format:
 * sRGB, or extended linear sRGB for RGBA16Float; i.e. as without the call); G2084_NONE_P2020 (RGB10A2
 * drawable) = kCGColorSpaceITUR_2100_PQ + EDR + CAEDRMetadata from the HDR10 metadata, if any;
 * G10_NONE_P709 (RGBA16Float drawable) = kCGColorSpaceExtendedLinearSRGB + EDR. The out fields read the layer
 * back after every op (QUERY changes nothing: the test hook). Not recorded by frame capture. */
#define M4DX_COLORSPACE_OP_QUERY 0u
#define M4DX_COLORSPACE_OP_SET 1u       /* color_space */
#define M4DX_COLORSPACE_OP_HDR10 2u     /* has_hdr10 + the HDR10 fields (has_hdr10 0: no metadata) */
#define M4DX_LAYER_CS_NONE 0u           /* layer colorspace nil */
#define M4DX_LAYER_CS_PQ 1u             /* kCGColorSpaceITUR_2100_PQ */
#define M4DX_LAYER_CS_LINEAR_SRGB 2u    /* kCGColorSpaceExtendedLinearSRGB */
#define M4DX_LAYER_CS_SRGB 3u           /* kCGColorSpaceSRGB */
#define M4DX_LAYER_CS_OTHER 4u
struct m4dx_swapchain_colorspace_params {
    uint64_t swapchain;         /* in */
    uint32_t op;                /* in: M4DX_COLORSPACE_OP_* */
    uint32_t color_space;       /* in (SET): DXGI_COLOR_SPACE_TYPE; out: the swapchain's (G22 after a reset) */
    uint32_t has_hdr10;         /* in (HDR10) */
    uint16_t hdr10_primaries[8];/* in: DXGI_HDR_METADATA_HDR10 Red, Green, Blue, WhitePoint xy (units of 0.00002) */
    uint32_t max_mastering;     /* in: nits */
    uint32_t min_mastering;     /* in: 0.0001 nits */
    uint16_t max_cll, max_fall; /* in: nits */
    uint32_t pixel_format;      /* out: the layer's MTLPixelFormat */
    uint32_t wants_edr;         /* out: wantsExtendedDynamicRangeContent */
    uint32_t layer_cs;          /* out: M4DX_LAYER_CS_* */
    uint32_t edr_metadata;      /* out: 1 when EDRMetadata is set */
};

/* M4DX_CALL_SWAPCHAIN_PRESENT: copies back buffer `index` to the next drawable and presents it. */
struct m4dx_swapchain_present_params {
    uint64_t swapchain;         /* in */
    uint32_t index;             /* in */
    uint32_t sync_interval;     /* in: 0 = no vsync */
};

/* M4DX_CALL_QUEUE_SUBMIT: one ExecuteCommandLists. `lists` points at `count` m4dx_cmd_list.
 * Encode at Close (wire v20): `enc` is the list's LIST_ENCODE result, or 0. The stream is always passed too, so the
 * unix side can encode at submit instead (enc 0, a deferred list, a 2nd+ submission, M4DX_ENCODE_AT_SUBMIT=1). */
struct m4dx_cmd_list {
    uint64_t data;              /* pointer to the recorded command stream (valid until the list's next Reset/Release) */
    uint64_t size;              /* bytes */
    uint64_t enc;               /* LIST_ENCODE handle, or 0 */
};
struct m4dx_queue_submit_params {
    uint64_t queue;             /* in */
    uint64_t lists;             /* in: pointer to struct m4dx_cmd_list[count] */
    uint32_t count;             /* in */
    uint32_t pad;
};

/* M4DX_CALL_ALLOCATOR_CREATE: an ID3D12CommandAllocator (MTL4CommandAllocator + upload arena for list contents).
 * Destroyed with M4DX_CALL_OBJECT_RELEASE. */
struct m4dx_allocator_create_params {
    uint64_t device;            /* in */
    uint32_t list_type;         /* in: D3D12_COMMAND_LIST_TYPE */
    uint32_t pad;
    uint64_t allocator;         /* out: 0 on failure (the PE side then never calls LIST_ENCODE) */
};

/* M4DX_CALL_ALLOCATOR_RESET: ID3D12CommandAllocator::Reset. D3D12 guarantees the GPU is done with the allocator's
 * lists and none is recording (checked on the PE side), so both the MTL4 allocator and the arena are reset. */
struct m4dx_allocator_reset_params {
    uint64_t allocator;         /* in */
};

/* M4DX_CALL_LIST_ENCODE: called from ID3D12GraphicsCommandList::Close on the app's thread (concurrently with other
 * lists). Encodes the stream into MTL4 command buffers from `allocator`. Returns one reference to `enc`, owned by the
 * PE list until M4DX_CALL_LIST_RELEASE; QUEUE_SUBMIT takes its own until the GPU is done. A list that has to wait
 * for the GPU mid-stream may come back "deferred" (an enc the submit encodes from the stream); that's invisible to
 * the PE side. */
struct m4dx_list_encode_params {
    uint64_t allocator;         /* in */
    uint64_t data;              /* in: pointer to the recorded command stream */
    uint64_t size;              /* in: bytes */
    uint32_t list_type;         /* in: D3D12_COMMAND_LIST_TYPE */
    uint32_t pad;
    uint64_t enc;               /* out: 0 = not encoded (the submit encodes from the stream) */
};

/* M4DX_CALL_LIST_RELEASE: drops the PE list's reference to an enc (list Reset / Release). */
struct m4dx_list_release_params {
    uint64_t enc;               /* in */
};

/* M4DX_CALL_UPSCALE_RELEASE: the app released a DLSS feature (m4dx_cmd_upscale.feature). Its scaler goes once the GPU is past the last use. */
struct m4dx_upscale_release_params {
    uint64_t feature;           /* in */
};

/* M4DX_CALL_FENCE_CREATE: an ID3D12Fence (MTLSharedEvent). */
struct m4dx_fence_create_params {
    uint64_t device;            /* in */
    uint64_t initial_value;     /* in */
    uint64_t fence;             /* out */
};

/* M4DX_CALL_QUEUE_SIGNAL / M4DX_CALL_QUEUE_WAIT: GPU-timeline signal / wait. SIGNAL with queue 0: a CPU
 * ID3D12Fence::Signal. WAIT with queue 0: the app released its last reference to the fence; the unix side lets every
 * waiter go once the GPU signals already issued on the fence have landed (value unused). */
struct m4dx_queue_fence_params {
    uint64_t queue;             /* in */
    uint64_t fence;             /* in */
    uint64_t value;             /* in */
};

/* M4DX_CALL_HOST_MEMORY_IN_USE (wire v35): whether a heap over the memory at `ptr` (heap_create_params.host_ptr) still exists
 * on the unix side. A released heap and its buffers live on until the GPU is done with everything submitted before;
 * Metal needs the pages mapped as long as its no-copy buffers exist. */
struct m4dx_host_memory_params {
    uint64_t device;            /* in: device handle (what the GPU is done with goes first), or 0 */
    uint64_t ptr;               /* in */
    uint64_t in_use;            /* out: 0 = the memory can be freed */
};

/* M4DX_CALL_FENCE_GET */
#define M4DX_FENCE_GET_REACHED 1u
struct m4dx_fence_get_params {
    uint64_t fence;             /* in */
    uint64_t value;             /* in: 0, or M4DX_FENCE_GET_REACHED; out: completed value. With REACHED the highest value
                                   the fence had since the last call with REACHED, if a rewind took it back since. */
};

/* M4DX_CALL_FENCE_WAIT: blocks the calling thread until the value is reached or timeout. */
struct m4dx_fence_wait_params {
    uint64_t fence;             /* in */
    uint64_t value;             /* in */
    uint32_t timeout_ms;        /* in: 0xffffffff = infinite */
    uint32_t reached;           /* out: 1 if reached */
};

/* M4DX_CALL_FENCE_NOTIFY (wire v29): ask for a wake of the fence-event waiter (FENCE_NOTIFY_WAIT) once
 * the fence reaches `value`. Every request is one wake, however many there are for the same value; one
 * already reached wakes it at once. Kept across a fence rewind. Not recorded by frame captures. */
struct m4dx_fence_notify_params {
    uint64_t fence;             /* in */
    uint64_t value;             /* in */
};

/* M4DX_CALL_FENCE_NOTIFY_WAIT (wire v29): blocks until the process-wide wake count differs from `seq`
 * (a FENCE_NOTIFY value was reached since the caller last looked) or timeout. Returns STATUS_TIMEOUT
 * on timeout. The PE side's one fence-event thread waits here, then sets the events of every fence
 * value reached. Not recorded by frame captures. */
struct m4dx_fence_notify_wait_params {
    uint64_t seq;               /* in: the count last seen; out: the count now */
    uint32_t timeout_ms;        /* in: 0xffffffff = infinite */
    uint32_t pad;
};

/* M4DX_CALL_DEBUG_READ_PIXEL: test hook; waits for the GPU and reads one texel as RGBA8. */
struct m4dx_debug_read_pixel_params {
    uint64_t texture;           /* in */
    uint32_t x, y;              /* in */
    uint8_t rgba[4];            /* out */
    uint32_t pad;
};

/* M4DX_CALL_BUFFER_CREATE: committed buffer. GPU VA = Metal gpuAddress. Upload/readback heaps
 * are shared storage; `cpu_ptr` is directly usable by the PE side (same address space). */
#define M4DX_HEAP_DEFAULT  1u
#define M4DX_HEAP_UPLOAD   2u
#define M4DX_HEAP_READBACK 3u
struct m4dx_buffer_create_params {
    uint64_t device;            /* in */
    uint64_t size;              /* in: bytes */
    uint32_t heap;              /* in: M4DX_HEAP_* (ignored for placed buffers: the heap's type) */
    uint32_t pad;
    uint64_t buffer;            /* out */
    uint64_t gpu_va;            /* out */
    uint64_t cpu_ptr;           /* out: 0 for the default heap */
    uint64_t placed_heap;       /* in: heap handle (0 = committed) */
    uint64_t heap_offset;       /* in */
};

/* M4DX_CALL_BUFFER_VIEW_CREATE: a texture-buffer view of a buffer range, for typed buffer SRV/UAVs and
 * UAV counters (MSC: IRDescriptorTableEntry.textureViewID + element offset in the metadata). Metal
 * needs 16-byte aligned views, so the view starts at offset & ~15 and `pad_elements` says where the
 * requested range begins inside it. */
struct m4dx_buffer_view_create_params {
    uint64_t buffer;            /* in: unix buffer handle */
    uint64_t offset;            /* in: bytes */
    uint32_t elements;          /* in */
    uint32_t dxgi_format;       /* in: element format (R32_UINT for counters) */
    uint32_t writable;          /* in: UAV */
    uint32_t pad_elements;      /* out */
    uint64_t view;              /* out: handle */
    uint64_t resource_id;       /* out */
};

/* M4DX_CALL_SWAPCHAIN_RESIZE: IDXGISwapChain::ResizeBuffers (the old back buffers must be released). */
struct m4dx_swapchain_resize_params {
    uint64_t swapchain;         /* in */
    uint32_t width, height;     /* in */
    uint32_t dxgi_format;       /* in */
    uint32_t buffer_count;      /* in */
    uint64_t back_buffers[M4DX_MAX_BACK_BUFFERS]; /* out: new texture handles */
};

/* M4DX_CALL_HEAP_CREATE: an ID3D12Heap, as a placement MTLHeap; or, with host_ptr, over existing
 * application memory (OpenExistingHeapFromAddress: page-aligned, size bytes; buffers only). */
struct m4dx_heap_create_params {
    uint64_t device;            /* in */
    uint64_t size;              /* in: bytes */
    uint32_t heap;              /* in: M4DX_HEAP_* */
    uint32_t pad;
    uint64_t out_heap;          /* out */
    uint64_t host_ptr;          /* in: 0, or the memory to wrap */
};

/* M4DX_CALL_ALLOCATION_INFO: size and alignment of a resource placed in a heap. */
struct m4dx_allocation_info_params {
    uint64_t device;            /* in */
    uint32_t dimension;         /* in: D3D12_RESOURCE_DIMENSION */
    uint32_t dxgi_format;       /* in */
    uint64_t width;             /* in: bytes for buffers */
    uint32_t height, depth_or_array, mip_levels, sample_count;
    uint32_t flags;             /* in: M4DX_TEXTURE_* */
    uint32_t heap;              /* in: M4DX_HEAP_* */
    uint64_t size, alignment;   /* out */
};

/* M4DX_CALL_SAMPLER_CREATE: an MTLSamplerState usable from argument buffers (D3D12_SAMPLER_DESC). */
struct m4dx_sampler_create_params {
    uint64_t device;            /* in */
    uint32_t filter, address_u, address_v, address_w;
    float mip_lod_bias;
    uint32_t max_anisotropy, comparison_func;
    float border_color[4];
    float min_lod, max_lod;
    uint32_t pad;
    uint64_t sampler;           /* out: handle (keep alive while any descriptor refers to it) */
    uint64_t resource_id;       /* out: gpuResourceID, goes in IRDescriptorTableEntry.gpuVA */
};

/* M4DX_CALL_VIEW_CREATE: a texture view (format reinterpretation or mip/array subrange). */
struct m4dx_view_create_params {
    uint64_t texture;           /* in */
    uint32_t dxgi_format;       /* in */
    uint32_t first_mip, mip_count;   /* in: mip_count 0 = all remaining */
    uint32_t first_slice, slice_count; /* in: slice_count 0 = all remaining */
    uint32_t view_type;         /* in: M4DX_VIEW_* (what the shader declares) */
    uint32_t swizzle;           /* in: D3D12 Shader4ComponentMapping; 0 = identity (fills what was padding) */
    uint32_t uav;               /* in: 1 for an unordered-access view (M4DX_RT_COMPRESS points it at the texture's
                                 * ShaderWrite twin); 0 in captures made before it (fills what was padding) */
    uint64_t view;              /* out: handle (0 if the texture itself can be used) */
    uint64_t resource_id;       /* out */
};

#define M4DX_VIEW_1D         1u
#define M4DX_VIEW_1D_ARRAY   2u
#define M4DX_VIEW_2D         3u
#define M4DX_VIEW_2D_ARRAY   4u
#define M4DX_VIEW_3D         5u
#define M4DX_VIEW_CUBE       6u
#define M4DX_VIEW_CUBE_ARRAY 7u
#define M4DX_VIEW_2D_MS      8u

/* M4DX_CALL_ROOTSIG_CREATE: a root signature, flattened (always the 1.1 shape). */
struct m4dx_root_range {
    uint32_t type;              /* D3D12_DESCRIPTOR_RANGE_TYPE */
    uint32_t count;             /* NumDescriptors (0xffffffff = unbounded) */
    uint32_t base_register, space;
    uint32_t flags;             /* D3D12_DESCRIPTOR_RANGE_FLAGS */
    uint32_t offset;            /* OffsetInDescriptorsFromTableStart */
};
struct m4dx_root_param {
    uint32_t type;              /* D3D12_ROOT_PARAMETER_TYPE */
    uint32_t visibility;        /* D3D12_SHADER_VISIBILITY */
    uint32_t shader_register, space;   /* constants / root descriptors */
    uint32_t num_values;        /* 32-bit constants */
    uint32_t flags;             /* root descriptor flags */
    uint32_t first_range, range_count; /* tables: index into the range array */
};
struct m4dx_static_sampler {    /* same layout as D3D12_STATIC_SAMPLER_DESC (52 bytes) */
    uint32_t filter, address_u, address_v, address_w;
    float mip_lod_bias;
    uint32_t max_anisotropy, comparison_func, border_color;
    float min_lod, max_lod;
    uint32_t shader_register, space, visibility;
};
struct m4dx_rootsig_create_params {
    uint64_t device;            /* in */
    uint64_t params;            /* in: struct m4dx_root_param[param_count] */
    uint64_t ranges;            /* in: struct m4dx_root_range[range_count] */
    uint64_t samplers;          /* in: struct m4dx_static_sampler[sampler_count] */
    uint32_t param_count, range_count, sampler_count;
    uint32_t flags;             /* D3D12_ROOT_SIGNATURE_FLAGS */
    uint64_t rootsig;           /* out */
};

/* M4DX_CALL_PIPELINE_CREATE_GRAPHICS */
struct m4dx_input_element {
    char semantic[32];          /* lower-cased SemanticName + index, as MSC reflection names them (e.g. "position0") */
    uint32_t format;            /* DXGI_FORMAT */
    uint32_t slot;              /* InputSlot */
    uint32_t offset;            /* resolved AlignedByteOffset */
    uint32_t per_instance;      /* 1 = per-instance data */
    uint32_t step_rate;         /* InstanceDataStepRate */
    uint32_t semantic_index;    /* SemanticIndex (semantic = name + this index, in decimal) */
};
/* One D3D12_SO_DECLARATION_ENTRY. semantic[0] = 0: a gap of component_count components. */
struct m4dx_so_entry {
    char semantic[32];          /* SemanticName as given (case kept), without the index */
    uint32_t stream, semantic_index;
    uint32_t start_component, component_count, output_slot, pad;
};
struct m4dx_blend_rt {
    uint32_t enable;
    uint32_t src, dst, op, src_alpha, dst_alpha, op_alpha; /* D3D12_BLEND / D3D12_BLEND_OP */
    uint32_t write_mask;
};
struct m4dx_pipeline_create_graphics_params {
    uint64_t device;            /* in */
    uint64_t rootsig;           /* in: 0 = use the root signature embedded in the shaders */
    uint64_t vs, vs_size, ps, ps_size; /* in: shader containers (DXIL) */
    uint64_t gs, gs_size, hs, hs_size, ds, ds_size; /* in: optional stages; any of them makes an emulated (mesh) pipeline */
    uint64_t so_entries;        /* in: struct m4dx_so_entry[so_entry_count]; 0 = no stream output */
    uint32_t so_entry_count, so_rasterized_stream; /* D3D12_SO_NO_RASTERIZED_STREAM = 0xffffffff */
    uint32_t so_strides[4], so_stride_count, so_pad;
    uint64_t input;             /* in: struct m4dx_input_element[input_count] */
    uint32_t input_count;
    uint32_t topology_type;     /* D3D12_PRIMITIVE_TOPOLOGY_TYPE */
    uint32_t rt_count;
    uint32_t rt_formats[8];     /* DXGI_FORMAT */
    uint32_t dsv_format;
    uint32_t sample_count;
    uint32_t alpha_to_coverage;
    struct m4dx_blend_rt blend[8];
    uint32_t fill_mode, cull_mode, front_ccw;  /* D3D12_FILL_MODE, D3D12_CULL_MODE */
    int32_t depth_bias;
    float depth_bias_clamp, slope_scaled_depth_bias;
    uint32_t depth_clip;
    uint32_t depth_enable, depth_write, depth_func; /* D3D12_COMPARISON_FUNC */
    uint32_t stencil_enable, stencil_read_mask, stencil_write_mask; /* bits 0-7 front; with bit 16, bits 8-15 back (else = front) */
    uint32_t stencil_front[4], stencil_back[4];    /* fail, depth_fail, pass, func */
    uint32_t flags;             /* D3D12_PIPELINE_STATE_FLAGS (DYNAMIC_DEPTH_BIAS = 0x4: bias from RSSetDepthBias) */
    uint32_t sample_mask;       /* D3D12 SampleMask (UINT_MAX: all samples) */
    uint32_t strip_cut;         /* D3D12_INDEX_BUFFER_STRIP_CUT_VALUE: 0 disabled, 1 0xFFFF, 2 0xFFFFFFFF */
    uint64_t pipeline;          /* out */
    char error[256];            /* out: on failure */
};

/* M4DX_CALL_PIPELINE_CREATE_COMPUTE */
struct m4dx_pipeline_create_compute_params {
    uint64_t device;            /* in */
    uint64_t rootsig;           /* in: 0 = use the root signature embedded in the shader */
    uint64_t cs, cs_size;       /* in: shader container (DXIL) */
    uint64_t pipeline;          /* out */
    char error[256];            /* out: on failure */
};

/*
 * Command stream recorded by ID3D12GraphicsCommandList, consumed by M4DX_CALL_QUEUE_SUBMIT.
 * A sequence of records; each starts with this header and is padded to 8 bytes.
 */
struct m4dx_cmd_header {
    uint16_t op;                /* M4DX_OP_* */
    uint16_t flags;             /* M4DX_CMD_* */
    uint32_t size;              /* total record size in bytes, including the header */
};
/* Header flag: SetPredication doesn't apply (copies the layer records for ResolveQueryData). */
#define M4DX_CMD_UNPREDICATED 1u
/* Header flag (ResolveQueryData's copy): the destination is in a D3D12 READBACK heap, so no GPU work
 * reads it; the copy may run later in the command buffer (timestamps.rs). */
#define M4DX_CMD_READBACK_DST 2u
enum m4dx_cmd_op {
    M4DX_OP_NOP = 0,
    M4DX_OP_BARRIER,            /* struct m4dx_cmd_barrier (recorded; hazards are tracked later) */
    M4DX_OP_CLEAR_RTV,          /* struct m4dx_cmd_clear_rtv */
    M4DX_OP_SET_PIPELINE,       /* struct m4dx_cmd_set_handle */
    M4DX_OP_SET_RENDER_TARGETS, /* struct m4dx_cmd_set_render_targets */
    M4DX_OP_SET_VIEWPORTS,      /* struct m4dx_cmd_set_viewports */
    M4DX_OP_SET_SCISSORS,       /* struct m4dx_cmd_set_scissors */
    M4DX_OP_SET_TOPOLOGY,       /* struct m4dx_cmd_set_u32: D3D_PRIMITIVE_TOPOLOGY */
    M4DX_OP_SET_VERTEX_BUFFERS, /* struct m4dx_cmd_set_vertex_buffers */
    M4DX_OP_DRAW,               /* struct m4dx_cmd_draw */
    M4DX_OP_SET_ROOT_SIGNATURE, /* struct m4dx_cmd_root_handle */
    M4DX_OP_SET_DESCRIPTOR_HEAPS, /* struct m4dx_cmd_descriptor_heaps */
    M4DX_OP_SET_ROOT_TABLE,     /* struct m4dx_cmd_root_address (descriptor table GPU handle) */
    M4DX_OP_SET_ROOT_DESCRIPTOR,/* struct m4dx_cmd_root_address (root CBV/SRV/UAV GPU VA) */
    M4DX_OP_SET_ROOT_CONSTANTS, /* struct m4dx_cmd_root_constants */
    M4DX_OP_SET_INDEX_BUFFER,   /* struct m4dx_cmd_set_index_buffer */
    M4DX_OP_DRAW_INDEXED,       /* struct m4dx_cmd_draw_indexed */
    M4DX_OP_COPY_BUFFER,        /* struct m4dx_cmd_copy_buffer */
    M4DX_OP_COPY_BUFFER_TO_TEXTURE, /* struct m4dx_cmd_copy_buffer_to_texture */
    M4DX_OP_DISPATCH,           /* struct m4dx_cmd_dispatch */
    M4DX_OP_CLEAR_DSV,          /* struct m4dx_cmd_clear_dsv */
    M4DX_OP_COPY_TEXTURE_TO_BUFFER, /* struct m4dx_cmd_copy_buffer_to_texture (same fields, reverse direction) */
    M4DX_OP_COPY_TEXTURE,       /* struct m4dx_cmd_copy_texture */
    M4DX_OP_WRITE_QUERY,        /* struct m4dx_cmd_write_query */
    M4DX_OP_EXECUTE_INDIRECT,   /* struct m4dx_cmd_execute_indirect */
    M4DX_OP_CLEAR_UAV,          /* struct m4dx_cmd_clear_uav */
    M4DX_OP_SET_BLEND_FACTOR,   /* struct m4dx_cmd_blend_factor */
    M4DX_OP_SET_STENCIL_REF,    /* struct m4dx_cmd_set_u32 */
    M4DX_OP_RESOLVE,            /* struct m4dx_cmd_resolve */
    M4DX_OP_WRITE_IMMEDIATE,    /* struct m4dx_cmd_write_immediate */
    M4DX_OP_SET_PREDICATION,    /* struct m4dx_cmd_set_predication */
    M4DX_OP_SO_SET_TARGETS,     /* struct m4dx_cmd_so_targets */
    M4DX_OP_SET_DEPTH_BIAS,     /* struct m4dx_cmd_depth_bias */
    M4DX_OP_SET_STENCIL_REFS,   /* struct m4dx_cmd_stencil_refs */
    M4DX_OP_DISCARD,            /* struct m4dx_cmd_discard (wire v30) */
    M4DX_OP_UPSCALE,            /* struct m4dx_cmd_upscale (wire v34) */
};
/* Subresources whose contents became undefined: DiscardResource (whole subresources; regions with
 * rects aren't recorded), or the resources named by an aliasing barrier (recorded right after its
 * M4DX_OP_BARRIER). Textures only. The unix side may then skip loading (or storing) them in a
 * render pass; it never changes ordering. */
#define M4DX_DISCARD_RESOURCE    0u  /* DiscardResource */
#define M4DX_DISCARD_ALIAS_AFTER 1u  /* aliasing barrier: pResourceAfter becomes active */
#define M4DX_DISCARD_ALIAS_BEFORE 2u /* aliasing barrier: pResourceBefore stops being active */
#define M4DX_DISCARD_ALL 0xffffffffu /* mip: every subresource of the texture */
#define M4DX_DISCARD_SIMULTANEOUS 0x100u /* kind flag: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS (may be
                                          * promoted to UNORDERED_ACCESS without a barrier) */
struct m4dx_cmd_discard {
    struct m4dx_cmd_header h;
    uint64_t texture;           /* unix texture handle */
    uint32_t kind;              /* M4DX_DISCARD_* | M4DX_DISCARD_SIMULTANEOUS */
    uint32_t mip, slice;        /* mip == M4DX_DISCARD_ALL: the whole texture (slice, planes ignored) */
    uint32_t planes;            /* bit 0: colour or depth, bit 1: stencil */
};
/* RSSetDepthBias (ID3D12GraphicsCommandList9): the bias of pipelines created with
 * D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS. */
struct m4dx_cmd_depth_bias {
    struct m4dx_cmd_header h;
    float bias, clamp, slope, pad;
};
/* OMSetFrontAndBackStencilRef (ID3D12GraphicsCommandList8); OMSetStencilRef sets both. */
struct m4dx_cmd_stencil_refs {
    struct m4dx_cmd_header h;
    uint32_t front, back;
};
/* SetPredication: buffer 0 turns predication off. op: D3D12_PREDICATION_OP. */
struct m4dx_cmd_set_predication {
    struct m4dx_cmd_header h;
    uint64_t buffer;            /* unix buffer handle */
    uint64_t offset;
    uint32_t op, pad;
};
/* WriteBufferImmediate: one 32-bit store at a GPU address, in command order. */
struct m4dx_cmd_write_immediate {
    struct m4dx_cmd_header h;
    uint64_t gpu_va;
    uint32_t value, pad;
};
/* `compute` = 1 for the compute root signature/arguments, 0 for graphics. */
struct m4dx_cmd_root_handle {
    struct m4dx_cmd_header h;
    uint64_t handle;
    uint32_t compute, pad;
};
struct m4dx_cmd_descriptor_heaps {
    struct m4dx_cmd_header h;
    uint64_t resource_heap_va;  /* GPU address of the CBV/SRV/UAV heap, 0 if none */
    uint64_t sampler_heap_va;
};
struct m4dx_cmd_root_address {
    struct m4dx_cmd_header h;
    uint64_t gpu_va;
    uint32_t index, compute;
};
struct m4dx_cmd_root_constants {
    struct m4dx_cmd_header h;
    uint32_t index, compute;
    uint32_t offset, count;     /* in 32-bit values */
    uint32_t values[64];
};
struct m4dx_cmd_set_index_buffer {
    struct m4dx_cmd_header h;
    uint64_t gpu_va;
    uint32_t size, format;      /* DXGI_FORMAT_R16_UINT / R32_UINT */
};
struct m4dx_cmd_draw_indexed {
    struct m4dx_cmd_header h;
    uint32_t index_count, instance_count, start_index;
    int32_t base_vertex;
    uint32_t start_instance, pad;
};
struct m4dx_cmd_copy_buffer {
    struct m4dx_cmd_header h;
    uint64_t dst, src;          /* unix buffer handles */
    uint64_t dst_offset, src_offset, size;
};
struct m4dx_cmd_copy_buffer_to_texture {
    struct m4dx_cmd_header h;
    uint64_t src;               /* unix buffer handle */
    uint64_t src_offset;
    uint32_t row_pitch, rows_per_image;
    uint64_t dst;               /* unix texture handle */
    uint32_t mip, slice;
    uint32_t x, y, z, w, hgt, d;
    uint32_t plane;             /* depth-stencil textures: 0 depth, 1 stencil */
    uint32_t pad;
};
struct m4dx_cmd_set_handle {
    struct m4dx_cmd_header h;
    uint64_t handle;
};
struct m4dx_cmd_set_u32 {
    struct m4dx_cmd_header h;
    uint32_t value, pad;
};
struct m4dx_rt_view {
    uint64_t texture;
    uint32_t format, mip, slice;
    uint32_t slices;            /* layers the view covers from `slice` (>1: layered rendering via SV_RenderTargetArrayIndex) */
};
struct m4dx_cmd_set_render_targets {
    struct m4dx_cmd_header h;
    uint32_t count, has_depth; /* has_depth: bit 0 a DSV is bound; bits 1-2 its READ_ONLY_DEPTH/STENCIL flags */
    struct m4dx_rt_view rt[8];
    struct m4dx_rt_view depth;
};
struct m4dx_viewport { float x, y, w, h, min_depth, max_depth; };
struct m4dx_cmd_set_viewports {
    struct m4dx_cmd_header h;
    uint32_t count, pad;
    struct m4dx_viewport vp[16];
};
struct m4dx_rect { int32_t left, top, right, bottom; };
struct m4dx_cmd_set_scissors {
    struct m4dx_cmd_header h;
    uint32_t count, pad;
    struct m4dx_rect rect[16];
};
struct m4dx_vertex_buffer_view { uint64_t gpu_va; uint32_t size, stride; };
struct m4dx_cmd_set_vertex_buffers {
    struct m4dx_cmd_header h;
    uint32_t start, count;
    struct m4dx_vertex_buffer_view vb[32];
};
struct m4dx_cmd_draw {
    struct m4dx_cmd_header h;
    uint32_t vertex_count, instance_count, start_vertex, start_instance;
};
struct m4dx_cmd_barrier {
    struct m4dx_cmd_header h;
    uint64_t texture;
    uint32_t state_before, state_after; /* D3D12_RESOURCE_STATES */
};
/* The PE side appends these to every M4DX_OP_BARRIER record (h.size 32). Older captures have 24-byte
 * records: subresource ALL, flags 0. */
struct m4dx_cmd_barrier_ext {
    struct m4dx_cmd_barrier b;
    uint32_t subresource;       /* D3D12 subresource index of a transition, 0xffffffff = all */
    uint32_t flags;             /* D3D12_RESOURCE_BARRIER_FLAGS (split barriers: BEGIN_ONLY 1, END_ONLY 2) */
};
#define M4DX_COPY_ONE_PLANE 0x10000u
struct m4dx_cmd_copy_texture {
    struct m4dx_cmd_header h;
    uint64_t src, dst;          /* unix texture handles */
    uint32_t src_mip, src_slice, sx, sy, sz;
    uint32_t dst_mip, dst_slice, dx, dy, dz;
    uint32_t w, hgt, d;         /* 0 = the whole source subresource */
    uint32_t planes;            /* source plane | destination plane << 8 (depth-stencil: 0 depth, 1 stencil);
                                   M4DX_COPY_ONE_PLANE: only those planes (CopyTextureRegion), else every plane (CopyResource) */
};
/* EndQuery: writes one query result into the query heap's buffer (resolved with COPY_BUFFER). */
#define M4DX_QUERY_TIMESTAMP 1u     /* u64 nanoseconds (GetTimestampFrequency = 1 GHz) */
#define M4DX_QUERY_OCCLUSION 2u     /* u64 samples passed (conservative: never 0 yet) */
#define M4DX_QUERY_ZERO      3u     /* `size` zero bytes (pipeline / stream-output statistics) */
#define M4DX_QUERY_OCCLUSION_BEGIN 4u /* BeginQuery: zero the slot; following render passes count samples into it */
#define M4DX_QUERY_OCCLUSION_END   5u /* EndQuery (OCCLUSION): stop counting */
#define M4DX_QUERY_BINARY_END      6u /* EndQuery (BINARY_OCCLUSION): stop counting, store 0 or 1 */
#define M4DX_QUERY_SO_BEGIN        7u /* BeginQuery (SO_STATISTICS_STREAM0): snapshot the list's SO counters */
#define M4DX_QUERY_SO_END          8u /* EndQuery (SO_STATISTICS_STREAM0): store counters - snapshot */
#define M4DX_QUERY_PSTATS_BEGIN    9u /* BeginQuery (PIPELINE_STATISTICS[1]): zero the slot, start counting into it */
#define M4DX_QUERY_PSTATS_END     10u /* EndQuery (PIPELINE_STATISTICS[1]): stop counting (size: 88 or 112 bytes) */
struct m4dx_cmd_write_query {
    struct m4dx_cmd_header h;
    uint64_t buffer;            /* unix buffer handle of the query heap */
    uint64_t offset;            /* bytes */
    uint32_t kind, size;
};
/* ExecuteIndirect. D3D12's draw/dispatch argument structs have Metal's layout; each record holds
 * one at draw_offset. Signatures that also set root arguments carry patches: each copies `words`
 * 32-bit values from byte src_offset of the record into a per-command copy of the top-level
 * argument buffer, at root parameter root_index, word dest_word (root constants: the values;
 * root CBV/SRV/UAV: 2 words, the GPU address). */
#define M4DX_INDIRECT_DRAW         1u
#define M4DX_INDIRECT_DRAW_INDEXED 2u
#define M4DX_INDIRECT_DISPATCH     3u
#define M4DX_INDIRECT_MAX_PATCHES  8u
struct m4dx_indirect_patch {
    uint32_t root_index, dest_word, words, src_offset;
};
struct m4dx_cmd_execute_indirect {
    struct m4dx_cmd_header h;
    uint64_t args;              /* unix buffer handle */
    uint64_t args_offset;
    uint64_t count_buffer;      /* unix buffer handle, 0 = none */
    uint64_t count_offset;
    uint32_t kind, stride, max_count, draw_offset;
    uint32_t npatch, pad;
    struct m4dx_indirect_patch patch[M4DX_INDIRECT_MAX_PATCHES];
};
/* ClearUnorderedAccessView{Uint,Float}. Textures: the view's resource ID and shape; buffers: a range. */
#define M4DX_CLEAR_FLOAT 0u
#define M4DX_CLEAR_UINT  1u
#define M4DX_CLEAR_SINT  2u
struct m4dx_cmd_clear_uav {
    struct m4dx_cmd_header h;
    uint64_t texture;           /* unix texture handle (0 for buffers) */
    uint64_t view_id;           /* gpuResourceID of the UAV's texture view */
    uint64_t buffer_va, buffer_size; /* buffers: the bytes to fill */
    uint32_t values[4];         /* textures: bit patterns (floats for ClearUnorderedAccessViewFloat);
                                 * buffers: one element, packed in memory order (see elem_bytes) */
    uint32_t comp;              /* M4DX_CLEAR_*: the view format's component type */
    uint32_t view_type;         /* M4DX_VIEW_* */
    uint32_t mip, first_slice, slices;
    uint32_t elem_bytes;        /* buffers: element size of a typed view (1, 2, 4, 8, 12 or 16 bytes of
                                 * values repeated); 0: values[0] in every 32-bit word (raw/structured).
                                 * textures: 0, or the texel size (2, 4, 8) when values holds one packed
                                 * texel to write through an R16Uint/R32Uint/RG32Uint alias view */
    int32_t x, y;               /* textures: the clear rect (rect_w == 0: the whole view) */
    uint32_t rect_w, rect_h;
};
struct m4dx_cmd_blend_factor {
    struct m4dx_cmd_header h;
    float rgba[4];
};
/* ResolveSubresource: MSAA src -> single-sample dst (a render pass with a resolve store action). */
struct m4dx_cmd_resolve {
    struct m4dx_cmd_header h;
    uint64_t src, dst;          /* unix texture handles */
    uint32_t src_slice, dst_mip, dst_slice, format;
    /* ResolveSubresourceRegion: has_region = 1 resolves only src rect (left, top, right, bottom)
     * into dst at (dst_x, dst_y). */
    uint32_t has_region, dst_x, dst_y;
    uint32_t mode;              /* D3D12_RESOLVE_MODE: MIN/MAX and depth resolves run as shaders */
    int32_t rect[4];
};
/* SOSetTargets: views [start, start + count); a zero buffer_va unbinds the slot. */
struct m4dx_so_view { uint64_t buffer_va, size, filled_size_va; };
struct m4dx_cmd_so_targets {
    struct m4dx_cmd_header h;
    uint32_t start, count;
    struct m4dx_so_view views[4];
};
/* Temporal upscale (wire v34): DLSS Super Resolution calls from M4DX's nvngx.dll (src/nvngx), run with Metal's temporal
 * scaler. Texture handles (0 = none). Jitter in input pixels as the app passed it; motion vectors are scaled by
 * mv_scale into input pixels. mask (wire v36): where the current picture counts more than the history (1 = only the
 * current one), 0 = the app sends none. in_w/in_h: the feature's largest input size, content_w/h: this frame's (0 = in_w/in_h). */
#define M4DX_UPSCALE_HDR           1u
#define M4DX_UPSCALE_MV_LOW_RES    2u   /* motion vectors at input resolution (else output resolution) */
#define M4DX_UPSCALE_MV_JITTERED   4u
#define M4DX_UPSCALE_DEPTH_REVERSED 8u
#define M4DX_UPSCALE_AUTO_EXPOSURE 16u
#define M4DX_UPSCALE_RESET         32u
struct m4dx_cmd_upscale {
    struct m4dx_cmd_header h;
    uint64_t feature;           /* the feature instance (one temporal history each) */
    uint64_t color, depth, motion, output, exposure;
    float jitter_x, jitter_y, mv_scale_x, mv_scale_y, pre_exposure, sharpness;
    uint32_t in_w, in_h, out_w, out_h, content_w, content_h;
    uint32_t flags, pad;
    uint64_t mask;
};
struct m4dx_cmd_dispatch {
    struct m4dx_cmd_header h;
    uint32_t x, y, z, pad;      /* thread group counts */
};
struct m4dx_cmd_clear_dsv {
    struct m4dx_cmd_header h;
    uint64_t texture;
    float depth;
    uint32_t stencil;
    uint32_t flags;             /* D3D12_CLEAR_FLAGS: 1 depth, 2 stencil */
    uint32_t mip, slice;
    uint32_t has_rect;          /* clear only `rect` (one command per D3D12_RECT) */
    struct m4dx_rect rect;
};
struct m4dx_cmd_clear_rtv {
    struct m4dx_cmd_header h;
    uint64_t texture;
    float rgba[4];
    uint32_t dxgi_format;       /* RTV format */
    uint32_t mip, slice;
    uint32_t has_rect;          /* clear only `rect` (one command per D3D12_RECT) */
    struct m4dx_rect rect;
};

#ifdef __cplusplus
#define M4DX_STATIC_ASSERT(c, m) static_assert(c, m)
#else
#define M4DX_STATIC_ASSERT(c, m) _Static_assert(c, m)
#endif
M4DX_STATIC_ASSERT(sizeof(struct m4dx_probe_params) == 1048, "m4dx_probe_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_swapchain_create_params) == 176, "m4dx_swapchain_create_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_output_hdr_params) == 72, "m4dx_output_hdr_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_swapchain_colorspace_params) == 64, "m4dx_swapchain_colorspace_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_header) == 8, "m4dx_cmd_header layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_clear_rtv) == 64, "m4dx_cmd_clear_rtv layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_clear_dsv) == 56, "m4dx_cmd_clear_dsv layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_barrier) == 24, "m4dx_cmd_barrier layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_barrier_ext) == 32, "m4dx_cmd_barrier_ext layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_view_create_params) == 56, "m4dx_view_create_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_debug_read_pixel_params) == 24, "m4dx_debug_read_pixel_params layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_static_sampler) == 52, "m4dx_static_sampler matches D3D12_STATIC_SAMPLER_DESC");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_input_element) == 56, "m4dx_input_element layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_set_render_targets) == 8 + 8 + 24 * 9, "m4dx_cmd_set_render_targets layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_draw) == 24, "m4dx_cmd_draw layout");
M4DX_STATIC_ASSERT(sizeof(struct m4dx_cmd_discard) == 32, "m4dx_cmd_discard layout");

#endif /* M4DX_UNIXCALLS_H */
