/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * App-thread CPU cost of the PE side (not a pass/fail test): times each D3D12 call class an app
 * records per frame, and the calls that cross into the unix side, then an HZD-like frame.
 *
 * The frame mix follows the census of the hzd3/hzd4 captures (M5 Max 40-core GPU, macOS 27.2.1,
 * CrossOver 26.3; per frame): 57 lists, ~1,290 DrawIndexedInstanced + ~130 DrawInstanced, ~4,340
 * SetGraphicsRootDescriptorTable, ~1,550 SetPipelineState, ~1,410 IASetVertexBuffers (1-3 views) and
 * IASetPrimitiveTopology, ~1,290 IASetIndexBuffer, ~925 barrier entries, ~330 OMSetStencilRef, ~290
 * root signatures, ~140 OMSetRenderTargets, ~125 viewports/scissors, 15 ExecuteCommandLists, 22 queue
 * Signals, 6 queue Waits, ~340 GetCompletedValue. Descriptor writes aren't in a capture (they never
 * reach the unix side); the frame adds BENCH_DESC CopyDescriptorsSimple calls (default 4,000).
 *
 * Recording-only lists are closed and reset without being executed (no PSO, nothing to draw); the
 * ExecuteCommandLists timing submits lists of the same byte size holding only state records.
 * Usage: cpubench.exe [frames]   (default 200). Prints ns per call and ms per frame; always PASS.
 */
#include <windows.h>
#include <d3d12.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static double now_ns()
{
    static LARGE_INTEGER f = [] { LARGE_INTEGER x; QueryPerformanceFrequency(&x); return x; }();
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e9 / (double)f.QuadPart;
}

static double median(std::vector<double> v)
{
    std::sort(v.begin(), v.end());
    return v.empty() ? 0.0 : v[v.size() / 2];
}

struct Ctx {
    ID3D12Device *dev;
    ID3D12CommandQueue *queue;
    ID3D12Fence *fence;
    UINT64 fv = 0;
    ID3D12CommandAllocator *alloc;
    ID3D12GraphicsCommandList *list;
    ID3D12RootSignature *rs;
    ID3D12Resource *buf[8];
    ID3D12Resource *tex, *rt, *ds;
    ID3D12DescriptorHeap *srv_cpu, *srv_gpu, *rtv, *dsv;
    D3D12_GPU_DESCRIPTOR_HANDLE table;
    D3D12_CPU_DESCRIPTOR_HANDLE rtv_h, dsv_h;
    UINT inc;

    void wait_idle()
    {
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, nullptr);
    }
    void reset()
    {
        list->Close();
        alloc->Reset();
        list->Reset(alloc, nullptr);
    }
};

static ID3D12Resource *make_buffer(ID3D12Device *dev, UINT64 size)
{
    D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_DEFAULT };
    D3D12_RESOURCE_DESC rd = { D3D12_RESOURCE_DIMENSION_BUFFER, 0, size, 1, 1, 1, DXGI_FORMAT_UNKNOWN, { 1, 0 }, D3D12_TEXTURE_LAYOUT_ROW_MAJOR };
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static ID3D12Resource *make_texture(ID3D12Device *dev, DXGI_FORMAT fmt, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_DEFAULT };
    D3D12_RESOURCE_DESC rd = { D3D12_RESOURCE_DIMENSION_TEXTURE2D, 0, 256, 256, 1, 1, fmt, { 1, 0 }, D3D12_TEXTURE_LAYOUT_UNKNOWN, flags };
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

/* ns per call of `body(i)`, recorded `n` times into the list (median of `reps` runs); the list is
 * reset after each run. */
template <class F> static double per_call(Ctx &c, int n, int reps, F body)
{
    std::vector<double> t;
    for (int r = 0; r < reps; r++) {
        double t0 = now_ns();
        for (int i = 0; i < n; i++)
            body(i);
        t.push_back((now_ns() - t0) / n);
        c.reset();
    }
    return median(t);
}

