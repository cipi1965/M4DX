/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * A game measures parts of a render pass with timestamps between its draws, and must never read 0 for a part that draws
 * (M4DX_TS_MERGE=auto leaves the pass open over such timestamps and works their values out).
 *  A. A timestamp before the pass, two between its draws, one after the last draw.
 *  B. The same without the first one: nothing to measure the pass's start with.
 *  C. As A, but the GPU reads the entries (ResolveQueryData into a CUSTOM heap, then a copy). The first time may read 0: only then does M4DX
 *     learn it. From the second time on it may not.
 * Every value has to be after the one before it and inside the calibration window. "parts" prints the shares of A.
 * Usage: tspasstest.exe <dir with triangle_vs.dxil, triangle_ps.dxil>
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, const D3D12_HEAP_PROPERTIES &hp, UINT64 size, D3D12_RESOURCE_STATES state)
{
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

int main(int argc, char **argv)
{
    std::setvbuf(stdout, nullptr, _IONBF, 0);
    std::string dir = argc > 1 ? argv[1] : ".";
    std::vector<char> vs = read_file(dir + "/triangle_vs.dxil"), ps = read_file(dir + "/triangle_ps.dxil");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: no shaders in %s\n", dir.c_str()); return 1; }
    ID3D12Device *dev = nullptr;
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *q = nullptr; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&q));
    ID3D12CommandAllocator *al = nullptr; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&al));
    ID3D12GraphicsCommandList *l = nullptr;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, al, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l));
    CHECK(l->Close());
    ID3D12Fence *fence = nullptr; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));

    D3D12_ROOT_SIGNATURE_DESC rd = {}; rd.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *blob = nullptr; CHECK(D3D12SerializeRootSignature(&rd, D3D_ROOT_SIGNATURE_VERSION_1, &blob, nullptr));
    ID3D12RootSignature *rs = nullptr;
    CHECK(dev->CreateRootSignature(0, blob->GetBufferPointer(), blob->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_INPUT_ELEMENT_DESC il[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 16, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
    pd.pRootSignature = rs; pd.VS = { vs.data(), vs.size() }; pd.PS = { ps.data(), ps.size() }; pd.InputLayout = { il, 2 };
    /* Blending: every covered pixel of every draw costs something. */
    D3D12_RENDER_TARGET_BLEND_DESC &b = pd.BlendState.RenderTarget[0];
    b.BlendEnable = TRUE; b.SrcBlend = D3D12_BLEND_ONE; b.DestBlend = D3D12_BLEND_ONE; b.BlendOp = D3D12_BLEND_OP_ADD;
    b.SrcBlendAlpha = D3D12_BLEND_ONE; b.DestBlendAlpha = D3D12_BLEND_ONE; b.BlendOpAlpha = D3D12_BLEND_OP_ADD; b.RenderTargetWriteMask = 15;
    pd.SampleMask = ~0u; pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE; pd.NumRenderTargets = 1; pd.RTVFormats[0] = DXGI_FORMAT_R16G16B16A16_FLOAT;
    pd.SampleDesc.Count = 1;
    ID3D12PipelineState *pso = nullptr; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    const UINT W = 1024;
    D3D12_HEAP_PROPERTIES def = {}, up = {}, rb = {}, cu = {};
    def.Type = D3D12_HEAP_TYPE_DEFAULT; up.Type = D3D12_HEAP_TYPE_UPLOAD; rb.Type = D3D12_HEAP_TYPE_READBACK;
    cu.Type = D3D12_HEAP_TYPE_CUSTOM; cu.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_WRITE_BACK; cu.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = W; td.DepthOrArraySize = 1; td.MipLevels = 1;
    td.Format = DXGI_FORMAT_R16G16B16A16_FLOAT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt = nullptr;
    CHECK(dev->CreateCommittedResource(&def, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtv = nullptr; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv));
    D3D12_CPU_DESCRIPTOR_HANDLE rh = rtv->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rh);
    const float s = 0.001f, verts[24] = { -1, -1, 0, 1, s, s, s, s, -1, 3, 0, 1, s, s, s, s, 3, -1, 0, 1, s, s, s, s };
    ID3D12Resource *vb = make_buffer(dev, up, sizeof(verts), D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *back = make_buffer(dev, rb, 32, D3D12_RESOURCE_STATE_COPY_DEST), *mid = make_buffer(dev, cu, 32, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!vb || !back || !mid) { std::printf("FAIL: no buffers\n"); return 1; }
    void *p = nullptr; CHECK(vb->Map(0, nullptr, &p)); memcpy(p, verts, sizeof(verts)); vb->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vv = { vb->GetGPUVirtualAddress(), sizeof(verts), 32 };
    D3D12_QUERY_HEAP_DESC qh = {}; qh.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP; qh.Count = 4;
    ID3D12QueryHeap *heap = nullptr; CHECK(dev->CreateQueryHeap(&qh, __uuidof(ID3D12QueryHeap), (void **)&heap));

    int bad = 0; UINT64 fv = 0;
    for (int c = 0; c < 3; c++) {
        for (int run = 0; run < 10; run++) {
            const bool first = c != 1, gpu = c == 2;
            CHECK(al->Reset()); CHECK(l->Reset(al, pso));
            auto ts = [&](UINT i) { l->EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, i); };
            D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)W, 0, 1 }; D3D12_RECT sc = { 0, 0, (LONG)W, (LONG)W };
            if (first) ts(0);
            l->SetGraphicsRootSignature(rs); l->RSSetViewports(1, &vp); l->RSSetScissorRects(1, &sc);
            l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST); l->IASetVertexBuffers(0, 1, &vv);
            l->OMSetRenderTargets(1, &rh, FALSE, nullptr);
            for (int d = 0; d < 2; d++) l->DrawInstanced(3, 50, 0, 0);
            ts(1);
            for (int d = 0; d < 2; d++) l->DrawInstanced(3, 50, 0, 0);
            ts(2);
            for (int d = 0; d < 4; d++) l->DrawInstanced(3, 50, 0, 0);
            ts(3);
            const UINT n0 = first ? 0 : 1;
            ID3D12Resource *to = gpu ? mid : back;
            l->ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, n0, 4 - n0, to, 8 * n0);
            if (gpu) {
                D3D12_RESOURCE_BARRIER rbx = {}; rbx.Transition = { mid, 0, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE };
                l->ResourceBarrier(1, &rbx);
                l->CopyBufferRegion(back, 0, mid, 0, 32);
                rbx.Transition = { mid, 0, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST };
                l->ResourceBarrier(1, &rbx);
            }
            CHECK(l->Close());
            UINT64 g0 = 0, g1 = 0, c0 = 0;
            CHECK(q->GetClockCalibration(&g0, &c0));
            ID3D12CommandList *ls[] = { l }; q->ExecuteCommandLists(1, ls);
            CHECK(q->Signal(fence, ++fv)); CHECK(fence->SetEventOnCompletion(fv, nullptr));
            CHECK(q->GetClockCalibration(&g1, &c0));
            D3D12_RANGE rr = { 0, 32 }; void *m = nullptr; CHECK(back->Map(0, &rr, &m));
            UINT64 v[4]; memcpy(v, m, 32); back->Unmap(0, nullptr);
            if (!first) v[0] = g0;
            const bool learning = gpu && run == 0;
            bool ok = v[0] >= g0 && v[3] <= g1 && v[1] >= v[0];
            for (int i = 1; i < 3; i++) ok = ok && (learning ? v[i + 1] >= v[i] : v[i + 1] > v[i]);
            if (!ok || run == 9) {
                const double t = v[3] > v[0] ? (double)(v[3] - v[0]) : 1;
                std::printf("%s %c run %d: parts %.2f %.2f %.2f of %llu ticks%s\n", ok ? "ok  " : "BAD ", 'A' + c, run, (double)(INT64)(v[1] - v[0]) / t,
                    (double)(INT64)(v[2] - v[1]) / t, (double)(INT64)(v[3] - v[2]) / t, (unsigned long long)(v[3] - v[0]), v[0] >= g0 && v[3] <= g1 ? "" : ", outside the window");
            }
            bad += !ok;
        }
    }
    std::printf(bad ? "FAIL: %d runs\n" : "PASS\n", bad);
    return bad != 0;
}
