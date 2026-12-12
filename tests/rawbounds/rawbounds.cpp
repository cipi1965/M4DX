/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Out-of-bounds raw and structured buffer accesses through descriptor-table views: the robust buffer access
 * D3D12 defines (MSC checks only an access's start; M4DX's RAW_BOUNDS DXIL rewrite adds the rest).
 *   raw loads:   the components of a vector load past the view's end read 0, the others the data;
 *   raw stores:  the components past the end are dropped, the others written;
 *   structured:  an element past the view reads 0 / is dropped (the shader's stride matches the view's);
 *   atomics:     out of range: no write, the returned value is 0.
 * Plus two undefined cases (a raw view used as a stride-16 structured buffer, element 1 straddling the end):
 * the store must not write past the view (memory safety, checked), and how the straddling load/store's
 * in-range components behave (per component, whole vector, or unchecked) is printed, not checked.
 * One thread (rawbounds.hlsl, compiled with dxc -T cs_6_0: the same dx.op.bufferLoad/bufferStore ops dxilconv makes
 * of SM 5.0 ld_raw/ld_structured/store_*, so it takes the path of DXBC games). A runtime DXBC build isn't possible:
 * Wine's d3dcompiler_47 (vkd3d-shader) can't compile structured stores or RWByteAddressBuffer atomics yet.
 * Usage: rawboundstest.exe <dir with rawbounds_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdint>
#include <cstring>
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; bd.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

