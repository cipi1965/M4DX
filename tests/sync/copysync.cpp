/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Copy and cross-list ordering test (M4DX_LIST_CARRY / M4DX_COPY_NARROW / M4DX_PRODUCER_NARROW).
 * Every step below is its own command list, and all lists of a scenario go to ONE ExecuteCommandLists
 * call, so the D3D12 barriers that order them sit at the end of one list and the work they order in
 * the next. A slow dispatch (synctest's CSWrite, ~ms) writes the value k*20; everything after it has
 * to see it:
 *   A: slow write X | barrier X UAV->COPY_SOURCE | copy X -> readback[k] | barrier back
 *   B: slow write X | barrier X UAV->COPY_SOURCE, Y UAV->COPY_DEST | copy X -> Y | barrier Y
 *      COPY_DEST->COPY_SOURCE | copy Y -> readback[k] (copy after copy) | barriers back
 *   C: slow write X | barrier X UAV->COPY_SOURCE, Y UAV->COPY_DEST | copy X -> Y | barrier Y
 *      COPY_DEST->NON_PIXEL_SHADER_RESOURCE | clear an unrelated render target | dispatch reads Y ->
 *      out[k-1] | barriers back      (a render encoder between the barrier and the dispatch)
 *   D: slow write X | barrier X UAV->COPY_SOURCE, V VERTEX_AND_CONSTANT_BUFFER->COPY_DEST | copy X -> V |
 *      barrier V COPY_DEST->VERTEX_AND_CONSTANT_BUFFER | an unrelated dispatch | draw with V as its
 *      vertex buffer into a 1x1 target | copy the pixel -> readback[k]
 *   E: (all iterations in one list, so the copies share one compute encoder: M4DX_BARRIER_RELAX=c)
 *      slow write X | barrier X UAV->COPY_SOURCE, Y UAV->COPY_DEST | copy zeros (upload) -> readback[k] |
 *      copy X -> Y | barrier Y COPY_DEST->COPY_SOURCE | copy Y -> readback[k] (reads what the copy before
 *      wrote, writes over the zeros) | barriers back
 * Timing races: a PASS with broken ordering is possible, a FAIL is a real bug.
 * Usage: copysynctest.exe <dir with sync_*.dxil>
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

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

struct Lists {
    ID3D12Device *dev;
    std::vector<ID3D12CommandAllocator *> allocs;
    std::vector<ID3D12GraphicsCommandList *> lists;
    size_t used = 0;
    ID3D12GraphicsCommandList *next()
    {
        if (used == lists.size()) {
            ID3D12CommandAllocator *a = nullptr; ID3D12GraphicsCommandList *l = nullptr;
            dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&a);
            dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l);
            l->Close();
            allocs.push_back(a); lists.push_back(l);
        }
        allocs[used]->Reset();
        lists[used]->Reset(allocs[used], nullptr);
        return lists[used++];
    }
};

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs_write = read_file(dir + "/sync_write_cs.dxil"), cs_other = read_file(dir + "/sync_other_cs.dxil");
    auto cs_read = read_file(dir + "/sync_read_cs.dxil");
    auto vs = read_file(dir + "/sync_vs.dxil"), ps = read_file(dir + "/sync_ps.dxil");
    if (cs_write.empty() || cs_other.empty() || cs_read.empty() || vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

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
    cd.CS = { cs_other.data(), cs_other.size() };
    ID3D12PipelineState *pso_other; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso_other));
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
    ID3D12Resource *x = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *y = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *v = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER);
    ID3D12Resource *scratch = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *rb[5];
    for (auto &r : rb) r = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, ITER * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *zeros = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    if (!x || !y || !v || !scratch || !out || !rb[0] || !rb[1] || !rb[2] || !rb[3] || !rb[4] || !zeros) { std::printf("FAIL: buffer creation\n"); return 1; }
    {
        void *m; CHECK(zeros->Map(0, nullptr, &m));
        std::memset(m, 0, 256);
        zeros->Unmap(0, nullptr);
    }

    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 1; td.Height = 1; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt, *rt2;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt2));
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = 2;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart(), rtv2 = rtv;
    rtv2.ptr += dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    dev->CreateRenderTargetView(rt, nullptr, rtv);
    dev->CreateRenderTargetView(rt2, nullptr, rtv2);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    Lists L{dev};
    auto slow_write = [&](ID3D12GraphicsCommandList *l, UINT k) {
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso_write);
        l->SetComputeRoot32BitConstant(0, k * 20, 0);
        l->SetComputeRootUnorderedAccessView(1, x->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
    };
    auto submit = [&]() -> bool {
        std::vector<ID3D12CommandList *> ls;
        for (size_t i = 0; i < L.used; i++) { L.lists[i]->Close(); ls.push_back(L.lists[i]); }
        queue->ExecuteCommandLists((UINT)ls.size(), ls.data());
        L.used = 0;
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 20000) == WAIT_OBJECT_0;
    };
    const float clear[4] = { 0, 0, 0, 1 };
    D3D12_VIEWPORT vp = { 0, 0, 1, 1, 0, 1 };
    D3D12_RECT sc = { 0, 0, 1, 1 };
    D3D12_VERTEX_BUFFER_VIEW vbv = { v->GetGPUVirtualAddress(), 72, 24 };

    // A
    for (UINT k = 1; k <= ITER; k++) {
        auto *l = L.next(); slow_write(l, k); transition(l, x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l = L.next(); l->CopyBufferRegion(rb[0], (k - 1) * PITCH, x, 0, 72);
        l = L.next(); transition(l, x, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (A)\n"); return 1; }
    // B
    for (UINT k = 1; k <= ITER; k++) {
        auto *l = L.next(); slow_write(l, k);
        transition(l, x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(l, y, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        l = L.next(); l->CopyBufferRegion(y, 0, x, 0, 72); transition(l, y, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l = L.next(); l->CopyBufferRegion(rb[1], (k - 1) * PITCH, y, 0, 72);
        transition(l, x, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        transition(l, y, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (B)\n"); return 1; }
    // C
    for (UINT k = 1; k <= ITER; k++) {
        auto *l = L.next(); slow_write(l, k);
        transition(l, x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(l, y, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        l = L.next(); l->CopyBufferRegion(y, 0, x, 0, 72); transition(l, y, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        l = L.next(); l->ClearRenderTargetView(rtv2, clear, 0, nullptr);
        l = L.next();
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso_read);
        l->SetComputeRoot32BitConstant(0, k - 1, 0);
        l->SetComputeRootUnorderedAccessView(1, out->GetGPUVirtualAddress());
        l->SetComputeRootShaderResourceView(2, y->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
        transition(l, x, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        transition(l, y, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    {
        auto *l = L.next(); transition(l, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l->CopyBufferRegion(rb[2], 0, out, 0, 256);
        transition(l, out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (C)\n"); return 1; }
    // D
    for (UINT k = 1; k <= ITER; k++) {
        auto *l = L.next(); slow_write(l, k);
        transition(l, x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(l, v, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, D3D12_RESOURCE_STATE_COPY_DEST);
        l = L.next(); l->CopyBufferRegion(v, 0, x, 0, 72); transition(l, v, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER);
        l = L.next();
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso_other);
        l->SetComputeRoot32BitConstant(0, 0, 0);
        l->SetComputeRootUnorderedAccessView(1, scratch->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
        l = L.next();
        l->SetGraphicsRootSignature(rs);
        l->SetPipelineState(pso_draw);
        l->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        l->IASetVertexBuffers(0, 1, &vbv);
        l->DrawInstanced(3, 1, 0, 0);
        transition(l, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l = L.next();
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = rt; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        dst.pResource = rb[3]; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dst.PlacedFootprint = { (k - 1) * PITCH, { DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 1, PITCH } };
        l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
        transition(l, rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
        transition(l, x, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (D)\n"); return 1; }
    // E
    {
        auto *l = L.next();
        for (UINT k = 1; k <= ITER; k++) {
            slow_write(l, k);
            transition(l, x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
            transition(l, y, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
            l->CopyBufferRegion(rb[4], (k - 1) * PITCH, zeros, 0, 72);
            l->CopyBufferRegion(y, 0, x, 0, 72);
            transition(l, y, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
            l->CopyBufferRegion(rb[4], (k - 1) * PITCH, y, 0, 72);
            transition(l, x, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            transition(l, y, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        }
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (E)\n"); return 1; }

    UINT bad = 0;
    const char *names[5] = { "A copy", "B copy after copy", "C dispatch after copy", "D draw after copy", "E copies in one encoder" };
    for (int s = 0; s < 5; s++) {
        uint8_t *m; CHECK(rb[s]->Map(0, nullptr, (void **)&m));
        for (UINT k = 1; k <= ITER; k++) {
            UINT got;
            if (s < 2 || s == 4) got = (UINT)(*(float *)(m + (k - 1) * PITCH + 8) * 255.0f + 0.5f);
            else if (s == 2) got = (UINT)(((float *)m)[k - 1] * 255.0f + 0.5f);
            else got = m[(k - 1) * PITCH];
            if (got != k * 20) { std::printf("  %s, iteration %u: %u, expected %u\n", names[s], k, got, k * 20); bad++; }
        }
        rb[s]->Unmap(0, nullptr);
    }
    if (bad) { std::printf("FAIL (%u of %u)\n", bad, 5 * ITER); return 1; }
    std::printf("PASS\n");
    return 0;
}
