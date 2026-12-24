/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * The queue Wait patterns M4DX_WAIT_GATE has to get right (src/unix/src/gate.rs), each checked with the data that goes
 * through the queues. A token goes upload -> A on the direct queue, A -> B on the compute queue, B -> readback on the direct one,
 * twice a frame, with a Signal and a Wait at each step.
 *   cpu:     every direct submit is also behind a Wait on a fence only the CPU signals (Hellblade). Another thread writes the
 *            token just before that signal, so a submit the GPU runs early copies an old token.
 *   cross:   only the Waits between the queues, both ways (Satisfactory).
 *   present: Wait, Signal, Present and then the CPU Signal of the waited value on one thread: Present must return.
 * Prints the CPU and wall time per frame. Usage: gatepatterns.exe cpu|cross|present [frames]   (exit code 0 = pass)
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <thread>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s: %08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static constexpr int LATENCY = 3, STEPS = 2;
static constexpr UINT64 BYTES = 4 << 20; /* per copy, so the queues overlap */
static std::atomic<int> g_progress{ 0 };

static double now_ms()
{
    LARGE_INTEGER f, t;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e3 / (double)f.QuadPart;
}

/* A deadlock ends the process, not the test run. */
static void watchdog()
{
    for (int last = -1;;) {
        Sleep(10000);
        int p = g_progress.load();
        if (p == last) {
            std::printf("FAIL: no progress for 10 s in frame %d\n", p);
            std::fflush(stdout);
            TerminateProcess(GetCurrentProcess(), 1);
        }
        last = p;
    }
}

static ID3D12Resource *buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {};
    hp.Type = type;
    D3D12_RESOURCE_DESC rd = {};
    rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    rd.Width = size; rd.Height = 1; rd.DepthOrArraySize = 1; rd.MipLevels = 1; rd.SampleDesc.Count = 1;
    rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *r = nullptr;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

static ID3D12Fence *fence(ID3D12Device *dev)
{
    ID3D12Fence *f = nullptr;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f));
    return f;
}

/* One copy per list, recorded once; a list is executed again only after its frame is done. */
static ID3D12GraphicsCommandList *copy_list(ID3D12Device *dev, D3D12_COMMAND_LIST_TYPE type, ID3D12Resource *dst, UINT64 doff, ID3D12Resource *src, UINT64 soff)
{
    ID3D12CommandAllocator *a = nullptr;
    ID3D12GraphicsCommandList *l = nullptr;
    CHECK(dev->CreateCommandAllocator(type, __uuidof(ID3D12CommandAllocator), (void **)&a));
    CHECK(dev->CreateCommandList(0, type, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l));
    l->CopyBufferRegion(dst, doff, src, soff, BYTES);
    CHECK(l->Close());
    return l;
}

