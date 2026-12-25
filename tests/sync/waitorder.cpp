/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Queue Waits that are still open when later work is submitted, in plain D3D12 (research/queue_stall.md).
 *  A  Queue 0: Wait(F,2) Signal(F,3). Queue 1: Wait(F,1) Signal(F,2). Then the CPU signals 1. Must end at once.
 *  B  Queue 1: copy, Signal(F1,1), Wait(F3,1). Queue 0: Wait(F1,1), copy, Signal(F0,1). The CPU waits for F0, then signals F3.
 *  D  One queue, one ExecuteCommandLists per link: copy buffer k to buffer k + 1, with a Wait before each that the CPU ends a
 *     little later. ExecuteCommandLists calls of one queue run in order, so every buffer must end with the first one's contents.
 * Every buffer is a resource of its own in the default heap, in COMMON between calls (buffers are promoted for the copy and decay
 * after ExecuteCommandLists), so no barrier is missing. With a Signal behind every link (`signal`), and without.
 * Usage: waitordertest.exe [chains] (default 60) [signal|nosignal: only that chain]. PASS: no step took over
 * 1 s (Metal drops an open Wait after ~4 s) and no buffer is wrong.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const UINT N = 60, BYTES = 256 << 10;
static ID3D12Device *dev;

static double now()
{
    LARGE_INTEGER f, t;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart / (double)f.QuadPart;
}

static ID3D12Resource *buffer(D3D12_HEAP_TYPE type, UINT64 size)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1;
    d.DepthOrArraySize = 1; d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, type == D3D12_HEAP_TYPE_UPLOAD ? D3D12_RESOURCE_STATE_GENERIC_READ :
        type == D3D12_HEAP_TYPE_READBACK ? D3D12_RESOURCE_STATE_COPY_DEST : D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

static ID3D12Fence *fence()
{
    ID3D12Fence *f; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f));
    return f;
}

static HANDLE ev;
static bool wait(ID3D12Fence *f, UINT64 v) /* false after 10 s */
{
    if (f->GetCompletedValue() >= v) return true;
    CHECK(f->SetEventOnCompletion(v, ev));
    return WaitForSingleObject(ev, 10000) == WAIT_OBJECT_0;
}

struct Lists { /* one allocator and list per copy, recorded once and closed */
    std::vector<ID3D12GraphicsCommandList *> l;
    ID3D12CommandList *copy(ID3D12Resource *dst, UINT64 doff, ID3D12Resource *src, UINT64 soff)
    {
        ID3D12CommandAllocator *a; ID3D12GraphicsCommandList *c;
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&a));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&c));
        c->CopyBufferRegion(dst, doff, src, soff, BYTES);
        CHECK(c->Close());
        l.push_back(c);
        return c;
    }
};

