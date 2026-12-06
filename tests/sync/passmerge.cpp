/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * M4DX_PASS_MERGE (queue mode): interleaved render passes of disjoint targets (A, B, A, B, ...) with
 * only UAV barriers between them become one encoder per target (queue.rs Interp::parked). This test
 * checks that the result is still the API-order result, in the independent cases the layer merges and
 * in dependent ones it must not:
 *   1. A, B, A, B in one list;
 *   2. A, B in each of three lists of one ExecuteCommandLists call (HZD's shadow-map pattern), with UAV
 *      barriers between the passes;
 *   3. A, B, A, then a copy of A (transition barriers), then B: the copy must see both A passes, and
 *      B's second pass comes after it;
 *   4. A, B | A, copy of B, B (two lists of one call): the copy must see only the first B;
 *   5. A, B, C, A (three targets; nothing to merge).
 * Each pass draws with a different colour over part of the target, so a pass encoded out of order
 * shows up as a wrong half. Run it with and without M4DX_PASS_MERGE=1 M4DX_UAV_TRACK=1.
 * Usage: passmergetest.exe <dir with triangle_vs.dxil / triangle_ps.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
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

static ID3D12Device *dev;
static ID3D12CommandQueue *queue;
static const int NL = 3;
static ID3D12CommandAllocator *allocs[NL];
static ID3D12GraphicsCommandList *lists[NL];
static ID3D12GraphicsCommandList *list;
static ID3D12Fence *fence;
static HANDLE ev;
static UINT64 fv;

/* Submits the first n lists in one ExecuteCommandLists call and waits. */
static bool run(int n)
{
    for (int i = 0; i < n; i++)
        if (FAILED(lists[i]->Close()))
            return false;
    queue->ExecuteCommandLists(n, (ID3D12CommandList **)lists);
    queue->Signal(fence, ++fv);
    fence->SetEventOnCompletion(fv, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0)
        return false;
    for (int i = 0; i < n; i++) {
        allocs[i]->Reset();
        lists[i]->Reset(allocs[i], nullptr);
    }
    list = lists[0];
    return true;
}

static void transition(ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    br.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    list->ResourceBarrier(1, &br);
}

static void uav_barrier()
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    list->ResourceBarrier(1, &br);
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto vs = read_file(dir + "/triangle_vs.dxil"), ps = read_file(dir + "/triangle_ps.dxil");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    for (int i = 0; i < NL; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&allocs[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocs[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&lists[i]));
    }
    list = lists[0];
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);

    /* Targets A, B, C and a copy destination D (64x64 RGBA8). */
    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 64; td.Height = 64; td.DepthOrArraySize = 1; td.MipLevels = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *tex[4];
    for (auto &t : tex)
        CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&t));
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 4 * 64 * 256; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb; CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));

    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 4;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv[4];
    D3D12_RENDER_TARGET_VIEW_DESC rvd = {}; rvd.Format = td.Format; rvd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
    for (int i = 0; i < 4; i++) {
        rtv[i] = { rtvs->GetCPUDescriptorHandleForHeapStart().ptr + i * dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) };
        dev->CreateRenderTargetView(tex[i], &rvd, rtv[i]);
    }

    D3D12_ROOT_SIGNATURE_DESC rsd = {}; rsd.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 12, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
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
    pd.RTVFormats[0] = td.Format;
    pd.SampleDesc.Count = 1;
    ID3D12PipelineState *pso; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    /* Shapes: FULL (one big triangle) and LEFT (x < 32, two triangles), in each colour. */
    enum { RED, GREEN, BLUE, WHITE, NCOL };
    const float col[NCOL][4] = { { 1, 0, 0, 1 }, { 0, 1, 0, 1 }, { 0, 0, 1, 1 }, { 1, 1, 1, 1 } };
    const uint32_t rgba[NCOL] = { 0xff0000ffu, 0xff00ff00u, 0xffff0000u, 0xffffffffu };
    struct V { float x, y, z, r, g, b, a; };
    std::vector<V> verts;
    for (int c = 0; c < NCOL; c++) {
        const float *k = col[c];
        V full[] = { { -1, -1, 0.5f, k[0], k[1], k[2], k[3] }, { -1, 3, 0.5f, k[0], k[1], k[2], k[3] }, { 3, -1, 0.5f, k[0], k[1], k[2], k[3] } };
        V left[] = { { -1, -1, 0.5f, k[0], k[1], k[2], k[3] }, { -1, 1, 0.5f, k[0], k[1], k[2], k[3] }, { 0, -1, 0.5f, k[0], k[1], k[2], k[3] },
                     { 0, -1, 0.5f, k[0], k[1], k[2], k[3] }, { -1, 1, 0.5f, k[0], k[1], k[2], k[3] }, { 0, 1, 0.5f, k[0], k[1], k[2], k[3] } };
        verts.insert(verts.end(), full, full + 3);
        verts.insert(verts.end(), left, left + 6);
    }
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC vd = bd; vd.Width = verts.size() * sizeof(V);
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &vd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    void *mapped; CHECK(vb->Map(0, nullptr, &mapped));
    std::memcpy(mapped, verts.data(), vd.Width);
    vb->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), (UINT)vd.Width, sizeof(V) };

    /* One pass: SetRenderTargets(t) and a FULL or LEFT draw in colour c. */
    auto pass = [&](int t, int c, bool full) {
        list->SetGraphicsRootSignature(rs);
        list->SetPipelineState(pso);
        D3D12_VIEWPORT vp = { 0, 0, 64, 64, 0, 1 };
        D3D12_RECT sr = { 0, 0, 64, 64 };
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        list->OMSetRenderTargets(1, &rtv[t], FALSE, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->DrawInstanced(full ? 3 : 6, 1, c * 9 + (full ? 0 : 3), 0);
    };
    /* Copies texture t into slot t of the readback buffer (in the open list). */
    auto readback = [&](int t) {
        transition(tex[t], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION s = {}, d = {};
        s.pResource = tex[t]; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        d.pResource = rb; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        d.PlacedFootprint.Offset = (UINT64)t * 64 * 256;
        d.PlacedFootprint.Footprint = { td.Format, 64, 64, 1, 256 };
        list->CopyTextureRegion(&d, 0, 0, 0, &s, nullptr);
        transition(tex[t], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
    };
    /* Copies texture s into texture d (both left in RENDER_TARGET). */
    auto copy = [&](int s, int d) {
        transition(tex[s], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(tex[d], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST);
        list->CopyResource(tex[d], tex[s]);
        transition(tex[d], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET);
        transition(tex[s], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
    };
    auto compare = [&](const char *name, int t, uint32_t left, uint32_t right) -> bool {
        uint8_t *m = nullptr;
        if (FAILED(rb->Map(0, nullptr, (void **)&m))) return false;
        UINT bad = 0;
        for (int y = 0; y < 64; y++)
            for (int x = 0; x < 64; x++) {
                uint32_t got; std::memcpy(&got, m + (size_t)t * 64 * 256 + y * 256 + x * 4, 4);
                uint32_t want = x < 32 ? left : right;
                if (got != want && bad++ < 3) std::printf("  %s, texture %d: %d,%d = %08x, expected %08x\n", name, t, x, y, got, want);
            }
        rb->Unmap(0, nullptr);
        std::printf("%s, texture %d: %u texels wrong\n", name, t, bad);
        return bad == 0;
    };
    const float black[4] = { 0, 0, 0, 1 };
    auto clear_all = [&]() -> bool {
        for (int t = 0; t < 4; t++)
            list->ClearRenderTargetView(rtv[t], black, 0, nullptr);
        return run(1);
    };
    /* Reads back the textures in `ts` in a list of their own. */
    auto read_all = [&](std::initializer_list<int> ts) -> bool {
        for (int t : ts)
            readback(t);
        return run(1);
    };
    bool ok = true;

    /* 1. A, B, A, B in one list. */
    if (!clear_all()) { std::printf("FAIL: submit\n"); return 1; }
    pass(0, BLUE, true);
    pass(1, GREEN, true);
    uav_barrier();
    pass(0, GREEN, false);
    pass(1, BLUE, false);
    if (!run(1) || !read_all({ 0, 1 })) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("A B A B in one list", 0, rgba[GREEN], rgba[BLUE]);
    ok &= compare("A B A B in one list", 1, rgba[BLUE], rgba[GREEN]);

    /* 2. A, B in each of three lists of one call (the last A/B pair wins on the left). */
    if (!clear_all()) { std::printf("FAIL: submit\n"); return 1; }
    for (int i = 0; i < NL; i++) {
        list = lists[i];
        uav_barrier();
        pass(0, i == 0 ? BLUE : i == 1 ? RED : GREEN, i == 0);
        uav_barrier();
        pass(1, i == 0 ? GREEN : i == 1 ? RED : BLUE, i == 0);
        uav_barrier();
    }
    list = lists[0];
    if (!run(NL) || !read_all({ 0, 1 })) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("A B per list, three lists", 0, rgba[GREEN], rgba[BLUE]);
    ok &= compare("A B per list, three lists", 1, rgba[BLUE], rgba[GREEN]);

    /* 3. A, B, A, copy A -> D, B: D holds both A passes. */
    if (!clear_all()) { std::printf("FAIL: submit\n"); return 1; }
    pass(0, BLUE, true);
    pass(1, GREEN, true);
    pass(0, GREEN, false);
    copy(0, 3);
    pass(1, BLUE, false);
    if (!run(1) || !read_all({ 0, 1, 3 })) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("copy of A after A B A", 3, rgba[GREEN], rgba[BLUE]);
    ok &= compare("copy of A after A B A", 0, rgba[GREEN], rgba[BLUE]);
    ok &= compare("copy of A after A B A", 1, rgba[BLUE], rgba[GREEN]);

    /* 4. Two lists of one call: A, B | A, copy B -> D, B. D must hold the first B only. */
    if (!clear_all()) { std::printf("FAIL: submit\n"); return 1; }
    list = lists[0];
    pass(0, BLUE, true);
    pass(1, GREEN, true);
    list = lists[1];
    pass(0, GREEN, false);
    copy(1, 3);
    pass(1, WHITE, false);
    list = lists[0];
    if (!run(2) || !read_all({ 0, 1, 3 })) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("copy of B between lists", 3, rgba[GREEN], rgba[GREEN]);
    ok &= compare("copy of B between lists", 0, rgba[GREEN], rgba[BLUE]);
    ok &= compare("copy of B between lists", 1, rgba[WHITE], rgba[GREEN]);

    /* 5. A, B, C, A: three targets. */
    if (!clear_all()) { std::printf("FAIL: submit\n"); return 1; }
    pass(0, BLUE, true);
    pass(1, GREEN, true);
    pass(2, RED, true);
    pass(0, WHITE, false);
    pass(2, GREEN, false);
    if (!run(1) || !read_all({ 0, 1, 2 })) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("A B C A C", 0, rgba[WHITE], rgba[BLUE]);
    ok &= compare("A B C A C", 1, rgba[GREEN], rgba[GREEN]);
    ok &= compare("A B C A C", 2, rgba[GREEN], rgba[RED]);

    std::printf("%s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
