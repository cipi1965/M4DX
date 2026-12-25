/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Occlusion queries with exact counts. Every draw covers the whole target and is cut to w x h by the scissor
 * rect, so it adds w * h samples to each active query. The test keeps the same sums on the CPU and compares
 * them with what ResolveQueryData returns.
 * Cases: one after the other, nested and overlapping, a query begun twice, binary, a query across a change of
 * render target, a query open across many of them, a list that SetPredication makes M4DX split, and thousands in
 * one list (upwards, downwards and shuffled through the heap, inside one query that spans them all, then upwards
 * alone). That is more than one render pass holds in M4DX (queue.rs occlusion_in_pass).
 * tools/run-tests.sh also runs it with the old one-thread kernel, with room for only a few queries per pass and with all query work outside the pass.
 * No window. Usage: occlusiontest.exe <dir with triangle_vs.dxil / triangle_ps.dxil> [queries in the long cases, 2500]
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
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

static const UINT DIM = 64, HEAP = 4096;

static ID3D12Device *dev;
static ID3D12CommandQueue *queue;
static ID3D12CommandAllocator *alloc;
static ID3D12GraphicsCommandList *list;
static ID3D12Fence *fence;
static HANDLE ev;
static UINT64 fv;
static ID3D12QueryHeap *heap;
static ID3D12Resource *rb;

/* What each query should count. */
struct Query { bool used, binary; UINT64 sum; };
static Query query[HEAP];
static std::vector<UINT> active;

static D3D12_QUERY_TYPE type_of(UINT i) { return query[i].binary ? D3D12_QUERY_TYPE_BINARY_OCCLUSION : D3D12_QUERY_TYPE_OCCLUSION; }

static void begin(UINT i, bool binary = false)
{
    query[i] = { true, binary, 0 };
    active.push_back(i);
    list->BeginQuery(heap, type_of(i), i);
}

static void end(UINT i)
{
    for (size_t k = 0; k < active.size(); k++)
        if (active[k] == i) { active.erase(active.begin() + k); break; }
    list->EndQuery(heap, type_of(i), i);
}

static void draw(UINT w, UINT h)
{
    D3D12_RECT sr = { 0, 0, (LONG)w, (LONG)h };
    list->RSSetScissorRects(1, &sr);
    list->DrawInstanced(3, 1, 0, 0);
    for (UINT i : active) query[i].sum += (UINT64)w * h;
}

