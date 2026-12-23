/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* Small COM helpers shared by d3d12.dll and dxgi.dll. */
#pragma once

#include <windows.h>
#include <d3dcommon.h>
#include <atomic>
#include <memory>
#include <vector>
#include <cstdio>
#include <cstdint>

#include "m4dx_bridge.h"
#include "m4dx/build_id.h"

/* PE-side log lines go to stderr and to OutputDebugString: a game started by Steam has no usable
 * stderr, but WINEDEBUG=+debugstr shows debug strings in the Wine log. */
inline void m4dx_log_line(const char *line)
{
    std::fprintf(stderr, "%s", line);
    OutputDebugStringA(line);
}
/* Logs an unimplemented method once per call site. */
#define M4DX_STUB(name) \
    do { static bool once_; if (!once_) { once_ = true; char b_[256]; std::snprintf(b_, sizeof(b_), "m4dx: stub %s\n", name); m4dx_log_line(b_); } } while (0)
#define M4DX_LOG(...) \
    do { char b_[1024]; int n_ = std::snprintf(b_, sizeof(b_) - 1, "m4dx: " __VA_ARGS__); if (n_ < 0) n_ = 0; if (n_ > (int)sizeof(b_) - 2) n_ = (int)sizeof(b_) - 2; \
         b_[n_] = '\n'; b_[n_ + 1] = 0; m4dx_log_line(b_); } while (0)

/* Methods that overlays and middleware (Steam overlay, NVIDIA Streamline, RTSS, ...) hook by patching their
 * first bytes with an x86-64 jump. In an ARM64EC build the vtable would point at ARM64 code, so the patched
 * x86 bytes run natively and fault (EXCEPTION_ILLEGAL_INSTRUCTION; Returnal + Streamline on
 * IDXGIFactory::CreateSwapChain). hybrid_patchable makes the vtable slot an x86-64 stub in .hexpthk that
 * jumps to the ARM64EC body: hooks patch the stub and work as on x86-64. No effect on x86-64 builds. */
#if defined(__arm64ec__) || defined(_M_ARM64EC)
#define M4DX_HOOKABLE __attribute__((hybrid_patchable))
#else
#define M4DX_HOOKABLE
#endif

namespace m4dx {

inline LONG call(UINT code, void *params) { return m4dx_unix_call(code, params); }

/* The build id handshake (include/m4dx/unixcalls.h, M4DX_CALL_PROBE), once per DLL before its first
 * device or factory: false when the unix side is another wire version or another build (the unix side
 * logs `pe <id> unix <id>` and the refusal; M4DX_ALLOW_MIXED_BUILDS=1 lets a mixed build run). */
inline bool build_handshake()
{
    static std::atomic<int> state{ 0 }; /* 0 not yet, 1 ok, 2 refused */
    if (int s = state.load(std::memory_order_acquire))
        return s == 1;
    m4dx_probe_params p = {};
    p.wire_version = M4DX_WIRE_VERSION;
    std::snprintf(p.pe_build_id, sizeof(p.pe_build_id), "%s", M4DX_BUILD_ID);
    HMODULE self = nullptr;
    GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                       (LPCSTR)&build_handshake, &self);
    GetModuleFileNameA(self, p.pe_path, sizeof(p.pe_path) - 1);
    LONG st = call(M4DX_CALL_PROBE, &p);
    bool ok = true;
    if (p.unix_wire_version != M4DX_WIRE_VERSION) {
        M4DX_LOG("refusing to initialise: mixed builds: PE side %s (%s) is wire v%u but the unix side is wire v%u. The unix "
                 "library comes from WINEDLLPATH (the tree tools/run-in-bottle.sh runs from): run from the tree you installed",
                 M4DX_BUILD_ID, p.pe_path, M4DX_WIRE_VERSION, p.unix_wire_version);
        ok = false;
    } else if ((ULONG)st == M4DX_STATUS_MIXED_BUILDS) {
        ok = false; /* the unix side logged both ids and paths */
    }
    state.store(ok ? 1 : 2, std::memory_order_release);
    return ok;
}

