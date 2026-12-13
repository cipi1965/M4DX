/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Unreal Engine 4.25's async translucency lighting volume (TLV) clear, as Hellblade runs it with AMD adapter ids:
 * the COMPUTE queue clears the TLV 3D textures (RGBA16F, UAV, RWTexture3D) and signals a fence; the DIRECT queue waits
 * on it, then injects into the volumes with layered draws (VS + a GS that only routes each triangle to a slice:
 * WriteToSliceMainVS/GS, which M4DX_GS_PASSTHRU turns into a plain vertex pipeline) and signals a fence the next
 * frame's clear waits on. The volumes are persistent (UE4's pooled render targets). Every frame, no CPU wait between
 * frames; even frames call the Wait before the matching Signal (the GPU wait is unpromised when encoded), odd frames
 * after it. Shaders are SM 5.0 DXBC compiled at run time with reflection stripped, as UE4 ships them.
 * Frame k: COMPUTE clears volumes 0..V-1 to k (volume 0 with ClearUnorderedAccessViewFloat, the others with a
 * dispatch); DIRECT adds 1 to every texel of every volume (additive blend), then copies slice 37 of each volume into
 * a readback ring. Expected: every copied texel = k + 1.
 * pool: the fences come from a pool as UE4's FD3D12FenceCorePool hands them out: per frame a "begin" fence the DIRECT
 * queue signals before the clear and an "end" fence the COMPUTE queue signals after it, each taken from the pool and
 * given back with its last value; a pooled fence is reused once GetCompletedValue reaches that value, with higher
 * values, and by whichever queue the new use has it signalled on (so one ID3D12Fence is signalled by both queues).
 * heavy: 128^3 volumes, cleared and drawn into 4 times a frame (expected k + 4), so the GPU waits are pending.
 * ordered: every frame calls each Signal before its Wait (UE4's RHI checks the write is enqueued before a cross-queue
 * wait), so with pool the only multi-queue fences are the pool's reused ones (M4DX_GPU_EVENT_HANDOFF).
 * Usage: tlvasynctest.exe [frames] [pool] [heavy] [ordered]
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

typedef HRESULT(WINAPI *D3DCompileFn)(const void *, SIZE_T, const char *, const void *, void *, const char *, const char *, UINT, UINT,
                                       ID3DBlob **, ID3DBlob **);
typedef HRESULT(WINAPI *D3DStripShaderFn)(const void *, SIZE_T, UINT, ID3DBlob **);

static const char *kSrc = R"(
cbuffer K : register(b0) { float value; };
RWTexture3D<float4> vol : register(u0);
[numthreads(4, 4, 4)] void CSClear(uint3 id : SV_DispatchThreadID) { vol[id] = float4(value, value, value, value); }
struct V { float4 pos : SV_Position; uint slice : TEXCOORD0; };
V VSMain(uint vid : SV_VertexID, uint iid : SV_InstanceID)
{
    V o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * 2.0 - 1.0, 0.0, 1.0);
    o.slice = iid;
    return o;
}
struct G { float4 pos : SV_Position; uint layer : SV_RenderTargetArrayIndex; };
[maxvertexcount(3)] void GSMain(triangle V i[3], inout TriangleStream<G> s)
{
    for (int k = 0; k < 3; k++) { G o; o.pos = i[k].pos; o.layer = i[k].slice; s.Append(o); }
}
float4 PSMain(G i) : SV_Target0 { return float4(1.0, 1.0, 1.0, 1.0); }
)";

