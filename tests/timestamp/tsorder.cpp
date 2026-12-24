/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Ordering of timestamp resolves that M4DX defers to the end of a command buffer (timestamps.rs),
 * all in one command list:
 *  A. ResolveQueryData into a CUSTOM write-back buffer, then a GPU copy that reads it: the copy must
 *     see the timestamp (CUSTOM heaps may be read by the GPU, so that resolve can't wait for the end).
 *  B. ResolveQueryData into a READBACK buffer, then CopyBufferRegion into the same bytes: the copy's
 *     value must win.
 *  C. ResolveQueryData into a READBACK buffer, then WriteBufferImmediate into its low dword: the
 *     immediate value must win.
 *  D. ResolveQueryData of two timestamps around a dispatch into READBACK (deferred): t0 < t1, both
 *     inside the calibration window.
 * Then across command lists (M4DX_TS_MODE=cpu keeps a timestamp only in the counter heap until a reader
 * needs it), in two more lists submitted together after the first one completed:
 *  E. ResolveQueryData of t0, t1 again (written by the first list) into READBACK: the same values.
 *  F. ResolveQueryData of t1 into the CUSTOM buffer, then a GPU copy of it into READBACK: t1.
 *  G. EndQuery in one list, ResolveQueryData of it in the next (READBACK, and CUSTOM + GPU copy): the
 *     same value, after t1.
 * Then 20 times, one call of seven lists (with M4DX_QUEUE_THREADS > 1 the lists of a call are encoded in
 * chunks on several threads and committed in order; M4DX_QUEUE_PAR_CHUNKS=64 cuts at every list):
 *  H. EndQuery after a long list, ResolveQueryData of it into READBACK in the next list: after t1.
 *  I. ResolveQueryData into READBACK, then a copy into the same bytes in a later list: the copy wins.
 *  J. A copy into READBACK, then ResolveQueryData into the same bytes in a later list: the timestamp wins.
 *  K. The entry of H written again after a dispatch, resolved into READBACK and into CUSTOM + GPU copy in
 *     a later list: the same value, after H.
 * Then 20 times, two calls back to back:
 *  L. Dispatches and EndQuery in one call; the next call has only ResolveQueryData of it into READBACK (done on
 *     the CPU with M4DX_TS_MODE=cpu, so with M4DX_ECL_FOLD=1 its command buffer has nothing that waits for the first
 *     call: M4DX_PASSLOG `X k`): a new value each time, the one a third call resolves after both completed.
 * Usage: tsordertest.exe <dir with sync_write_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static std::vector<char> read_file(const std::string &p)
{
    std::vector<char> v;
    if (FILE *f = std::fopen(p.c_str(), "rb")) {
        char b[4096]; size_t n;
        while ((n = std::fread(b, 1, sizeof(b), f)) > 0) v.insert(v.end(), b, b + n);
        std::fclose(f);
    }
    return v;
}

static ID3D12Resource *make_buffer(ID3D12Device *dev, const D3D12_HEAP_PROPERTIES &hp, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; bd.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static D3D12_HEAP_PROPERTIES heap(D3D12_HEAP_TYPE t)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    return hp;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/sync_write_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/sync_write_cs.dxil\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = rs;
    cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso));

    D3D12_QUERY_HEAP_DESC qhd = {}; qhd.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP; qhd.Count = 8;
    ID3D12QueryHeap *qh; CHECK(dev->CreateQueryHeap(&qhd, __uuidof(ID3D12QueryHeap), (void **)&qh));
    D3D12_HEAP_PROPERTIES custom = heap(D3D12_HEAP_TYPE_CUSTOM);
    custom.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_WRITE_BACK;
    custom.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
    ID3D12Resource *uav = make_buffer(dev, heap(D3D12_HEAP_TYPE_DEFAULT), 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *cbuf = make_buffer(dev, custom, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *upload = make_buffer(dev, heap(D3D12_HEAP_TYPE_UPLOAD), 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *readback = make_buffer(dev, heap(D3D12_HEAP_TYPE_READBACK), 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!uav || !cbuf || !upload || !readback) { std::printf("FAIL: buffer creation\n"); return 1; }
    const UINT64 magic = 0x1122334455667788ull;
    const UINT32 imm = 0xcafef00du;
    UINT64 *u; CHECK(upload->Map(0, nullptr, (void **)&u)); u[0] = magic; upload->Unmap(0, nullptr);
    UINT64 *z; CHECK(cbuf->Map(0, nullptr, (void **)&z)); z[0] = 0; cbuf->Unmap(0, nullptr);
    CHECK(readback->Map(0, nullptr, (void **)&z)); for (int i = 0; i < 32; i++) z[i] = 0; readback->Unmap(0, nullptr);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList2 *list;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList2), (void **)&list));
    // D: readback[0..1] = t0, t1 around a slow dispatch.
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0);
    list->SetComputeRootSignature(rs);
    list->SetPipelineState(pso);
    list->SetComputeRoot32BitConstant(0, 1, 0);
    list->SetComputeRootUnorderedAccessView(1, uav->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, readback, 0);
    // A: custom[0] = t2, then readback[4] = custom[0] on the GPU.
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 2);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 2, 1, cbuf, 0);
    D3D12_RESOURCE_BARRIER b = {};
    b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    b.Transition.pResource = cbuf;
    b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
    b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
    list->ResourceBarrier(1, &b);
    list->CopyBufferRegion(readback, 32, cbuf, 0, 8);
    // B: readback[8] = t3, then overwritten with magic by a copy.
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 3);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 3, 1, readback, 64);
    list->CopyBufferRegion(readback, 64, upload, 0, 8);
    // C: readback[12] = t4, then its low dword overwritten by WriteBufferImmediate.
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 4);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 4, 1, readback, 96);
    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER wp = { readback->GetGPUVirtualAddress() + 96, imm };
    list->WriteBufferImmediate(1, &wp, nullptr);
    CHECK(list->Close());

    UINT64 freq = 0, cal_gpu0, cal_cpu0, cal_gpu1, cal_cpu1;
    CHECK(queue->GetTimestampFrequency(&freq));
    CHECK(queue->GetClockCalibration(&cal_gpu0, &cal_cpu0));
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout\n"); return 1; }
    CHECK(queue->GetClockCalibration(&cal_gpu1, &cal_cpu1));

    UINT64 *r; CHECK(readback->Map(0, nullptr, (void **)&r));
    UINT64 t0 = r[0], t1 = r[1], a_copy = r[4], b_val = r[8], c_val = r[12];
    readback->Unmap(0, nullptr);
    UINT64 *c; CHECK(cbuf->Map(0, nullptr, (void **)&c));
    UINT64 a_custom = c[0];
    cbuf->Unmap(0, nullptr);

    ID3D12CommandAllocator *alloc2, *alloc3;
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc2));
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc3));
    ID3D12GraphicsCommandList2 *l2, *l3;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc2, nullptr, __uuidof(ID3D12GraphicsCommandList2), (void **)&l2));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc3, nullptr, __uuidof(ID3D12GraphicsCommandList2), (void **)&l3));
    // E, F (cbuf is in COPY_SOURCE now).
    l2->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, readback, 128);
    b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_SOURCE;
    b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_DEST;
    l2->ResourceBarrier(1, &b);
    l2->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 1, 1, cbuf, 0);
    // G: written here, resolved in l3.
    l2->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5);
    CHECK(l2->Close());
    l3->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5, 1, readback, 200);
    l3->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5, 1, cbuf, 8);
    b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
    b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
    l3->ResourceBarrier(1, &b);
    l3->CopyBufferRegion(readback, 176, cbuf, 0, 16);
    CHECK(l3->Close());
    ID3D12CommandList *lists2[] = { l2, l3 };
    queue->ExecuteCommandLists(2, lists2);
    CHECK(queue->Signal(fence, 2));
    CHECK(fence->SetEventOnCompletion(2, ev));
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (2)\n"); return 1; }
    CHECK(readback->Map(0, nullptr, (void **)&r));
    UINT64 e0 = r[16], e1 = r[17], f_val = r[22], g_copy = r[23], g_rb = r[25];
    readback->Unmap(0, nullptr);
    // H-K: readback[27..31], 20 calls of seven lists.
    const int NH = 7;
    ID3D12CommandAllocator *ha[NH];
    ID3D12GraphicsCommandList2 *hl[NH];
    for (int i = 0; i < NH; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&ha[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, ha[i], nullptr, __uuidof(ID3D12GraphicsCommandList2), (void **)&hl[i]));
        CHECK(hl[i]->Close());
    }
    auto dispatches = [&](ID3D12GraphicsCommandList2 *l, int n) {
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso);
        l->SetComputeRoot32BitConstant(0, 1, 0);
        l->SetComputeRootUnorderedAccessView(1, uav->GetGPUVirtualAddress());
        for (int i = 0; i < n; i++) {
            l->Dispatch(1, 1, 1);
            D3D12_RESOURCE_BARRIER ub = {};
            ub.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
            ub.UAV.pResource = uav;
            l->ResourceBarrier(1, &ub);
        }
    };
    int bad_h = 0;
    for (int it = 0; it < 20 && !bad_h; it++) {
        CHECK(readback->Map(0, nullptr, (void **)&z)); for (int i = 27; i < 32; i++) z[i] = 0; readback->Unmap(0, nullptr);
        for (int i = 0; i < NH; i++) { CHECK(ha[i]->Reset()); CHECK(hl[i]->Reset(ha[i], nullptr)); }
        dispatches(hl[0], 8); // each spins 400k iterations (~6-12 ms): hundreds would trip the GPU watchdog
        hl[0]->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6);
        hl[1]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6, 1, readback, 216);
        hl[1]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6, 1, readback, 224);
        hl[2]->CopyBufferRegion(readback, 224, upload, 0, 8);
        hl[2]->CopyBufferRegion(readback, 232, upload, 0, 8);
        hl[3]->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 7);
        hl[4]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 7, 1, readback, 232);
        dispatches(hl[5], 1);
        hl[5]->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6);
        hl[6]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6, 1, readback, 240);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_SOURCE;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_DEST;
        hl[6]->ResourceBarrier(1, &b);
        hl[6]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 6, 1, cbuf, 16);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
        hl[6]->ResourceBarrier(1, &b);
        hl[6]->CopyBufferRegion(readback, 248, cbuf, 16, 8);
        for (int i = 0; i < NH; i++) CHECK(hl[i]->Close());
        ID3D12CommandList *hls[NH];
        for (int i = 0; i < NH; i++) hls[i] = hl[i];
        queue->ExecuteCommandLists(NH, hls);
        CHECK(queue->Signal(fence, 3 + it));
        CHECK(fence->SetEventOnCompletion(3 + it, ev));
        if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (H)\n"); return 1; }
        CHECK(readback->Map(0, nullptr, (void **)&r));
        UINT64 h = r[27], i_val = r[28], j = r[29], k = r[30], k_copy = r[31];
        readback->Unmap(0, nullptr);
        if (it == 0)
            std::printf("H: %llu I: %016llx J: %llu K: %llu, GPU copy %llu\n", (unsigned long long)h, (unsigned long long)i_val,
                        (unsigned long long)j, (unsigned long long)k, (unsigned long long)k_copy);
        if (!(h > t1)) { std::printf("  H (call %d): a timestamp from the previous list resolved wrong: %llu\n", it, (unsigned long long)h); bad_h++; }
        if (i_val != magic) { std::printf("  I (call %d): the resolve overwrote a copy in a later list\n", it); bad_h++; }
        if (j == magic || j < h) { std::printf("  J (call %d): a copy in an earlier list won over the resolve: %llu\n", it, (unsigned long long)j); bad_h++; }
        if (!(k > h) || k < j || k_copy != k) { std::printf("  K (call %d): the rewritten entry resolved wrong: %llu, copy %llu\n", it, (unsigned long long)k, (unsigned long long)k_copy); bad_h++; }
    }
    // L: readback[24], and [26] resolved again once both calls completed. The fence is at 22.
    int bad_l = 0;
    UINT64 last_l = 0, fence_v = 22;
    for (int it = 0; it < 20 && !bad_l; it++) {
        CHECK(readback->Map(0, nullptr, (void **)&z)); z[24] = z[26] = 0; readback->Unmap(0, nullptr);
        for (int i = 0; i < 3; i++) { CHECK(ha[i]->Reset()); CHECK(hl[i]->Reset(ha[i], nullptr)); }
        dispatches(hl[0], 2);
        hl[0]->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5);
        hl[1]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5, 1, readback, 192);
        hl[2]->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 5, 1, readback, 208);
        for (int i = 0; i < 3; i++) CHECK(hl[i]->Close());
        ID3D12CommandList *c1[] = { hl[0] }, *c2[] = { hl[1] }, *c3[] = { hl[2] };
        queue->ExecuteCommandLists(1, c1);
        queue->ExecuteCommandLists(1, c2);
        CHECK(queue->Signal(fence, ++fence_v));
        CHECK(fence->SetEventOnCompletion(fence_v, ev));
        if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (L)\n"); return 1; }
        CHECK(readback->Map(0, nullptr, (void **)&r));
        UINT64 l = r[24];
        readback->Unmap(0, nullptr);
        queue->ExecuteCommandLists(1, c3);
        CHECK(queue->Signal(fence, ++fence_v));
        CHECK(fence->SetEventOnCompletion(fence_v, ev));
        if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (L, again)\n"); return 1; }
        CHECK(readback->Map(0, nullptr, (void **)&r));
        UINT64 again = r[26];
        readback->Unmap(0, nullptr);
        if (it == 0) std::printf("L: %llu, again %llu\n", (unsigned long long)l, (unsigned long long)again);
        if (!(l > t1) || l <= last_l || l != again) {
            std::printf("  L (round %d): a call with only the resolve read %llu, later %llu (the round before: %llu)\n", it,
                        (unsigned long long)l, (unsigned long long)again, (unsigned long long)last_l);
            bad_l++;
        }
        last_l = l;
    }

    std::printf("D: t0 %llu t1 %llu (calibration %llu..%llu)\n", (unsigned long long)t0, (unsigned long long)t1,
                (unsigned long long)cal_gpu0, (unsigned long long)cal_gpu1);
    std::printf("A: custom %llu, GPU copy of it %llu\n", (unsigned long long)a_custom, (unsigned long long)a_copy);
    std::printf("B: %016llx (want %016llx)\n", (unsigned long long)b_val, (unsigned long long)magic);
    std::printf("C: low dword %08x (want %08x)\n", (unsigned)(c_val & 0xffffffffu), imm);
    std::printf("E: %llu %llu, F: %llu, G: readback %llu, GPU copy %llu\n", (unsigned long long)e0, (unsigned long long)e1,
                (unsigned long long)f_val, (unsigned long long)g_rb, (unsigned long long)g_copy);
    int bad = 0;
    if (e0 != t0 || e1 != t1) { std::printf("  E: a later list read other values\n"); bad++; }
    if (f_val != t1) { std::printf("  F: the GPU read of the CUSTOM buffer in a later list missed the timestamp\n"); bad++; }
    if (!g_rb || g_rb != g_copy || g_rb <= t1) { std::printf("  G: a timestamp from the previous list resolved wrong\n"); bad++; }
    if (!(t0 && t0 < t1 && t0 >= cal_gpu0 && t1 <= cal_gpu1)) { std::printf("  D: timestamps out of order or outside calibration\n"); bad++; }
    if (!a_custom || a_copy != a_custom || a_custom < t1 || a_custom > cal_gpu1) { std::printf("  A: the GPU read of the CUSTOM buffer missed the timestamp\n"); bad++; }
    if (b_val != magic) { std::printf("  B: the deferred resolve overwrote the later copy\n"); bad++; }
    if ((UINT32)(c_val & 0xffffffffu) != imm) { std::printf("  C: the deferred resolve overwrote the later immediate write\n"); bad++; }
    if (bad || bad_h || bad_l) { std::printf("FAIL\n"); return 1; }
    std::printf("PASS\n");
    return 0;
}
