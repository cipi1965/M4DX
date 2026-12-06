/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * DiscardResource: M4DX gives the next render pass a DontCare load action for discarded subresources
 * (src/unix/src/discard.rs). After a discard the contents are undefined, so this test checks the
 * cases where they are *defined* again and must survive the pass: a copy, a clear or a draw after the
 * discard, and a discard of another subresource. Plus one full-coverage draw after a discard (the
 * DontCare case), whose result is fully defined. A 64x64 RGBA8 target (2 mips) gets a green
 * left-half quad drawn over it; the right half must keep what was there.
 * M4DX may also skip *storing* an attachment that is discarded before anything reads it (in the pass
 * after its last draw, or later in the same ExecuteCommandLists call): cases 6-9 check that it still
 * stores when a draw follows the discard, when only another subresource is discarded, and when the
 * contents are read before a discard in a later list of the call. Run it with M4DX_ENCODE_ASYNC=queue
 * too (the state carries across the lists of one call there), and with M4DX_STORE_ELIDE=1 (cases 11-14).
 * No window: offscreen target read back through a buffer.
 * Usage: discardtest.exe <dir with triangle_vs.dxil / triangle_ps.dxil>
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
static ID3D12CommandAllocator *alloc;
static ID3D12GraphicsCommandList *list;
static ID3D12CommandAllocator *alloc2;
static ID3D12GraphicsCommandList *list2;
static ID3D12Fence *fence;
static HANDLE ev;
static UINT64 fv;

static bool run()
{
    if (FAILED(list->Close()))
        return false;
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    queue->Signal(fence, ++fv);
    fence->SetEventOnCompletion(fv, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0)
        return false;
    alloc->Reset();
    list->Reset(alloc, nullptr);
    return true;
}

/* Submits list and list2 in one ExecuteCommandLists call. */
static bool run2()
{
    if (FAILED(list->Close()) || FAILED(list2->Close()))
        return false;
    ID3D12CommandList *lists[] = { list, list2 };
    queue->ExecuteCommandLists(2, lists);
    queue->Signal(fence, ++fv);
    fence->SetEventOnCompletion(fv, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0)
        return false;
    alloc->Reset();
    list->Reset(alloc, nullptr);
    alloc2->Reset();
    list2->Reset(alloc2, nullptr);
    return true;
}

