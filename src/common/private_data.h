/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * Private data of D3D12/DXGI objects (Get/SetPrivateData, SetPrivateDataInterface, SetName),
 * with the semantics vkd3d-proton's test_object_interface checks against Windows:
 *  - SetPrivateData(guid, size, NULL) deletes the entry: S_OK if there was one, else S_FALSE;
 *  - SetPrivateDataInterface(guid, NULL) stores a NULL interface (GetPrivateData returns it);
 *  - interface entries hold a reference, and GetPrivateData AddRefs what it returns;
 *  - GetPrivateData: NULL data -> size only; too small -> DXGI_ERROR_MORE_DATA with the size;
 *    missing -> DXGI_ERROR_NOT_FOUND with size 0;
 *  - SetName stores WKPDID_D3DDebugObjectNameW (UTF-16, NUL included).
 */
#pragma once

#include <windows.h>
#include <cstdint>
#include <cstring>
#include <vector>

namespace m4dx {

/* {4cca5fd8-921f-42c8-8566-70caf2a9b741} */
static const GUID kDebugObjectNameW = { 0x4cca5fd8, 0x921f, 0x42c8, { 0x85, 0x66, 0x70, 0xca, 0xf2, 0xa9, 0xb7, 0x41 } };

class PrivateData {
public:
    PrivateData() = default;
    PrivateData(const PrivateData &) = delete;
    PrivateData &operator=(const PrivateData &) = delete;
    ~PrivateData()
    {
        for (auto &e : entries_)
            if (e.iface)
                e.iface->Release();
    }

    HRESULT get(REFGUID guid, UINT *size, void *data)
    {
        if (!size)
            return E_INVALIDARG;
        AcquireSRWLockExclusive(&lock_);
        HRESULT hr;
        Entry *e = find(guid);
        if (!e) {
            *size = 0;
            hr = DXGI_ERROR_NOT_FOUND;
        } else {
            UINT need = e->is_iface ? (UINT)sizeof(IUnknown *) : (UINT)e->bytes.size();
            if (!data) {
                *size = need;
                hr = S_OK;
            } else if (*size < need) {
                *size = need;
                hr = DXGI_ERROR_MORE_DATA;
            } else {
                *size = need;
                if (e->is_iface) {
                    if (e->iface)
                        e->iface->AddRef();
                    std::memcpy(data, &e->iface, sizeof(IUnknown *));
                } else if (need) {
                    std::memcpy(data, e->bytes.data(), need);
                }
                hr = S_OK;
            }
        }
        ReleaseSRWLockExclusive(&lock_);
        return hr;
    }

    HRESULT set(REFGUID guid, UINT size, const void *data)
    {
        AcquireSRWLockExclusive(&lock_);
        HRESULT hr = S_OK;
        if (!data) {
            hr = erase(guid) ? S_OK : S_FALSE;
        } else {
            Entry &e = slot(guid);
            e.bytes.assign(static_cast<const uint8_t *>(data), static_cast<const uint8_t *>(data) + size);
        }
        ReleaseSRWLockExclusive(&lock_);
        return hr;
    }

    HRESULT set_interface(REFGUID guid, const IUnknown *iface)
    {
        IUnknown *u = const_cast<IUnknown *>(iface);
        if (u)
            u->AddRef();
        AcquireSRWLockExclusive(&lock_);
        Entry &e = slot(guid);
        e.is_iface = true;
        e.iface = u;
        ReleaseSRWLockExclusive(&lock_);
        return S_OK;
    }

    HRESULT set_name(const WCHAR *name)
    {
        if (!name) {
            set(kDebugObjectNameW, 0, nullptr);
            return S_OK;
        }
        size_t n = 0;
        while (name[n])
            n++;
        set(kDebugObjectNameW, (UINT)((n + 1) * sizeof(WCHAR)), name);
        return S_OK;
    }

private:
    struct Entry {
        GUID guid;
        bool is_iface = false;
        IUnknown *iface = nullptr;
        std::vector<uint8_t> bytes;
    };
    Entry *find(REFGUID g)
    {
        for (auto &e : entries_)
            if (IsEqualGUID(e.guid, g))
                return &e;
        return nullptr;
    }
    /* The entry for g, emptied (releasing an interface it held). */
    Entry &slot(REFGUID g)
    {
        if (Entry *e = find(g)) {
            if (e->iface) {
                e->iface->Release();
                e->iface = nullptr;
            }
            e->is_iface = false;
            e->bytes.clear();
            return *e;
        }
        entries_.push_back(Entry{ g });
        return entries_.back();
    }
    bool erase(REFGUID g)
    {
        for (size_t i = 0; i < entries_.size(); i++) {
            if (IsEqualGUID(entries_[i].guid, g)) {
                if (entries_[i].iface)
                    entries_[i].iface->Release();
                entries_.erase(entries_.begin() + i);
                return true;
            }
        }
        return false;
    }

    SRWLOCK lock_ = SRWLOCK_INIT;
    std::vector<Entry> entries_;
};

} // namespace m4dx
