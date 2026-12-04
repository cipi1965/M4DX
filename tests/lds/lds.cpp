/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Groupshared memory with several arrays (lds_cs.dxil): 64 threads fill four 100-entry arrays in a
 * strided loop, synchronise, and read their own and neighbouring entries.
 * Usage: ldstest.exe <dir with lds_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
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

static ID3D12Resource *buffer(ID3D12Device *dev, D3D12_HEAP_TYPE t, UINT64 size, D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/lds_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read lds_cs.dxil\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    D3D12_ROOT_PARAMETER1 param = {};
    param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; param.Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 1, &param, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));
    ID3D12Resource *out = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 128 * 16, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 128 * 16);
    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetComputeRootSignature(rs);
    list->SetComputeRootUnorderedAccessView(0, out->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->CopyBufferRegion(rb, 0, out, 0, 128 * 16);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }
    float *r; CHECK(rb->Map(0, nullptr, (void **)&r));
    UINT bad = 0;
    for (int gi = 0; gi < 64; gi++) {
        int idx = (gi % 8 + 1) + (gi / 8 + 1) * 10;
        float e[8] = { (float)idx, 1000.0f + idx, 2000.0f + idx, 3000.0f + idx,
                       (float)(idx - 1), 1000.0f + idx + 1, 2000.0f + idx - 10, 3000.0f + idx + 10 };
        for (int k = 0; k < 8; k++)
            if (r[gi * 8 + k] != e[k]) {
                if (bad < 8) std::printf("  thread %d value %d: got %g, expected %g\n", gi, k, r[gi * 8 + k], e[k]);
                bad++;
            }
    }
    rb->Unmap(0, nullptr);
    std::printf("lds: %u of 512 wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
