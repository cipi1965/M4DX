/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * GPU-idle generator for M4DX_IDLE_PROBE: makes the GPU idle on purpose, in one known way per run, so
 * the probe's attribution can be checked (tools/run-tests.sh greps it for the "cpu" case).
 *   cpu      ExecuteCommandLists, then the app spins 2 ms on the CPU outside D3D12: the GPU waits for
 *            the CPU. Expected: cause cpu_late, inflight 0, app out_after_signal.
 *   fence    ExecuteCommandLists, Signal, SetEventOnCompletion(v, nullptr) (blocks), repeat: the GPU
 *            waits for the round trip. Expected: cpu_late, app in_fence_wait / out_after_fence_wait / in_ecl.
 *   gpuwait  ExecuteCommandLists A, queue Wait(f, v), ExecuteCommandLists B, then the app spins 2 ms and
 *            signals f on the CPU: B is committed before the GPU goes idle and waits on the GPU.
 *            Expected: cause gpu_wait, inflight >= 1.
 * Each case runs ~3 s (one probe window). Always PASSes when the D3D12 calls succeed.
 * Usage: idlegaptest.exe <dir with sync_other_cs.dxil> cpu|fence|gpuwait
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

static double now_ms()
{
    static LARGE_INTEGER f;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart * 1000.0 / f.QuadPart;
}

static void spin(double ms)
{
    double end = now_ms() + ms;
    while (now_ms() < end) {}
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const char *mode = argc > 2 ? argv[2] : "cpu";
    auto cs = read_file(dir + "/sync_other_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/sync_other_cs.dxil\n", dir.c_str()); return 1; }

    ID3D12Device *dev;
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    ID3D12CommandQueue *queue;
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs;
    CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = rs;
    cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso;
    CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso));
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 256; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *buf;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&buf));
    ID3D12CommandAllocator *alloc;
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    /* One list, recorded once and executed again and again (allowed once each execution completed
     * on the GPU or, as here, by re-executing a closed list without resetting it). */
    list->SetComputeRootSignature(rs);
    list->SetPipelineState(pso);
    list->SetComputeRoot32BitConstant(0, 1, 0);
    list->SetComputeRootUnorderedAccessView(1, buf->GetGPUVirtualAddress());
    for (int d = 0; d < 2; d++)
        list->Dispatch(1, 1, 1);
    CHECK(list->Close());
    ID3D12CommandList *l[] = { list };
    ID3D12Fence *fence, *gate;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&gate));

    UINT64 v = 0;
    unsigned iters = 0;
    double end = now_ms() + 3000.0;
    while (now_ms() < end) {
        ++v;
        ++iters;
        if (!std::strcmp(mode, "fence")) {
            queue->ExecuteCommandLists(1, l);
            queue->Signal(fence, v);
            fence->SetEventOnCompletion(v, nullptr);
        } else if (!std::strcmp(mode, "gpuwait")) {
            queue->ExecuteCommandLists(1, l);
            queue->Wait(gate, v);
            queue->ExecuteCommandLists(1, l);
            queue->Signal(fence, v);
            spin(2.0);
            gate->Signal(v);
            fence->SetEventOnCompletion(v, nullptr);
        } else {
            queue->ExecuteCommandLists(1, l);
            queue->Signal(fence, v);
            spin(2.0);
            /* keep at most a few submissions ahead */
            if (v > 4) fence->SetEventOnCompletion(v - 4, nullptr);
        }
    }
    queue->Signal(fence, v + 1);
    fence->SetEventOnCompletion(v + 1, nullptr);
    std::printf("PASS: idlegap %s, %u iterations\n", mode, iters);
    return 0;
}
