/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Fence completion -> app wake-up latency microbench.
 *
 * Each iteration submits a slow one-thread dispatch (tests/sync CSWrite, ~1 ms) bracketed by two
 * timestamp queries, then Signal(fence, n), and waits for n in one of these modes:
 *   poll     GetCompletedValue() in a tight loop
 *   hzd      HZD's pattern (research/async_compute.md): up to 100 GetCompletedValue polls, then
 *            SetEventOnCompletion(n, event) + WaitForSingleObject
 *   event    SetEventOnCompletion(n, event) + WaitForSingleObject at once
 *   block    SetEventOnCompletion(n, NULL) (blocks inside the call)
 * The latency is the time from the end timestamp (converted to the QueryPerformanceCounter clock with
 * GetClockCalibration, taken right after each wait) to the moment the app saw the value. It includes
 * the end of the command buffer after the timestamp (the deferred ResolveQueryData copy) and the
 * shared-event signal; bench/fencelat.m measures the same span natively in Metal for reference.
 * Also prints the CPU cost of one GetCompletedValue (fence already reached).
 * FENCELAT_DUMP=1 prints each iteration's QPC "seen" time, to join with M4DX_FENCE_TRACE=1's log lines.
 * Modes are interleaved round-robin so drift and clock changes hit all of them alike.
 * Usage: fencelat.exe <dir with sync_write_cs.dxil> [iterations per mode (default 200)] [modes, e.g. poll,event]
 * Exit code 0 and "PASS" if every wait completed (it is a benchmark: no latency threshold).
 */
#include <windows.h>
#include <d3d12.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; bd.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static LARGE_INTEGER qpc()
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return t;
}

enum Mode { POLL, HZD, EVENT, BLOCK, MODES };
static const char *const NAMES[MODES] = { "poll", "hzd", "event", "block" };

struct Stats {
    std::vector<double> lat_us, polls;
    void print(const char *name) const
    {
        if (lat_us.empty())
            return;
        auto s = lat_us;
        std::sort(s.begin(), s.end());
        auto pct = [&](double q) { return s[std::min(s.size() - 1, (size_t)(q * (s.size() - 1) + 0.5))]; };
        double mp = 0;
        for (double p : polls) mp += p;
        std::printf("  %-6s n=%3zu  latency us: min %7.1f  p10 %7.1f  median %7.1f  p90 %7.1f  max %8.1f   polls/iter %.0f\n",
                    name, s.size(), s.front(), pct(0.1), pct(0.5), pct(0.9), s.back(), mp / (double)polls.size());
    }
};

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    int iters = argc > 2 ? std::atoi(argv[2]) : 200;
    bool on[MODES] = { true, true, true, true };
    if (argc > 3) {
        for (int m = 0; m < MODES; m++)
            on[m] = std::strstr(argv[3], NAMES[m]) != nullptr;
    }
    auto cs = read_file(dir + "/sync_write_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/sync_write_cs.dxil\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
    cd.pRootSignature = rs;
    cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pso));

    D3D12_QUERY_HEAP_DESC qhd = {}; qhd.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP; qhd.Count = 2;
    ID3D12QueryHeap *qh; CHECK(dev->CreateQueryHeap(&qhd, __uuidof(ID3D12QueryHeap), (void **)&qh));
    ID3D12Resource *uav = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *readback = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!uav || !readback) { std::printf("FAIL: buffer creation\n"); return 1; }
    UINT64 *ts; CHECK(readback->Map(0, nullptr, (void **)&ts));

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0);
    list->SetComputeRootSignature(rs);
    list->SetPipelineState(pso);
    list->SetComputeRoot32BitConstant(0, 1, 0);
    list->SetComputeRootUnorderedAccessView(1, uav->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, readback, 0);
    CHECK(list->Close());

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 freq = 0;
    CHECK(queue->GetTimestampFrequency(&freq));
    LARGE_INTEGER qf;
    QueryPerformanceFrequency(&qf);
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    const char *de = std::getenv("FENCELAT_DUMP"); /* per-iteration lines, to join with M4DX_FENCE_TRACE=1 */
    bool dump = de && *de == '1';

    /* The CPU cost of GetCompletedValue on a reached fence. */
    UINT64 n = 0;
    {
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++n));
        CHECK(fence->SetEventOnCompletion(n, nullptr));
        const int K = 20000;
        LARGE_INTEGER a = qpc();
        UINT64 sink = 0;
        for (int i = 0; i < K; i++) sink += fence->GetCompletedValue();
        LARGE_INTEGER b = qpc();
        std::printf("GetCompletedValue: %.3f us per call (%d calls, sink %llu)\n",
                    (double)(b.QuadPart - a.QuadPart) * 1e6 / (double)qf.QuadPart / K, K, (unsigned long long)(sink & 1));
        double gpu_ms = (double)(ts[1] - ts[0]) * 1e3 / (double)freq;
        std::printf("GPU job: %.3f ms (timestamp frequency %llu Hz, QPC %lld Hz)\n", gpu_ms, (unsigned long long)freq, (long long)qf.QuadPart);
    }

    Stats st[MODES];
    int bad = 0;
    for (int it = 0; it < iters + 3; it++) {
        for (int m = 0; m < MODES; m++) {
            if (!on[m])
                continue;
            ID3D12CommandList *lists[] = { list };
            queue->ExecuteCommandLists(1, lists);
            CHECK(queue->Signal(fence, ++n));
            double polls = 0;
            LARGE_INTEGER seen;
            switch (m) {
            case POLL:
                while (fence->GetCompletedValue() < n) polls++;
                seen = qpc();
                break;
            case HZD: {
                bool done = false;
                for (int i = 0; i < 100 && !(done = fence->GetCompletedValue() >= n); i++) {
                    polls++;
                    YieldProcessor();
                }
                if (!done) {
                    CHECK(fence->SetEventOnCompletion(n, ev));
                    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: event timeout\n"); bad++; }
                }
                seen = qpc();
                break;
            }
            case EVENT:
                CHECK(fence->SetEventOnCompletion(n, ev));
                if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: event timeout\n"); bad++; }
                seen = qpc();
                break;
            default:
                CHECK(fence->SetEventOnCompletion(n, nullptr));
                seen = qpc();
                break;
            }
            if (fence->GetCompletedValue() < n) { std::printf("FAIL: woke before the value was reached\n"); bad++; }
            UINT64 cal_gpu, cal_cpu;
            CHECK(queue->GetClockCalibration(&cal_gpu, &cal_cpu));
            UINT64 t1 = ts[1];
            double end_cpu = (double)cal_cpu - ((double)cal_gpu - (double)t1) * (double)qf.QuadPart / (double)freq;
            double lat = ((double)seen.QuadPart - end_cpu) * 1e6 / (double)qf.QuadPart;
            if (dump)
                std::printf("iter %s seen %lld lat %.1f\n", NAMES[m], (long long)seen.QuadPart, lat);
            if (it >= 3) { /* warm-up */
                st[m].lat_us.push_back(lat);
                st[m].polls.push_back(polls);
            }
        }
    }
    std::printf("GPU end timestamp -> app sees the fence value:\n");
    for (int m = 0; m < MODES; m++)
        st[m].print(NAMES[m]);
    readback->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL\n"); return 1; }
    std::printf("PASS\n");
    return 0;
}
