/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * d3d12.dll, P1 scope: device, queue, allocator, graphics command list (clear + barriers),
 * RTV descriptor heaps, committed render-target textures, fences.
 * Command lists record into a byte stream (include/m4dx/unixcalls.h) that crosses to the
 * unix side once per ExecuteCommandLists.
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <d3dcommon.h>
#include <cctype>
#include <cstring>
#include <new>
#include <vector>

#include "com.h"
#include "m4dx_private.h"
#include "rootsig.h"
#include "stubs_d3d12.h"

using namespace m4dx;

namespace {

class Device;

/* ---------------------------------------------------------------- descriptors */

/* CPU-side descriptor. RTV/DSV heaps hold these; D3D12_CPU_DESCRIPTOR_HANDLE.ptr points at one. */
struct Descriptor {
    uint64_t texture;   /* unix handle; borrowed from the resource */
    uint32_t format;    /* DXGI_FORMAT of the view */
    uint32_t mip;
    uint32_t slice;
    uint32_t type;      /* 0 empty, 1 RTV */
};

class DescriptorHeap final : public ComObject<Stub_ID3D12DescriptorHeap> {
public:
    DescriptorHeap(Device *dev, const D3D12_DESCRIPTOR_HEAP_DESC &d) : device_(dev), desc_(d), entries_(d.NumDescriptors) {}

    D3D12_DESCRIPTOR_HEAP_DESC *STDMETHODCALLTYPE GetDesc(D3D12_DESCRIPTOR_HEAP_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_CPU_DESCRIPTOR_HANDLE *STDMETHODCALLTYPE GetCPUDescriptorHandleForHeapStart(D3D12_CPU_DESCRIPTOR_HANDLE *ret) override
    {
        ret->ptr = (SIZE_T)entries_.data();
        return ret;
    }
    D3D12_GPU_DESCRIPTOR_HANDLE *STDMETHODCALLTYPE GetGPUDescriptorHandleForHeapStart(D3D12_GPU_DESCRIPTOR_HANDLE *ret) override
    {
        M4DX_STUB("shader-visible descriptor heaps (P2)");
        ret->ptr = 0;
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
    Device *device_;
    D3D12_DESCRIPTOR_HEAP_DESC desc_;
    std::vector<Descriptor> entries_;
};

/* ---------------------------------------------------------------- resources */

class Resource final : public ComObject<Stub_ID3D12Resource>, public IM4DXUnixObject {
public:
    /* Texture (handle is a unix texture). */
    Resource(Device *dev, uint64_t texture, const D3D12_RESOURCE_DESC &desc) : device_(dev), texture_(texture), desc_(desc) {}
    /* Buffer (handle is a unix buffer). */
    Resource(Device *dev, const m4dx_buffer_create_params &b, const D3D12_RESOURCE_DESC &desc)
        : device_(dev), texture_(b.buffer), desc_(desc), gpu_va_(b.gpu_va), cpu_(b.cpu_ptr) {}
    ~Resource() override { release_handle(texture_); }

    HRESULT STDMETHODCALLTYPE Map(UINT sub, const D3D12_RANGE *, void **data) override
    {
        if (!cpu_) {
            M4DX_LOG("Map on a resource without CPU access");
            return E_INVALIDARG;
        }
        if (data)
            *data = reinterpret_cast<void *>(cpu_);
        return S_OK;
    }
    void STDMETHODCALLTYPE Unmap(UINT, const D3D12_RANGE *) override {}

    /* IUnknown appears twice (two bases); forward both to ComObject. */
    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }

    D3D12_RESOURCE_DESC *STDMETHODCALLTYPE GetDesc(D3D12_RESOURCE_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_GPU_VIRTUAL_ADDRESS STDMETHODCALLTYPE GetGPUVirtualAddress() override { return gpu_va_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return texture_; }

    uint64_t texture() const { return texture_; }
    const D3D12_RESOURCE_DESC &desc() const { return desc_; }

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
    Device *device_;
    uint64_t texture_;
    D3D12_RESOURCE_DESC desc_;
    uint64_t gpu_va_ = 0;
    uint64_t cpu_ = 0;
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
    RootSignature(Device *dev, uint64_t h, RootSignatureData data) : device_(dev), handle_(h), data_(std::move(data)) { data_.relink(); }
    ~RootSignature() override { release_handle(handle_); }
    uint64_t handle() const { return handle_; }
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
    Device *device_;
    uint64_t handle_;
    RootSignatureData data_;
};

class PipelineState final : public ComObject<Stub_ID3D12PipelineState> {
public:
    PipelineState(Device *dev, uint64_t h) : device_(dev), handle_(h) {}
    ~PipelineState() override { release_handle(handle_); }
    uint64_t handle() const { return handle_; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12PipelineState))
            return static_cast<ID3D12PipelineState *>(this);
        return nullptr;
    }

private:
    Device *device_;
    uint64_t handle_;
};

/* ---------------------------------------------------------------- fence */

class Fence final : public ComObject<Stub_ID3D12Fence>, public IM4DXUnixObject {
public:
    Fence(Device *dev, uint64_t h) : device_(dev), fence_(h) {}
    ~Fence() override { release_handle(fence_); }

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return fence_; }

