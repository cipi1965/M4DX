/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * A fence Signal must become visible once the work before it is done, even when the same queue then waits for a value
 * the app only signals after it has seen that fence (legal D3D12: the Signal precedes the Wait on the queue).
 * Metal 4 holds back the commit feedback of a command buffer still running when a later waitForEvent is encoded on its
 * queue, until that wait ends (bench/fwdhold.m, native). M4DX_GPU_EVENT took fence values and the queue
 * timeline from commit feedback, so such a fence never completed: the app waited for it, Metal dropped the GPU wait
 * after 4 s, and the work behind the Wait ran before what it waited for (main 5ea3db2 on the M5 Max: every round 4 s and
 * stale; with M4DX_GPU_EVENT=0 every round passes). Likely Hellblade's async-compute GPU page faults on the M2 Pro.
 * Round r:
 *   DIRECT:  list (slow: A[0] = r after ~20-35 ms); Signal(F1, r); Wait(F2, r); list OUT[r] = B[0]; Signal(F3, r)
 *   CPU:     wait for F1 >= r (up to 6 s)
 *   COMPUTE: list B[0] = r; Signal(F2, r)
 * Expected: F1 reaches r within 1 s of the call (it needs only the slow list), OUT[r] = r (the DIRECT list after the
 * Wait read B after the COMPUTE list wrote it).
 * Usage: waitfeedbacktest.exe <dir with dispatch_*.dxil (tests/sync)> [rounds]
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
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

static void uav_barrier(ID3D12GraphicsCommandList *l)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    l->ResourceBarrier(1, &rb);
}

