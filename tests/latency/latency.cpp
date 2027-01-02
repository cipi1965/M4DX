/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Frame latency: a swapchain must not let the app run more than MaxFrameLatency presented frames
 * ahead of the GPU. Each frame runs a slow dispatch (tests/sync CSWrite) and presents; the app's
 * own fence counts frames.
 *   waitable (FRAME_LATENCY_WAITABLE_OBJECT), latency 1 and 2: after waiting on the object at the
 *   start of frame f (1-based), frames up to f - latency must have completed on the GPU
 *   plain swapchain (default 3): after Present(f), frames up to f - 3 must have completed
 *   released while another thread holds the loader lock and waits for it (RE4 with REFramework hangs at its start,
 *   probably this way): the release must not wait for a thread to start or end, both need that lock
 * Usage: latencytest.exe <dir with sync_write_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <cstdio>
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

struct Gpu {
    ID3D12Device *dev;
    ID3D12CommandQueue *queue;
    ID3D12RootSignature *rs;
    ID3D12PipelineState *pso;
    ID3D12Resource *buf;
    ID3D12CommandAllocator *alloc[4];
    ID3D12GraphicsCommandList *list[4];
};

/* One frame: the slow dispatch, executed on the queue, then the app's fence. */
static void frame(Gpu &g, UINT f, ID3D12Fence *fence)
{
    UINT s = f % 4;
    g.alloc[s]->Reset();
    g.list[s]->Reset(g.alloc[s], nullptr);
    g.list[s]->SetComputeRootSignature(g.rs);
    g.list[s]->SetPipelineState(g.pso);
    g.list[s]->SetComputeRoot32BitConstant(0, f, 0);
    g.list[s]->SetComputeRootUnorderedAccessView(1, g.buf->GetGPUVirtualAddress());
    /* Frames longer than 100 ms (the M4 runs HZD at ~10 fps): the waitable's retire thread used to
     * double-arm its completion event across timeouts and release a slot early (Mac mini, #121).
     * Many short dispatches, one after the other (UAV barriers): one long dispatch gets killed by macOS. */
    D3D12_RESOURCE_BARRIER ub = {};
    ub.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    ub.UAV.pResource = g.buf;
    for (UINT d = 0; d < 32; d++) {
        g.list[s]->Dispatch(1, 1, 1);
        g.list[s]->ResourceBarrier(1, &ub);
    }
    g.list[s]->Close();
    ID3D12CommandList *l[] = { g.list[s] };
    g.queue->ExecuteCommandLists(1, l);
    g.queue->Signal(fence, f);
}

/* Runs FRAMES frames on a new swapchain; returns the number of violations, or -1 on setup failure. */
static int run(Gpu &g, IDXGIFactory2 *factory, HWND hwnd, bool waitable, UINT latency, UINT lower = 0)
{
    /* With `lower`: that latency from frame 5 on. It holds once the frames of the old one are done. */
    const UINT FRAMES = 14, LOWER_AT = 5;
    const UINT first = latency;
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = 320; sd.Height = 200; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = 3; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    sd.Flags = waitable ? DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT : 0;
    IDXGISwapChain1 *sc1 = nullptr;
    if (FAILED(factory->CreateSwapChainForHwnd(g.queue, hwnd, &sd, nullptr, nullptr, &sc1))) return -1;
    IDXGISwapChain2 *sc = nullptr;
    if (FAILED(sc1->QueryInterface(__uuidof(IDXGISwapChain2), (void **)&sc))) return -1;
    HANDLE wait = nullptr;
    UINT got = 0;
    sc->GetMaximumFrameLatency(&got);
    int bad = 0;
    if (got != (waitable ? 1u : 3u)) {
        std::printf("  default latency %u, expected %u\n", got, waitable ? 1u : 3u);
        bad++;
    }
    if (waitable) {
        if (FAILED(sc->SetMaximumFrameLatency(latency))) return -1;
        wait = sc->GetFrameLatencyWaitableObject();
        if (!wait) { std::printf("  no waitable object\n"); return 1; }
    }
    ID3D12Fence *fence = nullptr;
    g.dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence);
    for (UINT f = 1; f <= FRAMES; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
        if (lower && f == LOWER_AT && FAILED(sc->SetMaximumFrameLatency(lower))) return -1;
        if (lower && f == LOWER_AT + first) latency = lower;
        if (wait) {
            if (WaitForSingleObject(wait, 5000) != WAIT_OBJECT_0) { std::printf("  frame %u: waitable never signalled\n", f); return bad + 1; }
            UINT64 done = fence->GetCompletedValue();
            if (f > latency && done < f - latency) {
                if (bad < 6) std::printf("  frame %u: %llu frames done after the wait, expected >= %u\n", f, (unsigned long long)done, f - latency);
                bad++;
            }
        }
        frame(g, f, fence);
        sc->Present(0, 0);
        if (!wait) {
            UINT64 done = fence->GetCompletedValue();
            if (f > latency && done < f - latency) {
                if (bad < 6) std::printf("  frame %u: %llu frames done after Present, expected >= %u\n", f, (unsigned long long)done, f - latency);
                bad++;
            }
        }
    }
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    g.queue->Signal(fence, FRAMES + 1);
    fence->SetEventOnCompletion(FRAMES + 1, ev);
    WaitForSingleObject(ev, 10000);
    CloseHandle(ev);
    if (wait) CloseHandle(wait);
    fence->Release();
    sc->Release();
    sc1->Release();
    return bad;
}

