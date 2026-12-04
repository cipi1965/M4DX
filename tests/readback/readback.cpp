/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * GPU -> CPU readback stress (the HZD one-frame-drop hypothesis: the game reads GPU-generated
 * counters back every frame; a stale or zero read would cull whole objects for one frame).
 * A slow dispatch (tests/sync CSWrite) writes value k; the result is copied to a READBACK buffer
 * and the CPU checks it after waiting on a fence, in four shapes:
 *   A  write, UAV -> COPY_SOURCE barrier, copy in one list; event wait (SetEventOnCompletion)
 *   B  3 frames in flight, one allocator/list/readback slot each; the CPU polls GetCompletedValue
 *      and reads frame f-2 while f-1 and f are queued (the usual engine pattern)
 *   C  write and copy in two ExecuteCommandLists calls on the same queue
 *   D  write on a compute queue, direct queue Waits on it and copies
 * Every iteration writes a different value, so a stale read shows up as the previous one.
 * Timing races: a PASS proves little, a FAIL is a real bug.
 * Usage: readbacktest.exe <dir with sync_write_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cmath>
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

struct Ctx {
    ID3D12Device *dev;
    ID3D12RootSignature *rs;
    ID3D12PipelineState *pso;
};

/* The slow write of k into buf (CSWrite stores float4(k/255, 0, 0, 1) at byte 8). */
static void record_write(const Ctx &c, ID3D12GraphicsCommandList *l, ID3D12Resource *buf, UINT k)
{
    l->SetComputeRootSignature(c.rs);
    l->SetPipelineState(c.pso);
    l->SetComputeRoot32BitConstant(0, k, 0);
    l->SetComputeRootUnorderedAccessView(1, buf->GetGPUVirtualAddress());
    l->Dispatch(1, 1, 1);
}

