/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Draws with null vertex and index buffer views (D3D12: they read as 0; a view of size 0 is null whatever its address).
 *  vb   A list binds colours at slot 1; the next one leaves the slot empty, or binds it with size 0: its colours are 0.
 *  ib   DRAW_INDEXED without an index buffer (or one of size 0), direct and through ExecuteIndirect: every index is 0, so
 *       with BaseVertexLocation 3 vertex 3 is drawn. As a point, and as a point a geometry shader (emulated: its object
 *       shader reads the indices itself) turns into a quad.
 * Shaders are compiled at run time (SM 5.0 DXBC). Usage: nullviewtest.exe [vb|ib] (default both)
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const char SRC[] =
    "struct V { float4 pos : SV_Position; float4 col : COLOR; };\n"
    "V VSMain(float4 pos : POSITION, float4 col : COLOR) { V o; o.pos = pos; o.col = col; return o; }\n"
    "[maxvertexcount(4)] void GSMain(point V p[1], inout TriangleStream<V> s) {\n"
    "    for (int i = 0; i < 4; i++) { V o; o.pos = float4(i & 1 ? 1 : -1, i & 2 ? 1 : -1, 0, 1); o.col = p[0].col; s.Append(o); }\n"
    "}\n"
    "float4 PSMain(V i) : SV_Target { return i.col + float4(0, 1, 0, 1); }\n"; /* colour 0: green; red: yellow */

