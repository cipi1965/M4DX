/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Render -> render dependencies through a texture (M4DX_RR_NARROW): pass A writes texture T in a slow pixel
 * shader (the value only at the end of a loop), T goes RENDER_TARGET -> NON_PIXEL_SHADER_RESOURCE |
 * PIXEL_SHADER_RESOURCE, and later passes read it. A draw whose vertex shader reads T must wait for A's
 * fragment work; one that reads T only in its pixel shader keeps the fragment wait, and its vertex work
 * (which reads an unrelated buffer) may start early. Each scenario is ONE ExecuteCommandLists call of ITER
 * iterations with a new value each, so a missing wait shows up as the previous iteration's value.
 *   N1  B reads T in the pixel shader only (vertex shader reads unrelated buffer U)
 *   N2  B reads T in the vertex shader
 *   N3  N1, then an unrelated pass C (vertex shader reads U), then N2's pass
 *   N4  N3 with every step in one command list (the others: every step its own list)
 *   N5  N2 with T read through a second SRV descriptor of the same texture
 *   N6  the reading pass is open (an unrelated draw into its target) when T's transition is recorded, then B
 *       reads T in the pixel shader into the same target (M4DX_PASS_KEEP keeps that pass open), one list
 *   N7  N6 with B reading T in the vertex shader
 * Timing races: a PASS with broken ordering is possible, a FAIL is a real bug.
 * Usage: rrnarrowtest.exe <dir with rrnarrow_*.dxil> [pixel loop iterations]
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
#include <cstdint>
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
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
    const UINT SLOW = argc > 2 ? (UINT)std::strtoul(argv[2], nullptr, 0) : 2000000;
    enum { VS_OTHER, VS_TEX, PS_SLOW, PS_TEX, PS_ATTR, PS_CONST, NSH };
    const char *names[NSH] = { "vs_other", "vs_tex", "ps_slow", "ps_tex", "ps_attr", "ps_const" };
    std::vector<char> sh[NSH];
    for (int i = 0; i < NSH; i++) {
        sh[i] = read_file(dir + "/rrnarrow_" + names[i] + ".dxil");
        if (sh[i].empty()) { std::printf("FAIL: cannot read rrnarrow_%s.dxil from %s\n", names[i], dir.c_str()); return 1; }
    }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    // b0: value, iters | t0 (root SRV) | table { t1 }
    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 2 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[2].DescriptorTable = { 1, &srv_range };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    auto gfx = [&](int vs, int ps, ID3D12PipelineState **out) -> HRESULT {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = rs;
        gd.VS = { sh[vs].data(), sh[vs].size() };
        gd.PS = { sh[ps].data(), sh[ps].size() };
        gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        gd.SampleMask = UINT_MAX;
        gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        gd.NumRenderTargets = 1;
        gd.RTVFormats[0] = DXGI_FORMAT_R32_UINT;
        gd.SampleDesc.Count = 1;
        return dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *p_slow, *p_pstex, *p_vstex, *p_const;
    CHECK(gfx(VS_OTHER, PS_SLOW, &p_slow));
    CHECK(gfx(VS_OTHER, PS_TEX, &p_pstex));
    CHECK(gfx(VS_TEX, PS_ATTR, &p_vstex));
    CHECK(gfx(VS_OTHER, PS_CONST, &p_const));

    const UINT ITER = 6, NS = 7, W = 4, PITCH = 256;
    // Render targets: T, then per scenario and iteration two outputs (pixel-shader read, vertex-shader read),
    // then one for the unrelated passes.
    const UINT RT_T = 0, RT_OUT = 1, RT_C = RT_OUT + NS * ITER * 2, NRT = RT_C + 1;
    std::vector<ID3D12Resource *> rt(NRT);
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = NRT;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    auto rtv = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * rinc; return h; };
    for (UINT i = 0; i < NRT; i++) {
        D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = W; td.DepthOrArraySize = 1;
        td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_UINT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        D3D12_CLEAR_VALUE cv = {}; cv.Format = DXGI_FORMAT_R32_UINT;
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, &cv, __uuidof(ID3D12Resource), (void **)&rt[i]));
        dev->CreateRenderTargetView(rt[i], nullptr, rtv(i));
    }
    // Shader-visible heap: 0 and 1, two SRVs of T.
    D3D12_DESCRIPTOR_HEAP_DESC shd = {}; shd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; shd.NumDescriptors = 2;
    shd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *srv_heap; CHECK(dev->CreateDescriptorHeap(&shd, __uuidof(ID3D12DescriptorHeap), (void **)&srv_heap));
    UINT sinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    auto scpu = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = srv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * sinc; return h; };
    auto sgpu = [&](UINT i) { D3D12_GPU_DESCRIPTOR_HANDLE h = srv_heap->GetGPUDescriptorHandleForHeapStart(); h.ptr += i * sinc; return h; };
    D3D12_SHADER_RESOURCE_VIEW_DESC sd = {};
    sd.Format = DXGI_FORMAT_R32_UINT; sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    sd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; sd.Texture2D.MipLevels = 1;
    dev->CreateShaderResourceView(rt[RT_T], &sd, scpu(0));
    dev->CreateShaderResourceView(rt[RT_T], &sd, scpu(1));

    ID3D12Resource *u = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, NRT * PITCH * W, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!u || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }
    { uint32_t *p; CHECK(u->Map(0, nullptr, (void **)&p)); std::memset(p, 0, 256); u->Unmap(0, nullptr); }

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
        return WaitForSingleObject(ev, 60000) == WAIT_OBJECT_0;
    };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)W, 0, 1 };
    D3D12_RECT sc = { 0, 0, (LONG)W, (LONG)W };
    ID3D12DescriptorHeap *hs[1] = { srv_heap };
    auto setup = [&](ID3D12GraphicsCommandList *l) {
        l->SetDescriptorHeaps(1, hs);
        l->SetGraphicsRootSignature(rs);
        l->SetGraphicsRootShaderResourceView(1, u->GetGPUVirtualAddress());
        l->SetGraphicsRootDescriptorTable(2, sgpu(0));
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    };
    auto draw = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *p, UINT target, UINT value, UINT iters) {
        D3D12_CPU_DESCRIPTOR_HANDLE h = rtv(target);
        l->OMSetRenderTargets(1, &h, FALSE, nullptr);
        l->SetPipelineState(p);
        UINT k[2] = { value, iters };
        l->SetGraphicsRoot32BitConstants(0, 2, k, 0);
        l->DrawInstanced(3, 1, 0, 0);
    };
    const D3D12_RESOURCE_STATES READ = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

    for (UINT s = 0; s < NS; s++) {
        bool one = s == 3 || s >= 5;
        ID3D12GraphicsCommandList *l = nullptr;
        auto step = [&]() { if (!l || !one) { l = L.next(); setup(l); } return l; };
        for (UINT k = 0; k < ITER; k++) {
            UINT value = 1000 * (s + 1) + 10 * k;
            UINT ps_out = RT_OUT + (s * ITER + k) * 2, vs_out = ps_out + 1;
            draw(step(), p_slow, RT_T, value, SLOW);
            if (s >= 5) {
                // The reader's pass opens first; the transition comes while it is open.
                UINT out = s == 5 ? ps_out : vs_out;
                draw(step(), p_const, out, 7, 0);
                transition(step(), rt[RT_T], D3D12_RESOURCE_STATE_RENDER_TARGET, READ);
                draw(step(), s == 5 ? p_pstex : p_vstex, out, 0, 0);
                transition(step(), rt[RT_T], READ, D3D12_RESOURCE_STATE_RENDER_TARGET);
                continue;
            }
            transition(step(), rt[RT_T], D3D12_RESOURCE_STATE_RENDER_TARGET, READ);
            if (s == 0 || s == 2 || s == 3)
                draw(step(), p_pstex, ps_out, 0, 0);
            if (s >= 2 && s <= 3)
                draw(step(), p_const, RT_C, 7, 0);
            if (s >= 1) {
                ID3D12GraphicsCommandList *c = step();
                if (s == 4) c->SetGraphicsRootDescriptorTable(2, sgpu(1));
                draw(c, p_vstex, vs_out, 0, 0);
                if (s == 4) c->SetGraphicsRootDescriptorTable(2, sgpu(0));
            }
            transition(step(), rt[RT_T], READ, D3D12_RESOURCE_STATE_RENDER_TARGET);
        }
        if (!submit()) { std::printf("FAIL: timeout in scenario N%u\n", s + 1); return 1; }
    }

    // Read back every output's texel (0, 0).
    ID3D12GraphicsCommandList *l = L.next();
    for (UINT i = RT_OUT; i < RT_C; i++) {
        transition(l, rt[i], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION dst = {}, src = {};
        dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dst.PlacedFootprint.Offset = (UINT64)i * PITCH * W;
        dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R32_UINT, W, W, 1, PITCH };
        src.pResource = rt[i]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = 0;
        l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    }
    if (!submit()) { std::printf("FAIL: timeout in readback\n"); return 1; }
    uint32_t *p; CHECK(rb->Map(0, nullptr, (void **)&p));
    int bad = 0;
    for (UINT s = 0; s < NS; s++)
        for (UINT k = 0; k < ITER; k++) {
            UINT want = 1000 * (s + 1) + 10 * k + 1;
            UINT ps_out = RT_OUT + (s * ITER + k) * 2, vs_out = ps_out + 1;
            bool ps = s == 0 || s == 2 || s == 3 || s == 5, vs = s >= 1 && s != 5;
            uint32_t got_ps = p[ps_out * PITCH * W / 4], got_vs = p[vs_out * PITCH * W / 4];
            if (ps && got_ps != want) { std::printf("N%u iteration %u: pixel-shader read %u, want %u\n", s + 1, k, got_ps, want); bad++; }
            if (vs && got_vs != want) { std::printf("N%u iteration %u: vertex-shader read %u, want %u\n", s + 1, k, got_vs, want); bad++; }
        }
    rb->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL: %d wrong reads\n", bad); return 1; }
    std::printf("PASS: %u scenarios x %u iterations\n", NS, ITER);
    return 0;
}