    UINT64 STDMETHODCALLTYPE GetCompletedValue() override
    {
        m4dx_fence_get_params p = { fence_, 0 };
        call(M4DX_CALL_FENCE_GET, &p);
        return p.value;
    }
    HRESULT STDMETHODCALLTYPE Signal(UINT64 value) override
    {
        m4dx_queue_fence_params p = { 0, fence_, value };
        return call(M4DX_CALL_QUEUE_SIGNAL, &p) ? E_FAIL : S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetEventOnCompletion(UINT64 value, HANDLE event) override
    {
        if (!event) {
            m4dx_fence_wait_params p = { fence_, value, 0xffffffffu, 0 };
            call(M4DX_CALL_FENCE_WAIT, &p);
            return S_OK;
        }
        if (GetCompletedValue() >= value) {
            SetEvent(event);
            return S_OK;
        }
        /* A waiter thread blocks in the unix side, then signals the Win32 event. */
        struct Waiter { uint64_t fence; UINT64 value; HANDLE event; };
        auto *w = new Waiter{ fence_, value, nullptr };
        DuplicateHandle(GetCurrentProcess(), event, GetCurrentProcess(), &w->event, 0, FALSE, DUPLICATE_SAME_ACCESS);
        AddRef();
        struct Ctx { Waiter *w; Fence *self; };
        auto *ctx = new Ctx{ w, this };
        HANDLE t = CreateThread(nullptr, 0, [](LPVOID arg) -> DWORD {
            auto *c = static_cast<Ctx *>(arg);
            m4dx_fence_wait_params p = { c->w->fence, c->w->value, 0xffffffffu, 0 };
            call(M4DX_CALL_FENCE_WAIT, &p);
            SetEvent(c->w->event);
            CloseHandle(c->w->event);
            c->self->Release();
            delete c->w;
            delete c;
            return 0;
        }, ctx, 0, nullptr);
        if (t)
            CloseHandle(t);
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
    Device *device_;
    uint64_t fence_;
};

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

class CommandAllocator final : public ComObject<Stub_ID3D12CommandAllocator> {
public:
    CommandAllocator(Device *dev, D3D12_COMMAND_LIST_TYPE t) : device_(dev), type_(t) {}
    HRESULT STDMETHODCALLTYPE Reset() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override;

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12DeviceChild) ||
            riid == __uuidof(ID3D12Pageable) || riid == __uuidof(ID3D12CommandAllocator))
            return static_cast<ID3D12CommandAllocator *>(this);
        return nullptr;
    }

private:
    Device *device_;
    [[maybe_unused]] D3D12_COMMAND_LIST_TYPE type_;
};

class CommandList final : public ComObject<Stub_ID3D12GraphicsCommandList> {
public:
    CommandList(Device *dev, D3D12_COMMAND_LIST_TYPE t) : device_(dev), type_(t) {}