struct Holder {
    HANDLE locked, released;
    bool got_lock, in_time;
};
static DWORD WINAPI hold_loader_lock(void *arg)
{
    auto *h = static_cast<Holder *>(arg);
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    auto lock = (LONG (NTAPI *)(ULONG, ULONG *, ULONG_PTR *))(void *)GetProcAddress(ntdll, "LdrLockLoaderLock");
    auto unlock = (LONG (NTAPI *)(ULONG, ULONG_PTR))(void *)GetProcAddress(ntdll, "LdrUnlockLoaderLock");
    ULONG state = 0;
    ULONG_PTR cookie = 0;
    h->got_lock = lock && unlock && lock(0, &state, &cookie) >= 0;
    SetEvent(h->locked);
    h->in_time = WaitForSingleObject(h->released, 3000) == WAIT_OBJECT_0;
    if (h->got_lock) unlock(0, cookie);
    return 0;
}
/* settle: the swapchain's own thread runs already; without, it may not have started yet. */
static int release_under_loader_lock(Gpu &g, IDXGIFactory2 *factory, HWND hwnd, bool settle)
{
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = 320; sd.Height = 200; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = 3; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    sd.Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    Holder h = { CreateEventW(nullptr, FALSE, FALSE, nullptr), CreateEventW(nullptr, FALSE, FALSE, nullptr), false, false };
    IDXGISwapChain1 *sc = nullptr;
    HANDLE t = nullptr;
    if (settle) {
        if (FAILED(factory->CreateSwapChainForHwnd(g.queue, hwnd, &sd, nullptr, nullptr, &sc))) return -1;
        Sleep(100);
    }
    t = CreateThread(nullptr, 0, hold_loader_lock, &h, 0, nullptr);
    if (!t) return -1;
    WaitForSingleObject(h.locked, 5000);
    if (!settle && FAILED(factory->CreateSwapChainForHwnd(g.queue, hwnd, &sd, nullptr, nullptr, &sc))) return -1;
    sc->Release();
    SetEvent(h.released);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t); CloseHandle(h.locked); CloseHandle(h.released);
    if (!h.got_lock) { std::printf("  no loader lock: nothing tested\n"); return -1; }
    return h.in_time ? 0 : 1;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/sync_write_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/sync_write_cs.dxil\n", dir.c_str()); return 1; }

    WNDCLASSW wc = {};
    wc.lpfnWndProc = wndproc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"m4dx_latency";
    RegisterClassW(&wc);
    HWND hwnd = CreateWindowW(L"m4dx_latency", L"M4DX latency test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 140, 140, 340, 240,
                              nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }
    IDXGIFactory2 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory2), (void **)&factory));

    Gpu g = {};
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&g.dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(g.dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&g.queue));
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
    CHECK(g.dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&g.rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = g.rs;
    cd.CS = { cs.data(), cs.size() };
    CHECK(g.dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&g.pso));
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 256; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    CHECK(g.dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&g.buf));
    for (UINT i = 0; i < 4; i++) {
        CHECK(g.dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&g.alloc[i]));
        CHECK(g.dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, g.alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&g.list[i]));
        g.list[i]->Close();
    }

    struct { bool waitable; UINT latency; const char *name; UINT lower; } cases[] = {
        { true, 1, "waitable, latency 1" }, { true, 2, "waitable, latency 2" }, { true, 3, "waitable, latency 3, then 1", 1 }, { false, 3, "plain swapchain, latency 3" },
    };
    int bad = 0;
    for (auto &c : cases) {
        int b = run(g, factory, hwnd, c.waitable, c.latency, c.lower);
        if (b < 0) { std::printf("FAIL: swapchain setup (%s)\n", c.name); return 1; }
        if (b) std::printf("  %s: %d violations\n", c.name, b);
        bad += b;
    }
    if (bad) { std::printf("FAIL: frame latency not honoured\n"); return 1; }
    for (bool settle : { true, false }) {
        int b = release_under_loader_lock(g, factory, hwnd, settle);
        if (b) { std::printf("FAIL: waitable swapchain %s while another thread holds the loader lock: %s\n", settle ? "released" : "created and released", b < 0 ? "setup" : "blocked until the lock was free"); bad++; }
    }
    if (bad) return 1;
    std::printf("PASS: frame latency honoured (waitable 1, 2 and lowered from 3 to 1, plain 3); release does not need the loader lock\n");
    return 0;
}
