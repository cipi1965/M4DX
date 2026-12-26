/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Typed-buffer UAVs read by shaders that write none (dxilconv::rw::UAV_READS reads them as SRVs; the results must be
 * the same with M4DX_UAV_READS=0 and 1). Views start at unaligned elements (the typed pad), the table's ranges use
 * D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND and the last one is unbounded. A compute shader writes the buffer first, so the
 * UAV barrier between the two is tested too.
 * Usage: uavreadtest.exe <dir with uavread_vs.dxil, uavread_ps.dxil, uavread_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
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

static ID3D12Resource *resource(ID3D12Device *dev, D3D12_HEAP_TYPE t, const D3D12_RESOURCE_DESC &d, D3D12_RESOURCE_STATES s)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, s, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto vs = read_file(dir + "/uavread_vs.dxil"), ps = read_file(dir + "/uavread_ps.dxil"), cs = read_file(dir + "/uavread_cs.dxil");
    if (vs.empty() || ps.empty() || cs.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    /* u0 and u1; an SRV range nobody uses; the unbounded u0 space1. */
    const UINT A = D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND;
    D3D12_DESCRIPTOR_RANGE1 ranges[3] = {
        { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, A },
        { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, A },
        { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, UINT_MAX, 0, 1, D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE, A },
    };
    D3D12_ROOT_PARAMETER1 param = {};
    param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    param.DescriptorTable = { 3, ranges };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 1, &param, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {}; cd.pRootSignature = rs; cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *fill; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&fill));
    D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
    pd.pRootSignature = rs; pd.VS = { vs.data(), vs.size() }; pd.PS = { ps.data(), ps.size() };
    pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    pd.RasterizerState.DepthClipEnable = TRUE;
    pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    pd.SampleMask = UINT_MAX; pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    pd.NumRenderTargets = 1; pd.RTVFormats[0] = DXGI_FORMAT_R32G32B32A32_UINT; pd.SampleDesc.Count = 1;
    ID3D12PipelineState *draw; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&draw));

    /* in[i] = 1000 + i. The target is wider than the views: past the end reads 0. */
    const UINT N = 240, W = 256, TOTAL = 1024;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = TOTAL * 4; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb = resource(dev, D3D12_HEAP_TYPE_READBACK, bd, D3D12_RESOURCE_STATE_COPY_DEST);
    bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *in = resource(dev, D3D12_HEAP_TYPE_DEFAULT, bd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = 1; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R32G32B32A32_UINT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt = resource(dev, D3D12_HEAP_TYPE_DEFAULT, td, D3D12_RESOURCE_STATE_RENDER_TARGET);
    if (!rb || !in || !rt) { std::printf("FAIL: resources\n"); return 1; }

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 12;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    auto view = [&](UINT at, UINT first, UINT n) {
        D3D12_UNORDERED_ACCESS_VIEW_DESC uv = {};
        uv.Format = DXGI_FORMAT_R32_UINT; uv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
        uv.Buffer.FirstElement = first; uv.Buffer.NumElements = n;
        dev->CreateUnorderedAccessView(in, nullptr, &uv, { heap->GetCPUDescriptorHandleForHeapStart().ptr + at * inc });
    };
    /* The table of the draw starts at 0: u0, u1, t0, then the array. The dispatch's at 7. */
    view(0, 7, N); view(1, 2, N); view(3, 0, N); view(4, 9, N); view(5, 4, N); view(7, 0, TOTAL);
    D3D12_DESCRIPTOR_HEAP_DESC rd = {}; rd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rd.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtv; CHECK(dev->CreateDescriptorHeap(&rd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv));
    dev->CreateRenderTargetView(rt, nullptr, rtv->GetCPUDescriptorHandleForHeapStart());

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, fill, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(rs);
    D3D12_GPU_DESCRIPTOR_HANDLE g = heap->GetGPUDescriptorHandleForHeapStart();
    list->SetComputeRootDescriptorTable(0, { g.ptr + 7 * inc });
    list->Dispatch(TOTAL / 64, 1, 1);
    D3D12_RESOURCE_BARRIER b = {}; b.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV; b.UAV.pResource = in;
    list->ResourceBarrier(1, &b);
    list->SetPipelineState(draw);
    list->SetGraphicsRootSignature(rs);
    list->SetGraphicsRootDescriptorTable(0, g);
    D3D12_CPU_DESCRIPTOR_HANDLE rh = rtv->GetCPUDescriptorHandleForHeapStart();
    list->OMSetRenderTargets(1, &rh, FALSE, nullptr);
    D3D12_VIEWPORT vp = { 0, 0, (float)W, 1, 0, 1 }; D3D12_RECT sc = { 0, 0, (LONG)W, 1 };
    list->RSSetViewports(1, &vp); list->RSSetScissorRects(1, &sc);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->DrawInstanced(3, 1, 0, 0);
    b = {}; b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    b.Transition = { rt, 0, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE };
    list->ResourceBarrier(1, &b);
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.pResource = rt; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R32G32B32A32_UINT, W, 1, 1, W * 16 };
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    uint32_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    for (UINT x = 0; x < W; x++) {
        const uint32_t want[4] = { x < N ? 1000 + 7 + x : 0, x < N ? 1000 + (x & 1 ? 4 : 9) + x : 0, N, 1000 + 2 + 5 };
        for (UINT c = 0; c < 4; c++)
            if (m[4 * x + c] != want[c] && bad++ < 8)
                std::printf("pixel %u.%u = %u (expect %u)\n", x, c, m[4 * x + c], want[c]);
    }
    rb->Unmap(0, nullptr);
    std::printf("uavread: %u values wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
