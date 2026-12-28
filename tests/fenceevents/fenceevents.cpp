/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Fence-event stress test: many SetEventOnCompletion calls from many threads on many fences, checking
 * that every event fires and that none fires before its fence value is reached.
 *
 * Each round r, every fence f gets, on queue f % QUEUES, Wait(gate, r) then Signal(f, r): the GPU
 * can't reach r until the CPU signals the gate. Then:
 *   1. the worker threads register their events: values already reached (must be set when the call
 *      returns), r (twice for the same fence, at least: duplicates must all fire) and r + 1 (must
 *      stay unset through this round and fire in the next);
 *   2. the main thread checks that no event for a value >= r is set yet, then signals the gate;
 *   3. each worker waits (5 s timeout) for its events with values <= r and, when one is set, checks
 *      that its fence has reached the value; events for r + 1 must still be unset (the next gate
 *      opens only after every worker has checked).
 * Each round also releases a fence with an event pending (the event fires: the fence goes to
 * UINT64_MAX when its last reference goes) and blocks once with a NULL event.
 * Then rewinds: an event is set when its value is reached, also if the app takes the fence back at once.
 * Prints the mean cost of a pending SetEventOnCompletion call and the gate-to-event latency, to
 * compare M4DX_FENCE_THREAD_PER_WAIT=1 (a thread per wait) with the default (one event thread).
 * Usage: fenceevents.exe [rounds [threads]]   (defaults 200, 8; exit code 0 = pass)
 */
#include <windows.h>
#include <d3d12.h>
#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <thread>
#include <vector>

static int THREADS = 8;
static constexpr int FENCES = 16, QUEUES = 3, PER_ROUND = 12;

static std::atomic<int> g_failures{ 0 };
#define FAILF(...) do { if (g_failures++ < 20) std::printf("FAIL: " __VA_ARGS__); } while (0)

static double now_us()
{
    static LARGE_INTEGER f = [] { LARGE_INTEGER x; QueryPerformanceFrequency(&x); return x; }();
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e6 / (double)f.QuadPart;
}

struct Barrier {
    std::mutex m;
    std::condition_variable cv;
    int n, waiting = 0;
    unsigned gen = 0;
    explicit Barrier(int count) : n(count) {}
    void wait()
    {
        std::unique_lock<std::mutex> l(m);
        unsigned g = gen;
        if (++waiting == n) {
            waiting = 0;
            gen++;
            cv.notify_all();
        } else {
            cv.wait(l, [&] { return gen != g; });
        }
    }
};

struct Entry {
    int fence;
    UINT64 value;
    HANDLE event;
};

struct Shared {
    ID3D12Fence *fences[FENCES];
    Barrier barrier;
    explicit Shared(int threads) : barrier(threads + 1) {}
    int rounds = 0, round = 0;
    double gate_time = 0;
    std::mutex stats_lock;
    double call_us = 0;
    long calls = 0;
    std::vector<double> latency_us;
};

static bool is_set(HANDLE e) { return WaitForSingleObject(e, 0) == WAIT_OBJECT_0; }

