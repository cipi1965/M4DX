/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * d3d12.dll, P1 scope: device, queue, allocator, graphics command list (clear + barriers),
 * RTV descriptor heaps, committed render-target textures, fences.
 * Command lists record into a byte stream (include/m4dx/unixcalls.h) that crosses to the
 * unix side once per ExecuteCommandLists.
 */
#include <atomic>
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <d3dcommon.h>
#include <cctype>
#include <cstring>
#include <new>
#include <array>
#include <map>
#include <string>
#include <unordered_map>
#include <memory>
#include <vector>

#include "com.h"
#include "m4dx_private.h"
#include "copy_math.h"
#include "rootsig.h"
#include "null_ps.h"
#include "input_layout.h"
#include <algorithm>
#include <cmath>
#include <cstdlib>
#include "d3d12_ext.h"
#include "stubs_d3d12.h"

/* CreatePipelineState -> CreateGraphicsPipelineState: DEPTH_STENCIL2 back-face masks (read | write << 8), -1 if none. */
static thread_local int t_back_stencil_masks = -1;

using namespace m4dx;

// Named, not anonymous: M4DX_HOOKABLE (com.h) needs external linkage on ARM64EC.
namespace m4dx_d3d12_impl {

/* M4DX_DIAG_UMA=0 (diagnostic, HZD popping on the M2 Pro): report a discrete GPU (UMA, CacheCoherentUMA and
 * IsolatedMMU FALSE), as D3DMetal does. Unset: unchanged. */
static bool diag_uma()
{
    static const bool uma = [] { const char *e = std::getenv("M4DX_DIAG_UMA"); return !(e && !std::strcmp(e, "0")); }();
    return uma;
}

class Device;
static void device_addref(Device *d);
static void device_release(Device *d);
static uint64_t device_unix(Device *d);
static uint64_t device_timestamp_frequency(Device *d);

/* A child object's reference on its device: D3D12 children keep the device alive. */
class DeviceRef {
public:
    DeviceRef(Device *d) : d_(d) { if (d_) device_addref(d_); }
    DeviceRef(const DeviceRef &) = delete;
    DeviceRef &operator=(const DeviceRef &) = delete;
    ~DeviceRef() { if (d_) device_release(d_); }
    Device *operator->() const { return d_; }
    operator Device *() const { return d_; }
    /* Takes the reference again (an object revived after its last public reference went). */
    void acquire(Device *d)
    {
        if (!d_ && d) {
            device_addref(d);
            d_ = d;
        }
    }
    /* Drops the reference early (the object outlives its last public reference). */
    void reset()
    {
        Device *d = d_;
        d_ = nullptr;
        if (d)
            device_release(d);
    }

private:
    Device *d_;
};

/* ---------------------------------------------------------------- descriptors */

/* CPU-side descriptor. RTV/DSV heaps hold these; D3D12_CPU_DESCRIPTOR_HANDLE.ptr points at one. */
struct Descriptor {
    uint64_t texture;   /* unix handle; borrowed from the resource */
    uint32_t format;    /* DXGI_FORMAT of the view */
    uint32_t mip;
    uint32_t slice;     /* first array slice (or W slice of a 3D texture) */
    uint16_t type;      /* 0 empty, 1 RTV, 2 DSV; DSV: bits 8-9 its READ_ONLY_DEPTH/STENCIL flags */
    uint16_t slices;    /* slices the view covers (clears touch each one; draws use the first) */
};

/* Shader-visible descriptor: MSC's IRDescriptorTableEntry (research/p2.md). CBV/SRV/UAV and sampler
 * heaps hold these, shader-visible or not, so CopyDescriptors is a memcpy. */
struct GpuDescriptor {
    uint64_t gpu_va;
    uint64_t texture_view_id;
    uint64_t metadata;
};
static_assert(sizeof(GpuDescriptor) == sizeof(Descriptor), "one increment size for every heap type");
constexpr UINT kDescriptorSize = sizeof(Descriptor);

/* Custom sampler border colours (the DXIL custom-border rewrite in tools/dxilconv, m4dx_rewrite.cpp;
 * technique from Mesa's Asahi driver, hk_sampler.c, MIT). Metal samplers only have transparent black,
 * opaque black and opaque white borders, so a sampler with another colour is made twice: its
 * descriptor holds the transparent-black sampler and, in texture_view_id (unused by MSC for
 * samplers), a pointer to its BorderInfo. Shader-visible sampler heaps hold kBorderShadow more
 * entries per descriptor: entry i + 2048 is the opaque-white twin (a sampler entry) and entry
 * i + 4096 a 16-byte raw SRV holding the colour, or zero (size 0) when the sampler has no custom
 * border; shaders read the size as the flag (pipeline.rs, border_ranges). Opt-in: all of this only
 * with M4DX_CUSTOM_BORDER=1 (Device::custom_border_). */
struct BorderInfo {
    uint64_t white_id;  /* gpuResourceID of the opaque-white twin */
    uint64_t colour_va; /* float4 border colour */
};
constexpr size_t kBorderWhite = 2048, kBorderColour = 4096; /* = D3D12_MAX_SHADER_VISIBLE_SAMPLER_HEAP_SIZE */
struct SamplerHeapRange { uintptr_t begin, end; };
static std::vector<SamplerHeapRange> g_sampler_heaps; /* shader-visible sampler heaps with shadows */
static SRWLOCK g_sampler_heap_lock = SRWLOCK_INIT;

/* Writes the shadow entries of `n` sampler descriptors at `dst` when they lie in a shader-visible
 * sampler heap. */
static void sampler_shadows(uintptr_t dst, size_t n)
{
    bool in = false;
    AcquireSRWLockShared(&g_sampler_heap_lock);
    for (auto &h : g_sampler_heaps)
        if (dst >= h.begin && dst < h.end) {
            in = true;
            break;
        }
    ReleaseSRWLockShared(&g_sampler_heap_lock);
    if (!in)
        return;
    auto *e = reinterpret_cast<GpuDescriptor *>(dst);
    for (size_t i = 0; i < n; i++) {
        const auto *b = reinterpret_cast<const BorderInfo *>(e[i].texture_view_id);
        e[i + kBorderWhite] = b ? GpuDescriptor{ b->white_id, 0, e[i].metadata } : GpuDescriptor{};
        e[i + kBorderColour] = b ? GpuDescriptor{ b->colour_va, 0, 16 } : GpuDescriptor{};
    }
}

/* D3D12 lets a shader's Texture2D read a one-slice TEXTURE2DARRAY view; in Metal the two types must match (an M2 Pro loses UAV
 * writes and reads wrong texels otherwise). So such a view is made as a 2D view and as an array view: the descriptor holds the 2D one,
 * and the array one's ID, marked with kTwinTag, in gpu_va (which MSC doesn't read for textures). Shader-visible heaps have a second half
 * kArrayTwin descriptors further on, a copy of the first except that these views are the array ones there; the DXIL rewrite
 * (dxilconv::rw::ARRAY_TWINS) makes Texture2DArrays read from it. Only with M4DX_DEVICE_ARRAY_TWINS. The heaps come out of shared
 * buffers, so that the distance is the same for every size. */
constexpr uint64_t kTwinTag = 1ull << 63;
constexpr size_t kArrayTwin = 1 << 20; /* = dxilconv::rw::ARRAY_TWIN_OFFSET */
class ViewHeaps {
public:
    struct Place { uint64_t cpu = 0, gpu = 0; };
    bool alloc(uint64_t device, size_t n, Place *out)
    {
        if (n > kArrayTwin)
            return false;
        AcquireSRWLockExclusive(&lock_);
        bool ok = take(n, out);
        uint32_t c = count_.load(std::memory_order_relaxed);
        if (!ok && c < kMax) {
            m4dx_buffer_create_params b = {};
            b.device = device;
            b.size = 2 * kArrayTwin * kDescriptorSize;
            b.heap = M4DX_HEAP_READBACK;
            if (!call(M4DX_CALL_BUFFER_CREATE, &b)) {
                chunks_[c].buffer = b.buffer;
                chunks_[c].cpu = b.cpu_ptr;
                chunks_[c].gpu = b.gpu_va;
                chunks_[c].free.assign(1, { 0, kArrayTwin });
                count_.store(c + 1, std::memory_order_release);
                ok = take(n, out);
            }
        }
        ReleaseSRWLockExclusive(&lock_);
        if (ok) {
            std::memset(reinterpret_cast<void *>(out->cpu), 0, n * kDescriptorSize);
            std::memset(reinterpret_cast<void *>(out->cpu + kArrayTwin * kDescriptorSize), 0, n * kDescriptorSize);
        }
        return ok;
    }
    void free(uint64_t cpu, size_t n)
    {
        AcquireSRWLockExclusive(&lock_);
        for (uint32_t i = 0; i < count_.load(std::memory_order_relaxed); i++) {
            Chunk &c = chunks_[i];
            if (!in(c, cpu))
                continue;
            size_t at = (size_t)(cpu - c.cpu) / kDescriptorSize, k = 0;
            while (k < c.free.size() && c.free[k].at < at)
                k++;
            c.free.insert(c.free.begin() + k, { at, n });
            if (k + 1 < c.free.size() && at + n == c.free[k + 1].at) {
                c.free[k].n += c.free[k + 1].n;
                c.free.erase(c.free.begin() + k + 1);
            }
            if (k && c.free[k - 1].at + c.free[k - 1].n == at) {
                c.free[k - 1].n += c.free[k].n;
                c.free.erase(c.free.begin() + k);
            }
            break;
        }
        ReleaseSRWLockExclusive(&lock_);
    }
    /* Brings the second half up to date with the `n` descriptors just written at `dst`. */
    void written(uintptr_t dst, size_t n) const
    {
        for (uint32_t i = 0, c = count_.load(std::memory_order_acquire); i < c; i++) {
            if (!in(chunks_[i], dst))
                continue;
            const auto *e = reinterpret_cast<const GpuDescriptor *>(dst);
            auto *t = const_cast<GpuDescriptor *>(e) + kArrayTwin;
            for (size_t k = 0; k < n; k++) {
                GpuDescriptor d = e[k];
                if (d.gpu_va & kTwinTag)
                    d = { 0, d.gpu_va & ~kTwinTag, d.metadata };
                t[k] = d;
            }
            return;
        }
    }
    void release()
    {
        for (uint32_t i = 0; i < count_.load(std::memory_order_relaxed); i++)
            release_handle(chunks_[i].buffer);
    }

private:
    struct Span { size_t at, n; };
    struct Chunk {
        uint64_t buffer = 0, cpu = 0, gpu = 0;
        std::vector<Span> free; /* by position, never touching */
    };
    static bool in(const Chunk &c, uint64_t p) { return p - c.cpu < kArrayTwin * kDescriptorSize; }
    bool take(size_t n, Place *out)
    {
        for (uint32_t i = 0; i < count_.load(std::memory_order_relaxed); i++)
            for (size_t k = 0; k < chunks_[i].free.size(); k++) {
                Span &s = chunks_[i].free[k];
                if (s.n < n)
                    continue;
                *out = { chunks_[i].cpu + s.at * kDescriptorSize, chunks_[i].gpu + s.at * kDescriptorSize };
                s.at += n;
                s.n -= n;
                if (!s.n)
                    chunks_[i].free.erase(chunks_[i].free.begin() + k);
                return true;
            }
        return false;
    }
    static constexpr uint32_t kMax = 64;
    Chunk chunks_[kMax];
    std::atomic<uint32_t> count_{ 0 }; /* chunks are only added: written() reads them without the lock */
    SRWLOCK lock_ = SRWLOCK_INIT;
};

/* What ClearUnorderedAccessView* needs beyond the 24-byte descriptor. The resource keeps it, keyed by the
 * descriptor's contents: the clear gets both the resource and a CPU handle, which may be a copy
 * (CopyDescriptors) of the one CreateUnorderedAccessView wrote. Raw and structured buffer UAVs store nothing (their
 * descriptor says it all), shared typed views (shared_typed_view) one entry per Metal view: apps write millions of
 * distinct descriptors of one buffer. */
struct UavInfo {
    uint64_t texture;   /* unix texture handle, 0 for buffers */
    uint32_t format, view_type, mip, first_slice, slices;
    uint64_t buffer_va, buffer_size; /* buffers: the view's bytes (a typed descriptor's size field also carries its pad) */
};
struct DescriptorEqual {
    bool operator()(const GpuDescriptor &a, const GpuDescriptor &b) const
    {
        return a.gpu_va == b.gpu_va && a.texture_view_id == b.texture_view_id && a.metadata == b.metadata;
    }
};
struct DescriptorHash {
    size_t operator()(const GpuDescriptor &d) const
    {
        uint64_t h = (d.gpu_va ^ d.texture_view_id * 0xff51afd7ed558ccdull) * 0x9e3779b97f4a7c15ull;
        return (size_t)(h ^ (h >> 32) ^ d.metadata * 0xc2b2ae3d27d4eb4full);
    }
};

static uint32_t clear_comp(DXGI_FORMAT f)
{
    switch (f) {
    case DXGI_FORMAT_R32G32B32A32_UINT: case DXGI_FORMAT_R32G32B32_UINT: case DXGI_FORMAT_R16G16B16A16_UINT: case DXGI_FORMAT_R32G32_UINT:
    case DXGI_FORMAT_R10G10B10A2_UINT: case DXGI_FORMAT_R8G8B8A8_UINT: case DXGI_FORMAT_R16G16_UINT: case DXGI_FORMAT_R32_UINT:
    case DXGI_FORMAT_R8G8_UINT: case DXGI_FORMAT_R16_UINT: case DXGI_FORMAT_R8_UINT:
        return M4DX_CLEAR_UINT;
    case DXGI_FORMAT_R32G32B32A32_SINT: case DXGI_FORMAT_R32G32B32_SINT: case DXGI_FORMAT_R16G16B16A16_SINT: case DXGI_FORMAT_R32G32_SINT:
    case DXGI_FORMAT_R8G8B8A8_SINT: case DXGI_FORMAT_R16G16_SINT: case DXGI_FORMAT_R32_SINT: case DXGI_FORMAT_R8G8_SINT:
    case DXGI_FORMAT_R16_SINT: case DXGI_FORMAT_R8_SINT:
        return M4DX_CLEAR_SINT;
    default:
        return M4DX_CLEAR_FLOAT;
    }
}

/* float16 bits -> float. */
static float half_to_float(uint32_t h)
{
    uint32_t s = (h >> 15) & 1, e = (h >> 10) & 0x1f, m = h & 0x3ff;
    float v = e == 0 ? std::ldexp((float)m, -24) : e == 31 ? (m ? NAN : INFINITY) : std::ldexp((float)(m | 0x400), (int)e - 25);
    return s ? -v : v;
}
/* Unsigned small float (5-bit exponent, `mb` mantissa bits) -> float. */
static float ufloat_to_float(uint32_t v, int mb)
{
    uint32_t e = (v >> mb) & 0x1f, m = v & ((1u << mb) - 1);
    if (e == 31)
        return m ? NAN : INFINITY;
    return e == 0 ? std::ldexp((float)m, -14 - mb) : std::ldexp((float)(m | (1u << mb)), (int)e - 15 - mb);
}
static uint32_t float_bits(float f)
{
    uint32_t u;
    std::memcpy(&u, &f, 4);
    return u;
}
/* ClearUnorderedAccessViewUint values, per D3D12: raw bits truncated to each channel. `v` holds
 * them on entry and what the clear kernel writes (integers, or float bits) on exit. */
static void uav_raw_bits(DXGI_FORMAT f, uint32_t comp, uint32_t v[4])
{
    auto unorm = [&](const int bits[4]) {
        for (int i = 0; i < 4; i++)
            v[i] = float_bits(bits[i] ? (float)(v[i] & ((1u << bits[i]) - 1)) / (float)((1u << bits[i]) - 1) : 0.0f);
    };
    auto snorm = [&](int bits) {
        for (int i = 0; i < 4; i++) {
            int32_t x = (int32_t)(v[i] << (32 - bits)) >> (32 - bits);
            float m = (float)((1 << (bits - 1)) - 1);
            v[i] = float_bits(x < -(int32_t)m ? -1.0f : (float)x / m);
        }
    };
    static const int b8[4] = { 8, 8, 8, 8 }, b16[4] = { 16, 16, 16, 16 }, b1010102[4] = { 10, 10, 10, 2 }, a8[4] = { 0, 0, 0, 8 };
    switch (f) {
    case DXGI_FORMAT_R8_UNORM: case DXGI_FORMAT_R8G8_UNORM: case DXGI_FORMAT_R8G8B8A8_UNORM:
    case DXGI_FORMAT_B8G8R8A8_UNORM: case DXGI_FORMAT_B8G8R8X8_UNORM:
        unorm(b8); return;
    case DXGI_FORMAT_A8_UNORM:
        unorm(a8); return;
    case DXGI_FORMAT_R16_UNORM: case DXGI_FORMAT_R16G16_UNORM: case DXGI_FORMAT_R16G16B16A16_UNORM:
        unorm(b16); return;
    case DXGI_FORMAT_R10G10B10A2_UNORM:
        unorm(b1010102); return;
    case DXGI_FORMAT_R8_SNORM: case DXGI_FORMAT_R8G8_SNORM: case DXGI_FORMAT_R8G8B8A8_SNORM:
        snorm(8); return;
    case DXGI_FORMAT_R16_SNORM: case DXGI_FORMAT_R16G16_SNORM: case DXGI_FORMAT_R16G16B16A16_SNORM:
        snorm(16); return;
    case DXGI_FORMAT_R16_FLOAT: case DXGI_FORMAT_R16G16_FLOAT: case DXGI_FORMAT_R16G16B16A16_FLOAT:
        for (int i = 0; i < 4; i++)
            v[i] = float_bits(half_to_float(v[i] & 0xffff));
        return;
    case DXGI_FORMAT_R11G11B10_FLOAT:
        v[0] = float_bits(ufloat_to_float(v[0] & 0x7ff, 6));
        v[1] = float_bits(ufloat_to_float(v[1] & 0x7ff, 6));
        v[2] = float_bits(ufloat_to_float(v[2] & 0x3ff, 5));
        return;
    default:
        break;
    }
    if (comp != M4DX_CLEAR_UINT && comp != M4DX_CLEAR_SINT)
        return;
    int bits[4] = { 32, 32, 32, 32 };
    switch (f) {
    case DXGI_FORMAT_R8_UINT: case DXGI_FORMAT_R8G8_UINT: case DXGI_FORMAT_R8G8B8A8_UINT:
    case DXGI_FORMAT_R8_SINT: case DXGI_FORMAT_R8G8_SINT: case DXGI_FORMAT_R8G8B8A8_SINT:
        for (int &b : bits) b = 8;
        break;
    case DXGI_FORMAT_R16_UINT: case DXGI_FORMAT_R16G16_UINT: case DXGI_FORMAT_R16G16B16A16_UINT:
    case DXGI_FORMAT_R16_SINT: case DXGI_FORMAT_R16G16_SINT: case DXGI_FORMAT_R16G16B16A16_SINT:
        for (int &b : bits) b = 16;
        break;
    case DXGI_FORMAT_R10G10B10A2_UINT:
        bits[0] = bits[1] = bits[2] = 10; bits[3] = 2;
        break;
    default:
        return;
    }
    for (int i = 0; i < 4; i++) {
        v[i] &= (1u << bits[i]) - 1;
        if (comp == M4DX_CLEAR_SINT) /* sign-extend so Metal stores the same bits */
            v[i] = (uint32_t)((int32_t)(v[i] << (32 - bits[i])) >> (32 - bits[i]));
    }
}

/* float -> float16 bits, round to nearest even (as D3D12 float->half conversions). */
static uint32_t float_to_half(float f)
{
    uint32_t x = float_bits(f), s = (x >> 16) & 0x8000, e = (x >> 23) & 0xff, m = x & 0x7fffff;
    if (e == 0xff)
        return s | 0x7c00 | (m ? 0x200 | (m >> 13) : 0);
    int he = (int)e - 127 + 15;
    if (he >= 31)
        return s | 0x7c00;
    if (he <= 0) {
        if (he < -10)
            return s;
        m |= 0x800000;
        uint32_t shift = (uint32_t)(14 - he), h = m >> shift, rem = m & ((1u << shift) - 1), half = 1u << (shift - 1);
        if (rem > half || (rem == half && (h & 1)))
            h++;
        return s | h;
    }
    uint32_t h = ((uint32_t)he << 10) | (m >> 13), rem = m & 0x1fff;
    if (rem > 0x1000 || (rem == 0x1000 && (h & 1)))
        h++; /* may carry into the exponent, which is the right result (up to infinity) */
    return s | h;
}
/* float -> unsigned small float (5-bit exponent, `mb` mantissa bits), for R11G11B10_FLOAT. */
static uint32_t float_to_ufloat(float f, int mb)
{
    if (std::isnan(f))
        return (0x1fu << mb) | 1;
    if (!(f > 0.0f))
        return 0;
    uint32_t h = float_to_half(f); /* same exponent range as float16 */
    if ((h & 0x7c00) == 0x7c00)
        return 0x1fu << mb;
    uint32_t shift = 10 - mb, v = h >> shift, rem = h & ((1u << shift) - 1), half = 1u << (shift - 1);
    if (rem > half || (rem == half && (v & 1)))
        v++;
    return v;
}
/* ClearUnorderedAccessView* on a typed buffer view: one element of `f`, packed in memory order into
 * `out` (16 bytes). The uint API writes each channel's low bits as they are; the float API converts
 * to the channel type (integer formats arrive already converted). Returns the element size, or 0
 * for raw/structured views (the clear then writes in[0] to every 32-bit word). */
static uint32_t buffer_clear_element(DXGI_FORMAT f, bool is_float, const uint32_t in[4], uint32_t out[4])
{
    int n = 0, bits[4] = {}, order[4] = { 0, 1, 2, 3 };
    char kind = 0; /* u: uint/sint, n: unorm, s: snorm, f: float, x: R11G11B10_FLOAT */
    auto set = [&](int count, int b, char k) { n = count; for (int i = 0; i < count; i++) bits[i] = b; kind = k; };
    switch (f) {
    case DXGI_FORMAT_R32G32B32A32_FLOAT: set(4, 32, 'f'); break;
    case DXGI_FORMAT_R32G32B32A32_UINT: case DXGI_FORMAT_R32G32B32A32_SINT: set(4, 32, 'u'); break;
    case DXGI_FORMAT_R32G32B32_FLOAT: set(3, 32, 'f'); break;
    case DXGI_FORMAT_R32G32B32_UINT: case DXGI_FORMAT_R32G32B32_SINT: set(3, 32, 'u'); break;
    case DXGI_FORMAT_R16G16B16A16_FLOAT: set(4, 16, 'f'); break;
    case DXGI_FORMAT_R16G16B16A16_UNORM: set(4, 16, 'n'); break;
    case DXGI_FORMAT_R16G16B16A16_SNORM: set(4, 16, 's'); break;
    case DXGI_FORMAT_R16G16B16A16_UINT: case DXGI_FORMAT_R16G16B16A16_SINT: set(4, 16, 'u'); break;
    case DXGI_FORMAT_R32G32_FLOAT: set(2, 32, 'f'); break;
    case DXGI_FORMAT_R32G32_UINT: case DXGI_FORMAT_R32G32_SINT: set(2, 32, 'u'); break;
    case DXGI_FORMAT_R10G10B10A2_UNORM: set(4, 10, 'n'); bits[3] = 2; break;
    case DXGI_FORMAT_R10G10B10A2_UINT: set(4, 10, 'u'); bits[3] = 2; break;
    case DXGI_FORMAT_R11G11B10_FLOAT: set(3, 11, 'x'); bits[2] = 10; break;
    case DXGI_FORMAT_R9G9B9E5_SHAREDEXP: if (is_float) return 0; set(4, 9, 'u'); bits[3] = 5; break;
    case DXGI_FORMAT_R8G8B8A8_UNORM: set(4, 8, 'n'); break;
    case DXGI_FORMAT_R8G8B8A8_SNORM: set(4, 8, 's'); break;
    case DXGI_FORMAT_R8G8B8A8_UINT: case DXGI_FORMAT_R8G8B8A8_SINT: set(4, 8, 'u'); break;
    case DXGI_FORMAT_B8G8R8A8_UNORM: set(4, 8, 'n'); order[0] = 2; order[2] = 0; break;
    case DXGI_FORMAT_R16G16_FLOAT: set(2, 16, 'f'); break;
    case DXGI_FORMAT_R16G16_UNORM: set(2, 16, 'n'); break;
    case DXGI_FORMAT_R16G16_SNORM: set(2, 16, 's'); break;
    case DXGI_FORMAT_R16G16_UINT: case DXGI_FORMAT_R16G16_SINT: set(2, 16, 'u'); break;
    case DXGI_FORMAT_R32_FLOAT: set(1, 32, 'f'); break;
    case DXGI_FORMAT_R32_UINT: case DXGI_FORMAT_R32_SINT: set(1, 32, 'u'); break;
    case DXGI_FORMAT_R8G8_UNORM: set(2, 8, 'n'); break;
    case DXGI_FORMAT_R8G8_SNORM: set(2, 8, 's'); break;
    case DXGI_FORMAT_R8G8_UINT: case DXGI_FORMAT_R8G8_SINT: set(2, 8, 'u'); break;
    case DXGI_FORMAT_R16_FLOAT: set(1, 16, 'f'); break;
    case DXGI_FORMAT_R16_UNORM: set(1, 16, 'n'); break;
    case DXGI_FORMAT_R16_SNORM: set(1, 16, 's'); break;
    case DXGI_FORMAT_R16_UINT: case DXGI_FORMAT_R16_SINT: set(1, 16, 'u'); break;
    case DXGI_FORMAT_R8_UNORM: set(1, 8, 'n'); break;
    case DXGI_FORMAT_R8_SNORM: set(1, 8, 's'); break;
    case DXGI_FORMAT_R8_UINT: case DXGI_FORMAT_R8_SINT: set(1, 8, 'u'); break;
    case DXGI_FORMAT_A8_UNORM: set(1, 8, 'n'); order[0] = 3; break;
    default: return 0;
    }
    uint8_t bytes[16] = {};
    uint32_t pos = 0;
    for (int c = 0; c < n; c++) {
        uint32_t b = (uint32_t)bits[c], v = in[order[c]];
        if (is_float && kind != 'u') {
            float x;
            std::memcpy(&x, &v, 4);
            double max = std::ldexp(1.0, (int)b) - 1.0;
            if (kind == 'f')
                v = b == 32 ? v : float_to_half(x);
            else if (kind == 'x')
                v = float_to_ufloat(x, (int)b - 5);
            else if (kind == 'n')
                v = std::isnan(x) ? 0 : (uint32_t)std::lround(std::fmin(std::fmax(x, 0.0f), 1.0f) * max);
            else {
                double m = std::ldexp(1.0, (int)b - 1) - 1.0;
                v = std::isnan(x) ? 0 : (uint32_t)(int32_t)std::lround(std::fmin(std::fmax(x, -1.0f), 1.0f) * m);
            }
        }
        for (uint32_t i = 0; i < b; i++, pos++)
            if ((v >> i) & 1)
                bytes[pos / 8] |= (uint8_t)(1u << (pos % 8));
    }
    std::memcpy(out, bytes, 16);
    return pos / 8;
}

/* A view written to a null CPU handle. Windows drivers would fault here too, so this only happens when an
 * earlier call of ours gave the app something it didn't expect: skip the write, and log the first few. */
static bool null_view_handle(const char *what, SIZE_T ptr, ID3D12Resource *resource)
{
    if (ptr)
        return false;
    static std::atomic<int> n{0};
    int k = n.fetch_add(1);
    if (k < 8 || (k & (k - 1)) == 0) {
        D3D12_RESOURCE_DESC rd = {};
        if (resource)
            resource->GetDesc(&rd);
        M4DX_LOG("%s with a null descriptor handle (#%d): resource %p dim %u %llux%u fmt %u", what, k + 1, (void *)resource,
                 (unsigned)rd.Dimension, (unsigned long long)rd.Width, rd.Height, (unsigned)rd.Format);
    }
    return true;
}

class DescriptorHeap final : public ComObject<Stub_ID3D12DescriptorHeap> {
public:
    DescriptorHeap(Device *dev, const D3D12_DESCRIPTOR_HEAP_DESC &d) : device_(dev), desc_(d) {}
    ~DescriptorHeap() override
    {
        if (registered_) {
            AcquireSRWLockExclusive(&g_sampler_heap_lock);
            for (size_t i = 0; i < g_sampler_heaps.size(); i++)
                if (g_sampler_heaps[i].begin == (uintptr_t)cpu_) {
                    g_sampler_heaps.erase(g_sampler_heaps.begin() + i);
                    break;
                }
            ReleaseSRWLockExclusive(&g_sampler_heap_lock);
        }
        if (view_heaps_)
            view_heaps_->free(cpu_, desc_.NumDescriptors ? desc_.NumDescriptors : 1);
        release_handle(buffer_);
    }

