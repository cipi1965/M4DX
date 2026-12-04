/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * P2 test: compute. Root signature with a root constant (b0), an SRV table (t0, structured
 * buffer) and a root UAV (u0). Two dispatches into the same UAV with different root constants,
 * a UAV barrier between them, then a copy to a readback heap:
 *   out = 0;  out[i] += in[i] * 2;  out[i] += in[i] * 3   =>  out[i] = 5 * in[i]
 * Usage: computetest.exe <dir with compute_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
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

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/compute_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[1].DescriptorTable = { 1, &srv_range };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {};
    pd.pRootSignature = rs;
    pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    const UINT N = 256, BYTES = N * 4;
    ID3D12Resource *upload = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 2 * BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *in = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!upload || !in || !out || !readback) { std::printf("FAIL: buffer creation\n"); return 1; }
    uint32_t *m; CHECK(upload->Map(0, nullptr, (void **)&m));
    for (UINT i = 0; i < N; i++) { m[i] = i + 1; m[N + i] = 0; }
    upload->Unmap(0, nullptr);

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 8;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = DXGI_FORMAT_UNKNOWN; srv.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
    srv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srv.Buffer.NumElements = N; srv.Buffer.StructureByteStride = 4;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu = heap->GetCPUDescriptorHandleForHeapStart(); cpu.ptr += 3 * inc;
    D3D12_GPU_DESCRIPTOR_HANDLE gpu = heap->GetGPUDescriptorHandleForHeapStart(); gpu.ptr += 3 * inc;
    dev->CreateShaderResourceView(in, &srv, cpu);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));

    list->CopyBufferRegion(in, 0, upload, 0, BYTES);
    list->CopyBufferRegion(out, 0, upload, BYTES, BYTES);
    D3D12_RESOURCE_BARRIER b[2] = {};
    for (int i = 0; i < 2; i++) {
        b[i].Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b[i].Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b[i].Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
    }
    b[0].Transition.pResource = in; b[0].Transition.StateAfter = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    b[1].Transition.pResource = out; b[1].Transition.StateAfter = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
    list->ResourceBarrier(2, b);
    list->SetComputeRootSignature(rs);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootDescriptorTable(1, gpu);
    list->SetComputeRootUnorderedAccessView(2, out->GetGPUVirtualAddress());
    list->SetComputeRoot32BitConstant(0, 2, 0);
    list->Dispatch(N / 64, 1, 1);
    D3D12_RESOURCE_BARRIER uav = {}; uav.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV; uav.UAV.pResource = out;
    list->ResourceBarrier(1, &uav);
    list->SetComputeRoot32BitConstant(0, 3, 0);
    list->Dispatch(N / 64, 1, 1);
    b[1].Transition.StateBefore = D3D12_RESOURCE_STATE_UNORDERED_ACCESS; b[1].Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
    list->ResourceBarrier(1, &b[1]);
    list->CopyBufferRegion(readback, 0, out, 0, BYTES);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }

    uint32_t *r; CHECK(readback->Map(0, nullptr, (void **)&r));
    UINT bad = 0;
    for (UINT i = 0; i < N; i++)
        if (r[i] != 5 * (i + 1)) {
            if (bad < 5) std::printf("  out[%u] = %u, expected %u\n", i, r[i], 5 * (i + 1));
            bad++;
        }
    std::printf("out[0..3] = %u %u %u %u, out[255] = %u (expect 5 10 15 20, 1280)\n", r[0], r[1], r[2], r[3], r[255]);
    readback->Unmap(0, nullptr);
    std::printf("%s (%u wrong of %u)\n", bad ? "FAIL" : "PASS", bad, N);
    return bad ? 1 : 0;
}
