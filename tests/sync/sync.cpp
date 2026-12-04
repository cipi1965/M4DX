/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Sync regression test (#87). Per iteration, in one command list:
 *   slow dispatch writes a vertex buffer (colour = k)
 *   barrier UAV -> VERTEX_AND_CONSTANT_BUFFER
 *   an unrelated dispatch
 *   draw with that vertex buffer into a 1x1 render target, copy the pixel out
 * Before #87 the second dispatch took the D3D12 barrier (a Metal consumer barrier only orders its own
 * encoder) and the draw raced the slow dispatch: it read the previous iteration's vertices.
 * Scenario 2, the reverse: slow dispatch writes a buffer, barrier UAV -> NON_PIXEL_SHADER_RESOURCE, a
 * render pass (a clear) that doesn't use it, then a dispatch that reads it. Before #87 the render
 * encoder took the barrier and the reading dispatch raced the writer.
 * Both are timing races: a PASS on old code is possible, a FAIL on fixed code is a real bug.
 * Usage: synctest.exe <dir with sync_*.dxil>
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
    ID3D12Resource *vb = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *scratch = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, ITER * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *data = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback2 = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!vb || !scratch || !readback || !data || !out || !readback2) { std::printf("FAIL: buffer creation\n"); return 1; }

    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 1; td.Height = 1; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rtv);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));

    D3D12_VIEWPORT vp = { 0, 0, 1, 1, 0, 1 };
    D3D12_RECT sc = { 0, 0, 1, 1 };
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), 72, 24 };
    for (UINT k = 1; k <= ITER; k++) {
        list->SetComputeRootSignature(rs);
        list->SetPipelineState(pso_write);
        list->SetComputeRoot32BitConstant(0, k * 20, 0);
        list->SetComputeRootUnorderedAccessView(1, vb->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        transition(list, vb, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER);
        list->SetPipelineState(pso_other);
        list->SetComputeRootUnorderedAccessView(1, scratch->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);

        list->SetGraphicsRootSignature(rs);
        list->SetPipelineState(pso_draw);
        list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sc);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->DrawInstanced(3, 1, 0, 0);

        transition(list, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = rt; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        dst.pResource = readback; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dst.PlacedFootprint = { (k - 1) * PITCH, { DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 1, PITCH } };
        list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
        transition(list, rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
        transition(list, vb, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    // Scenario 2.
    const float clear[4] = { 0, 0, 0, 1 };
    for (UINT k = 1; k <= ITER; k++) {
        list->SetComputeRootSignature(rs);
        list->SetPipelineState(pso_write);
        list->SetComputeRoot32BitConstant(0, k * 20, 0);
        list->SetComputeRootUnorderedAccessView(1, data->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        transition(list, data, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        list->ClearRenderTargetView(rtv, clear, 0, nullptr);
        list->SetPipelineState(pso_read);
        list->SetComputeRoot32BitConstant(0, k - 1, 0);
        list->SetComputeRootUnorderedAccessView(1, out->GetGPUVirtualAddress());
        list->SetComputeRootShaderResourceView(2, data->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        transition(list, data, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    transition(list, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(readback2, 0, out, 0, 256);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout\n"); return 1; }

    uint8_t *m; CHECK(readback->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    for (UINT k = 1; k <= ITER; k++) {
        UINT got = m[(k - 1) * PITCH];
        if (got != k * 20) {
            std::printf("  iteration %u: red %u, expected %u (the draw read stale vertices)\n", k, got, k * 20);
            bad++;
        }
    }
    readback->Unmap(0, nullptr);
    float *f; CHECK(readback2->Map(0, nullptr, (void **)&f));
    for (UINT k = 1; k <= ITER; k++) {
        UINT got = (UINT)(f[k - 1] * 255.0f + 0.5f);
        if (got != k * 20) {
            std::printf("  scenario 2 iteration %u: read %u, expected %u (the dispatch read stale data)\n", k, got, k * 20);
            bad++;
        }
    }
    readback2->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u iterations)\n", bad, 2 * ITER); return 1; }
    std::printf("PASS\n");
    return 0;
}
