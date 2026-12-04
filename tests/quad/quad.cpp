/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * P2 test: textured, indexed quad using every root parameter kind.
 *  - root signature 1.1: 4 root constants (b0, tint), root CBV (b1, position offset),
 *    SRV table (t0), sampler table (s0);
 *  - a 2x2 texture in a default heap, uploaded with GetCopyableFootprints + CopyTextureRegion;
 *    the vertex buffer goes through CopyBufferRegion;
 *  - the SRV is created in a CPU-only heap and copied to index 1 of the shader-visible heap
 *    (CopyDescriptorsSimple); the sampler is created directly in a shader-visible sampler heap;
 *  - 16-bit index buffer, DrawIndexedInstanced(6, ...).
 * Checks the four texel quadrants (point sampling, tinted) and the background.
 * Usage: quadtest.exe <dir with quad_vs.dxil / quad_ps.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

#include "m4dx_bridge.h"
#include "m4dx_private.h"

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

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

static bool read_pixel(ID3D12Resource *res, UINT x, UINT y, uint8_t out[4])
{
    IM4DXUnixObject *u;
    if (FAILED(res->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u)))
        return false;
    m4dx_debug_read_pixel_params p = {};
    p.texture = u->UnixHandle(); p.x = x; p.y = y;
    LONG st = m4dx_unix_call(M4DX_CALL_DEBUG_READ_PIXEL, &p);
    u->Release();
    std::memcpy(out, p.rgba, 4);
    return st == 0;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto vs = read_file(dir + "/quad_vs.dxil"), ps = read_file(dir + "/quad_ps.dxil");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    const UINT W = 640, H = 480, N = 2;
    WNDCLASSW wc = {}; wc.lpfnWndProc = wndproc; wc.hInstance = GetModuleHandleW(nullptr); wc.lpszClassName = L"m4dx_quad";
    RegisterClassW(&wc);
    RECT r = { 0, 0, (LONG)W, (LONG)H };
    AdjustWindowRect(&r, WS_OVERLAPPEDWINDOW, FALSE);
    HWND hwnd = CreateWindowW(L"m4dx_quad", L"M4DX quad test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 140, 140,
                              r.right - r.left, r.bottom - r.top, nullptr, nullptr, wc.hInstance, nullptr);

    IDXGIFactory4 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&factory));
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = W; sd.Height = H; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = N; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    IDXGISwapChain1 *sc1; CHECK(factory->CreateSwapChainForHwnd(queue, hwnd, &sd, nullptr, nullptr, &sc1));
    IDXGISwapChain3 *sc; CHECK(sc1->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&sc));

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = N;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE base = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    ID3D12Resource *bb[N];
    for (UINT i = 0; i < N; i++) {
        CHECK(sc->GetBuffer(i, __uuidof(ID3D12Resource), (void **)&bb[i]));
        dev->CreateRenderTargetView(bb[i], nullptr, { base.ptr + i * inc });
    }

    /* Root signature 1.1: [0] constants b0 x4, [1] CBV b1, [2] table SRV t0, [3] table sampler s0. */
    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_DESCRIPTOR_RANGE1 smp_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[4] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 4 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_CBV;
    params[1].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[1].ShaderVisibility = D3D12_SHADER_VISIBILITY_VERTEX;
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[2].DescriptorTable = { 1, &srv_range };
    params[2].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    params[3].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[3].DescriptorTable = { 1, &smp_range };
    params[3].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 4, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    D3D12_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "TEXCOORD", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 8, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
    pd.InputLayout = { layout, 2 };
    pd.pRootSignature = rs;
    pd.VS = { vs.data(), vs.size() };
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
    ID3D12PipelineState *pso; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    /* Upload heap: vertices, indices, the offset constant buffer and the texture rows. */
    struct V { float x, y, u, v; };
    V quad[] = { { -0.5f, 0.5f, 0, 0 }, { 0.5f, 0.5f, 1, 0 }, { 0.5f, -0.5f, 1, 1 }, { -0.5f, -0.5f, 0, 1 } };
    uint16_t idx[] = { 0, 1, 2, 0, 2, 3 };
    float offset[4] = { 0.25f, 0.0f, 0.0f, 0.0f };
    const uint32_t texels[4] = { 0xff0000ffu, 0xff00ff00u, 0xffff0000u, 0xffffffffu }; /* RGBA8: red, green / blue, white */

    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 2; td.Height = 2; td.DepthOrArraySize = 1; td.MipLevels = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1;
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp; UINT rows; UINT64 row_size, tex_bytes;
    dev->GetCopyableFootprints(&td, 0, 1, 1024, &fp, &rows, &row_size, &tex_bytes);
    bool fp_ok = fp.Offset == 1024 && fp.Footprint.RowPitch == 256 && rows == 2 && row_size == 8 && tex_bytes == 256 + 8;
    std::printf("footprint offset %llu pitch %u rows %u row %llu total %llu: %s\n", (unsigned long long)fp.Offset, fp.Footprint.RowPitch, rows,
                (unsigned long long)row_size, (unsigned long long)tex_bytes, fp_ok ? "ok" : "BAD");

    D3D12_HEAP_PROPERTIES up = {}; up.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 4096; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *upload; CHECK(dev->CreateCommittedResource(&up, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&upload));
    uint8_t *m; CHECK(upload->Map(0, nullptr, (void **)&m));
    std::memcpy(m + 0, quad, sizeof(quad));
    std::memcpy(m + 256, idx, sizeof(idx));
    std::memcpy(m + 512, offset, sizeof(offset));
    std::memcpy(m + fp.Offset, &texels[0], 8);
    std::memcpy(m + fp.Offset + fp.Footprint.RowPitch, &texels[2], 8);
    upload->Unmap(0, nullptr);
    D3D12_GPU_VIRTUAL_ADDRESS ua = upload->GetGPUVirtualAddress();
    D3D12_INDEX_BUFFER_VIEW ibv = { ua + 256, sizeof(idx), DXGI_FORMAT_R16_UINT };

    /* The vertex data goes through a default-heap copy (CopyBufferRegion). */
    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    bd.Width = 256;
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), sizeof(quad), sizeof(V) };
    ID3D12Resource *tex; CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&tex));

    /* Descriptors: SRV built in a CPU-only heap and copied to index 1 of the shader-visible heap. */
    D3D12_DESCRIPTOR_HEAP_DESC cd = {}; cd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; cd.NumDescriptors = 1;
    ID3D12DescriptorHeap *cpu_heap; CHECK(dev->CreateDescriptorHeap(&cd, __uuidof(ID3D12DescriptorHeap), (void **)&cpu_heap));
    cd.NumDescriptors = 4; cd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *srv_heap; CHECK(dev->CreateDescriptorHeap(&cd, __uuidof(ID3D12DescriptorHeap), (void **)&srv_heap));
    cd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER; cd.NumDescriptors = 2;
    ID3D12DescriptorHeap *smp_heap; CHECK(dev->CreateDescriptorHeap(&cd, __uuidof(ID3D12DescriptorHeap), (void **)&smp_heap));
    UINT sinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = DXGI_FORMAT_R8G8B8A8_UNORM; srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    srv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; srv.Texture2D.MipLevels = 1;
    dev->CreateShaderResourceView(tex, &srv, cpu_heap->GetCPUDescriptorHandleForHeapStart());
    D3D12_CPU_DESCRIPTOR_HANDLE srv_dst = srv_heap->GetCPUDescriptorHandleForHeapStart();
    srv_dst.ptr += sinc;
    dev->CopyDescriptorsSimple(1, srv_dst, cpu_heap->GetCPUDescriptorHandleForHeapStart(), D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_GPU_DESCRIPTOR_HANDLE srv_table = srv_heap->GetGPUDescriptorHandleForHeapStart();
    srv_table.ptr += sinc;
    D3D12_SAMPLER_DESC smp = {};
    smp.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    smp.AddressU = smp.AddressV = smp.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    smp.MaxLOD = D3D12_FLOAT32_MAX;
    dev->CreateSampler(&smp, smp_heap->GetCPUDescriptorHandleForHeapStart());

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    auto wait_idle = [&]() {
        if (FAILED(queue->Signal(fence, ++fv)) || FAILED(fence->SetEventOnCompletion(fv, ev)))
            return false;
        return WaitForSingleObject(ev, 5000) == WAIT_OBJECT_0;
    };

    /* Uploads. */
    list->CopyBufferRegion(vb, 0, upload, 0, sizeof(quad));
    D3D12_TEXTURE_COPY_LOCATION dst = {}, src = {};
    dst.pResource = tex; dst.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; dst.SubresourceIndex = 0;
    src.pResource = upload; src.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; src.PlacedFootprint = fp;
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    D3D12_RESOURCE_BARRIER ub[2] = {};
    for (int i = 0; i < 2; i++) {
        ub[i].Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        ub[i].Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        ub[i].Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
    }
    ub[0].Transition.pResource = vb; ub[0].Transition.StateAfter = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;
    ub[1].Transition.pResource = tex; ub[1].Transition.StateAfter = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    list->ResourceBarrier(2, ub);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);

    const float clear[4] = { 0.0f, 0.2f, 0.4f, 1.0f };
    const float tint[4] = { 1.0f, 0.5f, 1.0f, 1.0f };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)H, 0, 1 };
    D3D12_RECT sr = { 0, 0, (LONG)W, (LONG)H };
    UINT last = 0;
    for (int f = 0; f < 60; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
        if (!wait_idle()) { std::printf("FAIL: fence timeout\n"); return 1; }
        UINT bi = last = sc->GetCurrentBackBufferIndex();
        alloc->Reset();
        list->Reset(alloc, pso);
        ID3D12DescriptorHeap *heaps[] = { srv_heap, smp_heap };
        list->SetDescriptorHeaps(2, heaps);
        list->SetGraphicsRootSignature(rs);
        list->SetGraphicsRoot32BitConstants(0, 4, tint, 0);
        list->SetGraphicsRootConstantBufferView(1, ua + 512);
        list->SetGraphicsRootDescriptorTable(2, srv_table);
        list->SetGraphicsRootDescriptorTable(3, smp_heap->GetGPUDescriptorHandleForHeapStart());
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        D3D12_RESOURCE_BARRIER b = {};
        b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b.Transition.pResource = bb[bi];
        b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
        list->ResourceBarrier(1, &b);
        D3D12_CPU_DESCRIPTOR_HANDLE rtv = { base.ptr + bi * inc };
        list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list->ClearRenderTargetView(rtv, clear, 0, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->IASetIndexBuffer(&ibv);
        list->DrawIndexedInstanced(6, 1, 0, 0, 0);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        list->ResourceBarrier(1, &b);
        CHECK(list->Close());
        queue->ExecuteCommandLists(1, lists);
        CHECK(sc->Present(1, 0));
    }
    if (!wait_idle()) { std::printf("FAIL: fence timeout\n"); return 1; }

    /* Quad spans x -0.25..0.75, y -0.5..0.5 in NDC = pixels x 240..560, y 120..360. */
    struct Probe { UINT x, y; int r, g, b; const char *what; } probes[] = {
        { 320, 180, 255, 0, 0, "top-left texel, red" },
        { 480, 180, 0, 128, 0, "top-right texel, green x tint 0.5" },
        { 320, 300, 0, 0, 255, "bottom-left texel, blue" },
        { 480, 300, 255, 128, 255, "bottom-right texel, white x tint" },
        { 100, 240, 0, 51, 102, "background" },
        { 600, 240, 0, 51, 102, "right of the offset quad" },
    };
    auto within = [](int a, int b, int t) { return std::abs(a - b) <= t; };
    bool all = fp_ok;
    for (auto &p : probes) {
        uint8_t px[4] = {};
        bool ok = read_pixel(bb[last], p.x, p.y, px) && within(px[0], p.r, 2) && within(px[1], p.g, 2) && within(px[2], p.b, 2);
        std::printf("(%u,%u) = %u %u %u (expect %d %d %d, %s): %s\n", p.x, p.y, px[0], px[1], px[2], p.r, p.g, p.b, p.what, ok ? "ok" : "BAD");
        all = all && ok;
    }
    std::printf("%s\n", all ? "PASS" : "FAIL");
    Sleep(1000);
    return all ? 0 : 1;
}
