/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Resident Evil 4's shadow-map copy: depth drawn into the slices of an R32_TYPELESS array (1024x1024, 32 slices), then each slice
 * copied into a second one by a full-screen pixel shader that Loads it and writes SV_Depth. The game's shader declares Texture2D
 * and its view is a one-slice TEXTURE2DARRAY.
 *  same   Shader and view agree about being an array.
 *  mixed  A Texture2D reads a one-slice array view: defined in Metal only with M4DX_TEXTURE_ARRAYS=1.
 *  reverse  A Texture2DArray reads a 2D view: M4DX doesn't handle it.
 * Shaders are compiled at run time (SM 5.0 DXBC). Usage: texarraydrawtest.exe [same|mixed] (default both)
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const char SRC[] =
    "cbuffer C : register(b0) { float z; };\n"
    "float4 VSMain(uint id : SV_VertexID) : SV_Position { return float4(id == 2 ? 3 : -1, id == 1 ? 3 : -1, z, 1); }\n"
    "#ifdef ARRAY\n"
    "Texture2DArray<float> t : register(t0);\n"
    "float PSMain(float4 p : SV_Position) : SV_Depth { return t.Load(int4(p.xy, 0, 0)); }\n"
    "#else\n"
    "Texture2D<float> t : register(t0);\n"
    "float PSMain(float4 p : SV_Position) : SV_Depth { return t.Load(int3(p.xy, 0)); }\n"
    "#endif\n";

struct Macro { const char *name, *def; };

