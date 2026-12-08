/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * dxgi.dll, P1 scope: factory, one adapter (the Metal device), flip-model swapchains for
 * D3D12 command queues on a CAMetalLayer.
 */
#include <windows.h>
#include <dxgi1_6.h>
#include <d3d12.h>
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <vector>

#include "com.h"
#include "m4dx_private.h"
#include "stubs_dxgi.h"

extern "C" bool m4dx_stereo_output(m4dx_stereo_output_params *p); /* stereo_win.cpp */

using namespace m4dx;

namespace {

class Factory;

/* ---------------------------------------------------------------- adapter */

class Adapter final : public ComObject<Stub_IDXGIAdapter4> {
public:
    explicit Adapter(Factory *f);
    ~Adapter() override;

    HRESULT STDMETHODCALLTYPE GetParent(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE EnumOutputs(UINT, IDXGIOutput **out) override
    {
        if (out) *out = nullptr;
        return DXGI_ERROR_NOT_FOUND;
    }
    HRESULT STDMETHODCALLTYPE GetDesc(DXGI_ADAPTER_DESC *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memcpy(d, &d2, sizeof(*d));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc1(DXGI_ADAPTER_DESC1 *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memcpy(d, &d2, sizeof(*d));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc2(DXGI_ADAPTER_DESC2 *d) override
    {
        std::memset(d, 0, sizeof(*d));
        MultiByteToWideChar(CP_UTF8, 0, name_, -1, d->Description, ARRAYSIZE(d->Description));
        d->VendorId = 0x106b; /* Apple */
        d->DeviceId = 0x4d34;
        /* M4DX_DIAG_VENDOR=amd (diagnostic, HZD popping on the M2 Pro): D3DMetal's ids (1002:66af). */
        static const bool amd = [] { const char *e = std::getenv("M4DX_DIAG_VENDOR"); return e && !std::strcmp(e, "amd"); }();
        if (amd) { d->VendorId = 0x1002; d->DeviceId = 0x66af; }
        d->DedicatedVideoMemory = memory_;
        d->SharedSystemMemory = memory_;
        d->AdapterLuid.LowPart = 0x4d344458;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc3(DXGI_ADAPTER_DESC3 *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memset(d, 0, sizeof(*d));
        std::memcpy(d->Description, d2.Description, sizeof(d->Description));
        d->VendorId = d2.VendorId;
        d->DeviceId = d2.DeviceId;
        d->DedicatedVideoMemory = d2.DedicatedVideoMemory;
        d->SharedSystemMemory = d2.SharedSystemMemory;
        d->AdapterLuid = d2.AdapterLuid;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE CheckInterfaceSupport(REFGUID, LARGE_INTEGER *) override { return DXGI_ERROR_UNSUPPORTED; }
    /* A hint to the OS video memory manager with no Metal equivalent: accept it. UE4 treats E_NOTIMPL here as fatal
     * (Returnal: WindowsD3D12Device.cpp, SetVideoMemoryReservation ... failed). */
    HRESULT STDMETHODCALLTYPE SetVideoMemoryReservation(UINT node, DXGI_MEMORY_SEGMENT_GROUP, UINT64) override
    {
        return node ? DXGI_ERROR_INVALID_CALL : S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryVideoMemoryInfo(UINT, DXGI_MEMORY_SEGMENT_GROUP group, DXGI_QUERY_VIDEO_MEMORY_INFO *info) override
    {
        std::memset(info, 0, sizeof(*info));
        info->Budget = memory_;
        /* M4DX_DIAG_BUDGET_MUL=<n> (diagnostic): local-segment budget x n (D3DMetal reports 2x the working set). */
        static const UINT64 mul = [] { const char *e = std::getenv("M4DX_DIAG_BUDGET_MUL"); long v = e ? std::atol(e) : 0; return (UINT64)(v > 1 ? v : 1); }();
        if (group == DXGI_MEMORY_SEGMENT_GROUP_LOCAL) info->Budget *= mul;
        return S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIAdapter) ||
            riid == __uuidof(IDXGIAdapter1) || riid == __uuidof(IDXGIAdapter2) || riid == __uuidof(IDXGIAdapter3) ||
            riid == __uuidof(IDXGIAdapter4))
            return static_cast<IDXGIAdapter4 *>(this);
        return nullptr;
    }

private:
    Factory *factory_;
    char name_[128] = "Apple GPU";
    uint64_t memory_ = 0;
};

/* ---------------------------------------------------------------- swapchain */

class SwapChain final : public ComObject<Stub_IDXGISwapChain4> {
public:
    SwapChain(Factory *f, ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &desc, uint64_t sc,
              std::vector<ID3D12Resource *> buffers, IM4DXDevice *device);
    ~SwapChain() override;

    HRESULT STDMETHODCALLTYPE GetParent(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override { return queue_->QueryInterface(riid, out); }
    HRESULT STDMETHODCALLTYPE Present(UINT sync_interval, UINT flags) override
    {
        if (flags & DXGI_PRESENT_TEST)
            return S_OK;
        m4dx_swapchain_present_params p = { sc_, current_, sync_interval };
        HRESULT hr = call(M4DX_CALL_SWAPCHAIN_PRESENT, &p) ? DXGI_STATUS_OCCLUDED : S_OK;
        current_ = (current_ + 1) % (UINT)buffers_.size();
        present_count_++;
        throttle();
        diag_stall();
        return hr;
    }
    /* M4DX_DIAG_STALL_FILE=<windows path> M4DX_DIAG_STALL_MS=<ms> (diagnostic, HZD popping on the M2 Pro): once per
     * process, the first Present after the file exists sleeps <ms> (default 3000) on the app's thread, like the
     * capture snapshot's stall. Checked every 16 presents. Unset: nothing. */
    void diag_stall()
    {
        static const char *file = std::getenv("M4DX_DIAG_STALL_FILE");
        static bool done = false;
        if (!file || !*file || done || (present_count_ & 15))
            return;
        if (GetFileAttributesA(file) == INVALID_FILE_ATTRIBUTES)
            return;
        done = true;
        const char *e = std::getenv("M4DX_DIAG_STALL_MS");
        long ms = e ? std::atol(e) : 3000;
        Sleep((DWORD)(ms > 0 ? ms : 3000));
    }
    HRESULT STDMETHODCALLTYPE Present1(UINT sync_interval, UINT flags, const DXGI_PRESENT_PARAMETERS *) override
    {
        return Present(sync_interval, flags);
    }
    HRESULT STDMETHODCALLTYPE GetBuffer(UINT idx, REFIID riid, void **out) override
    {
        if (idx >= buffers_.size())
            return DXGI_ERROR_INVALID_CALL;
        return buffers_[idx]->QueryInterface(riid, out);
    }
    UINT STDMETHODCALLTYPE GetCurrentBackBufferIndex() override { return current_; }
    HRESULT STDMETHODCALLTYPE ResizeBuffers(UINT count, UINT w, UINT h, DXGI_FORMAT fmt, UINT flags) override
    {
        /* The app must have released every back buffer reference (DXGI rule); ours go now. */
        for (auto *b : buffers_)
            if (b->AddRef() > 2) {
                b->Release();
                M4DX_LOG("ResizeBuffers: back buffers still referenced by the app");
                return DXGI_ERROR_INVALID_CALL;
            } else {
                b->Release();
            }
        if (!count) count = (UINT)buffers_.size();
        if (fmt == DXGI_FORMAT_UNKNOWN) fmt = desc_.Format;
        if (!w || !h) {
            RECT rc;
            GetClientRect(hwnd_, &rc);
            if (!w) w = rc.right - rc.left;
            if (!h) h = rc.bottom - rc.top;
        }
        if (count > M4DX_MAX_BACK_BUFFERS)
            return DXGI_ERROR_INVALID_CALL;
        m4dx_swapchain_resize_params p = {};
        p.swapchain = sc_;
        p.width = w ? w : 1;
        p.height = h ? h : 1;
        p.dxgi_format = fmt;
        p.buffer_count = count;
        if (call(M4DX_CALL_SWAPCHAIN_RESIZE, &p))
            return DXGI_ERROR_INVALID_CALL;
        for (auto *b : buffers_)
            b->Release();
        buffers_.clear();
        desc_.Width = p.width;
        desc_.Height = p.height;
        desc_.Format = fmt;
        desc_.BufferCount = count;
        desc_.Flags = flags;
        M4DX_LOG("swapchain: ResizeBuffers %ux%u, %u buffers, format %u, flags %#x", p.width, p.height, count, (unsigned)fmt, flags);
        D3D12_RESOURCE_DESC rd = {};
        rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        rd.Width = p.width;
        rd.Height = p.height;
        rd.DepthOrArraySize = 1;
        rd.MipLevels = 1;
        rd.Format = fmt;
        rd.SampleDesc.Count = 1;
        rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        for (UINT i = 0; i < count; i++) {
            ID3D12Resource *r = nullptr;
            device_->WrapTexture(p.back_buffers[i], &rd, &r);
            buffers_.push_back(r);
        }
        current_ = 0;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE ResizeBuffers1(UINT count, UINT w, UINT h, DXGI_FORMAT fmt, UINT flags, const UINT *, IUnknown *const *) override
    {
        return ResizeBuffers(count, w, h, fmt, flags);
    }
    HRESULT STDMETHODCALLTYPE ResizeTarget(const DXGI_MODE_DESC *) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE GetDesc(DXGI_SWAP_CHAIN_DESC *d) override
    {
        std::memset(d, 0, sizeof(*d));
        d->BufferDesc.Width = desc_.Width;
        d->BufferDesc.Height = desc_.Height;
        d->BufferDesc.Format = desc_.Format;
        d->SampleDesc = desc_.SampleDesc;
        d->BufferUsage = desc_.BufferUsage;
        d->BufferCount = desc_.BufferCount;
        d->OutputWindow = hwnd_;
        d->Windowed = TRUE;
        d->SwapEffect = desc_.SwapEffect;
        d->Flags = desc_.Flags;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc1(DXGI_SWAP_CHAIN_DESC1 *d) override { *d = desc_; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetHwnd(HWND *h) override { *h = hwnd_; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetFullscreenState(WINBOOL *fs, IDXGIOutput **target) override
    {
        if (fs) *fs = FALSE;
        if (target) *target = nullptr;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetFullscreenState(WINBOOL fs, IDXGIOutput *) override
    {
        if (fs)
            M4DX_STUB("exclusive fullscreen (stays windowed)");
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetContainingOutput(IDXGIOutput **out) override
    {
        if (out) *out = nullptr;
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE GetLastPresentCount(UINT *c) override { *c = present_count_; return S_OK; }
    HRESULT STDMETHODCALLTYPE CheckColorSpaceSupport(DXGI_COLOR_SPACE_TYPE cs, UINT *support) override
    {
        *support = cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 ? DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT : 0;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetColorSpace1(DXGI_COLOR_SPACE_TYPE cs) override
    {
        return cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 ? S_OK : E_INVALIDARG;
    }
    HRESULT STDMETHODCALLTYPE SetHDRMetaData(DXGI_HDR_METADATA_TYPE, UINT, void *) override { return S_OK; }
    /* Frame latency: how many presented frames may still be running on the GPU. Waitable swapchains
     * (DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, default 1) hand the app a semaphore with
     * that many slots, one given back as each presented frame retires; the others (default 3)
     * block in Present instead. */
    HRESULT STDMETHODCALLTYPE SetMaximumFrameLatency(UINT n) override
    {
        if (!n || n > DXGI_MAX_SWAP_CHAIN_BUFFERS)
            return DXGI_ERROR_INVALID_CALL;
        if (n != max_latency_)
            M4DX_LOG("swapchain: SetMaximumFrameLatency(%u)%s", n, waitable_ ? " (waitable)" : "");
        AcquireSRWLockExclusive(&latency_lock_);
        if (waitable_ && n > max_latency_)
            ReleaseSemaphore(waitable_, (LONG)(n - max_latency_), nullptr);
        max_latency_ = n; /* a smaller value takes effect as the extra slots are used up */
        ReleaseSRWLockExclusive(&latency_lock_);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetMaximumFrameLatency(UINT *l) override
    {
        if (!l)
            return DXGI_ERROR_INVALID_CALL;
        *l = max_latency_;
        return S_OK;
    }
    HANDLE STDMETHODCALLTYPE GetFrameLatencyWaitableObject() override
    {
        HANDLE h = nullptr;
        if (waitable_) /* the app closes what it gets */
            DuplicateHandle(GetCurrentProcess(), waitable_, GetCurrentProcess(), &h, 0, FALSE, DUPLICATE_SAME_ACCESS);
        return h;
    }

private:
    /* After a present: signal its number on the queue; then either let the retire thread hand the
     * slot back (waitable) or wait here until at most max_latency_ frames are in flight. */
    void throttle()
    {
        if (!frame_fence_)
            return;
        UINT64 n = ++presented_;
        queue_->Signal(frame_fence_, n);
        if (waitable_) {
            SetEvent(kick_);
            return;
        }
        if (n > max_latency_ && frame_fence_->GetCompletedValue() < n - max_latency_)
            frame_fence_->SetEventOnCompletion(n - max_latency_, nullptr); /* blocks */
    }
    /* Gives a waitable slot back per presented frame whose fence value has completed. The fence
     * value decides, never the wake-up: the completion event is armed once per value, and a wait
     * that times out (frames longer than 100 ms) just re-checks, so a stale SetEvent can't
     * release a slot early. */
    static DWORD WINAPI retire_thread(void *arg)
    {
        auto *sc = static_cast<SwapChain *>(arg);
        HANDLE done = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        UINT64 retired = 0, armed = 0;
        while (!sc->stop_) {
            UINT64 presented = sc->presented_;
            if (retired >= presented) {
                WaitForSingleObject(sc->kick_, 100);
                continue;
            }
            UINT64 completed = sc->frame_fence_->GetCompletedValue();
            if (completed > presented)
                completed = presented;
            if (completed <= retired) {
                if (armed != retired + 1) {
                    sc->frame_fence_->SetEventOnCompletion(retired + 1, done);
                    armed = retired + 1;
                }
                WaitForSingleObject(done, 100);
                continue;
            }
            ReleaseSemaphore(sc->waitable_, (LONG)(completed - retired), nullptr);
            retired = completed;
        }
        CloseHandle(done);
        return 0;
    }

    ID3D12Fence *frame_fence_ = nullptr;
    std::atomic<UINT64> presented_{ 0 };
    UINT max_latency_ = 3;
    SRWLOCK latency_lock_ = SRWLOCK_INIT;
    HANDLE waitable_ = nullptr, kick_ = nullptr, retire_ = nullptr;
    std::atomic<bool> stop_{ false };

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIDeviceSubObject) ||
            riid == __uuidof(IDXGISwapChain) || riid == __uuidof(IDXGISwapChain1) || riid == __uuidof(IDXGISwapChain2) ||
            riid == __uuidof(IDXGISwapChain3) || riid == __uuidof(IDXGISwapChain4))
            return static_cast<IDXGISwapChain3 *>(this);
        return nullptr;
    }

private:
    Factory *factory_;
    ID3D12CommandQueue *queue_;
    HWND hwnd_;
    DXGI_SWAP_CHAIN_DESC1 desc_;
    uint64_t sc_;
    std::vector<ID3D12Resource *> buffers_;
    UINT current_ = 0;
    UINT present_count_ = 0;
    IM4DXDevice *device_;
};

/* ---------------------------------------------------------------- factory */

class Factory final : public ComObject<Stub_IDXGIFactory7> {
public:
    explicit Factory(UINT flags) : flags_(flags) {}

    HRESULT STDMETHODCALLTYPE EnumAdapters(UINT i, IDXGIAdapter **out) override
    {
        if (!out)
            return E_INVALIDARG;
        *out = nullptr;
        if (i != 0)
            return DXGI_ERROR_NOT_FOUND;
        *out = new Adapter(this);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EnumAdapters1(UINT i, IDXGIAdapter1 **out) override
    {
        return EnumAdapters(i, reinterpret_cast<IDXGIAdapter **>(out));
    }
    HRESULT STDMETHODCALLTYPE EnumAdapterByLuid(LUID, REFIID riid, void **out) override
    {
        return return_interface(new Adapter(this), riid, out);
    }
    HRESULT STDMETHODCALLTYPE EnumWarpAdapter(REFIID, void **out) override
    {
        if (out) *out = nullptr;
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE EnumAdapterByGpuPreference(UINT i, DXGI_GPU_PREFERENCE, REFIID riid, void **out) override
    {
        if (!out)
            return E_INVALIDARG;
        *out = nullptr;
        if (i != 0)
            return DXGI_ERROR_NOT_FOUND;
        return return_interface(new Adapter(this), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CheckFeatureSupport(DXGI_FEATURE feature, void *data, UINT size) override
    {
        if (feature == DXGI_FEATURE_PRESENT_ALLOW_TEARING && size == sizeof(BOOL)) {
            *static_cast<BOOL *>(data) = FALSE; /* CAMetalLayer presents are vsynced or not per layer */
            return S_OK;
        }
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE RegisterAdaptersChangedEvent(HANDLE, DWORD *cookie) override
    {
        if (cookie) *cookie = 1;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE UnregisterAdaptersChangedEvent(DWORD) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE MakeWindowAssociation(HWND w, UINT) override { assoc_ = w; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetWindowAssociation(HWND *w) override { *w = assoc_; return S_OK; }
    WINBOOL STDMETHODCALLTYPE IsCurrent() override { return TRUE; }
    WINBOOL STDMETHODCALLTYPE IsWindowedStereoEnabled() override { return FALSE; }
    UINT STDMETHODCALLTYPE GetCreationFlags() override { return flags_; }

    HRESULT STDMETHODCALLTYPE CreateSwapChainForHwnd(IUnknown *device, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 *desc,
                                                     const DXGI_SWAP_CHAIN_FULLSCREEN_DESC *, IDXGIOutput *, IDXGISwapChain1 **out) override
    {
        if (!device || !desc || !out)
            return DXGI_ERROR_INVALID_CALL;
        *out = nullptr;
        ID3D12CommandQueue *queue = nullptr;
        if (FAILED(device->QueryInterface(__uuidof(ID3D12CommandQueue), (void **)&queue))) {
            M4DX_LOG("CreateSwapChainForHwnd: only D3D12 command queues are supported");
            return DXGI_ERROR_INVALID_CALL;
        }
        DXGI_SWAP_CHAIN_DESC1 d = *desc;
        if (!d.Width || !d.Height) {
            RECT rc;
            GetClientRect(hwnd, &rc);
            if (!d.Width) d.Width = rc.right - rc.left;
            if (!d.Height) d.Height = rc.bottom - rc.top;
        }
        HRESULT hr = create(queue, hwnd, d, out);
        queue->Release();
        return hr;
    }
    HRESULT STDMETHODCALLTYPE CreateSwapChain(IUnknown *device, DXGI_SWAP_CHAIN_DESC *desc, IDXGISwapChain **out) override
    {
        if (!desc)
            return DXGI_ERROR_INVALID_CALL;
        DXGI_SWAP_CHAIN_DESC1 d = {};
        d.Width = desc->BufferDesc.Width;
        d.Height = desc->BufferDesc.Height;
        d.Format = desc->BufferDesc.Format;
        d.SampleDesc = desc->SampleDesc;
        d.BufferUsage = desc->BufferUsage;
        d.BufferCount = desc->BufferCount;
        d.SwapEffect = desc->SwapEffect;
        d.Flags = desc->Flags;
        return CreateSwapChainForHwnd(device, desc->OutputWindow, &d, nullptr, nullptr, reinterpret_cast<IDXGISwapChain1 **>(out));
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIFactory) ||
            riid == __uuidof(IDXGIFactory1) || riid == __uuidof(IDXGIFactory2) || riid == __uuidof(IDXGIFactory3) ||
            riid == __uuidof(IDXGIFactory4) || riid == __uuidof(IDXGIFactory5) || riid == __uuidof(IDXGIFactory6) ||
            riid == __uuidof(IDXGIFactory7))
            return static_cast<IDXGIFactory7 *>(this);
        return nullptr;
    }

private:
    HRESULT create(ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &d, IDXGISwapChain1 **out)
    {
        IM4DXUnixObject *uq = nullptr;
        ID3D12Device *dev = nullptr;
        IM4DXDevice *mdev = nullptr;
        if (FAILED(queue->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&uq)) ||
            FAILED(queue->GetDevice(__uuidof(ID3D12Device), (void **)&dev)) ||
            FAILED(dev->QueryInterface(__uuidof(IM4DXDevice), (void **)&mdev))) {
            if (uq) uq->Release();
            if (dev) dev->Release();
            M4DX_LOG("CreateSwapChainForHwnd: queue is not an M4DX queue");
            return DXGI_ERROR_INVALID_CALL;
        }
        m4dx_swapchain_create_params p = {};
        p.queue = uq->UnixHandle();
        p.hwnd = (uint64_t)(uintptr_t)hwnd;
        p.width = d.Width;
        p.height = d.Height;
        p.dxgi_format = d.Format;
        p.buffer_count = d.BufferCount ? d.BufferCount : 2;
        uq->Release();
        // Stereo (M4DX_STEREO, src/dxgi/stereo_win.cpp): the unix side's drawable follows this DLL's decision.
        // With M4DX_STEREO unset nothing is called.
        static std::atomic<bool> stereo_told{ false };
        if (!stereo_told.exchange(true)) {
            m4dx_stereo_output_params sp;
            if (m4dx_stereo_output(&sp)) call(M4DX_CALL_STEREO_OUTPUT, &sp);
        }
        HRESULT hr = S_OK;
        std::vector<ID3D12Resource *> buffers;
        if (p.buffer_count > M4DX_MAX_BACK_BUFFERS || call(M4DX_CALL_SWAPCHAIN_CREATE, &p)) {
            hr = DXGI_ERROR_INVALID_CALL;
        } else {
            D3D12_RESOURCE_DESC rd = {};
            rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
            rd.Width = d.Width;
            rd.Height = d.Height;
            rd.DepthOrArraySize = 1;
            rd.MipLevels = 1;
            rd.Format = d.Format;
            rd.SampleDesc.Count = 1;
            rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
            for (uint32_t i = 0; i < p.buffer_count; i++) {
                ID3D12Resource *r = nullptr;
                mdev->WrapTexture(p.back_buffers[i], &rd, &r);
                buffers.push_back(r);
            }
            DXGI_SWAP_CHAIN_DESC1 dd = d;
            dd.BufferCount = p.buffer_count;
            *out = new SwapChain(this, queue, hwnd, dd, p.swapchain, std::move(buffers), mdev);
        }
        mdev->Release();
        dev->Release();
        return hr;
    }

    UINT flags_;
    HWND assoc_ = nullptr;
};

Adapter::Adapter(Factory *f) : factory_(f)
{
    factory_->AddRef();
    m4dx_device_create_params p = {};
    if (!call(M4DX_CALL_DEVICE_CREATE, &p)) {
        std::memcpy(name_, p.name, sizeof(name_));
        memory_ = p.dedicated_video_memory;
        release_handle(p.device);
    }
}
Adapter::~Adapter() { factory_->Release(); }
HRESULT STDMETHODCALLTYPE Adapter::GetParent(REFIID riid, void **out) { return factory_->QueryInterface(riid, out); }

SwapChain::SwapChain(Factory *f, ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &desc, uint64_t sc,
                     std::vector<ID3D12Resource *> buffers, IM4DXDevice *device)
    : factory_(f), queue_(queue), hwnd_(hwnd), desc_(desc), sc_(sc), buffers_(std::move(buffers)), device_(device)
{
    factory_->AddRef();
    queue_->AddRef();
    device_->AddRef();
    /* M4DX_FRAME_LATENCY=0: no throttling at all (the old behaviour, for A/B runs). */
    const char *knob = std::getenv("M4DX_FRAME_LATENCY");
    ID3D12Device *dev = nullptr;
    if (!(knob && !std::strcmp(knob, "0")) && SUCCEEDED(queue_->GetDevice(__uuidof(ID3D12Device), (void **)&dev))) {
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&frame_fence_);
        dev->Release();
    }
    M4DX_LOG("swapchain: %ux%u, %u buffers, flags %#x, frame latency %s", desc_.Width, desc_.Height, desc_.BufferCount, desc_.Flags,
             !frame_fence_ ? "off (M4DX_FRAME_LATENCY=0)" : (desc_.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT) ? "waitable, 1" : "3");
    if (frame_fence_ && (desc_.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT)) {
        max_latency_ = 1;
        waitable_ = CreateSemaphoreW(nullptr, 1, DXGI_MAX_SWAP_CHAIN_BUFFERS, nullptr);
        kick_ = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        retire_ = CreateThread(nullptr, 0, retire_thread, this, 0, nullptr);
    }
}
SwapChain::~SwapChain()
{
    if (retire_) {
        stop_ = true;
        SetEvent(kick_);
        WaitForSingleObject(retire_, INFINITE);
        CloseHandle(retire_);
    }
    if (kick_)
        CloseHandle(kick_);
    if (waitable_)
        CloseHandle(waitable_);
    if (frame_fence_)
        frame_fence_->Release();
    for (auto *b : buffers_)
        b->Release();
    release_handle(sc_);
    device_->Release();
    queue_->Release();
    factory_->Release();
}
HRESULT STDMETHODCALLTYPE SwapChain::GetParent(REFIID riid, void **out) { return factory_->QueryInterface(riid, out); }

} // namespace

extern "C" HRESULT WINAPI CreateDXGIFactory2(UINT flags, REFIID riid, void **out)
{
    if (!build_handshake()) {
        if (out)
            *out = nullptr;
        return E_FAIL;
    }
    return return_interface(new Factory(flags), riid, out);
}
extern "C" HRESULT WINAPI CreateDXGIFactory1(REFIID riid, void **out) { return CreateDXGIFactory2(0, riid, out); }
extern "C" HRESULT WINAPI CreateDXGIFactory(REFIID riid, void **out) { return CreateDXGIFactory2(0, riid, out); }
extern "C" HRESULT WINAPI DXGIGetDebugInterface1(UINT, REFIID, void **out)
{
    if (out) *out = nullptr;
    return E_NOINTERFACE;
}