    D3D12_COMMAND_LIST_TYPE STDMETHODCALLTYPE GetType() override { return type_; }
    HRESULT STDMETHODCALLTYPE Close() override
    {
        if (!recording_)
            return E_FAIL;
        recording_ = false;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Reset(ID3D12CommandAllocator *, ID3D12PipelineState *initial) override
    {
        stream_.clear();
        recording_ = true;
        if (initial)
            SetPipelineState(initial);
        return S_OK;
    }
    void STDMETHODCALLTYPE ClearRenderTargetView(D3D12_CPU_DESCRIPTOR_HANDLE rtv, const FLOAT color[4], UINT rect_count, const D3D12_RECT *) override
    {
        auto *d = reinterpret_cast<const Descriptor *>(rtv.ptr);
        if (!d || d->type != 1)
            return;
        if (rect_count)
            M4DX_STUB("ClearRenderTargetView with rects (clears whole view)");
        m4dx_cmd_clear_rtv c = {};
        c.texture = d->texture;
        std::memcpy(c.rgba, color, sizeof(c.rgba));
        c.dxgi_format = d->format;
        c.mip = d->mip;
        c.slice = d->slice;
        append(M4DX_OP_CLEAR_RTV, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE ResourceBarrier(UINT count, const D3D12_RESOURCE_BARRIER *barriers) override
    {
        for (UINT i = 0; i < count; i++) {
            m4dx_cmd_barrier b = {};
            if (barriers[i].Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION) {
                b.texture = unix_handle_of(barriers[i].Transition.pResource);
                b.state_before = barriers[i].Transition.StateBefore;
                b.state_after = barriers[i].Transition.StateAfter;
            }
            append(M4DX_OP_BARRIER, &b, sizeof(b));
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
                c.rt[i] = { d->texture, d->format, d->mip, d->slice, 0 };
        }
        if (dsv) {
            auto *d = reinterpret_cast<const Descriptor *>(dsv->ptr);
            if (d && d->type == 2) {
                c.has_depth = 1;
                c.depth = { d->texture, d->format, d->mip, d->slice, 0 };
            }
        }
        append(M4DX_OP_SET_RENDER_TARGETS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE SetGraphicsRootSignature(ID3D12RootSignature *rs) override
    {
        (void)rs; /* root parameters arrive with descriptor heaps (P2b); MSC bakes the layout into the PSO */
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
        m4dx_cmd_set_vertex_buffers c = {};
        c.start = start;
        c.count = count > 32 ? 32 : count;
        for (UINT i = 0; views && i < c.count; i++)
            c.vb[i] = { views[i].BufferLocation, views[i].SizeInBytes, views[i].StrideInBytes };
        append(M4DX_OP_SET_VERTEX_BUFFERS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE RSSetViewports(UINT count, const D3D12_VIEWPORT *vp) override
    {
        m4dx_cmd_set_viewports c = {};
        c.count = count > 16 ? 16 : count;
        for (UINT i = 0; i < c.count; i++)
            c.vp[i] = { vp[i].TopLeftX, vp[i].TopLeftY, vp[i].Width, vp[i].Height, vp[i].MinDepth, vp[i].MaxDepth };
        append(M4DX_OP_SET_VIEWPORTS, &c, sizeof(c));
    }
    void STDMETHODCALLTYPE RSSetScissorRects(UINT count, const D3D12_RECT *r) override
    {
        m4dx_cmd_set_scissors c = {};
        c.count = count > 16 ? 16 : count;
        for (UINT i = 0; i < c.count; i++)
            c.rect[i] = { r[i].left, r[i].top, r[i].right, r[i].bottom };
        append(M4DX_OP_SET_SCISSORS, &c, sizeof(c));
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
            riid == __uuidof(ID3D12CommandList) || riid == __uuidof(ID3D12GraphicsCommandList))
            return static_cast<ID3D12GraphicsCommandList *>(this);
        return nullptr;
    }

private:
    /* `rec` starts with an m4dx_cmd_header that this fills in. */
    void append(uint16_t op, void *rec, uint32_t size)
    {
        auto *h = static_cast<m4dx_cmd_header *>(rec);
        uint32_t padded = (size + 7u) & ~7u;
        h->op = op;
        h->pad = 0;
        h->size = padded;
        size_t at = stream_.size();
        stream_.resize(at + padded, 0);
        std::memcpy(stream_.data() + at, rec, size);
    }

    Device *device_;
    D3D12_COMMAND_LIST_TYPE type_;
    std::vector<uint8_t> stream_;
    bool recording_ = true;
};

/* ---------------------------------------------------------------- queue */

class CommandQueue final : public ComObject<Stub_ID3D12CommandQueue>, public IM4DXUnixObject {
public:
    CommandQueue(Device *dev, uint64_t h, const D3D12_COMMAND_QUEUE_DESC &d);
    ~CommandQueue() override;

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return queue_; }

    void STDMETHODCALLTYPE ExecuteCommandLists(UINT count, ID3D12CommandList *const *lists) override
    {
        std::vector<m4dx_cmd_list> cl(count);
        for (UINT i = 0; i < count; i++) {
            auto *list = static_cast<CommandList *>(static_cast<ID3D12GraphicsCommandList *>(lists[i]));
            cl[i].data = (uint64_t)(uintptr_t)list->stream().data();
            cl[i].size = list->stream().size();
        }
        m4dx_queue_submit_params p = { queue_, (uint64_t)(uintptr_t)cl.data(), count, 0 };
        if (call(M4DX_CALL_QUEUE_SUBMIT, &p))
            M4DX_LOG("ExecuteCommandLists failed");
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
    HRESULT STDMETHODCALLTYPE GetTimestampFrequency(UINT64 *f) override { *f = 1000000000ull; return S_OK; }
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
    Device *device_;
    uint64_t queue_;
    D3D12_COMMAND_QUEUE_DESC desc_;
};

/* ---------------------------------------------------------------- helpers */

static UINT format_size(DXGI_FORMAT f)
{
    switch (f) {
    case DXGI_FORMAT_R32G32B32A32_FLOAT: case DXGI_FORMAT_R32G32B32A32_UINT: case DXGI_FORMAT_R32G32B32A32_SINT: return 16;
    case DXGI_FORMAT_R32G32B32_FLOAT: case DXGI_FORMAT_R32G32B32_UINT: case DXGI_FORMAT_R32G32B32_SINT: return 12;
    case DXGI_FORMAT_R16G16B16A16_FLOAT: case DXGI_FORMAT_R16G16B16A16_UNORM: case DXGI_FORMAT_R16G16B16A16_SNORM:
    case DXGI_FORMAT_R16G16B16A16_UINT: case DXGI_FORMAT_R32G32_FLOAT: case DXGI_FORMAT_R32G32_UINT: case DXGI_FORMAT_R32G32_SINT: return 8;
    case DXGI_FORMAT_R16G16_FLOAT: case DXGI_FORMAT_R16G16_UNORM: case DXGI_FORMAT_R16G16_SNORM: case DXGI_FORMAT_R16G16_UINT:
        return 4;
    default: return 4;
    }
}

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

class Device final : public ComObject<Stub_ID3D12Device>, public IM4DXDevice, public IM4DXUnixObject {
public:
    Device(const m4dx_device_create_params &p) : device_(p.device) {}
    ~Device() override { release_handle(device_); }

    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return device_; }

    UINT STDMETHODCALLTYPE GetNodeCount() override { return 1; }
    HRESULT STDMETHODCALLTYPE GetDeviceRemovedReason() override { return S_OK; }
    LUID *STDMETHODCALLTYPE GetAdapterLuid(LUID *ret) override { ret->LowPart = 0x4d344458; ret->HighPart = 0; return ret; }

    HRESULT STDMETHODCALLTYPE CreateCommandQueue(const D3D12_COMMAND_QUEUE_DESC *desc, REFIID riid, void **out) override
    {
        if (!desc)
            return E_INVALIDARG;
        m4dx_queue_create_params p = { device_, (uint32_t)desc->Type, 0, 0 };
        if (call(M4DX_CALL_QUEUE_CREATE, &p))
            return E_OUTOFMEMORY;
        return return_interface(new CommandQueue(this, p.queue, *desc), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE type, REFIID riid, void **out) override
    {
        return return_interface(new CommandAllocator(this, type), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateCommandList(UINT, D3D12_COMMAND_LIST_TYPE type, ID3D12CommandAllocator *, ID3D12PipelineState *, REFIID riid, void **out) override
    {
        return return_interface(new CommandList(this, type), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateDescriptorHeap(const D3D12_DESCRIPTOR_HEAP_DESC *desc, REFIID riid, void **out) override
    {
        if (!desc)
            return E_INVALIDARG;
        return return_interface(new DescriptorHeap(this, *desc), riid, out);
    }
    UINT STDMETHODCALLTYPE GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE) override { return sizeof(Descriptor); }
    void STDMETHODCALLTYPE CreateDepthStencilView(ID3D12Resource *resource, const D3D12_DEPTH_STENCIL_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        auto *d = reinterpret_cast<Descriptor *>(handle.ptr);
        if (!d)
            return;
        *d = {};
        if (!resource)
            return;
        auto *r = static_cast<Resource *>(resource);
        d->texture = r->texture();
        d->format = desc && desc->Format != DXGI_FORMAT_UNKNOWN ? desc->Format : r->desc().Format;
        if (desc && desc->ViewDimension == D3D12_DSV_DIMENSION_TEXTURE2D)
            d->mip = desc->Texture2D.MipSlice;
        d->type = 2;
    }
    HRESULT STDMETHODCALLTYPE CreateRootSignature(UINT, const void *code, SIZE_T size, REFIID riid, void **out) override
    {
        RootSignatureData data;
        if (!code || !parse_root_signature(code, size, data)) {
            M4DX_LOG("CreateRootSignature: invalid root signature blob");
            return E_INVALIDARG;
        }
        uint64_t h = 0;
        if (!create_unix_rootsig(device_, data, &h))
            return E_INVALIDARG;
        return return_interface(new RootSignature(this, h, std::move(data)), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CreateGraphicsPipelineState(const D3D12_GRAPHICS_PIPELINE_STATE_DESC *d, REFIID riid, void **out) override
    {
        if (!d)
            return E_INVALIDARG;
        auto *p = new m4dx_pipeline_create_graphics_params();
        std::memset(p, 0, sizeof(*p));
        p->device = device_;
        p->rootsig = d->pRootSignature ? static_cast<RootSignature *>(d->pRootSignature)->handle() : 0;
        p->vs = (uint64_t)(uintptr_t)d->VS.pShaderBytecode;
        p->vs_size = d->VS.BytecodeLength;
        p->ps = (uint64_t)(uintptr_t)d->PS.pShaderBytecode;
        p->ps_size = d->PS.BytecodeLength;
        if (d->GS.BytecodeLength || d->HS.BytecodeLength || d->DS.BytecodeLength)
            M4DX_STUB("GS/HS/DS in graphics pipelines (needs MSC emulation)");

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
            q.offset = e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT ? next_offset[q.slot] : e.AlignedByteOffset;
            next_offset[q.slot] = q.offset + format_size(e.Format);
            q.per_instance = e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA;
            q.step_rate = e.InstanceDataStepRate;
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
        const D3D12_DEPTH_STENCILOP_DESC *faces[2] = { &ds.FrontFace, &ds.BackFace };
        uint32_t *dst[2] = { p->stencil_front, p->stencil_back };
        for (int f = 0; f < 2; f++) {
            dst[f][0] = faces[f]->StencilFailOp;
            dst[f][1] = faces[f]->StencilDepthFailOp;
            dst[f][2] = faces[f]->StencilPassOp;
            dst[f][3] = faces[f]->StencilFunc;
        }
        HRESULT hr = S_OK;
        if (call(M4DX_CALL_PIPELINE_CREATE_GRAPHICS, p)) {
            M4DX_LOG("CreateGraphicsPipelineState failed: %s", p->error);
            hr = E_INVALIDARG;
        } else {
            hr = return_interface(new PipelineState(this, p->pipeline), riid, out);
        }
        delete p;
        return hr;
    }
    void STDMETHODCALLTYPE CreateRenderTargetView(ID3D12Resource *resource, const D3D12_RENDER_TARGET_VIEW_DESC *desc, D3D12_CPU_DESCRIPTOR_HANDLE handle) override
    {
        auto *d = reinterpret_cast<Descriptor *>(handle.ptr);
        if (!d)
            return;
        *d = {};
        if (!resource)
            return;
        auto *r = static_cast<Resource *>(resource);
        d->texture = r->texture();
        d->format = desc && desc->Format != DXGI_FORMAT_UNKNOWN ? desc->Format : r->desc().Format;
        if (desc && desc->ViewDimension == D3D12_RTV_DIMENSION_TEXTURE2D)
            d->mip = desc->Texture2D.MipSlice;
        d->type = 1;
    }
    HRESULT STDMETHODCALLTYPE CreateCommittedResource(const D3D12_HEAP_PROPERTIES *heap, D3D12_HEAP_FLAGS, const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES,
                                                      const D3D12_CLEAR_VALUE *, REFIID riid, void **out) override
    {
        if (desc && desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER) {
            m4dx_buffer_create_params b = {};
            b.device = device_;
            b.size = desc->Width;
            D3D12_HEAP_TYPE ht = heap ? heap->Type : D3D12_HEAP_TYPE_DEFAULT;
            if (ht == D3D12_HEAP_TYPE_CUSTOM && heap->CPUPageProperty != D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE)
                ht = D3D12_HEAP_TYPE_UPLOAD;
            b.heap = ht == D3D12_HEAP_TYPE_UPLOAD ? M4DX_HEAP_UPLOAD : ht == D3D12_HEAP_TYPE_READBACK ? M4DX_HEAP_READBACK : M4DX_HEAP_DEFAULT;
            if (call(M4DX_CALL_BUFFER_CREATE, &b))
                return E_OUTOFMEMORY;
            return return_interface(new Resource(this, b, *desc), riid, out);
        }
        if (!desc || desc->Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D) {
            M4DX_STUB("CreateCommittedResource: only buffers and 2D textures so far");
            return E_NOTIMPL;
        }
        m4dx_texture_create_params p = {};
        p.device = device_;
        p.width = (uint32_t)desc->Width;
        p.height = desc->Height;
        p.dxgi_format = desc->Format;
        if (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) p.flags |= M4DX_TEXTURE_RENDER_TARGET;
        if (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) p.flags |= M4DX_TEXTURE_DEPTH_STENCIL;
        if (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) p.flags |= M4DX_TEXTURE_UNORDERED;
        if (call(M4DX_CALL_TEXTURE_CREATE, &p))
            return E_INVALIDARG;
        return return_interface(new Resource(this, p.texture, *desc), riid, out);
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
        switch (feature) {
        case D3D12_FEATURE_FEATURE_LEVELS: {
            if (size != sizeof(D3D12_FEATURE_DATA_FEATURE_LEVELS))
                return E_INVALIDARG;
            auto *f = static_cast<D3D12_FEATURE_DATA_FEATURE_LEVELS *>(data);
            f->MaxSupportedFeatureLevel = D3D_FEATURE_LEVEL_12_0;
            for (UINT i = 0; i < f->NumFeatureLevels; i++)
                if (f->pFeatureLevelsRequested[i] <= D3D_FEATURE_LEVEL_12_0 && f->pFeatureLevelsRequested[i] > f->MaxSupportedFeatureLevel)
                    f->MaxSupportedFeatureLevel = f->pFeatureLevelsRequested[i];
            return S_OK;
        }
        case D3D12_FEATURE_D3D12_OPTIONS:
            if (size != sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS))
                return E_INVALIDARG;
            std::memset(data, 0, size);
            static_cast<D3D12_FEATURE_DATA_D3D12_OPTIONS *>(data)->ResourceBindingTier = D3D12_RESOURCE_BINDING_TIER_3;
            return S_OK;
        default:
            M4DX_LOG("CheckFeatureSupport: feature %d not implemented", (int)feature);
            return E_INVALIDARG;
        }
    }

    HRESULT STDMETHODCALLTYPE WrapTexture(uint64_t texture, const D3D12_RESOURCE_DESC *desc, ID3D12Resource **out) override
    {
        *out = new Resource(this, texture, *desc);
        return S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(ID3D12Object) || riid == __uuidof(ID3D12Device))
            return static_cast<ID3D12Device *>(this);
        if (riid == __uuidof(IM4DXDevice))
            return static_cast<IM4DXDevice *>(this);
        if (riid == __uuidof(IM4DXUnixObject))
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    uint64_t device_;
};

CommandQueue::CommandQueue(Device *dev, uint64_t h, const D3D12_COMMAND_QUEUE_DESC &d) : device_(dev), queue_(h), desc_(d)
{
    device_->AddRef();
}
CommandQueue::~CommandQueue()
{
    release_handle(queue_);
    device_->Release();
}

/* Children don't keep the device alive in P1 (apps keep it); GetDevice hands out a new ref. */
#define M4DX_GETDEVICE(Class) \
    HRESULT STDMETHODCALLTYPE Class::GetDevice(REFIID riid, void **out) { return device_->QueryInterface(riid, out); }
M4DX_GETDEVICE(DescriptorHeap)
M4DX_GETDEVICE(Resource)
M4DX_GETDEVICE(Fence)
M4DX_GETDEVICE(CommandAllocator)
M4DX_GETDEVICE(CommandList)
M4DX_GETDEVICE(CommandQueue)
M4DX_GETDEVICE(RootSignature)
M4DX_GETDEVICE(PipelineState)

} // namespace

/* ---------------------------------------------------------------- exports */

extern "C" HRESULT WINAPI D3D12CreateDevice(IUnknown *adapter, D3D_FEATURE_LEVEL min_level, REFIID riid, void **out)
{
    (void)adapter;
    if (min_level > D3D_FEATURE_LEVEL_12_0)
        return E_INVALIDARG;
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
