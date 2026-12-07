/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * A queue Wait that stays unresolved for longer than Metal 4 keeps a queue wait (~4 s; research/gpu_wait_contention.md).
 * On each of 2 queues (direct, compute): Wait(gate, 1), then Signal(f, 1). The CPU checks the fences stay at 0 for
 * <seconds> (default 6), then signals the gate and checks both reach 1 within 5 s. Also a chain: queue 0 waits for
 * a value queue 1 signals only after its own gate wait (Wait(gate, 1) on 1, Signal(mid, 1) on 1, Wait(mid, 1) on 0,
 * Signal(f0b, 1) on 0).
 * Usage: longwait.exe [seconds]   (exit code 0 = pass)
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>

int main(int argc, char **argv)
{
    double seconds = argc > 1 ? std::atof(argv[1]) : 6;
    ID3D12Device *dev = nullptr;
    if (FAILED(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev))) {
        std::printf("FAIL: D3D12CreateDevice\n");
        return 1;
    }
    ID3D12CommandQueue *q[2];
    for (int i = 0; i < 2; i++) {
        D3D12_COMMAND_QUEUE_DESC qd = {};
        qd.Type = i ? D3D12_COMMAND_LIST_TYPE_COMPUTE : D3D12_COMMAND_LIST_TYPE_DIRECT;
        dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&q[i]);
    }
    ID3D12Fence *gate, *f[2], *mid, *f0b;
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&gate);
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&mid);
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f0b);
    for (auto &x : f)
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&x);
    for (int i = 0; i < 2; i++) {
        q[i]->Wait(gate, 1);
        q[i]->Signal(f[i], 1);
    }
    q[1]->Signal(mid, 1);
    q[0]->Wait(mid, 1);
    q[0]->Signal(f0b, 1);
    int fails = 0;
    DWORD t0 = GetTickCount();
    while (GetTickCount() - t0 < (DWORD)(seconds * 1000)) {
        UINT64 a = f[0]->GetCompletedValue(), b = f[1]->GetCompletedValue(), c = mid->GetCompletedValue(), d = f0b->GetCompletedValue();
        if (a || b || c || d) {
            std::printf("FAIL: after %lu ms a fence passed the unsignalled gate (direct %llu, compute %llu, mid %llu, chained %llu)\n",
                        (unsigned long)(GetTickCount() - t0), (unsigned long long)a, (unsigned long long)b, (unsigned long long)c, (unsigned long long)d);
            fails++;
            break;
        }
        Sleep(50);
    }
    gate->Signal(1);
    ID3D12Fence *all[] = { f[0], f[1], mid, f0b };
    for (auto *x : all) {
        HANDLE e = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        x->SetEventOnCompletion(1, e);
        if (WaitForSingleObject(e, 5000) != WAIT_OBJECT_0) {
            std::printf("FAIL: a fence didn't reach 1 within 5 s of the gate\n");
            fails++;
        }
        CloseHandle(e);
    }
    std::printf("%s: %.1f s gate\n", fails ? "FAIL" : "PASS", seconds);
    return fails ? 1 : 0;
}