static void worker(Shared *s, int id)
{
    unsigned rng = 12345u + 7919u * (unsigned)id;
    auto rnd = [&] { rng = rng * 1103515245u + 12345u; return (rng >> 8) & 0xffffff; };
    std::vector<Entry> next; /* registered for r + 1 in the previous round */
    double call_us = 0;
    long calls = 0;
    for (int r = 1; r <= s->rounds; r++) {
        s->barrier.wait(); /* A: the round's GPU signals are queued behind the gate */
        std::vector<Entry> now = std::move(next), later;
        next.clear();
        for (int j = 0; j < PER_ROUND; j++) {
            int f = j == 1 ? now.empty() ? (int)(rnd() % FENCES) : now.back().fence : (int)(rnd() % FENCES);
            unsigned kind = rnd() % 4;
            UINT64 v = j <= 1 ? (UINT64)r : kind == 0 ? (UINT64)std::max(0, r - 1 - (int)(rnd() % 2)) : kind == 3 ? (UINT64)r + 1 : (UINT64)r;
            HANDLE e = CreateEventW(nullptr, TRUE, FALSE, nullptr);
            double t0 = now_us();
            s->fences[f]->SetEventOnCompletion(v, e);
            double dt = now_us() - t0;
            if (v < (UINT64)r) {
                if (!is_set(e))
                    FAILF("round %d: event for fence %d value %llu (reached) not set on return\n", r, f, (unsigned long long)v);
                CloseHandle(e);
                continue;
            }
            call_us += dt;
            calls++;
            (v == (UINT64)r ? now : later).push_back({ f, v, e });
        }
        s->barrier.wait(); /* B: registered; the main thread checks nothing fired, then opens the gate */
        s->barrier.wait(); /* C: gate signalled */
        double worst = 0;
        for (auto &en : now) {
            if (WaitForSingleObject(en.event, 5000) != WAIT_OBJECT_0) {
                FAILF("round %d: event for fence %d value %llu never set (completed %llu)\n", r, en.fence,
                      (unsigned long long)en.value, (unsigned long long)s->fences[en.fence]->GetCompletedValue());
            } else {
                worst = std::max(worst, now_us() - s->gate_time);
                UINT64 c = s->fences[en.fence]->GetCompletedValue();
                if (c < en.value)
                    FAILF("round %d: event for fence %d value %llu set early (completed %llu)\n", r, en.fence, (unsigned long long)en.value, (unsigned long long)c);
            }
            CloseHandle(en.event);
        }
        /* Nothing signals r + 1 before the next gate, which opens after D. */
        for (auto &en : later)
            if (is_set(en.event))
                FAILF("round %d: event for fence %d value %llu set early (completed %llu)\n", r, en.fence, (unsigned long long)en.value,
                      (unsigned long long)s->fences[en.fence]->GetCompletedValue());
        s->barrier.wait(); /* D */
        next = std::move(later);
        std::lock_guard<std::mutex> l(s->stats_lock);
        s->latency_us.push_back(worst);
    }
    for (auto &en : next) { /* the last round's r + 1 events: the final gate is signalled after the loop */
        if (WaitForSingleObject(en.event, 5000) != WAIT_OBJECT_0)
            FAILF("final: event for fence %d value %llu never set\n", en.fence, (unsigned long long)en.value);
        CloseHandle(en.event);
    }
    std::lock_guard<std::mutex> l(s->stats_lock);
    s->call_us += call_us;
    s->calls += calls;
}

/* SetEventOnCompletion(10), a queue Signal of 10, and a Signal of 0 from the CPU or the queue some 0 to 300 us later. The
 * fence reaches 10 before or after the 0: the event is due in both cases. */
