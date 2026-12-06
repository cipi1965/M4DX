/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Encoder-granular dependencies (M4DX_ENC_FENCE): a dispatch that consumes a render pass's output must see it,
 * with unrelated slow render passes before and after the producer, every step in its own command list and
 * all iterations of a scenario in ONE ExecuteCommandLists call (so the call is split into several command
 * buffers by M4DX_QUEUE_CHUNK and producer and consumer often sit in different ones). Each consumer reads
 * its input first thing; a missing or wrong wait makes it read the previous iteration's value.
 *   E1: producer pass writes texture T (RTV) | unrelated passes | T RENDER_TARGET -> NON_PIXEL_SHADER_RESOURCE |
 *       dispatch reads T (descriptor table) -> out
 *   E2: unrelated pass | producer pass whose pixel shader writes buffer U (UAV) | unrelated pass | UAV barrier U |
 *       dispatch reads U as a UAV -> out
 *   E3: as E2, then U UNORDERED_ACCESS -> NON_PIXEL_SHADER_RESOURCE | dispatch reads U (root SRV) -> out
 *   E4: pass reads buffer S (root SRV) at the END of a slow pixel shader | 2 unrelated passes |
 *       S PIXEL_SHADER_RESOURCE -> UNORDERED_ACCESS | dispatch overwrites S (write after read)
 *   E5: E4 with 10 unrelated passes (more than M4DX_ENC_FENCE_MAX: the queue-barrier fallback)
 * Timing races: a PASS with broken ordering is possible, a FAIL is a real bug.
 * Usage: encfencetest.exe <dir with encfence_*.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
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

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

static void uav_barrier(ID3D12GraphicsCommandList *l, ID3D12Resource *r)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    rb.UAV.pResource = r;
    l->ResourceBarrier(1, &rb);
}