static ID3DBlob *compile(const char *entry, const char *target)
{
    typedef HRESULT(WINAPI * Fn)(const void *, SIZE_T, const char *, const void *, void *, const char *, const char *, UINT, UINT, ID3DBlob **, ID3DBlob **);
    HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
    Fn fn = m ? (Fn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    ID3DBlob *code = nullptr, *err = nullptr;
    if (!fn || FAILED(fn(SRC, sizeof(SRC) - 1, "nullview", nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("FAIL: D3DCompile(%s): %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        std::exit(1);
    }
    return code;
}

static const UINT W = 8, H = 8, PITCH = 256;
static ID3D12Device *dev;

static ID3D12Resource *buffer(D3D12_HEAP_TYPE type, UINT64 size)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1;
    d.DepthOrArraySize = 1; d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, type == D3D12_HEAP_TYPE_UPLOAD ? D3D12_RESOURCE_STATE_GENERIC_READ : D3D12_RESOURCE_STATE_COPY_DEST,
                                       nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

int main(int argc, char **argv)
{
    const char *only = argc > 1 ? argv[1] : "";
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {};
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    D3D12_ROOT_SIGNATURE_DESC rsd = {}; rsd.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    ID3DBlob *vs = compile("VSMain", "vs_5_0"), *gs = compile("GSMain", "gs_5_0"), *ps = compile("PSMain", "ps_5_0");
    D3D12_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 1, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    enum { TRIANGLE, POINT_, POINT_GS };
    ID3D12PipelineState *pso[3];
    for (int i = 0; i < 3; i++) {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
        pd.InputLayout = { layout, 2 };
        pd.pRootSignature = rs;
        pd.VS = { vs->GetBufferPointer(), vs->GetBufferSize() };
        if (i == POINT_GS)
            pd.GS = { gs->GetBufferPointer(), gs->GetBufferSize() };
        pd.PS = { ps->GetBufferPointer(), ps->GetBufferSize() };
        pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        pd.RasterizerState.DepthClipEnable = TRUE;
        pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        pd.SampleMask = UINT_MAX;
        pd.PrimitiveTopologyType = i == TRIANGLE ? D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE : D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT;
        pd.NumRenderTargets = 1;
        pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        pd.SampleDesc.Count = 1;
        CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }
    D3D12_INDIRECT_ARGUMENT_DESC arg = {}; arg.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED;
    D3D12_COMMAND_SIGNATURE_DESC csd = { sizeof(D3D12_DRAW_INDEXED_ARGUMENTS), 1, &arg, 0 };
    ID3D12CommandSignature *csig; CHECK(dev->CreateCommandSignature(&csd, nullptr, __uuidof(ID3D12CommandSignature), (void **)&csig));

    D3D12_HEAP_PROPERTIES def = {}; def.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = H;
    td.DepthOrArraySize = 1; td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1;
    td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt; CHECK(dev->CreateCommittedResource(&def, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = 1;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rtv);

    /* 0: positions (a triangle over the whole target, then the centre of pixel (4,4)), 256: colours (all red),
     * 512: indices that are all 1, 1024: draw arguments. */
    ID3D12Resource *data = buffer(D3D12_HEAP_TYPE_UPLOAD, 4096), *out = buffer(D3D12_HEAP_TYPE_READBACK, PITCH * H);
    char *m; CHECK(data->Map(0, nullptr, (void **)&m));
    const float pos[4][4] = { { -1, -1, 0, 1 }, { -1, 3, 0, 1 }, { 3, -1, 0, 1 }, { 0.125f, -0.125f, 0, 1 } };
    const float red[4] = { 1, 0, 0, 0 };
    std::memset(m, 0, 4096);
    std::memcpy(m, pos, sizeof(pos));
    for (int i = 0; i < 4; i++) std::memcpy(m + 256 + 16 * i, red, 16);
    for (int i = 0; i < 32; i++) ((uint32_t *)(m + 512))[i] = 1;
    const D3D12_DRAW_INDEXED_ARGUMENTS args = { 1, 1, 7, 3, 0 };
    std::memcpy(m + 1024, &args, sizeof(args));
    data->Unmap(0, nullptr);
    const D3D12_GPU_VIRTUAL_ADDRESS va = data->GetGPUVirtualAddress();

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->Close();
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;

    const uint32_t GREEN = 0xff00ff00, YELLOW = 0xff00ffff;
    const D3D12_VERTEX_BUFFER_VIEW vpos = { va, 64, 16 }, vcol = { va + 256, 64, 16 }, vsize0 = { va + 256, 0, 16 };
    const D3D12_INDEX_BUFFER_VIEW isize0 = { va + 512, 0, DXGI_FORMAT_R32_UINT };
    struct Case {
        const char *kind, *name;
        int pso;
        const D3D12_VERTEX_BUFFER_VIEW *col; /* slot 1 */
        const D3D12_INDEX_BUFFER_VIEW *ib;
        int draw; /* 0 DrawInstanced(3), 1 DrawIndexedInstanced, 2 ExecuteIndirect */
        bool all; /* the whole target, or only pixel (4,4) */
        uint32_t want;
    };
    const Case cases[] = {
        { "vb", "both vertex buffers", TRIANGLE, &vcol, nullptr, 0, true, YELLOW },
        { "vb", "slot 1 left empty", TRIANGLE, nullptr, nullptr, 0, true, GREEN },
        { "vb", "both again", TRIANGLE, &vcol, nullptr, 0, true, YELLOW },
        { "vb", "slot 1 with size 0", TRIANGLE, &vsize0, nullptr, 0, true, GREEN },
        { "ib", "point, direct, no index buffer", POINT_, &vcol, nullptr, 1, false, YELLOW },
        { "ib", "point, indirect, no index buffer", POINT_, &vcol, nullptr, 2, false, YELLOW },
        { "ib", "point, indirect, size 0", POINT_, &vcol, &isize0, 2, false, YELLOW },
        { "ib", "geometry shader, direct, no index buffer", POINT_GS, &vcol, nullptr, 1, true, YELLOW },
        { "ib", "geometry shader, indirect, no index buffer", POINT_GS, &vcol, nullptr, 2, true, YELLOW },
        { "ib", "geometry shader, indirect, size 0", POINT_GS, &vcol, &isize0, 2, true, YELLOW },
    };
    int bad = 0;
    for (const Case &c : cases) {
        if (*only && std::strcmp(only, c.kind))
            continue;
        CHECK(alloc->Reset());
        CHECK(list->Reset(alloc, pso[c.pso]));
        const float blue[4] = { 0, 0, 1, 1 };
        D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)H, 0, 1 };
        D3D12_RECT sr = { 0, 0, (LONG)W, (LONG)H };
        list->SetGraphicsRootSignature(rs);
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list->ClearRenderTargetView(rtv, blue, 0, nullptr);
        list->IASetPrimitiveTopology(c.pso == TRIANGLE ? D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST : D3D_PRIMITIVE_TOPOLOGY_POINTLIST);
        list->IASetVertexBuffers(0, 1, &vpos);
        if (c.col)
            list->IASetVertexBuffers(1, 1, c.col);
        if (c.ib)
            list->IASetIndexBuffer(c.ib);
        if (c.draw == 0)
            list->DrawInstanced(3, 1, 0, 0);
        else if (c.draw == 1)
            list->DrawIndexedInstanced(args.IndexCountPerInstance, args.InstanceCount, args.StartIndexLocation, args.BaseVertexLocation, 0);
        else
            list->ExecuteIndirect(csig, 1, data, 1024, nullptr, 0);
        D3D12_RESOURCE_BARRIER b = {};
        b.Transition = { rt, 0, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE };
        list->ResourceBarrier(1, &b);
        D3D12_TEXTURE_COPY_LOCATION dst = {}, s = {};
        dst.pResource = out; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; dst.PlacedFootprint.Footprint = { td.Format, W, H, 1, PITCH };
        s.pResource = rt; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        list->CopyTextureRegion(&dst, 0, 0, 0, &s, nullptr);
        b.Transition = { rt, 0, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET };
        list->ResourceBarrier(1, &b);
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: %s: fence timeout\n", c.name); return 1; }
        const char *px; CHECK(out->Map(0, nullptr, (void **)&px));
        uint32_t got = c.want;
        for (UINT y = 0; y < H; y++)
            for (UINT x = 0; x < W; x++) {
                uint32_t v; std::memcpy(&v, px + PITCH * y + 4 * x, 4);
                if ((c.all || (x == 4 && y == 4)) && v != c.want)
                    got = v;
            }
        out->Unmap(0, nullptr);
        std::printf("%-45s %s (0x%08x, expected 0x%08x)\n", c.name, got == c.want ? "ok" : "BAD", got, c.want);
        bad += got != c.want;
    }
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