/* Resolves the queries used, submits, and compares. */
static bool finish(const char *name)
{
    for (UINT i = 0; i < HEAP;) {
        UINT n = 0;
        while (i + n < HEAP && query[i + n].used && query[i + n].binary == query[i].binary) n++;
        if (n) list->ResolveQueryData(heap, type_of(i), i, n, rb, (UINT64)i * 8);
        i += n ? n : 1;
    }
    if (FAILED(list->Close())) { std::printf("%s: Close failed\n", name); return false; }
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    queue->Signal(fence, ++fv);
    fence->SetEventOnCompletion(fv, ev);
    if (WaitForSingleObject(ev, 20000) != WAIT_OBJECT_0) { std::printf("%s: timeout\n", name); return false; }
    alloc->Reset();
    list->Reset(alloc, nullptr);
    UINT64 *got = nullptr;
    if (FAILED(rb->Map(0, nullptr, (void **)&got))) { std::printf("%s: Map failed\n", name); return false; }
    UINT bad = 0, total = 0;
    for (UINT i = 0; i < HEAP; i++) {
        if (!query[i].used) continue;
        total++;
        UINT64 want = query[i].binary ? query[i].sum != 0 : query[i].sum;
        if (got[i] != want && bad++ < 4)
            std::printf("  %s: query %u = %llu, expected %llu\n", name, i, (unsigned long long)got[i], (unsigned long long)want);
        query[i] = {};
    }
    rb->Unmap(0, nullptr);
    std::printf("%s: %u of %u queries wrong\n", name, bad, total);
    return bad == 0;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    UINT many = argc > 2 ? (UINT)std::atoi(argv[2]) : 2500;
    if (many < 1 || many > HEAP - 1) { std::printf("FAIL: 1 to %u queries\n", HEAP - 1); return 1; }
    auto vs = read_file(dir + "/triangle_vs.dxil"), ps = read_file(dir + "/triangle_ps.dxil");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    D3D12_QUERY_HEAP_DESC qh = {}; qh.Type = D3D12_QUERY_HEAP_TYPE_OCCLUSION; qh.Count = HEAP;
    CHECK(dev->CreateQueryHeap(&qh, __uuidof(ID3D12QueryHeap), (void **)&heap));

    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = DIM; td.Height = DIM; td.DepthOrArraySize = 1; td.MipLevels = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 2;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv[2];
    for (UINT i = 0; i < 2; i++) {
        ID3D12Resource *rt;
        CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
        rtv[i].ptr = rtvs->GetCPUDescriptorHandleForHeapStart().ptr + i * dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        dev->CreateRenderTargetView(rt, nullptr, rtv[i]);
    }
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = HEAP * 8; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));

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
    /* The same with 64 root constants (the shaders ignore them). M4DX uploads them again for every draw, and 256 bytes
     * is also its step between uploads, so reused memory is overwritten without gaps. */
    D3D12_ROOT_PARAMETER rc = {}; rc.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; rc.Constants.Num32BitValues = 64;
    rsd.NumParameters = 1; rsd.pParameters = &rc;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs1; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs1));
    pd.pRootSignature = rs1;
    ID3D12PipelineState *pso1; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso1));

    struct V { float x, y, z, r, g, b, a; };
    const V tri[] = { { -1, -1, 0.5f, 0, 1, 0, 1 }, { -1, 3, 0.5f, 0, 1, 0, 1 }, { 3, -1, 0.5f, 0, 1, 0, 1 } };
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC vd = bd; vd.Width = sizeof(tri);
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &vd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    V *mapped; CHECK(vb->Map(0, nullptr, (void **)&mapped));
    for (int i = 0; i < 3; i++) mapped[i] = tri[i];
    vb->Unmap(0, nullptr);
    /* A predicate that holds nothing back. */
    vd.Width = 8;
    ID3D12Resource *pred; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &vd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&pred));
    UINT64 *one; CHECK(pred->Map(0, nullptr, (void **)&one));
    *one = 1;
    pred->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), sizeof(tri), sizeof(V) };

    auto start = [&]() {
        list->SetGraphicsRootSignature(rs);
        list->SetPipelineState(pso);
        D3D12_VIEWPORT vp = { 0, 0, (float)DIM, (float)DIM, 0, 1 };
        list->RSSetViewports(1, &vp);
        list->OMSetRenderTargets(1, &rtv[0], FALSE, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
    };
    bool ok = true;

    start();
    draw(DIM, DIM); /* in no query */
    for (UINT i = 0; i < 10; i++) {
        begin(i);
        draw(i + 1, 3);
        end(i);
        draw(7, 7);
    }
    begin(10); end(10); /* counts nothing */
    begin(11); draw(5, 5); draw(6, 6); end(11);
    ok &= finish("one after the other");

    start();
    begin(20); draw(1, 1);
    begin(5); draw(2, 2);
    begin(30); draw(3, 3);
    end(5); draw(4, 4);
    begin(6); end(20); draw(5, 5);
    end(30); draw(6, 6);
    end(6); draw(7, 7);
    ok &= finish("nested and overlapping");

    start();
    begin(0); draw(9, 9); end(0);
    begin(1); draw(2, 1); end(1);
    begin(0); draw(3, 1); end(0); /* restarts: 3, not 84 */
    begin(1); end(1);             /* restarts: 0 */
    ok &= finish("begun twice");

    start();
    begin(0, true); draw(8, 8); end(0);
    begin(1, true); end(1);
    begin(2, true); draw(1, 1); begin(3); draw(2, 2); end(2); draw(3, 3); end(3);
    begin(4, true); begin(5, true); draw(4, 4); end(4); end(5);
    ok &= finish("binary");

    start();
    begin(0); draw(10, 1);
    begin(1, true);
    list->OMSetRenderTargets(1, &rtv[1], FALSE, nullptr);
    begin(2); draw(20, 1); end(2);
    end(1);
    list->OMSetRenderTargets(1, &rtv[0], FALSE, nullptr);
    draw(30, 1); end(0); draw(40, 1);
    ok &= finish("across render targets");

    start();
    begin(7, true); draw(4, 4);
    begin(8); draw(2, 2); end(8);
    list->OMSetRenderTargets(1, &rtv[1], FALSE, nullptr);
    begin(9); list->DrawInstanced(1, 1, 0, 0); end(7); end(9); /* one vertex: a draw without samples */
    ok &= finish("binary, samples only before the change of render target");

    start();
    begin(HEAP - 1);
    for (UINT r = 0; r < 40; r++) {
        list->OMSetRenderTargets(1, &rtv[r & 1], FALSE, nullptr);
        draw(r + 1, 1);
        begin(r); draw(3, 3); end(r);
        draw(5, 2);
    }
    end(HEAP - 1);
    ok &= finish("open across render target changes");

    /* SetPredication makes M4DX end the command buffer in the middle of the list and wait. The root constants before
     * and after it take more than 1 MB of upload memory each, so a counter that isn't kept is overwritten. */
    start();
    list->SetGraphicsRootSignature(rs1);
    list->SetPipelineState(pso1);
    UINT junk[64];
    for (UINT &j : junk) j = 0xabcdef01;
    auto fill = [&]() {
        for (UINT k = 0; k < 4200; k++) {
            junk[0] = k;
            list->SetGraphicsRoot32BitConstants(0, 64, junk, 0);
            draw(1, 1);
        }
    };
    begin(0); draw(10, 10); end(0);
    begin(1);
    fill();
    list->SetPredication(pred, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
    fill();
    end(1);
    begin(2); draw(37, 6); end(2);
    list->SetPredication(nullptr, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
    ok &= finish("list split by a predicate");

    /* The same draws, whatever order the queries are taken in. */
    const char *names[] = { "long list, upwards", "long list, downwards", "long list, shuffled", "long list, upwards alone" };
    for (UINT order = 0; order < 4; order++) {
        UINT step = 7919; /* a prime above HEAP: visits every query once */
        start();
        if (order < 3) begin(HEAP - 1);
        for (UINT k = 0; k < many; k++) {
            UINT i = order == 0 || order == 3 ? k : order == 1 ? many - 1 - k : (UINT)((UINT64)k * step % many);
            begin(i, k % 16 == 5);
            if (k % 11) draw(1 + k * 7 % DIM, 1 + k % 5);
            end(i);
        }
        if (order < 3) end(HEAP - 1);
        ok &= finish(names[order]);
    }

    std::printf("%s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