static std::vector<char> compile(const char *entry, const char *target)
{
    static D3DCompileFn comp;
    static D3DStripShaderFn strip;
    if (!comp) {
        HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
        comp = m ? (D3DCompileFn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
        strip = m ? (D3DStripShaderFn)(void *)GetProcAddress(m, "D3DStripShader") : nullptr;
    }
    std::vector<char> out;
    ID3DBlob *code = nullptr, *err = nullptr, *stripped = nullptr;
    if (!comp || !strip || FAILED(comp(kSrc, std::strlen(kSrc), "tlvasync.hlsl", nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("D3DCompile(%s) failed: %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        return out;
    }
    if (FAILED(strip(code->GetBufferPointer(), code->GetBufferSize(), 3, &stripped))) return out;
    const char *p = (const char *)stripped->GetBufferPointer();
    out.assign(p, p + stripped->GetBufferSize());
    return out;
}

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

static float half_to_float(uint16_t h)
{
    uint32_t s = (h >> 15) & 1, e = (h >> 10) & 31, m = h & 1023;
    float f = e == 0 ? m / 1024.0f / 16384.0f : (1.0f + m / 1024.0f) * (float)(1u << e) / 32768.0f;
    return s ? -f : f;
}

int main(int argc, char **argv)
{
    const UINT N = argc > 1 ? (UINT)std::atoi(argv[1]) : 32;
    const bool pool = argc > 2 && !std::strcmp(argv[2], "pool");  /* [frames] [pool] [heavy] */
    /* heavy: 128^3 volumes, each cleared and drawn into 4 times a frame, so the Waits are pending on the GPU. */
    bool heavy = false, ordered = false;
    for (int a = 2; a < argc; a++) {
        heavy |= !std::strcmp(argv[a], "heavy");
        ordered |= !std::strcmp(argv[a], "ordered");
    }
    const UINT V = 4, S = heavy ? 128 : 64, SLICE = 37, R = heavy ? 4 : 1;
    if (N < 2 || N > 2000) { std::printf("FAIL: frames must be 2..2000\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    ID3D12CommandQueue *qd, *qc;
    D3D12_COMMAND_QUEUE_DESC qdd = {}; qdd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qdd, __uuidof(ID3D12CommandQueue), (void **)&qd));
    D3D12_COMMAND_QUEUE_DESC qcd = {}; qcd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    CHECK(dev->CreateCommandQueue(&qcd, __uuidof(ID3D12CommandQueue), (void **)&qc));

    auto cs = compile("CSClear", "cs_5_0"), vs = compile("VSMain", "vs_5_0"), gs = compile("GSMain", "gs_5_0"), ps = compile("PSMain", "ps_5_0");
    if (cs.empty() || vs.empty() || gs.empty() || ps.empty()) { std::printf("FAIL: shader compile\n"); return 1; }

    /* Root signature: b0 constant, a one-UAV table (CS); nothing for the draws. */
    D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
    D3D12_ROOT_PARAMETER params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[1].DescriptorTable = { 1, &range };
    D3D12_ROOT_SIGNATURE_DESC rsd = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {}; cd.pRootSignature = rs; cd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pclear; CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&pclear));
    D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
    gd.pRootSignature = rs;
    gd.VS = { vs.data(), vs.size() }; gd.GS = { gs.data(), gs.size() }; gd.PS = { ps.data(), ps.size() };
    gd.BlendState.RenderTarget[0] = { TRUE, FALSE, D3D12_BLEND_ONE, D3D12_BLEND_ONE, D3D12_BLEND_OP_ADD, D3D12_BLEND_ONE, D3D12_BLEND_ONE,
                                      D3D12_BLEND_OP_ADD, D3D12_LOGIC_OP_NOOP, D3D12_COLOR_WRITE_ENABLE_ALL };
    gd.SampleMask = ~0u;
    gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE; gd.RasterizerState.DepthClipEnable = TRUE;
    gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    gd.NumRenderTargets = 1; gd.RTVFormats[0] = DXGI_FORMAT_R16G16B16A16_FLOAT;
    gd.SampleDesc.Count = 1;
    ID3D12PipelineState *pdraw; CHECK(dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)&pdraw));

    /* The volumes: RENDER_TARGET | UNORDERED_ACCESS 3D textures, in UAV state between frames. */
    std::vector<ID3D12Resource *> vol(V);
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D; td.Width = S; td.Height = S; td.DepthOrArraySize = S;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R16G16B16A16_FLOAT; td.SampleDesc.Count = 1;
    td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    for (UINT i = 0; i < V; i++)
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&vol[i]));
    const UINT64 slice_bytes = S * S * 8; /* row pitch 512 */
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = N * V * slice_bytes; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *readback; CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&readback));

    /* Descriptors: a shader-visible heap with each volume's UAV, a CPU heap (ClearUnorderedAccessViewFloat), RTVs. */
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, V, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
    ID3D12DescriptorHeap *gpuheap, *cpuheap, *rtvheap;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&gpuheap));
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_NONE;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&cpuheap));
    D3D12_DESCRIPTOR_HEAP_DESC rhd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, V, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtvheap));
    for (UINT i = 0; i < V; i++) {
        D3D12_UNORDERED_ACCESS_VIEW_DESC ud = {}; ud.Format = DXGI_FORMAT_R16G16B16A16_FLOAT; ud.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
        ud.Texture3D.WSize = S;
        D3D12_CPU_DESCRIPTOR_HANDLE g = gpuheap->GetCPUDescriptorHandleForHeapStart(), c = cpuheap->GetCPUDescriptorHandleForHeapStart();
        g.ptr += i * inc; c.ptr += i * inc;
        dev->CreateUnorderedAccessView(vol[i], nullptr, &ud, g);
        dev->CreateUnorderedAccessView(vol[i], nullptr, &ud, c);
        D3D12_RENDER_TARGET_VIEW_DESC rd = {}; rd.Format = DXGI_FORMAT_R16G16B16A16_FLOAT; rd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE3D;
        rd.Texture3D.WSize = S;
        D3D12_CPU_DESCRIPTOR_HANDLE r = rtvheap->GetCPUDescriptorHandleForHeapStart(); r.ptr += i * rinc;
        dev->CreateRenderTargetView(vol[i], &rd, r);
    }

    ID3D12Fence *fc, *fg;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fc));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fg));
    /* Two allocator/list pairs per queue, reused every other frame: a pair's reuse waits on the CPU for its frame. */
    ID3D12CommandAllocator *ca[2], *ga[2];
    ID3D12GraphicsCommandList *cl[2], *gl[2];
    for (int i = 0; i < 2; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE, __uuidof(ID3D12CommandAllocator), (void **)&ca[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, ca[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&cl[i]));
        CHECK(cl[i]->Close());
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&ga[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, ga[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&gl[i]));
        CHECK(gl[i]->Close());
    }
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(qd->Signal(fg, 1));
    struct Core { ID3D12Fence *f; UINT64 value, avail_at; };
    std::vector<Core> cores;
    UINT reused = 0;
    auto obtain = [&]() -> size_t {
        for (size_t i = 0; i < cores.size(); i++)
            if (cores[i].avail_at != ~0ull && cores[i].f->GetCompletedValue() >= cores[i].avail_at) {
                cores[i].avail_at = ~0ull;
                reused++;
                return i;
            }
        Core c = { nullptr, 0, ~0ull };
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&c.f);
        cores.push_back(c);
        return cores.size() - 1;
    };

    for (UINT k = 1; k <= N; k++) {
        int p = k & 1;
        if (k > 2 && fg->GetCompletedValue() < k - 1) { /* frame k - 2's lists (same pair) are done */
            CHECK(fg->SetEventOnCompletion(k - 1, ev));
            WaitForSingleObject(ev, 20000);
        }
        /* COMPUTE: clear every volume to k. */
        CHECK(ca[p]->Reset());
        ID3D12GraphicsCommandList *c = cl[p];
        CHECK(c->Reset(ca[p], nullptr));
        c->SetDescriptorHeaps(1, &gpuheap);
        c->SetComputeRootSignature(rs);
        float val = (float)k;
        {
            D3D12_GPU_DESCRIPTOR_HANDLE g = gpuheap->GetGPUDescriptorHandleForHeapStart();
            D3D12_CPU_DESCRIPTOR_HANDLE h = cpuheap->GetCPUDescriptorHandleForHeapStart();
            const float v4[4] = { val, val, val, val };
            for (UINT r = 0; r < R; r++)
                c->ClearUnorderedAccessViewFloat(g, h, vol[0], v4, 0, nullptr);
        }
        c->SetPipelineState(pclear);
        UINT bits; std::memcpy(&bits, &val, 4);
        c->SetComputeRoot32BitConstant(0, bits, 0);
        for (UINT i = 1; i < V; i++) {
            D3D12_GPU_DESCRIPTOR_HANDLE g = gpuheap->GetGPUDescriptorHandleForHeapStart(); g.ptr += i * inc;
            c->SetComputeRootDescriptorTable(1, g);
            for (UINT r = 0; r < R; r++)
                c->Dispatch(S / 4, S / 4, S / 4);
        }
        D3D12_RESOURCE_BARRIER ub = {}; ub.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        c->ResourceBarrier(1, &ub);
        CHECK(c->Close());

        /* DIRECT: +1 into every texel (one instance per slice), then slice SLICE of each volume to the readback ring. */
        CHECK(ga[p]->Reset());
        ID3D12GraphicsCommandList *g = gl[p];
        CHECK(g->Reset(ga[p], pdraw));
        g->SetGraphicsRootSignature(rs);
        D3D12_VIEWPORT vp = { 0, 0, (float)S, (float)S, 0, 1 };
        D3D12_RECT sc = { 0, 0, (LONG)S, (LONG)S };
        g->RSSetViewports(1, &vp);
        g->RSSetScissorRects(1, &sc);
        g->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        for (UINT i = 0; i < V; i++) {
            transition(g, vol[i], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_RENDER_TARGET);
            D3D12_CPU_DESCRIPTOR_HANDLE r = rtvheap->GetCPUDescriptorHandleForHeapStart(); r.ptr += i * rinc;
            g->OMSetRenderTargets(1, &r, FALSE, nullptr);
            for (UINT r = 0; r < R; r++)
                g->DrawInstanced(3, S, 0, 0);
            transition(g, vol[i], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION dst = {}, src = {};
            dst.pResource = readback; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint.Offset = ((k - 1) * V + i) * slice_bytes;
            dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R16G16B16A16_FLOAT, S, S, 1, S * 8 };
            src.pResource = vol[i]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = 0;
            D3D12_BOX box = { 0, 0, SLICE, S, S, SLICE + 1 };
            g->CopyTextureRegion(&dst, 0, 0, 0, &src, &box);
            transition(g, vol[i], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        }
        CHECK(g->Close());

        ID3D12CommandList *cls[] = { c }, *gls[] = { g };
        if (pool) {
            size_t b = obtain(), e = obtain();
            ID3D12Fence *fb = cores[b].f, *fe = cores[e].f;
            UINT64 vb = ++cores[b].value, ve = ++cores[e].value;
            if (k % 2 == 0 && !ordered) { /* each Wait called before its Signal */
                CHECK(qc->Wait(fb, vb));
                CHECK(qd->Signal(fb, vb));
                CHECK(qd->Wait(fe, ve));
                qc->ExecuteCommandLists(1, cls);
                CHECK(qc->Signal(fe, ve));
            } else {
                CHECK(qd->Signal(fb, vb));
                CHECK(qc->Wait(fb, vb));
                qc->ExecuteCommandLists(1, cls);
                CHECK(qc->Signal(fe, ve));
                CHECK(qd->Wait(fe, ve));
            }
            qd->ExecuteCommandLists(1, gls);
            CHECK(qd->Signal(fg, k + 1));
            cores[b].avail_at = vb;
            cores[e].avail_at = ve;
        } else if (k % 2 == 0 && !ordered) {
            /* Waits called before the matching Signals. */
            CHECK(qd->Wait(fc, k));
            CHECK(qc->Wait(fg, k));
            qc->ExecuteCommandLists(1, cls);
            CHECK(qc->Signal(fc, k));
            qd->ExecuteCommandLists(1, gls);
            CHECK(qd->Signal(fg, k + 1));
        } else {
            CHECK(qc->Wait(fg, k));
            qc->ExecuteCommandLists(1, cls);
            CHECK(qc->Signal(fc, k));
            CHECK(qd->Wait(fc, k));
            qd->ExecuteCommandLists(1, gls);
            CHECK(qd->Signal(fg, k + 1));
        }
    }
    CHECK(fg->SetEventOnCompletion(N + 1, ev));
    if (WaitForSingleObject(ev, 30000) != WAIT_OBJECT_0) { std::printf("FAIL: GPU timeout\n"); return 1; }

    uint16_t *m; CHECK(readback->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    for (UINT k = 1; k <= N; k++)
        for (UINT i = 0; i < V; i++) {
            const uint16_t *s = m + ((k - 1) * V + i) * slice_bytes / 2;
            UINT wrong = 0; float first = 0;
            for (UINT t = 0; t < S * S * 4; t++)
                if (half_to_float(s[t]) != (float)(k + R)) { if (!wrong) first = half_to_float(s[t]); wrong++; }
            if (wrong) {
                if (bad < 16) std::printf("  frame %u volume %u: %u of %u values wrong (first %g, expected %u)\n", k, i, wrong, S * S * 4, first, k + R);
                bad++;
            }
        }
    readback->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u volume slices)\n", bad, N * V); return 1; }
    std::printf("PASS: %u frames x %u volumes\n", N, V);
    if (pool) std::printf("  (pooled fences: %zu created, %u reuses)\n", cores.size(), reused);
    return 0;
}
