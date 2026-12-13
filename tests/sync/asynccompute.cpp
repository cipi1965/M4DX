/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Async compute as Unreal Engine 4 drives it with AMD adapter ids: a DIRECT and a COMPUTE queue, ordered by
 * ID3D12CommandQueue::Signal/Wait both ways every frame, with fences the app creates for one frame and releases
 * right after the calls (UE4 creates its compute fences per frame; D3D12 keeps a fence alive while queue operations
 * on it are pending). The waiting queue calls Wait before the other queue calls Signal, so the GPU wait is pending
 * when the fence is released. Frame k, with no CPU wait between frames:
 *   T, U = new fences; A = a buffer placed in a heap at offset (k % 2) * 64 KiB (so frame k + 2 reuses the memory)
 *   DIRECT:  Wait(T, 1); list: OUTD[k] = A[0]; slow B[0] = k
 *   COMPUTE: list: timestamp; OUTC[k] = B[0]; slow A[0] = k (x3); timestamp; resolve the two timestamps
 *   COMPUTE: Signal(T, 1); Wait(U, 1)
 *   DIRECT:  Signal(U, 1)
 *   release T, U, A
 * Expected: OUTD[k] = k (the direct list ran after the compute list), OUTC[k] = k - 1 (the compute list ran after
 * the previous frame's direct list and before this frame's), timestamps non-zero and ordered.
 * A persistent fence pair is also signalled before it is waited on (the other GPU wait path, M4DX_GPU_EVENT).
 * Usage: asynccomputetest.exe <dir with dispatch_*.dxil (tests/sync)> [frames] [keep]
 *   keep: the per-frame fences are released only at the end (the control: the waits then hold on any backend).
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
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

static D3D12_RESOURCE_DESC buffer_desc(UINT64 size, D3D12_RESOURCE_FLAGS flags)
{
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; bd.Flags = flags;
    return bd;
}

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = buffer_desc(size, flags);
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