inline void release_handle(uint64_t h)
{
    if (h) {
        m4dx_object_release_params p = { h };
        call(M4DX_CALL_OBJECT_RELEASE, &p);
    }
}

/* ID3DDestructionNotifier: callbacks run when the object is destroyed. A tear-off that shares
 * its owner's reference count (QueryInterface for it AddRefs the owner). */
class DestructionNotifier final : public ID3DDestructionNotifier {
public:
    explicit DestructionNotifier(IUnknown *owner) : owner_(owner) {}
    ~DestructionNotifier()
    {
        for (auto &c : callbacks_)
            c.fn(c.data);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return owner_->QueryInterface(riid, out); }
    ULONG STDMETHODCALLTYPE AddRef() override { return owner_->AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return owner_->Release(); }
    HRESULT STDMETHODCALLTYPE RegisterDestructionCallback(PFN_DESTRUCTION_CALLBACK fn, void *data, UINT *id) override
    {
        if (!fn)
            return 0x887a0001; /* DXGI_ERROR_INVALID_CALL */
        AcquireSRWLockExclusive(&lock_);
        /* As native: only a caller that asks for an ID uses one up; the others get 0 (not removable). */
        callbacks_.push_back({ fn, data, id ? ++next_id_ : 0u });
        if (id)
            *id = next_id_;
        ReleaseSRWLockExclusive(&lock_);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE UnregisterDestructionCallback(UINT id) override
    {
        HRESULT hr = 0x887a0002; /* DXGI_ERROR_NOT_FOUND */
        if (!id)
            return hr;
        AcquireSRWLockExclusive(&lock_);
        for (auto it = callbacks_.begin(); it != callbacks_.end(); ++it)
            if (it->id == id) {
                callbacks_.erase(it);
                hr = S_OK;
                break;
            }
        ReleaseSRWLockExclusive(&lock_);
        return hr;
    }

private:
    struct Callback { PFN_DESTRUCTION_CALLBACK fn; void *data; UINT id; };
    IUnknown *owner_;
    std::vector<Callback> callbacks_;
    UINT next_id_ = 0;
    SRWLOCK lock_ = SRWLOCK_INIT;
};

/* Reference counting plus QueryInterface over a list of interfaces the object implements. */
template <class Base>
class ComObject : public Base {
public:
    ULONG STDMETHODCALLTYPE AddRef() override { return ++refs_; }
    ULONG STDMETHODCALLTYPE Release() override
    {
        ULONG r = --refs_;
        if (!r)
            delete this;
        return r;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override
    {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (riid == __uuidof(ID3DDestructionNotifier)) {
            /* Created once; the owner's QueryInterface may race with itself here, as on any COM object. */
            DestructionNotifier *n = notifier_.load();
            if (!n) {
                auto *fresh = new DestructionNotifier(static_cast<IUnknown *>(static_cast<Base *>(this)));
                if (notifier_.compare_exchange_strong(n, fresh))
                    n = fresh;
                else
                    delete fresh;
            }
            AddRef();
            *out = static_cast<ID3DDestructionNotifier *>(n);
            return S_OK;
        }
        if (void *p = query(riid)) {
            AddRef();
            *out = p;
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    /* Runs the destruction callbacks (after the derived destructor: they get only their data). */
    virtual ~ComObject() { delete notifier_.load(); }

protected:
    /* Returns `this` cast to the interface for riid, or nullptr. */
    virtual void *query(REFIID riid) = 0;

private:
    std::atomic<ULONG> refs_{1};
    std::atomic<DestructionNotifier *> notifier_{nullptr};
};

template <class T>
inline HRESULT return_interface(T *obj, REFIID riid, void **out)
{
    /* D3D12 Create* with a NULL output pointer only validates: S_FALSE, whatever riid asks for. */
    if (!out) {
        obj->Release();
        return S_FALSE;
    }
    HRESULT hr = obj->QueryInterface(riid, out);
    obj->Release();
    return hr;
}

} // namespace m4dx