    /* Shader-visible heaps live in a shared MTLBuffer; the others in plain memory. */
    /* border_shadows: the device has custom border colours on (M4DX_DEVICE_CUSTOM_BORDER). */
    /* view_heaps: where CBV/SRV/UAV heaps get their place with M4DX_DEVICE_ARRAY_TWINS, else null. */
    bool init(uint64_t device, bool border_shadows, ViewHeaps *view_heaps)
    {
        size_t n = desc_.NumDescriptors ? desc_.NumDescriptors : 1;
        bool gpu = (desc_.Flags & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE) &&
                   (desc_.Type == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV || desc_.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
        if (!gpu) {
            entries_.resize(n);
            cpu_ = (uint64_t)entries_.data();
            return true;
        }
        if (view_heaps && desc_.Type == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) {
            ViewHeaps::Place p;
            if (!view_heaps->alloc(device, n, &p))
                return false;
            view_heaps_ = view_heaps;
            cpu_ = p.cpu;
            gpu_ = p.gpu;
            return true;
        }
        /* Sampler heaps (at most 2048 shader-visible descriptors): the custom-border shadow entries. */
        bool shadows = border_shadows && desc_.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER && n <= kBorderWhite;
        m4dx_buffer_create_params b = {};
        b.device = device;
        b.size = (shadows ? kBorderColour + kBorderWhite : n) * kDescriptorSize;
        /* Cached memory, not upload's write-combined: M4DX reads descriptors back for most draws, which
         * is 10-40 times faster; writes and GPU reads cost the same (bench/descread.m, descheap.m). */
        b.heap = M4DX_HEAP_READBACK;
        if (call(M4DX_CALL_BUFFER_CREATE, &b))
            return false;
        buffer_ = b.buffer;
        cpu_ = b.cpu_ptr;
        gpu_ = b.gpu_va;
        std::memset(reinterpret_cast<void *>(cpu_), 0, b.size);
        if (shadows) {
            AcquireSRWLockExclusive(&g_sampler_heap_lock);
            g_sampler_heaps.push_back({ (uintptr_t)cpu_, (uintptr_t)cpu_ + n * kDescriptorSize });
            ReleaseSRWLockExclusive(&g_sampler_heap_lock);
            registered_ = true;
        }
        return true;
    }
    uint64_t gpu_base() const { return gpu_; }

    D3D12_DESCRIPTOR_HEAP_DESC *STDMETHODCALLTYPE GetDesc(D3D12_DESCRIPTOR_HEAP_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_CPU_DESCRIPTOR_HANDLE *STDMETHODCALLTYPE GetCPUDescriptorHandleForHeapStart(D3D12_CPU_DESCRIPTOR_HANDLE *ret) override
    {
        ret->ptr = (SIZE_T)cpu_;
        return ret;
    }
    D3D12_GPU_DESCRIPTOR_HANDLE *STDMETHODCALLTYPE GetGPUDescriptorHandleForHeapStart(D3D12_GPU_DESCRIPTOR_HANDLE *ret) override
    {
        ret->ptr = gpu_;
        return ret;
    }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12DescriptorHeap))
            return static_cast<ID3D12DescriptorHeap *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    D3D12_DESCRIPTOR_HEAP_DESC desc_;
    std::vector<Descriptor> entries_;
    uint64_t buffer_ = 0, cpu_ = 0, gpu_ = 0;
    ViewHeaps *view_heaps_ = nullptr; /* the device's: device_ outlives this heap's use of it */
    bool registered_ = false;
};

static bool is_typeless(DXGI_FORMAT f)
{
    switch (f) {
    case DXGI_FORMAT_R32G32B32A32_TYPELESS: case DXGI_FORMAT_R32G32B32_TYPELESS: case DXGI_FORMAT_R16G16B16A16_TYPELESS:
    case DXGI_FORMAT_R32G32_TYPELESS: case DXGI_FORMAT_R32G8X24_TYPELESS: case DXGI_FORMAT_R10G10B10A2_TYPELESS:
    case DXGI_FORMAT_R8G8B8A8_TYPELESS: case DXGI_FORMAT_R16G16_TYPELESS: case DXGI_FORMAT_R32_TYPELESS:
    case DXGI_FORMAT_R24G8_TYPELESS: case DXGI_FORMAT_R8G8_TYPELESS: case DXGI_FORMAT_R16_TYPELESS:
    case DXGI_FORMAT_R8_TYPELESS: case DXGI_FORMAT_BC1_TYPELESS: case DXGI_FORMAT_BC2_TYPELESS:
    case DXGI_FORMAT_BC3_TYPELESS: case DXGI_FORMAT_BC4_TYPELESS: case DXGI_FORMAT_BC5_TYPELESS:
    case DXGI_FORMAT_B8G8R8A8_TYPELESS: case DXGI_FORMAT_B8G8R8X8_TYPELESS: case DXGI_FORMAT_BC6H_TYPELESS:
    case DXGI_FORMAT_BC7_TYPELESS:
        return true;
    default:
        return false;
    }
}

/* Size of one texel, or of one block for block-compressed formats. */
struct TexelInfo { uint32_t bytes, block; };
static TexelInfo texel_info(DXGI_FORMAT f)
{
    switch (f) {
    case DXGI_FORMAT_BC1_TYPELESS: case DXGI_FORMAT_BC1_UNORM: case DXGI_FORMAT_BC1_UNORM_SRGB:
    case DXGI_FORMAT_BC4_TYPELESS: case DXGI_FORMAT_BC4_UNORM: case DXGI_FORMAT_BC4_SNORM:
        return { 8, 4 };
    case DXGI_FORMAT_BC2_TYPELESS: case DXGI_FORMAT_BC2_UNORM: case DXGI_FORMAT_BC2_UNORM_SRGB:
    case DXGI_FORMAT_BC3_TYPELESS: case DXGI_FORMAT_BC3_UNORM: case DXGI_FORMAT_BC3_UNORM_SRGB:
    case DXGI_FORMAT_BC5_TYPELESS: case DXGI_FORMAT_BC5_UNORM: case DXGI_FORMAT_BC5_SNORM:
    case DXGI_FORMAT_BC6H_TYPELESS: case DXGI_FORMAT_BC6H_UF16: case DXGI_FORMAT_BC6H_SF16:
    case DXGI_FORMAT_BC7_TYPELESS: case DXGI_FORMAT_BC7_UNORM: case DXGI_FORMAT_BC7_UNORM_SRGB:
        return { 16, 4 };
    case DXGI_FORMAT_R32G32B32A32_TYPELESS: case DXGI_FORMAT_R32G32B32A32_FLOAT: case DXGI_FORMAT_R32G32B32A32_UINT: case DXGI_FORMAT_R32G32B32A32_SINT:
        return { 16, 1 };
    case DXGI_FORMAT_R32G32B32_TYPELESS: case DXGI_FORMAT_R32G32B32_FLOAT: case DXGI_FORMAT_R32G32B32_UINT: case DXGI_FORMAT_R32G32B32_SINT:
        return { 12, 1 };
    case DXGI_FORMAT_R16G16B16A16_TYPELESS: case DXGI_FORMAT_R16G16B16A16_FLOAT: case DXGI_FORMAT_R16G16B16A16_UNORM: case DXGI_FORMAT_R16G16B16A16_UINT:
    case DXGI_FORMAT_R16G16B16A16_SNORM: case DXGI_FORMAT_R16G16B16A16_SINT: case DXGI_FORMAT_R32G32_TYPELESS: case DXGI_FORMAT_R32G32_FLOAT:
    case DXGI_FORMAT_R32G32_UINT: case DXGI_FORMAT_R32G32_SINT: case DXGI_FORMAT_D32_FLOAT_S8X24_UINT: case DXGI_FORMAT_R32G8X24_TYPELESS:
        return { 8, 1 };
    case DXGI_FORMAT_R16G16_TYPELESS: case DXGI_FORMAT_R16G16_FLOAT: case DXGI_FORMAT_R16G16_UNORM: case DXGI_FORMAT_R16G16_UINT:
    case DXGI_FORMAT_R16G16_SNORM: case DXGI_FORMAT_R16G16_SINT: case DXGI_FORMAT_R8G8_TYPELESS: case DXGI_FORMAT_R8G8_UNORM:
    case DXGI_FORMAT_R8G8_UINT: case DXGI_FORMAT_R8G8_SNORM: case DXGI_FORMAT_R8G8_SINT: case DXGI_FORMAT_R16_TYPELESS:
    case DXGI_FORMAT_R16_FLOAT: case DXGI_FORMAT_D16_UNORM: case DXGI_FORMAT_R16_UNORM: case DXGI_FORMAT_R16_UINT:
    case DXGI_FORMAT_R16_SNORM: case DXGI_FORMAT_R16_SINT: case DXGI_FORMAT_B5G6R5_UNORM: case DXGI_FORMAT_B5G5R5A1_UNORM:
    case DXGI_FORMAT_B4G4R4A4_UNORM:
        return { f == DXGI_FORMAT_R16G16_TYPELESS || f == DXGI_FORMAT_R16G16_FLOAT || f == DXGI_FORMAT_R16G16_UNORM || f == DXGI_FORMAT_R16G16_UINT ||
                         f == DXGI_FORMAT_R16G16_SNORM || f == DXGI_FORMAT_R16G16_SINT ? 4u : 2u, 1 };
    case DXGI_FORMAT_R8_TYPELESS: case DXGI_FORMAT_R8_UNORM: case DXGI_FORMAT_R8_UINT: case DXGI_FORMAT_R8_SNORM:
    case DXGI_FORMAT_R8_SINT: case DXGI_FORMAT_A8_UNORM:
        return { 1, 1 };
    default:
        return { 4, 1 };
    }
}

/* Standard 64 KiB tile shape in texels (D3D12 tiled resources; block formats count texels, not blocks). */
static D3D12_TILE_SHAPE tile_shape(const D3D12_RESOURCE_DESC &d)
{
    if (d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
        return { D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES, 1, 1 };
    TexelInfo ti = texel_info(d.Format);
    UINT block = ti.block ? ti.block : 1, log2 = 0;
    while ((1u << (log2 + 1)) <= (ti.bytes ? ti.bytes : 4u))
        log2++; /* bytes per texel or block: 1..16 */
    if (d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D) {
        static const D3D12_TILE_SHAPE t3[5] = { { 64, 32, 32 }, { 32, 32, 32 }, { 32, 32, 16 }, { 32, 16, 16 }, { 16, 16, 16 } };
        return { t3[log2].WidthInTexels * block, t3[log2].HeightInTexels * block, t3[log2].DepthInTexels };
    }
    static const D3D12_TILE_SHAPE t2[5] = { { 256, 256, 1 }, { 256, 128, 1 }, { 128, 128, 1 }, { 128, 64, 1 }, { 64, 64, 1 } };
    D3D12_TILE_SHAPE t = { t2[log2].WidthInTexels * block, t2[log2].HeightInTexels * block, 1 };
    switch (d.SampleDesc.Count) { /* MSAA: the samples share the 64 KiB */
    case 2: t.WidthInTexels /= 2; break;
    case 4: t.WidthInTexels /= 2; t.HeightInTexels /= 2; break;
    case 8: t.WidthInTexels /= 4; t.HeightInTexels /= 2; break;
    case 16: t.WidthInTexels /= 4; t.HeightInTexels /= 4; break;
    default: break;
    }
    return t;
}

/* Two-plane 4:2:0 video formats (NV12, P010, P016). Metal has no multi-planar textures for general
 * use (its biplanar formats can't be rendered to or written), so a resource is one Metal texture per
 * plane: plane 0 luma at full size (R8 / R16), plane 1 interleaved chroma at half width and height
 * (R8G8 / R16G16). Subresource index = mip + slice * mips + plane * mips * slices, as for depth-stencil. */
static bool video_planar(DXGI_FORMAT f)
{
    return f == DXGI_FORMAT_NV12 || f == DXGI_FORMAT_P010 || f == DXGI_FORMAT_P016;
}
/* The format a plane's texture is created in (views of other formats of the same size reinterpret it). */
static DXGI_FORMAT video_plane_format(DXGI_FORMAT f, UINT plane)
{
    bool wide = f != DXGI_FORMAT_NV12;
    if (plane)
        return wide ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM;
    return wide ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM;
}
/* The format GetCopyableFootprints reports for a plane. */
static DXGI_FORMAT video_plane_footprint_format(DXGI_FORMAT f, UINT plane)
{
    bool wide = f != DXGI_FORMAT_NV12;
    if (plane)
        return wide ? DXGI_FORMAT_R16G16_TYPELESS : DXGI_FORMAT_R8G8_TYPELESS;
    return wide ? DXGI_FORMAT_R16_TYPELESS : DXGI_FORMAT_R8_TYPELESS;
}
/* The description of one plane's texture. */
static D3D12_RESOURCE_DESC video_plane_desc(D3D12_RESOURCE_DESC d, UINT plane)
{
    d.Format = video_plane_format(d.Format, plane);
    if (plane) {
        d.Width >>= 1;
        d.Height >>= 1;
    }
    return d;
}

/* ---------------------------------------------------------------- resources */

class Heap final : public ComObject<Stub_ID3D12Heap> {
public:
    Heap(Device *dev, uint64_t h, const D3D12_HEAP_DESC &d) : device_(dev), handle_(h), desc_(d)
    {
        if (!desc_.Properties.CreationNodeMask) desc_.Properties.CreationNodeMask = 1;
        if (!desc_.Properties.VisibleNodeMask) desc_.Properties.VisibleNodeMask = 1;
        if (!desc_.Alignment) desc_.Alignment = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
    }
    ~Heap() override
    {
        release_handle(handle_);
        if (owned_) {
            AcquireSRWLockExclusive(&g_owned_lock);
            g_owned.push_back({ device_unix(device_), owned_ });
            ReleaseSRWLockExclusive(&g_owned_lock);
            free_owned();
        }
    }
    /* Memory this heap wraps and frees (write-watch committed buffers). */
    void own_allocation(void *p) { owned_ = p; }
    /* Frees the memory of released heaps that the unix side no longer uses: its buffers over it wait there until the GPU
     * is done. Called when such a heap comes or goes, and when a device has gone, so the last one's memory usually stays
     * until then. */
    static void free_owned()
    {
        AcquireSRWLockExclusive(&g_owned_lock);
        for (size_t i = 0; i < g_owned.size();) {
            auto &o = g_owned[i];
            m4dx_host_memory_params p = { o.device, (uint64_t)(uintptr_t)o.memory, 1 };
            if (!call(M4DX_CALL_HOST_MEMORY_IN_USE, &p) && !p.in_use) {
                VirtualFree(o.memory, 0, MEM_RELEASE);
                g_owned.erase(g_owned.begin() + i);
            } else {
                i++;
            }
        }
        ReleaseSRWLockExclusive(&g_owned_lock);
    }
    /* The device handle is about to go. */
    static void forget_device(uint64_t device)
    {
        AcquireSRWLockExclusive(&g_owned_lock);
        for (auto &o : g_owned)
            if (o.device == device)
                o.device = 0;
        ReleaseSRWLockExclusive(&g_owned_lock);
    }
    /* Placed resources keep the heap alive with an internal reference that the app's refcount
     * doesn't show (as on Windows). total_ counts both kinds. */
    ULONG STDMETHODCALLTYPE AddRef() override
    {
        ++total_;
        return ++public_;
    }
    ULONG STDMETHODCALLTYPE Release() override
    {
        ULONG r = --public_;
        if (!--total_)
            delete this;
        return r;
    }
    void internal_addref() { ++total_; }
    void internal_release()
    {
        if (!--total_)
            delete this;
    }
    uint64_t handle() const { return handle_; }
    uint32_t kind() const
    {
        auto t = desc_.Properties.Type;
        if (t == D3D12_HEAP_TYPE_UPLOAD) return M4DX_HEAP_UPLOAD;
        if (t == D3D12_HEAP_TYPE_READBACK) return M4DX_HEAP_READBACK;
        if (t == D3D12_HEAP_TYPE_CUSTOM && desc_.Properties.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_BACK) return M4DX_HEAP_READBACK;
        if (t == D3D12_HEAP_TYPE_CUSTOM && desc_.Properties.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE) return M4DX_HEAP_UPLOAD;
        return M4DX_HEAP_DEFAULT;
    }
    D3D12_HEAP_DESC *STDMETHODCALLTYPE GetDesc(D3D12_HEAP_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_HEAP_TYPE type() const { return desc_.Properties.Type; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12Heap))
            return static_cast<ID3D12Heap *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint64_t handle_;
    void *owned_ = nullptr;
    struct Owned { uint64_t device; void *memory; };
    static inline SRWLOCK g_owned_lock = SRWLOCK_INIT;
    static inline std::vector<Owned> g_owned;
    D3D12_HEAP_DESC desc_;
    std::atomic<ULONG> public_{1}, total_{1};
};

class Resource final : public ComObject<Stub_ID3D12Resource>, public IM4DXUnixObject {
public:
    /* Texture (handle is a unix texture). */
    Resource(Device *dev, uint64_t texture, const D3D12_RESOURCE_DESC &desc) : device_(dev), texture_(texture), desc_(desc) {}
    /* Buffer (handle is a unix buffer). */
    Resource(Device *dev, const m4dx_buffer_create_params &b, const D3D12_RESOURCE_DESC &desc)
        : device_(dev), texture_(b.buffer), desc_(desc), gpu_va_(b.gpu_va), cpu_(b.cpu_ptr) {}
    ~Resource() override
    {
        for (auto &v : views_)
            release_handle(v.handle);
        for (auto &v : bviews_)
            release_handle(v.second.handle);
        release_handle(texture_);
        release_handle(plane1_);
        if (heap_)
            heap_->internal_release(); /* after the resource: the unix side also keeps the MTLHeap alive */
    }
    void set_heap(Heap *h)
    {
        heap_ = h;
        h->internal_addref();
    }
    void set_heap_properties(const D3D12_HEAP_PROPERTIES &p, D3D12_HEAP_FLAGS f)
    {
        heap_props_ = p;
        heap_flags_ = f;
        committed_props_ = true;
    }
    /* In a D3D12 READBACK heap (committed or placed): only copies write it and only the CPU reads it.
     * Not CUSTOM write-back heaps, host heaps (OpenExistingHeap*, write-watch buffers) or upload heaps. */
    bool readback_heap() const { return heap_ ? heap_->type() == D3D12_HEAP_TYPE_READBACK : heap_props_.Type == D3D12_HEAP_TYPE_READBACK; }
    void set_reserved() { reserved_ = true; }
    bool reserved() const { return reserved_; }
    HRESULT STDMETHODCALLTYPE GetHeapProperties(D3D12_HEAP_PROPERTIES *p, D3D12_HEAP_FLAGS *f) override
    {
        if (reserved_)
            return E_INVALIDARG; /* a reserved resource has no heap */
        if (!p && !f)
            return E_INVALIDARG;
        if (heap_ && !committed_props_) { /* placed: its heap's (only reserved resources have none) */
            D3D12_HEAP_DESC d;
            heap_->GetDesc(&d);
            if (p) *p = d.Properties;
            if (f) *f = d.Flags;
            return S_OK;
        }
        if (p) *p = heap_props_;
        if (f) *f = heap_flags_;
        return S_OK;
    }

    /* Resource ID of a texture view (the texture itself when the view covers all of it). Views
     * live as long as the resource, like the descriptors that point at them may. */
    uint64_t view_id(uint32_t format, uint32_t first_mip, uint32_t mips, uint32_t first_slice, uint32_t slices, uint32_t view_type, uint32_t swizzle = 0,
                     uint32_t plane = 0, uint32_t uav = 0)
    {
        if (!plane1_)
            plane = 0;
        AcquireSRWLockExclusive(&lock_);
        uint64_t id = 0;
        for (auto &v : views_)
            if (v.format == format && v.first_mip == first_mip && v.mips == mips && v.first_slice == first_slice && v.slices == slices &&
                v.view_type == view_type && v.swizzle == swizzle && v.plane == plane && v.uav == uav)
                id = v.id;
        if (!id) {
            m4dx_view_create_params p = {};
            p.texture = texture(plane);
            p.dxgi_format = format;
            p.first_mip = first_mip;
            p.mip_count = mips;
            p.first_slice = first_slice;
            p.slice_count = slices;
            p.view_type = view_type;
            p.swizzle = swizzle;
            p.uav = uav;
            if (!call(M4DX_CALL_VIEW_CREATE, &p)) {
                views_.push_back({ format, first_mip, mips, first_slice, slices, view_type, swizzle, plane, uav, p.view, p.resource_id });
                id = p.resource_id;
            } else {
                M4DX_LOG("texture view format %u mips %u+%u slices %u+%u not supported", format, first_mip, mips, first_slice, slices);
            }
        }
        ReleaseSRWLockExclusive(&lock_);
        return id;
    }
    bool is_buffer() const { return desc_.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER; }

    /* Cached texture-buffer view of [offset, offset + elements) (typed views, UAV counters). */
    bool buffer_view(uint64_t offset, uint32_t elements, DXGI_FORMAT fmt, bool writable, uint64_t *id, uint32_t *pad)
    {
        AcquireSRWLockExclusive(&lock_);
        bool ok = false;
        const BufferViewKey key = { offset, elements, (uint32_t)fmt, writable };
        if (auto it = bviews_.find(key); it != bviews_.end()) {
            *id = it->second.id;
            *pad = it->second.pad;
            ok = true;
        }
        if (!ok) {
            m4dx_buffer_view_create_params p = {};
            p.buffer = texture_;
            p.offset = offset;
            p.elements = elements;
            p.dxgi_format = fmt;
            p.writable = writable;
            if (!call(M4DX_CALL_BUFFER_VIEW_CREATE, &p)) {
                bviews_.emplace(key, BufferView{ p.view, p.resource_id, p.pad_elements });
                *id = p.resource_id;
                *pad = p.pad_elements;
                ok = true;
            } else {
                M4DX_LOG("buffer view format %d offset %llu x%u not supported", (int)fmt, (unsigned long long)offset, elements);
            }
        }
        ReleaseSRWLockExclusive(&lock_);
        return ok;
    }
    /* The UAV behind descriptor `d`, for ClearUnorderedAccessView* (UavInfo above). `shared`: `d` names a shared typed view. */
    void set_uav_info(const GpuDescriptor &d, const UavInfo &info, bool shared = false)
    {
        AcquireSRWLockExclusive(&uav_lock_);
        uavs_[shared ? GpuDescriptor{ 0, d.texture_view_id, 0 } : d] = info;
        ReleaseSRWLockExclusive(&uav_lock_);
    }
    bool uav_info(const GpuDescriptor &d, UavInfo *info)
    {
        const bool typed = d.metadata >> 63, in_buffer = is_buffer() && d.gpu_va - GetGPUVirtualAddress() < desc_.Width;
        AcquireSRWLockShared(&uav_lock_);
        auto it = uavs_.find(d);
        bool found = it != uavs_.end();
        if (!found && in_buffer && typed && (d.metadata & 0x80000000u)) {
            it = uavs_.find({ 0, d.texture_view_id, 0 });
            if ((found = it != uavs_.end())) {
                *info = it->second;
                info->buffer_va = d.gpu_va;
                info->buffer_size = (d.metadata & 0xffff) * texel_info((DXGI_FORMAT)info->format).bytes;
            }
        } else if (found) {
            *info = it->second;
        } else if (in_buffer && !typed) { /* raw or structured, with or without a counter */
            *info = { 0, DXGI_FORMAT_UNKNOWN, 0, 0, 0, 0, d.gpu_va, d.metadata & 0xffffffffu };
            found = true;
        }
        ReleaseSRWLockShared(&uav_lock_);
        return found;
    }
    /* Distinct texture-buffer views of this buffer so far. */
    size_t buffer_view_count()
    {
        AcquireSRWLockShared(&lock_);
        size_t n = bviews_.size();
        ReleaseSRWLockShared(&lock_);
        return n;
    }

    HRESULT STDMETHODCALLTYPE Map(UINT sub, const D3D12_RANGE *, void **data) override
    {
        if (desc_.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER && sub != 0)
            return E_INVALIDARG; /* *data is left untouched, as on Windows */
        if (!cpu_ && cpu_texture_ && !data) /* textures in CPU-visible custom heaps: Map(nullptr) before Read/WriteToSubresource */
            return desc_.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D && desc_.MipLevels > 1 ? E_INVALIDARG : S_OK;
        if (!cpu_) {
            M4DX_LOG("Map on a resource without CPU access");
            return E_INVALIDARG;
        }
        if (data)
            *data = reinterpret_cast<void *>(cpu_);
        return S_OK;
    }
    void STDMETHODCALLTYPE Unmap(UINT, const D3D12_RANGE *) override {}

    HRESULT STDMETHODCALLTYPE WriteToSubresource(UINT sub, const D3D12_BOX *box, const void *src, UINT row_pitch, UINT depth_pitch) override
    {
        return texture_rw(sub, box, const_cast<void *>(src), row_pitch, depth_pitch, 1);
    }
    HRESULT STDMETHODCALLTYPE ReadFromSubresource(void *dst, UINT row_pitch, UINT depth_pitch, UINT sub, const D3D12_BOX *box) override
    {
        return texture_rw(sub, box, dst, row_pitch, depth_pitch, 0);
    }
    void set_cpu_texture() { cpu_texture_ = true; }
    bool is_cpu_texture() const { return cpu_texture_; }
    /* Hands the texture handle over to another resource (planar video creation). */
    uint64_t take_texture()
    {
        uint64_t t = texture_;
        texture_ = 0;
        return t;
    }

    /* IUnknown appears twice (two bases); forward both to ComObject. */
    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }

    D3D12_RESOURCE_DESC *STDMETHODCALLTYPE GetDesc(D3D12_RESOURCE_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_GPU_VIRTUAL_ADDRESS STDMETHODCALLTYPE GetGPUVirtualAddress() override { return gpu_va_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return texture_; }

    uint64_t texture() const { return texture_; }
    /* The texture holding a plane: plane 1 of a planar video resource has its own (video_planar). */
    uint64_t texture(uint32_t plane) const { return plane && plane1_ ? plane1_ : texture_; }
    void set_plane1(uint64_t t) { plane1_ = t; }
    bool video() const { return plane1_ != 0; }
    const D3D12_RESOURCE_DESC &desc() const { return desc_; }
    /* Texture, mip, slice (and plane, within that texture) of a subresource index. */
    uint64_t sub_texture(UINT index, uint32_t *mip, uint32_t *slice, uint32_t *plane = nullptr) const
    {
        UINT mips = desc_.MipLevels ? desc_.MipLevels : 1;
        UINT layers = desc_.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : (desc_.DepthOrArraySize ? desc_.DepthOrArraySize : 1);
        uint32_t p = index / (mips * layers);
        *mip = index % mips;
        *slice = (index / mips) % layers;
        if (plane)
            *plane = plane1_ ? 0 : p;
        return texture(p);
    }

    HRESULT texture_rw(UINT sub, const D3D12_BOX *box, void *data, UINT row_pitch, UINT depth_pitch, uint32_t write)
    {
        if (!cpu_texture_ || !data)
            return E_INVALIDARG;
        UINT mips = desc_.MipLevels ? desc_.MipLevels : 1;
        UINT layers = desc_.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : (desc_.DepthOrArraySize ? desc_.DepthOrArraySize : 1);
        m4dx_texture_rw_params p = {};
        p.texture = sub_texture(sub, &p.mip, &p.slice);
        p.data = (uint64_t)(uintptr_t)data;
        p.row_pitch = row_pitch;
        p.depth_pitch = depth_pitch;
        p.write = write;
        const D3D12_RESOURCE_DESC pd = plane1_ ? video_plane_desc(desc_, sub / (mips * layers)) : desc_; /* the plane's size */
        auto dim = [](UINT64 v, UINT mip) { return (uint32_t)(v >> mip ? v >> mip : 1); };
        uint32_t w = dim(pd.Width, p.mip);
        uint32_t h = pd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D ? 1 : dim(pd.Height, p.mip);
        uint32_t d = pd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? dim(pd.DepthOrArraySize, p.mip) : 1;
        if (box) {
            /* Out-of-range or inverted boxes are invalid; an empty box inside the subresource is a no-op. */
            if (box->right < box->left || box->bottom < box->top || box->back < box->front || box->right > w || box->bottom > h || box->back > d)
                return E_INVALIDARG;
            UINT b = texel_info(pd.Format).block; /* block-compressed: block-aligned, or ending at the edge */
            if (b > 1 && (box->left % b || box->top % b || (box->right % b && box->right != w) || (box->bottom % b && box->bottom != h)))
                return E_INVALIDARG;
            if (box->right == box->left || box->bottom == box->top || box->back == box->front)
                return S_OK;
            p.x = box->left; p.y = box->top; p.z = box->front;
            p.w = box->right - box->left; p.h = box->bottom - box->top; p.d = box->back - box->front;
        } else {
            p.w = w; p.h = h; p.d = d;
        }
        return call(M4DX_CALL_TEXTURE_RW, &p) ? E_INVALIDARG : S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12Resource))
            return static_cast<ID3D12Resource *>(this);
        if (riid == __uuidof(IM4DXUnixObject))
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint64_t texture_;
    uint64_t plane1_ = 0; /* planar video formats: the texture of plane 1 */
    D3D12_RESOURCE_DESC desc_;
    uint64_t gpu_va_ = 0;
    uint64_t cpu_ = 0;
    bool cpu_texture_ = false;
    Heap *heap_ = nullptr;
    D3D12_HEAP_PROPERTIES heap_props_ = { D3D12_HEAP_TYPE_DEFAULT, D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_MEMORY_POOL_UNKNOWN, 1, 1 };
    D3D12_HEAP_FLAGS heap_flags_ = D3D12_HEAP_FLAG_NONE;
    bool committed_props_ = false; /* the two above come from CreateCommittedResource */
    bool reserved_ = false; /* CreateReservedResource */
    struct View { uint32_t format, first_mip, mips, first_slice, slices, view_type, swizzle, plane, uav; uint64_t handle, id; };
    /* Typed buffer views by (offset, elements, format, writable): a hash map, as apps create up to
     * millions of views of one buffer (vkd3d-proton test_typed_buffers_many_objects). */
    struct BufferViewKey {
        uint64_t offset;
        uint32_t elements, format;
        bool writable;
        bool operator==(const BufferViewKey &o) const { return offset == o.offset && elements == o.elements && format == o.format && writable == o.writable; }
    };
    struct BufferViewKeyHash {
        size_t operator()(const BufferViewKey &k) const
        {
            uint64_t h = k.offset * 0x9e3779b97f4a7c15ull;
            h ^= ((uint64_t)k.elements << 32 | k.format << 1 | k.writable) + 0x7f4a7c159e3779b9ull + (h << 6) + (h >> 2);
            return (size_t)h;
        }
    };
    struct BufferView { uint64_t handle, id; uint32_t pad; };
    std::unordered_map<BufferViewKey, BufferView, BufferViewKeyHash> bviews_;
    std::vector<View> views_;
    SRWLOCK lock_ = SRWLOCK_INIT;
    std::unordered_map<GpuDescriptor, UavInfo, DescriptorHash, DescriptorEqual> uavs_;
    SRWLOCK uav_lock_ = SRWLOCK_INIT;
};

/* ---------------------------------------------------------------- blob, root signature, PSO */

class Blob final : public ComObject<ID3D10Blob> {
public:
    explicit Blob(std::vector<uint8_t> data) : data_(std::move(data)) {}
    LPVOID STDMETHODCALLTYPE GetBufferPointer() override { return data_.data(); }
    SIZE_T STDMETHODCALLTYPE GetBufferSize() override { return data_.size(); }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D10Blob))
            return static_cast<ID3D10Blob *>(this);
        return nullptr;
    }

private:
    std::vector<uint8_t> data_;
};

class RootSignature final : public ComObject<Stub_ID3D12RootSignature> {
public:
    RootSignature(Device *dev, uint64_t h, RootSignatureData data, uint64_t hash) : device_(dev), handle_(h), data_(std::move(data)), hash_(hash) { data_.relink(); }
    D3D12_ROOT_SIGNATURE_FLAGS flags() const { return data_.flags; }
    ~RootSignature() override { release_handle(handle_); }
    uint64_t handle() const { return handle_; }
    uint64_t hash() const { return hash_; } /* of the serialized blob it was created from */
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12RootSignature))
            return static_cast<ID3D12RootSignature *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint64_t handle_;
    RootSignatureData data_;
    uint64_t hash_;
};

/* FNV-1a, for cached-PSO keys. */
static uint64_t fnv1a(uint64_t h, const void *data, size_t n)
{
    const auto *p = static_cast<const uint8_t *>(data);
    for (size_t i = 0; i < n; i++)
        h = (h ^ p[i]) * 0x100000001b3ull;
    return h;
}
static const uint64_t kFnvBasis = 0xcbf29ce484222325ull;

/* M4DX_NULL_PS: replace pixel shaders with null_ps.h shaders (constant output, no inputs or resources) to measure
   what the rest of a frame costs. "1" or "all": every pixel shader; otherwise a comma list of shader hashes (the
   FNV-1a 64 of the application's bytecode, as printed by M4DX_SHADER_DUMP). */
static bool null_ps_selected(const D3D12_SHADER_BYTECODE &ps)
{
    static const struct Sel {
        bool all = false;
        std::vector<uint64_t> hashes;
        Sel()
        {
            const char *e = std::getenv("M4DX_NULL_PS");
            if (!e || !*e || !std::strcmp(e, "0"))
                return;
            if (!std::strcmp(e, "1") || !std::strcmp(e, "all")) {
                all = true;
                return;
            }
            for (const char *q = e; *q;) {
                char *next;
                uint64_t h = std::strtoull(q, &next, 16);
                if (next != q)
                    hashes.push_back(h);
                q = *next ? next + 1 : next;
            }
        }
    } sel;
    if (sel.all)
        return true;
    if (sel.hashes.empty())
        return false;
    uint64_t h = fnv1a(kFnvBasis, ps.pShaderBytecode, ps.BytecodeLength);
    return std::find(sel.hashes.begin(), sel.hashes.end(), h) != sel.hashes.end();
}
static const char kCachedPsoMagic[8] = { 'M', '4', 'D', 'X', 'P', 'S', 'O', '1' };

/* A cached PSO blob is the magic plus a key over the shaders and the root signature: we don't
 * cache compiled code yet, but a blob must still be rejected when it doesn't match the desc. */
static HRESULT check_cached_pso(const D3D12_CACHED_PIPELINE_STATE &c, uint64_t key)
{
    if (!c.CachedBlobSizeInBytes)
        return S_OK;
    if (!c.pCachedBlob || c.CachedBlobSizeInBytes != 16 || std::memcmp(c.pCachedBlob, kCachedPsoMagic, 8))
        return D3D12_ERROR_DRIVER_VERSION_MISMATCH;
    uint64_t k;
    std::memcpy(&k, static_cast<const uint8_t *>(c.pCachedBlob) + 8, 8);
    return k == key ? S_OK : E_INVALIDARG;
}

/* Pipeline libraries keep their PSOs alive past the last public reference: a reload returns the
 * same object (with its private data), and only public references hold the device (as native).
 * g_pso_lock orders the last public Release against the library letting go. */
static SRWLOCK g_pso_lock = SRWLOCK_INIT;
/* Set by PipelineLibrary: Create*PipelineState only computes the desc hash into it and returns S_FALSE. */
static thread_local uint64_t *t_pso_hash_only;

class PipelineState final : public ComObject<Stub_ID3D12PipelineState> {
public:
    PipelineState(Device *dev, uint64_t h, uint64_t key, uint64_t desc_hash) : device_(dev), dev_(dev), handle_(h), key_(key), desc_hash_(desc_hash) {}
    ~PipelineState() override { release_handle(handle_); }
    uint64_t handle() const { return handle_; }
    /* Identifies the full pipeline description (type, shaders, root signature, every state). */
    uint64_t desc_hash() const { return desc_hash_; }
    ULONG STDMETHODCALLTYPE AddRef() override
    {
        AcquireSRWLockExclusive(&g_pso_lock);
        ULONG r = ++public_;
        if (r == 1)
            device_.acquire(dev_);
        ReleaseSRWLockExclusive(&g_pso_lock);
        return r;
    }
    ULONG STDMETHODCALLTYPE Release() override
    {
        AcquireSRWLockExclusive(&g_pso_lock);
        ULONG r = --public_;
        bool dead = !r && !libraries_;
        /* Not when it goes now: the destructor releases the handle first, then device_. The other way round the
         * device may be gone from the app's side when the unix side parks the pipeline for the GPU, and the two
         * would keep each other alive. */
        if (!r && !dead)
            device_.reset();
        ReleaseSRWLockExclusive(&g_pso_lock);
        if (dead)
            delete this;
        return r;
    }
    void library_hold()
    {
        AcquireSRWLockExclusive(&g_pso_lock);
        ++libraries_;
        ReleaseSRWLockExclusive(&g_pso_lock);
    }
    void library_drop()
    {
        AcquireSRWLockExclusive(&g_pso_lock);
        bool dead = !--libraries_ && !public_;
        ReleaseSRWLockExclusive(&g_pso_lock);
        if (dead)
            delete this;
    }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE GetCachedBlob(ID3DBlob **blob) override
    {
        if (!blob)
            return E_INVALIDARG;
        std::vector<uint8_t> b(16);
        std::memcpy(b.data(), kCachedPsoMagic, 8);
        std::memcpy(b.data() + 8, &key_, 8);
        *blob = new Blob(std::move(b));
        return S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12PipelineState))
            return static_cast<ID3D12PipelineState *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    Device *dev_;
    uint64_t handle_;
    uint64_t key_;
    uint64_t desc_hash_;
    ULONG public_ = 1, libraries_ = 0; /* under g_pso_lock */
};

/* ID3D12PipelineLibrary1: named PSOs. Load* checks the description against the stored one (a
 * mismatch, a missing name or the other pipeline type is E_INVALIDARG) and returns the stored
 * object. Serialized, a library keeps names and description hashes: after loading one, the first
 * Load of each name creates the PSO from the caller's description (fast: the MSC shader cache). */
class PipelineLibrary final : public ComObject<Stub_ID3D12PipelineLibrary1> {
public:
    PipelineLibrary(Device *dev) : device_(dev) {}
    ~PipelineLibrary() override
    {
        for (auto &e : entries_)
            if (e.second.pso)
                e.second.pso->library_drop();
    }
    /* Parses a Serialize blob; false if it isn't one. */
    bool deserialize(const uint8_t *p, size_t n);
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE StorePipeline(const WCHAR *name, ID3D12PipelineState *pso) override;
    HRESULT STDMETHODCALLTYPE LoadGraphicsPipeline(const WCHAR *name, const D3D12_GRAPHICS_PIPELINE_STATE_DESC *desc, REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE LoadComputePipeline(const WCHAR *name, const D3D12_COMPUTE_PIPELINE_STATE_DESC *desc, REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE LoadPipeline(const WCHAR *name, const D3D12_PIPELINE_STATE_STREAM_DESC *desc, REFIID riid, void **out) override;
    SIZE_T STDMETHODCALLTYPE GetSerializedSize() override;
    HRESULT STDMETHODCALLTYPE Serialize(void *data, SIZE_T size) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12PipelineLibrary) || riid == __uuidof(ID3D12PipelineLibrary1))
            return static_cast<ID3D12PipelineLibrary1 *>(this);
        return nullptr;
    }

private:
    struct Entry { uint64_t hash; PipelineState *pso; };
    template <class Create> HRESULT load(const WCHAR *name, REFIID riid, void **out, Create create);
    DeviceRef device_;
    std::map<std::wstring, Entry> entries_;
    SRWLOCK lock_ = SRWLOCK_INIT;
};

/* ---------------------------------------------------------------- queries, command signatures */

/* A query heap is a unix buffer holding resolved-format results; EndQuery writes into it on the
 * GPU timeline and ResolveQueryData is a buffer copy. */
class QueryHeap final : public ComObject<Stub_ID3D12QueryHeap> {
public:
    QueryHeap(Device *dev, uint64_t buffer, const D3D12_QUERY_HEAP_DESC &d) : device_(dev), buffer_(buffer), desc_(d) {}
    ~QueryHeap() override { release_handle(buffer_); }
    static UINT stride(D3D12_QUERY_HEAP_TYPE t)
    {
        switch (t) {
        case D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS: return sizeof(D3D12_QUERY_DATA_PIPELINE_STATISTICS);
        case (D3D12_QUERY_HEAP_TYPE)7 /* PIPELINE_STATISTICS1: 14 u64 (adds AS/MS counters) */: return 14 * sizeof(UINT64);
        case D3D12_QUERY_HEAP_TYPE_SO_STATISTICS: return sizeof(D3D12_QUERY_DATA_SO_STATISTICS);
        default: return 8;
        }
    }
    uint64_t buffer() const { return buffer_; }
    const D3D12_QUERY_HEAP_DESC &desc() const { return desc_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12QueryHeap))
            return static_cast<ID3D12QueryHeap *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint64_t buffer_;
    D3D12_QUERY_HEAP_DESC desc_;
};

class CommandSignature final : public ComObject<Stub_ID3D12CommandSignature> {
public:
    CommandSignature(Device *dev, uint32_t kind, UINT stride, uint32_t draw_offset, const std::vector<m4dx_indirect_patch> &patches)
        : device_(dev), kind_(kind), stride_(stride), draw_offset_(draw_offset), patches_(patches) {}
    uint32_t kind() const { return kind_; } /* M4DX_INDIRECT_*, 0 = unsupported layout */
    UINT stride() const { return stride_; }
    uint32_t draw_offset() const { return draw_offset_; }
    const std::vector<m4dx_indirect_patch> &patches() const { return patches_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12CommandSignature))
            return static_cast<ID3D12CommandSignature *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint32_t kind_;
    UINT stride_;
    uint32_t draw_offset_;
    std::vector<m4dx_indirect_patch> patches_;
};

/* ---------------------------------------------------------------- fence */

/* Shared fences (CreateSharedHandle / OpenSharedHandle, same process only): every opened handle is
 * a sibling Fence object over the same unix fence. `objects` counts the Fence objects plus the
 * handles (never closed as far as we can tell: Wine doesn't tell us), `live` the siblings that
 * still have public references; the unix fence is signalled to UINT64_MAX when `live` drops to 0. */
struct FenceShare { int objects, live; };
/* objects: Fence objects + open handles; a handle found closed when the last sibling goes is dropped. */
static std::unordered_map<uint64_t, FenceShare> g_fence_shares;
static std::unordered_map<HANDLE, uint64_t> g_fence_handles; /* the app's handle -> unix fence */
static std::unordered_map<HANDLE, uint64_t> g_fence_handle_refs; /* our duplicate of each -> unix fence */
static SRWLOCK g_share_lock = SRWLOCK_INIT;

/* Whether the app still has a handle to the object behind our duplicate `mine` (handle values are
 * reused, so the app's own value can't be checked). */
static bool app_handle_open(HANDLE mine)
{
    using NtQueryObjectFn = LONG(WINAPI *)(HANDLE, int, void *, ULONG, ULONG *);
    static auto query = reinterpret_cast<NtQueryObjectFn>(GetProcAddress(GetModuleHandleW(L"ntdll.dll"), "NtQueryObject"));
    ULONG info[16] = {}; /* OBJECT_BASIC_INFORMATION: Attributes, GrantedAccess, HandleCount, ... */
    if (!query || query(mine, 0 /* ObjectBasicInformation */, info, sizeof(info), nullptr) < 0)
        return true; /* can't tell: keep the fence */
    return info[2] > 1;
}

