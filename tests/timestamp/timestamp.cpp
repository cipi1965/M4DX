/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Timestamp queries come from the GPU: timestamp, a deliberately slow dispatch (synctest's CSWrite,
 * a 4M-iteration loop), timestamp. The difference must reflect the GPU work (CPU encode-time
 * timestamps were ~0 apart), and the GPU clock must agree with GetClockCalibration.
 * Usage: timestamptest.exe <dir with sync_write_cs.dxil>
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

    D3D12_QUERY_HEAP_DESC qhd = {}; qhd.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP; qhd.Count = 2;
    ID3D12QueryHeap *qh; CHECK(dev->CreateQueryHeap(&qhd, __uuidof(ID3D12QueryHeap), (void **)&qh));
    ID3D12Resource *uav = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!uav || !readback) { std::printf("FAIL: buffer creation\n"); return 1; }

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0);
    list->SetComputeRootSignature(rs);
    list->SetPipelineState(pso);
    list->SetComputeRoot32BitConstant(0, 1, 0);
    list->SetComputeRootUnorderedAccessView(1, uav->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, readback, 0);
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

    UINT64 *t; CHECK(readback->Map(0, nullptr, (void **)&t));
    UINT64 t0 = t[0], t1 = t[1];
    readback->Unmap(0, nullptr);
    double work_ms = t1 > t0 ? (double)(t1 - t0) * 1000.0 / (double)freq : -1.0;
    std::printf("frequency %llu Hz, t0 %llu, t1 %llu, GPU work %.3f ms\n", (unsigned long long)freq,
                (unsigned long long)t0, (unsigned long long)t1, work_ms);
    int bad = 0;
    if (!freq) { std::printf("  timestamp frequency is 0\n"); bad++; }
    if (work_ms < 0.5) { std::printf("  the timestamps don't bracket the GPU work (%.3f ms)\n", work_ms); bad++; }
    if (t0 < cal_gpu0 || t1 > cal_gpu1) {
        std::printf("  timestamps outside the calibration window [%llu, %llu]\n", (unsigned long long)cal_gpu0, (unsigned long long)cal_gpu1);
        bad++;
    }
    if (bad) { std::printf("FAIL\n"); return 1; }
    std::printf("PASS\n");
    return 0;
}
