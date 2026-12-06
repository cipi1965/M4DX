/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Dispatch ordering inside one compute encoder (M4DX_DISPATCH_OVERLAP, research/dispatch_overlap.md).
 * Consecutive dispatches of one command list share a Metal compute encoder; a D3D12 barrier between
 * them must order every dispatch after it that touches what a dispatch before it touched, even when an
 * independent dispatch comes in between (the flag defers the encoder barrier to the first dependent one).
 * Per iteration k, all in one list (one compute encoder):
 *   S1 RAW: slow write A=k; UAV barrier; write B (independent); UAV barrier; copy A -> OUT1[k]  (k)
 *   S2 WAR: write C=k; UAV barrier; slow read C -> OUT2[k]; UAV barrier; write D (independent);
 *           UAV barrier; write C=1000+k                                                       (k)
 *   S3 WAW: slow write A=k; UAV barrier; write A=500+k; UAV barrier; copy A -> OUT3[k]         (500+k)
 *   S4 transition: slow write E=k; E UAV -> NON_PIXEL_SHADER_RESOURCE; copy E (root SRV) -> OUT4[k]
 *           (k); E back to UAV
 *   S5 descriptor table: slow write F=k (table); UAV barrier; write B; UAV barrier; copy F -> OUT5[k]
 *           through the table                                                                 (k)
 *   S6 no barriers: write G0=k; write G1=k (independent, may run concurrently); UAV barrier; copy G0
 *           and G1 -> OUT6[k], OUT7[k]                                                         (k)
 * The races are timing races: a PASS without the barriers is possible, a FAIL is a real bug.
 * Usage: dispatchordertest.exe <dir with dispatch_*.dxil>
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

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

static void uav_barrier(ID3D12GraphicsCommandList *l)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    l->ResourceBarrier(1, &rb);
}

enum { P_SLOW_WRITE, P_WRITE, P_COPY, P_COPY_SRV, P_SLOW_READ, P_SLOW_WRITE_T, P_COPY_T, P_COUNT };
static const char *names[P_COUNT] = { "slowwrite", "write", "copy", "copysrv", "slowread", "slowwritet", "copyt" };

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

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

    const UINT ITER = 16, NBUF = 15;
    enum { A, B, C, D, E, F, G0, G1, OUT1, OUT2, OUT3, OUT4, OUT5, OUT6, OUT7 };
    ID3D12Resource *buf[NBUF];
    for (UINT i = 0; i < NBUF; i++) {
        buf[i] = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        if (!buf[i]) { std::printf("FAIL: buffer creation\n"); return 1; }
    }
    const UINT NOUT = 7;
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, NOUT * 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!readback) { std::printf("FAIL: readback creation\n"); return 1; }

    // Table descriptors: slot 0 = F, slot 1 = OUT5, slot 2 = F. S5 writes F through the table at slot 0
    // (u2 = F) and copies through the table at slot 1 (u2 = OUT5, u3 = F).
    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 4;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    ID3D12Resource *slots[4] = { buf[F], buf[OUT5], buf[F], buf[OUT5] };
    for (UINT i = 0; i < 4; i++) {
        D3D12_UNORDERED_ACCESS_VIEW_DESC ud = {};
        ud.Format = DXGI_FORMAT_R32_TYPELESS; ud.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
        ud.Buffer.NumElements = 64; ud.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
        D3D12_CPU_DESCRIPTOR_HANDLE h = heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * inc;
        dev->CreateUnorderedAccessView(slots[i], nullptr, &ud, h);
    }
    D3D12_GPU_DESCRIPTOR_HANDLE table0 = heap->GetGPUDescriptorHandleForHeapStart(), table1 = table0;
    table1.ptr += inc;

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(rs);
    list->SetComputeRootDescriptorTable(4, table0);
    list->SetComputeRootShaderResourceView(3, buf[E]->GetGPUVirtualAddress());
    auto run = [&](int p, UINT value, ID3D12Resource *u0, ID3D12Resource *u1) {
        list->SetPipelineState(pso[p]);
        list->SetComputeRoot32BitConstant(0, value, 0);
        list->SetComputeRootUnorderedAccessView(1, u0->GetGPUVirtualAddress());
        list->SetComputeRootUnorderedAccessView(2, (u1 ? u1 : u0)->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
    };
    for (UINT k = 1; k <= ITER; k++) {
        // S1
        run(P_SLOW_WRITE, k, buf[A], nullptr);
        uav_barrier(list);
        run(P_WRITE, k, buf[B], nullptr);
        uav_barrier(list);
        run(P_COPY, k, buf[OUT1], buf[A]);
        // S2
        uav_barrier(list);
        run(P_WRITE, k, buf[C], nullptr);
        uav_barrier(list);
        run(P_SLOW_READ, k, buf[OUT2], buf[C]);
        uav_barrier(list);
        run(P_WRITE, k, buf[D], nullptr);
        uav_barrier(list);
        run(P_WRITE, 1000 + k, buf[C], nullptr);
        // S3
        uav_barrier(list);
        run(P_SLOW_WRITE, k, buf[A], nullptr);
        uav_barrier(list);
        run(P_WRITE, 500 + k, buf[A], nullptr);
        uav_barrier(list);
        run(P_COPY, k, buf[OUT3], buf[A]);
        // S4
        uav_barrier(list);
        run(P_SLOW_WRITE, k, buf[E], nullptr);
        transition(list, buf[E], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        run(P_COPY_SRV, k, buf[OUT4], nullptr);
        transition(list, buf[E], D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        // S5
        uav_barrier(list);
        list->SetComputeRootDescriptorTable(4, table0);
        run(P_SLOW_WRITE_T, k, buf[B], nullptr);
        uav_barrier(list);
        run(P_WRITE, k, buf[B], nullptr);
        uav_barrier(list);
        list->SetComputeRootDescriptorTable(4, table1);
        run(P_COPY_T, k, buf[B], nullptr);
        // S6
        uav_barrier(list);
        run(P_WRITE, k, buf[G0], nullptr);
        run(P_WRITE, k, buf[G1], nullptr);
        uav_barrier(list);
        run(P_COPY, k, buf[OUT6], buf[G0]);
        run(P_COPY, k, buf[OUT7], buf[G1]);
        uav_barrier(list);
    }
    for (UINT i = 0; i < NOUT; i++) {
        transition(list, buf[OUT1 + i], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list->CopyBufferRegion(readback, i * 256, buf[OUT1 + i], 0, 256);
    }
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 20000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout\n"); return 1; }

    static const char *what[NOUT] = { "S1 RAW past an independent dispatch", "S2 WAR", "S3 WAW", "S4 UAV->SRV transition",
                                      "S5 descriptor table", "S6 no barrier (G0)", "S6 no barrier (G1)" };
    uint32_t *m; CHECK(readback->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    for (UINT i = 0; i < NOUT; i++)
        for (UINT k = 1; k <= ITER; k++) {
            UINT want = i == 2 ? 500 + k : k, got = m[i * 64 + k];
            if (got != want) {
                std::printf("  %s, iteration %u: %u, expected %u\n", what[i], k, got, want);
                bad++;
            }
        }
    readback->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u checks)\n", bad, NOUT * ITER); return 1; }
    std::printf("PASS\n");
    return 0;
}