class Fence final : public ComObject<Stub_ID3D12Fence>, public IM4DXUnixObject {
public:
    Fence(Device *dev, uint64_t h, bool sibling = false) : device_(dev), fence_(h), shared_(sibling)
    {
        if (sibling) {
            AcquireSRWLockExclusive(&g_share_lock);
            auto &e = g_fence_shares[h];
            e.objects++;
            e.live++;
            ReleaseSRWLockExclusive(&g_share_lock);
        }
    }
    ~Fence() override
    {
        bool last = true;
        AcquireSRWLockExclusive(&g_share_lock);
        if (shared_) {
            auto it = g_fence_shares.find(fence_);
            last = !--it->second.objects;
            if (last)
                g_fence_shares.erase(it);
        }
        ReleaseSRWLockExclusive(&g_share_lock);
        if (last)
            release_handle(fence_);
    }
    /* CreateSharedHandle: from now on this fence's unix object is shared; the handle holds a reference. */
    void share_handle(HANDLE h)
    {
        AcquireSRWLockExclusive(&g_share_lock);
        if (!shared_) {
            shared_ = true;
            g_fence_shares[fence_] = { 1, public_ ? 1 : 0 };
        }
        g_fence_shares[fence_].objects++;
        g_fence_handles[h] = fence_;
        HANDLE mine = nullptr;
        if (DuplicateHandle(GetCurrentProcess(), h, GetCurrentProcess(), &mine, 0, FALSE, DUPLICATE_SAME_ACCESS))
            g_fence_handle_refs[mine] = fence_;
        ReleaseSRWLockExclusive(&g_share_lock);
    }

    /* The app's references (public_) and ours (total_ counts both): the waiting list and
     * SetEventOnCompletion threads (M4DX_FENCE_THREAD_PER_WAIT=1) keep the unix fence alive
     * without changing what Release returns. When the last public reference goes, everything still
     * waiting on it is unblocked, on the CPU at once and on the GPU (queue Waits) once the GPU signals
     * already issued on it have landed (the unix side then sets UINT64_MAX), as on Windows (vkd3d-proton
     * test_fence_wait_robustness). */
    ULONG STDMETHODCALLTYPE AddRef() override
    {
        ++total_;
        return ++public_;
    }
    ULONG STDMETHODCALLTYPE Release() override
    {
        ULONG r = --public_;
        bool last = true;
        if (!r) {
            AcquireSRWLockExclusive(&g_share_lock);
            if (shared_ && (last = !--g_fence_shares[fence_].live)) {
                /* An open shared handle keeps the fence alive too (as the kernel object does on
                 * Windows); closed ones are forgotten here, the only time we can notice them. */
                for (auto it = g_fence_handle_refs.begin(); it != g_fence_handle_refs.end();) {
                    if (it->second != fence_) {
                        ++it;
                    } else if (app_handle_open(it->first)) {
                        last = false;
                        ++it;
                    } else {
                        CloseHandle(it->first);
                        g_fence_shares[fence_].objects--;
                        it = g_fence_handle_refs.erase(it);
                    }
                }
                if (last) /* the app's handle values are dead (or reused by now) */
                    for (auto it = g_fence_handles.begin(); it != g_fence_handles.end();)
                        it = it->second == fence_ ? g_fence_handles.erase(it) : std::next(it);
            }
            ReleaseSRWLockExclusive(&g_share_lock);
        }
        if (!r && !last) {
            device_.reset(); /* a sibling still holds the fence: its waiters keep waiting */
        } else if (!r) {
            /* QUEUE_WAIT with no queue: the unix side lets GPU waiters go once the GPU signals already issued on
               the fence have landed (a queue Wait for a value one of them reaches stays behind it), then sets
               UINT64_MAX. A CPU signal here let the other queue's work run early (UE4 async compute). */
            m4dx_queue_fence_params p = { 0, fence_, UINT64_MAX };
            call(M4DX_CALL_QUEUE_WAIT, &p);
            fire_waiters(UINT64_MAX);
            /* Waiter threads and the waiting list may keep the fence a moment longer; the app
             * sees the device reference go now, as on Windows. */
            device_.reset();
        }
        internal_release();
        return r;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return fence_; }

    UINT64 STDMETHODCALLTYPE GetCompletedValue() override
    {
        UINT64 v = completed();
        /* Reaching a value here must also set the events of fences signalled before it. */
        if (g_waiting_count.load(std::memory_order_relaxed))
            fire_all();
        return v;
    }
    UINT64 completed()
    {
        m4dx_fence_get_params p = { fence_, 0 };
        call(M4DX_CALL_FENCE_GET, &p);
        return p.value;
    }
    /* The highest value since the last call, also one a rewind (a Signal of a lower value) took back since: it was
     * reached, so its events are due. Told once, so only fire_all asks. */
    UINT64 reached()
    {
        m4dx_fence_get_params p = { fence_, M4DX_FENCE_GET_REACHED };
        call(M4DX_CALL_FENCE_GET, &p);
        return p.value;
    }
    HRESULT STDMETHODCALLTYPE Signal(UINT64 value) override
    {
        m4dx_queue_fence_params p = { 0, fence_, value };
        if (call(M4DX_CALL_QUEUE_SIGNAL, &p))
            return E_FAIL;
        /* Events of a CPU signal are set before Signal returns. */
        fire_waiters(GetCompletedValue());
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetEventOnCompletion(UINT64 value, HANDLE event) override
    {
        if (!event) {
            m4dx_fence_wait_params p = { fence_, value, 0xffffffffu, 0 };
            call(M4DX_CALL_FENCE_WAIT, &p);
            if (g_waiting_count.load(std::memory_order_relaxed))
                fire_all();
            return S_OK;
        }
        fire_all(this); /* what the fence reached before this call must not set the new event */
        if (completed() >= value) {
            SetEvent(event);
            return S_OK;
        }
        /* The process's one fence-event thread (event_thread) wakes when the unix side sees the
         * value reached and sets the events of every reached value; a CPU Signal or GetCompletedValue
         * sets them too. Whichever comes first sets the event, exactly once. The entry is listed
         * before the wake is asked for, so the wake always finds it. */
        auto w = std::make_shared<Waiter>();
        w->value = value;
        DuplicateHandle(GetCurrentProcess(), event, GetCurrentProcess(), &w->event, 0, FALSE, DUPLICATE_SAME_ACCESS);
        AcquireSRWLockExclusive(&lock_);
        waiters_.push_back(w);
        ReleaseSRWLockExclusive(&lock_);
        register_waiting();
        if (!thread_per_wait() && start_event_thread()) {
            m4dx_fence_notify_params p = { fence_, value };
            if (!call(M4DX_CALL_FENCE_NOTIFY, &p))
                return S_OK;
        }
        /* M4DX_FENCE_THREAD_PER_WAIT=1 (A/B), or no event thread: a thread of its own blocks in the
         * unix side for GPU progress. */
        ++total_;
        struct Ctx { Fence *self; std::shared_ptr<Waiter> w; };
        auto *ctx = new Ctx{ this, w };
        HANDLE t = CreateThread(nullptr, 0, [](LPVOID arg) -> DWORD {
            auto *c = static_cast<Ctx *>(arg);
            m4dx_fence_wait_params p = { c->self->fence_, c->w->value, 0xffffffffu, 0 };
            call(M4DX_CALL_FENCE_WAIT, &p);
            Fence::fire_all();
            if (p.reached && !c->w->fired.exchange(true)) /* reached, then set back: fire_all saw the lower value */
                SetEvent(c->w->event);
            c->self->internal_release();
            delete c;
            return 0;
        }, ctx, 0, nullptr);
        if (t)
            CloseHandle(t);
        else {
            internal_release();
            delete ctx;
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12Fence))
            return static_cast<ID3D12Fence *>(this);
        if (riid == __uuidof(IM4DXUnixObject))
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    struct Waiter {
        UINT64 value = 0;
        HANDLE event = nullptr;
        std::atomic<bool> fired{ false };
        ~Waiter() { if (event) CloseHandle(event); }
    };
    /* Sets (once) and drops the events of every waiter whose value was reached; returns how many it set. */
    size_t fire_waiters(UINT64 completed)
    {
        size_t n = 0;
        AcquireSRWLockExclusive(&lock_);
        for (size_t i = 0; i < waiters_.size();) {
            if (waiters_[i]->value <= completed) {
                if (!waiters_[i]->fired.exchange(true)) {
                    SetEvent(waiters_[i]->event);
                    n++;
                }
                waiters_.erase(waiters_.begin() + i);
            } else {
                i++;
            }
        }
        ReleaseSRWLockExclusive(&lock_);
        return n;
    }
    void internal_release()
    {
        if (!--total_)
            delete this;
    }

    /* SetEventOnCompletion with an event and a value not yet reached: by default one persistent
     * thread per process waits for every fence (as D3DMetal does). A thread per wait (the old way)
     * cost ~0.5 ms of start-up and teardown each, ~3 per frame on HZD, with the caller blocked in
     * NtResumeThread. M4DX_FENCE_THREAD_PER_WAIT=1 brings that back for A/B. */
    static bool thread_per_wait()
    {
        static const bool v = [] { const char *e = std::getenv("M4DX_FENCE_THREAD_PER_WAIT"); return e && *e && std::strcmp(e, "0"); }();
        return v;
    }
    static bool start_event_thread()
    {
        static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
        static bool ok = false;
        InitOnceExecuteOnce(&once, [](PINIT_ONCE, PVOID, PVOID *) -> BOOL {
            /* The thread runs our code until the process ends: keep d3d12.dll loaded past a FreeLibrary. */
            HMODULE self = nullptr;
            GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                               reinterpret_cast<LPCWSTR>(&event_thread), &self);
            HANDLE t = CreateThread(nullptr, 0, event_thread, nullptr, 0, nullptr);
            if (t) {
                SetThreadDescription(t, L"m4dx-fence-events");
                CloseHandle(t);
                ok = true;
            } else {
                M4DX_LOG("fence events: CreateThread failed (%lu); one thread per wait", GetLastError());
            }
            return TRUE;
        }, nullptr, nullptr);
        return ok;
    }
    /* Blocks in the unix side until a FENCE_NOTIFY value is reached, then sets the events of every
     * reached value of every fence (fire_all: also those of other fences, in signal order). It holds
     * no fence reference: the waiting list does. The 1 s timeout is a safety net only; an event it
     * finds reached means a wake was missed, and is logged once. Lives as long as the process. */
    static DWORD WINAPI event_thread(LPVOID)
    {
        uint64_t seq = 0;
        bool logged = false;
        for (;;) {
            m4dx_fence_notify_wait_params p = { seq, 1000, 0 };
            LONG st = call(M4DX_CALL_FENCE_NOTIFY_WAIT, &p);
            seq = p.seq;
            if (st && st != 0x102 /* STATUS_TIMEOUT */) {
                Sleep(1); /* not expected: don't spin */
                continue;
            }
            size_t fired = g_waiting_count.load(std::memory_order_relaxed) ? fire_all() : 0;
            if (st && fired && !logged) {
                logged = true;
                M4DX_LOG("fence events: %zu event(s) found reached by the 1 s poll, not by a wake", fired);
            }
        }
        return 0;
    }

    /* Every fence with pending event waiters, each holding a reference. A waiter thread that wakes
     * fires the reached events of all of them, not just its own fence's: on Windows events are set
     * in GPU signal order, and apps (and vkd3d-proton's wait_queue_idle) wait on one fence and then
     * expect an event of another fence, signalled earlier on the same queue, to be set already. */
    static SRWLOCK g_wait_lock;
    static std::vector<Fence *> g_waiting;
    static std::atomic<size_t> g_waiting_count;
    void register_waiting()
    {
        AcquireSRWLockExclusive(&g_wait_lock);
        if (std::find(g_waiting.begin(), g_waiting.end(), this) == g_waiting.end()) {
            ++total_;
            g_waiting.push_back(this);
            g_waiting_count = g_waiting.size();
        }
        ReleaseSRWLockExclusive(&g_wait_lock);
    }
    /* `also`: a fence whose reached value is asked for (and so forgotten) even if nothing waits on it. */
    static size_t fire_all(Fence *also = nullptr)
    {
        size_t n = 0;
        std::vector<Fence *> drop;
        AcquireSRWLockExclusive(&g_wait_lock);
        /* Objects opened from one shared handle have one unix fence, which tells a value taken back only once. */
        std::vector<std::pair<uint64_t, UINT64>> shared;
        auto reached = [&](Fence *f) {
            for (auto &s : shared)
                if (s.first == f->fence_)
                    return s.second;
            UINT64 v = f->reached();
            if (f->shared_ || f == also)
                shared.push_back({ f->fence_, v });
            return v;
        };
        if (also)
            reached(also);
        for (size_t i = 0; i < g_waiting.size();) {
            Fence *f = g_waiting[i];
            n += f->fire_waiters(reached(f));
            AcquireSRWLockShared(&f->lock_);
            bool empty = f->waiters_.empty();
            ReleaseSRWLockShared(&f->lock_);
            if (empty) {
                drop.push_back(f);
                g_waiting.erase(g_waiting.begin() + i);
            } else {
                i++;
            }
        }
        g_waiting_count = g_waiting.size();
        ReleaseSRWLockExclusive(&g_wait_lock);
        for (Fence *f : drop)
            f->internal_release();
        return n;
    }

    DeviceRef device_;
    uint64_t fence_;
    bool shared_; /* under g_share_lock */
    std::atomic<ULONG> public_{ 1 }, total_{ 1 };
    SRWLOCK lock_ = SRWLOCK_INIT;
    std::vector<std::shared_ptr<Waiter>> waiters_;
};

SRWLOCK Fence::g_wait_lock = SRWLOCK_INIT;
std::vector<Fence *> Fence::g_waiting;
std::atomic<size_t> Fence::g_waiting_count{ 0 };

static uint64_t unix_handle_of(IUnknown *obj)
{
    IM4DXUnixObject *u = nullptr;
    if (!obj || FAILED(obj->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u)))
        return 0;
    uint64_t h = u->UnixHandle();
    u->Release();
    return h;
}

/* ---------------------------------------------------------------- allocator + command list */

class CommandList;
class CommandAllocator final : public ComObject<Stub_ID3D12CommandAllocator> {
public:
    CommandAllocator(Device *dev, D3D12_COMMAND_LIST_TYPE t) : device_(dev), type_(t)
    {
        /* Wire v20: the unix allocator (MTL4CommandAllocator + upload arena) that Close() encodes into. 0 = none:
           lists are then encoded at submit, as before. */
        m4dx_allocator_create_params p = { device_unix(dev), (uint32_t)t, 0, 0 };
        if (!call(M4DX_CALL_ALLOCATOR_CREATE, &p))
            handle_ = p.allocator;
    }
    /* D3D12: an allocator can't be reset while a list is recording into it, and only one list records at a time. */
    HRESULT STDMETHODCALLTYPE Reset() override
    {
        if (recording_list_)
            return E_FAIL;
        if (handle_) {
            m4dx_allocator_reset_params p = { handle_ };
            call(M4DX_CALL_ALLOCATOR_RESET, &p);
        }
        return S_OK;
    }
    uint64_t handle() const { return handle_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;
    D3D12_COMMAND_LIST_TYPE type() const { return type_; }
    CommandList *recording_list_ = nullptr; /* the list recording into this allocator (no reference either way) */
    ~CommandAllocator() override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12CommandAllocator))
            return static_cast<ID3D12CommandAllocator *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    [[maybe_unused]] D3D12_COMMAND_LIST_TYPE type_;
    uint64_t handle_ = 0;
};

class CommandList final : public ComObject<Stub_ID3D12GraphicsCommandList9>, public IM4DXCommandListExt {
public:
    CommandList(Device *dev, D3D12_COMMAND_LIST_TYPE t) : device_(dev), type_(t) {}

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    /* IM4DXCommandListExt: M4DX's nvngx.dll records its upscale op (wire v34) here. */
    HRESULT STDMETHODCALLTYPE AppendRecord(uint16_t op, const void *rec, uint32_t size) override
    {
        if (!recording_ || op != M4DX_OP_UPSCALE || !rec || size != sizeof(m4dx_cmd_upscale))
            return E_INVALIDARG;
        m4dx_cmd_upscale c;
        memcpy(&c, rec, sizeof(c));
        append(op, &c, sizeof(c));
        return S_OK;
    }