int main(int argc, char **argv)
{
    const int chains = argc > 1 ? std::atoi(argv[1]) : 60;
    const char *only = argc > 2 ? argv[2] : nullptr;
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    D3D12_COMMAND_QUEUE_DESC qd = {};
    ID3D12CommandQueue *q[2];
    for (auto &x : q) CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&x));
    ID3D12Resource *up = buffer(D3D12_HEAP_TYPE_UPLOAD, BYTES), *rb = buffer(D3D12_HEAP_TYPE_READBACK, (UINT64)BYTES * (N + 1));
    ID3D12Resource *b[N + 1];
    for (auto &x : b) x = buffer(D3D12_HEAP_TYPE_DEFAULT, BYTES);
    Lists ls;
    int bad = 0;

    int slowA = 0, slowB = 0;
    ID3D12CommandList *c1 = ls.copy(b[0], 0, up, 0), *c2 = ls.copy(b[1], 0, b[0], 0);
    for (int r = 0; r < 3 && !slowA && !slowB && !only; r++) {
        ID3D12Fence *f = fence();
        CHECK(q[0]->Wait(f, 2)); CHECK(q[0]->Signal(f, 3));
        CHECK(q[1]->Wait(f, 1)); CHECK(q[1]->Signal(f, 2));
        Sleep(2);
        double t = now();
        CHECK(f->Signal(1));
        if (!wait(f, 3)) { std::printf("FAIL: A never ended\n"); return 1; }
        slowA += now() - t > 1;
        ID3D12Fence *f0 = fence(), *f1 = fence(), *f3 = fence();
        t = now();
        q[1]->ExecuteCommandLists(1, &c1); CHECK(q[1]->Signal(f1, 1)); CHECK(q[1]->Wait(f3, 1));
        q[1]->ExecuteCommandLists(1, &c2); CHECK(q[1]->Signal(f1, 2));
        CHECK(q[0]->Wait(f1, 1));
        ID3D12CommandList *c3 = ls.copy(b[3], 0, b[2], 0);
        q[0]->ExecuteCommandLists(1, &c3); CHECK(q[0]->Signal(f0, 1));
        bool in_time = wait(f0, 1);
        CHECK(f3->Signal(1));
        if (!in_time || !wait(f1, 2)) { std::printf("FAIL: B never ended\n"); return 1; }
        slowB += now() - t > 1;
    }
    if (!only) std::printf("A: %s\nB: %s\n", slowA ? "over 1 s" : "ok", slowB ? "over 1 s" : "ok");

    ID3D12CommandList *link[N], *out[N + 1], *first = ls.copy(b[0], 0, up, 0);
    for (UINT k = 0; k < N; k++) link[k] = ls.copy(b[k + 1], 0, b[k], 0);
    for (UINT k = 0; k <= N; k++) out[k] = ls.copy(rb, (UINT64)k * BYTES, b[k], 0);
    ID3D12Fence *cpu = fence(), *done = fence();
    UINT64 cv = 0, dv = 0;
    bad = slowA + slowB;
    for (int sig = 0; sig < 2; sig++) {
    if (only && !std::strcmp(only, "signal") != sig) continue;
    int wrong = 0, slow = 0;
    double total = 0, worst = 0;
    for (int r = 0; r < chains; r++) {
        uint32_t *m, tok = 0x5a000000u + (uint32_t)r;
        D3D12_RANGE none = { 0, 0 };
        CHECK(up->Map(0, &none, (void **)&m));
        for (UINT i = 0; i < BYTES / 4; i++) m[i] = tok;
        up->Unmap(0, nullptr);
        double t = now();
        q[0]->ExecuteCommandLists(1, &first);
        for (UINT k = 0; k < N; k++) {
            CHECK(q[0]->Wait(cpu, ++cv));
            q[0]->ExecuteCommandLists(1, &link[k]);
            if (sig) CHECK(q[0]->Signal(done, ++dv));
            double end = now() + ((r * 37 + k * 17) % 61) * 1e-6;
            while (now() < end) { }
            CHECK(cpu->Signal(cv));
        }
        CHECK(q[0]->Signal(done, ++dv));
        if (!wait(done, dv)) { std::printf("FAIL: D never ended\n"); return 1; }
        t = now() - t; total += t; if (t > worst) worst = t;
        slow += t > 1;
        q[0]->ExecuteCommandLists(N + 1, out);
        CHECK(q[0]->Signal(done, ++dv));
        if (!wait(done, dv)) { std::printf("FAIL: readback never ended\n"); return 1; }
        D3D12_RANGE all = { 0, (SIZE_T)BYTES * (N + 1) };
        CHECK(rb->Map(0, &all, (void **)&m));
        for (UINT k = 0; k <= N; k++) {
            UINT w = 0;
            for (UINT i = 0; i < BYTES / 4; i++) w += m[k * (BYTES / 4) + i] != tok;
            if (w) { /* the links behind it copied its fault */
                if (wrong++ < 4) std::printf("  chain %d buffer %u: %u of %u words wrong\n", r, k, w, BYTES / 4);
                break;
            }
        }
        rb->Unmap(0, &none);
    }
    std::printf("D %s: %d of %d chains wrong, %d over 1 s; mean %.2f ms, worst %.2f ms\n", sig ? "with Signals" : "without Signals", wrong, chains, slow, total / chains * 1e3, worst * 1e3);
    bad += wrong + slow;
    }
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