/* One HZD-like frame of recording (see the header), into `lists` lists closed at the end. */
static void record_frame(Ctx &c, ID3D12GraphicsCommandList **lists, ID3D12CommandAllocator **allocs, int nlists, int draws, int ndesc)
{
    D3D12_VERTEX_BUFFER_VIEW vb[3] = {};
    for (int k = 0; k < 3; k++)
        vb[k] = { c.buf[k]->GetGPUVirtualAddress(), 65536, 16 };
    D3D12_INDEX_BUFFER_VIEW ib = { c.buf[3]->GetGPUVirtualAddress(), 65536, DXGI_FORMAT_R16_UINT };
    D3D12_VIEWPORT vp = { 0, 0, 256, 256, 0, 1 };
    D3D12_RECT sc = { 0, 0, 256, 256 };
    D3D12_RESOURCE_BARRIER b[3] = {};
    for (int k = 0; k < 3; k++) {
        b[k].Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b[k].Transition.pResource = c.buf[4 + k];
        b[k].Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    }
    UINT inc = c.inc;
    D3D12_CPU_DESCRIPTOR_HANDLE src = c.srv_cpu->GetCPUDescriptorHandleForHeapStart();
    D3D12_CPU_DESCRIPTOR_HANDLE dst = c.srv_gpu->GetCPUDescriptorHandleForHeapStart();
    int per_list = draws / nlists, desc_per_draw = ndesc / draws, flip = 0;
    for (int l = 0; l < nlists; l++) {
        auto *L = lists[l];
        allocs[l]->Reset();
        L->Reset(allocs[l], nullptr);
        ID3D12DescriptorHeap *heaps[] = { c.srv_gpu };
        L->SetDescriptorHeaps(1, heaps);
        L->SetGraphicsRootSignature(c.rs);
        for (int d = 0; d < per_list; d++) {
            int i = l * per_list + d;
            for (int k = 0; k < desc_per_draw; k++) {
                D3D12_CPU_DESCRIPTOR_HANDLE s = { src.ptr + (SIZE_T)((i + k) & 255) * inc }, t = { dst.ptr + (SIZE_T)((i * 4 + k) & 4095) * inc };
                c.dev->CopyDescriptorsSimple(1, t, s, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            }
            if (i % 10 == 0) {
                L->OMSetRenderTargets(1, &c.rtv_h, FALSE, &c.dsv_h);
                L->RSSetViewports(1, &vp);
                L->RSSetScissorRects(1, &sc);
            }
            if (i % 5 == 0)
                L->SetGraphicsRootSignature(c.rs);
            if (i % 9 == 0) {
                for (int k = 0; k < 3; k++) {
                    b[k].Transition.StateBefore = flip ? D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE : D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                    b[k].Transition.StateAfter = flip ? D3D12_RESOURCE_STATE_UNORDERED_ACCESS : D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
                }
                flip ^= 1;
                L->ResourceBarrier(3, b);
                L->ResourceBarrier(3, b); /* ~925 entries per frame */
            }
            L->SetPipelineState(nullptr);
            L->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            L->IASetVertexBuffers(0, 1 + (i % 3), vb);
            if (i % 11)
                L->IASetIndexBuffer(&ib);
            for (UINT t = 0; t < 3 + (i % 14 == 0); t++)
                L->SetGraphicsRootDescriptorTable(t, { c.table.ptr + (SIZE_T)(i & 63) * inc });
            if (i % 4 == 0)
                L->OMSetStencilRef(i & 0xff);
            if (i % 11 == 0)
                L->DrawInstanced(3, 1, 0, 0);
            else
                L->DrawIndexedInstanced(36, 1, 0, 0, 0);
        }
        L->Close();
    }
}

int main(int argc, char **argv)
{
    int frames = argc > 1 ? std::atoi(argv[1]) : 200;
    int ndesc = std::getenv("BENCH_DESC") ? std::atoi(std::getenv("BENCH_DESC")) : 4000;
    Ctx c = {};
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_12_0, __uuidof(ID3D12Device), (void **)&c.dev));
    D3D12_COMMAND_QUEUE_DESC qd = { D3D12_COMMAND_LIST_TYPE_DIRECT };
    CHECK(c.dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&c.queue));
    CHECK(c.dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&c.fence));
    CHECK(c.dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&c.alloc));
    CHECK(c.dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, c.alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&c.list));

    /* Root signature: four SRV tables (HZD binds ~3 per draw). */
    D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0, 0 };
    D3D12_ROOT_PARAMETER params[4] = {};
    for (int i = 0; i < 4; i++) {
        params[i].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
        params[i].DescriptorTable = { 1, &range };
        params[i].ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    }
    D3D12_ROOT_SIGNATURE_DESC rsd = { 4, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
    ID3DBlob *blob = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1, &blob, nullptr));
    CHECK(c.dev->CreateRootSignature(0, blob->GetBufferPointer(), blob->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&c.rs));

    for (auto &b : c.buf)
        if (!(b = make_buffer(c.dev, 65536))) { std::printf("FAIL: buffer\n"); return 1; }
    c.tex = make_texture(c.dev, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON);
    c.rt = make_texture(c.dev, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
    c.ds = make_texture(c.dev, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    if (!c.tex || !c.rt || !c.ds) { std::printf("FAIL: textures\n"); return 1; }

    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 256, D3D12_DESCRIPTOR_HEAP_FLAG_NONE };
    CHECK(c.dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&c.srv_cpu));
    hd.NumDescriptors = 4096;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    CHECK(c.dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&c.srv_gpu));
    D3D12_DESCRIPTOR_HEAP_DESC rh = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1 }, dh = { D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1 };
    CHECK(c.dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&c.rtv));
    CHECK(c.dev->CreateDescriptorHeap(&dh, __uuidof(ID3D12DescriptorHeap), (void **)&c.dsv));
    c.inc = c.dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    c.rtv_h = c.rtv->GetCPUDescriptorHandleForHeapStart();
    c.dsv_h = c.dsv->GetCPUDescriptorHandleForHeapStart();
    c.dev->CreateRenderTargetView(c.rt, nullptr, c.rtv_h);
    c.dev->CreateDepthStencilView(c.ds, nullptr, c.dsv_h);
    c.table = c.srv_gpu->GetGPUDescriptorHandleForHeapStart();
    D3D12_CPU_DESCRIPTOR_HANDLE src = c.srv_cpu->GetCPUDescriptorHandleForHeapStart();
    for (UINT i = 0; i < 256; i++)
        c.dev->CreateShaderResourceView(c.tex, nullptr, { src.ptr + (SIZE_T)i * c.inc });
    D3D12_CPU_DESCRIPTOR_HANDLE dst = c.srv_gpu->GetCPUDescriptorHandleForHeapStart();

    const int N = 20000, R = 9;
    D3D12_VERTEX_BUFFER_VIEW vb[3] = {};
    for (int k = 0; k < 3; k++)
        vb[k] = { c.buf[k]->GetGPUVirtualAddress(), 65536, 16 };
    D3D12_INDEX_BUFFER_VIEW ib = { c.buf[3]->GetGPUVirtualAddress(), 65536, DXGI_FORMAT_R16_UINT };
    D3D12_VIEWPORT vp = { 0, 0, 256, 256, 0, 1 };
    D3D12_RECT sc = { 0, 0, 256, 256 };
    D3D12_RESOURCE_BARRIER b[3] = {};
    for (int k = 0; k < 3; k++) {
        b[k].Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b[k].Transition.pResource = c.buf[4 + k];
        b[k].Transition.StateBefore = D3D12_RESOURCE_STATE_COMMON;
        b[k].Transition.StateAfter = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    }
    auto *L = c.list;
    struct Row { const char *name; double ns; };
    std::vector<Row> rows;
    rows.push_back({ "SetGraphicsRootDescriptorTable", per_call(c, N, R, [&](int i) { L->SetGraphicsRootDescriptorTable(i & 3, c.table); }) });
    rows.push_back({ "SetPipelineState", per_call(c, N, R, [&](int) { L->SetPipelineState(nullptr); }) });
    rows.push_back({ "IASetVertexBuffers (2 views)", per_call(c, N, R, [&](int) { L->IASetVertexBuffers(0, 2, vb); }) });
    rows.push_back({ "IASetPrimitiveTopology", per_call(c, N, R, [&](int) { L->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST); }) });
    rows.push_back({ "IASetIndexBuffer", per_call(c, N, R, [&](int) { L->IASetIndexBuffer(&ib); }) });
    rows.push_back({ "DrawIndexedInstanced", per_call(c, N, R, [&](int) { L->DrawIndexedInstanced(36, 1, 0, 0, 0); }) });
    rows.push_back({ "ResourceBarrier (3 transitions)", per_call(c, N, R, [&](int) { L->ResourceBarrier(3, b); }) });
    rows.push_back({ "OMSetStencilRef", per_call(c, N, R, [&](int i) { L->OMSetStencilRef(i); }) });
    rows.push_back({ "SetGraphicsRootSignature", per_call(c, N, R, [&](int) { L->SetGraphicsRootSignature(c.rs); }) });
    rows.push_back({ "OMSetRenderTargets (1 RT + DS)", per_call(c, N, R, [&](int) { L->OMSetRenderTargets(1, &c.rtv_h, FALSE, &c.dsv_h); }) });
    rows.push_back({ "RSSetViewports (1)", per_call(c, N, R, [&](int) { L->RSSetViewports(1, &vp); }) });
    rows.push_back({ "RSSetScissorRects (1)", per_call(c, N, R, [&](int) { L->RSSetScissorRects(1, &sc); }) });
    rows.push_back({ "SetGraphicsRootConstantBufferView", per_call(c, N, R, [&](int) { L->SetGraphicsRootConstantBufferView(0, vb[0].BufferLocation); }) });
    rows.push_back({ "SetGraphicsRoot32BitConstants (4)", per_call(c, N, R, [&](int) { UINT v[4] = {}; L->SetGraphicsRoot32BitConstants(0, 4, v, 0); }) });
    rows.push_back({ "CopyDescriptorsSimple (1)", per_call(c, N, R, [&](int i) {
        c.dev->CopyDescriptorsSimple(1, { dst.ptr + (SIZE_T)(i & 4095) * c.inc }, { src.ptr + (SIZE_T)(i & 255) * c.inc }, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV); }) });
    rows.push_back({ "CopyDescriptorsSimple (8)", per_call(c, N, R, [&](int i) {
        c.dev->CopyDescriptorsSimple(8, { dst.ptr + (SIZE_T)(i & 511) * 8 * c.inc }, { src.ptr + (SIZE_T)(i & 31) * 8 * c.inc }, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV); }) });
    rows.push_back({ "CreateConstantBufferView", per_call(c, N, R, [&](int i) {
        D3D12_CONSTANT_BUFFER_VIEW_DESC d = { vb[0].BufferLocation, 256 };
        c.dev->CreateConstantBufferView(&d, { dst.ptr + (SIZE_T)(i & 4095) * c.inc }); }) });
    rows.push_back({ "CreateShaderResourceView (texture)", per_call(c, N, R, [&](int i) { c.dev->CreateShaderResourceView(c.tex, nullptr, { dst.ptr + (SIZE_T)(i & 4095) * c.inc }); }) });
    /* Unix calls. */
    rows.push_back({ "Fence::GetCompletedValue (unix)", per_call(c, N, R, [&](int) { (void)c.fence->GetCompletedValue(); }) });
    UINT64 cpu_v = 1000;
    ID3D12Fence *f2 = nullptr;
    CHECK(c.dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f2));
    rows.push_back({ "Fence::Signal (CPU, unix)", per_call(c, 2000, R, [&](int) { f2->Signal(++cpu_v); }) });

    /* ExecuteCommandLists + queue Signal of a list holding ~19.5 KB of state records (the mean HZD
       list), and of an empty list. */
    auto fill = [&](ID3D12GraphicsCommandList *l, int bytes) {
        ID3D12DescriptorHeap *heaps[] = { c.srv_gpu };
        l->SetDescriptorHeaps(1, heaps);
        l->SetGraphicsRootSignature(c.rs);
        /* IASetVertexBuffers records are 528 bytes on main; mix like HZD: per "draw" ~one VB set,
           three tables, PSO-less state. ~760 bytes per step on main. */
        for (int i = 0; i < bytes / 760; i++) {
            l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            l->IASetVertexBuffers(0, 1 + (i % 3), vb);
            l->IASetIndexBuffer(&ib);
            for (UINT t = 0; t < 3; t++)
                l->SetGraphicsRootDescriptorTable(t, c.table);
        }
        l->Close();
    };
    for (int bytes : { 0, 20000 }) {
        std::vector<double> t, ts;
        for (int r = 0; r < 200; r++) {
            c.alloc->Reset();
            c.list->Reset(c.alloc, nullptr);
            fill(c.list, bytes);
            ID3D12CommandList *ls[] = { c.list };
            double t0 = now_ns();
            c.queue->ExecuteCommandLists(1, ls);
            double t1 = now_ns();
            c.queue->Signal(c.fence, ++c.fv);
            double t2 = now_ns();
            t.push_back(t1 - t0);
            ts.push_back(t2 - t1);
            c.fence->SetEventOnCompletion(c.fv, nullptr);
        }
        static char name[2][64];
        std::snprintf(name[bytes ? 1 : 0], 64, "ExecuteCommandLists (1 list, %s)", bytes ? "~20 KB" : "empty");
        rows.push_back({ name[bytes ? 1 : 0], median(t) });
        if (!bytes)
            rows.push_back({ "CommandQueue::Signal", median(ts) });
    }
    c.list->Reset(c.alloc, nullptr);

    std::printf("%-40s %10s\n", "call", "ns/call");
    for (auto &r : rows)
        std::printf("%-40s %10.1f\n", r.name, r.ns);

    /* HZD-like frames: 57 lists, ~1,420 draws, BENCH_DESC descriptor copies; record only. */
    const int NL = 57, DRAWS = 1420;
    std::vector<ID3D12CommandAllocator *> allocs(NL);
    std::vector<ID3D12GraphicsCommandList *> lists(NL);
    for (int l = 0; l < NL; l++) {
        CHECK(c.dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&allocs[l]));
        CHECK(c.dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocs[l], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&lists[l]));
        lists[l]->Close();
    }
    std::vector<double> ft, pt;
    for (int f = 0; f < frames; f++) {
        double t0 = now_ns();
        record_frame(c, lists.data(), allocs.data(), NL, DRAWS, ndesc);
        double t1 = now_ns();
        for (int k = 0; k < 340; k++)
            (void)c.fence->GetCompletedValue();
        double t2 = now_ns();
        ft.push_back((t1 - t0) / 1e6);
        pt.push_back((t2 - t1) / 1e6);
    }
    std::printf("frame record (57 lists, %d draws, %d descriptor copies): %.3f ms median, min %.3f\n", DRAWS, ndesc, median(ft),
                *std::min_element(ft.begin(), ft.end()));
    std::printf("frame GetCompletedValue x340: %.3f ms median\n", median(pt));
    std::printf("PASS\n");
    return 0;
}
