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
#include <cstring>
#include <new>
#include <vector>

#include "com.h"
#include "m4dx_private.h"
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
    Resource(Device *dev, uint64_t texture, const D3D12_RESOURCE_DESC &desc) : device_(dev), texture_(texture), desc_(desc) {}
    ~Resource() override { release_handle(texture_); }

    /* IUnknown appears twice (two bases); forward both to ComObject. */
    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }

    D3D12_RESOURCE_DESC *STDMETHODCALLTYPE GetDesc(D3D12_RESOURCE_DESC *ret) override { *ret = desc_; return ret; }
    D3D12_GPU_VIRTUAL_ADDRESS STDMETHODCALLTYPE GetGPUVirtualAddress() override { return 0; }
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
    HRESULT STDMETHODCALLTYPE Reset(ID3D12CommandAllocator *, ID3D12PipelineState *) override
    {
        stream_.clear();
        recording_ = true;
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
    void STDMETHODCALLTYPE OMSetRenderTargets(UINT, const D3D12_CPU_DESCRIPTOR_HANDLE *, WINBOOL, const D3D12_CPU_DESCRIPTOR_HANDLE *) override
    {
        M4DX_STUB("OMSetRenderTargets (draws come in P2)");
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
    HRESULT STDMETHODCALLTYPE CreateCommittedResource(const D3D12_HEAP_PROPERTIES *, D3D12_HEAP_FLAGS, const D3D12_RESOURCE_DESC *desc, D3D12_RESOURCE_STATES,
                                                      const D3D12_CLEAR_VALUE *, REFIID riid, void **out) override
    {
        if (!desc || desc->Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D) {
            M4DX_STUB("CreateCommittedResource: only 2D textures in P1");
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

extern "C" HRESULT WINAPI D3D12SerializeRootSignature(const D3D12_ROOT_SIGNATURE_DESC *, D3D_ROOT_SIGNATURE_VERSION, ID3DBlob **blob, ID3DBlob **err)
{
    M4DX_STUB("D3D12SerializeRootSignature (P2)");
    if (blob) *blob = nullptr;
    if (err) *err = nullptr;
    return E_NOTIMPL;
}