    D3D12_COMMAND_LIST_TYPE STDMETHODCALLTYPE GetType() override { return type_; }
    HRESULT STDMETHODCALLTYPE Close() override
    {
        if (!recording_)
            return E_FAIL;
        recording_ = false;
        encode_at_close();
        detach_allocator();
        return invalid_ ? E_INVALIDARG : S_OK; /* a call recorded with invalid arguments */
    }
    HRESULT STDMETHODCALLTYPE Reset(ID3D12CommandAllocator *allocator, ID3D12PipelineState *initial) override
    {
        auto *alloc = static_cast<CommandAllocator *>(allocator);
        if (!alloc || alloc->type() != type_ || (alloc->recording_list_ && alloc->recording_list_ != this))
            return E_INVALIDARG;
        detach_allocator();
        release_enc(); /* the unix side keeps its own reference while a submission of the old contents runs */
        alloc->recording_list_ = this;
        alloc_ = alloc;
        stream_.clear();
        recording_ = true;
        invalid_ = false;
        if (initial)
            SetPipelineState(initial);
        return S_OK;
    }
    void STDMETHODCALLTYPE SetPredication(ID3D12Resource *buffer, UINT64 offset, D3D12_PREDICATION_OP op) override
    {
        m4dx_cmd_set_predication c = {};
        c.buffer = buffer ? unix_handle_of(buffer) : 0;
        c.offset = offset;
        c.op = op;
        append(M4DX_OP_SET_PREDICATION, &c, sizeof(c));
    }
    /* ---- ID3D12GraphicsCommandList1-4 ---- */
    void STDMETHODCALLTYPE SOSetTargets(UINT start, UINT count, const D3D12_STREAM_OUTPUT_BUFFER_VIEW *views) override
    {
        if (start >= 4)
            return;
        m4dx_cmd_so_targets c = {};
        c.start = start;
        c.count = count > 4 - start ? 4 - start : count;
        for (UINT i = 0; i < c.count && views; i++)
            c.views[i] = { views[i].BufferLocation, views[i].SizeInBytes, views[i].BufferFilledSizeLocation };
        append(M4DX_OP_SO_SET_TARGETS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE WriteBufferImmediate(UINT count, const D3D12_WRITEBUFFERIMMEDIATE_PARAMETER *params, const D3D12_WRITEBUFFERIMMEDIATE_MODE *modes) override
    {
        /* The modes only order the write against other GPU work, and every op is ordered here. */
        for (UINT i = 0; modes && i < count; i++)
            if (modes[i] > D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT) {
                invalid_ = true;
                return;
            }
        for (UINT i = 0; params && i < count; i++) {
            m4dx_cmd_write_immediate c = {};
            c.gpu_va = params[i].Dest;
            c.value = params[i].Value;
            append(M4DX_OP_WRITE_IMMEDIATE, &c, sizeof(c));
        }
    }
    void STDMETHODCALLTYPE SetProtectedResourceSession(ID3D12ProtectedResourceSession *session) override
    {
        if (session)
            M4DX_STUB("ID3D12GraphicsCommandList3::SetProtectedResourceSession(non-null)");
    }
    void STDMETHODCALLTYPE SetViewInstanceMask(UINT mask) override
    {
        if (mask > 1)
            M4DX_STUB("SetViewInstanceMask with more than one view");
    }
    void STDMETHODCALLTYPE ResolveSubresourceRegion(ID3D12Resource *dst, UINT dst_sub, UINT x, UINT y, ID3D12Resource *src, UINT src_sub, D3D12_RECT *rect,
                                                    DXGI_FORMAT format, D3D12_RESOLVE_MODE mode) override
    {
        if (mode == D3D12_RESOLVE_MODE_DECOMPRESS) {
            /* MSAA -> MSAA copy of the rect (in place with no offset: nothing to do). */
            if (dst == src && dst_sub == src_sub && !x && !y)
                return;
            D3D12_TEXTURE_COPY_LOCATION dl = {}, sl = {};
            dl.pResource = dst; dl.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; dl.SubresourceIndex = dst_sub;
            sl.pResource = src; sl.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; sl.SubresourceIndex = src_sub;
            D3D12_BOX box;
            const D3D12_BOX *bp = nullptr;
            if (rect) {
                box = { (UINT)rect->left, (UINT)rect->top, 0, (UINT)rect->right, (UINT)rect->bottom, 1 };
                bp = &box;
            }
            CopyTextureRegion(&dl, x, y, 0, &sl, bp);
            return;
        }
        if (mode != D3D12_RESOLVE_MODE_AVERAGE && mode != D3D12_RESOLVE_MODE_MIN && mode != D3D12_RESOLVE_MODE_MAX) {
            M4DX_STUB("ResolveSubresourceRegion with sampler-feedback modes");
            return;
        }
        resolve(dst, dst_sub, x, y, src, src_sub, rect, format, mode);
    }
    /* Render passes: OMSetRenderTargets plus the clears of CLEAR beginning accesses; RESOLVE
     * ending accesses run at EndRenderPass. Load/store hints otherwise don't apply (every pass loads
     * and stores). */
    void STDMETHODCALLTYPE BeginRenderPass(UINT count, const D3D12_RENDER_PASS_RENDER_TARGET_DESC *rts, const D3D12_RENDER_PASS_DEPTH_STENCIL_DESC *ds,
                                           D3D12_RENDER_PASS_FLAGS) override
    {
        pass_resolves_.clear();
        std::vector<D3D12_CPU_DESCRIPTOR_HANDLE> handles;
        for (UINT i = 0; i < count && rts; i++)
            handles.push_back(rts[i].cpuDescriptor);
        OMSetRenderTargets(count, handles.empty() ? nullptr : handles.data(), FALSE, ds ? &ds->cpuDescriptor : nullptr);
        for (UINT i = 0; i < count && rts; i++) {
            if (rts[i].BeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR)
                ClearRenderTargetView(rts[i].cpuDescriptor, rts[i].BeginningAccess.Clear.ClearValue.Color, 0, nullptr);
            queue_resolve(rts[i].EndingAccess);
        }
        if (ds) {
            UINT flags = 0;
            if (ds->DepthBeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR)
                flags |= D3D12_CLEAR_FLAG_DEPTH;
            if (ds->StencilBeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR)
                flags |= D3D12_CLEAR_FLAG_STENCIL;
            if (flags)
                ClearDepthStencilView(ds->cpuDescriptor, (D3D12_CLEAR_FLAGS)flags, ds->DepthBeginningAccess.Clear.ClearValue.DepthStencil.Depth,
                                      ds->StencilBeginningAccess.Clear.ClearValue.DepthStencil.Stencil, 0, nullptr);
            queue_resolve(ds->DepthEndingAccess);
            /* The stencil plane has its own ending access (its subresources name plane 1). */
            auto *d = reinterpret_cast<const Descriptor *>(ds->cpuDescriptor.ptr);
            if (d && format_planes((DXGI_FORMAT)d->format) == 2)
                queue_resolve(ds->StencilEndingAccess);
        }
    }
    void STDMETHODCALLTYPE EndRenderPass() override
    {
        for (auto &r : pass_resolves_)
            ResolveSubresourceRegion(r.dst, r.dst_sub, r.x, r.y, r.src, r.src_sub, r.full ? nullptr : &r.rect, r.format, r.mode);
        pass_resolves_.clear();
    }
    void STDMETHODCALLTYPE ClearRenderTargetView(D3D12_CPU_DESCRIPTOR_HANDLE rtv, const FLOAT color[4], UINT rect_count, const D3D12_RECT *rects) override
    {
        auto *d = reinterpret_cast<const Descriptor *>(rtv.ptr);
        if (!d || d->type != 1)
            return;
        m4dx_cmd_clear_rtv c = {};
        c.texture = d->texture;
        std::memcpy(c.rgba, color, sizeof(c.rgba));
        c.dxgi_format = d->format;
        c.mip = d->mip;
        c.slice = d->slice;
        if (!rects)
            rect_count = 0;
        for (UINT s = 0; s < (d->slices ? d->slices : 1u); s++) {
            c.slice = d->slice + s;
            for (UINT i = 0; i < rect_count; i++) {
                c.has_rect = 1;
                c.rect = { rects[i].left, rects[i].top, rects[i].right, rects[i].bottom };
                append(M4DX_OP_CLEAR_RTV, &c, sizeof(c));
            }
            if (!rect_count)
                append(M4DX_OP_CLEAR_RTV, &c, sizeof(c));
        }
    }
    void STDMETHODCALLTYPE ClearDepthStencilView(D3D12_CPU_DESCRIPTOR_HANDLE dsv, D3D12_CLEAR_FLAGS flags, FLOAT depth, UINT8 stencil, UINT rect_count, const D3D12_RECT *rects) override
    {
        auto *d = reinterpret_cast<const Descriptor *>(dsv.ptr);
        if (!d || (d->type & 0xff) != 2)
            return;
        m4dx_cmd_clear_dsv c = {};
        c.texture = d->texture;
        c.depth = depth;
        c.stencil = stencil;
        c.flags = flags;
        c.mip = d->mip;
        c.slice = d->slice;
        if (!rects)
            rect_count = 0;
        for (UINT s = 0; s < (d->slices ? d->slices : 1u); s++) {
            c.slice = d->slice + s;
            for (UINT i = 0; i < rect_count; i++) {
                c.has_rect = 1;
                c.rect = { rects[i].left, rects[i].top, rects[i].right, rects[i].bottom };
                append(M4DX_OP_CLEAR_DSV, &c, sizeof(c));
            }
            if (!rect_count)
                append(M4DX_OP_CLEAR_DSV, &c, sizeof(c));
        }
    }
    void STDMETHODCALLTYPE ClearUnorderedAccessViewUint(D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_CPU_DESCRIPTOR_HANDLE cpu, ID3D12Resource *res, const UINT values[4],
                                                        UINT rects, const D3D12_RECT *rect_list) override
    {
        clear_uav(cpu, res, values, false, rects, rect_list);
    }
    void STDMETHODCALLTYPE ClearUnorderedAccessViewFloat(D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_CPU_DESCRIPTOR_HANDLE cpu, ID3D12Resource *res, const FLOAT values[4],
                                                         UINT rects, const D3D12_RECT *rect_list) override
    {
        clear_uav(cpu, res, values, true, rects, rect_list);
    }
    /* PIPELINE_STATISTICS and PIPELINE_STATISTICS1 (10; not in our headers yet): emulated on the
     * unix side (queue.rs pstats_*). */
    static bool is_pipeline_stats(D3D12_QUERY_TYPE t) { return t == D3D12_QUERY_TYPE_PIPELINE_STATISTICS || t == (D3D12_QUERY_TYPE)10; }
    void STDMETHODCALLTYPE BeginQuery(ID3D12QueryHeap *heap, D3D12_QUERY_TYPE type, UINT index) override
    {
        auto *h = static_cast<QueryHeap *>(heap);
        bool so = type == D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0;
        bool pstats = is_pipeline_stats(type);
        if (!h || (type != D3D12_QUERY_TYPE_OCCLUSION && type != D3D12_QUERY_TYPE_BINARY_OCCLUSION && !so && !pstats))
            return;
        m4dx_cmd_write_query c = {};
        c.buffer = h->buffer();
        c.size = QueryHeap::stride(h->desc().Type);
        c.offset = (uint64_t)index * c.size;
        c.kind = so ? M4DX_QUERY_SO_BEGIN : pstats ? M4DX_QUERY_PSTATS_BEGIN : M4DX_QUERY_OCCLUSION_BEGIN;
        append(M4DX_OP_WRITE_QUERY, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE OMSetBlendFactor(const FLOAT f[4]) override
    {
        m4dx_cmd_blend_factor c = {};
        for (int i = 0; i < 4; i++)
            c.rgba[i] = f ? f[i] : 1.0f;
        append(M4DX_OP_SET_BLEND_FACTOR, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE OMSetStencilRef(UINT ref) override
    {
        m4dx_cmd_set_u32 c = {};
        c.value = ref;
        append(M4DX_OP_SET_STENCIL_REF, &c, sizeof(c));
    }
    /* ---- ID3D12GraphicsCommandList8-9 ---- */
    void STDMETHODCALLTYPE OMSetFrontAndBackStencilRef(UINT front, UINT back) override
    {
        m4dx_cmd_stencil_refs c = {};
        c.front = front;
        c.back = back;
        append(M4DX_OP_SET_STENCIL_REFS, &c, sizeof(c));
    }
    /* Used by pipelines created with D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS. */
    void STDMETHODCALLTYPE RSSetDepthBias(FLOAT bias, FLOAT clamp, FLOAT slope) override
    {
        m4dx_cmd_depth_bias c = {};
        c.bias = bias;
        c.clamp = clamp;
        c.slope = slope;
        append(M4DX_OP_SET_DEPTH_BIAS, &c, sizeof(c));
    }
    /* Dynamic strip cut values aren't supported (OPTIONS15 reports none); the PSO's IBStripCutValue
     * is honoured for direct indexed draws (queue.rs strip_cut_rewrite). */
    void STDMETHODCALLTYPE IASetIndexBufferStripCutValue(D3D12_INDEX_BUFFER_STRIP_CUT_VALUE) override {}
    void STDMETHODCALLTYPE ResolveSubresource(ID3D12Resource *dst, UINT dst_sub, ID3D12Resource *src, UINT src_sub, DXGI_FORMAT format) override
    {
        /* The runtime rejects (Close fails) an unknown or typeless resolve format, and one whose
         * texel size isn't the resources' (vkd3d-proton test_multisample_resolve_strongly_typed). */
        auto *sr = static_cast<Resource *>(src);
        if (format == DXGI_FORMAT_UNKNOWN || is_typeless(format) ||
            (sr && texel_info(format).bytes && texel_info(sr->desc().Format).bytes &&
             texel_info(format).bytes != texel_info(sr->desc().Format).bytes)) {
            invalid_ = true;
            return;
        }
        resolve(dst, dst_sub, 0, 0, src, src_sub, nullptr, format);
    }
    void resolve(ID3D12Resource *dst, UINT dst_sub, UINT x, UINT y, ID3D12Resource *src, UINT src_sub, const D3D12_RECT *rect, DXGI_FORMAT format,
                 D3D12_RESOLVE_MODE mode = D3D12_RESOLVE_MODE_AVERAGE)
    {
        auto *d = static_cast<Resource *>(dst), *sr = static_cast<Resource *>(src);
        if (!d || !sr)
            return;
        m4dx_cmd_resolve c = {};
        c.src = sr->texture();
        c.dst = d->texture();
        uint32_t mip, plane = 0;
        subresource(sr->desc(), src_sub, &mip, &c.src_slice, &plane);
        subresource(d->desc(), dst_sub, &c.dst_mip, &c.dst_slice);
        c.format = format;
        c.mode = mode | (plane ? 0x100u : 0u); /* 0x100: the stencil plane */
        const auto &sd = sr->desc();
        bool full = (!rect || (!rect->left && !rect->top && (UINT64)rect->right >= sd.Width && (UINT)rect->bottom >= sd.Height)) && !x && !y;
        if (!full) {
            c.has_region = 1;
            c.dst_x = x;
            c.dst_y = y;
            D3D12_RECT r = rect ? *rect : D3D12_RECT{ 0, 0, (LONG)sd.Width, (LONG)sd.Height };
            c.rect[0] = r.left; c.rect[1] = r.top; c.rect[2] = r.right; c.rect[3] = r.bottom;
            if (r.right <= r.left || r.bottom <= r.top)
                return;
        }
        append(M4DX_OP_RESOLVE, &c, sizeof(c));
    }
    /* Recorded for the unix side, which may then skip loading the discarded subresources in the next
     * render pass that attaches them (src/unix/src/discard.rs). Regions with rects are ignored. */
    void STDMETHODCALLTYPE DiscardResource(ID3D12Resource *resource, const D3D12_DISCARD_REGION *region) override
    {
        auto *r = static_cast<Resource *>(resource);
        if (!r || !r->texture() || r->video() || r->desc().Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
            return;
        if (region && region->NumRects && region->pRects)
            return;
        const auto &d = r->desc();
        UINT mips = d.MipLevels ? d.MipLevels : 1;
        UINT layers = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : (d.DepthOrArraySize ? d.DepthOrArraySize : 1);
        UINT total = mips * layers * format_planes(d.Format);
        m4dx_cmd_discard c = {};
        c.texture = r->texture();
        c.kind = M4DX_DISCARD_RESOURCE | (d.Flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS ? M4DX_DISCARD_SIMULTANEOUS : 0);
        if (!region || (!region->FirstSubresource && region->NumSubresources >= total)) {
            c.mip = M4DX_DISCARD_ALL;
            append(M4DX_OP_DISCARD, &c, sizeof(c));
            return;
        }
        UINT end = region->FirstSubresource + region->NumSubresources;
        for (UINT i = region->FirstSubresource; i < end && i < total; i++) {
            uint32_t plane = 0;
            subresource(d, i, &c.mip, &c.slice, &plane);
            c.planes = 1u << plane;
            append(M4DX_OP_DISCARD, &c, sizeof(c));
        }
    }
    /* Depth-stencil formats have a stencil plane (planar video formats aren't discarded). */
    static UINT format_planes(DXGI_FORMAT f)
    {
        switch (f) {
        case DXGI_FORMAT_R24G8_TYPELESS: case DXGI_FORMAT_D24_UNORM_S8_UINT: case DXGI_FORMAT_R24_UNORM_X8_TYPELESS: case DXGI_FORMAT_X24_TYPELESS_G8_UINT:
        case DXGI_FORMAT_R32G8X24_TYPELESS: case DXGI_FORMAT_D32_FLOAT_S8X24_UINT: case DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS: case DXGI_FORMAT_X32_TYPELESS_G8X24_UINT:
            return 2;
        default:
            return 1;
        }
    }
    void STDMETHODCALLTYPE SetMarker(UINT, const void *, UINT) override {}
    void STDMETHODCALLTYPE BeginEvent(UINT, const void *, UINT) override {}
    void STDMETHODCALLTYPE EndEvent() override {}
    void STDMETHODCALLTYPE EndQuery(ID3D12QueryHeap *heap, D3D12_QUERY_TYPE type, UINT index) override
    {
        auto *h = static_cast<QueryHeap *>(heap);
        if (!h)
            return;
        m4dx_cmd_write_query c = {};
        c.buffer = h->buffer();
        c.size = QueryHeap::stride(h->desc().Type);
        c.offset = (uint64_t)index * c.size;
        c.kind = type == D3D12_QUERY_TYPE_TIMESTAMP ? M4DX_QUERY_TIMESTAMP
               : type == D3D12_QUERY_TYPE_OCCLUSION ? M4DX_QUERY_OCCLUSION_END
               : type == D3D12_QUERY_TYPE_BINARY_OCCLUSION ? M4DX_QUERY_BINARY_END
               : type == D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0 ? M4DX_QUERY_SO_END
               : is_pipeline_stats(type) ? M4DX_QUERY_PSTATS_END
               : M4DX_QUERY_ZERO;
        append(M4DX_OP_WRITE_QUERY, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE ResolveQueryData(ID3D12QueryHeap *heap, D3D12_QUERY_TYPE type, UINT start, UINT count, ID3D12Resource *dst, UINT64 offset) override
    {
        auto *h = static_cast<QueryHeap *>(heap);
        if (!h || !dst)
            return;
        /* Debug (M4DX_OCCLUSION_VISIBLE=1): occlusion queries resolve as "visible" (65536 samples, or
         * TRUE for binary ones) instead of their real counts, to tell whether a game's culling glitch
         * comes from our occlusion results. */
        static const bool force_visible = [] { const char *e = std::getenv("M4DX_OCCLUSION_VISIBLE"); return e && *e && std::strcmp(e, "0"); }();
        if (force_visible && h->desc().Type == D3D12_QUERY_HEAP_TYPE_OCCLUSION) {
            D3D12_GPU_VIRTUAL_ADDRESS va = dst->GetGPUVirtualAddress() + offset;
            for (UINT i = 0; i < count; i++) {
                m4dx_cmd_write_immediate c = {};
                c.gpu_va = va + (UINT64)i * 8;
                c.value = type == D3D12_QUERY_TYPE_BINARY_OCCLUSION ? 1 : 65536;
                append(M4DX_OP_WRITE_IMMEDIATE, &c, sizeof(c), M4DX_CMD_UNPREDICATED);
                c.gpu_va += 4;
                c.value = 0;
                append(M4DX_OP_WRITE_IMMEDIATE, &c, sizeof(c), M4DX_CMD_UNPREDICATED);
            }
            return;
        }
        UINT stride = QueryHeap::stride(h->desc().Type);
        m4dx_cmd_copy_buffer c = {};
        c.src = h->buffer();
        c.dst = unix_handle_of(dst);
        c.src_offset = (uint64_t)start * stride;
        c.dst_offset = offset;
        c.size = (uint64_t)count * stride;
        /* queries aren't predicated; a READBACK destination lets the unix side defer the copy (timestamps.rs) */
        append(M4DX_OP_COPY_BUFFER, &c, sizeof(c), (uint16_t)(M4DX_CMD_UNPREDICATED | (static_cast<Resource *>(dst)->readback_heap() ? M4DX_CMD_READBACK_DST : 0u)));
    }
    void STDMETHODCALLTYPE ExecuteIndirect(ID3D12CommandSignature *sig, UINT max_count, ID3D12Resource *args, UINT64 args_offset,
                                           ID3D12Resource *count_buffer, UINT64 count_offset) override
    {
        auto *s = static_cast<CommandSignature *>(sig);
        if (!s || !args || !max_count)
            return;
        if (!s->kind()) {
            M4DX_STUB("ExecuteIndirect with VB/IB-changing signatures");
            return;
        }
        m4dx_cmd_execute_indirect c = {};
        c.args = unix_handle_of(args);
        c.args_offset = args_offset;
        c.count_buffer = count_buffer ? unix_handle_of(count_buffer) : 0;
        c.count_offset = count_offset;
        c.kind = s->kind();
        c.stride = s->stride();
        c.max_count = max_count;
        c.draw_offset = s->draw_offset();
        c.npatch = (uint32_t)s->patches().size();
        for (uint32_t i = 0; i < c.npatch; i++)
            c.patch[i] = s->patches()[i];
        append(M4DX_OP_EXECUTE_INDIRECT, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE ExecuteBundle(ID3D12GraphicsCommandList *bundle) override
    {
        /* A bundle is a recorded stream like ours: inline it. State it sets carries over, as in D3D12
         * for everything a bundle may set (PSO, topology, VB/IB, root arguments). */
        if (!bundle)
            return;
        const auto &b = static_cast<CommandList *>(bundle)->stream();
        stream_.insert(stream_.end(), b.begin(), b.end());
    }
    void STDMETHODCALLTYPE Dispatch(UINT x, UINT y, UINT z) override
    {
        /* Over the per-dimension limit in Y or Z the dispatch is dropped; X isn't checked by native
         * drivers (vkd3d-proton test_dispatch_huge_groups). */
        if (y > D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION || z > D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION)
            return;
        m4dx_cmd_dispatch c = {};
        c.x = x; c.y = y; c.z = z;
        append(M4DX_OP_DISPATCH, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE ResourceBarrier(UINT count, const D3D12_RESOURCE_BARRIER *barriers) override
    {
        for (UINT i = 0; i < count; i++) {
            /* m4dx_cmd_barrier plus the transition's subresource and split flags (M4DX_RT_COMPRESS). */
            m4dx_cmd_barrier_ext x = {};
            m4dx_cmd_barrier &b = x.b;
            x.subresource = 0xffffffffu;
            x.flags = barriers[i].Flags;
            if (barriers[i].Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION) {
                b.texture = unix_handle_of(barriers[i].Transition.pResource);
                b.state_before = barriers[i].Transition.StateBefore;
                b.state_after = barriers[i].Transition.StateAfter;
                x.subresource = barriers[i].Transition.Subresource;
            } else if (barriers[i].Type == D3D12_RESOURCE_BARRIER_TYPE_UAV) {
                /* Orders UAV accesses only: texture 0 with both states UNORDERED_ACCESS (shader stages).
                 * Aliasing barriers keep all-zero (a full barrier). */
                b.state_before = b.state_after = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
            }
            append(M4DX_OP_BARRIER, &x, sizeof(x));
            /* Aliasing: the activated texture's contents are undefined until initialised, and the
             * deactivated one's are lost (src/unix/src/discard.rs). */
            if (barriers[i].Type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING) {
                ID3D12Resource *res[2] = { barriers[i].Aliasing.pResourceAfter, barriers[i].Aliasing.pResourceBefore };
                for (int k = 0; k < 2; k++) {
                    auto *r = static_cast<Resource *>(res[k]);
                    if (!r || !r->texture() || r->video() || r->desc().Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
                        continue;
                    m4dx_cmd_discard c = {};
                    c.texture = r->texture();
                    c.kind = (k == 0 ? M4DX_DISCARD_ALIAS_AFTER : M4DX_DISCARD_ALIAS_BEFORE) |
                             (r->desc().Flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS ? M4DX_DISCARD_SIMULTANEOUS : 0);
                    c.mip = M4DX_DISCARD_ALL;
                    append(M4DX_OP_DISCARD, &c, sizeof(c));
                }
            }
        }
    }
    void STDMETHODCALLTYPE OMSetRenderTargets(UINT count, const D3D12_CPU_DESCRIPTOR_HANDLE *rtvs, WINBOOL single, const D3D12_CPU_DESCRIPTOR_HANDLE *dsv) override
    {
        m4dx_cmd_set_render_targets c = {};
        c.count = count > 8 ? 8 : count;
        for (UINT i = 0; i < c.count; i++) {
            /* single = one handle pointing at `count` consecutive descriptors */
            auto *d = single ? reinterpret_cast<const Descriptor *>(rtvs[0].ptr) + i : reinterpret_cast<const Descriptor *>(rtvs[i].ptr);
            if (d && d->type == 1)
                c.rt[i] = { d->texture, d->format, d->mip, d->slice, d->slices };
        }
        if (dsv) {
            auto *d = reinterpret_cast<const Descriptor *>(dsv->ptr);
            if (d && (d->type & 0xff) == 2) {
                c.has_depth = 1 | ((d->type >> 8) & 3) << 1;
                c.depth = { d->texture, d->format, d->mip, d->slice, d->slices };
            }
        }
        append(M4DX_OP_SET_RENDER_TARGETS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE SetGraphicsRootSignature(ID3D12RootSignature *rs) override { set_root_signature(rs, 0); }
    void STDMETHODCALLTYPE SetComputeRootSignature(ID3D12RootSignature *rs) override { set_root_signature(rs, 1); }
    /* Partial: root signatures and root arguments (both bind points) and the pipeline, which is
     * what apps rely on (vkd3d-proton test_uninit_root_parameters); other state stays. */
    void STDMETHODCALLTYPE ClearState(ID3D12PipelineState *pso) override
    {
        set_root_signature(nullptr, 0);
        set_root_signature(nullptr, 1);
        SetPipelineState(pso);
    }
    void STDMETHODCALLTYPE SetDescriptorHeaps(UINT count, ID3D12DescriptorHeap *const *heaps) override
    {
        m4dx_cmd_descriptor_heaps c = {};
        for (UINT i = 0; i < count; i++) {
            if (!heaps[i])
                continue;
            auto *h = static_cast<DescriptorHeap *>(heaps[i]);
            D3D12_DESCRIPTOR_HEAP_DESC d;
            h->GetDesc(&d);
            (d.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER ? c.sampler_heap_va : c.resource_heap_va) = h->gpu_base();
        }
        append(M4DX_OP_SET_DESCRIPTOR_HEAPS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE SetGraphicsRootDescriptorTable(UINT i, D3D12_GPU_DESCRIPTOR_HANDLE h) override { root_address(M4DX_OP_SET_ROOT_TABLE, i, h.ptr, 0); }
    void STDMETHODCALLTYPE SetComputeRootDescriptorTable(UINT i, D3D12_GPU_DESCRIPTOR_HANDLE h) override { root_address(M4DX_OP_SET_ROOT_TABLE, i, h.ptr, 1); }
    void STDMETHODCALLTYPE SetGraphicsRootConstantBufferView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 0); }
    void STDMETHODCALLTYPE SetComputeRootConstantBufferView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 1); }
    void STDMETHODCALLTYPE SetGraphicsRootShaderResourceView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 0); }
    void STDMETHODCALLTYPE SetComputeRootShaderResourceView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 1); }
    void STDMETHODCALLTYPE SetGraphicsRootUnorderedAccessView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 0); }
    void STDMETHODCALLTYPE SetComputeRootUnorderedAccessView(UINT i, D3D12_GPU_VIRTUAL_ADDRESS a) override { root_address(M4DX_OP_SET_ROOT_DESCRIPTOR, i, a, 1); }
    void STDMETHODCALLTYPE SetGraphicsRoot32BitConstant(UINT i, UINT v, UINT off) override { root_constants(i, 1, &v, off, 0); }
    void STDMETHODCALLTYPE SetComputeRoot32BitConstant(UINT i, UINT v, UINT off) override { root_constants(i, 1, &v, off, 1); }
    void STDMETHODCALLTYPE SetGraphicsRoot32BitConstants(UINT i, UINT n, const void *v, UINT off) override { root_constants(i, n, v, off, 0); }
    void STDMETHODCALLTYPE SetComputeRoot32BitConstants(UINT i, UINT n, const void *v, UINT off) override { root_constants(i, n, v, off, 1); }
    void STDMETHODCALLTYPE IASetIndexBuffer(const D3D12_INDEX_BUFFER_VIEW *view) override
    {
        m4dx_cmd_set_index_buffer c = {};
        if (view) {
            c.gpu_va = view->BufferLocation;
            c.size = view->SizeInBytes;
            c.format = view->Format;
        }
        append(M4DX_OP_SET_INDEX_BUFFER, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE DrawIndexedInstanced(UINT indices, UINT instances, UINT start_index, INT base_vertex, UINT start_instance) override
    {
        m4dx_cmd_draw_indexed c = {};
        c.index_count = indices;
        c.instance_count = instances;
        c.start_index = start_index;
        c.base_vertex = base_vertex;
        c.start_instance = start_instance;
        append(M4DX_OP_DRAW_INDEXED, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE CopyBufferRegion(ID3D12Resource *dst, UINT64 dst_offset, ID3D12Resource *src, UINT64 src_offset, UINT64 bytes) override
    {
        m4dx_cmd_copy_buffer c = {};
        c.dst = unix_handle_of(dst);
        c.src = unix_handle_of(src);
        c.dst_offset = dst_offset;
        c.src_offset = src_offset;
        c.size = bytes;
        append(M4DX_OP_COPY_BUFFER, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE CopyResource(ID3D12Resource *dst, ID3D12Resource *src) override
    {
        auto *d = static_cast<Resource *>(dst), *sr = static_cast<Resource *>(src);
        if (!d || !sr)
            return;
        if (d->is_buffer()) {
            CopyBufferRegion(dst, 0, src, 0, d->desc().Width);
            return;
        }
        /* Every subresource, whole. */
        const auto &dd = d->desc();
        UINT layers = dd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : dd.DepthOrArraySize;
        UINT planes = d->video() && sr->video() ? 2 : 1; /* planar video: one texture per plane */
        for (UINT p = 0; p < planes; p++)
            for (UINT a = 0; a < layers; a++)
                for (UINT m = 0; m < dd.MipLevels; m++) {
                    m4dx_cmd_copy_texture c = {};
                    c.src = sr->texture(p);
                    c.dst = d->texture(p);
                    c.src_mip = c.dst_mip = m;
                    c.src_slice = c.dst_slice = a;
                    append(M4DX_OP_COPY_TEXTURE, &c, sizeof(c));
                }
    }
    void STDMETHODCALLTYPE CopyTextureRegion(const D3D12_TEXTURE_COPY_LOCATION *dst, UINT x, UINT y, UINT z, const D3D12_TEXTURE_COPY_LOCATION *src, const D3D12_BOX *box) override
    {
        if (box && (box->right <= box->left || box->bottom <= box->top || box->back <= box->front))
            return; /* an empty box copies nothing (vkd3d-proton test_copy_buffer_texture) */
        bool dst_tex = dst->Type == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, src_tex = src->Type == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        if (dst_tex && src_tex) {
            auto *st = static_cast<Resource *>(src->pResource), *dt = static_cast<Resource *>(dst->pResource);
            m4dx_cmd_copy_texture c = {};
            uint32_t sp, dp;
            c.src = st->sub_texture(src->SubresourceIndex, &c.src_mip, &c.src_slice, &sp);
            c.dst = dt->sub_texture(dst->SubresourceIndex, &c.dst_mip, &c.dst_slice, &dp);
            c.planes = sp | dp << 8 | M4DX_COPY_ONE_PLANE;
            c.dx = x; c.dy = y; c.dz = z;
            if (box) {
                c.sx = box->left; c.sy = box->top; c.sz = box->front;
                c.w = box->right - box->left; c.hgt = box->bottom - box->top; c.d = box->back - box->front;
            }
            append(M4DX_OP_COPY_TEXTURE, &c, sizeof(c));
            return;
        }
        if (dst_tex == src_tex) {
            M4DX_STUB("CopyTextureRegion buffer -> buffer");
            return;
        }
        /* One side is a placed footprint in a buffer. */
        const D3D12_TEXTURE_COPY_LOCATION *tl = dst_tex ? dst : src, *bl = dst_tex ? src : dst;
        auto *t = static_cast<Resource *>(tl->pResource);
        const auto &fp = bl->PlacedFootprint;
        TexelInfo ti = texel_info(fp.Footprint.Format);
        /* A block-compressed texture with an uncompressed footprint of the same element size
         * (e.g. BC3 <-> R32G32B32A32_UINT): each footprint texel is one block, so footprint
         * coordinates scale by the block size (vkd3d-proton test_copy_buffer_texture_bc_rgba). */
        UINT scale = 1;
        TexelInfo tti = texel_info(t->desc().Format);
        if (tti.block > 1 && ti.block == 1 && tti.bytes == ti.bytes) {
            scale = tti.block;
            ti = tti;
        }
        /* Footprint coordinates: the box for buffer -> texture, (x, y) for texture -> buffer. */
        D3D12_BOX scaled;
        if (box && scale > 1 && dst_tex) {
            scaled = {box->left * scale, box->top * scale, box->front, box->right * scale, box->bottom * scale, box->back};
            box = &scaled;
        }
        if (scale > 1 && !dst_tex) {
            x *= scale;
            y *= scale;
        }
        m4dx_cmd_copy_buffer_to_texture c = {};
        c.src = unix_handle_of(bl->pResource);
        c.src_offset = fp.Offset;
        c.row_pitch = fp.Footprint.RowPitch;
        c.rows_per_image = (fp.Footprint.Height * scale + ti.block - 1) / ti.block;
        c.dst = t->sub_texture(tl->SubresourceIndex, &c.mip, &c.slice, &c.plane);
        c.w = fp.Footprint.Width * scale; c.hgt = fp.Footprint.Height * scale; c.d = fp.Footprint.Depth;
        if (dst_tex) {
            /* buffer -> texture at (x, y, z); the box selects part of the footprint */
            c.x = x; c.y = y; c.z = z;
            if (box) {
                c.src_offset += (uint64_t)box->front * c.row_pitch * c.rows_per_image + (uint64_t)(box->top / ti.block) * c.row_pitch +
                                (uint64_t)(box->left / ti.block) * ti.bytes;
                c.w = box->right - box->left; c.hgt = box->bottom - box->top; c.d = box->back - box->front;
            }
            append(M4DX_OP_COPY_BUFFER_TO_TEXTURE, &c, sizeof(c));
        } else {
            /* texture box -> buffer footprint at (x, y, z) */
            c.src_offset += (uint64_t)z * c.row_pitch * c.rows_per_image + (uint64_t)(y / ti.block) * c.row_pitch + (uint64_t)(x / ti.block) * ti.bytes;
            if (!box) {
                /* The whole subresource, which can be smaller than the footprint (an atlas in the buffer). */
                D3D12_RESOURCE_DESC td = t->desc();
                if (t->video()) {
                    uint32_t mip, slice, plane;
                    subresource(td, tl->SubresourceIndex, &mip, &slice, &plane);
                    td = video_plane_desc(td, plane);
                }
                c.w = copy_math::whole_extent(c.w, td.Width, c.mip, tti.block);
                c.hgt = copy_math::whole_extent(c.hgt, td.Height, c.mip, tti.block);
                c.d = td.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? copy_math::whole_extent(c.d, td.DepthOrArraySize, c.mip, 1) : 1;
            } else {
                c.x = box->left; c.y = box->top; c.z = box->front;
                c.w = box->right - box->left; c.hgt = box->bottom - box->top; c.d = box->back - box->front;
            }
            append(M4DX_OP_COPY_TEXTURE_TO_BUFFER, &c, sizeof(c));
        }
    }
    void STDMETHODCALLTYPE SetPipelineState(ID3D12PipelineState *pso) override
    {
        m4dx_cmd_set_handle c = {};
        c.handle = pso ? static_cast<PipelineState *>(pso)->handle() : 0;
        append(M4DX_OP_SET_PIPELINE, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE IASetPrimitiveTopology(D3D12_PRIMITIVE_TOPOLOGY t) override
    {
        m4dx_cmd_set_u32 c = {};
        c.value = t;
        append(M4DX_OP_SET_TOPOLOGY, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE IASetVertexBuffers(UINT start, UINT count, const D3D12_VERTEX_BUFFER_VIEW *views) override
    {
        auto *c = emplace<m4dx_cmd_set_vertex_buffers>(M4DX_OP_SET_VERTEX_BUFFERS);
        c->start = start;
        c->count = count > 32 ? 32 : count;
        for (UINT i = 0; views && i < c->count; i++)
            c->vb[i] = { views[i].BufferLocation, views[i].SizeInBytes, views[i].StrideInBytes };
    }
    void STDMETHODCALLTYPE RSSetViewports(UINT count, const D3D12_VIEWPORT *vp) override
    {
        auto *c = emplace<m4dx_cmd_set_viewports>(M4DX_OP_SET_VIEWPORTS);
        c->count = count > 16 ? 16 : count;
        for (UINT i = 0; i < c->count; i++)
            c->vp[i] = { vp[i].TopLeftX, vp[i].TopLeftY, vp[i].Width, vp[i].Height, vp[i].MinDepth, vp[i].MaxDepth };
    }
    void STDMETHODCALLTYPE RSSetScissorRects(UINT count, const D3D12_RECT *r) override
    {
        auto *c = emplace<m4dx_cmd_set_scissors>(M4DX_OP_SET_SCISSORS);
        c->count = count > 16 ? 16 : count;
        for (UINT i = 0; i < c->count; i++)
            c->rect[i] = { r[i].left, r[i].top, r[i].right, r[i].bottom };
    }
    void STDMETHODCALLTYPE DrawInstanced(UINT vertices, UINT instances, UINT start_vertex, UINT start_instance) override
    {
        m4dx_cmd_draw c = {};
        c.vertex_count = vertices;
        c.instance_count = instances;
        c.start_vertex = start_vertex;
        c.start_instance = start_instance;
        append(M4DX_OP_DRAW, &c, sizeof(c));
    }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

    const std::vector<uint8_t> &stream() const { return stream_; }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12CommandList) || riid == __uuidof(ID3D12GraphicsCommandList) || riid == __uuidof(ID3D12GraphicsCommandList1) ||
            riid == __uuidof(ID3D12GraphicsCommandList2) || riid == __uuidof(ID3D12GraphicsCommandList3) || riid == __uuidof(ID3D12GraphicsCommandList4) ||
            riid == __uuidof(ID3D12GraphicsCommandList5) || riid == __uuidof(ID3D12GraphicsCommandList6) || riid == __uuidof(ID3D12GraphicsCommandList7) ||
            riid == __uuidof(ID3D12GraphicsCommandList8) || riid == __uuidof(ID3D12GraphicsCommandList9))
            return static_cast<ID3D12GraphicsCommandList9 *>(this);
        if (riid == __uuidof(IM4DXCommandListExt))
            return static_cast<IM4DXCommandListExt *>(this);
        return nullptr;
    }

private:
    void clear_uav(D3D12_CPU_DESCRIPTOR_HANDLE cpu, ID3D12Resource *res, const void *values, bool is_float, UINT rects, const D3D12_RECT *rect_list)
    {
        if (!rect_list)
            rects = 0;
        const auto *e = reinterpret_cast<const GpuDescriptor *>(cpu.ptr);
        UavInfo info = {};
        if (!e || !res)
            return;
        if (!static_cast<Resource *>(res)->uav_info(*e, &info)) {
            /* A null descriptor clears nothing; anything else is not a UAV of this resource. */
            static std::atomic<bool> logged;
            if ((e->gpu_va || e->texture_view_id) && !logged.exchange(true))
                M4DX_LOG("ClearUnorderedAccessView: the CPU descriptor isn't a UAV of the resource (skipped; logged once)");
            return;
        }
        m4dx_cmd_clear_uav c = {};
        uint32_t probe[4] = {}, scratch[4];
        bool typed_buffer = !info.texture && buffer_clear_element((DXGI_FORMAT)info.format, false, probe, scratch);
        c.comp = info.texture || typed_buffer ? clear_comp((DXGI_FORMAT)info.format) : M4DX_CLEAR_UINT;
        const uint32_t *u = static_cast<const uint32_t *>(values);
        const float *f = static_cast<const float *>(values);
        for (int i = 0; i < 4; i++) {
            /* Float API on an integer format converts; otherwise the bits pass through. */
            if (is_float && c.comp == M4DX_CLEAR_UINT)
                c.values[i] = (uint32_t)f[i];
            else if (is_float && c.comp == M4DX_CLEAR_SINT)
                c.values[i] = (uint32_t)(int32_t)f[i];
            else
                c.values[i] = u[i];
        }
        /* The uint API writes raw bits, truncated to each channel: integer formats keep the low bits
         * (Metal would saturate), other formats get the float those bits decode to, which their
         * view then stores back as the same bits. */
        /* Float formats whose bits don't survive a round trip through float (float16 NaN payloads,
         * R11G11B10, RGB9E5): the uint API writes the packed texel through an integer alias view. */
        DXGI_FORMAT ufmt = (DXGI_FORMAT)info.format;
        bool alias = info.texture && !is_float &&
                     (ufmt == DXGI_FORMAT_R16_FLOAT || ufmt == DXGI_FORMAT_R16G16_FLOAT || ufmt == DXGI_FORMAT_R16G16B16A16_FLOAT ||
                      ufmt == DXGI_FORMAT_R11G11B10_FLOAT || ufmt == DXGI_FORMAT_R9G9B9E5_SHAREDEXP);
        if (alias) {
            uint32_t elem[4];
            c.elem_bytes = buffer_clear_element(ufmt, false, c.values, elem);
            std::memcpy(c.values, elem, sizeof(elem));
        } else if (info.texture && !is_float)
            uav_raw_bits((DXGI_FORMAT)info.format, c.comp, c.values);
        if (!info.texture) {
            uint32_t elem[4];
            if ((c.elem_bytes = buffer_clear_element((DXGI_FORMAT)info.format, is_float, c.values, elem)))
                std::memcpy(c.values, elem, sizeof(elem));
        }
        if (info.texture) {
            c.texture = info.texture;
            c.view_id = e->texture_view_id;
            c.view_type = info.view_type;
            c.mip = info.mip;
            c.first_slice = info.first_slice;
            c.slices = info.slices;
        } else {
            if (!e->gpu_va || !info.buffer_va)
                return;
            c.buffer_va = info.buffer_va;
            c.buffer_size = info.buffer_size;
        }
        if (!rects) {
            append(M4DX_OP_CLEAR_UAV, &c, sizeof(c));
            return;
        }
        for (UINT r = 0; r < rects; r++) {
            copy_math::Rect rc = { rect_list[r].left, rect_list[r].top, rect_list[r].right, rect_list[r].bottom };
            if (!info.texture) {
                /* Elements of the view; 32-bit words of raw and structured views, as they are cleared. */
                uint64_t offset, bytes;
                if (!copy_math::buffer_span(info.buffer_size, c.elem_bytes ? c.elem_bytes : 4, rc, &offset, &bytes))
                    continue;
                c.buffer_va = info.buffer_va + offset;
                c.buffer_size = bytes;
                append(M4DX_OP_CLEAR_UAV, &c, sizeof(c));
                continue;
            }
            if (!copy_math::clip_low(rc))
                continue;
            c.x = rc.left; c.y = rc.top;
            c.rect_w = rc.right - rc.left; c.rect_h = rc.bottom - rc.top;
            append(M4DX_OP_CLEAR_UAV, &c, sizeof(c));
        }
    }
    static void subresource(const D3D12_RESOURCE_DESC &d, UINT index, uint32_t *mip, uint32_t *slice, uint32_t *plane = nullptr)
    {
        UINT mips = d.MipLevels ? d.MipLevels : 1;
        UINT layers = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : (d.DepthOrArraySize ? d.DepthOrArraySize : 1);
        *mip = index % mips;
        *slice = (index / mips) % layers;
        if (plane)
            *plane = index / (mips * layers);
    }
    void set_root_signature(ID3D12RootSignature *rs, uint32_t compute)
    {
        m4dx_cmd_root_handle c = {};
        c.handle = rs ? static_cast<RootSignature *>(rs)->handle() : 0;
        c.compute = compute;
        append(M4DX_OP_SET_ROOT_SIGNATURE, &c, sizeof(c));
    }
    void root_address(uint16_t op, UINT index, uint64_t va, uint32_t compute)
    {
        m4dx_cmd_root_address c = {};
        c.gpu_va = va;
        c.index = index;
        c.compute = compute;
        append(op, &c, sizeof(c));
    }
    void root_constants(UINT index, UINT count, const void *values, UINT offset, uint32_t compute)
    {
        const auto *v = static_cast<const uint32_t *>(values);
        while (count) {
            m4dx_cmd_root_constants c = {};
            c.index = index;
            c.compute = compute;
            c.offset = offset;
            c.count = count > 64 ? 64 : count;
            std::memcpy(c.values, v, c.count * 4);
            /* only the used part of values[] goes into the stream */
            append(M4DX_OP_SET_ROOT_CONSTANTS, &c, offsetof(m4dx_cmd_root_constants, values) + c.count * 4);
            v += c.count;
            offset += c.count;
            count -= c.count;
        }
    }

    /* `rec` starts with an m4dx_cmd_header that this fills in. */
    struct PassResolve {
        ID3D12Resource *src, *dst;
        UINT src_sub, dst_sub, x, y;
        D3D12_RECT rect;
        bool full;
        DXGI_FORMAT format;
        D3D12_RESOLVE_MODE mode;
    };
    std::vector<PassResolve> pass_resolves_;
    bool invalid_ = false;
    void queue_resolve(const D3D12_RENDER_PASS_ENDING_ACCESS &e)
    {
        if (e.Type != D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_RESOLVE)
            return;
        const auto &r = e.Resolve;
        for (UINT i = 0; i < r.SubresourceCount; i++) {
            const auto &p = r.pSubresourceParameters[i];
            D3D12_RESOURCE_DESC sd;
            r.pSrcResource->GetDesc(&sd);
            /* An all-zero rect means the whole subresource (as in vkd3d-proton). */
            bool zero = !p.SrcRect.left && !p.SrcRect.top && !p.SrcRect.right && !p.SrcRect.bottom;
            bool full = zero || (!p.SrcRect.left && !p.SrcRect.top && (UINT64)p.SrcRect.right >= sd.Width && (UINT)p.SrcRect.bottom >= sd.Height);
            pass_resolves_.push_back({ r.pSrcResource, r.pDstResource, p.SrcSubresource, p.DstSubresource, p.DstX, p.DstY, p.SrcRect, full,
                                       r.Format, r.ResolveMode });
        }
    }
    void append(uint16_t op, void *rec, uint32_t size, uint16_t flags = 0)
    {
        auto *h = static_cast<m4dx_cmd_header *>(rec);
        uint32_t padded = (size + 7u) & ~7u;
        h->op = op;
        h->flags = flags;
        h->size = padded;
        size_t at = stream_.size();
        stream_.resize(at + padded, 0);
        std::memcpy(stream_.data() + at, rec, size);
    }
    /* A zeroed record of type T built in place at the end of the stream (header filled in), for the big
     * fixed-size records (vertex buffers, viewports, scissors, render targets): no copy of the whole
     * struct. The pointer is valid until the next append. Same bytes as append() of a zeroed T. */
    template <class T> T *emplace(uint16_t op)
    {
        static_assert(sizeof(T) % 8 == 0, "records are 8-byte multiples");
        size_t at = stream_.size();
        stream_.resize(at + sizeof(T), 0);
        auto *c = reinterpret_cast<T *>(stream_.data() + at);
        c->h.op = op;
        c->h.flags = 0;
        c->h.size = sizeof(T);
        return c;
    }

    DeviceRef device_;
    D3D12_COMMAND_LIST_TYPE type_;
    std::vector<uint8_t> stream_;
    bool recording_ = true;

public:
    bool is_recording() const { return recording_; }

private:
    /* While recording. Not a COM reference: D3D12 lists don't AddRef their allocator (test_create_command_list
       checks the allocator's refcount); the allocator clears this if it is destroyed first. */
    CommandAllocator *alloc_ = nullptr;
    void detach_allocator()
    {
        if (!alloc_)
            return;
        if (alloc_->recording_list_ == this)
            alloc_->recording_list_ = nullptr;
        alloc_ = nullptr;
    }

    /* Wire v20, encode at Close (perf plan item A): the stream is encoded into MTL4 command buffers here, on the
       app's recording thread; ExecuteCommandLists then only commits. Bundles are inlined into their callers at
       record time and never encoded. Failures just leave enc_ = 0 (the submit encodes from the stream). */
    uint64_t enc_ = 0;
    void encode_at_close()
    {
        static const bool at_submit = [] { const char *e = std::getenv("M4DX_ENCODE_AT_SUBMIT"); return e && *e && std::strcmp(e, "0"); }();
        if (at_submit || invalid_ || !alloc_ || !alloc_->handle() || type_ == D3D12_COMMAND_LIST_TYPE_BUNDLE)
            return;
        m4dx_list_encode_params p = {};
        p.allocator = alloc_->handle();
        p.data = (uint64_t)(uintptr_t)stream_.data();
        p.size = stream_.size();
        p.list_type = (uint32_t)type_;
        if (!call(M4DX_CALL_LIST_ENCODE, &p))
            enc_ = p.enc;
    }
    void release_enc()
    {
        if (enc_) {
            m4dx_list_release_params p = { enc_ };
            call(M4DX_CALL_LIST_RELEASE, &p);
            enc_ = 0;
        }
    }

public:
    uint64_t enc() const { return enc_; }
    ~CommandList() override
    {
        detach_allocator();
        release_enc();
    }
    void allocator_destroyed() { alloc_ = nullptr; }
};

CommandAllocator::~CommandAllocator()
{
    if (recording_list_)
        recording_list_->allocator_destroyed();
    release_handle(handle_);
}

/* ---------------------------------------------------------------- queue */

static void device_removed(Device *dev, HRESULT reason);

class CommandQueue final : public ComObject<Stub_ID3D12CommandQueue>, public IM4DXUnixObject {
public:
    CommandQueue(Device *dev, uint64_t h, const D3D12_COMMAND_QUEUE_DESC &d);
    ~CommandQueue() override;

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return queue_; }

    M4DX_HOOKABLE void STDMETHODCALLTYPE ExecuteCommandLists(UINT count, ID3D12CommandList *const *lists) override
    {
        /* D3D12: executing a list that is still recording removes the device (reason DXGI_ERROR_INVALID_CALL). */
        for (UINT i = 0; i < count; i++)
            if (static_cast<CommandList *>(static_cast<ID3D12GraphicsCommandList *>(lists[i]))->is_recording()) {
                M4DX_LOG("ExecuteCommandLists: list %u is still recording; device removed", i);
                device_removed(device_, DXGI_ERROR_INVALID_CALL);
                return;
            }
        std::vector<m4dx_cmd_list> cl(count);
        for (UINT i = 0; i < count; i++) {
            auto *list = static_cast<CommandList *>(static_cast<ID3D12GraphicsCommandList *>(lists[i]));
            cl[i].data = (uint64_t)(uintptr_t)list->stream().data();
            cl[i].size = list->stream().size();
            cl[i].enc = list->enc();
        }
        m4dx_queue_submit_params p = { queue_, (uint64_t)(uintptr_t)cl.data(), count, 0 };
        if (call(M4DX_CALL_QUEUE_SUBMIT, &p))
            M4DX_LOG("ExecuteCommandLists failed");
    }
    /* Reserved resources are fully backed (see CreateReservedResource): mappings change nothing. Logged at powers of two. */
    void STDMETHODCALLTYPE UpdateTileMappings(ID3D12Resource *resource, UINT regions, const D3D12_TILED_RESOURCE_COORDINATE *, const D3D12_TILE_REGION_SIZE *,
                                              ID3D12Heap *heap, UINT ranges, const D3D12_TILE_RANGE_FLAGS *range_flags, const UINT *heap_offsets,
                                              const UINT *tile_counts, D3D12_TILE_MAPPING_FLAGS) override
    {
        static std::atomic<uint32_t> n{0};
        uint32_t i = n.fetch_add(1) + 1;
        if (i > 32 && (i & (i - 1)))
            return;
        D3D12_RESOURCE_DESC d = {};
        if (resource)
            resource->GetDesc(&d);
        M4DX_LOG("UpdateTileMappings %u: resource %p (dim %d %llux%u) regions %u heap %p ranges %u, first: flags %u offset %u tiles %u", i, (void *)resource,
                 (int)d.Dimension, (unsigned long long)d.Width, d.Height, regions, (void *)heap, ranges, range_flags && ranges ? (unsigned)range_flags[0] : 0u,
                 heap_offsets && ranges ? heap_offsets[0] : 0u, tile_counts && ranges ? tile_counts[0] : 0u);
    }
    void STDMETHODCALLTYPE CopyTileMappings(ID3D12Resource *, const D3D12_TILED_RESOURCE_COORDINATE *, ID3D12Resource *, const D3D12_TILED_RESOURCE_COORDINATE *,
                                            const D3D12_TILE_REGION_SIZE *, D3D12_TILE_MAPPING_FLAGS) override
    {
        M4DX_STUB("ID3D12CommandQueue::CopyTileMappings (reserved resources are fully backed)");
    }
    HRESULT STDMETHODCALLTYPE Signal(ID3D12Fence *fence, UINT64 value) override
    {
        m4dx_queue_fence_params p = { queue_, unix_handle_of(fence), value };
        return call(M4DX_CALL_QUEUE_SIGNAL, &p) ? E_FAIL : S_OK;
    }
    HRESULT STDMETHODCALLTYPE Wait(ID3D12Fence *fence, UINT64 value) override
    {
        m4dx_queue_fence_params p = { queue_, unix_handle_of(fence), value };
        return call(M4DX_CALL_QUEUE_WAIT, &p) ? E_FAIL : S_OK;
    }
    /* Query timestamps are GPU timestamps (MTL4CounterHeap) in the GPU's own ticks. */
    HRESULT STDMETHODCALLTYPE GetTimestampFrequency(UINT64 *f) override
    {
        if (!f)
            return E_INVALIDARG;
        *f = device_timestamp_frequency(device_);
        /* M4DX_DIAG_TS_FREQ_MUL=<n> (diagnostic): report n x the timestamp frequency, so every GPU duration the app
           measures looks n x shorter. Tests whether an app adapts its work to measured GPU time (HZD popping on the
           M2 Pro, 2026-12-08: it doesn't). */
        static const UINT64 mul = [] { const char *e = std::getenv("M4DX_DIAG_TS_FREQ_MUL"); long v = e ? std::atol(e) : 0; return (UINT64)(v > 1 ? v : 1); }();
        *f *= mul;
        return S_OK;
    }
    /* The GPU clock sampled between two performance-counter reads; their midpoint is the CPU time. */
    HRESULT STDMETHODCALLTYPE GetClockCalibration(UINT64 *gpu, UINT64 *cpu) override
    {
        if (!gpu || !cpu)
            return E_INVALIDARG;
        LARGE_INTEGER c0, c1;
        m4dx_gpu_timestamp_params p = { device_unix(device_), 0 };
        QueryPerformanceCounter(&c0);
        if (call(M4DX_CALL_GPU_TIMESTAMP, &p))
            return E_FAIL;
        QueryPerformanceCounter(&c1);
        *cpu = c0.QuadPart + (c1.QuadPart - c0.QuadPart) / 2;
        *gpu = p.gpu;
        return S_OK;
    }
    D3D12_COMMAND_QUEUE_DESC *STDMETHODCALLTYPE GetDesc(D3D12_COMMAND_QUEUE_DESC *ret) override { *ret = desc_; return ret; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12CommandQueue))
            return static_cast<ID3D12CommandQueue *>(this);
        if (riid == __uuidof(IM4DXUnixObject))
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    DeviceRef device_;
    uint64_t queue_;
    D3D12_COMMAND_QUEUE_DESC desc_;
};

/* ---------------------------------------------------------------- helpers */

/* Flattens a parsed root signature for M4DX_CALL_ROOTSIG_CREATE. */
static bool create_unix_rootsig(uint64_t device, const RootSignatureData &rs, uint64_t *out)
{
    std::vector<m4dx_root_param> params;
    std::vector<m4dx_root_range> ranges;
    for (size_t i = 0; i < rs.params.size(); i++) {
        const auto &p = rs.params[i];
        m4dx_root_param q = {};
        q.type = p.ParameterType;
        q.visibility = p.ShaderVisibility;
        switch (p.ParameterType) {
        case D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE:
            q.first_range = (uint32_t)ranges.size();
            q.range_count = (uint32_t)rs.ranges[i].size();
            for (auto &r : rs.ranges[i])
                ranges.push_back({ (uint32_t)r.RangeType, r.NumDescriptors, r.BaseShaderRegister, r.RegisterSpace, (uint32_t)r.Flags,
                                   r.OffsetInDescriptorsFromTableStart });
            break;
        case D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS:
            q.shader_register = p.Constants.ShaderRegister;
            q.space = p.Constants.RegisterSpace;
            q.num_values = p.Constants.Num32BitValues;
            break;
        default:
            q.shader_register = p.Descriptor.ShaderRegister;
            q.space = p.Descriptor.RegisterSpace;
            q.flags = p.Descriptor.Flags;
            break;
        }
        params.push_back(q);
    }
    m4dx_rootsig_create_params c = {};
    c.device = device;
    c.params = (uint64_t)(uintptr_t)params.data();
    c.ranges = (uint64_t)(uintptr_t)ranges.data();
    c.samplers = (uint64_t)(uintptr_t)rs.samplers.data(); /* same 52-byte layout */
    c.param_count = (uint32_t)params.size();
    c.range_count = (uint32_t)ranges.size();
    c.sampler_count = (uint32_t)rs.samplers.size();
    c.flags = rs.flags;
    if (call(M4DX_CALL_ROOTSIG_CREATE, &c))
        return false;
    *out = c.rootsig;
    return true;
}

/* ---------------------------------------------------------------- device */

class Device final : public ComObject<Stub_ID3D12Device10>, public IM4DXDevice, public IM4DXUnixObject, public IM4DXUpscaleDevice {
public:
    Device(const m4dx_device_create_params &p)
        : device_(p.device), timestamp_frequency_(p.timestamp_frequency ? p.timestamp_frequency : 1000000000ull),
          typed_bounds_((p.flags & M4DX_DEVICE_TYPED_BOUNDS) != 0),
          typed_pad_((p.flags & M4DX_DEVICE_TYPED_PAD) != 0),
          custom_border_(p.flags & M4DX_DEVICE_CUSTOM_BORDER),
          array_twins_(p.flags & M4DX_DEVICE_ARRAY_TWINS)
    {
    }
    uint64_t timestamp_frequency() const { return timestamp_frequency_; }
    ~Device() override
    {
        for (auto &s : samplers_)
            release_handle(s.handle);
        for (auto &b : borders_)
            delete b.second;
        for (uint64_t b : border_buffers_)
            release_handle(b);
        release_handle(swizzle_buffer_);
        view_heaps_.release();
        Heap::forget_device(device_);
        release_handle(device_);
        Heap::free_owned(); /* the release waited for the GPU */
    }

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return device_; }

    UINT STDMETHODCALLTYPE GetNodeCount() override { return 1; }
    HRESULT STDMETHODCALLTYPE GetDeviceRemovedReason() override { return removed_reason_; }
    HRESULT removed_reason_ = S_OK; /* set once by an invalid call that removes the device */
    LUID *STDMETHODCALLTYPE GetAdapterLuid(LUID *ret) override { ret->LowPart = 0x4d344458; ret->HighPart = 0; return ret; }

    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE CreateCommandQueue(const D3D12_COMMAND_QUEUE_DESC *desc, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (FAILED(removed_reason_))
            return DXGI_ERROR_DEVICE_REMOVED;
        if (!desc)
            return E_INVALIDARG;
        m4dx_queue_create_params p = { device_, (uint32_t)desc->Type, 0, 0 };
        if (call(M4DX_CALL_QUEUE_CREATE, &p))
            return E_OUTOFMEMORY;
        return return_interface(new CommandQueue(this, p.queue, *desc), riid, out);
    }
    static bool valid_list_type(D3D12_COMMAND_LIST_TYPE type)
    {
        return type == D3D12_COMMAND_LIST_TYPE_DIRECT || type == D3D12_COMMAND_LIST_TYPE_BUNDLE || type == D3D12_COMMAND_LIST_TYPE_COMPUTE ||
               type == D3D12_COMMAND_LIST_TYPE_COPY;
    }
    HRESULT STDMETHODCALLTYPE CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE type, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!valid_list_type(type))
            return E_INVALIDARG;
        return return_interface(new CommandAllocator(this, type), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommandList(UINT, D3D12_COMMAND_LIST_TYPE type, ID3D12CommandAllocator *alloc, ID3D12PipelineState *initial, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        /* D3D12: the allocator is required and must have the list's type. */
        if (!valid_list_type(type) || !alloc || static_cast<CommandAllocator *>(alloc)->type() != type)
            return E_INVALIDARG;
        auto *list = new CommandList(this, type);
        if (HRESULT hr = list->Reset(alloc, initial); FAILED(hr)) { /* allocator busy with another list */
            list->Release();
            return hr;
        }
        return return_interface(list, riid, out);
    }
    HRESULT STDMETHODCALLTYPE EnumerateMetaCommands(UINT *count, D3D12_META_COMMAND_DESC *) override
    {
        if (!count)
            return E_INVALIDARG;
        *count = 0; /* no meta commands */
        return S_OK;
    }
    /* ---- ID3D12Device1-5 ---- */
    HRESULT STDMETHODCALLTYPE CreateCommandList1(UINT, D3D12_COMMAND_LIST_TYPE type, D3D12_COMMAND_LIST_FLAGS, REFIID riid, void **out) override
    {
        /* Like CreateCommandList, but created closed and without an allocator. */
        if (out)
            *out = nullptr;
        if (!valid_list_type(type))
            return E_INVALIDARG;
        auto *list = new CommandList(this, type);
        list->Close(); /* starts empty; no allocator until Reset() */
        return return_interface(list, riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommittedResource1(const D3D12_HEAP_PROPERTIES *heap, D3D12_HEAP_FLAGS flags, const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES state,
                                                       const D3D12_CLEAR_VALUE *clear, ID3D12ProtectedResourceSession *session, REFIID riid, void **out) override
    {
        if (session)
            return E_INVALIDARG; /* no protected sessions */
        return CreateCommittedResource(heap, flags, desc, state, clear, riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateHeap1(const D3D12_HEAP_DESC *desc, ID3D12ProtectedResourceSession *session, REFIID riid, void **out) override
    {
        if (session)
            return E_INVALIDARG;
        return CreateHeap(desc, riid, out);
    }
    D3D12_RESOURCE_ALLOCATION_INFO *STDMETHODCALLTYPE GetResourceAllocationInfo1(D3D12_RESOURCE_ALLOCATION_INFO *ret, UINT mask, UINT count, const D3D12_RESOURCE_DESC *descs,
                                                                                  D3D12_RESOURCE_ALLOCATION_INFO1 *infos) override
    {
        GetResourceAllocationInfo(ret, mask, count, descs);
        if (infos && ret->SizeInBytes != UINT64_MAX) {
            UINT64 offset = 0;
            for (UINT i = 0; i < count; i++) {
                D3D12_RESOURCE_ALLOCATION_INFO one;
                GetResourceAllocationInfo(&one, mask, 1, &descs[i]);
                offset = (offset + one.Alignment - 1) / one.Alignment * one.Alignment;
                infos[i] = { offset, one.Alignment, one.SizeInBytes };
                offset += one.SizeInBytes;
            }
        }
        return ret;
    }
    HRESULT STDMETHODCALLTYPE SetResidencyPriority(UINT, ID3D12Pageable *const *, const D3D12_RESIDENCY_PRIORITY *) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE EnqueueMakeResident(D3D12_RESIDENCY_FLAGS, UINT, ID3D12Pageable *const *, ID3D12Fence *fence, UINT64 value) override
    {
        /* Everything is always resident (UMA, residency sets): signal right away. */
        return fence ? fence->Signal(value) : E_INVALIDARG;
    }
    HRESULT STDMETHODCALLTYPE CreatePipelineLibrary(const void *blob, SIZE_T size, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (size && !blob)
            return E_INVALIDARG;
        auto *lib = new PipelineLibrary(this);
        if (size && !lib->deserialize(static_cast<const uint8_t *>(blob), size)) {
            lib->Release();
            return D3D12_ERROR_DRIVER_VERSION_MISMATCH; /* not ours, or from another M4DX version: apps rebuild it */
        }
        return return_interface(lib, riid, out);
    }
    HRESULT STDMETHODCALLTYPE SetEventOnMultipleFenceCompletion(ID3D12Fence *const *fences, const UINT64 *values, UINT count, D3D12_MULTIPLE_FENCE_WAIT_FLAGS flags,
                                                                HANDLE event) override
    {
        if (!fences || !values || !count || (flags & ~D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY))
            return E_INVALIDARG;
        bool any = flags & D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY;
        /* Already satisfied? */
        UINT done = 0;
        for (UINT i = 0; i < count; i++)
            done += fences[i]->GetCompletedValue() >= values[i];
        if (any ? done > 0 : done == count) {
            if (event)
                SetEvent(event);
            return S_OK;
        }
        /* Otherwise Win32 events: one that every fence sets (any), or one per fence, waited on one after the other (all;
         * they are manual-reset, so the order doesn't matter). Not WaitForMultipleObjects: it takes at most 64. The
         * fences keep duplicates of the handles, so closing ours early is fine. */
        std::vector<HANDLE> evs(any ? 1 : count);
        for (HANDLE &h : evs)
            h = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        for (UINT i = 0; i < count; i++)
            fences[i]->SetEventOnCompletion(values[i], evs[any ? 0 : i]);
        if (!event) {
            for (HANDLE h : evs) {
                WaitForSingleObject(h, INFINITE);
                CloseHandle(h);
            }
            return S_OK;
        }
        struct Ctx { std::vector<HANDLE> evs; HANDLE event; };
        auto *ctx = new Ctx{ std::move(evs), nullptr };
        DuplicateHandle(GetCurrentProcess(), event, GetCurrentProcess(), &ctx->event, 0, FALSE, DUPLICATE_SAME_ACCESS);
        HANDLE t = CreateThread(nullptr, 0, [](LPVOID arg) -> DWORD {
            auto *c = static_cast<Ctx *>(arg);
            for (HANDLE h : c->evs) {
                WaitForSingleObject(h, INFINITE);
                CloseHandle(h);
            }
            SetEvent(c->event);
            CloseHandle(c->event);
            delete c;
            return 0;
        }, ctx, 0, nullptr);
        if (t)
            CloseHandle(t);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE CreatePipelineState(const D3D12_PIPELINE_STATE_STREAM_DESC *desc, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!desc || !desc->pPipelineStateSubobjectStream || !desc->SizeInBytes)
            return E_INVALIDARG;
        /* Defaults for subobjects the stream leaves out (the CD3DX12 defaults). */
        D3D12_GRAPHICS_PIPELINE_STATE_DESC g = {};
        D3D12_COMPUTE_PIPELINE_STATE_DESC c = {};
        g.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        for (auto &rt : g.BlendState.RenderTarget) {
            rt.SrcBlend = rt.SrcBlendAlpha = D3D12_BLEND_ONE;
            rt.DestBlend = rt.DestBlendAlpha = D3D12_BLEND_ZERO;
            rt.BlendOp = rt.BlendOpAlpha = D3D12_BLEND_OP_ADD;
            rt.LogicOp = D3D12_LOGIC_OP_NOOP;
            rt.RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        }
        g.SampleMask = UINT_MAX;
        g.RasterizerState = { D3D12_FILL_MODE_SOLID, D3D12_CULL_MODE_BACK, FALSE, D3D12_DEFAULT_DEPTH_BIAS, D3D12_DEFAULT_DEPTH_BIAS_CLAMP,
                              D3D12_DEFAULT_SLOPE_SCALED_DEPTH_BIAS, TRUE, FALSE, FALSE, 0, D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF };
        const D3D12_DEPTH_STENCILOP_DESC keep = { D3D12_STENCIL_OP_KEEP, D3D12_STENCIL_OP_KEEP, D3D12_STENCIL_OP_KEEP, D3D12_COMPARISON_FUNC_ALWAYS };
        g.DepthStencilState = { TRUE, D3D12_DEPTH_WRITE_MASK_ALL, D3D12_COMPARISON_FUNC_LESS, FALSE, D3D12_DEFAULT_STENCIL_READ_MASK,
                                D3D12_DEFAULT_STENCIL_WRITE_MASK, keep, keep };
        g.SampleDesc = { 1, 0 };
        bool compute = false;
        int back_stencil_masks = -1; /* DEPTH_STENCIL2: back-face read | write << 8 */
        const auto *p = static_cast<const uint8_t *>(desc->pPipelineStateSubobjectStream);
        size_t off = 0, end = desc->SizeInBytes;
        auto align = [](size_t v, size_t a) { return (v + a - 1) / a * a; };
        uint64_t seen = 0;
        while (off + 4 <= end) {
            uint32_t type;
            std::memcpy(&type, p + off, 4);
            if (type < 64 && (seen & (1ull << type)))
                return E_INVALIDARG; /* each subobject type at most once */
            if (type < 64)
                seen |= 1ull << type;
            /* Each subobject: the type, its payload at the payload's alignment, the whole padded to
             * pointer size (CD3DX12_PIPELINE_STATE_STREAM_SUBOBJECT is alignas(void *)). */
            auto payload = [&](size_t size, size_t al) -> const uint8_t * {
                size_t at = align(off + 4, al);
                if (at + size > end)
                    return nullptr;
                off = align(at + size, sizeof(void *));
                return p + at;
            };
#define M4DX_SUB(T, al, dst) do { const uint8_t *q_ = payload(sizeof(T), al); if (!q_) return E_INVALIDARG; std::memcpy(&(dst), q_, sizeof(T)); } while (0)
            switch (type) {
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE: M4DX_SUB(ID3D12RootSignature *, 8, g.pRootSignature); c.pRootSignature = g.pRootSignature; break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, g.VS); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, g.PS); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, g.DS); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, g.HS); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, g.GS); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS: M4DX_SUB(D3D12_SHADER_BYTECODE, 8, c.CS); compute = c.CS.pShaderBytecode; break; /* CD3DX12 streams carry an empty CS */
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT: M4DX_SUB(D3D12_STREAM_OUTPUT_DESC, 8, g.StreamOutput); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND: M4DX_SUB(D3D12_BLEND_DESC, 4, g.BlendState); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK: M4DX_SUB(UINT, 4, g.SampleMask); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER: M4DX_SUB(D3D12_RASTERIZER_DESC, 4, g.RasterizerState); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL: M4DX_SUB(D3D12_DEPTH_STENCIL_DESC, 4, g.DepthStencilState); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT: M4DX_SUB(D3D12_INPUT_LAYOUT_DESC, 8, g.InputLayout); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE: M4DX_SUB(D3D12_INDEX_BUFFER_STRIP_CUT_VALUE, 4, g.IBStripCutValue); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY: M4DX_SUB(D3D12_PRIMITIVE_TOPOLOGY_TYPE, 4, g.PrimitiveTopologyType); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS: {
                D3D12_RT_FORMAT_ARRAY a;
                M4DX_SUB(D3D12_RT_FORMAT_ARRAY, 4, a);
                g.NumRenderTargets = a.NumRenderTargets;
                for (UINT i = 0; i < 8 && i < a.NumRenderTargets; i++) /* unused slots stay UNKNOWN */
                    g.RTVFormats[i] = a.RTFormats[i];
                break;
            }
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT: M4DX_SUB(DXGI_FORMAT, 4, g.DSVFormat); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC: M4DX_SUB(DXGI_SAMPLE_DESC, 4, g.SampleDesc); break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK: M4DX_SUB(UINT, 4, g.NodeMask); c.NodeMask = g.NodeMask; break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO: M4DX_SUB(D3D12_CACHED_PIPELINE_STATE, 8, g.CachedPSO); c.CachedPSO = g.CachedPSO; break;
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS: M4DX_SUB(D3D12_PIPELINE_STATE_FLAGS, 4, g.Flags); c.Flags = g.Flags; break;
            case M4DX_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2: {
                M4DX_DEPTH_STENCIL_DESC2 d2;
                M4DX_SUB(M4DX_DEPTH_STENCIL_DESC2, 4, d2);
                auto op = [](const M4DX_DEPTH_STENCILOP_DESC1 &f) {
                    return D3D12_DEPTH_STENCILOP_DESC{ f.StencilFailOp, f.StencilDepthFailOp, f.StencilPassOp, f.StencilFunc };
                };
                g.DepthStencilState = { d2.DepthEnable, d2.DepthWriteMask, d2.DepthFunc, d2.StencilEnable, d2.FrontFace.StencilReadMask,
                                        d2.FrontFace.StencilWriteMask, op(d2.FrontFace), op(d2.BackFace) };
                back_stencil_masks = d2.BackFace.StencilReadMask | d2.BackFace.StencilWriteMask << 8;
                if (d2.DepthBoundsTestEnable)
                    M4DX_STUB("depth bounds test");
                break;
            }
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1: {
                D3D12_DEPTH_STENCIL_DESC1 d1;
                M4DX_SUB(D3D12_DEPTH_STENCIL_DESC1, 4, d1);
                g.DepthStencilState = { d1.DepthEnable, d1.DepthWriteMask, d1.DepthFunc, d1.StencilEnable, d1.StencilReadMask, d1.StencilWriteMask,
                                        d1.FrontFace, d1.BackFace };
                if (d1.DepthBoundsTestEnable)
                    M4DX_STUB("depth bounds test");
                break;
            }
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING: {
                D3D12_VIEW_INSTANCING_DESC v;
                M4DX_SUB(D3D12_VIEW_INSTANCING_DESC, 8, v);
                if (v.ViewInstanceCount > 1)
                    return E_INVALIDARG; /* ViewInstancingTier is reported as not supported */
                break;
            }
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS:
            case D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS: {
                /* No mesh shaders (MeshShaderTier is NOT_SUPPORTED), but CD3DX12_PIPELINE_STATE_STREAM2 has both slots in every pipeline: empty ones are fine. */
                D3D12_SHADER_BYTECODE m;
                M4DX_SUB(D3D12_SHADER_BYTECODE, 8, m);
                if (m.pShaderBytecode && m.BytecodeLength) {
                    M4DX_LOG("CreatePipelineState: %s shader (%llu bytes): mesh pipelines are not supported",
                             type == D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS ? "amplification" : "mesh", (unsigned long long)m.BytecodeLength);
                    return E_INVALIDARG;
                }
                break;
            }
            default:
                M4DX_LOG("CreatePipelineState: subobject type %u not supported", type);
                return E_INVALIDARG;
            }
#undef M4DX_SUB
        }
        if (off != end)
            return E_INVALIDARG; /* trailing bytes: a truncated subobject */
        bool vertex_stages = g.VS.pShaderBytecode || g.HS.pShaderBytecode || g.DS.pShaderBytecode || g.GS.pShaderBytecode;
        if (compute && vertex_stages)
            return E_INVALIDARG; /* a compute shader with graphics stages (a PS is ignored, as on Windows) */
        if (compute)
            return CreateComputePipelineState(&c, riid, out);
        if (!g.VS.pShaderBytecode)
            return E_INVALIDARG;
        t_back_stencil_masks = back_stencil_masks;
        HRESULT hr = CreateGraphicsPipelineState(&g, riid, out);
        t_back_stencil_masks = -1;
        return hr;
    }

    HRESULT STDMETHODCALLTYPE CreateDescriptorHeap(const D3D12_DESCRIPTOR_HEAP_DESC *desc, REFIID riid, void **out) override
    {
        if (!desc)
            return E_INVALIDARG;
        if ((desc->Flags & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE) &&
            (desc->Type == D3D12_DESCRIPTOR_HEAP_TYPE_RTV || desc->Type == D3D12_DESCRIPTOR_HEAP_TYPE_DSV))
            return E_INVALIDARG;
        auto *h = new DescriptorHeap(this, *desc);
        if (!h->init(device_, custom_border_, array_twins_ ? &view_heaps_ : nullptr)) {
            M4DX_LOG("CreateDescriptorHeap: type %u, %u descriptors, flags %#x: out of memory", (unsigned)desc->Type, desc->NumDescriptors,
                     (unsigned)desc->Flags);
            h->Release();
            return E_OUTOFMEMORY;
        }
        return return_interface(h, riid, out);
    }
    UINT STDMETHODCALLTYPE GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE) override { return kDescriptorSize; }
    /* Updates the second half of a shader-visible heap once a Create*View is done with its descriptor. */
    struct TwinUpdate {
        TwinUpdate(const Device *d, D3D12_CPU_DESCRIPTOR_HANDLE h) : d_(d), h_(h) {}
        ~TwinUpdate() { if (d_->array_twins_) d_->view_heaps_.written(h_.ptr, 1); }
        const Device *d_;
        D3D12_CPU_DESCRIPTOR_HANDLE h_;
    };
    void STDMETHODCALLTYPE CreateConstantBufferView(const D3D12_CONSTANT_BUFFER_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateConstantBufferView", handle.ptr, nullptr))
            return;
        TwinUpdate twin(this, handle);
        auto *e = reinterpret_cast<GpuDescriptor *>(handle.ptr);
        *e = {};
        if (desc)
            *e = { desc->BufferLocation, 0, desc->SizeInBytes };
    }
    void STDMETHODCALLTYPE CreateShaderResourceView(ID3D12Resource *resource, const D3D12_SHADER_RESOURCE_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateShaderResourceView", handle.ptr, resource))
            return;
        TwinUpdate twin(this, handle);
        auto *e = reinterpret_cast<GpuDescriptor *>(handle.ptr);
        *e = {};
        if (!resource) {
            /* null descriptor: reads return 0 (MSC checks textureViewID / the size). Texture views
             * still get a swizzle record: a custom-border sample reads it. */
            if (custom_border_ && desc && desc->ViewDimension != D3D12_SRV_DIMENSION_BUFFER)
                e->gpu_va = swizzle_va(D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING);
            return;
        }
        auto *r = static_cast<Resource *>(resource);
        if (r->is_buffer()) {
            if (!desc || desc->ViewDimension != D3D12_SRV_DIMENSION_BUFFER)
                return;
            buffer_descriptor(e, r, desc->Format, desc->Buffer.FirstElement, desc->Buffer.NumElements, desc->Buffer.StructureByteStride,
                              desc->Buffer.Flags & D3D12_BUFFER_SRV_FLAG_RAW);
            return;
        }
        uint32_t fmt = desc && desc->Format ? desc->Format : r->desc().Format;
        uint32_t first_mip = 0, mips = 0, first_slice = 0, slices = 0, vt = 0, plane = 0;
        float min_lod = 0.0f;
        if (desc) {
            switch (desc->ViewDimension) {
#define M4DX_MIPS(x) first_mip = x.MostDetailedMip; mips = x.MipLevels == UINT(-1) ? 0 : x.MipLevels; min_lod = x.ResourceMinLODClamp
            case D3D12_SRV_DIMENSION_TEXTURE1D: M4DX_MIPS(desc->Texture1D); slices = 1; vt = M4DX_VIEW_1D; break;
            case D3D12_SRV_DIMENSION_TEXTURE1DARRAY:
                M4DX_MIPS(desc->Texture1DArray); first_slice = desc->Texture1DArray.FirstArraySlice; slices = desc->Texture1DArray.ArraySize; vt = M4DX_VIEW_1D_ARRAY; break;
            case D3D12_SRV_DIMENSION_TEXTURE2D: M4DX_MIPS(desc->Texture2D); slices = 1; vt = M4DX_VIEW_2D; plane = desc->Texture2D.PlaneSlice; break;
            case D3D12_SRV_DIMENSION_TEXTURE2DARRAY:
                M4DX_MIPS(desc->Texture2DArray); first_slice = desc->Texture2DArray.FirstArraySlice; slices = desc->Texture2DArray.ArraySize; vt = M4DX_VIEW_2D_ARRAY;
                plane = desc->Texture2DArray.PlaneSlice;
                break;
            case D3D12_SRV_DIMENSION_TEXTURE3D: M4DX_MIPS(desc->Texture3D); vt = M4DX_VIEW_3D; break;
            case D3D12_SRV_DIMENSION_TEXTURECUBE: M4DX_MIPS(desc->TextureCube); slices = 6; vt = M4DX_VIEW_CUBE; break;
            case D3D12_SRV_DIMENSION_TEXTURECUBEARRAY:
                M4DX_MIPS(desc->TextureCubeArray); first_slice = desc->TextureCubeArray.First2DArrayFace; slices = desc->TextureCubeArray.NumCubes * 6;
                vt = M4DX_VIEW_CUBE_ARRAY; break;
            case D3D12_SRV_DIMENSION_TEXTURE2DMS: slices = 1; vt = M4DX_VIEW_2D_MS; break;
#undef M4DX_MIPS
            default:
                M4DX_STUB("SRV dimension (MS array, raytracing)");
                return;
            }
        }
        /* Component mapping: 0 = identity (the default mapping), so views without one are shared. */
        uint32_t swizzle = desc ? desc->Shader4ComponentMapping : D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        uint32_t mapping = swizzle;
        if (swizzle == D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING)
            swizzle = 0;
        const bool twin_view = one_slice_array(r, vt, first_slice, slices);
        texture_descriptor(e, r, fmt, first_mip, mips, first_slice, slices, twin_view ? M4DX_VIEW_2D : vt, min_lod, swizzle, plane);
        if (twin_view)
            array_twin(e, r, fmt, first_mip, mips, first_slice, slices, min_lod, swizzle, plane, 0);
        /* MSC doesn't read gpuVA for textures: the custom-border rewrite reads it as a CBV holding the
         * view's component mapping, to swizzle the border colour like the texels. */
        if (custom_border_)
            e->gpu_va = swizzle_va(mapping);
    }
    /* GPU address of the swizzle record of a D3D12 4-component mapping: uint4, one
     * D3D12_SHADER_COMPONENT_MAPPING per output component. 4096 records, one per mapping. */
    uint64_t swizzle_va(uint32_t mapping)
    {
        AcquireSRWLockShared(&swizzle_lock_);
        uint64_t va = swizzle_gpu_;
        ReleaseSRWLockShared(&swizzle_lock_);
        if (!va) {
            AcquireSRWLockExclusive(&swizzle_lock_);
            if (!swizzle_gpu_) {
                m4dx_buffer_create_params b = {};
                b.device = device_;
                b.size = 4096 * 16;
                b.heap = M4DX_HEAP_UPLOAD;
                if (!call(M4DX_CALL_BUFFER_CREATE, &b)) {
                    auto *rec = reinterpret_cast<uint32_t *>(b.cpu_ptr);
                    for (uint32_t m = 0; m < 4096; m++)
                        for (uint32_t c = 0; c < 4; c++)
                            rec[m * 4 + c] = (m >> (3 * c)) & 7;
                    swizzle_buffer_ = b.buffer;
                    swizzle_gpu_ = b.gpu_va;
                }
            }
            va = swizzle_gpu_;
            ReleaseSRWLockExclusive(&swizzle_lock_);
        }
        return va ? va + (mapping & 0xfff) * 16 : 0;
    }
    void STDMETHODCALLTYPE CreateUnorderedAccessView(ID3D12Resource *resource, ID3D12Resource *counter, const D3D12_UNORDERED_ACCESS_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateUnorderedAccessView", handle.ptr, resource))
            return;
        TwinUpdate twin(this, handle);
        auto *e = reinterpret_cast<GpuDescriptor *>(handle.ptr);
        *e = {};
        if (!resource)
            return;
        auto *r = static_cast<Resource *>(resource);
        if (r->is_buffer()) {
            if (!desc || desc->ViewDimension != D3D12_UAV_DIMENSION_BUFFER)
                return;
            buffer_descriptor(e, r, desc->Format, desc->Buffer.FirstElement, desc->Buffer.NumElements, desc->Buffer.StructureByteStride,
                              desc->Buffer.Flags & D3D12_BUFFER_UAV_FLAG_RAW, true, static_cast<Resource *>(counter),
                              desc->Buffer.CounterOffsetInBytes);
            /* Raw and structured views are cleared from the descriptor alone (Resource::uav_info). A typed one without a
             * Metal format has a raw view's descriptor, so it needs its entry too. */
            if (!e->gpu_va || desc->Format == DXGI_FORMAT_UNKNOWN || (desc->Buffer.Flags & D3D12_BUFFER_UAV_FLAG_RAW))
                return;
            uint64_t size = (uint64_t)desc->Buffer.NumElements * texel_info(desc->Format).bytes;
            bool shared = typed_bounds_ && (e->metadata >> 63) && (e->metadata & 0x80000000u);
            r->set_uav_info(*e, { 0, (uint32_t)desc->Format, 0, 0, 0, 0, e->gpu_va, size }, shared);
            return;
        }
        uint32_t fmt = desc && desc->Format ? desc->Format : r->desc().Format;
        uint32_t mip = 0, first_slice = 0, slices = 1, vt = 0, plane = 0;
        if (desc) {
            switch (desc->ViewDimension) {
            case D3D12_UAV_DIMENSION_TEXTURE1D: mip = desc->Texture1D.MipSlice; vt = M4DX_VIEW_1D; break;
            case D3D12_UAV_DIMENSION_TEXTURE1DARRAY:
                mip = desc->Texture1DArray.MipSlice; first_slice = desc->Texture1DArray.FirstArraySlice; slices = desc->Texture1DArray.ArraySize;
                vt = M4DX_VIEW_1D_ARRAY; break;
            case D3D12_UAV_DIMENSION_TEXTURE2D: mip = desc->Texture2D.MipSlice; vt = M4DX_VIEW_2D; plane = desc->Texture2D.PlaneSlice; break;
            case D3D12_UAV_DIMENSION_TEXTURE2DARRAY:
                mip = desc->Texture2DArray.MipSlice; first_slice = desc->Texture2DArray.FirstArraySlice; slices = desc->Texture2DArray.ArraySize;
                vt = M4DX_VIEW_2D_ARRAY; plane = desc->Texture2DArray.PlaneSlice; break;
            case D3D12_UAV_DIMENSION_TEXTURE3D:
                mip = desc->Texture3D.MipSlice; vt = M4DX_VIEW_3D;
                if (desc->Texture3D.FirstWSlice || (desc->Texture3D.WSize != UINT(-1) && desc->Texture3D.WSize != (r->desc().DepthOrArraySize >> mip)))
                    M4DX_STUB("3D UAV with a W-slice range (binds all slices)");
                slices = 0;
                break;
            default:
                M4DX_STUB("UAV dimension");
                return;
            }
        }
        if (one_slice_array(r, vt, first_slice, slices)) {
            vt = M4DX_VIEW_2D; /* also what ClearUnorderedAccessView binds */
            texture_descriptor(e, r, fmt, mip, 1, first_slice, slices, vt, 0.0f, 0, plane, 1);
            array_twin(e, r, fmt, mip, 1, first_slice, slices, 0.0f, 0, plane, 1);
        } else {
            texture_descriptor(e, r, fmt, mip, 1, first_slice, slices, vt, 0.0f, 0, plane, 1);
        }
        if (!vt) {
            const auto &d = r->desc();
            vt = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? M4DX_VIEW_3D
               : d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D ? (d.DepthOrArraySize > 1 ? M4DX_VIEW_1D_ARRAY : M4DX_VIEW_1D)
               : (d.DepthOrArraySize > 1 ? M4DX_VIEW_2D_ARRAY : M4DX_VIEW_2D);
            slices = 0;
        }
        r->set_uav_info(*e, { r->texture(plane), fmt, vt, mip, first_slice, slices, 0, 0 });
    }
    void STDMETHODCALLTYPE CreateSampler(const D3D12_SAMPLER_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateSampler", handle.ptr, nullptr))
            return;
        auto *e = reinterpret_cast<GpuDescriptor *>(handle.ptr);
        *e = {};
        if (desc) {
            uint32_t bias;
            std::memcpy(&bias, &desc->MipLODBias, 4);
            AcquireSRWLockExclusive(&sampler_lock_);
            const BorderInfo *border = custom_border_ ? custom_border(*desc) : nullptr;
            D3D12_SAMPLER_DESC d = *desc;
            if (border) /* the descriptor holds the transparent-black sampler */
                std::memset(d.BorderColor, 0, sizeof(d.BorderColor));
            *e = { sampler_id(d), (uint64_t)(uintptr_t)border, bias };
            ReleaseSRWLockExclusive(&sampler_lock_);
        }
        if (custom_border_)
            sampler_shadows(handle.ptr, 1);
    }
    /* gpuResourceID of a sampler state for `desc` (shared between equal descriptions); 0 on failure.
     * Called with sampler_lock_ held. */
    uint64_t sampler_id(const D3D12_SAMPLER_DESC &desc)
    {
        for (auto &s : samplers_)
            if (!std::memcmp(&s.desc, &desc, sizeof(desc)))
                return s.id;
        m4dx_sampler_create_params p = {};
        p.device = device_;
        p.filter = desc.Filter;
        p.address_u = desc.AddressU;
        p.address_v = desc.AddressV;
        p.address_w = desc.AddressW;
        p.mip_lod_bias = desc.MipLODBias;
        p.max_anisotropy = desc.MaxAnisotropy;
        p.comparison_func = desc.ComparisonFunc;
        std::memcpy(p.border_color, desc.BorderColor, sizeof(p.border_color));
        p.min_lod = desc.MinLOD;
        p.max_lod = desc.MaxLOD;
        if (call(M4DX_CALL_SAMPLER_CREATE, &p))
            return 0;
        samplers_.push_back({ desc, p.sampler, p.resource_id });
        return p.resource_id;
    }
    /* The BorderInfo of a sampler whose border colour Metal can't represent (null otherwise:
     * no border addressing, a transparent black / opaque black / opaque white colour, or a
     * comparison sampler, which the shader rewrite leaves alone). Called with sampler_lock_ held. */
    const BorderInfo *custom_border(const D3D12_SAMPLER_DESC &desc)
    {
        if (desc.AddressU != D3D12_TEXTURE_ADDRESS_MODE_BORDER && desc.AddressV != D3D12_TEXTURE_ADDRESS_MODE_BORDER &&
            desc.AddressW != D3D12_TEXTURE_ADDRESS_MODE_BORDER)
            return nullptr;
        if (((desc.Filter >> 7) & 3) == 1)
            return nullptr;
        const float *c = desc.BorderColor;
        bool rgb0 = c[0] == 0.0f && c[1] == 0.0f && c[2] == 0.0f, rgb1 = c[0] == 1.0f && c[1] == 1.0f && c[2] == 1.0f;
        if ((rgb0 && (c[3] == 0.0f || c[3] == 1.0f)) || (rgb1 && c[3] == 1.0f))
            return nullptr;
        D3D12_SAMPLER_DESC white = desc;
        for (float &v : white.BorderColor)
            v = 1.0f;
        uint64_t white_id = sampler_id(white);
        if (!white_id)
            return nullptr;
        std::array<uint32_t, 6> key;
        std::memcpy(key.data(), c, 16);
        key[4] = (uint32_t)white_id;
        key[5] = (uint32_t)(white_id >> 32);
        auto it = borders_.find(key);
        if (it != borders_.end())
            return it->second;
        /* Colours: 16 bytes each in upload buffers of 4096. */
        if (border_used_ == kBorderChunk || !border_cpu_) {
            m4dx_buffer_create_params b = {};
            b.device = device_;
            b.size = kBorderChunk * 16;
            b.heap = M4DX_HEAP_UPLOAD;
            if (call(M4DX_CALL_BUFFER_CREATE, &b))
                return nullptr;
            border_buffers_.push_back(b.buffer);
            border_cpu_ = b.cpu_ptr;
            border_gpu_ = b.gpu_va;
            border_used_ = 0;
        }
        std::memcpy(reinterpret_cast<void *>(border_cpu_ + border_used_ * 16), c, 16);
        auto *info = new BorderInfo{ white_id, border_gpu_ + border_used_ * 16 };
        border_used_++;
        borders_[key] = info;
        return info;
    }
    void STDMETHODCALLTYPE CopyDescriptorsSimple(UINT count, D3D12_CPU_DESCRIPTOR_HANDLE dst, D3D12_CPU_DESCRIPTOR_HANDLE src, D3D12_DESCRIPTOR_HEAP_TYPE type) override
    {
        std::memmove(reinterpret_cast<void *>(dst.ptr), reinterpret_cast<const void *>(src.ptr), (size_t)count * kDescriptorSize);
        if (custom_border_ && type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)
            sampler_shadows(dst.ptr, count);
        if (array_twins_ && type == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            view_heaps_.written(dst.ptr, count);
    }
    void STDMETHODCALLTYPE CopyDescriptors(UINT dst_count, const D3D12_CPU_DESCRIPTOR_HANDLE *dst, const UINT *dst_sizes, UINT src_count,
                                           const D3D12_CPU_DESCRIPTOR_HANDLE *src, const UINT *src_sizes, D3D12_DESCRIPTOR_HEAP_TYPE type) override
    {
        UINT di = 0, dk = 0, si = 0, sk = 0;
        while (di < dst_count && si < src_count) {
            UINT dn = dst_sizes ? dst_sizes[di] : 1, sn = src_sizes ? src_sizes[si] : 1;
            UINT n = dn - dk < sn - sk ? dn - dk : sn - sk;
            std::memmove(reinterpret_cast<uint8_t *>(dst[di].ptr) + (size_t)dk * kDescriptorSize,
                         reinterpret_cast<const uint8_t *>(src[si].ptr) + (size_t)sk * kDescriptorSize, (size_t)n * kDescriptorSize);
            if (custom_border_ && type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)
                sampler_shadows(dst[di].ptr + (size_t)dk * kDescriptorSize, n);
            if (array_twins_ && type == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                view_heaps_.written(dst[di].ptr + (size_t)dk * kDescriptorSize, n);
            dk += n;
            sk += n;
            if (dk == dn) { di++; dk = 0; }
            if (sk == sn) { si++; sk = 0; }
        }
    }
    /* D3D12 rules (checked by vkd3d-proton's test_get_copyable_footprints*): offsets are base + an offset relative to
       base aligned to 512; rows are 256-aligned (buffers too), 512 for two-plane depth/stencil formats, whose planes
       are footprinted as R32_TYPELESS + R8_TYPELESS, and for planar video (NV12: R8 + half-size R8G8); widths/heights are rounded up to the block size; an invalid
       description or subresource range fills every output with ~0. */
    void STDMETHODCALLTYPE GetCopyableFootprints(const D3D12_RESOURCE_DESC *desc, UINT first, UINT count, UINT64 base, D3D12_PLACED_SUBRESOURCE_FOOTPRINT *layouts,
                                                 UINT *rows, UINT64 *row_sizes, UINT64 *total) override
    {
        bool buffer = desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
        bool tex1d = desc->Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D;
        bool tex3d = desc->Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        UINT mips = desc->MipLevels ? desc->MipLevels : 1;
        UINT layers = tex3d ? 1 : (desc->DepthOrArraySize ? desc->DepthOrArraySize : 1);
        DXGI_FORMAT plane_fmt[2] = { desc->Format, desc->Format };
        UINT planes = 1;
        switch (desc->Format) {
        case DXGI_FORMAT_R24G8_TYPELESS: case DXGI_FORMAT_D24_UNORM_S8_UINT: case DXGI_FORMAT_R24_UNORM_X8_TYPELESS: case DXGI_FORMAT_X24_TYPELESS_G8_UINT:
        case DXGI_FORMAT_R32G8X24_TYPELESS: case DXGI_FORMAT_D32_FLOAT_S8X24_UINT: case DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS: case DXGI_FORMAT_X32_TYPELESS_G8X24_UINT:
            plane_fmt[0] = DXGI_FORMAT_R32_TYPELESS;
            plane_fmt[1] = DXGI_FORMAT_R8_TYPELESS;
            planes = 2;
            break;
        case DXGI_FORMAT_NV12: case DXGI_FORMAT_P010: case DXGI_FORMAT_P016:
            plane_fmt[0] = video_plane_footprint_format(desc->Format, 0);
            plane_fmt[1] = video_plane_footprint_format(desc->Format, 1);
            planes = 2;
            break;
        default: break;
        }
        bool video = video_planar(desc->Format); /* plane 1 is subsampled 2x2 */
        bool invalid = !desc->Width || (UINT64)first + count > (UINT64)mips * layers * planes ||
                       (buffer && (desc->Height != 1 || desc->DepthOrArraySize != 1 || mips != 1 || desc->Format != DXGI_FORMAT_UNKNOWN)) ||
                       (tex1d && desc->Height != 1) || (!buffer && desc->Width > UINT32_MAX);
        if (invalid) {
            for (UINT i = 0; i < count; i++) {
                if (layouts) {
                    layouts[i].Offset = ~(UINT64)0;
                    layouts[i].Footprint = { (DXGI_FORMAT)~0u, ~0u, ~0u, ~0u, ~0u };
                }
                if (rows) rows[i] = ~0u;
                if (row_sizes) row_sizes[i] = ~(UINT64)0;
            }
            if (total)
                *total = ~(UINT64)0;
            return;
        }
        const UINT64 row_align = planes == 2 ? 2 * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT : D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
        auto align_up = [](UINT64 v, UINT64 a) { return (v + a - 1) & ~(a - 1); };
        UINT64 off = 0, end = 0;
        for (UINT i = 0; i < count; i++) {
            UINT sub = first + i, mip = sub % mips, plane = sub / (mips * layers);
            DXGI_FORMAT fmt = buffer ? DXGI_FORMAT_UNKNOWN : plane_fmt[plane];
            TexelInfo ti = buffer ? TexelInfo{ 1, 1 } : texel_info(fmt);
            UINT block = ti.block ? ti.block : 1;
            UINT sub_log2 = video && plane ? 1 : 0;
            UINT64 w = buffer ? desc->Width : align_up(std::max<UINT64>(1, desc->Width >> (mip + sub_log2)), block);
            UINT h = buffer ? 1 : (UINT)align_up(std::max<UINT>(1, desc->Height >> (mip + sub_log2)), block);
            UINT d = tex3d ? std::max<UINT>(1, desc->DepthOrArraySize >> mip) : 1;
            UINT nrows = h / block;
            UINT64 row = (w / block) * ti.bytes;
            UINT64 pitch = align_up(row, row_align);
            UINT64 size = (UINT64)(nrows - 1) * pitch + row;
            size = (UINT64)(d - 1) * align_up(size, D3D12_TEXTURE_DATA_PITCH_ALIGNMENT * planes) + size;
            if (layouts) {
                layouts[i].Offset = base + off;
                layouts[i].Footprint = { fmt, (UINT)w, h, d, (UINT)pitch };
            }
            if (rows) rows[i] = nrows;
            if (row_sizes) row_sizes[i] = row;
            end = off + size;
            off = align_up(end, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT);
        }
        if (total)
            *total = end;
    }
    void STDMETHODCALLTYPE CreateDepthStencilView(ID3D12Resource *resource, const D3D12_DEPTH_STENCIL_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateDepthStencilView", handle.ptr, resource))
            return;
        auto *d = reinterpret_cast<Descriptor *>(handle.ptr);
        if (!d)
            return;
        *d = {};
        if (!resource)
            return;
        auto *r = static_cast<Resource *>(resource);
        d->texture = r->texture();
        d->format = desc && desc->Format != DXGI_FORMAT_UNKNOWN ? desc->Format : r->desc().Format;
        d->slices = whole_slices(r->desc(), 0);
        if (desc) {
            switch (desc->ViewDimension) {
            case D3D12_DSV_DIMENSION_TEXTURE1D: d->mip = desc->Texture1D.MipSlice; d->slices = 1; break;
            case D3D12_DSV_DIMENSION_TEXTURE1DARRAY:
                set_range(d, r->desc(), desc->Texture1DArray.MipSlice, desc->Texture1DArray.FirstArraySlice, desc->Texture1DArray.ArraySize);
                break;
            case D3D12_DSV_DIMENSION_TEXTURE2D: d->mip = desc->Texture2D.MipSlice; d->slices = 1; break;
            case D3D12_DSV_DIMENSION_TEXTURE2DARRAY:
                set_range(d, r->desc(), desc->Texture2DArray.MipSlice, desc->Texture2DArray.FirstArraySlice, desc->Texture2DArray.ArraySize);
                break;
            case D3D12_DSV_DIMENSION_TEXTURE2DMS: d->slices = 1; break;
            case D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY:
                set_range(d, r->desc(), 0, desc->Texture2DMSArray.FirstArraySlice, desc->Texture2DMSArray.ArraySize);
                break;
            default: break;
            }
        }
        d->type = 2;
        if (desc)
            d->type |= (desc->Flags & (D3D12_DSV_FLAG_READ_ONLY_DEPTH | D3D12_DSV_FLAG_READ_ONLY_STENCIL)) << 8;
    }
    /* Slices a whole-resource RTV/DSV covers at `mip` (array layers, or the 3D depth of the mip). */
    static uint16_t whole_slices(const D3D12_RESOURCE_DESC &rd, UINT mip)
    {
        UINT n = rd.DepthOrArraySize ? rd.DepthOrArraySize : 1;
        if (rd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D)
            n = n >> mip ? n >> mip : 1;
        return (uint16_t)n;
    }
    static void set_range(Descriptor *d, const D3D12_RESOURCE_DESC &rd, UINT mip, UINT first, UINT count)
    {
        UINT total = whole_slices(rd, mip);
        d->mip = mip;
        d->slice = first;
        d->slices = (uint16_t)(first >= total ? 0 : (count == ~0u || first + count > total ? total - first : count));
    }
    HRESULT STDMETHODCALLTYPE CreateRootSignature(UINT, const void *code, SIZE_T size, REFIID riid, void **out) override
    {
        RootSignatureData data;
        if (!code || !parse_root_signature(code, size, data)) {
            M4DX_LOG("CreateRootSignature: invalid root signature blob");
            /* A shader container without an RTS0 part is E_FAIL on D3D12 (test_root_signature_empty_blob). */
            if (code && size >= 4 && !std::memcmp(code, "DXBC", 4))
                return E_FAIL;
            return E_INVALIDARG;
        }
        /* D3D12 runtime rules: at most 64 DWORDs of root arguments (table 1, root descriptor 2, constant 1 each), and
           sampler ranges can't share a table with CBV/SRV/UAV ranges. */
        UINT cost = 0;
        for (size_t i = 0; i < data.params.size(); i++) {
            const D3D12_ROOT_PARAMETER1 &rp = data.params[i];
            if (rp.ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE) {
                cost += 1;
                bool samplers = false, views = false;
                for (const D3D12_DESCRIPTOR_RANGE1 &r : data.ranges[i])
                    (r.RangeType == D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER ? samplers : views) = true;
                if (samplers && views)
                    return E_INVALIDARG;
            } else if (rp.ParameterType == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS) {
                cost += rp.Constants.Num32BitValues;
            } else {
                cost += 2;
            }
        }
        if (cost > D3D12_MAX_ROOT_COST)
            return E_INVALIDARG;
        uint64_t h = 0;
        if (!create_unix_rootsig(device_, data, &h))
            return E_INVALIDARG;
        return return_interface(new RootSignature(this, h, std::move(data), fnv1a(kFnvBasis, code, size)), riid, out);
    }
    /* Desc rules the D3D12 runtime enforces before any shader work (test_create_graphics_pipeline_state). */
    static bool valid_graphics_desc(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *d)
    {
        if (d->NumRenderTargets > D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT)
            return false;
        for (UINT i = d->NumRenderTargets; i < D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT; i++)
            if (d->RTVFormats[i] != DXGI_FORMAT_UNKNOWN)
                return false; /* inactive render targets must be UNKNOWN */
        const D3D12_BLEND_DESC &b = d->BlendState;
        UINT n = b.IndependentBlendEnable ? D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT : 1;
        for (UINT i = 0; i < n; i++) {
            if (b.RenderTarget[i].BlendEnable && b.RenderTarget[i].LogicOpEnable)
                return false; /* blending and logic ops are exclusive */
            if (b.RenderTarget[i].LogicOpEnable && b.IndependentBlendEnable)
                return false; /* logic ops need IndependentBlendEnable = FALSE */
        }
        /* Dual-source blending (SRC1 factors on RT 0) blends only RT 0: with independent blending,
           another RT may not enable blending (vkd3d test_dual_source_blending). */
        auto src1 = [](D3D12_BLEND f) {
            return f == D3D12_BLEND_SRC1_COLOR || f == D3D12_BLEND_INV_SRC1_COLOR || f == D3D12_BLEND_SRC1_ALPHA || f == D3D12_BLEND_INV_SRC1_ALPHA;
        };
        const D3D12_RENDER_TARGET_BLEND_DESC &r0 = b.RenderTarget[0];
        if (b.IndependentBlendEnable && r0.BlendEnable && (src1(r0.SrcBlend) || src1(r0.DestBlend) || src1(r0.SrcBlendAlpha) || src1(r0.DestBlendAlpha)))
            for (UINT i = 1; i < D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT; i++)
                if (b.RenderTarget[i].BlendEnable)
                    return false;
        if (d->StreamOutput.NumEntries) {
            auto *rs = static_cast<RootSignature *>(d->pRootSignature);
            if (!rs || !(rs->flags() & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT))
                return false;
        }
        return true;
    }
    HRESULT STDMETHODCALLTYPE CreateGraphicsPipelineState(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *d, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!d || !valid_graphics_desc(d))
            return E_INVALIDARG;
        uint64_t key = d->pRootSignature ? static_cast<RootSignature *>(d->pRootSignature)->hash() : 0;
        for (const D3D12_SHADER_BYTECODE *b : { &d->VS, &d->PS, &d->DS, &d->HS, &d->GS })
            key = fnv1a(fnv1a(key ^ kFnvBasis, &b->BytecodeLength, sizeof(b->BytecodeLength)), b->pShaderBytecode, b->pShaderBytecode ? b->BytecodeLength : 0);
        if (HRESULT chk = check_cached_pso(d->CachedPSO, key); FAILED(chk))
            return chk;
        auto *p = new m4dx_pipeline_create_graphics_params();
        std::memset(p, 0, sizeof(*p));
        p->device = device_;
        p->rootsig = d->pRootSignature ? static_cast<RootSignature *>(d->pRootSignature)->handle() : 0;
        p->vs = (uint64_t)(uintptr_t)d->VS.pShaderBytecode;
        p->vs_size = d->VS.BytecodeLength;
        p->ps = (uint64_t)(uintptr_t)d->PS.pShaderBytecode;
        p->ps_size = d->PS.BytecodeLength;
        if (d->PS.pShaderBytecode && d->PS.BytecodeLength && null_ps_selected(d->PS)) {
            /* Same render-target count; two outputs when the blend reads the second source (dual-source blending). */
            UINT n = d->NumRenderTargets < 8 ? d->NumRenderTargets : 8;
            auto src1 = [](D3D12_BLEND b) {
                return b == D3D12_BLEND_SRC1_COLOR || b == D3D12_BLEND_INV_SRC1_COLOR || b == D3D12_BLEND_SRC1_ALPHA || b == D3D12_BLEND_INV_SRC1_ALPHA;
            };
            const D3D12_RENDER_TARGET_BLEND_DESC &b0 = d->BlendState.RenderTarget[0];
            if (b0.BlendEnable && (src1(b0.SrcBlend) || src1(b0.DestBlend) || src1(b0.SrcBlendAlpha) || src1(b0.DestBlendAlpha)) && n < 2)
                n = 2;
            p->ps = (uint64_t)(uintptr_t)null_ps[n].code;
            p->ps_size = null_ps[n].size;
        }
        p->gs = (uint64_t)(uintptr_t)d->GS.pShaderBytecode;
        p->gs_size = d->GS.pShaderBytecode ? d->GS.BytecodeLength : 0;
        p->hs = (uint64_t)(uintptr_t)d->HS.pShaderBytecode;
        p->hs_size = d->HS.pShaderBytecode ? d->HS.BytecodeLength : 0;
        p->ds = (uint64_t)(uintptr_t)d->DS.pShaderBytecode;
        p->ds_size = d->DS.pShaderBytecode ? d->DS.BytecodeLength : 0;

        std::vector<m4dx_so_entry> so(d->StreamOutput.pSODeclaration ? d->StreamOutput.NumEntries : 0);
        for (size_t i = 0; i < so.size(); i++) {
            const auto &e = d->StreamOutput.pSODeclaration[i];
            if (e.SemanticName)
                std::snprintf(so[i].semantic, sizeof(so[i].semantic), "%s", e.SemanticName);
            so[i].stream = e.Stream;
            so[i].semantic_index = e.SemanticIndex;
            so[i].start_component = e.StartComponent;
            so[i].component_count = e.ComponentCount;
            so[i].output_slot = e.OutputSlot;
        }
        if (!so.empty()) {
            p->so_entries = (uint64_t)(uintptr_t)so.data();
            p->so_entry_count = (uint32_t)so.size();
            p->so_rasterized_stream = d->StreamOutput.RasterizedStream;
            p->so_stride_count = d->StreamOutput.NumStrides < 4 ? d->StreamOutput.NumStrides : 4;
            for (uint32_t i = 0; i < p->so_stride_count; i++)
                p->so_strides[i] = d->StreamOutput.pBufferStrides ? d->StreamOutput.pBufferStrides[i] : 0;
        }
        std::vector<m4dx_input_element> inputs(d->InputLayout.NumElements);
        UINT next_offset[32] = {};
        for (UINT i = 0; i < d->InputLayout.NumElements; i++) {
            const auto &e = d->InputLayout.pInputElementDescs[i];
            auto &q = inputs[i];
            std::snprintf(q.semantic, sizeof(q.semantic), "%s%u", e.SemanticName, e.SemanticIndex);
            for (char *c = q.semantic; *c; c++)
                *c = (char)std::tolower((unsigned char)*c);
            q.format = e.Format;
            q.slot = e.InputSlot < 32 ? e.InputSlot : 31;
            q.offset = e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT ? input_layout::append_offset(next_offset[q.slot], e.Format) : e.AlignedByteOffset;
            next_offset[q.slot] = q.offset + input_layout::element_size(e.Format);
            q.per_instance = e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA;
            q.step_rate = e.InstanceDataStepRate;
            q.semantic_index = e.SemanticIndex;
        }
        p->input = (uint64_t)(uintptr_t)inputs.data();
        p->input_count = (uint32_t)inputs.size();
        p->topology_type = d->PrimitiveTopologyType;
        p->rt_count = d->NumRenderTargets;
        for (UINT i = 0; i < 8; i++) {
            p->rt_formats[i] = d->RTVFormats[i];
            const auto &b = d->BlendState.RenderTarget[d->BlendState.IndependentBlendEnable ? i : 0];
            p->blend[i] = { (uint32_t)b.BlendEnable, (uint32_t)b.SrcBlend, (uint32_t)b.DestBlend, (uint32_t)b.BlendOp,
                            (uint32_t)b.SrcBlendAlpha, (uint32_t)b.DestBlendAlpha, (uint32_t)b.BlendOpAlpha, b.RenderTargetWriteMask };
        }
        p->dsv_format = d->DSVFormat;
        p->sample_count = d->SampleDesc.Count;
        p->alpha_to_coverage = d->BlendState.AlphaToCoverageEnable;
        p->fill_mode = d->RasterizerState.FillMode;
        p->cull_mode = d->RasterizerState.CullMode;
        p->front_ccw = d->RasterizerState.FrontCounterClockwise;
        p->depth_bias = d->RasterizerState.DepthBias;
        p->depth_bias_clamp = d->RasterizerState.DepthBiasClamp;
        p->slope_scaled_depth_bias = d->RasterizerState.SlopeScaledDepthBias;
        p->depth_clip = d->RasterizerState.DepthClipEnable;
        const auto &ds = d->DepthStencilState;
        p->depth_enable = ds.DepthEnable;
        p->depth_write = ds.DepthWriteMask == D3D12_DEPTH_WRITE_MASK_ALL;
        p->depth_func = ds.DepthFunc;
        p->stencil_enable = ds.StencilEnable;
        p->stencil_read_mask = ds.StencilReadMask;
        p->stencil_write_mask = ds.StencilWriteMask;
        if (t_back_stencil_masks >= 0) { /* from a DEPTH_STENCIL2 subobject (CreatePipelineState) */
            p->stencil_read_mask |= (uint32_t)(t_back_stencil_masks & 0xff) << 8 | 0x10000;
            p->stencil_write_mask |= (uint32_t)(t_back_stencil_masks >> 8 & 0xff) << 8 | 0x10000;
        }
        const D3D12_DEPTH_STENCILOP_DESC *faces[2] = { &ds.FrontFace, &ds.BackFace };
        uint32_t *dst[2] = { p->stencil_front, p->stencil_back };
        for (int f = 0; f < 2; f++) {
            dst[f][0] = faces[f]->StencilFailOp;
            dst[f][1] = faces[f]->StencilDepthFailOp;
            dst[f][2] = faces[f]->StencilPassOp;
            dst[f][3] = faces[f]->StencilFunc;
        }
        p->flags = d->Flags;
        p->sample_mask = d->SampleMask;
        p->strip_cut = d->IBStripCutValue;
        /* The description hash: shaders and root signature (key), then every normalised state. */
        uint64_t desc_hash = key ^ 0x6772617068696373ull; /* "graphics" */
        {
            m4dx_pipeline_create_graphics_params q = *p;
            q.device = q.rootsig = q.vs = q.ps = q.gs = q.hs = q.ds = q.so_entries = q.input = 0;
            desc_hash = fnv1a(desc_hash, &q, offsetof(m4dx_pipeline_create_graphics_params, pipeline));
            desc_hash = fnv1a(desc_hash, so.data(), so.size() * sizeof(so[0]));
            desc_hash = fnv1a(desc_hash, inputs.data(), inputs.size() * sizeof(inputs[0]));
        }
        HRESULT hr = S_OK;
        if (t_pso_hash_only) {
            *t_pso_hash_only = desc_hash;
            hr = S_FALSE;
        } else if (call(M4DX_CALL_PIPELINE_CREATE_GRAPHICS, p)) {
            M4DX_LOG("CreateGraphicsPipelineState failed: %s", p->error);
            hr = E_INVALIDARG;
        } else {
            hr = return_interface(new PipelineState(this, p->pipeline, key, desc_hash), riid, out);
        }
        delete p;
        return hr;
    }
    HRESULT STDMETHODCALLTYPE CreateComputePipelineState(const D3D12_COMPUTE_PIPELINE_STATE_DESC *d, REFIID riid, void **out) override
    {
        if (!d || !d->CS.BytecodeLength)
            return E_INVALIDARG;
        uint64_t key = fnv1a(d->pRootSignature ? static_cast<RootSignature *>(d->pRootSignature)->hash() : kFnvBasis, d->CS.pShaderBytecode,
                             d->CS.pShaderBytecode ? d->CS.BytecodeLength : 0);
        if (HRESULT chk = check_cached_pso(d->CachedPSO, key); FAILED(chk))
            return chk;
        auto *p = new m4dx_pipeline_create_compute_params();
        std::memset(p, 0, sizeof(*p));
        p->device = device_;
        p->rootsig = d->pRootSignature ? static_cast<RootSignature *>(d->pRootSignature)->handle() : 0;
        p->cs = (uint64_t)(uintptr_t)d->CS.pShaderBytecode;
        p->cs_size = d->CS.BytecodeLength;
        uint64_t desc_hash = fnv1a(key ^ 0x636f6d7075746521ull /* "compute!" */, &d->CS.BytecodeLength, sizeof(d->CS.BytecodeLength));
        HRESULT hr;
        if (t_pso_hash_only) {
            *t_pso_hash_only = desc_hash;
            hr = S_FALSE;
        } else if (call(M4DX_CALL_PIPELINE_CREATE_COMPUTE, p)) {
            M4DX_LOG("CreateComputePipelineState failed: %s", p->error);
            hr = E_INVALIDARG;
        } else {
            hr = return_interface(new PipelineState(this, p->pipeline, key, desc_hash), riid, out);
        }
        delete p;
        return hr;
    }
    void STDMETHODCALLTYPE CreateRenderTargetView(ID3D12Resource *resource, const D3D12_RENDER_TARGET_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        if (null_view_handle("CreateRenderTargetView", handle.ptr, resource))
            return;
        auto *d = reinterpret_cast<Descriptor *>(handle.ptr);
        if (!d)
            return;
        *d = {};
        if (!resource)
            return;
        auto *r = static_cast<Resource *>(resource);
        d->texture = r->texture();
        d->format = desc && desc->Format != DXGI_FORMAT_UNKNOWN ? desc->Format : r->desc().Format;
        d->slices = whole_slices(r->desc(), 0);
        if (desc) {
            switch (desc->ViewDimension) {
            case D3D12_RTV_DIMENSION_TEXTURE1D: d->mip = desc->Texture1D.MipSlice; d->slices = 1; break;
            case D3D12_RTV_DIMENSION_TEXTURE1DARRAY:
                set_range(d, r->desc(), desc->Texture1DArray.MipSlice, desc->Texture1DArray.FirstArraySlice, desc->Texture1DArray.ArraySize);
                break;
            case D3D12_RTV_DIMENSION_TEXTURE2D:
                d->mip = desc->Texture2D.MipSlice;
                d->slices = 1;
                d->texture = r->texture(desc->Texture2D.PlaneSlice);
                break;
            case D3D12_RTV_DIMENSION_TEXTURE2DARRAY:
                set_range(d, r->desc(), desc->Texture2DArray.MipSlice, desc->Texture2DArray.FirstArraySlice, desc->Texture2DArray.ArraySize);
                d->texture = r->texture(desc->Texture2DArray.PlaneSlice);
                break;
            case D3D12_RTV_DIMENSION_TEXTURE2DMS: d->slices = 1; break;
            case D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY:
                set_range(d, r->desc(), 0, desc->Texture2DMSArray.FirstArraySlice, desc->Texture2DMSArray.ArraySize);
                break;
            case D3D12_RTV_DIMENSION_TEXTURE3D:
                set_range(d, r->desc(), desc->Texture3D.MipSlice, desc->Texture3D.FirstWSlice, desc->Texture3D.WSize);
                break;
            default: break;
            }
        }
        d->type = 1;
    }
    HRESULT STDMETHODCALLTYPE CreateCommittedResource(const D3D12_HEAP_PROPERTIES *heap, D3D12_HEAP_FLAGS flags, const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES state,
                                                      const D3D12_CLEAR_VALUE *clear, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!desc || !heap)
            return E_INVALIDARG;
        if (desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER && (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL))
            return E_INVALIDARG; /* D3D12 allows ALLOW_RENDER_TARGET on buffers, but not ALLOW_DEPTH_STENCIL */
        HRESULT hr = validate_heap_properties(*heap, flags);
        if (FAILED(hr))
            return hr;
        hr = validate_resource(*heap, flags, *desc, state, clear);
        if (FAILED(hr))
            return hr;
        Resource *r;
        if (flags & D3D12_HEAP_FLAG_ALLOW_WRITE_WATCH) {
            /* GetWriteWatch / ResetWriteWatch on the mapped pointer: the buffer lives in Win32 memory
             * allocated with MEM_WRITE_WATCH, wrapped as a host heap (CPU-visible buffers only). */
            if (heap_kind(heap) == M4DX_HEAP_DEFAULT || desc->Dimension != D3D12_RESOURCE_DIMENSION_BUFFER)
                return E_INVALIDARG;
            SIZE_T size = (SIZE_T)((desc->Width + 0xffff) & ~(UINT64)0xffff);
            Heap::free_owned();
            void *mem = VirtualAlloc(nullptr, size, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
            if (!mem)
                return E_OUTOFMEMORY;
            ID3D12Heap *wh = nullptr;
            if (FAILED(OpenExistingHeapFromAddress(mem, __uuidof(ID3D12Heap), (void **)&wh))) {
                VirtualFree(mem, 0, MEM_RELEASE);
                return E_OUTOFMEMORY;
            }
            static_cast<Heap *>(wh)->own_allocation(mem);
            hr = create_resource(M4DX_HEAP_READBACK, static_cast<Heap *>(wh), 0, *desc, &r);
            wh->Release(); /* the resource keeps it (and the memory) alive */
        } else {
            hr = create_resource(heap_kind(heap), nullptr, 0, *desc, &r);
        }
        if (FAILED(hr))
            return hr;
        D3D12_HEAP_PROPERTIES p = *heap;
        if (!p.CreationNodeMask) p.CreationNodeMask = 1;
        if (!p.VisibleNodeMask) p.VisibleNodeMask = 1;
        r->set_heap_properties(p, flags);
        if (!out) { /* allowed: validates parameters only */
            r->Release();
            return S_FALSE;
        }
        return return_interface(r, riid, out);
    }
    /* Reserved (tiled) resources, first step: the resource owns memory for all of its tiles from the start and tile mappings
     * change nothing. Right as long as every tile is mapped to memory of its own; two mappings of one heap tile (aliasing)
     * and reads of unmapped tiles as zero are not covered. TiledResourcesTier stays NOT_SUPPORTED: this is for games that
     * create such resources without asking (Resident Evil 4, 2023). */
    HRESULT STDMETHODCALLTYPE CreateReservedResource(const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES state, const D3D12_CLEAR_VALUE *clear,
                                                     REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!desc)
            return E_INVALIDARG;
        bool buffer = desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
        if (desc->Layout != (buffer ? D3D12_TEXTURE_LAYOUT_ROW_MAJOR : D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE) ||
            desc->Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D)
            return E_INVALIDARG;
        D3D12_HEAP_PROPERTIES hp = {};
        hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        HRESULT hr = validate_resource(hp, D3D12_HEAP_FLAG_NONE, *desc, state, clear);
        if (FAILED(hr))
            return hr;
        Resource *r;
        hr = create_resource(M4DX_HEAP_DEFAULT, nullptr, 0, *desc, &r);
        static std::atomic<uint32_t> n{0};
        if (uint32_t i = n.fetch_add(1) + 1; i <= 64 || !(i & (i - 1)) || FAILED(hr))
            M4DX_LOG("reserved resource %u: dim %d %llux%ux%u fmt %d mips %u flags 0x%x: fully backed, hr 0x%08x", i, (int)desc->Dimension,
                     (unsigned long long)desc->Width, desc->Height, desc->DepthOrArraySize, (int)desc->Format, desc->MipLevels, (unsigned)desc->Flags, (unsigned)hr);
        if (FAILED(hr))
            return hr;
        r->set_reserved();
        if (!out) {
            r->Release();
            return S_FALSE;
        }
        return return_interface(r, riid, out);
    }
    void STDMETHODCALLTYPE GetResourceTiling(ID3D12Resource *resource, UINT *total, D3D12_PACKED_MIP_INFO *packed, D3D12_TILE_SHAPE *shape, UINT *count,
                                             UINT first, D3D12_SUBRESOURCE_TILING *tilings) override
    {
        D3D12_RESOURCE_DESC d;
        resource->GetDesc(&d);
        const D3D12_TILE_SHAPE t = tile_shape(d);
        const bool tex3d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        const UINT mips = d.MipLevels ? d.MipLevels : 1, layers = tex3d || d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER ? 1 : d.DepthOrArraySize;
        auto size = [&](UINT m) {
            return D3D12_TILE_SHAPE{ (UINT)std::max<UINT64>(1, d.Width >> m), std::max<UINT>(1, d.Height >> m), tex3d ? std::max<UINT>(1, d.DepthOrArraySize >> m) : 1u };
        };
        auto tiles = [](UINT64 v, UINT n) { return (UINT)((v + n - 1) / n); };
        /* Mips smaller than one tile in a direction are packed, the first one too; the packed mips of a layer share whole tiles. */
        UINT standard = 0;
        while (standard < mips) {
            D3D12_TILE_SHAPE s = size(standard);
            if (d.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && (s.WidthInTexels < t.WidthInTexels || s.HeightInTexels < t.HeightInTexels || s.DepthInTexels < t.DepthInTexels))
                break;
            standard++;
        }
        UINT per_layer = 0, packed_tiles = 0;
        for (UINT m = 0; m < standard; m++) {
            D3D12_TILE_SHAPE s = size(m);
            UINT w = d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER ? tiles(d.Width, t.WidthInTexels) : tiles(s.WidthInTexels, t.WidthInTexels);
            per_layer += w * tiles(s.HeightInTexels, t.HeightInTexels) * tiles(s.DepthInTexels, t.DepthInTexels);
        }
        if (standard < mips) {
            TexelInfo ti = texel_info(d.Format);
            UINT b = ti.block ? ti.block : 1;
            UINT64 bytes = 0;
            for (UINT m = standard; m < mips; m++) {
                D3D12_TILE_SHAPE s = size(m);
                bytes += (UINT64)tiles(s.WidthInTexels, b) * tiles(s.HeightInTexels, b) * s.DepthInTexels * (ti.bytes ? ti.bytes : 4) * d.SampleDesc.Count;
            }
            packed_tiles = tiles(bytes, D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES);
        }
        const UINT layer_tiles = per_layer + packed_tiles;
        if (total)
            *total = layer_tiles * layers;
        if (packed)
            *packed = { (UINT8)standard, (UINT8)(mips - standard), packed_tiles, packed_tiles ? per_layer : 0 };
        if (shape)
            *shape = standard ? t : D3D12_TILE_SHAPE{};
        if (count && tilings) {
            const UINT subs = mips * layers;
            *count = first < subs ? std::min(*count, subs - first) : 0;
            for (UINT i = 0; i < *count; i++) {
                const UINT sub = first + i, mip = sub % mips, layer = sub / mips;
                if (mip >= standard) {
                    tilings[i] = { 0, 0, 0, D3D12_PACKED_TILE };
                    continue;
                }
                UINT start = layer * layer_tiles;
                D3D12_SUBRESOURCE_TILING st = {};
                for (UINT m = 0; m <= mip; m++) {
                    D3D12_TILE_SHAPE s = size(m);
                    st.WidthInTiles = d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER ? tiles(d.Width, t.WidthInTexels) : tiles(s.WidthInTexels, t.WidthInTexels);
                    st.HeightInTiles = (UINT16)tiles(s.HeightInTexels, t.HeightInTexels);
                    st.DepthInTiles = (UINT16)tiles(s.DepthInTexels, t.DepthInTexels);
                    if (m < mip)
                        start += st.WidthInTiles * st.HeightInTiles * st.DepthInTiles;
                }
                st.StartTileIndexInOverallResource = start;
                tilings[i] = st;
            }
        }
    }
    D3D12_HEAP_PROPERTIES *STDMETHODCALLTYPE GetCustomHeapProperties(D3D12_HEAP_PROPERTIES *ret, UINT, D3D12_HEAP_TYPE type) override
    {
        /* Cache-coherent UMA: upload and readback are both write-back, in L0. */
        *ret = {};
        ret->Type = D3D12_HEAP_TYPE_CUSTOM;
        ret->CPUPageProperty = type == D3D12_HEAP_TYPE_DEFAULT ? D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE
                             : D3D12_CPU_PAGE_PROPERTY_WRITE_BACK; /* cache-coherent UMA */
        ret->MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
        ret->CreationNodeMask = ret->VisibleNodeMask = 1;
        return ret;
    }
    HRESULT STDMETHODCALLTYPE CreateQueryHeap(const D3D12_QUERY_HEAP_DESC *desc, REFIID riid, void **out) override
    {
        if (!desc || !desc->Count)
            return E_INVALIDARG;
        m4dx_buffer_create_params b = {};
        b.device = device_;
        b.size = (uint64_t)desc->Count * QueryHeap::stride(desc->Type);
        b.heap = M4DX_HEAP_DEFAULT;
        if (call(M4DX_CALL_BUFFER_CREATE, &b))
            return E_OUTOFMEMORY;
        return return_interface(new QueryHeap(this, b.buffer, *desc), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommandSignature(const D3D12_COMMAND_SIGNATURE_DESC *desc, ID3D12RootSignature *rs, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!desc || !desc->NumArgumentDescs || !desc->pArgumentDescs)
            return E_INVALIDARG;
        /* The record is the arguments packed in order; the draw/dispatch must come last. Root
         * constants and root CBV/SRV/UAV become patches of the per-command root arguments. */
        uint32_t kind = 0, offset = 0, draw_offset = 0;
        bool unsupported = false, root_changes = false;
        std::vector<m4dx_indirect_patch> patches;
        for (UINT i = 0; i < desc->NumArgumentDescs; i++) {
            const D3D12_INDIRECT_ARGUMENT_DESC &a = desc->pArgumentDescs[i];
            if (kind)
                return E_INVALIDARG; /* nothing may follow the draw/dispatch */
            switch (a.Type) {
            case D3D12_INDIRECT_ARGUMENT_TYPE_DRAW: kind = M4DX_INDIRECT_DRAW; draw_offset = offset; offset += 16; break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED: kind = M4DX_INDIRECT_DRAW_INDEXED; draw_offset = offset; offset += 20; break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH: kind = M4DX_INDIRECT_DISPATCH; draw_offset = offset; offset += 12; break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT:
                patches.push_back({ a.Constant.RootParameterIndex, a.Constant.DestOffsetIn32BitValues, a.Constant.Num32BitValuesToSet, offset });
                offset += 4 * a.Constant.Num32BitValuesToSet;
                root_changes = true;
                break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW:
            case D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW:
            case D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW:
                patches.push_back({ a.ConstantBufferView.RootParameterIndex, 0, 2, offset });
                offset += 8;
                root_changes = true;
                break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW: offset += 16; unsupported = true; break;
            case D3D12_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW: offset += 16; unsupported = true; break;
            default: unsupported = true; break;
            }
        }
        if (!kind || desc->ByteStride < offset || (root_changes && !rs))
            return E_INVALIDARG;
        if (patches.size() > M4DX_INDIRECT_MAX_PATCHES)
            unsupported = true;
        if (unsupported) {
            M4DX_LOG("CreateCommandSignature: %u arguments (VB/IB changes or too many patches) not supported yet", desc->NumArgumentDescs);
            kind = 0;
            patches.clear();
        }
        return return_interface(new CommandSignature(this, kind, desc->ByteStride, draw_offset, patches), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateHeap(const D3D12_HEAP_DESC *desc, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!desc || !desc->SizeInBytes || FAILED(validate_heap_properties(desc->Properties, desc->Flags)))
            return E_INVALIDARG;
        if (desc->Alignment && desc->Alignment != D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT && desc->Alignment != D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT)
            return E_INVALIDARG;
        if (desc->Flags & D3D12_HEAP_FLAG_ALLOW_DISPLAY)
            return E_INVALIDARG;
        m4dx_heap_create_params p = {};
        p.device = device_;
        p.size = desc->SizeInBytes;
        p.heap = heap_kind(&desc->Properties);
        if (call(M4DX_CALL_HEAP_CREATE, &p))
            return E_OUTOFMEMORY;
        return return_interface(new Heap(this, p.out_heap, *desc), riid, out);
    }
    /* A heap over application memory (buffers only): the whole VirtualAlloc / MapViewOfFile
     * allocation that starts at `address`. CPU-visible (write-back), shared, as native reports it. */
    HRESULT STDMETHODCALLTYPE OpenExistingHeapFromAddress(const void *address, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        MEMORY_BASIC_INFORMATION mbi;
        if (!address || !VirtualQuery(address, &mbi, sizeof(mbi)) || mbi.AllocationBase != address || mbi.State != MEM_COMMIT)
            return E_INVALIDARG;
        SIZE_T size = 0;
        for (auto *p = static_cast<const char *>(address); VirtualQuery(p + size, &mbi, sizeof(mbi)) && mbi.AllocationBase == address &&
                                                           mbi.State == MEM_COMMIT;)
            size += mbi.RegionSize;
        D3D12_HEAP_DESC d = {};
        d.SizeInBytes = size;
        d.Properties.Type = D3D12_HEAP_TYPE_CUSTOM;
        d.Properties.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_WRITE_BACK;
        d.Properties.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
        d.Flags = D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER | D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
        m4dx_heap_create_params p = {};
        p.device = device_;
        p.size = size;
        p.heap = M4DX_HEAP_READBACK;
        p.host_ptr = (uint64_t)(uintptr_t)address;
        if (call(M4DX_CALL_HEAP_CREATE, &p))
            return E_INVALIDARG;
        return return_interface(new Heap(this, p.out_heap, d), riid, out);
    }
    HRESULT STDMETHODCALLTYPE OpenExistingHeapFromFileMapping(HANDLE mapping, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        /* Our own view of the mapping, kept for the process lifetime (the heap may outlive the app's view). */
        void *view = mapping ? MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0) : nullptr;
        if (!view)
            return E_INVALIDARG;
        HRESULT hr = OpenExistingHeapFromAddress(view, riid, out);
        if (FAILED(hr))
            UnmapViewOfFile(view);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE CreatePlacedResource(ID3D12Heap *heap, UINT64 offset, const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES state,
                                                   const D3D12_CLEAR_VALUE *clear, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        if (!heap || !desc)
            return E_INVALIDARG;
        if (desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER && (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL))
            return E_INVALIDARG;
        auto *h = static_cast<Heap *>(heap);
        D3D12_HEAP_DESC hd;
        h->GetDesc(&hd);
        HRESULT hr = validate_resource(hd.Properties, hd.Flags, *desc, state, clear);
        if (SUCCEEDED(hr) && desc->Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && (hd.Flags & D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES) &&
            (hd.Flags & D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES))
            hr = E_INVALIDARG; /* D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS */
        if (FAILED(hr))
            return hr;
        /* An MSAA texture has to fit in the heap at that offset with its 4 MiB granularity. (Only
           MSAA: our sizes for small-alignment textures are 64 KiB-granular, coarser than native's.) */
        if (desc->SampleDesc.Count > 1) {
            D3D12_RESOURCE_ALLOCATION_INFO info;
            GetResourceAllocationInfo(&info, 0, 1, desc);
            if (info.SizeInBytes == UINT64_MAX || offset > hd.SizeInBytes || info.SizeInBytes > hd.SizeInBytes - offset)
                return E_INVALIDARG;
        }
        /* M4DX_DIAG_NO_ALIAS=1 (diagnostic): placed resources in DEFAULT heaps become committed ones, so no two of
           them share memory. HZD's popping on the M2 Pro is decided per launch (#m4dx 2026-12-08, A/B #5); the game's
           own allocator places transient resources differently per launch, so an aliasing hazard would vary the
           same way. Costs memory (HZD reuses heap space a lot); upload/readback heaps keep their placement. */
        static const bool no_alias = [] { const char *e = std::getenv("M4DX_DIAG_NO_ALIAS"); return e && *e && std::strcmp(e, "0"); }();
        Resource *r;
        if (no_alias && h->kind() == M4DX_HEAP_DEFAULT)
            hr = create_resource(M4DX_HEAP_DEFAULT, nullptr, 0, *desc, &r);
        else
            hr = create_resource(h->kind(), h, offset, *desc, &r);
        return FAILED(hr) ? hr : return_interface(r, riid, out);
    }
    D3D12_RESOURCE_ALLOCATION_INFO *STDMETHODCALLTYPE GetResourceAllocationInfo(D3D12_RESOURCE_ALLOCATION_INFO *ret, UINT, UINT count, const D3D12_RESOURCE_DESC *descs) override
    {
        if (!count) {
            ret->SizeInBytes = 0;
            ret->Alignment = 1;
            return ret;
        }
        UINT64 size = 0, align = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
        for (UINT i = 0; i < count; i++) {
            if (!alignment_ok(descs[i])) {
                ret->SizeInBytes = UINT64_MAX;
                ret->Alignment = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
                return ret;
            }
            D3D12_RESOURCE_DESC d = normalized(descs[i]);
            m4dx_allocation_info_params p = {};
            if (!allocation_info(d, &p)) {
                ret->SizeInBytes = UINT64_MAX;
                ret->Alignment = 0;
                return ret;
            }
            /* Forza Horizon 4 asks for MSAA textures with the 64 KiB alignment, which D3D12 doesn't
               allow for MSAA; it works on native, so report that alignment (vkd3d-proton's
               test_placed_msaa_alignment_workaround). Placing it without one then fails, as there. */
            if (d.SampleDesc.Count > 1 && descs[i].Alignment == D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT)
                p.alignment = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
            if (p.alignment > align)
                align = p.alignment;
            /* Each size rounded to its own alignment too, as GetResourceAllocationInfo1's offsets count it: a small
             * MSAA texture (4 MiB alignment) before another resource made the total smaller than the last offset + size. */
            auto up = [&](UINT64 v) { return (v + p.alignment - 1) / p.alignment * p.alignment; };
            size = up(size) + up(p.size);
        }
        ret->SizeInBytes = (size + align - 1) / align * align;
        ret->Alignment = align;
        return ret;
    }
    /* Shared handles: fences only, within this process (another process can't open our unix fence).
     * The HANDLE is an unnamed event used as a token. */
    HRESULT STDMETHODCALLTYPE CreateSharedHandle(ID3D12DeviceChild *object, const SECURITY_ATTRIBUTES *attributes, DWORD, const WCHAR *name, HANDLE *handle) override
    {
        if (!object || !handle)
            return E_INVALIDARG;
        ID3D12Fence *f = nullptr;
        if (name || FAILED(object->QueryInterface(__uuidof(ID3D12Fence), (void **)&f))) {
            M4DX_STUB("CreateSharedHandle: only unnamed fences are shared");
            return E_NOTIMPL;
        }
        HANDLE h = CreateEventW(const_cast<SECURITY_ATTRIBUTES *>(attributes), TRUE, FALSE, nullptr);
        if (!h) {
            f->Release();
            return E_OUTOFMEMORY;
        }
        static_cast<Fence *>(f)->share_handle(h);
        f->Release();
        *handle = h;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE OpenSharedHandle(HANDLE handle, REFIID riid, void **out) override
    {
        if (out)
            *out = nullptr;
        AcquireSRWLockShared(&g_share_lock);
        auto it = g_fence_handles.find(handle);
        uint64_t h = it == g_fence_handles.end() ? 0 : it->second;
        ReleaseSRWLockShared(&g_share_lock);
        if (!h) {
            M4DX_STUB("OpenSharedHandle: not a fence shared by this process");
            return E_INVALIDARG;
        }
        return return_interface(new Fence(this, h, true), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateFence(UINT64 initial, D3D12_FENCE_FLAGS, REFIID riid, void **out) override
    {
        m4dx_fence_create_params p = { device_, initial, 0 };
        if (call(M4DX_CALL_FENCE_CREATE, &p))
            return E_OUTOFMEMORY;
        return return_interface(new Fence(this, p.fence), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CheckFeatureSupport(D3D12_FEATURE feature, void *data, UINT size) override
    {
#define M4DX_FEATURE(T) if (size != sizeof(T)) return E_INVALIDARG; auto *f = static_cast<T *>(data)
        switch (feature) {
        case D3D12_FEATURE_D3D12_OPTIONS: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_D3D12_OPTIONS);
            std::memset(f, 0, size);
            f->ResourceBindingTier = D3D12_RESOURCE_BINDING_TIER_3;
            f->TiledResourcesTier = D3D12_TILED_RESOURCES_TIER_NOT_SUPPORTED;
            f->ResourceHeapTier = D3D12_RESOURCE_HEAP_TIER_2;
            f->TypedUAVLoadAdditionalFormats = TRUE;
            f->OutputMergerLogicOp = FALSE;
            f->MaxGPUVirtualAddressBitsPerResource = 40;
            f->CrossNodeSharingTier = D3D12_CROSS_NODE_SHARING_TIER_NOT_SUPPORTED;
            f->ConservativeRasterizationTier = D3D12_CONSERVATIVE_RASTERIZATION_TIER_NOT_SUPPORTED;
            return S_OK;
        }
        case D3D12_FEATURE_ARCHITECTURE: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_ARCHITECTURE);
            if (f->NodeIndex)
                return E_INVALIDARG;
            f->TileBasedRenderer = TRUE;
            f->UMA = diag_uma();
            f->CacheCoherentUMA = diag_uma();
            return S_OK;
        }
        case D3D12_FEATURE_ARCHITECTURE1: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_ARCHITECTURE1);
            if (f->NodeIndex)
                return E_INVALIDARG;
            f->TileBasedRenderer = TRUE;
            f->UMA = diag_uma();
            f->CacheCoherentUMA = diag_uma();
            f->IsolatedMMU = diag_uma();
            return S_OK;
        }
        case D3D12_FEATURE_FEATURE_LEVELS: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_FEATURE_LEVELS);
            if (!f->NumFeatureLevels || !f->pFeatureLevelsRequested)
                return E_INVALIDARG;
            f->MaxSupportedFeatureLevel = (D3D_FEATURE_LEVEL)0;
            for (UINT i = 0; i < f->NumFeatureLevels; i++)
                if (f->pFeatureLevelsRequested[i] <= D3D_FEATURE_LEVEL_12_0 && f->pFeatureLevelsRequested[i] > f->MaxSupportedFeatureLevel)
                    f->MaxSupportedFeatureLevel = f->pFeatureLevelsRequested[i];
            return S_OK;
        }
        case D3D12_FEATURE_FORMAT_SUPPORT: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_FORMAT_SUPPORT);
            /* Coarse but honest enough for engines that probe before creating: everything we map is
             * sampleable and copyable; colour formats render/blend; depth formats are depth targets. */
            f->Support1 = D3D12_FORMAT_SUPPORT1_NONE;
            f->Support2 = D3D12_FORMAT_SUPPORT2_NONE;
            DXGI_FORMAT fmt = f->Format;
            if (fmt == DXGI_FORMAT_UNKNOWN) {
                f->Support1 = D3D12_FORMAT_SUPPORT1_BUFFER;
                return S_OK;
            }
            if (video_planar(fmt)) {
                /* One texture per plane (video_planar): 2D, single mip; views select a plane. */
                f->Support1 = D3D12_FORMAT_SUPPORT1_TEXTURE2D | D3D12_FORMAT_SUPPORT1_SHADER_LOAD | D3D12_FORMAT_SUPPORT1_SHADER_SAMPLE |
                              D3D12_FORMAT_SUPPORT1_SHADER_GATHER | D3D12_FORMAT_SUPPORT1_RENDER_TARGET | D3D12_FORMAT_SUPPORT1_BLENDABLE |
                              D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW;
                f->Support2 = D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE;
                return S_OK;
            }
            m4dx_allocation_info_params p = {};
            p.device = device_;
            p.dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
            p.dxgi_format = fmt;
            p.width = p.height = 4;
            p.depth_or_array = p.mip_levels = p.sample_count = 1;
            p.heap = M4DX_HEAP_DEFAULT;
            if (call(M4DX_CALL_ALLOCATION_INFO, &p)) {
                /* No Metal texture format. D3D12 still answers S_OK for every format the feature level requires
                   (test_format_support); E_FAIL only for optional / unspecified ones (YUV, palette, ASTC, ...). */
                switch (fmt) {
                case DXGI_FORMAT_AYUV: case DXGI_FORMAT_Y410: case DXGI_FORMAT_Y416:
                case DXGI_FORMAT_Y210: case DXGI_FORMAT_Y216: case DXGI_FORMAT_NV11: case DXGI_FORMAT_AI44: case DXGI_FORMAT_IA44:
                case DXGI_FORMAT_P8: case DXGI_FORMAT_A8P8: case DXGI_FORMAT_R1_UNORM: case DXGI_FORMAT_P208: case DXGI_FORMAT_V208:
                case DXGI_FORMAT_V408: case (DXGI_FORMAT)189: case (DXGI_FORMAT)190: /* SAMPLER_FEEDBACK_MIN_MIP / MIP_REGION_USED */
                case DXGI_FORMAT_R8G8_B8G8_UNORM: case DXGI_FORMAT_G8R8_G8B8_UNORM: case DXGI_FORMAT_R10G10B10_XR_BIAS_A2_UNORM:
                case DXGI_FORMAT_420_OPAQUE: case DXGI_FORMAT_YUY2:
                    return E_FAIL;
                default:
                    if (fmt >= (DXGI_FORMAT)0x85 && fmt <= (DXGI_FORMAT)0xbc) /* undocumented ASTC range */
                        return E_FAIL;
                    break;
                }
                if (fmt >= DXGI_FORMAT_R32G32B32_TYPELESS && fmt <= DXGI_FORMAT_R32G32B32_SINT)
                    f->Support1 = D3D12_FORMAT_SUPPORT1_BUFFER | D3D12_FORMAT_SUPPORT1_IA_VERTEX_BUFFER; /* no RGB32 textures in Metal */
                return S_OK;
            }
            bool depth = fmt == DXGI_FORMAT_D32_FLOAT || fmt == DXGI_FORMAT_D16_UNORM || fmt == DXGI_FORMAT_D24_UNORM_S8_UINT ||
                         fmt == DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
            bool bc = fmt >= DXGI_FORMAT_BC1_TYPELESS && fmt <= DXGI_FORMAT_BC5_SNORM || fmt >= DXGI_FORMAT_BC6H_TYPELESS && fmt <= DXGI_FORMAT_BC7_UNORM_SRGB;
            /* Metal's only 4-bit format has the channels in another order; a sampled view can swizzle them, an attachment or a UAV can't
             * (both optional in D3D12). */
            bool bgra4 = fmt == DXGI_FORMAT_B4G4R4A4_UNORM;
            f->Support1 = D3D12_FORMAT_SUPPORT1_TEXTURE2D | D3D12_FORMAT_SUPPORT1_TEXTURE3D | D3D12_FORMAT_SUPPORT1_TEXTURECUBE |
                          D3D12_FORMAT_SUPPORT1_SHADER_LOAD | D3D12_FORMAT_SUPPORT1_SHADER_SAMPLE | D3D12_FORMAT_SUPPORT1_MIP;
            if (depth)
                f->Support1 = D3D12_FORMAT_SUPPORT1_TEXTURE2D | D3D12_FORMAT_SUPPORT1_TEXTURECUBE | D3D12_FORMAT_SUPPORT1_DEPTH_STENCIL |
                              D3D12_FORMAT_SUPPORT1_SHADER_SAMPLE_COMPARISON | D3D12_FORMAT_SUPPORT1_MIP;
            else if (!bc && !bgra4)
                f->Support1 |= D3D12_FORMAT_SUPPORT1_TEXTURE1D | D3D12_FORMAT_SUPPORT1_RENDER_TARGET | D3D12_FORMAT_SUPPORT1_BLENDABLE |
                               D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW | D3D12_FORMAT_SUPPORT1_MULTISAMPLE_RENDERTARGET |
                               D3D12_FORMAT_SUPPORT1_MULTISAMPLE_LOAD | D3D12_FORMAT_SUPPORT1_MULTISAMPLE_RESOLVE |
                               D3D12_FORMAT_SUPPORT1_DISPLAY | D3D12_FORMAT_SUPPORT1_BUFFER;
            else if (bgra4)
                f->Support1 |= D3D12_FORMAT_SUPPORT1_TEXTURE1D | D3D12_FORMAT_SUPPORT1_MULTISAMPLE_RESOLVE;
            if (!depth && !bc && !bgra4)
                f->Support2 = D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE;
            /* Typed UAV loads are Metal read_write textures, which only exist for these formats (tier 2).
             * Claiming more (MiniEngine's R11G11B10 scene colour) makes engines read garbage instead of
             * taking their packed-R32_UINT fallback. */
            switch (fmt) {
            case DXGI_FORMAT_R32G32B32A32_FLOAT: case DXGI_FORMAT_R32G32B32A32_UINT: case DXGI_FORMAT_R32G32B32A32_SINT:
            case DXGI_FORMAT_R16G16B16A16_FLOAT: case DXGI_FORMAT_R16G16B16A16_UINT: case DXGI_FORMAT_R16G16B16A16_SINT:
            case DXGI_FORMAT_R8G8B8A8_UNORM: case DXGI_FORMAT_R8G8B8A8_UINT: case DXGI_FORMAT_R8G8B8A8_SINT:
            case DXGI_FORMAT_R32_FLOAT: case DXGI_FORMAT_R32_UINT: case DXGI_FORMAT_R32_SINT:
            case DXGI_FORMAT_R16_FLOAT: case DXGI_FORMAT_R16_UINT: case DXGI_FORMAT_R16_SINT:
            case DXGI_FORMAT_R8_UNORM: case DXGI_FORMAT_R8_UINT: case DXGI_FORMAT_R8_SINT:
                f->Support2 |= D3D12_FORMAT_SUPPORT2_UAV_TYPED_LOAD;
                break;
            default:
                break;
            }
            return S_OK;
        }
        case D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_MULTISAMPLE_QUALITY_LEVELS);
            UINT n = f->SampleCount;
            if (!n) {
                f->Flags = D3D12_MULTISAMPLE_QUALITY_LEVELS_FLAG_NONE;
                f->NumQualityLevels = 0;
                return E_FAIL;
            }
            /* One sample: one level for any format; UNKNOWN has no multisampled levels.
               Apple GPUs: 2 and 4 samples (8 is not universal). */
            if (n == 1)
                f->NumQualityLevels = 1;
            else
                f->NumQualityLevels = f->Format != DXGI_FORMAT_UNKNOWN && (n == 2 || n == 4) ? 1 : 0;
            return S_OK;
        }
        case D3D12_FEATURE_FORMAT_INFO: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_FORMAT_INFO);
            switch (f->Format) {
            case DXGI_FORMAT_R1_UNORM:
                return E_INVALIDARG;
            case DXGI_FORMAT_R32G8X24_TYPELESS: case DXGI_FORMAT_D32_FLOAT_S8X24_UINT: case DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS:
            case DXGI_FORMAT_X32_TYPELESS_G8X24_UINT: case DXGI_FORMAT_R24G8_TYPELESS: case DXGI_FORMAT_D24_UNORM_S8_UINT:
            case DXGI_FORMAT_R24_UNORM_X8_TYPELESS: case DXGI_FORMAT_X24_TYPELESS_G8_UINT:
            case DXGI_FORMAT_NV12: case DXGI_FORMAT_P010: case DXGI_FORMAT_P016: case DXGI_FORMAT_NV11:
                f->PlaneCount = 2;
                break;
            default:
                f->PlaneCount = 1;
                break;
            }
            return S_OK;
        }
        case D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT);
            f->MaxGPUVirtualAddressBitsPerResource = 40;
            f->MaxGPUVirtualAddressBitsPerProcess = 40;
            return S_OK;
        }
        case D3D12_FEATURE_SHADER_MODEL: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_SHADER_MODEL);
            /* MSC 4.0 accepts up to SM 6.6 for our purposes (bindless heaps at 0/1). */
            if (f->HighestShaderModel > D3D_SHADER_MODEL_6_6)
                f->HighestShaderModel = D3D_SHADER_MODEL_6_6;
            return S_OK;
        }
        case D3D12_FEATURE_ROOT_SIGNATURE: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_ROOT_SIGNATURE);
            if (f->HighestVersion != D3D_ROOT_SIGNATURE_VERSION_1_0 && f->HighestVersion != D3D_ROOT_SIGNATURE_VERSION_1_1 &&
                f->HighestVersion != (D3D_ROOT_SIGNATURE_VERSION)0x3 /* 1.2 */)
                return E_INVALIDARG;
            /* 1.2 parses and serializes, but its sampler flags aren't applied yet: report 1.1. */
            if (f->HighestVersion > D3D_ROOT_SIGNATURE_VERSION_1_1)
                f->HighestVersion = D3D_ROOT_SIGNATURE_VERSION_1_1;
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS1: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_D3D12_OPTIONS1);
            std::memset(f, 0, size);
            f->WaveOps = TRUE;
            f->WaveLaneCountMin = f->WaveLaneCountMax = 32;
            f->TotalLaneCount = 32 * 40 * 32;
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS14: {
            /* Metal has separate front/back stencil reference values and masks
             * (OMSetFrontAndBackStencilRef, DEPTH_STENCIL2). */
            M4DX_FEATURE(D3D12_FEATURE_DATA_D3D12_OPTIONS14);
            *f = {};
            f->IndependentFrontAndBackStencilRefMaskSupported = TRUE;
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS16: {
            /* Depth bias is encoder state in Metal: RSSetDepthBias is free. No GPU upload heaps. */
            M4DX_FEATURE(D3D12_FEATURE_DATA_D3D12_OPTIONS16);
            *f = {};
            f->DynamicDepthBiasSupported = TRUE;
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS19: {
            /* No RASTERIZER_DESC2 line modes or aniso-with-point-mip; heap limits as on Windows. */
            M4DX_FEATURE(D3D12_FEATURE_DATA_D3D12_OPTIONS19);
            *f = {};
            /* Apple samplers truncate point-sampled addresses instead of rounding them to 8-bit sub-texel fixed
             * point first (u*512 in [255.6, 256) on a 2-texel texture reads texel 0; vkd3d-proton
             * test_sampler_rounding, M5 Max). That is what this cap describes (Vulkan-on-12 spec). */
            f->PointSamplingAddressesNeverRoundUp = TRUE;
            f->SupportedSampleCountsWithNoOutputs = 0x1;
            f->MaxSamplerDescriptorHeapSize = D3D12_MAX_SHADER_VISIBLE_SAMPLER_HEAP_SIZE;
            f->MaxSamplerDescriptorHeapSizeWithStaticSamplers = D3D12_MAX_SHADER_VISIBLE_SAMPLER_HEAP_SIZE;
            f->MaxViewDescriptorHeapSize = D3D12_MAX_SHADER_VISIBLE_DESCRIPTOR_HEAP_SIZE_TIER_2;
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS2: case D3D12_FEATURE_D3D12_OPTIONS3: case D3D12_FEATURE_D3D12_OPTIONS4:
        case D3D12_FEATURE_D3D12_OPTIONS5: case D3D12_FEATURE_D3D12_OPTIONS6: case D3D12_FEATURE_D3D12_OPTIONS7:
        case D3D12_FEATURE_D3D12_OPTIONS8: case D3D12_FEATURE_D3D12_OPTIONS9: case D3D12_FEATURE_D3D12_OPTIONS10:
        case D3D12_FEATURE_D3D12_OPTIONS11: case D3D12_FEATURE_D3D12_OPTIONS12: case D3D12_FEATURE_D3D12_OPTIONS13: case D3D12_FEATURE_D3D12_OPTIONS15:
            /* Everything optional off (no raytracing, VRS, mesh shaders, sampler feedback, ...) for now. */
            std::memset(data, 0, size);
            return S_OK;
        case D3D12_FEATURE_SHADER_CACHE: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_SHADER_CACHE);
            f->SupportFlags = D3D12_SHADER_CACHE_SUPPORT_NONE;
            return S_OK;
        }
        case D3D12_FEATURE_COMMAND_QUEUE_PRIORITY: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_COMMAND_QUEUE_PRIORITY);
            f->PriorityForTypeIsSupported = f->Priority != D3D12_COMMAND_QUEUE_PRIORITY_GLOBAL_REALTIME;
            return S_OK;
        }
        case D3D12_FEATURE_EXISTING_HEAPS: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_EXISTING_HEAPS);
            f->Supported = FALSE;
            return S_OK;
        }
        case D3D12_FEATURE_SERIALIZATION: {
            M4DX_FEATURE(D3D12_FEATURE_DATA_SERIALIZATION);
            f->HeapSerializationTier = D3D12_HEAP_SERIALIZATION_TIER_0;
            return S_OK;
        }
        default:
            M4DX_LOG("CheckFeatureSupport: feature %d not implemented", (int)feature);
            return E_INVALIDARG;
        }