enum { P_SLOW_WRITE, P_WRITE, P_COPY, P_COUNT };
static const char *names[P_COUNT] = { "slowwrite", "write", "copy" };

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const UINT N = argc > 2 ? (UINT)std::atoi(argv[2]) : 4;
    if (N < 1 || N > 200) { std::printf("FAIL: rounds must be 1..200\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    ID3D12CommandQueue *qd, *qc;
    D3D12_COMMAND_QUEUE_DESC qdd = {}; qdd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qdd, __uuidof(ID3D12CommandQueue), (void **)&qd));
    D3D12_COMMAND_QUEUE_DESC qcd = {}; qcd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    CHECK(dev->CreateCommandQueue(&qcd, __uuidof(ID3D12CommandQueue), (void **)&qc));

    /* The root signature of dispatchordertest (dispatch.hlsl): b0 constant, root UAVs u0 and u1 (t0 and the table unused). */
    D3D12_DESCRIPTOR_RANGE1 range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 2, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[5] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[3].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[3].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[4].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[4].DescriptorTable = { 1, &range };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 5, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    ID3D12PipelineState *pso[P_COUNT];
    for (int i = 0; i < P_COUNT; i++) {
        auto cs = read_file(dir + "/dispatch_" + names[i] + "_cs.dxil");
        if (cs.empty()) { std::printf("FAIL: cannot read %s/dispatch_%s_cs.dxil\n", dir.c_str(), names[i]); return 1; }
        D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
        cd.pRootSignature = rs;
        cd.CS = { cs.data(), cs.size() };
        CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }

    ID3D12Resource *abuf = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *bbuf = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 1024, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 1024, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!abuf || !bbuf || !out || !readback) { std::printf("FAIL: buffer creation\n"); return 1; }
    ID3D12Fence *f1, *f2, *f3;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f1));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f2));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f3));

    std::vector<ID3D12CommandAllocator *> allocs;
    auto new_list = [&](D3D12_COMMAND_LIST_TYPE t) -> ID3D12GraphicsCommandList * {
        ID3D12CommandAllocator *a = nullptr; ID3D12GraphicsCommandList *l = nullptr;
        if (FAILED(dev->CreateCommandAllocator(t, __uuidof(ID3D12CommandAllocator), (void **)&a))) return nullptr;
        if (FAILED(dev->CreateCommandList(0, t, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l))) return nullptr;
        allocs.push_back(a);
        l->SetComputeRootSignature(rs);
        return l;
    };
    auto run = [&](ID3D12GraphicsCommandList *l, int p, UINT value, ID3D12Resource *u0, ID3D12Resource *u1) {
        l->SetPipelineState(pso[p]);
        l->SetComputeRoot32BitConstant(0, value, 0);
        l->SetComputeRootUnorderedAccessView(1, u0->GetGPUVirtualAddress());
        l->SetComputeRootUnorderedAccessView(2, (u1 ? u1 : u0)->GetGPUVirtualAddress());
        l->SetComputeRootShaderResourceView(3, u0->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
    };
    auto exec = [](ID3D12CommandQueue *q, ID3D12GraphicsCommandList *l) {
        ID3D12CommandList *ls[] = { l };
        q->ExecuteCommandLists(1, ls);
    };

    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT late = 0, bad = 0;
    DWORD worst = 0;
    for (UINT r = 1; r <= N; r++) {
        ID3D12GraphicsCommandList *slow = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
        ID3D12GraphicsCommandList *copy = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
        ID3D12GraphicsCommandList *write = new_list(D3D12_COMMAND_LIST_TYPE_COMPUTE);
        if (!slow || !copy || !write) { std::printf("FAIL: command list\n"); return 1; }
        for (int i = 0; i < 6; i++) { run(slow, P_SLOW_WRITE, r, abuf, nullptr); uav_barrier(slow); }
        CHECK(slow->Close());
        run(copy, P_COPY, r, out, bbuf);
        CHECK(copy->Close());
        run(write, P_WRITE, r, bbuf, nullptr);
        CHECK(write->Close());

        exec(qd, slow);
        CHECK(qd->Signal(f1, r));
        CHECK(qd->Wait(f2, r));     /* a value nobody has signalled yet: the app signals it once it has seen F1 */
        exec(qd, copy);
        CHECK(qd->Signal(f3, r));

        DWORD t0 = GetTickCount();
        if (f1->GetCompletedValue() < r) {
            CHECK(f1->SetEventOnCompletion(r, ev));
            WaitForSingleObject(ev, 6000);
        }
        DWORD dt = GetTickCount() - t0;
        if (dt > worst) worst = dt;
        if (f1->GetCompletedValue() < r || dt > 1000) {
            if (late < 8) std::printf("  round %u: the DIRECT queue's Signal(F1, %u) took %lu ms to complete (its slow list ~20-35 ms)\n", r, r, (unsigned long)dt);
            late++;
        }
        exec(qc, write);
        CHECK(qc->Signal(f2, r));
        if (f3->GetCompletedValue() < r) {
            CHECK(f3->SetEventOnCompletion(r, ev));
            if (WaitForSingleObject(ev, 20000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout in round %u\n", r); return 1; }
        }
    }

    ID3D12GraphicsCommandList *rb = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
    D3D12_RESOURCE_BARRIER tb = {};
    tb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    tb.Transition = { out, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE };
    rb->ResourceBarrier(1, &tb);
    rb->CopyBufferRegion(readback, 0, out, 0, 1024);
    CHECK(rb->Close());
    exec(qd, rb);
    CHECK(qd->Signal(f3, N + 1));
    CHECK(f3->SetEventOnCompletion(N + 1, ev));
    if (WaitForSingleObject(ev, 20000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (readback)\n"); return 1; }
    UINT *o = nullptr;
    D3D12_RANGE rr = { 0, 1024 };
    CHECK(readback->Map(0, &rr, (void **)&o));
    for (UINT r = 1; r <= N; r++)
        if (o[r] != r) {
            if (bad < 8) std::printf("  round %u: the DIRECT list after Wait(F2, %u) read %u, expected %u (it ran before the COMPUTE list)\n", r, r, o[r], r);
            bad++;
        }
    readback->Unmap(0, nullptr);
    if (late || bad) {
        std::printf("FAIL (%u of %u rounds with a late fence, worst %lu ms; %u stale reads)\n", late, N, (unsigned long)worst, bad);
        return 1;
    }
    std::printf("PASS: %u rounds (fence after the slow list in at most %lu ms)\n", N, (unsigned long)worst);
    return 0;
}
