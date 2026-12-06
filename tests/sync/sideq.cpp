/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Ordering of dispatches against the rest of the queue at the edges M4DX_COMPUTE_SIDEQ=1 adds (the direct
 * queue's dispatches on an internal queue of their own, research/compute_sideq.md). Passes without the flag too.
 *   S1 queue Signal: a slow dispatch writes a CPU-visible buffer as the last work of a call; Signal, the CPU
 *      waits for the fence and reads it. The Signal must cover the dispatch.
 *   S2 queue Wait: queue A's slow dispatch writes a buffer and A signals; queue B waits for the fence, then its
 *      dispatch copies the value to a CPU-visible buffer. B's dispatch must wait for A's.
 *   S3 copy -> dispatch: heavy render work, then a copy into a buffer, a barrier COPY_DEST ->
 *      NON_PIXEL_SHADER_RESOURCE and a dispatch reading it, every iteration in one list. The dispatch must
 *      wait for the copy (main-queue work encoded after the heavy passes).
 *   S4 dispatch -> copy: a slow dispatch writes a buffer, barrier UNORDERED_ACCESS -> COPY_SOURCE, a copy to
 *      a readback buffer, every iteration in one list.
 * Timing races: a PASS without the ordering is possible, a FAIL is a real bug.
 * Usage: sideqtest.exe <dir with sync_*.dxil> (synctest's shaders)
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state, bool cpu_uav = false)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    if (cpu_uav) { hp.Type = D3D12_HEAP_TYPE_CUSTOM; hp.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_WRITE_BACK; hp.MemoryPoolPreference = D3D12_MEMORY_POOL_L0; }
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

static bool wait_fence(ID3D12Fence *f, UINT64 v, HANDLE ev)
{
    if (FAILED(f->SetEventOnCompletion(v, ev))) return false;
    return WaitForSingleObject(ev, 20000) == WAIT_OBJECT_0;
}

/* The red channel CSWrite stored at byte 8, as the 0-255 value it encodes. */
static UINT red(const uint8_t *p) { float f; std::memcpy(&f, p, 4); return (UINT)(f * 255.0f + 0.5f); }

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs_write = read_file(dir + "/sync_write_cs.dxil"), cs_read = read_file(dir + "/sync_read_cs.dxil");
    auto vs = read_file(dir + "/sync_vs.dxil"), ps = read_file(dir + "/sync_ps.dxil");
    if (cs_write.empty() || cs_read.empty() || vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *qa, *qb;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&qa));
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&qb));

    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = rs;
    cd.CS = { cs_write.data(), cs_write.size() };
    ID3D12PipelineState *pso_write; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso_write));
    cd.CS = { cs_read.data(), cs_read.size() };
    ID3D12PipelineState *pso_read; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso_read));
    D3D12_INPUT_ELEMENT_DESC il[2] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 8, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
    gd.pRootSignature = rs;
    gd.VS = { vs.data(), vs.size() };
    gd.PS = { ps.data(), ps.size() };
    gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    gd.SampleMask = UINT_MAX;
    gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    gd.InputLayout = { il, 2 };
    gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    gd.NumRenderTargets = 1;
    gd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    gd.SampleDesc.Count = 1;
    ID3D12PipelineState *pso_draw; CHECK(dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)&pso_draw));

    const UINT ITER = 8, PITCH = 256;
    const D3D12_RESOURCE_FLAGS UAV = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *cpu1 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, PITCH, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    ID3D12Resource *data2 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, ITER * PITCH, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *cpu2 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, PITCH, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    ID3D12Resource *up3 = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, (ITER + 1) * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *data3 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, PITCH, UAV, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *cpu3 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, PITCH, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    ID3D12Resource *data4 = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, PITCH, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *rb4 = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, ITER * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!cpu1 || !data2 || !cpu2 || !up3 || !data3 || !cpu3 || !data4 || !rb4) { std::printf("FAIL: buffer creation\n"); return 1; }

    // S3's render work: a full-screen triangle drawn many times into a large target.
    const UINT RT = 2048;
    D3D12_HEAP_PROPERTIES dhp = {}; dhp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = RT; td.Height = RT; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt; CHECK(dev->CreateCommittedResource(&dhp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rtv);
    {
        uint8_t *m; CHECK(up3->Map(0, nullptr, (void **)&m));
        std::memset(m, 0, (ITER + 1) * PITCH);
        for (UINT k = 1; k <= ITER; k++) { float c = (float)(k * 20) / 255.0f; std::memcpy(m + (k - 1) * PITCH + 8, &c, 4); }
        // The triangle (float2 position, float4 colour per vertex) after the copy sources.
        float tri[18] = { -1, -1, 1, 0, 0, 1, -1, 3, 1, 0, 0, 1, 3, -1, 1, 0, 0, 1 };
        std::memcpy(m + ITER * PITCH, tri, sizeof(tri));
        up3->Unmap(0, nullptr);
    }

    ID3D12CommandAllocator *alloc[2];
    ID3D12GraphicsCommandList *list[2];
    for (int i = 0; i < 2; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list[i]));
        CHECK(list[i]->Close());
    }
    ID3D12Fence *fa, *fb; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fa));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fb));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 va = 0, vb = 0;
    UINT bad = 0;
    auto reset = [&](int i) { alloc[i]->Reset(); list[i]->Reset(alloc[i], nullptr); };
    auto submit = [&](ID3D12CommandQueue *q, int i) { list[i]->Close(); ID3D12CommandList *l[] = { list[i] }; q->ExecuteCommandLists(1, l); };

    // S1: queue Signal covers the dispatch.
    for (UINT k = 1; k <= ITER; k++) {
        reset(0);
        list[0]->SetComputeRootSignature(rs);
        list[0]->SetPipelineState(pso_write);
        list[0]->SetComputeRoot32BitConstant(0, k * 20, 0);
        list[0]->SetComputeRootUnorderedAccessView(1, cpu1->GetGPUVirtualAddress());
        list[0]->Dispatch(1, 1, 1);
        submit(qa, 0);
        CHECK(qa->Signal(fa, ++va));
        if (!wait_fence(fa, va, ev)) { std::printf("FAIL: S1 GPU timeout\n"); return 1; }
        uint8_t *m; CHECK(cpu1->Map(0, nullptr, (void **)&m));
        UINT got = red(m + 8);
        cpu1->Unmap(0, nullptr);
        if (got != k * 20) { std::printf("  S1 iteration %u: read %u, expected %u (Signal before the dispatch finished)\n", k, got, k * 20); bad++; }
    }

    // S2: queue B waits for queue A's dispatch.
    for (UINT k = 1; k <= ITER; k++) {
        reset(0);
        list[0]->SetComputeRootSignature(rs);
        list[0]->SetPipelineState(pso_write);
        list[0]->SetComputeRoot32BitConstant(0, k * 20, 0);
        list[0]->SetComputeRootUnorderedAccessView(1, data2->GetGPUVirtualAddress() + (k - 1) * PITCH);
        list[0]->Dispatch(1, 1, 1);
        submit(qa, 0);
        CHECK(qa->Signal(fa, ++va));
        CHECK(qb->Wait(fa, va));
        reset(1);
        list[1]->SetComputeRootSignature(rs);
        list[1]->SetPipelineState(pso_read);
        list[1]->SetComputeRoot32BitConstant(0, k - 1, 0);
        list[1]->SetComputeRootUnorderedAccessView(1, cpu2->GetGPUVirtualAddress());
        list[1]->SetComputeRootShaderResourceView(2, data2->GetGPUVirtualAddress() + (k - 1) * PITCH);
        list[1]->Dispatch(1, 1, 1);
        submit(qb, 1);
        CHECK(qb->Signal(fb, ++vb));
        if (!wait_fence(fb, vb, ev)) { std::printf("FAIL: S2 GPU timeout\n"); return 1; }
    }
    {
        uint8_t *m; CHECK(cpu2->Map(0, nullptr, (void **)&m));
        for (UINT k = 1; k <= ITER; k++) {
            UINT got = red(m + (k - 1) * 4);
            if (got != k * 20) { std::printf("  S2 iteration %u: read %u, expected %u (queue B's dispatch ran before A's)\n", k, got, k * 20); bad++; }
        }
        cpu2->Unmap(0, nullptr);
    }

    // S3: copy (after heavy render work) -> dispatch, S4: dispatch -> copy, all in one list.
    reset(0);
    D3D12_VIEWPORT vp = { 0, 0, (float)RT, (float)RT, 0, 1 };
    D3D12_RECT sc = { 0, 0, (LONG)RT, (LONG)RT };
    D3D12_VERTEX_BUFFER_VIEW vbv = { up3->GetGPUVirtualAddress() + ITER * PITCH, 72, 24 };
    for (UINT k = 1; k <= ITER; k++) {
        list[0]->SetGraphicsRootSignature(rs);
        list[0]->SetPipelineState(pso_draw);
        list[0]->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list[0]->RSSetViewports(1, &vp);
        list[0]->RSSetScissorRects(1, &sc);
        list[0]->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list[0]->IASetVertexBuffers(0, 1, &vbv);
        list[0]->DrawInstanced(3, 48, 0, 0);
        list[0]->CopyBufferRegion(data3, 0, up3, (k - 1) * PITCH, PITCH);
        transition(list[0], data3, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        list[0]->SetComputeRootSignature(rs);
        list[0]->SetPipelineState(pso_read);
        list[0]->SetComputeRoot32BitConstant(0, k - 1, 0);
        list[0]->SetComputeRootUnorderedAccessView(1, cpu3->GetGPUVirtualAddress());
        list[0]->SetComputeRootShaderResourceView(2, data3->GetGPUVirtualAddress());
        list[0]->Dispatch(1, 1, 1);
        transition(list[0], data3, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);

        list[0]->SetPipelineState(pso_write);
        list[0]->SetComputeRoot32BitConstant(0, k * 20, 0);
        list[0]->SetComputeRootUnorderedAccessView(1, data4->GetGPUVirtualAddress());
        list[0]->Dispatch(1, 1, 1);
        transition(list[0], data4, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list[0]->CopyBufferRegion(rb4, (k - 1) * PITCH, data4, 0, PITCH);
        transition(list[0], data4, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    submit(qa, 0);
    CHECK(qa->Signal(fa, ++va));
    if (!wait_fence(fa, va, ev)) { std::printf("FAIL: S3/S4 GPU timeout\n"); return 1; }
    {
        uint8_t *m; CHECK(cpu3->Map(0, nullptr, (void **)&m));
        for (UINT k = 1; k <= ITER; k++) {
            UINT got = red(m + (k - 1) * 4);
            if (got != k * 20) { std::printf("  S3 iteration %u: read %u, expected %u (the dispatch ran before the copy)\n", k, got, k * 20); bad++; }
        }
        cpu3->Unmap(0, nullptr);
        CHECK(rb4->Map(0, nullptr, (void **)&m));
        for (UINT k = 1; k <= ITER; k++) {
            UINT got = red(m + (k - 1) * PITCH + 8);
            if (got != k * 20) { std::printf("  S4 iteration %u: read %u, expected %u (the copy ran before the dispatch)\n", k, got, k * 20); bad++; }
        }
        rb4->Unmap(0, nullptr);
    }
    if (bad) { std::printf("FAIL (%u of %u checks)\n", bad, 4 * ITER); return 1; }
    std::printf("PASS\n");
    return 0;
}