#undef M4DX_FEATURE
    }

    HRESULT STDMETHODCALLTYPE WrapTexture(uint64_t texture, const D3D12_RESOURCE_DESC *desc, ID3D12Resource **out) override
    {
        *out = new Resource(this, texture, *desc);
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE ReleaseUpscale(uint64_t feature) override
    {
        m4dx_upscale_release_params p = { feature };
        return call(M4DX_CALL_UPSCALE_RELEASE, &p) ? E_FAIL : S_OK;
    }

    /* ---- ID3D12Device1..10 additions on top of #47 ---- */

    /* Residency is managed by the layer (one Metal residency set per device). */
    HRESULT STDMETHODCALLTYPE MakeResident(UINT, ID3D12Pageable *const *) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE Evict(UINT, ID3D12Pageable *const *) override { return S_OK; }
    D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS STDMETHODCALLTYPE CheckDriverMatchingIdentifier(D3D12_SERIALIZED_DATA_TYPE, const D3D12_SERIALIZED_DATA_DRIVER_MATCHING_IDENTIFIER *) override
    {
        return D3D12_DRIVER_MATCHING_IDENTIFIER_UNRECOGNIZED; /* the stub's 0 would mean COMPATIBLE_WITH_DEVICE */
    }
    HRESULT STDMETHODCALLTYPE SetBackgroundProcessingMode(D3D12_BACKGROUND_PROCESSING_MODE, D3D12_MEASUREMENTS_ACTION, HANDLE event, WINBOOL *further) override
    {
        if (further)
            *further = FALSE;
        if (event)
            SetEvent(event);
        return S_OK;
    }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE CreateCommandQueue1(const D3D12_COMMAND_QUEUE_DESC *desc, REFIID, REFIID riid, void **out) override
    {
        return CreateCommandQueue(desc, riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommittedResource2(const D3D12_HEAP_PROPERTIES *heap, D3D12_HEAP_FLAGS flags, const D3D12_RESOURCE_DESC1 *desc, D3D12_RESOURCE_STATES state,
                                                       const D3D12_CLEAR_VALUE *clear, ID3D12ProtectedResourceSession *session, REFIID riid, void **out) override
    {
        if (!desc)
            return E_INVALIDARG;
        D3D12_RESOURCE_DESC d = desc0(*desc);
        return CreateCommittedResource1(heap, flags, &d, state, clear, session, riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateReservedResource1(const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES state, const D3D12_CLEAR_VALUE *clear,
                                                      ID3D12ProtectedResourceSession *session, REFIID riid, void **out) override
    {
        if (session)
            return E_INVALIDARG; /* no protected sessions */
        return CreateReservedResource(desc, state, clear, riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreatePlacedResource1(ID3D12Heap *heap, UINT64 offset, const D3D12_RESOURCE_DESC1 *desc, D3D12_RESOURCE_STATES state,
                                                    const D3D12_CLEAR_VALUE *clear, REFIID riid, void **out) override
    {
        if (!desc)
            return E_INVALIDARG;
        D3D12_RESOURCE_DESC d = desc0(*desc);
        return CreatePlacedResource(heap, offset, &d, state, clear, riid, out);
    }
    D3D12_RESOURCE_ALLOCATION_INFO *STDMETHODCALLTYPE GetResourceAllocationInfo2(D3D12_RESOURCE_ALLOCATION_INFO *ret, UINT mask, UINT count, const D3D12_RESOURCE_DESC1 *descs,
                                                                                 D3D12_RESOURCE_ALLOCATION_INFO1 *infos) override
    {
        std::vector<D3D12_RESOURCE_DESC> d(count);
        for (UINT i = 0; i < count; i++)
            d[i] = desc0(descs[i]);
        return GetResourceAllocationInfo1(ret, mask, count, d.data(), infos);
    }
    void STDMETHODCALLTYPE GetCopyableFootprints1(const D3D12_RESOURCE_DESC1 *desc, UINT first, UINT count, UINT64 base, D3D12_PLACED_SUBRESOURCE_FOOTPRINT *layouts,
                                                  UINT *rows, UINT64 *row_size, UINT64 *total) override
    {
        D3D12_RESOURCE_DESC d = desc0(*desc);
        GetCopyableFootprints(&d, first, count, base, layouts, rows, row_size, total);
    }

    /* D3D12_RESOURCE_DESC1 = D3D12_RESOURCE_DESC + SamplerFeedbackMipRegion (sampler feedback is off). */
    static D3D12_RESOURCE_DESC desc0(const D3D12_RESOURCE_DESC1 &d1)
    {
        D3D12_RESOURCE_DESC d;
        d.Dimension = d1.Dimension;
        d.Alignment = d1.Alignment;
        d.Width = d1.Width;
        d.Height = d1.Height;
        d.DepthOrArraySize = d1.DepthOrArraySize;
        d.MipLevels = d1.MipLevels;
        d.Format = d1.Format;
        d.SampleDesc = d1.SampleDesc;
        d.Layout = d1.Layout;
        d.Flags = d1.Flags;
        return d;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12Device) || riid == __uuidof(ID3D12Device1) ||
            riid == __uuidof(ID3D12Device2) || riid == __uuidof(ID3D12Device3) || riid == __uuidof(ID3D12Device4) || riid == __uuidof(ID3D12Device5) ||
            riid == __uuidof(ID3D12Device6) || riid == __uuidof(ID3D12Device7) || riid == __uuidof(ID3D12Device8) || riid == __uuidof(ID3D12Device9) ||
            riid == __uuidof(ID3D12Device10))
            return static_cast<ID3D12Device10 *>(this);
        if (riid == __uuidof(IM4DXDevice))
            return static_cast<IM4DXDevice *>(this);
        if (riid == __uuidof(IM4DXUpscaleDevice))
            return static_cast<IM4DXUpscaleDevice *>(this);
        if (riid == __uuidof(IM4DXUnixObject))
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    static uint32_t heap_kind(const D3D12_HEAP_PROPERTIES *heap)
    {
        D3D12_HEAP_TYPE ht = heap ? heap->Type : D3D12_HEAP_TYPE_DEFAULT;
        if (ht == D3D12_HEAP_TYPE_CUSTOM) {
            if (heap->CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_BACK)
                return M4DX_HEAP_READBACK;
            if (heap->CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE)
                return M4DX_HEAP_UPLOAD;
            return M4DX_HEAP_DEFAULT;
        }
        return ht == D3D12_HEAP_TYPE_UPLOAD ? M4DX_HEAP_UPLOAD : ht == D3D12_HEAP_TYPE_READBACK ? M4DX_HEAP_READBACK : M4DX_HEAP_DEFAULT;
    }
    static uint32_t texture_flags(D3D12_RESOURCE_FLAGS f)
    {
        uint32_t r = 0;
        if (f & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) r |= M4DX_TEXTURE_RENDER_TARGET;
        if (f & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) r |= M4DX_TEXTURE_DEPTH_STENCIL;
        if (f & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) r |= M4DX_TEXTURE_UNORDERED;
        if (f & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS) r |= M4DX_TEXTURE_SIMULTANEOUS;
        return r;
    }
    /* Fills the defaults D3D12 lets apps leave at 0 (full mip chain, 1 sample, array size 1). */
    static D3D12_RESOURCE_DESC normalized(D3D12_RESOURCE_DESC d)
    {
        if (!d.Alignment) /* GetDesc reports the placement alignment that applies */
            d.Alignment = d.SampleDesc.Count > 1 ? D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT : D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
        if (d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
            return d;
        if (!d.DepthOrArraySize)
            d.DepthOrArraySize = 1;
        if (!d.SampleDesc.Count)
            d.SampleDesc.Count = 1;
        if (!d.MipLevels) {
            UINT64 m = d.Width;
            if (d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE1D && d.Height > m) m = d.Height;
            if (d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D && d.DepthOrArraySize > m) m = d.DepthOrArraySize;
            while (m) { d.MipLevels++; m >>= 1; }
        }
        return d;
    }
    /* Heap properties the runtime accepts on a cache-coherent UMA device: no GPU upload heap (not
     * reported), and no L1 pool (UMA has only L0). */
    /* Whether the requested placement alignment is allowed: buffers take 0 or 64 KiB; textures
     * also 4 MiB, and the small alignments (4 KiB, 64 KiB for MSAA) only when the most-detailed
     * mip fits in 64 KiB (4 MiB for MSAA) and the texture isn't a render target or depth-stencil. */
    static bool alignment_ok(const D3D12_RESOURCE_DESC &d)
    {
        UINT64 a = d.Alignment;
        if (!a || a == D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT)
            return true;
        if (d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
            return false;
        bool msaa = d.SampleDesc.Count > 1;
        if (a == D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT)
            return true;
        if (a != (msaa ? D3D12_SMALL_MSAA_RESOURCE_PLACEMENT_ALIGNMENT : D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT))
            return false;
        TexelInfo ti = texel_info(d.Format);
        UINT64 b = ti.block ? ti.block : 1, w = (d.Width + b - 1) / b, h = (d.Height + b - 1) / b;
        UINT64 bytes = w * h * (ti.bytes ? ti.bytes : 4) * (msaa ? d.SampleDesc.Count : 1); /* one subresource */
        UINT64 limit = msaa ? D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT : D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
        return bytes <= limit && (msaa || !(d.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)));
    }
    static bool cpu_visible(const D3D12_HEAP_PROPERTIES &p)
    {
        if (p.Type == D3D12_HEAP_TYPE_CUSTOM)
            return p.CPUPageProperty != D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE;
        return p.Type != D3D12_HEAP_TYPE_DEFAULT;
    }
    static HRESULT validate_heap_properties(const D3D12_HEAP_PROPERTIES &p, D3D12_HEAP_FLAGS flags)
    {
        if ((flags & D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER) && cpu_visible(p))
            return E_INVALIDARG;
        if ((flags & D3D12_HEAP_FLAG_ALLOW_WRITE_WATCH) && !cpu_visible(p))
            return E_INVALIDARG; /* write watch tracks CPU writes: only CPU-visible heaps */
        if (p.Type == D3D12_HEAP_TYPE_CUSTOM) {
            if (p.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_UNKNOWN || p.MemoryPoolPreference != D3D12_MEMORY_POOL_L0)
                return E_INVALIDARG;
            return S_OK;
        }
        if (p.Type < D3D12_HEAP_TYPE_DEFAULT || p.Type > D3D12_HEAP_TYPE_READBACK)
            return E_INVALIDARG;
        if (p.CPUPageProperty != D3D12_CPU_PAGE_PROPERTY_UNKNOWN || p.MemoryPoolPreference != D3D12_MEMORY_POOL_UNKNOWN)
            return E_INVALIDARG;
        return S_OK;
    }
    /* Checks the D3D12 runtime makes before a resource reaches the driver (vkd3d-proton
     * test_create_committed_resource). heap_type is the D3D12 heap type the resource lives in. */
    static HRESULT validate_resource(const D3D12_HEAP_PROPERTIES &hp, D3D12_HEAP_FLAGS heap_flags, const D3D12_RESOURCE_DESC &d, D3D12_RESOURCE_STATES state,
                                     const D3D12_CLEAR_VALUE *clear)
    {
        D3D12_HEAP_TYPE heap_type = hp.Type;
        if (d.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && d.Layout == D3D12_TEXTURE_LAYOUT_ROW_MAJOR) {
            /* Row-major textures only exist for cross-adapter sharing: one 2D subresource in a
             * shared cross-adapter heap the CPU can't see. */
            if (d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d.MipLevels != 1 || d.DepthOrArraySize != 1 ||
                !(d.Flags & D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER) || !(heap_flags & D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER) || cpu_visible(hp))
                return E_INVALIDARG;
        }
        if (heap_type == (D3D12_HEAP_TYPE)5) /* GPU_UPLOAD: OPTIONS16.GPUUploadHeapSupported is reported as FALSE */
            return E_INVALIDARG;
        bool cpu = heap_type == D3D12_HEAP_TYPE_UPLOAD || heap_type == D3D12_HEAP_TYPE_READBACK;
        if (heap_type == D3D12_HEAP_TYPE_UPLOAD && (state & ~D3D12_RESOURCE_STATE_GENERIC_READ))
            return E_INVALIDARG;
        if (heap_type == D3D12_HEAP_TYPE_READBACK && state && state != D3D12_RESOURCE_STATE_COPY_DEST)
            return E_INVALIDARG;
        if (d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER) {
            if (clear || d.MipLevels != 1 || d.SampleDesc.Count != 1 || d.Height != 1 || d.DepthOrArraySize != 1)
                return E_INVALIDARG;
            if (d.Flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS)
                return E_INVALIDARG;
            if (cpu && (d.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)))
                return E_INVALIDARG;
        } else {
            if (cpu)
                return E_INVALIDARG;
            if (!d.SampleDesc.Count)
                return E_INVALIDARG;
            if ((state & D3D12_RESOURCE_STATE_RENDER_TARGET) && !(d.Flags & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET))
                return E_INVALIDARG;
            if (texel_info(d.Format).block > 1 && d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D)
                return E_INVALIDARG;
        }
        if (!alignment_ok(d))
            return E_INVALIDARG;
        /* A write state can't be combined with any other state. */
        const D3D12_RESOURCE_STATES write = D3D12_RESOURCE_STATE_RENDER_TARGET | D3D12_RESOURCE_STATE_UNORDERED_ACCESS | D3D12_RESOURCE_STATE_DEPTH_WRITE |
                                            D3D12_RESOURCE_STATE_STREAM_OUT | D3D12_RESOURCE_STATE_COPY_DEST | D3D12_RESOURCE_STATE_RESOLVE_DEST;
        if ((state & write) && (state & ~(state & write) || (state & write) & ((state & write) - 1)))
            return E_INVALIDARG;
        return S_OK;
    }
    /* Size and alignment of a resource (planar video: both plane textures, plane 1 after plane 0). */
    bool allocation_info(const D3D12_RESOURCE_DESC &d, m4dx_allocation_info_params *p, UINT64 *plane1_offset = nullptr)
    {
        if (video_planar(d.Format) && d.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER) {
            m4dx_allocation_info_params p1 = {};
            if (!allocation_info(video_plane_desc(d, 0), p) || !allocation_info(video_plane_desc(d, 1), &p1))
                return false;
            UINT64 off = (p->size + p1.alignment - 1) / p1.alignment * p1.alignment;
            if (plane1_offset)
                *plane1_offset = off;
            p->size = off + p1.size;
            if (p1.alignment > p->alignment)
                p->alignment = p1.alignment;
            return true;
        }
        *p = {};
        p->device = device_;
        p->dimension = d.Dimension;
        p->dxgi_format = d.Format;
        p->width = d.Width;
        p->height = d.Height;
        p->depth_or_array = d.DepthOrArraySize;
        p->mip_levels = d.MipLevels;
        p->sample_count = d.SampleDesc.Count;
        p->flags = texture_flags(d.Flags);
        p->heap = M4DX_HEAP_DEFAULT;
        return !call(M4DX_CALL_ALLOCATION_INFO, p);
    }
    HRESULT create_resource(uint32_t kind, Heap *heap, UINT64 offset, const D3D12_RESOURCE_DESC &in, Resource **out)
    {
        D3D12_RESOURCE_DESC desc = normalized(in);
        if (desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER) {
            UINT64 m = desc.Width;
            if (desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE1D && desc.Height > m) m = desc.Height;
            if (desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D && desc.DepthOrArraySize > m) m = desc.DepthOrArraySize;
            (void)m; /* more mips than the size allows is accepted (the unix side clamps) */
            if (!desc.Width || !desc.Height)
                return E_INVALIDARG;
        }
        if (desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER) {
            m4dx_buffer_create_params b = {};
            b.device = device_;
            b.size = desc.Width;
            b.heap = kind;
            b.placed_heap = heap ? heap->handle() : 0;
            b.heap_offset = offset;
            if (call(M4DX_CALL_BUFFER_CREATE, &b))
                return E_OUTOFMEMORY;
            *out = new Resource(this, b, desc);
        } else {
            if (desc.Dimension < D3D12_RESOURCE_DIMENSION_TEXTURE1D || desc.Dimension > D3D12_RESOURCE_DIMENSION_TEXTURE3D)
                return E_INVALIDARG;
            if (video_planar(desc.Format)) {
                /* 4:2:0 planar video: 2D, one mip, even size, no MSAA (test_planar_video_formats). */
                if (desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.MipLevels != 1 || desc.SampleDesc.Count != 1 ||
                    (desc.Width & 1) || (desc.Height & 1))
                    return E_INVALIDARG;
                UINT64 plane1_offset = 0;
                if (heap) {
                    m4dx_allocation_info_params a;
                    if (!allocation_info(desc, &a, &plane1_offset))
                        return E_INVALIDARG;
                }
                Resource *r0 = nullptr, *r1 = nullptr;
                HRESULT hr = create_resource(kind, heap, offset, video_plane_desc(desc, 0), &r0);
                if (SUCCEEDED(hr))
                    hr = create_resource(kind, heap, offset + plane1_offset, video_plane_desc(desc, 1), &r1);
                if (FAILED(hr)) {
                    if (r0) r0->Release();
                    return hr;
                }
                /* Take the plane textures over from the two temporary resources. */
                *out = new Resource(this, r0->take_texture(), desc);
                (*out)->set_plane1(r1->take_texture());
                if (r0->is_cpu_texture())
                    (*out)->set_cpu_texture();
                r0->Release();
                r1->Release();
                if (heap)
                    (*out)->set_heap(heap);
                return S_OK;
            }
            m4dx_texture_create_params p = {};
            p.device = device_;
            p.width = (uint32_t)desc.Width;
            p.height = desc.Height;
            p.dxgi_format = desc.Format;
            p.mip_levels = desc.MipLevels;
            p.array_size = desc.DepthOrArraySize;
            p.dimension = desc.Dimension;
            p.sample_count = desc.SampleDesc.Count;
            p.flags = texture_flags(desc.Flags);
            if (kind != M4DX_HEAP_DEFAULT && !heap)
                p.flags |= M4DX_TEXTURE_CPU_ACCESS;
            p.heap = heap ? heap->handle() : 0;
            p.heap_offset = offset;
            if (call(M4DX_CALL_TEXTURE_CREATE, &p)) {
                M4DX_LOG("texture creation failed: dim %d %ux%ux%u fmt %d mips %u samples %u", (int)desc.Dimension, p.width, p.height,
                         p.array_size, (int)desc.Format, p.mip_levels, p.sample_count);
                return E_INVALIDARG;
            }
            *out = new Resource(this, p.texture, desc);
            if (p.flags & M4DX_TEXTURE_CPU_ACCESS)
                (*out)->set_cpu_texture();
        }
        if (heap)
            (*out)->set_heap(heap);
        return S_OK;
    }
    /* Buffer SRV/UAV in MSC's format: GPU address + length; typed views and UAV counters add a
     * texture-buffer view (textureViewID) whose element padding goes in metadata bits 32+. */
    void buffer_descriptor(GpuDescriptor *e, Resource *r, DXGI_FORMAT fmt, UINT64 first, UINT n, UINT stride, bool raw, bool writable = false,
                           Resource *counter = nullptr, UINT64 counter_offset = 0)
    {
        bool typed = fmt != DXGI_FORMAT_UNKNOWN && !raw;
        UINT elem = raw ? 4 : typed ? texel_info(fmt).bytes : stride;
        uint64_t offset = first * elem, size = (uint64_t)n * elem;
        uint64_t id = 0;
        uint32_t pad = 0;
        uint64_t va = r->GetGPUVirtualAddress() + offset;
        if (typed) {
            /* Metal places texture-buffer views on 16-byte boundaries, so an unaligned first element
             * gets a view from the aligned address below plus an element pad. MSC 4.0b3 ignores the
             * pad in the descriptor; the DXIL typed-pad rewrite (m4dx_typed_pad.cpp) reads it from the
             * low 4 bits of the byte size through a raw alias of this descriptor (raw GetDimensions).
             * MSC bounds typed views by the texture view, so the size field is free for this; reads
             * of a typed view as raw (undefined in D3D12) see the size rounded up to 16 bytes. */
            if (shared_typed_view(e, r, fmt, first, n, elem, writable))
                return;
            if (!r->buffer_view(offset, n, fmt, writable, &id, &pad)) {
                /* No Metal texture-buffer format (R32G32B32_*): typed loads can't work, but keep the
                 * address and exact byte size, so the descriptor read as raw or structured (undefined
                 * in D3D12, but native and D3DMetal give the view's bytes:
                 * vkd3d-proton test_undefined_typed_read_structured_raw) still sees the view.
                 * With shared views bit 31 marks the shared form: keep a >= 2 GiB size below it. */
                if (typed_bounds_)
                    size = std::min<uint64_t>(size, 0x7ffffffcull);
                *e = { va, 0, size & 0xffffffffu };
                return;
            }
            /* How often apps hit this: total and unaligned typed views, logged at powers of two. */
            static std::atomic<uint32_t> views{0}, unaligned{0};
            uint32_t v = views.fetch_add(1) + 1, u = unaligned.load();
            if (pad)
                u = unaligned.fetch_add(1) + 1;
            bool no_pad = u && !typed_pad_;
            if (((v & (v - 1)) == 0 && v >= 64) || (no_pad && u == 1 && pad))
                M4DX_LOG("typed buffer views: %u created, %u at an unaligned element%s", v, u,
                         no_pad ? ": WARNING: no DXIL typed-pad rewrite (libdxilconv missing or old, "
                                  "or the rewrite turned off): these views read wrong data" : "");
            /* With shared views bit 31 marks the shared form, so an exact view's size (>= 2 GiB)
             * is clamped below it; only the pad and raw reads (undefined behaviour) look at it. */
            if (typed_bounds_)
                size = std::min<uint64_t>(size, 0x7ffffff0ull);
            if (pad < 16)
                size = ((size + 15) & ~15ull) | pad;
            else
                M4DX_STUB("typed buffer view pad over 15 elements (reads from the aligned start)");
        } else if (counter) {
            if (!counter->buffer_view(counter_offset, 1, DXGI_FORMAT_R32_UINT, true, &id, &pad))
                return;
        }
        *e = { va, id, (size & 0xffffffffu) | ((uint64_t)(pad & 0xff) << 32) | ((uint64_t)typed << 63) };
    }
    /* A buffer with many typed views (vkd3d-proton test_typed_buffers_many_objects writes 13.5 M
     * descriptors of one buffer; a Metal view each took 110 s): small views past the first
     * kExactTypedViews share a view per 16384-element window, running up to 65535 elements past
     * the window. The size field then holds bit 31, the element offset in the view (bits 16-30)
     * and the element count (bits 0-15); the DXIL rewrite (M4DX_REWRITE_TYPED_BOUNDS) adds the
     * offset and bounds the index by the count, as MSC bounds typed accesses by the view's width.
     * Only when the loaded dxilconv has that rewrite (M4DX_DEVICE_TYPED_BOUNDS). */
    bool shared_typed_view(GpuDescriptor *e, Resource *r, DXGI_FORMAT fmt, UINT64 first, UINT n, UINT elem, bool writable)
    {
        constexpr size_t kExactTypedViews = 1024;
        constexpr uint64_t kWindow = 16384, kMaxCount = 0xffff;
        if (!typed_bounds_ || n > kMaxCount || !elem || r->buffer_view_count() < kExactTypedViews)
            return false;
        uint64_t total = r->desc().Width / elem;
        if (first + n > total)
            return false;
        uint64_t base = first & ~(kWindow - 1);
        uint64_t width = std::min<uint64_t>(kWindow + kMaxCount, total - base);
        uint64_t id = 0;
        uint32_t pad = 0;
        if (!r->buffer_view(base * elem, (uint32_t)width, fmt, writable, &id, &pad) || pad)
            return false;
        uint64_t size = 0x80000000ull | (first - base) << 16 | n;
        *e = { r->GetGPUVirtualAddress() + first * elem, id, size | ((uint64_t)1 << 63) };
        return true;
    }
    /* A TEXTURE2DARRAY view of one slice that gets both forms (ViewHeaps). */
    bool one_slice_array(const Resource *r, uint32_t view_type, uint32_t first_slice, uint32_t slices) const
    {
        if (!array_twins_ || view_type != M4DX_VIEW_2D_ARRAY)
            return false;
        uint32_t layers = const_cast<Resource *>(r)->desc().DepthOrArraySize;
        return slices == 1 || (layers && first_slice == layers - 1);
    }
    /* Puts the array form of the view in `e` into its gpu_va. */
    static void array_twin(GpuDescriptor *e, Resource *r, uint32_t fmt, uint32_t first_mip, uint32_t mips, uint32_t first_slice, uint32_t slices, float min_lod, uint32_t swizzle,
                           uint32_t plane, uint32_t uav)
    {
        GpuDescriptor a;
        texture_descriptor(&a, r, fmt, first_mip, mips, first_slice, slices, M4DX_VIEW_2D_ARRAY, min_lod, swizzle, plane, uav);
        if (e->texture_view_id && a.texture_view_id)
            e->gpu_va = a.texture_view_id | kTwinTag;
    }
    static void texture_descriptor(GpuDescriptor *e, Resource *r, uint32_t fmt, uint32_t first_mip, uint32_t mips, uint32_t first_slice, uint32_t slices, uint32_t view_type, float min_lod,
                                   uint32_t swizzle = 0, uint32_t plane = 0, uint32_t uav = 0)
    {
        /* ResourceMinLODClamp: D3D keeps 8 fractional bits (rounded: vkd3d-proton test_view_min_lod). Past the
         * view's last mip every read returns 0: a null descriptor. Otherwise the clamp goes in relative to the
         * view's first mip (Metal LODs are), for MSC's implicit-LOD sampling and the DXIL rewrite
         * (dxilconv::rw::MIN_LOD: SampleLevel and Load). */
        float rel = 0.0f;
        if (min_lod > 0.0f) {
            float q = std::floor(min_lod * 256.0f + 0.5f) / 256.0f;
            const D3D12_RESOURCE_DESC &rd = r->desc();
            uint32_t total = rd.MipLevels;
            if (!total) {
                uint64_t m = std::max<uint64_t>({ rd.Width, rd.Height, rd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? rd.DepthOrArraySize : 1u });
                for (total = 1; m > 1; m >>= 1)
                    total++;
            }
            uint32_t count = mips ? mips : (total > first_mip ? total - first_mip : 1);
            if (q > (float)(first_mip + count - 1)) {
                *e = {};
                return;
            }
            rel = std::max(0.0f, q - (float)first_mip);
        }
        uint64_t id = r->view_id(fmt, first_mip, mips, first_slice, slices, view_type, swizzle, plane, uav);
        uint32_t lod;
        std::memcpy(&lod, &rel, 4);
        *e = { 0, id, lod };
    }

    uint64_t device_;
    uint64_t timestamp_frequency_;
    bool typed_bounds_ = false;
    /* Shaders get the DXIL typed-pad rewrite (M4DX_DEVICE_TYPED_PAD); without it, views at an
     * unaligned element read from the aligned address below. */
    bool typed_pad_ = false;
    /* Custom sampler border colours (opt-in, M4DX_CUSTOM_BORDER=1, decided by the unix side): twin
     * samplers, sampler-heap shadow entries and SRV swizzle records. Off: as without the feature. */
    bool custom_border_;
    /* One-slice array views also have a 2D form (ViewHeaps). */
    bool array_twins_;
    ViewHeaps view_heaps_;
    struct Sampler { D3D12_SAMPLER_DESC desc; uint64_t handle, id; };
    std::vector<Sampler> samplers_;
    SRWLOCK sampler_lock_ = SRWLOCK_INIT;
    /* Custom border colours (custom_border): by colour and white twin, and their upload buffers. */
    static constexpr size_t kBorderChunk = 4096;
    std::map<std::array<uint32_t, 6>, BorderInfo *> borders_;
    std::vector<uint64_t> border_buffers_;
    uint64_t border_cpu_ = 0, border_gpu_ = 0;
    size_t border_used_ = 0;
    /* Swizzle records (swizzle_va), built on first use. */
    uint64_t swizzle_buffer_ = 0, swizzle_gpu_ = 0;
    SRWLOCK swizzle_lock_ = SRWLOCK_INIT;
};

static void device_removed(Device *dev, HRESULT reason)
{
    if (SUCCEEDED(dev->removed_reason_))
        dev->removed_reason_ = reason;
}

CommandQueue::CommandQueue(Device *dev, uint64_t h, const D3D12_COMMAND_QUEUE_DESC &d) : device_(dev), queue_(h), desc_(d)
{
    if (!desc_.NodeMask)
        desc_.NodeMask = 1;
}
CommandQueue::~CommandQueue()
{
    release_handle(queue_);
}

static void device_addref(Device *d) { d->AddRef(); }
static uint64_t device_unix(Device *d) { return d->UnixHandle(); }
static uint64_t device_timestamp_frequency(Device *d) { return d->timestamp_frequency(); }
static void device_release(Device *d) { d->Release(); }

/* GetDevice hands out a new reference. */
#define M4DX_GETDEVICE(Class) \
    HRESULT STDMETHODCALLTYPE Class::GetDevice(REFIID riid, void **out) { return device_->QueryInterface(riid, out); }
M4DX_GETDEVICE(DescriptorHeap)
M4DX_GETDEVICE(PipelineLibrary)

static const char kPipelineLibraryMagic[8] = { 'M', '4', 'D', 'X', 'P', 'L', 'B', '1' };

bool PipelineLibrary::deserialize(const uint8_t *p, size_t n)
{
    auto take = [&](void *dst, size_t k) {
        if (n < k)
            return false;
        std::memcpy(dst, p, k);
        p += k;
        n -= k;
        return true;
    };
    char magic[8];
    uint32_t count;
    if (!take(magic, 8) || std::memcmp(magic, kPipelineLibraryMagic, 8) || !take(&count, 4))
        return false;
    for (uint32_t i = 0; i < count; i++) {
        uint64_t hash;
        uint32_t len;
        if (!take(&hash, 8) || !take(&len, 4) || len > n / sizeof(WCHAR))
            return false;
        std::wstring name(len, L'\0');
        take(name.data(), len * sizeof(WCHAR));
        entries_[name] = { hash, nullptr };
    }
    return n == 0;
}

SIZE_T STDMETHODCALLTYPE PipelineLibrary::GetSerializedSize()
{
    AcquireSRWLockShared(&lock_);
    SIZE_T n = 8 + 4;
    for (auto &e : entries_)
        n += 8 + 4 + e.first.size() * sizeof(WCHAR);
    ReleaseSRWLockShared(&lock_);
    return n;
}

HRESULT STDMETHODCALLTYPE PipelineLibrary::Serialize(void *data, SIZE_T size)
{
    if (!data || size < GetSerializedSize())
        return E_INVALIDARG;
    auto *p = static_cast<uint8_t *>(data);
    auto put = [&](const void *src, size_t k) { std::memcpy(p, src, k); p += k; };
    AcquireSRWLockShared(&lock_);
    uint32_t count = (uint32_t)entries_.size();
    put(kPipelineLibraryMagic, 8);
    put(&count, 4);
    for (auto &e : entries_) {
        uint32_t len = (uint32_t)e.first.size();
        put(&e.second.hash, 8);
        put(&len, 4);
        put(e.first.data(), len * sizeof(WCHAR));
    }
    ReleaseSRWLockShared(&lock_);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE PipelineLibrary::StorePipeline(const WCHAR *name, ID3D12PipelineState *pso)
{
    if (!name || !pso)
        return E_INVALIDARG;
    auto *ps = static_cast<PipelineState *>(pso);
    AcquireSRWLockExclusive(&lock_);
    bool added = entries_.emplace(name, Entry{ ps->desc_hash(), ps }).second;
    ReleaseSRWLockExclusive(&lock_);
    if (!added)
        return E_INVALIDARG; /* the name is taken */
    ps->library_hold();
    return S_OK;
}

/* create(riid, out): the device's Create*PipelineState for the caller's description. */
template <class Create>
HRESULT PipelineLibrary::load(const WCHAR *name, REFIID riid, void **out, Create create)
{
    if (out)
        *out = nullptr;
    if (!name || !out)
        return E_INVALIDARG;
    uint64_t hash = 0;
    t_pso_hash_only = &hash;
    HRESULT hr = create(__uuidof(ID3D12PipelineState), nullptr);
    t_pso_hash_only = nullptr;
    if (hr != S_FALSE)
        return E_INVALIDARG; /* an invalid description */
    AcquireSRWLockExclusive(&lock_);
    auto it = entries_.find(name);
    if (it == entries_.end() || it->second.hash != hash) {
        ReleaseSRWLockExclusive(&lock_);
        return E_INVALIDARG; /* not stored, or stored with another description */
    }
    if (!it->second.pso) {
        ID3D12PipelineState *fresh = nullptr;
        hr = create(__uuidof(ID3D12PipelineState), reinterpret_cast<void **>(&fresh));
        if (FAILED(hr) || !fresh) {
            ReleaseSRWLockExclusive(&lock_);
            return FAILED(hr) ? hr : E_FAIL;
        }
        it->second.pso = static_cast<PipelineState *>(fresh);
        it->second.pso->library_hold();
        hr = it->second.pso->QueryInterface(riid, out);
        fresh->Release();
    } else {
        hr = it->second.pso->QueryInterface(riid, out);
    }
    ReleaseSRWLockExclusive(&lock_);
    return hr;
}

HRESULT STDMETHODCALLTYPE PipelineLibrary::LoadGraphicsPipeline(const WCHAR *name, const D3D12_GRAPHICS_PIPELINE_STATE_DESC *desc, REFIID riid, void **out)
{
    if (!desc) {
        if (out)
            *out = nullptr;
        return E_INVALIDARG;
    }
    return load(name, riid, out, [&](REFIID r, void **o) { return device_->CreateGraphicsPipelineState(desc, r, o); });
}

HRESULT STDMETHODCALLTYPE PipelineLibrary::LoadComputePipeline(const WCHAR *name, const D3D12_COMPUTE_PIPELINE_STATE_DESC *desc, REFIID riid, void **out)
{
    if (!desc) {
        if (out)
            *out = nullptr;
        return E_INVALIDARG;
    }
    return load(name, riid, out, [&](REFIID r, void **o) { return device_->CreateComputePipelineState(desc, r, o); });
}

HRESULT STDMETHODCALLTYPE PipelineLibrary::LoadPipeline(const WCHAR *name, const D3D12_PIPELINE_STATE_STREAM_DESC *desc, REFIID riid, void **out)
{
    if (!desc) {
        if (out)
            *out = nullptr;
        return E_INVALIDARG;
    }
    return load(name, riid, out, [&](REFIID r, void **o) { return device_->CreatePipelineState(desc, r, o); });
}
M4DX_GETDEVICE(Resource)
M4DX_GETDEVICE(Fence)
M4DX_GETDEVICE(CommandAllocator)
M4DX_GETDEVICE(CommandList)
M4DX_GETDEVICE(CommandQueue)
M4DX_GETDEVICE(RootSignature)
M4DX_GETDEVICE(PipelineState)
M4DX_GETDEVICE(Heap)
M4DX_GETDEVICE(QueryHeap)
M4DX_GETDEVICE(CommandSignature)

} // namespace m4dx_d3d12_impl
using namespace m4dx_d3d12_impl;

/* ---------------------------------------------------------------- exports */

extern "C" HRESULT WINAPI D3D12CreateDevice(IUnknown *adapter, D3D_FEATURE_LEVEL min_level, REFIID riid, void **out)
{
    (void)adapter;
    if (min_level > D3D_FEATURE_LEVEL_12_0 || min_level < D3D_FEATURE_LEVEL_11_0)
        return E_INVALIDARG;
    if (!build_handshake())
        return E_FAIL;
    m4dx_device_create_params p = {};
    if (call(M4DX_CALL_DEVICE_CREATE, &p) || !p.metal4) {
        M4DX_LOG("D3D12CreateDevice: no Metal 4 device");
        return E_FAIL;
    }
    auto *dev = new Device(p);
    if (!out) {
        dev->Release();
        return S_FALSE;
    }
    return return_interface(dev, riid, out);
}

extern "C" HRESULT WINAPI D3D12GetDebugInterface(REFIID, void **out)
{
    if (out)
        *out = nullptr;
    return E_NOINTERFACE;
}

extern "C" HRESULT WINAPI D3D12EnableExperimentalFeatures(UINT, const IID *, void *, UINT *) { return E_NOINTERFACE; }

/* Agility SDK entry point (ID3D12SDKConfiguration, ID3D12DeviceFactory...): not provided; apps fall back
 * to D3D12CreateDevice. */
extern "C" HRESULT WINAPI D3D12GetInterface(REFCLSID, REFIID, void **out)
{
    if (out)
        *out = nullptr;
    return E_NOINTERFACE;
}

namespace {

/* ID3D12RootSignatureDeserializer + ID3D12VersionedRootSignatureDeserializer over our RTS0 parser. */
class RootSigDeserializer final : public ID3D12RootSignatureDeserializer, public ID3D12VersionedRootSignatureDeserializer {
public:
    RootSigDeserializer(RootSignatureData d, bool versioned) : data_(std::move(d)), versioned_(versioned)
    {
        data_.relink();
        /* 1.0 copy: same parameters, ranges without flags. */
        ranges0_.resize(data_.params.size());
        params0_.resize(data_.params.size());
        for (size_t i = 0; i < data_.params.size(); i++) {
            const auto &p = data_.params[i];
            auto &q = params0_[i];
            q.ParameterType = p.ParameterType;
            q.ShaderVisibility = p.ShaderVisibility;
            if (p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE) {
                for (const auto &r : data_.ranges[i])
                    ranges0_[i].push_back({ r.RangeType, r.NumDescriptors, r.BaseShaderRegister, r.RegisterSpace, r.OffsetInDescriptorsFromTableStart });
            } else if (p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS) {
                q.Constants = p.Constants;
            } else {
                q.Descriptor = { p.Descriptor.ShaderRegister, p.Descriptor.RegisterSpace };
            }
        }
        for (size_t i = 0; i < params0_.size(); i++)
            if (params0_[i].ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
                params0_[i].DescriptorTable = { (UINT)ranges0_[i].size(), ranges0_[i].data() };
        desc0_ = { (UINT)params0_.size(), params0_.data(), (UINT)data_.samplers.size(), data_.samplers.data(), data_.flags };
        v10_.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
        v10_.Desc_1_0 = desc0_;
        v11_.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
        v11_.Desc_1_1 = { (UINT)data_.params.size(), data_.params.data(), (UINT)data_.samplers.size(), data_.samplers.data(), data_.flags };
        /* 1.2: the 1.1 parameters, samplers with their flags. */
        for (size_t i = 0; i < data_.samplers.size(); i++)
            samplers1_.push_back({ data_.samplers[i], i < data_.sampler_flags.size() ? data_.sampler_flags[i] : 0 });
        v12_.Version = kRootSignatureVersion12;
        RootSignatureDesc2 d2 = { (UINT)data_.params.size(), data_.params.data(), (UINT)samplers1_.size(), samplers1_.data(), data_.flags };
        std::memcpy(&v12_.Desc_1_1, &d2, sizeof(d2));
    }
    virtual ~RootSigDeserializer() = default;

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override
    {
        if (!out)
            return E_POINTER;
        /* Windows: each deserializer answers only for its own interface (not even IUnknown). */
        if (!versioned_ && riid == __uuidof(ID3D12RootSignatureDeserializer))
            *out = static_cast<ID3D12RootSignatureDeserializer *>(this);
        else if (versioned_ && riid == __uuidof(ID3D12VersionedRootSignatureDeserializer))
            *out = static_cast<ID3D12VersionedRootSignatureDeserializer *>(this);
        else {
            *out = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs_); }
    ULONG STDMETHODCALLTYPE Release() override
    {
        ULONG r = InterlockedDecrement(&refs_);
        if (!r)
            delete this;
        return r;
    }
    const D3D12_ROOT_SIGNATURE_DESC *STDMETHODCALLTYPE GetRootSignatureDesc() override { return &desc0_; }
    HRESULT STDMETHODCALLTYPE GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION v, const D3D12_VERSIONED_ROOT_SIGNATURE_DESC **out) override
    {
        if (!out)
            return E_INVALIDARG;
        if (v == D3D_ROOT_SIGNATURE_VERSION_1_0)
            *out = &v10_;
        else if (v == D3D_ROOT_SIGNATURE_VERSION_1_1)
            *out = &v11_;
        else if (v == kRootSignatureVersion12)
            *out = &v12_;
        else
            return E_INVALIDARG;
        return S_OK;
    }
    const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *STDMETHODCALLTYPE GetUnconvertedRootSignatureDesc() override
    {
        return data_.version == D3D_ROOT_SIGNATURE_VERSION_1_0 ? &v10_ : data_.version == kRootSignatureVersion12 ? &v12_ : &v11_;
    }

private:
    LONG refs_ = 1;
    RootSignatureData data_;
    bool versioned_;
    std::vector<D3D12_ROOT_PARAMETER> params0_;
    std::vector<std::vector<D3D12_DESCRIPTOR_RANGE>> ranges0_;
    D3D12_ROOT_SIGNATURE_DESC desc0_ = {};
    std::vector<StaticSamplerDesc1> samplers1_;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC v10_ = {}, v11_ = {}, v12_ = {};
};

HRESULT create_deserializer(const void *data, SIZE_T size, bool versioned, REFIID riid, void **out)
{
    if (!out)
        return E_INVALIDARG;
    *out = nullptr;
    RootSignatureData d;
    if (!data || !parse_root_signature(data, size, d))
        return E_INVALIDARG;
    auto *obj = new RootSigDeserializer(std::move(d), versioned);
    HRESULT hr = obj->QueryInterface(riid, out);
    static_cast<ID3D12RootSignatureDeserializer *>(obj)->Release();
    return hr;
}

} // namespace

extern "C" HRESULT WINAPI D3D12CreateRootSignatureDeserializer(const void *data, SIZE_T size, REFIID riid, void **out)
{
    return create_deserializer(data, size, false, riid, out);
}

extern "C" HRESULT WINAPI D3D12CreateVersionedRootSignatureDeserializer(const void *data, SIZE_T size, REFIID riid, void **out)
{
    return create_deserializer(data, size, true, riid, out);
}

static HRESULT serialize_out(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC &d, ID3DBlob **blob, ID3DBlob **err)
{
    if (err)
        *err = nullptr;
    if (!blob)
        return E_INVALIDARG;
    std::vector<uint8_t> bytes;
    if (!serialize_root_signature(d, bytes)) {
        *blob = nullptr;
        return E_INVALIDARG;
    }
    *blob = new Blob(std::move(bytes));
    return S_OK;
}

extern "C" HRESULT WINAPI D3D12SerializeRootSignature(const D3D12_ROOT_SIGNATURE_DESC *desc, D3D_ROOT_SIGNATURE_VERSION version, ID3DBlob **blob, ID3DBlob **err)
{
    if (!desc || version != D3D_ROOT_SIGNATURE_VERSION_1_0)
        return E_INVALIDARG;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC d = {};
    d.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
    d.Desc_1_0 = *desc;
    return serialize_out(d, blob, err);
}

extern "C" HRESULT WINAPI D3D12SerializeVersionedRootSignature(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *desc, ID3DBlob **blob, ID3DBlob **err)
{
    if (!desc)
        return E_INVALIDARG;
    return serialize_out(*desc, blob, err);
}
