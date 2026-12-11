/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Layered rendering through a pass-through geometry shader (layer.hlsl, compiled at runtime with D3DCompile
 * to SM 5.0 DXBC): the GS copies its triangle and writes SV_RenderTargetArrayIndex from a VS output computed
 * from SV_InstanceID and a root constant, the shape of UE4's translucency-volume "write to slice" passes.
 * With M4DX_GS_PASSTHRU=1 the VSMain pipeline runs without the GS (gs_passthru.rs); the VSAttr pipeline (layer
 * plus a vertex attribute) keeps the GS emulation. Both must give the same slices: a 4-slice 8x8 RGBA8 array
 * cleared to blue, a full-target quad drawn with 2 instances and MinZ 1, so slices 1 and 2 get red
 * (layer * 40 + 10) and slices 0 and 3 stay blue.
 * Usage: layertest.exe <dir with layer.hlsl>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

typedef HRESULT(WINAPI *D3DCompileFn)(const void *, SIZE_T, const char *, const void *, void *, const char *, const char *, UINT, UINT,
                                       ID3DBlob **, ID3DBlob **);

static std::vector<char> d3dcompile(const std::string &src, const char *entry, const char *target)
{
    static D3DCompileFn fn;
    if (!fn) {
        HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
        fn = m ? (D3DCompileFn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    }
    std::vector<char> out;
    ID3DBlob *code = nullptr, *err = nullptr;
    if (!fn || FAILED(fn(src.data(), src.size(), "layer.hlsl", nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("D3DCompile(%s) failed: %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        return out;
    }
    const char *p = (const char *)code->GetBufferPointer();
    out.assign(p, p + code->GetBufferSize());
    return out;
}

static std::string read_file(const std::string &p)
{
    std::string s;
    if (FILE *f = std::fopen(p.c_str(), "rb")) {
        char b[4096]; size_t n;
        while ((n = std::fread(b, 1, sizeof(b), f)) > 0) s.append(b, n);
        std::fclose(f);
    }
    return s;
}

int main(int argc, char **argv)
{
    std::string src = read_file(std::string(argc > 1 ? argv[1] : ".") + "/layer.hlsl");
    if (src.empty()) { std::printf("FAIL: no layer.hlsl\n"); return 1; }
    auto vs = d3dcompile(src, "VSMain", "vs_5_0"), vs_attr = d3dcompile(src, "VSAttr", "vs_5_0");
    auto gs = d3dcompile(src, "GSMain", "gs_5_0"), ps = d3dcompile(src, "PSMain", "ps_5_0");
    if (vs.empty() || vs_attr.empty() || gs.empty() || ps.empty()) { std::printf("FAIL: compile\n"); return 1; }

    const UINT W = 8, H = 8, LAYERS = 4, PITCH = 256;
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER rp = {};
    rp.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    rp.Constants.Num32BitValues = 1;
    rp.ShaderVisibility = D3D12_SHADER_VISIBILITY_VERTEX;
    D3D12_ROOT_SIGNATURE_DESC rsd = {}; rsd.NumParameters = 1; rsd.pParameters = &rp;
    rsd.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    D3D12_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "LAYER", 0, DXGI_FORMAT_R32_UINT, 0, 8, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    ID3D12PipelineState *pso[2];
    for (int i = 0; i < 2; i++) {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
        pd.InputLayout = { layout, 2 };
        pd.pRootSignature = rs;
        pd.VS = i == 0 ? D3D12_SHADER_BYTECODE{ vs.data(), vs.size() } : D3D12_SHADER_BYTECODE{ vs_attr.data(), vs_attr.size() };
        pd.GS = { gs.data(), gs.size() };
        pd.PS = { ps.data(), ps.size() };
        pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        pd.RasterizerState.DepthClipEnable = TRUE;
        pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        pd.SampleMask = UINT_MAX;
        pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        pd.NumRenderTargets = 1;
        pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        pd.SampleDesc.Count = 1;
        CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }

    D3D12_HEAP_PROPERTIES def = {}; def.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = H;
    td.DepthOrArraySize = LAYERS; td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1;
    td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt; CHECK(dev->CreateCommittedResource(&def, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = 1;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    D3D12_RENDER_TARGET_VIEW_DESC rvd = {}; rvd.Format = td.Format; rvd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
    rvd.Texture2DArray.ArraySize = LAYERS;
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, &rvd, rtv);

    struct V { float x, y; UINT layer; };
    const V quad[] = { { -1, -1, 0 }, { -1, 1, 0 }, { 1, -1, 0 }, { 1, 1, 0 } };
    D3D12_HEAP_PROPERTIES up = {}; up.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_HEAP_PROPERTIES rb = {}; rb.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = sizeof(quad); bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&up, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    void *mapped; CHECK(vb->Map(0, nullptr, &mapped)); std::memcpy(mapped, quad, sizeof(quad)); vb->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), sizeof(quad), sizeof(V) };
    bd.Width = PITCH * H * LAYERS;
    ID3D12Resource *out; CHECK(dev->CreateCommittedResource(&rb, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&out));

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->Close();
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    const float blue[4] = { 0, 0, 1, 1 };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)H, 0, 1 };
    D3D12_RECT sr = { 0, 0, (LONG)W, (LONG)H };
    bool ok = true;
    for (int i = 0; i < 2; i++) {
        alloc->Reset();
        list->Reset(alloc, pso[i]);
        list->SetGraphicsRootSignature(rs);
        list->SetGraphicsRoot32BitConstant(0, 1, 0);
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list->ClearRenderTargetView(rtv, blue, 0, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->DrawInstanced(4, 2, 0, 0);
        D3D12_RESOURCE_BARRIER b = {};
        b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b.Transition.pResource = rt;
        b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
        list->ResourceBarrier(1, &b);
        for (UINT l = 0; l < LAYERS; l++) {
            D3D12_TEXTURE_COPY_LOCATION dst = {}, s = {};
            dst.pResource = out; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint.Offset = (UINT64)PITCH * H * l;
            dst.PlacedFootprint.Footprint = { td.Format, W, H, 1, PITCH };
            s.pResource = rt; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; s.SubresourceIndex = l;
            list->CopyTextureRegion(&dst, 0, 0, 0, &s, nullptr);
        }
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_SOURCE;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
        list->ResourceBarrier(1, &b);
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }
        const uint8_t *px; D3D12_RANGE all = { 0, (SIZE_T)bd.Width };
        CHECK(out->Map(0, &all, (void **)&px));
        for (UINT l = 0; l < LAYERS; l++) {
            int want_r = (l == 1 || l == 2) ? (int)l * 40 + 10 : 0, want_b = (l == 1 || l == 2) ? 0 : 255;
            for (UINT y = 0; y < H; y++)
                for (UINT x = 0; x < W; x++) {
                    const uint8_t *p = px + PITCH * H * l + PITCH * y + 4 * x;
                    if (std::abs(p[0] - want_r) > 1 || p[2] != want_b) {
                        std::printf("%s slice %u (%u,%u) = %u %u %u %u, expected r %d b %d\n", i ? "VSAttr" : "VSMain", l, x, y, p[0], p[1], p[2], p[3], want_r, want_b);
                        ok = false;
                        x = W, y = H;
                    }
                }
        }
        out->Unmap(0, nullptr);
        std::printf("%s: %s\n", i ? "VSAttr (GS kept)" : "VSMain (GS pass-through)", ok ? "ok" : "BAD");
    }
    std::printf("%s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
