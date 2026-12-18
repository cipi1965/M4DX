/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * presentbench: a game-like frame loop for measuring the Present path (M4DX_PRESENT_ASYNC A/B).
 * Each frame: LISTS ExecuteCommandLists calls of one list each, DISPATCHES small compute dispatches
 * per list (CPU encode load for the layer; GPU load set by ITERS per dispatch) and LAST_DISPATCHES
 * in the last one, the app's own CPU work spread before the calls (CPU_US), a clear of the back
 * buffer in the last list, Present right after the last call, then the next frame. Plain swapchain (DXGI default frame latency 3) or, with WAITABLE=1, a
 * waitable swapchain (latency 1, or LATENCY) whose object is waited on at the start of each frame.
 * Prints per-frame medians and p90s: frame time, time inside Present, time in the waitable wait,
 * time inside ExecuteCommandLists, and the frames the GPU had finished when Present returned.
 * Checks the frame-latency rule (as tests/latency) and prints PASS.
 * Usage: presentbench.exe <dir with presentbench_cs.dxil>
 * Environment (all optional): FRAMES (300), LISTS (15), DISPATCHES (200), LAST_DISPATCHES (DISPATCHES), ITERS (2000), GROUPS (16),
 *   CPU_US (4000), SYNC (1, Present's SyncInterval), WAITABLE (0), LATENCY (waitable only, 1),
 *   ORDER (0), BATCH (0), BB_LIST (LISTS - 1), GLITCH (0), DISCARD_AFTER (0), DRAW (0): see below,
 *   BUFFERS (3, 2-4: swapchain buffer count),
 *   HIDE (0): 1 hides the window after creating the swapchain (presents are then never shown; pacing.rs)
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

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

static UINT env(const char *k, UINT d)
{
    const char *v = std::getenv(k);
    return v && *v ? (UINT)std::strtoul(v, nullptr, 10) : d;
}

static double now_ms()
{
    static LARGE_INTEGER f = {};
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    LARGE_INTEGER c; QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1000.0 / (double)f.QuadPart;
}

static void spin_us(double us)
{
    double end = now_ms() + us / 1000.0;
    while (now_ms() < end) {}
}

struct Stat {
    std::vector<double> v;
    void add(double x) { v.push_back(x); }
    double pct(double p)
    {
        if (v.empty()) return 0;
        std::vector<double> s = v;
        std::sort(s.begin(), s.end());
        return s[std::min(s.size() - 1, (size_t)(p * (double)(s.size() - 1) + 0.5))];
    }
    double mean() { double t = 0; for (double x : v) t += x; return v.empty() ? 0 : t / (double)v.size(); }
};

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const UINT FRAMES = env("FRAMES", 300), LISTS = std::max(1u, env("LISTS", 15)), DISPATCHES = env("DISPATCHES", 200);
    const UINT LAST_DISPATCHES = env("LAST_DISPATCHES", DISPATCHES);
    const UINT ITERS = env("ITERS", 2000), GROUPS = std::max(1u, env("GROUPS", 16)), CPU_US = env("CPU_US", 4000);
    const UINT SYNC = env("SYNC", 1), WAITABLE = env("WAITABLE", 0), LATENCY = std::max(1u, env("LATENCY", 1));
    /* ORDER=1: frame-numbered back buffer contents for M4DX_PRESENT_VERIFY; BATCH=1: all of a frame's
     * lists in one ExecuteCommandLists call (queue-mode chunks and helper threads); BB_LIST: the list
     * that writes the frame's image (default the last). */
    const UINT ORDER = env("ORDER", 0), BATCH = env("BATCH", 0), BB_LIST = std::min(env("BB_LIST", LISTS - 1), LISTS - 1);
    const UINT GLITCH = env("GLITCH", 0), DISCARD_AFTER = env("DISCARD_AFTER", 0), DRAW = env("DRAW", 0);
    std::vector<ID3D12CommandList *> batch;
    const UINT SETS = 5; /* allocator sets; set f % SETS is reused only once frame f - SETS completed */
    auto cs = read_file(dir + "/presentbench_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/presentbench_cs.dxil\n", dir.c_str()); return 1; }

    WNDCLASSW wc = {};
    wc.lpfnWndProc = wndproc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"m4dx_presentbench";
    RegisterClassW(&wc);
    HWND hwnd = CreateWindowW(L"m4dx_presentbench", L"M4DX presentbench", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 160, 160, 660, 400,
                              nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }
    IDXGIFactory2 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory2), (void **)&factory));
    ID3D12Device *dev;
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs;
    CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = rs;
    cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso;
    CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso));
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 256; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *buf;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&buf));

    const UINT NB = std::min(4u, std::max(2u, env("BUFFERS", 3)));
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = 640; sd.Height = 360; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = NB; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    sd.Flags = WAITABLE ? DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT : 0;
    IDXGISwapChain1 *sc1;
    CHECK(factory->CreateSwapChainForHwnd(queue, hwnd, &sd, nullptr, nullptr, &sc1));
    if (env("HIDE", 0)) ShowWindow(hwnd, SW_HIDE);
    IDXGISwapChain3 *sc;
    CHECK(sc1->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&sc));
    HANDLE wait = nullptr;
    if (WAITABLE) {
        CHECK(sc->SetMaximumFrameLatency(LATENCY));
        wait = sc->GetFrameLatencyWaitableObject();
        if (!wait) { std::printf("FAIL: no waitable object\n"); return 1; }
    }
    const UINT latency = WAITABLE ? LATENCY : 3;

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = NB;
    ID3D12DescriptorHeap *rtvs;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    UINT rtv_step = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    ID3D12Resource *bb[4];
    for (UINT i = 0; i < NB; i++) {
        CHECK(sc->GetBuffer(i, __uuidof(ID3D12Resource), (void **)&bb[i]));
        D3D12_CPU_DESCRIPTOR_HANDLE h = rtvs->GetCPUDescriptorHandleForHeapStart();
        h.ptr += i * rtv_step;
        dev->CreateRenderTargetView(bb[i], nullptr, h);
    }

    /* DRAW=1: the frame's image is a full-screen draw (tests/sync's VS/PS, colour from the vertex buffer)
     * instead of a clear, so it is a render pass with a store (the discard/DontCare-store path). */
    ID3D12RootSignature *grs = nullptr;
    ID3D12PipelineState *gpso = nullptr;
    ID3D12Resource *vb = nullptr;
    float *vbp = nullptr;
    if (DRAW) {
        auto vs = read_file(dir + "/../sync/sync_vs.dxil"), ps = read_file(dir + "/../sync/sync_ps.dxil");
        if (vs.empty() || ps.empty()) { std::printf("FAIL: cannot read %s/../sync/sync_{vs,ps}.dxil\n", dir.c_str()); return 1; }
        D3D12_VERSIONED_ROOT_SIGNATURE_DESC gr = {};
        gr.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
        gr.Desc_1_1 = { 0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
        ID3DBlob *gs = nullptr;
        CHECK(D3D12SerializeVersionedRootSignature(&gr, &gs, &err));
        CHECK(dev->CreateRootSignature(0, gs->GetBufferPointer(), gs->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&grs));
        D3D12_INPUT_ELEMENT_DESC il[2] = {
            { "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
            { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 8, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        };
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = grs;
        gd.VS = { vs.data(), vs.size() };
        gd.PS = { ps.data(), ps.size() };
        gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        gd.SampleMask = UINT_MAX;
        gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        gd.InputLayout = { il, 2 };
        gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        gd.NumRenderTargets = 1;
        gd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        gd.SampleDesc.Count = 1;
        CHECK(dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)&gpso));
        D3D12_HEAP_PROPERTIES up = {}; up.Type = D3D12_HEAP_TYPE_UPLOAD;
        D3D12_RESOURCE_DESC vd = bd; vd.Width = SETS * 72; vd.Flags = D3D12_RESOURCE_FLAG_NONE;
        CHECK(dev->CreateCommittedResource(&up, D3D12_HEAP_FLAG_NONE, &vd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
        CHECK(vb->Map(0, nullptr, (void **)&vbp));
    }
    std::vector<ID3D12CommandAllocator *> alloc(SETS * LISTS), xalloc(SETS);
    std::vector<ID3D12GraphicsCommandList *> xlist(SETS);
    for (UINT i = 0; i < SETS; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&xalloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, xalloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&xlist[i]));
        xlist[i]->Close();
    }
    std::vector<ID3D12GraphicsCommandList *> list(SETS * LISTS);
    for (UINT i = 0; i < SETS * LISTS; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list[i]));
        list[i]->Close();
    }
    ID3D12Fence *fence;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);

    std::printf("presentbench: %u frames, %u ECLs x %u dispatches (last %u; %u groups, %u iters), CPU %u us/frame, sync %u, %s latency %u\n",
                FRAMES, LISTS, DISPATCHES, LAST_DISPATCHES, GROUPS, ITERS, CPU_US, SYNC, WAITABLE ? "waitable" : "plain", latency);
    Stat frame_ms, present_ms, wait_ms, ecl_ms, alloc_ms, ahead;
    int bad = 0;
    double last = now_ms();
    const UINT WARMUP = std::min(30u, FRAMES / 4);
    for (UINT f = 1; f <= FRAMES; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
        bool keep = f > WARMUP;
        if (wait) {
            double t = now_ms();
            if (WaitForSingleObject(wait, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: frame %u: waitable never signalled\n", f); return 1; }
            if (keep) wait_ms.add(now_ms() - t);
            UINT64 done = fence->GetCompletedValue();
            if (f > latency && done < f - latency) {
                if (bad < 6) std::printf("  frame %u: %llu frames done after the wait, expected >= %u\n", f, (unsigned long long)done, f - latency);
                bad++;
            }
        }
        UINT s = f % SETS;
        double t = now_ms();
        if (f > SETS && fence->GetCompletedValue() < f - SETS) {
            fence->SetEventOnCompletion(f - SETS, ev);
            WaitForSingleObject(ev, INFINITE);
        }
        if (keep) alloc_ms.add(now_ms() - t);
        UINT idx = sc->GetCurrentBackBufferIndex();
        double ecl = 0;
        for (UINT l = 0; l < LISTS; l++) {
            ID3D12CommandAllocator *a = alloc[s * LISTS + l];
            ID3D12GraphicsCommandList *cl = list[s * LISTS + l];
            spin_us((double)CPU_US / LISTS);
            a->Reset();
            cl->Reset(a, nullptr);
            cl->SetComputeRootSignature(rs);
            cl->SetPipelineState(pso);
            cl->SetComputeRootUnorderedAccessView(1, buf->GetGPUVirtualAddress());
            for (UINT d = 0, n = l == LISTS - 1 ? LAST_DISPATCHES : DISPATCHES; d < n; d++) {
                cl->SetComputeRoot32BitConstant(0, ITERS + (d & 1), 0);
                cl->Dispatch(GROUPS, 1, 1);
                if ((d & 7) == 7) {
                    D3D12_RESOURCE_BARRIER b = {};
                    b.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
                    b.UAV.pResource = buf;
                    cl->ResourceBarrier(1, &b);
                }
            }
            D3D12_RESOURCE_BARRIER tb = {};
            tb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
            tb.Transition.pResource = bb[idx];
            tb.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
            tb.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
            tb.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
            D3D12_CPU_DESCRIPTOR_HANDLE h = rtvs->GetCPUDescriptorHandleForHeapStart();
            h.ptr += idx * rtv_step;
            if (ORDER && l == 0) {
                /* HZD-like: the back buffer is discarded and written early in the frame (here with a
                 * colour that is never presented), and the frame's own image lands later. */
                cl->ResourceBarrier(1, &tb);
                cl->DiscardResource(bb[idx], nullptr);
                float g[4] = { 0.5f, 0.5f, 0.5f, 1.0f };
                cl->ClearRenderTargetView(h, g, 0, nullptr);
            }
            if (l == BB_LIST) {
                if (!ORDER)
                    cl->ResourceBarrier(1, &tb);
                /* ORDER: red + 256 * green counts frames (M4DX_PRESENT_VERIFY=1 checks the sequence). */
                UINT shown = f == GLITCH ? f - 3 : f; /* GLITCH=n: frame n repeats frame n - 3 (checks the checker) */
                float c[4] = { (float)(shown & 255) / 255.0f, (float)((shown >> 8) & 255) / 255.0f, 0.4f, 1.0f };
                if (!ORDER) c[0] = (float)(f % 64) / 64.0f, c[1] = 0.2f;
                if (DRAW) {
                    static const float pos[3][2] = { { -1, -1 }, { -1, 3 }, { 3, -1 } };
                    for (UINT v = 0; v < 3; v++) {
                        float *o = vbp + s * 18 + v * 6;
                        o[0] = pos[v][0]; o[1] = pos[v][1];
                        o[2] = c[0]; o[3] = c[1]; o[4] = c[2]; o[5] = c[3];
                    }
                    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress() + s * 72, 72, 24 };
                    D3D12_VIEWPORT vp = { 0, 0, (float)sd.Width, (float)sd.Height, 0, 1 };
                    D3D12_RECT sr = { 0, 0, (LONG)sd.Width, (LONG)sd.Height };
                    cl->SetGraphicsRootSignature(grs);
                    cl->SetPipelineState(gpso);
                    cl->OMSetRenderTargets(1, &h, FALSE, nullptr);
                    cl->RSSetViewports(1, &vp);
                    cl->RSSetScissorRects(1, &sr);
                    cl->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    cl->IASetVertexBuffers(0, 1, &vbv);
                    cl->DrawInstanced(3, 1, 0, 0);
                } else {
                    cl->ClearRenderTargetView(h, c, 0, nullptr);
                }
            }
            if (l == LISTS - 1) {
                std::swap(tb.Transition.StateBefore, tb.Transition.StateAfter);
                cl->ResourceBarrier(1, &tb);
            }
            cl->Close();
            if (BATCH) {
                batch.push_back(cl);
            } else {
                ID3D12CommandList *one[] = { cl };
                double e = now_ms();
                queue->ExecuteCommandLists(1, one);
                ecl += now_ms() - e;
            }
        }
        if (BATCH && DISCARD_AFTER) {
            /* DISCARD_AFTER=1: the call goes on with a list that discards the NEXT back buffer (as the next
             * frame's first list would, batched into this call); =2: discards THIS frame's back buffer
             * before Present (invalid D3D12: its content is undefined, so a stale image is allowed). */
            ID3D12CommandAllocator *a = xalloc[s];
            ID3D12GraphicsCommandList *cl = xlist[s];
            a->Reset();
            cl->Reset(a, nullptr);
            D3D12_RESOURCE_BARRIER tb = {};
            tb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
            tb.Transition.pResource = bb[DISCARD_AFTER == 2 ? idx : (idx + 1) % NB];
            tb.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
            tb.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
            tb.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
            cl->ResourceBarrier(1, &tb);
            cl->DiscardResource(tb.Transition.pResource, nullptr);
            std::swap(tb.Transition.StateBefore, tb.Transition.StateAfter);
            cl->ResourceBarrier(1, &tb);
            cl->Close();
            batch.push_back(cl);
        }
        if (BATCH) {
            double e = now_ms();
            queue->ExecuteCommandLists((UINT)batch.size(), batch.data());
            ecl += now_ms() - e;
            batch.clear();
        }
        queue->Signal(fence, f);
        double p = now_ms();
        sc->Present(SYNC, 0);
        double pe = now_ms();
        UINT64 done = fence->GetCompletedValue();
        if (!wait && f > latency && done < f - latency) {
            if (bad < 6) std::printf("  frame %u: %llu frames done after Present, expected >= %u\n", f, (unsigned long long)done, f - latency);
            bad++;
        }
        if (keep) {
            present_ms.add(pe - p);
            ecl_ms.add(ecl);
            ahead.add((double)(f - std::min<UINT64>(done, f)));
            frame_ms.add(pe - last);
        }
        last = pe;
    }
    queue->Signal(fence, FRAMES + 1);
    fence->SetEventOnCompletion(FRAMES + 1, ev);
    WaitForSingleObject(ev, 10000);
    std::printf("  frame    ms: median %.3f p90 %.3f mean %.3f (%.1f fps)\n", frame_ms.pct(0.5), frame_ms.pct(0.9), frame_ms.mean(), 1000.0 / frame_ms.mean());
    std::printf("  Present  ms: median %.3f p90 %.3f mean %.3f\n", present_ms.pct(0.5), present_ms.pct(0.9), present_ms.mean());
    std::printf("  ECL      ms: median %.3f p90 %.3f mean %.3f (all calls of a frame)\n", ecl_ms.pct(0.5), ecl_ms.pct(0.9), ecl_ms.mean());
    if (wait) std::printf("  waitable ms: median %.3f p90 %.3f mean %.3f\n", wait_ms.pct(0.5), wait_ms.pct(0.9), wait_ms.mean());
    std::printf("  allocator ms: median %.3f p90 %.3f\n", alloc_ms.pct(0.5), alloc_ms.pct(0.9));
    std::printf("  frames in flight after Present: median %.0f max %.0f\n", ahead.pct(0.5), ahead.pct(1.0));
    std::printf("RESULT frame=%.3f present=%.3f present_p90=%.3f wait=%.3f ecl=%.3f inflight=%.0f\n", frame_ms.pct(0.5), present_ms.pct(0.5),
                present_ms.pct(0.9), wait_ms.pct(0.5), ecl_ms.pct(0.5), ahead.pct(0.5));
    CloseHandle(ev);
    if (wait) CloseHandle(wait);
    for (UINT i = 0; i < NB; i++) bb[i]->Release();
    sc->Release();
    sc1->Release(); /* the layer's swapchain goes away here (M4DX_PRESENT_VERIFY prints its summary) */
    if (bad) { std::printf("FAIL: frame latency not honoured (%d frames)\n", bad); return 1; }
    std::printf("PASS: %u frames presented, frame latency %u honoured\n", FRAMES, latency);
    return 0;
}