static const uint32_t SENT = 0xAAAAAAAAu, OUTINIT = 0xEEEEEEEEu;
static uint32_t A(uint32_t i) { return 0x100 + i; }

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    std::vector<char> cs = read_file(dir + "/rawbounds_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read rawbounds_cs.dxil from %s\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE1 ranges[2] = {
        { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 3, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE, 0 },
        { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 5, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE, 3 },
    };
    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[1].DescriptorTable = { 2, ranges };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {};
    pd.pRootSignature = rs;
    pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    const UINT NA = 64, NB = 256, NO = 64;
    ID3D12Resource *upload = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, (NA + NB + NO) * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *a = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, NA * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *b = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, NB * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *o = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, NO * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, (NB + NO) * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!upload || !a || !b || !o || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }
    uint32_t *m; CHECK(upload->Map(0, nullptr, (void **)&m));
    for (UINT i = 0; i < NA; i++) m[i] = A(i);
    for (UINT i = 0; i < NB; i++) m[NA + i] = SENT;
    for (UINT i = 0; i < NO; i++) m[NA + NB + i] = OUTINIT;
    upload->Unmap(0, nullptr);

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 8;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu0 = heap->GetCPUDescriptorHandleForHeapStart();
    auto at = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = cpu0; h.ptr += i * inc; return h; };
    auto srv = [&](UINT slot, UINT first, UINT n, UINT stride) {
        D3D12_SHADER_RESOURCE_VIEW_DESC d = {};
        d.ViewDimension = D3D12_SRV_DIMENSION_BUFFER; d.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        d.Format = stride ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
        d.Buffer.FirstElement = first; d.Buffer.NumElements = n; d.Buffer.StructureByteStride = stride;
        d.Buffer.Flags = stride ? D3D12_BUFFER_SRV_FLAG_NONE : D3D12_BUFFER_SRV_FLAG_RAW;
        dev->CreateShaderResourceView(a, &d, at(slot));
    };
    auto uav = [&](ID3D12Resource *r, UINT slot, UINT first, UINT n, UINT stride) {
        D3D12_UNORDERED_ACCESS_VIEW_DESC d = {};
        d.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
        d.Format = stride ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
        d.Buffer.FirstElement = first; d.Buffer.NumElements = n; d.Buffer.StructureByteStride = stride;
        d.Buffer.Flags = stride ? D3D12_BUFFER_UAV_FLAG_NONE : D3D12_BUFFER_UAV_FLAG_RAW;
        dev->CreateUnorderedAccessView(r, nullptr, &d, at(slot));
    };
    srv(0, 0, 7, 0);     // T0: A0..A6 raw
    srv(1, 0, 3, 16);    // T1: A0..A11 as 3 uint4
    srv(2, 0, 7, 0);     // T2: A0..A6 raw, read as uint4 structured (undefined)
    uav(b, 3, 16, 7, 0); // U0: B16..B22 raw
    uav(b, 4, 8, 3, 16); // U1: B32..B43 as 3 uint4
    uav(b, 5, 64, 5, 4); // U2: B64..B68 as uint
    uav(b, 6, 96, 7, 0); // U3: B96..B102 raw, written as uint4 structured (undefined)
    uav(o, 7, 0, NO, 0); // U4: output

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->CopyBufferRegion(a, 0, upload, 0, NA * 4);
    list->CopyBufferRegion(b, 0, upload, NA * 4, NB * 4);
    list->CopyBufferRegion(o, 0, upload, (NA + NB) * 4, NO * 4);
    transition(list, a, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    transition(list, b, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    transition(list, o, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    list->SetComputeRootSignature(rs);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRoot32BitConstant(0, 0, 0);
    list->SetComputeRootDescriptorTable(1, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(1, 1, 1);
    transition(list, b, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    transition(list, o, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(rb, 0, b, 0, NB * 4);
    list->CopyBufferRegion(rb, NB * 4, o, 0, NO * 4);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }

    uint32_t *r; CHECK(rb->Map(0, nullptr, (void **)&r));
    const uint32_t *B = r, *O = r + NB;
    // Expected B: sentinel everywhere except what the defined accesses write.
    std::vector<uint32_t> eb(NB, SENT);
    eb[16] = 0xC0; eb[17] = 0xC1; eb[18] = 0xC2;
    eb[19] = SENT + 5;
    eb[20] = 0xB0; eb[21] = 0xB1; eb[22] = 0xB2;
    eb[36] = 0xE0; eb[37] = 0xE1; eb[38] = 0xE2; eb[39] = 0xE3;
    eb[41] = 0x60; eb[42] = 0x61;
    eb[68] = SENT + 7;
    // Expected output dwords (OUTINIT where nothing is written).
    std::vector<uint32_t> eo(NO, OUTINIT);
    const uint32_t e0[] = { A(4), A(5), A(6), 0,  0, 0, 0, 0,  A(0), A(1), A(2), A(3),  A(6), 0,  A(5), A(6), 0,  A(6), 0 };
    for (UINT i = 0; i < sizeof(e0) / 4; i++) eo[i] = e0[i];
    for (UINT i = 0; i < 4; i++) { eo[20 + i] = A(8 + i); eo[24 + i] = 0; }
    eo[32] = SENT; eo[33] = 0; eo[34] = 0; eo[35] = SENT; eo[36] = 0;
    const char *what[NO] = {};
    for (UINT i = 0; i < 4; i++) what[i] = "raw Load4 straddling (A4 A5 A6 0)";
    for (UINT i = 4; i < 8; i++) what[i] = "raw Load4 past the end";
    for (UINT i = 8; i < 12; i++) what[i] = "raw Load4 in range";
    what[12] = what[13] = "raw Load2 straddling"; what[14] = what[15] = what[16] = "raw Load3 straddling";
    what[17] = "raw Load in range"; what[18] = "raw Load past the end";
    for (UINT i = 20; i < 24; i++) what[i] = "structured load in range";
    for (UINT i = 24; i < 28; i++) what[i] = "structured load past the end";
    what[32] = "raw atomic in range (old value)"; what[33] = "raw atomic past the end (returns 0)";
    what[34] = "raw compare-exchange past the end (returns 0)"; what[35] = "structured atomic in range (old value)";
    what[36] = "structured atomic past the end (returns 0)";
    UINT bad = 0;
    for (UINT i = 0; i < NO; i++) {
        if (i >= 28 && i < 32) continue; // undefined case, below
        if (O[i] != eo[i]) {
            if (bad < 12) std::printf("  out[%u] = %#x, expected %#x (%s)\n", i, O[i], eo[i], what[i] ? what[i] : "not written");
            bad++;
        }
    }
    for (UINT i = 0; i < NB; i++) {
        if (i >= 100 && i < 103) continue; // undefined case, below
        if (B[i] != eb[i]) {
            if (bad < 12) std::printf("  B[%u] = %#x, expected %#x (%s)\n", i, B[i], eb[i],
                                      i == 23 || i == 24 ? "raw store past the view" : i >= 44 && i < 48 ? "structured store past the view" :
                                      i == 103 ? "undefined structured store wrote past the raw view" : i == 69 ? "structured atomic past the view" : "store");
            bad++;
        }
    }
    // Undefined: raw views used as stride-16 structured, element 1 = bytes 16..31 of a 28-byte view.
    const char *ld = O[28] == A(4) && O[29] == A(5) && O[30] == A(6) && O[31] == 0 ? "per component"
                     : O[28] == 0 && O[29] == 0 && O[30] == 0 && O[31] == 0 ? "whole element (0)"
                     : O[31] == A(7) ? "UNCHECKED (read past the view)" : "other";
    const char *st = B[100] == 0x90 && B[101] == 0x91 && B[102] == 0x92 ? "per component"
                     : B[100] == SENT && B[101] == SENT && B[102] == SENT ? "whole element (dropped)" : "other";
    std::printf("undefined raw-as-structured straddle: load %s, store %s%s\n", ld, st, B[103] != SENT ? ", WROTE PAST THE VIEW" : "");
    rb->Unmap(0, nullptr);
    std::printf("%s (%u wrong)\n", bad ? "FAIL" : "PASS", bad);
    return bad ? 1 : 0;
}
