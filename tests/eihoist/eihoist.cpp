/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Many ExecuteIndirect draws with root constants in their records, in one render pass (M4DX_EI_HOIST prepares them together before
 * the pass). Each draws up to two one-pixel columns into an R32_UINT target. What must stay in order:
 *  - a plain root constant and the pipeline, changed between the draws;
 *  - a barrier on a texture in between (the look-ahead goes past it);
 *  - the argument buffer, overwritten by a copy in the middle of the list (it must not);
 *  - every third draw takes its count (1 of at most 2) from a buffer.
 * Shaders are compiled at run time (SM 5.0 DXBC). Usage: eihoisttest.exe
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const char SRC[] =
    "cbuffer A : register(b0) { uint col, value; };\n" /* from the record */
    "cbuffer B : register(b1) { uint bias; };\n"       /* from the list */
    "float4 VSMain(uint id : SV_VertexID) : SV_Position {\n"
    "    float x = (col + (id & 1)) / 128.0 - 1;\n"
    "    return float4(x, id & 2 ? 1 : -1, 0, 1);\n"
    "}\n"
    "uint PSMain() : SV_Target { return value + bias; }\n"
    "uint PSMain2() : SV_Target { return value + bias + 1000000; }\n";

static D3D12_SHADER_BYTECODE compile(const char *entry, const char *target)
{
    typedef HRESULT(WINAPI * Fn)(const void *, SIZE_T, const char *, const void *, void *, const char *, const char *, UINT, UINT, ID3DBlob **, ID3DBlob **);
    HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
    Fn fn = m ? (Fn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    ID3DBlob *code = nullptr, *err = nullptr;
    if (!fn || FAILED(fn(SRC, sizeof(SRC) - 1, "eihoist", nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("FAIL: D3DCompile(%s): %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        std::exit(1);
    }
    return { code->GetBufferPointer(), code->GetBufferSize() };
}

static const UINT W = 256, H = 4, DRAWS = W / 2, CHANGE = 70, PITCH = W * 4;
struct Record { uint32_t col, value; D3D12_DRAW_ARGUMENTS draw; };
static_assert(sizeof(Record) == 24, "record");
static ID3D12Device *dev;

static ID3D12Resource *buffer(D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1;
    d.DepthOrArraySize = 1; d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

static ID3D12Resource *texture(DXGI_FORMAT f, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = W; d.Height = H;
    d.DepthOrArraySize = 1; d.MipLevels = 1; d.Format = f; d.SampleDesc.Count = 1; d.Flags = flags;
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER x = {};
    x.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &x);
}

int main()
{
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {};
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER rp[2] = {};
    rp[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; rp[0].Constants = { 0, 0, 2 };
    rp[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; rp[1].Constants = { 1, 0, 1 };
    D3D12_ROOT_SIGNATURE_DESC rsd = { 2, rp, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    ID3D12PipelineState *pso[2];
    for (int i = 0; i < 2; i++) {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
        pd.pRootSignature = rs; pd.VS = compile("VSMain", "vs_5_0"); pd.PS = compile(i ? "PSMain2" : "PSMain", "ps_5_0");
        pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE; pd.RasterizerState.DepthClipEnable = TRUE;
        pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        pd.SampleMask = UINT_MAX; pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        pd.NumRenderTargets = 1; pd.RTVFormats[0] = DXGI_FORMAT_R32_UINT; pd.SampleDesc.Count = 1;
        CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }
    D3D12_INDIRECT_ARGUMENT_DESC arg[2] = {};
    arg[0].Type = D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT; arg[0].Constant = { 0, 0, 2 };
    arg[1].Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
    D3D12_COMMAND_SIGNATURE_DESC csd = { sizeof(Record), 2, arg, 0 };
    ID3D12CommandSignature *csig; CHECK(dev->CreateCommandSignature(&csd, rs, __uuidof(ID3D12CommandSignature), (void **)&csig));

    /* Upload: the records before and after the change (values 1000 + column, 5000 + column), then the count 1. */
    const UINT64 set = sizeof(Record) * W;
    ID3D12Resource *up = buffer(D3D12_HEAP_TYPE_UPLOAD, 2 * set + 4, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *args = buffer(D3D12_HEAP_TYPE_DEFAULT, set, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *back = buffer(D3D12_HEAP_TYPE_READBACK, PITCH * H, D3D12_RESOURCE_STATE_COPY_DEST);
    char *m; CHECK(up->Map(0, nullptr, (void **)&m));
    for (UINT k = 0; k < 2; k++)
        for (UINT i = 0; i < W; i++)
            ((Record *)(m + k * set))[i] = { i, (k ? 5000u : 1000u) + i, { 4, 1, 0, 0 } };
    *(uint32_t *)(m + 2 * set) = 1;
    up->Unmap(0, nullptr);
    ID3D12Resource *rt = texture(DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12Resource *other = texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    const D3D12_CPU_DESCRIPTOR_HANDLE rtv = heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rtv);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso[0], __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->CopyBufferRegion(args, 0, up, 0, set);
    transition(list, args, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
    const D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)H, 0, 1 };
    const D3D12_RECT sr = { 0, 0, (LONG)W, (LONG)H };
    const float zero[4] = {};
    list->SetGraphicsRootSignature(rs);
    list->RSSetViewports(1, &vp);
    list->RSSetScissorRects(1, &sr);
    list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
    list->ClearRenderTargetView(rtv, zero, 0, nullptr);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    D3D12_RESOURCE_STATES st = D3D12_RESOURCE_STATE_COPY_DEST;
    uint32_t want[W] = {};
    for (UINT i = 0; i < DRAWS; i++) {
        if (i == CHANGE) {
            transition(list, args, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COPY_DEST);
            list->CopyBufferRegion(args, 0, up, set, set);
            transition(list, args, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
        }
        if (i % 5 == 4) {
            const D3D12_RESOURCE_STATES next = st == D3D12_RESOURCE_STATE_COPY_DEST ? D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE : D3D12_RESOURCE_STATE_COPY_DEST;
            transition(list, other, st, next);
            st = next;
        }
        const bool second = i % 7 > 3, counted = i % 3 == 2;
        const UINT bias = i * 10000000;
        list->SetPipelineState(pso[second]);
        list->SetGraphicsRoot32BitConstant(1, bias, 0);
        list->ExecuteIndirect(csig, 2, args, 2 * i * sizeof(Record), counted ? up : nullptr, counted ? 2 * set : 0);
        for (UINT k = 0; k < (counted ? 1u : 2u); k++)
            want[2 * i + k] = (i < CHANGE ? 1000 : 5000) + 2 * i + k + bias + (second ? 1000000 : 0);
    }
    transition(list, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION d = {}, s = {};
    d.pResource = back; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; d.PlacedFootprint.Footprint = { DXGI_FORMAT_R32_UINT, W, H, 1, PITCH };
    s.pResource = rt; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    list->CopyTextureRegion(&d, 0, 0, 0, &s, nullptr);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }
    const uint32_t *px; CHECK(back->Map(0, nullptr, (void **)&px));
    UINT bad = 0;
    for (UINT i = 0; i < W * H; i++)
        if (px[i] != want[i % W] && bad++ < 8)
            std::printf("BAD: column %u (draw %u), row %u: %u, want %u\n", i % W, i % W / 2, i / W, px[i], want[i % W]);
    std::printf("%s: %u of %u pixels wrong\n", bad ? "FAIL" : "PASS", bad, W * H);
    return bad ? 1 : 0;
}