enum { P_SLOW_WRITE, P_WRITE, P_COPY, P_COUNT };
static const char *names[P_COUNT] = { "slowwrite", "write", "copy" };

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const UINT N = argc > 2 ? (UINT)std::atoi(argv[2]) : 48;
    if (N < 2 || N > 250) { std::printf("FAIL: frames must be 2..250\n"); return 1; }
    const char *km = argc > 3 ? argv[3] : "";
    const bool keep = !std::strcmp(km, "keep"), keep_t = keep || !std::strcmp(km, "keept"), keep_u = keep || !std::strcmp(km, "keepu");
    std::vector<ID3D12Fence *> kept;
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

    /* OUTD, OUTC: one word per frame. B: written by the direct queue, read by the compute queue. */
    ID3D12Resource *outd = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 1024, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *outc = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 1024, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *bbuf = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 2048, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *tsback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, N * 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!outd || !outc || !bbuf || !readback || !tsback) { std::printf("FAIL: buffer creation\n"); return 1; }
    D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 2 * 65536; hd.Properties.Type = D3D12_HEAP_TYPE_DEFAULT; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_QUERY_HEAP_DESC qhd = {}; qhd.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP; qhd.Count = 2 * N;
    ID3D12QueryHeap *qh; CHECK(dev->CreateQueryHeap(&qhd, __uuidof(ID3D12QueryHeap), (void **)&qh));

    ID3D12Fence *fd, *fc; /* persistent: the direct and the compute queue's own fences */
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fd));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fc));

    std::vector<ID3D12CommandAllocator *> allocs;
    std::vector<ID3D12GraphicsCommandList *> lists;
    auto new_list = [&](D3D12_COMMAND_LIST_TYPE t) -> ID3D12GraphicsCommandList * {
        ID3D12CommandAllocator *a = nullptr; ID3D12GraphicsCommandList *l = nullptr;
        if (FAILED(dev->CreateCommandAllocator(t, __uuidof(ID3D12CommandAllocator), (void **)&a))) return nullptr;
        if (FAILED(dev->CreateCommandList(0, t, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l))) return nullptr;
        allocs.push_back(a); lists.push_back(l);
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

    /* B = 0 before frame 1. */
    ID3D12GraphicsCommandList *init = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
    if (!init) { std::printf("FAIL: command list\n"); return 1; }
    run(init, P_WRITE, 0, bbuf, nullptr);
    CHECK(init->Close());
    exec(qd, init);
    CHECK(qd->Signal(fd, 1));
    CHECK(qc->Wait(fd, 1));

    for (UINT k = 1; k <= N; k++) {
        ID3D12Fence *t, *u;
        CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&t));
        CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&u));
        D3D12_RESOURCE_DESC ad = buffer_desc(256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        ID3D12Resource *a;
        CHECK(dev->CreatePlacedResource(heap, (k % 2) * 65536, &ad, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&a));

        ID3D12GraphicsCommandList *ld = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
        ID3D12GraphicsCommandList *lc = new_list(D3D12_COMMAND_LIST_TYPE_COMPUTE);
        if (!ld || !lc) { std::printf("FAIL: command list\n"); return 1; }
        run(ld, P_COPY, k, outd, a);       /* OUTD[k] = A[0] */
        uav_barrier(ld);
        run(ld, P_SLOW_WRITE, k, bbuf, nullptr);
        CHECK(ld->Close());
        lc->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 2 * (k - 1));
        run(lc, P_COPY, k, outc, bbuf);    /* OUTC[k] = B[0] */
        uav_barrier(lc);
        /* An aliasing barrier: A takes over memory frame k - 2's A had. */
        D3D12_RESOURCE_BARRIER ab = {}; ab.Type = D3D12_RESOURCE_BARRIER_TYPE_ALIASING; ab.Aliasing.pResourceAfter = a;
        lc->ResourceBarrier(1, &ab);
        for (int i = 0; i < 3; i++) {
            run(lc, P_SLOW_WRITE, k, a, nullptr);
            uav_barrier(lc);
        }
        lc->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 2 * (k - 1) + 1);
        lc->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 2 * (k - 1), 2, tsback, 16 * (k - 1));
        CHECK(lc->Close());

        CHECK(qd->Wait(t, 1));          /* before the Signal call: the GPU wait is still pending below */
        exec(qd, ld);
        exec(qc, lc);
        CHECK(qc->Signal(t, 1));
        CHECK(qc->Signal(fc, k));       /* the persistent pair: signalled before it is waited on */
        CHECK(qc->Wait(u, 1));
        CHECK(qd->Wait(fc, k));
        CHECK(qd->Signal(u, 1));
        CHECK(qd->Signal(fd, k + 1));
        CHECK(qc->Wait(fd, k + 1));
        /* Released with the waits on the GPU still pending, as UE4 releases its per-frame compute fences. */
        if (keep_t) kept.push_back(t); else t->Release();
        if (keep_u) kept.push_back(u); else u->Release();
        a->Release();
    }

    /* Read back on the direct queue after both queues are done. */
    ID3D12GraphicsCommandList *fin = new_list(D3D12_COMMAND_LIST_TYPE_DIRECT);
    if (!fin) { std::printf("FAIL: command list\n"); return 1; }
    transition(fin, outd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    transition(fin, outc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    fin->CopyBufferRegion(readback, 0, outd, 0, 1024);
    fin->CopyBufferRegion(readback, 1024, outc, 0, 1024);
    CHECK(fin->Close());
    CHECK(qc->Signal(fc, N + 1));
    CHECK(qd->Wait(fc, N + 1));
    exec(qd, fin);
    CHECK(qd->Signal(fd, N + 2));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(fd->SetEventOnCompletion(N + 2, ev));
    DWORD t0 = GetTickCount();
    if (WaitForSingleObject(ev, 30000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout (fence %llu)\n", (unsigned long long)fd->GetCompletedValue()); return 1; }
    DWORD waited = GetTickCount() - t0;

    uint32_t *m; CHECK(readback->Map(0, nullptr, (void **)&m));
    uint64_t *ts; CHECK(tsback->Map(0, nullptr, (void **)&ts));
    UINT bad = 0;
    for (UINT k = 1; k <= N; k++) {
        UINT d = m[k], c = m[256 + k];
        if (d != k) { if (bad < 16) std::printf("  frame %u: direct read %u after the compute queue's write (Wait on a released fence), expected %u\n", k, d, k); bad++; }
        if (c != k - 1) { if (bad < 16) std::printf("  frame %u: compute read %u after the direct queue's write, expected %u\n", k, c, k - 1); bad++; }
        uint64_t a = ts[2 * (k - 1)], b = ts[2 * (k - 1) + 1];
        if (!a || b < a) { if (bad < 16) std::printf("  frame %u: compute-queue timestamps %llu, %llu\n", k, (unsigned long long)a, (unsigned long long)b); bad++; }
    }
    readback->Unmap(0, nullptr);
    tsback->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u checks, %u ms for the last wait)\n", bad, 3 * N, (unsigned)waited); return 1; }
    for (ID3D12Fence *f : kept)
        f->Release();
    std::printf("PASS: %u frames%s\n", N, keep ? " (fences kept)" : "");
    return 0;
}