static int copies(ID3D12Device *dev, ID3D12CommandQueue *direct, bool cpu, int frames)
{
    ID3D12CommandQueue *compute = nullptr;
    D3D12_COMMAND_QUEUE_DESC qd = {};
    qd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&compute));
    const int SLOTS = LATENCY * STEPS;
    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, BYTES * SLOTS, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *back = buffer(dev, D3D12_HEAP_TYPE_READBACK, BYTES * SLOTS, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *a = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, BYTES, D3D12_RESOURCE_STATE_COMMON);
    ID3D12Resource *b = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, BYTES, D3D12_RESOURCE_STATE_COMMON);
    UINT64 *upload, *read;
    CHECK(up->Map(0, nullptr, (void **)&upload));
    CHECK(back->Map(0, nullptr, (void **)&read));
    std::memset(upload, 0, BYTES * SLOTS);
    ID3D12CommandList *in[SLOTS], *mid[SLOTS], *out[SLOTS];
    for (int i = 0; i < SLOTS; i++) {
        in[i] = copy_list(dev, D3D12_COMMAND_LIST_TYPE_DIRECT, a, 0, up, BYTES * i);
        mid[i] = copy_list(dev, D3D12_COMMAND_LIST_TYPE_COMPUTE, b, 0, a, 0);
        out[i] = copy_list(dev, D3D12_COMMAND_LIST_TYPE_DIRECT, back, BYTES * i, b, 0);
    }
    ID3D12Fence *cf = fence(dev), *df = fence(dev), *xf = fence(dev), *done = fence(dev);
    const UINT64 last = BYTES / 8 - 1;
    auto token = [&](UINT64 n) { UINT64 *p = upload + (n % SLOTS) * (BYTES / 8); p[0] = p[last] = n; };

    /* The CPU side of `cpu`: value 2n - 1 lets the token's first copy go, 2n its last. */
    std::atomic<UINT64> asked{ 0 };
    std::atomic<bool> quit{ false };
    std::thread cpu_thread([&] {
        for (UINT64 n = 1; cpu && n <= (UINT64)frames * STEPS; n++) {
            while (asked.load() < n && !quit) SwitchToThread();
            double t = now_ms(), late = (double)(n % 4) * 0.1; /* 0 to 0.3 ms after the submit */
            while (now_ms() - t < late) {}
            token(n);
            cf->Signal(2 * n - 1);
            cf->Signal(2 * n);
        }
    });

    int fails = 0;
    double t0 = now_ms(), calls = 0;
    auto check = [&](int f) {
        CHECK(done->SetEventOnCompletion(f, nullptr));
        for (int s = 0; s < STEPS; s++) {
            UINT64 n = (UINT64)(f - 1) * STEPS + s + 1, *p = read + (n % SLOTS) * (BYTES / 8);
            if ((p[0] != n || p[last] != n) && fails++ < 10)
                std::printf("FAIL: frame %d step %d: read %llu and %llu, not %llu\n", f, s, (unsigned long long)p[0], (unsigned long long)p[last], (unsigned long long)n);
        }
    };
    for (int f = 1; f <= frames; f++) {
        if (f > LATENCY) check(f - LATENCY);
        double t = now_ms();
        for (int s = 0; s < STEPS; s++) {
            UINT64 n = (UINT64)(f - 1) * STEPS + s + 1;
            if (cpu) direct->Wait(cf, 2 * n - 1);
            else token(n);
            direct->ExecuteCommandLists(1, &in[n % SLOTS]);
            direct->Signal(df, n);
            compute->Wait(df, n);
            compute->ExecuteCommandLists(1, &mid[n % SLOTS]);
            compute->Signal(xf, n);
            if (cpu) direct->Wait(cf, 2 * n);
            direct->Wait(xf, n);
            direct->ExecuteCommandLists(1, &out[n % SLOTS]);
            asked = n;
        }
        direct->Signal(done, f);
        calls += now_ms() - t;
        g_progress = f;
    }
    for (int f = frames > LATENCY ? frames - LATENCY + 1 : 1; f <= frames; f++) check(f);
    quit = true;
    cpu_thread.join();
    std::printf("%s: %d frames, %.2f ms per frame, %.3f ms of it in the calls\n", cpu ? "cpu" : "cross", frames, (now_ms() - t0) / frames, calls / frames);
    return fails;
}

static int present(ID3D12Device *dev, ID3D12CommandQueue *direct, int frames)
{
    WNDCLASSW wc = {};
    wc.lpfnWndProc = DefWindowProcW; wc.hInstance = GetModuleHandleW(nullptr); wc.lpszClassName = L"m4dx_gatepatterns";
    RegisterClassW(&wc);
    HWND hwnd = CreateWindowW(wc.lpszClassName, L"M4DX gate test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 140, 140, 340, 240, nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }
    IDXGIFactory2 *factory = nullptr;
    CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory2), (void **)&factory));
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = 320; sd.Height = 200; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = 3; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    IDXGISwapChain1 *sc = nullptr;
    CHECK(factory->CreateSwapChainForHwnd(direct, hwnd, &sd, nullptr, nullptr, &sc));
    ID3D12Fence *cf = fence(dev), *done = fence(dev);
    double worst = 0;
    for (int f = 1; f <= frames; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
        direct->Wait(cf, f);
        direct->Signal(done, f);
        double t = now_ms();
        CHECK(sc->Present(0, 0));
        t = now_ms() - t;
        worst = t > worst ? t : worst;
        cf->Signal(f);
        CHECK(done->SetEventOnCompletion(f, nullptr));
        g_progress = f;
    }
    std::printf("present: %d frames, longest Present %.1f ms\n", frames, worst);
    sc->Release();
    DestroyWindow(hwnd);
    return 0;
}

int main(int argc, char **argv)
{
    std::string mode = argc > 1 ? argv[1] : "";
    int frames = argc > 2 ? std::atoi(argv[2]) : 200;
    if (mode != "cpu" && mode != "cross" && mode != "present") { std::printf("usage: gatepatterns.exe cpu|cross|present [frames]\n"); return 2; }
    ID3D12Device *dev = nullptr;
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    ID3D12CommandQueue *direct = nullptr;
    D3D12_COMMAND_QUEUE_DESC qd = {};
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&direct));
    std::thread(watchdog).detach();
    int fails = mode == "present" ? present(dev, direct, frames) : copies(dev, direct, mode == "cpu", frames);
    std::printf("%s (%d failures)\n", fails ? "FAIL" : "PASS", fails);
    std::fflush(stdout);
    TerminateProcess(GetCurrentProcess(), fails ? 1 : 0);
}