static void record_copy(ID3D12GraphicsCommandList *l, ID3D12Resource *buf, ID3D12Resource *rb, UINT64 off)
{
    transition(l, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    l->CopyBufferRegion(rb, off, buf, 8, 4);
    transition(l, buf, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
}

/* Reads the value at off (and poisons it for the next use). */
static UINT read_value(ID3D12Resource *rb, UINT64 off)
{
    float *m = nullptr;
    D3D12_RANGE r = { (SIZE_T)off, (SIZE_T)off + 4 };
    if (FAILED(rb->Map(0, &r, (void **)&m)))
        return ~0u;
    float f = *(float *)((char *)m + off);
    *(UINT *)((char *)m + off) = 0x7fc00000u; /* NaN: "never written" */
    rb->Unmap(0, &r);
    return std::isnan(f) ? ~0u : (UINT)std::lround(f * 255.0f);
}

static bool wait_event(ID3D12Fence *f, UINT64 v, HANDLE ev)
{
    if (f->GetCompletedValue() >= v)
        return true;
    f->SetEventOnCompletion(v, ev);
    return WaitForSingleObject(ev, 10000) == WAIT_OBJECT_0;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/sync_write_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/sync_write_cs.dxil\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    qd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    ID3D12CommandQueue *cqueue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&cqueue));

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
    Ctx c = { dev, nullptr, nullptr };
    CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&c.rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = c.rs;
    cd.CS = { cs.data(), cs.size() };
    CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&c.pso));

    const UINT FRAMES = 3, ITER = 24;
    ID3D12Resource *buf[FRAMES];
    for (auto &b : buf)
        if (!(b = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))) { std::printf("FAIL: buffer\n"); return 1; }
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, FRAMES * 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!rb) { std::printf("FAIL: readback buffer\n"); return 1; }
    for (UINT i = 0; i < FRAMES; i++)
        read_value(rb, i * 256); /* poison */

    ID3D12CommandAllocator *alloc[FRAMES], *calloc;
    ID3D12GraphicsCommandList *list[FRAMES], *clist;
    for (UINT i = 0; i < FRAMES; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list[i]));
        list[i]->Close();
    }
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE, __uuidof(ID3D12CommandAllocator), (void **)&calloc));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, calloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&clist));
    clist->Close();
    ID3D12Fence *fence, *cfence;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&cfence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0, cfv = 0;
    UINT bad = 0, k = 0;
    auto expect = [&](const char *s, UINT it, UINT got, UINT want) {
        if (got != want) {
            if (bad < 12)
                std::printf("  %s iteration %u: read %d, expected %u%s\n", s, it, (int)got, want, got == ~0u ? " (never written)" : "");
            bad++;
        }
    };

    /* A */
    for (UINT i = 0; i < ITER; i++) {
        k = k % 250 + 1;
        alloc[0]->Reset(); list[0]->Reset(alloc[0], nullptr);
        record_write(c, list[0], buf[0], k);
        record_copy(list[0], buf[0], rb, 0);
        list[0]->Close();
        ID3D12CommandList *l[] = { list[0] };
        queue->ExecuteCommandLists(1, l);
        queue->Signal(fence, ++fv);
        if (!wait_event(fence, fv, ev)) { std::printf("FAIL: GPU timeout (A)\n"); return 1; }
        expect("A", i, read_value(rb, 0), k);
    }
    /* B */
    UINT64 frame_fence[FRAMES] = {};
    UINT frame_value[FRAMES] = {};
    for (UINT f = 0; f < ITER + FRAMES; f++) {
        UINT s = f % FRAMES;
        if (frame_fence[s]) { /* reuse: wait for that frame (polling), then read it */
            while (fence->GetCompletedValue() < frame_fence[s])
                SwitchToThread();
            expect("B", f - FRAMES, read_value(rb, s * 256), frame_value[s]);
            frame_fence[s] = 0;
        }
        if (f >= ITER)
            continue;
        k = k % 250 + 1;
        alloc[s]->Reset(); list[s]->Reset(alloc[s], nullptr);
        record_write(c, list[s], buf[s], k);
        record_copy(list[s], buf[s], rb, s * 256);
        list[s]->Close();
        ID3D12CommandList *l[] = { list[s] };
        queue->ExecuteCommandLists(1, l);
        queue->Signal(fence, ++fv);
        frame_fence[s] = fv;
        frame_value[s] = k;
    }
    for (UINT s = 0; s < FRAMES; s++)
        if (frame_fence[s]) {
            if (!wait_event(fence, frame_fence[s], ev)) { std::printf("FAIL: GPU timeout (B)\n"); return 1; }
            expect("B", ITER, read_value(rb, s * 256), frame_value[s]);
        }
    /* C */
    for (UINT i = 0; i < ITER; i++) {
        k = k % 250 + 1;
        alloc[0]->Reset(); list[0]->Reset(alloc[0], nullptr);
        record_write(c, list[0], buf[0], k);
        list[0]->Close();
        alloc[1]->Reset(); list[1]->Reset(alloc[1], nullptr);
        record_copy(list[1], buf[0], rb, 0);
        list[1]->Close();
        ID3D12CommandList *l0[] = { list[0] }, *l1[] = { list[1] };
        queue->ExecuteCommandLists(1, l0);
        queue->ExecuteCommandLists(1, l1);
        queue->Signal(fence, ++fv);
        if (!wait_event(fence, fv, ev)) { std::printf("FAIL: GPU timeout (C)\n"); return 1; }
        expect("C", i, read_value(rb, 0), k);
    }
    /* D */
    for (UINT i = 0; i < ITER; i++) {
        k = k % 250 + 1;
        calloc->Reset(); clist->Reset(calloc, nullptr);
        record_write(c, clist, buf[0], k);
        clist->Close();
        alloc[0]->Reset(); list[0]->Reset(alloc[0], nullptr);
        record_copy(list[0], buf[0], rb, 0);
        list[0]->Close();
        ID3D12CommandList *lc[] = { clist }, *ld[] = { list[0] };
        cqueue->ExecuteCommandLists(1, lc);
        cqueue->Signal(cfence, ++cfv);
        queue->Wait(cfence, cfv);
        queue->ExecuteCommandLists(1, ld);
        queue->Signal(fence, ++fv);
        if (!wait_event(fence, fv, ev)) { std::printf("FAIL: GPU timeout (D)\n"); return 1; }
        expect("D", i, read_value(rb, 0), k);
    }
    if (bad) {
        std::printf("FAIL: %u stale or missing readbacks of %u\n", bad, 4 * ITER);
        return 1;
    }
    std::printf("PASS: %u readbacks (same list, 3 frames in flight, split submissions, compute -> direct)\n", 4 * ITER);
    return 0;
}