struct Lists {
    ID3D12Device *dev;
    std::vector<ID3D12CommandAllocator *> allocs;
    std::vector<ID3D12GraphicsCommandList *> lists;
    size_t used = 0;
    ID3D12GraphicsCommandList *next()
    {
        if (used == lists.size()) {
            ID3D12CommandAllocator *a = nullptr; ID3D12GraphicsCommandList *l = nullptr;
            dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&a);
            dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l);
            l->Close();
            allocs.push_back(a); lists.push_back(l);
        }
        allocs[used]->Reset();
        lists[used]->Reset(allocs[used], nullptr);
        return lists[used++];
    }
};

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const char *names[] = { "vs", "ps_value", "ps_uav", "ps_heavy", "ps_readlate", "cs_readtex", "cs_readbuf", "cs_copyuav", "cs_write" };
    std::vector<char> sh[9];
    for (int i = 0; i < 9; i++) {
        sh[i] = read_file(dir + "/encfence_" + names[i] + ".dxil");
        if (sh[i].empty()) { std::printf("FAIL: cannot read encfence_%s.dxil from %s\n", names[i], dir.c_str()); return 1; }
    }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    // b0: value, iters | u0 | t0 | table { t1 } | u1
    D3D12_DESCRIPTOR_RANGE1 range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[5] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 2 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[3].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[3].DescriptorTable = { 1, &range };
    params[4].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[4].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 5, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    ID3D12PipelineState *cs[4];
    for (int i = 0; i < 4; i++) {
        D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
        cd.pRootSignature = rs;
        cd.CS = { sh[5 + i].data(), sh[5 + i].size() };
        CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&cs[i]));
    }
    ID3D12PipelineState *cs_readtex = cs[0], *cs_readbuf = cs[1], *cs_copyuav = cs[2], *cs_write = cs[3];
    auto gfx = [&](int ps, DXGI_FORMAT fmt, ID3D12PipelineState **out) -> HRESULT {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = rs;
        gd.VS = { sh[0].data(), sh[0].size() };
        gd.PS = { sh[ps].data(), sh[ps].size() };
        gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        gd.SampleMask = UINT_MAX;
        gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        gd.NumRenderTargets = 1;
        gd.RTVFormats[0] = fmt;
        gd.SampleDesc.Count = 1;
        return dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *ps_value, *ps_uav, *ps_heavy, *ps_readlate;
    CHECK(gfx(1, DXGI_FORMAT_R32_UINT, &ps_value));
    CHECK(gfx(2, DXGI_FORMAT_R32_UINT, &ps_uav));
    CHECK(gfx(3, DXGI_FORMAT_R8G8B8A8_UNORM, &ps_heavy));
    CHECK(gfx(4, DXGI_FORMAT_R32_UINT, &ps_readlate));

    const UINT ITER = 8, W = 1024, PITCH = 256, NRT = 2 + 2 * ITER;
    const UINT SLOW = 3000;
    const D3D12_RESOURCE_FLAGS UAV = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    // Render targets: [0] T (R32_UINT, E1), [1] dummy R32_UINT target, [2..] heavy RGBA8 targets, then the
    // per-iteration R32_UINT targets of E4 and E5.
    std::vector<ID3D12Resource *> rt(NRT + 2);
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = NRT + 2;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    auto rtv = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * rinc; return h; };
    for (UINT i = 0; i < NRT + 2; i++) {
        bool heavy = i == 2 || i == 3;
        D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = W; td.DepthOrArraySize = 1;
        td.MipLevels = 1; td.Format = heavy ? DXGI_FORMAT_R8G8B8A8_UNORM : DXGI_FORMAT_R32_UINT; td.SampleDesc.Count = 1;
        td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt[i]));
        dev->CreateRenderTargetView(rt[i], nullptr, rtv(i));
    }
    D3D12_DESCRIPTOR_HEAP_DESC shd = {}; shd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; shd.NumDescriptors = 1;
    shd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *srv_heap; CHECK(dev->CreateDescriptorHeap(&shd, __uuidof(ID3D12DescriptorHeap), (void **)&srv_heap));
    D3D12_SHADER_RESOURCE_VIEW_DESC sd = {};
    sd.Format = DXGI_FORMAT_R32_UINT; sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    sd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; sd.Texture2D.MipLevels = 1;
    dev->CreateShaderResourceView(rt[0], &sd, srv_heap->GetCPUDescriptorHandleForHeapStart());

    ID3D12Resource *u = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *s = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 4 * 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 4 * 256 + 2 * ITER * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!u || !s || !out || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    Lists L{dev};
    auto submit = [&]() -> bool {
        std::vector<ID3D12CommandList *> ls;
        for (size_t i = 0; i < L.used; i++) { L.lists[i]->Close(); ls.push_back(L.lists[i]); }
        queue->ExecuteCommandLists((UINT)ls.size(), ls.data());
        L.used = 0;
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 30000) == WAIT_OBJECT_0;
    };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)W, 0, 1 };
    D3D12_RECT sc = { 0, 0, (LONG)W, (LONG)W };
    // A full-screen draw with `pso` into target `t`; root args: value, iters, u0, t0.
    auto pass = [&](ID3D12PipelineState *pso, UINT t, UINT value, UINT iters, ID3D12Resource *uav, ID3D12Resource *srv) {
        auto *l = L.next();
        l->SetGraphicsRootSignature(rs);
        l->SetPipelineState(pso);
        UINT k[2] = { value, iters };
        l->SetGraphicsRoot32BitConstants(0, 2, k, 0);
        l->SetGraphicsRootUnorderedAccessView(1, (uav ? uav : out)->GetGPUVirtualAddress());
        l->SetGraphicsRootShaderResourceView(2, (srv ? srv : s)->GetGPUVirtualAddress());
        l->SetGraphicsRootUnorderedAccessView(4, out->GetGPUVirtualAddress());
        D3D12_CPU_DESCRIPTOR_HANDLE h = rtv(t);
        l->OMSetRenderTargets(1, &h, FALSE, nullptr);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        l->DrawInstanced(3, 1, 0, 0);
        return l;
    };
    auto heavy = [&](UINT n) { for (UINT i = 0; i < n; i++) pass(ps_heavy, 2 + (i & 1), 0, SLOW, nullptr, nullptr); };
    auto dispatch = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *pso, UINT value, ID3D12Resource *u0, ID3D12Resource *t0, ID3D12Resource *u1) {
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso);
        UINT k[2] = { value, 0 };
        l->SetComputeRoot32BitConstants(0, 2, k, 0);
        l->SetComputeRootUnorderedAccessView(1, u0->GetGPUVirtualAddress());
        l->SetComputeRootShaderResourceView(2, (t0 ? t0 : s)->GetGPUVirtualAddress());
        ID3D12DescriptorHeap *hs[1] = { srv_heap };
        l->SetDescriptorHeaps(1, hs);
        l->SetComputeRootDescriptorTable(3, srv_heap->GetGPUDescriptorHandleForHeapStart());
        l->SetComputeRootUnorderedAccessView(4, (u1 ? u1 : out)->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
    };
    const D3D12_RESOURCE_STATES RT = D3D12_RESOURCE_STATE_RENDER_TARGET, NPS = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        PS = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, UA = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
    // out: [0,ITER) E1, [64,..) E2, [128,..) E3 (word indices)
    // E1
    for (UINT k = 1; k <= ITER; k++) {
        heavy(1);
        pass(ps_value, 0, k * 10, SLOW, nullptr, nullptr);
        heavy(2);
        transition(L.next(), rt[0], RT, NPS);
        auto *l = L.next();
        dispatch(l, cs_readtex, k - 1, out, nullptr, nullptr);
        transition(l, rt[0], NPS, RT);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (E1)\n"); return 1; }
    // E2, E3
    for (UINT k = 1; k <= ITER; k++) {
        heavy(1);
        pass(ps_uav, 1, k * 10, SLOW, u, nullptr);
        heavy(1);
        uav_barrier(L.next(), u);
        dispatch(L.next(), cs_copyuav, 64 + k - 1, u, nullptr, out);
        heavy(1);
        pass(ps_uav, 1, k * 10 + 1, SLOW, u, nullptr);
        heavy(1);
        auto *l = L.next();
        transition(l, u, UA, NPS);
        l = L.next();
        dispatch(l, cs_readbuf, 128 + k - 1, out, u, nullptr);
        transition(l, u, NPS, UA);
    }
    if (!submit()) { std::printf("FAIL: GPU timeout (E2/E3)\n"); return 1; }
    // E4, E5: s = 10 first; iteration k reads k*10 at the end of a slow pass, then the dispatch writes (k+1)*10.
    for (UINT e = 0; e < 2; e++) {
        auto *l = L.next();
        dispatch(l, cs_write, 10, s, nullptr, nullptr);
        transition(l, s, UA, PS);
        for (UINT k = 1; k <= ITER; k++) {
            pass(ps_readlate, 4 + e * ITER + k - 1, 0, SLOW, nullptr, s);
            heavy(e ? 10 : 2);
            l = L.next();
            transition(l, s, PS, UA);
            l = L.next();
            dispatch(l, cs_write, (k + 1) * 10, s, nullptr, nullptr);
            transition(l, s, UA, PS);
        }
        l = L.next();
        transition(l, s, PS, UA);
        if (!submit()) { std::printf("FAIL: GPU timeout (E%u)\n", 4 + e); return 1; }
    }
    // Read back.
    {
        auto *l = L.next();
        transition(l, out, UA, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l->CopyBufferRegion(rb, 0, out, 0, 4 * 256);
        for (UINT i = 0; i < 2 * ITER; i++) {
            transition(l, rt[4 + i], RT, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
            src.pResource = rt[4 + i]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
            dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint = { 4 * 256 + i * PITCH, { DXGI_FORMAT_R32_UINT, 1, 1, 1, PITCH } };
            D3D12_BOX box = { 0, 0, 0, 1, 1, 1 };
            l->CopyTextureRegion(&dst, 0, 0, 0, &src, &box);
        }
        if (!submit()) { std::printf("FAIL: GPU timeout (readback)\n"); return 1; }
    }
    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    const uint32_t *o = (const uint32_t *)m;
    UINT bad = 0;
    const char *sn[5] = { "E1 RT->SRV dispatch", "E2 UAV barrier dispatch", "E3 UAV->SRV dispatch", "E4 write after read", "E5 write after read (fallback)" };
    for (UINT k = 1; k <= ITER; k++) {
        UINT got[5] = { o[k - 1], o[64 + k - 1], o[128 + k - 1], *(const uint32_t *)(m + 4 * 256 + (k - 1) * PITCH),
                        *(const uint32_t *)(m + 4 * 256 + (ITER + k - 1) * PITCH) };
        UINT want[5] = { k * 10, k * 10, k * 10 + 1, k * 10, k * 10 };
        for (int sidx = 0; sidx < 5; sidx++)
            if (got[sidx] != want[sidx]) { std::printf("  %s, iteration %u: %u, expected %u\n", sn[sidx], k, got[sidx], want[sidx]); bad++; }
    }
    rb->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u)\n", bad, 5 * ITER); return 1; }
    std::printf("PASS\n");
    return 0;
}