static D3D12_SHADER_BYTECODE compile(const char *entry, const char *target, bool array)
{
    typedef HRESULT(WINAPI * Fn)(const void *, SIZE_T, const char *, const Macro *, void *, const char *, const char *, UINT, UINT, ID3DBlob **, ID3DBlob **);
    HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
    Fn fn = m ? (Fn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    const Macro on[] = { { "ARRAY", "1" }, { nullptr, nullptr } };
    ID3DBlob *code = nullptr, *err = nullptr;
    if (!fn || FAILED(fn(SRC, sizeof(SRC) - 1, "texarraydraw", array ? on : nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("FAIL: D3DCompile(%s): %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        std::exit(1);
    }
    return { code->GetBufferPointer(), code->GetBufferSize() };
}

static const UINT N = 1024, SLICES = 32, PITCH = N * 4;
static const UINT TESTED[] = { 0, 1, 7, 31 };

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER x = {};
    x.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &x);
}

int main(int argc, char **argv)
{
    const char *only = argc > 1 ? argv[1] : "";
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {};
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 0 };
    D3D12_ROOT_PARAMETER rp[2] = {};
    rp[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; rp[0].Constants = { 0, 0, 1 };
    rp[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; rp[1].DescriptorTable = { 1, &range };
    D3D12_ROOT_SIGNATURE_DESC rsd = { 2, rp, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    ID3D12PipelineState *pso[3]; /* copy with Texture2D, with Texture2DArray; depth only */
    for (int i = 0; i < 3; i++) {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
        pd.pRootSignature = rs; pd.VS = compile("VSMain", "vs_5_0", false);
        if (i < 2)
            pd.PS = compile("PSMain", "ps_5_0", i == 1);
        pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE; pd.RasterizerState.DepthClipEnable = TRUE;
        pd.DepthStencilState.DepthEnable = TRUE; pd.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
        pd.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS;
        pd.SampleMask = UINT_MAX; pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        pd.DSVFormat = DXGI_FORMAT_D32_FLOAT; pd.SampleDesc.Count = 1;
        CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }

    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    ID3D12Resource *tex[2], *back; /* 0: drawn, 1: the copies */
    for (ID3D12Resource *&t : tex) {
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = td.Height = N;
        td.DepthOrArraySize = SLICES; td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_TYPELESS; td.SampleDesc.Count = 1;
        td.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        const D3D12_CLEAR_VALUE cv = { DXGI_FORMAT_D32_FLOAT, {} };
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_DEPTH_WRITE, &cv, __uuidof(ID3D12Resource), (void **)&t));
    }
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = PITCH * N; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    hp.Type = D3D12_HEAP_TYPE_READBACK;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&back));

    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
    D3D12_DESCRIPTOR_HEAP_DESC dd = { D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    ID3D12DescriptorHeap *heap, *dsv;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    CHECK(dev->CreateDescriptorHeap(&dd, __uuidof(ID3D12DescriptorHeap), (void **)&dsv));
    const D3D12_CPU_DESCRIPTOR_HANDLE dh = dsv->GetCPUDescriptorHandleForHeapStart();

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    auto run = [&](const char *what) {
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: %s: fence timeout\n", what); std::exit(1); }
        CHECK(alloc->Reset());
        CHECK(list->Reset(alloc, nullptr));
    };
    /* A full-screen triangle into one slice, over the left `width` pixels, after a clear to `clear`. */
    auto draw = [&](ID3D12Resource *t, UINT slice, ID3D12PipelineState *p, float clear, float z, UINT width) {
        D3D12_DEPTH_STENCIL_VIEW_DESC vd = {}; vd.Format = DXGI_FORMAT_D32_FLOAT; vd.ViewDimension = D3D12_DSV_DIMENSION_TEXTURE2DARRAY;
        vd.Texture2DArray.FirstArraySlice = slice; vd.Texture2DArray.ArraySize = 1;
        dev->CreateDepthStencilView(t, &vd, dh);
        const D3D12_VIEWPORT vp = { 0, 0, (float)N, (float)N, 0, 1 };
        const D3D12_RECT sr = { 0, 0, (LONG)width, (LONG)N };
        list->ClearDepthStencilView(dh, D3D12_CLEAR_FLAG_DEPTH, clear, 0, 0, nullptr);
        list->OMSetRenderTargets(0, nullptr, FALSE, &dh);
        list->SetGraphicsRootSignature(rs);
        list->SetPipelineState(p);
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->SetGraphicsRoot32BitConstants(0, 1, &z, 0);
        list->DrawInstanced(3, 1, 0, 0);
    };
    /* Slice i holds (1 + i) / 64 on the left, 1 on the right. */
    for (UINT s : TESTED)
        draw(tex[0], s, pso[2], 1.0f, (1.0f + s) / 64, N / 2);
    transition(list, tex[0], D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    run("fill");

    int bad = 0;
    for (int k = 0; k < 4; k++) {
        const bool shader_array = k & 1, view_array = (k >> 1) != 0;
        if (std::strcmp(only, shader_array == view_array ? "same" : shader_array ? "reverse" : "mixed") && (*only || (shader_array && !view_array)))
            continue;
        for (UINT s : TESTED) {
            if (!view_array && s)
                continue;
            D3D12_SHADER_RESOURCE_VIEW_DESC sd = {}; sd.Format = DXGI_FORMAT_R32_FLOAT; sd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
            if (view_array) {
                sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY; sd.Texture2DArray.MipLevels = 1;
                sd.Texture2DArray.FirstArraySlice = s; sd.Texture2DArray.ArraySize = 1;
            } else {
                sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D; sd.Texture2D.MipLevels = 1;
            }
            dev->CreateShaderResourceView(tex[0], &sd, heap->GetCPUDescriptorHandleForHeapStart());
            ID3D12DescriptorHeap *heaps[] = { heap };
            list->SetDescriptorHeaps(1, heaps);
            list->SetGraphicsRootSignature(rs);
            list->SetGraphicsRootDescriptorTable(1, heap->GetGPUDescriptorHandleForHeapStart());
            draw(tex[1], s, pso[shader_array], 0.75f, 0.5f, N);
            transition(list, tex[1], D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION d = {}, c = {};
            d.pResource = back; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; d.PlacedFootprint.Footprint = { DXGI_FORMAT_R32_TYPELESS, N, N, 1, PITCH };
            c.pResource = tex[1]; c.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; c.SubresourceIndex = s;
            list->CopyTextureRegion(&d, 0, 0, 0, &c, nullptr);
            transition(list, tex[1], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_DEPTH_WRITE);
            run("copy");
            const float want[2] = { (1.0f + s) / 64, 1.0f };
            const float *px; CHECK(back->Map(0, nullptr, (void **)&px));
            UINT wrong = 0; float got = 0;
            for (UINT i = 0; i < N * N; i++)
                if (px[i] != want[i % N >= N / 2]) {
                    got = px[i];
                    wrong++;
                }
            back->Unmap(0, nullptr);
            std::printf("%-15s %-10s slice %2u  ", shader_array ? "Texture2DArray," : "Texture2D,", view_array ? "array view" : "2D view", s);
            if (wrong)
                std::printf("BAD (%u of %u pixels wrong, the last %g; want %g and %g)\n", wrong, N * N, got, want[0], want[1]);
            else
                std::printf("ok\n");
            bad += wrong != 0;
        }
    }
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