static void transition(ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    br.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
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
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc2));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc2, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list2));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);

    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 64; td.Height = 64; td.DepthOrArraySize = 1; td.MipLevels = 2;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt, *src;
    CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&src));
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 64 * 256; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb; CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));

    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 2;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtvs->GetCPUDescriptorHandleForHeapStart(), src_rtv = { rtv.ptr + dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) };
    D3D12_RENDER_TARGET_VIEW_DESC rvd = {}; rvd.Format = td.Format; rvd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
    dev->CreateRenderTargetView(rt, &rvd, rtv);
    dev->CreateRenderTargetView(src, &rvd, src_rtv);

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

    /* Left half (x < 32) and the whole target, green. */
    struct V { float x, y, z, r, g, b, a; };
    V quads[] = {
        { -1, -1, 0.5f, 0, 1, 0, 1 }, { -1, 1, 0.5f, 0, 1, 0, 1 }, { 0, -1, 0.5f, 0, 1, 0, 1 },
        { 0, -1, 0.5f, 0, 1, 0, 1 }, { -1, 1, 0.5f, 0, 1, 0, 1 }, { 0, 1, 0.5f, 0, 1, 0, 1 },
        { -1, -1, 0.5f, 0, 1, 0, 1 }, { -1, 3, 0.5f, 0, 1, 0, 1 }, { 3, -1, 0.5f, 0, 1, 0, 1 },
    };
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC vd = bd; vd.Width = sizeof(quads);
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &vd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    void *mapped; CHECK(vb->Map(0, nullptr, &mapped));
    std::memcpy(mapped, quads, sizeof(quads));
    vb->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), sizeof(quads), sizeof(V) };

    const float red[4] = { 1, 0, 0, 1 }, blue[4] = { 0, 0, 1, 1 };
    const uint32_t RED = 0xff0000ffu, GREEN = 0xff00ff00u, BLUE = 0xffff0000u;
    auto draw = [&](UINT first, UINT count) {
        list->SetGraphicsRootSignature(rs);
        list->SetPipelineState(pso);
        D3D12_VIEWPORT vp = { 0, 0, 64, 64, 0, 1 };
        D3D12_RECT sr = { 0, 0, 64, 64 };
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->DrawInstanced(count, 1, first, 0);
    };
    /* Copies mip 0 into the readback buffer (in the open list). */
    auto readback = [&]() {
        transition(rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION s = {}, d = {};
        s.pResource = rt; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        d.pResource = rb; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        d.PlacedFootprint.Footprint = { td.Format, 64, 64, 1, 256 };
        list->CopyTextureRegion(&d, 0, 0, 0, &s, nullptr);
        transition(rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
    };
    /* Compares the readback buffer's left/right halves. */
    auto compare = [&](const char *name, uint32_t left, uint32_t right) -> bool {
        uint8_t *m = nullptr;
        if (FAILED(rb->Map(0, nullptr, (void **)&m))) return false;
        UINT bad = 0;
        for (int y = 0; y < 64; y++)
            for (int x = 0; x < 64; x++) {
                uint32_t got; std::memcpy(&got, m + y * 256 + x * 4, 4);
                uint32_t want = x < 32 ? left : right;
                if (got != want && bad++ < 3) std::printf("  %s: %d,%d = %08x, expected %08x\n", name, x, y, got, want);
            }
        rb->Unmap(0, nullptr);
        std::printf("%s: %u texels wrong\n", name, bad);
        return bad == 0;
    };
    /* Reads mip 0 back (in the same list), then submits and compares. */
    auto check = [&](const char *name, uint32_t left, uint32_t right) -> bool {
        readback();
        if (!run()) { std::printf("%s: submit failed\n", name); return false; }
        return compare(name, left, right);
    };
    bool ok = true;

    /* 1. Discard, then a copy defines the target again: the pass after it must load the copy. */
    list->ClearRenderTargetView(src_rtv, blue, 0, nullptr);
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    list->DiscardResource(rt, nullptr);
    transition(rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(src, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyResource(rt, src);
    transition(src, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
    transition(rt, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET);
    draw(0, 6);
    ok &= check("copy after discard", GREEN, BLUE);

    /* 2. Discard, then a clear: the pass loads the clear. */
    list->DiscardResource(rt, nullptr);
    list->ClearRenderTargetView(rtv, blue, 0, nullptr);
    draw(0, 6);
    ok &= check("clear after discard", GREEN, BLUE);

    /* 3. Discarding mip 1 leaves mip 0 defined. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    D3D12_DISCARD_REGION region = { 0, nullptr, 1, 1 };
    list->DiscardResource(rt, &region);
    draw(0, 6);
    ok &= check("discard of another mip", GREEN, RED);

    /* 4. Discard, a full draw, then a second pass on the same target (it must load the first). */
    list->DiscardResource(rt, nullptr);
    draw(6, 3);
    list->ClearRenderTargetView(src_rtv, red, 0, nullptr); /* another texture: ends the pass */
    draw(0, 6);
    ok &= check("second pass after a discard", GREEN, GREEN);

    /* 5. Discarded in one list, drawn in the next: lists don't share the state (a full draw is
     *    defined either way). */
    list->DiscardResource(rt, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    draw(6, 3);
    ok &= check("full draw, discard in the previous list", GREEN, GREEN);

    /* 6. Discard of another subresource (mip 1) at the end of the pass: mip 0 must be stored. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    draw(0, 6);
    list->DiscardResource(rt, &region);
    ok &= check("pass, then a discard of another mip", GREEN, RED);

    /* 7. Discarded while bound, then drawn again in the same pass: the pass must store. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    draw(0, 6);
    list->DiscardResource(rt, nullptr);
    list->DrawInstanced(3, 1, 6, 0);
    ok &= check("draw after a discard in the pass", GREEN, GREEN);

    /* 8. Drawn and read back in one list, discarded in the next list of the same call: the read
     *    comes first, so the pass must store. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    draw(0, 6);
    readback();
    list2->DiscardResource(rt, nullptr);
    if (!run2()) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("read, then a discard in the next list", GREEN, RED);

    /* 9. Discarded in one list, cleared and drawn in the next list of the same call: the pass loads
     *    the clear. */
    list->DiscardResource(rt, nullptr);
    list2->ClearRenderTargetView(rtv, blue, 0, nullptr);
    {
        ID3D12GraphicsCommandList *l = list;
        list = list2;
        draw(0, 6);
        readback();
        list = l;
    }
    if (!run2()) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("discard, then clear and draw in the next list", GREEN, BLUE);

    /* 10. Discarded after the pass's last draw (no store needed), then cleared and drawn: the
     *     result is fully defined. */
    draw(6, 3);
    list->DiscardResource(rt, nullptr);
    list->ClearRenderTargetView(rtv, blue, 0, nullptr);
    draw(0, 6);
    ok &= check("discard after the last draw, then clear and draw", GREEN, BLUE);

    /* M4DX_STORE_ELIDE=1: a pass needn't store an attachment that is overwritten (a clear without
     * rects, a discard) later in the same ExecuteCommandLists call before anything may read it.
     * 11-13 read the contents before the overwrite (a copy in the next list of the call, a copy in
     * the next call, another pass that loads them): the pass must store. 14 is the elided case
     * (overwritten by a clear, then drawn): fully defined. */

    /* 11. Drawn in one list; the next list of the call reads it back, then clears it. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    draw(0, 6);
    {
        ID3D12GraphicsCommandList *l = list;
        list = list2;
        readback();
        list->ClearRenderTargetView(rtv, blue, 0, nullptr);
        list = l;
    }
    if (!run2()) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("read in the next list, then a clear", GREEN, RED);

    /* 12. Drawn in one call, read back and cleared in the next call. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    draw(0, 6);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    readback();
    list->ClearRenderTargetView(rtv, blue, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("read in the next call, then a clear", GREEN, RED);

    /* 13. Drawn, then a second pass on it (it loads the first pass's result) after a clear of another
     *     texture ended the first, read back, then cleared: both passes must store. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    draw(0, 6);
    list->ClearRenderTargetView(src_rtv, red, 0, nullptr);
    list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
    list->DrawInstanced(6, 1, 0, 0);
    readback();
    list->ClearRenderTargetView(rtv, blue, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    ok &= compare("second pass, read, then a clear", GREEN, RED);

    /* 14. Drawn, then cleared before anything reads it (the store may be skipped), then drawn again:
     *     the result is the clear plus the second draw. */
    list->ClearRenderTargetView(rtv, red, 0, nullptr);
    if (!run()) { std::printf("FAIL: submit\n"); return 1; }
    draw(6, 3);
    list->ClearRenderTargetView(src_rtv, red, 0, nullptr);
    list->ClearRenderTargetView(rtv, blue, 0, nullptr);
    draw(0, 6);
    ok &= check("pass, then a clear before any read", GREEN, BLUE);

    std::printf("%s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