static void rewinds(ID3D12Device *dev, ID3D12CommandQueue *queue)
{
    ID3D12Fence *f = nullptr;
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f);
    HANDLE e = CreateEventW(nullptr, FALSE, FALSE, nullptr), later = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    int lost = 0, n = 500; /* well below the ~1,990 live MTLSharedEvents at which Metal silently ignores queue waits */
    for (int i = 0; i < n && lost < 5; i++) {
        f->SetEventOnCompletion(10, e);
        queue->Signal(f, 10);
        for (double t = now_us() + (i * 7) % 300; now_us() < t;) {}
        if (i & 1)
            queue->Signal(f, 0);
        else
            f->Signal(0);
        if (WaitForSingleObject(e, 1000) != WAIT_OBJECT_0)
            lost++;
        /* The queue's 10 may land after the 0. */
        queue->Signal(f, 20);
        f->SetEventOnCompletion(20, nullptr);
        f->Signal(0);
        ResetEvent(e);
        /* What the fence had before isn't news for a new event. */
        f->SetEventOnCompletion(5, later);
        if (is_set(later)) {
            FAILF("rewind %d: an event for 5 set at 0\n", i);
            break;
        }
        f->Signal(5);
        if (WaitForSingleObject(later, 1000) != WAIT_OBJECT_0)
            FAILF("rewind %d: an event for 5 not set at 5\n", i);
        ResetEvent(later);
        f->Signal(0);
    }
    if (lost)
        FAILF("rewinds: %d event(s) never set although the fence reached their value\n", lost);
    f->Release();
    CloseHandle(e);
    CloseHandle(later);
}

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? std::atoi(argv[1]) : 200;
    if (argc > 2)
        THREADS = std::max(1, std::atoi(argv[2]));
    ID3D12Device *dev = nullptr;
    if (FAILED(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev))) {
        std::printf("FAIL: D3D12CreateDevice\n");
        return 1;
    }
    ID3D12CommandQueue *queues[QUEUES];
    for (int q = 0; q < QUEUES; q++) {
        D3D12_COMMAND_QUEUE_DESC qd = {};
        qd.Type = q == 2 ? D3D12_COMMAND_LIST_TYPE_COMPUTE : D3D12_COMMAND_LIST_TYPE_DIRECT;
        if (FAILED(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queues[q]))) {
            std::printf("FAIL: CreateCommandQueue\n");
            return 1;
        }
    }
    rewinds(dev, queues[0]);
    Shared s(THREADS);
    s.rounds = rounds;
    ID3D12Fence *gate = nullptr;
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&gate);
    for (auto &f : s.fences)
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f);
    std::vector<std::thread> threads;
    for (int i = 0; i < THREADS; i++)
        threads.emplace_back(worker, &s, i);

    for (int r = 1; r <= rounds; r++) {
        for (int f = 0; f < FENCES; f++) {
            queues[f % QUEUES]->Wait(gate, r);
            queues[f % QUEUES]->Signal(s.fences[f], r);
        }
        s.barrier.wait(); /* A */
        s.barrier.wait(); /* B */
        /* Nothing can have reached r: the GPU is behind the gate. */
        for (int f = 0; f < FENCES; f++)
            if (s.fences[f]->GetCompletedValue() >= (UINT64)r)
                FAILF("round %d: fence %d reached %d before the gate\n", r, f, r);
        /* A fence released with an event pending: the event fires. */
        ID3D12Fence *tmp = nullptr;
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&tmp);
        HANDLE e = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        tmp->SetEventOnCompletion(5, e);
        if (is_set(e))
            FAILF("round %d: event of an unsignalled fence set\n", r);
        tmp->Release();
        if (WaitForSingleObject(e, 5000) != WAIT_OBJECT_0)
            FAILF("round %d: event of a released fence never set\n", r);
        CloseHandle(e);
        s.gate_time = now_us();
        gate->Signal(r);
        s.barrier.wait(); /* C */
        s.fences[r % FENCES]->SetEventOnCompletion(r, nullptr); /* NULL event: blocks until reached */
        if (s.fences[r % FENCES]->GetCompletedValue() < (UINT64)r)
            FAILF("round %d: NULL-event wait returned early\n", r);
        for (int f = 0; f < FENCES; f++)
            s.fences[f]->SetEventOnCompletion(r, nullptr);
        s.barrier.wait(); /* D */
    }
    for (int f = 0; f < FENCES; f++) {
        queues[f % QUEUES]->Wait(gate, rounds + 1);
        queues[f % QUEUES]->Signal(s.fences[f], rounds + 1);
    }
    gate->Signal(rounds + 1);
    for (auto &t : threads)
        t.join();

    std::sort(s.latency_us.begin(), s.latency_us.end());
    double med = s.latency_us.empty() ? 0 : s.latency_us[s.latency_us.size() / 2];
    double p90 = s.latency_us.empty() ? 0 : s.latency_us[s.latency_us.size() * 9 / 10];
    std::printf("%d rounds, %d threads, %ld pending waits: SetEventOnCompletion %.1f us mean; gate->last event per thread-round median %.0f us, p90 %.0f us\n",
                rounds, THREADS, s.calls, s.calls ? s.call_us / s.calls : 0.0, med, p90);
    for (auto *f : s.fences)
        f->Release();
    gate->Release();
    for (auto *q : queues)
        q->Release();
    dev->Release();
    int fails = g_failures.load();
    std::printf("%s (%d failures)\n", fails ? "FAIL" : "PASS", fails);
    return fails ? 1 : 0;
}
