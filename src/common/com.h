/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* Small COM helpers shared by d3d12.dll and dxgi.dll. */
#pragma once

#include <windows.h>
#include <atomic>
#include <cstdio>
#include <cstdint>

#include "m4dx_bridge.h"

/* Logs an unimplemented method once per call site. */
#define M4DX_STUB(name) \
    do { static bool once_; if (!once_) { once_ = true; std::fprintf(stderr, "m4dx: stub %s\n", name); } } while (0)
#define M4DX_LOG(...) do { std::fprintf(stderr, "m4dx: " __VA_ARGS__); std::fputc('\n', stderr); } while (0)

namespace m4dx {

inline LONG call(UINT code, void *params) { return m4dx_unix_call(code, params); }

inline void release_handle(uint64_t h)
{
    if (h) {
        m4dx_object_release_params p = { h };
        call(M4DX_CALL_OBJECT_RELEASE, &p);
    }
}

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
        if (void *p = query(riid)) {
            AddRef();
            *out = p;
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    virtual ~ComObject() = default;

protected:
    /* Returns `this` cast to the interface for riid, or nullptr. */
    virtual void *query(REFIID riid) = 0;

private:
    std::atomic<ULONG> refs_{1};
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
