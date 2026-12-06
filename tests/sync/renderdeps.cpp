/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Render work after dispatches (M4DX_RENDER_DEPS): a draw that reads what a dispatch wrote must wait for it,
 * through every kind of binding, while draws that don't touch it may run alongside. Each dispatch writes its
 * value (or reads its input) only at the end of a slow loop; each draw reads (or writes) first thing, so a
 * missing wait shows up as the previous iteration's value. Every step is its own command list and all
 * iterations of a scenario go in ONE ExecuteCommandLists call (split into several command buffers by
 * M4DX_QUEUE_CHUNK).
 *   R1  dispatch writes A | A UAV -> PIXEL_SHADER_RESOURCE | a draw reads unrelated buffer B (root SRV), which
 *       may run alongside the dispatch | a draw reads A (root SRV, pixel shader)
 *   R2  A read by the vertex shader (root SRV, NON_PIXEL_SHADER_RESOURCE)
 *   R3  A read as a root CBV (VERTEX_AND_CONSTANT_BUFFER)
 *   R4  A read as a vertex buffer
 *   R5  A read as an index buffer (a fast dispatch zeroes it first: degenerate triangle)
 *   R6  A read as ExecuteIndirect draw arguments (zero instances first)
 *   R7  texture written through a UAV descriptor table, read through an SRV descriptor table
 *   R8  write after read: the dispatch reads texture T (SRV table) at its end, then T NON_PIXEL_SHADER_RESOURCE
 *       -> RENDER_TARGET and a draw overwrites it: the dispatch must still read the old value
 *   R9  aliasing: the dispatch writes placed buffer A, the draw reads placed buffer B at the same memory
 *   R10 R1 with ten unrelated passes (more than one chunk of encoders) between the barrier and the draw
 * Timing races: a PASS with broken ordering is possible, a FAIL is a real bug.
 * Usage: renderdepstest.exe <dir with renderdeps_*.dxil> [dispatch loop iterations]
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstdlib>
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

static D3D12_RESOURCE_DESC buffer_desc(UINT64 size, D3D12_RESOURCE_FLAGS flags)
{
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; bd.Flags = flags;
    return bd;
}

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = buffer_desc(size, flags);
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
    const UINT SLOW = argc > 2 ? (UINT)std::strtoul(argv[2], nullptr, 0) : 2000000;
    enum { VS_FULL, VS_ATTR, VS_SRV, PS_CONST, PS_ATTR, PS_CBV, PS_SRV, PS_TEX, PS_HEAVY, CS_STORE4, CS_TEX, CS_LATEREAD, NSH };
    const char *names[NSH] = { "vs_full", "vs_attr", "vs_srv", "ps_const", "ps_attr", "ps_cbv", "ps_srv", "ps_tex", "ps_heavy", "cs_store4", "cs_tex", "cs_lateread" };
    std::vector<char> sh[NSH];
    for (int i = 0; i < NSH; i++) {
        sh[i] = read_file(dir + "/renderdeps_" + names[i] + ".dxil");
        if (sh[i].empty()) { std::printf("FAIL: cannot read renderdeps_%s.dxil from %s\n", names[i], dir.c_str()); return 1; }
    }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    // b0: value, iters, pad, pad, w.xyzw | u0 | t0 | b1 | table { t1 } | table { u1 }
    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_DESCRIPTOR_RANGE1 uav_range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[6] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 8 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[3].ParameterType = D3D12_ROOT_PARAMETER_TYPE_CBV;
    params[3].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[4].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[4].DescriptorTable = { 1, &srv_range };
    params[5].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[5].DescriptorTable = { 1, &uav_range };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 6, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    ID3D12PipelineState *cs[3];
    for (int i = 0; i < 3; i++) {
        D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
        cd.pRootSignature = rs;
        cd.CS = { sh[CS_STORE4 + i].data(), sh[CS_STORE4 + i].size() };
        CHECK(dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)&cs[i]));
    }
    ID3D12PipelineState *cs_store4 = cs[0], *cs_tex = cs[1], *cs_lateread = cs[2];
    D3D12_INPUT_ELEMENT_DESC attr = { "VALUE", 0, DXGI_FORMAT_R32_UINT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 };
    auto gfx = [&](int vs, int ps, ID3D12PipelineState **out) -> HRESULT {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = rs;
        gd.VS = { sh[vs].data(), sh[vs].size() };
        gd.PS = { sh[ps].data(), sh[ps].size() };
        if (vs == VS_ATTR) gd.InputLayout = { &attr, 1 };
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
    ID3D12PipelineState *p_const, *p_srv, *p_vssrv, *p_cbv, *p_attr, *p_tex, *p_heavy;
    CHECK(gfx(VS_FULL, PS_CONST, &p_const));
    CHECK(gfx(VS_FULL, PS_SRV, &p_srv));
    CHECK(gfx(VS_SRV, PS_ATTR, &p_vssrv));
    CHECK(gfx(VS_FULL, PS_CBV, &p_cbv));
    CHECK(gfx(VS_ATTR, PS_ATTR, &p_attr));
    CHECK(gfx(VS_FULL, PS_TEX, &p_tex));
    CHECK(gfx(VS_FULL, PS_HEAVY, &p_heavy));

    D3D12_INDIRECT_ARGUMENT_DESC iad = {}; iad.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
    D3D12_COMMAND_SIGNATURE_DESC csd = { 16, 1, &iad, 0 };
    ID3D12CommandSignature *draw_sig; CHECK(dev->CreateCommandSignature(&csd, nullptr, __uuidof(ID3D12CommandSignature), (void **)&draw_sig));

    const UINT ITER = 6, NS = 10, W = 64, PITCH = 256;
    // Render targets: [s * ITER + k - 1] per scenario and iteration, then ITER for R1's unrelated draws, one
    // scratch target, then T8 (R8's texture, also an SRV).
    const UINT RT_FREE = NS * ITER, RT_SCRATCH = RT_FREE + ITER, RT_T8 = RT_SCRATCH + 1, NRT = RT_T8 + 1;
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
    ID3D12Resource *t7;
    {
        D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = W; td.DepthOrArraySize = 1;
        td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_UINT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&t7));
    }
    // Shader-visible heap: 0 T7 SRV, 1 T7 UAV, 2 T8 SRV.
    D3D12_DESCRIPTOR_HEAP_DESC shd = {}; shd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; shd.NumDescriptors = 3;
    shd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *srv_heap; CHECK(dev->CreateDescriptorHeap(&shd, __uuidof(ID3D12DescriptorHeap), (void **)&srv_heap));
    UINT sinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    auto scpu = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = srv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * sinc; return h; };
    auto sgpu = [&](UINT i) { D3D12_GPU_DESCRIPTOR_HANDLE h = srv_heap->GetGPUDescriptorHandleForHeapStart(); h.ptr += i * sinc; return h; };
    D3D12_SHADER_RESOURCE_VIEW_DESC sd = {};
    sd.Format = DXGI_FORMAT_R32_UINT; sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    sd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; sd.Texture2D.MipLevels = 1;
    dev->CreateShaderResourceView(t7, &sd, scpu(0));
    D3D12_UNORDERED_ACCESS_VIEW_DESC ud = {}; ud.Format = DXGI_FORMAT_R32_UINT; ud.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    dev->CreateUnorderedAccessView(t7, nullptr, &ud, scpu(1));
    dev->CreateShaderResourceView(rt[RT_T8], &sd, scpu(2));

    const D3D12_RESOURCE_FLAGS UAVF = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    // A[s]: the buffer each scenario's dispatch writes (R7/R8 use textures, R9 the placed pair).
    ID3D12Resource *a[NS] = {};
    for (UINT i = 0; i < NS; i++)
        if (!(a[i] = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAVF, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))) { std::printf("FAIL: buffer\n"); return 1; }
    ID3D12Resource *b = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAVF, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 256 + NRT * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!b || !out || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }
    { uint32_t *p; CHECK(b->Map(0, nullptr, (void **)&p)); p[0] = 777; b->Unmap(0, nullptr); }
    // R9: two buffers placed at the same offset of one heap.
    ID3D12Heap *heap;
    {
        D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 65536; hd.Properties.Type = D3D12_HEAP_TYPE_DEFAULT; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
        CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
    }
    ID3D12Resource *a9, *b9;
    {
        D3D12_RESOURCE_DESC bd = buffer_desc(65536, UAVF);
        CHECK(dev->CreatePlacedResource(heap, 0, &bd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&a9));
        CHECK(dev->CreatePlacedResource(heap, 0, &bd, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, nullptr, __uuidof(ID3D12Resource), (void **)&b9));
    }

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
    // Root arguments for either kind: constants, u0, t0, b1, the SRV table at heap slot `t1`, the UAV table at 1.
    struct Args { UINT value = 0, iters = 0, w[4] = {}; D3D12_GPU_VIRTUAL_ADDRESS u0 = 0, t0 = 0, b1 = 0; UINT t1 = 0; };
    auto root = [&](ID3D12GraphicsCommandList *l, bool compute, const Args &g) {
        UINT k[8] = { g.value, g.iters, 0, 0, g.w[0], g.w[1], g.w[2], g.w[3] };
        D3D12_GPU_VIRTUAL_ADDRESS u0 = g.u0 ? g.u0 : out->GetGPUVirtualAddress(), t0 = g.t0 ? g.t0 : b->GetGPUVirtualAddress(),
                                  b1 = g.b1 ? g.b1 : b->GetGPUVirtualAddress();
        l->SetDescriptorHeaps(1, hs);
        if (compute) {
            l->SetComputeRootSignature(rs);
            l->SetComputeRoot32BitConstants(0, 8, k, 0);
            l->SetComputeRootUnorderedAccessView(1, u0);
            l->SetComputeRootShaderResourceView(2, t0);
            l->SetComputeRootConstantBufferView(3, b1);
            l->SetComputeRootDescriptorTable(4, sgpu(g.t1));
            l->SetComputeRootDescriptorTable(5, sgpu(1));
        } else {
            l->SetGraphicsRootSignature(rs);
            l->SetGraphicsRoot32BitConstants(0, 8, k, 0);
            l->SetGraphicsRootUnorderedAccessView(1, u0);
            l->SetGraphicsRootShaderResourceView(2, t0);
            l->SetGraphicsRootConstantBufferView(3, b1);
            l->SetGraphicsRootDescriptorTable(4, sgpu(g.t1));
            l->SetGraphicsRootDescriptorTable(5, sgpu(1));
        }
    };
    auto dispatch = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *pso, const Args &g) {
        root(l, true, g);
        l->SetPipelineState(pso);
        l->Dispatch(1, 1, 1);
    };
    // A full-screen draw into target `t`; `draw` replaces DrawInstanced(3) when given.
    auto pass = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *pso, UINT t, const Args &g, void (*draw)(ID3D12GraphicsCommandList *, void *) = nullptr, void *ctx = nullptr) {
        root(l, false, g);
        l->SetPipelineState(pso);
        D3D12_CPU_DESCRIPTOR_HANDLE h = rtv(t);
        l->OMSetRenderTargets(1, &h, FALSE, nullptr);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        if (draw) draw(l, ctx); else l->DrawInstanced(3, 1, 0, 0);
    };
    const D3D12_RESOURCE_STATES UA = D3D12_RESOURCE_STATE_UNORDERED_ACCESS, PS = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        NPS = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, VCB = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
        IDX = D3D12_RESOURCE_STATE_INDEX_BUFFER, IND = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, RT = D3D12_RESOURCE_STATE_RENDER_TARGET;

    // Clear every target to 0; T8 becomes a shader resource.
    {
        auto *l = L.next();
        const UINT zero[4] = {};
        for (UINT i = 0; i < NRT; i++) l->ClearRenderTargetView(rtv(i), (const float *)zero, 0, nullptr);
        transition(l, rt[RT_T8], RT, NPS);
        if (!submit()) { std::printf("FAIL: GPU timeout (setup)\n"); return 1; }
    }
    auto val = [](UINT s, UINT k) { return 100 * (s + 1) + k; };
    auto rtof = [&](UINT s, UINT k) { return s * ITER + k - 1; };
    // A slow dispatch writing w into buffer r.
    auto slow_store = [&](ID3D12Resource *r, UINT w0, UINT w1, UINT w2, UINT w3) {
        Args g; g.iters = SLOW; g.value = w0; g.w[0] = w0; g.w[1] = w1; g.w[2] = w2; g.w[3] = w3; g.u0 = r->GetGPUVirtualAddress();
        dispatch(L.next(), cs_store4, g);
    };
    auto fast_store = [&](ID3D12Resource *r, UINT w0, UINT w1, UINT w2, UINT w3) {
        Args g; g.w[0] = w0; g.w[1] = w1; g.w[2] = w2; g.w[3] = w3; g.u0 = r->GetGPUVirtualAddress();
        auto *l = L.next();
        dispatch(l, cs_store4, g);
        uav_barrier(l, r);
    };
    const char *sn[NS] = { "R1 root SRV (PS)", "R2 root SRV (VS)", "R3 root CBV", "R4 vertex buffer", "R5 index buffer", "R6 indirect arguments",
                           "R7 texture tables", "R8 write after read", "R9 aliasing placed buffers", "R10 across chunks" };
    for (UINT s = 0; s < NS; s++) {
        for (UINT k = 1; k <= ITER; k++) {
            UINT v = val(s, k);
            ID3D12Resource *A = a[s];
            Args g;
            switch (s) {
            case 0: case 9:
                slow_store(A, v, 0, 0, 0);
                transition(L.next(), A, UA, PS);
                if (s == 0) pass(L.next(), p_srv, RT_FREE + k - 1, Args());  // reads B: needn't wait
                if (s == 9) for (UINT i = 0; i < 10; i++) { Args c; c.value = i; pass(L.next(), p_const, RT_SCRATCH, c); }
                g.t0 = A->GetGPUVirtualAddress();
                { auto *l = L.next(); pass(l, p_srv, rtof(s, k), g); transition(l, A, PS, UA); }
                break;
            case 1:
                slow_store(A, v, 0, 0, 0);
                transition(L.next(), A, UA, NPS);
                g.t0 = A->GetGPUVirtualAddress();
                { auto *l = L.next(); pass(l, p_vssrv, rtof(s, k), g); transition(l, A, NPS, UA); }
                break;
            case 2:
                slow_store(A, v, 0, 0, 0);
                transition(L.next(), A, UA, VCB);
                g.b1 = A->GetGPUVirtualAddress();
                { auto *l = L.next(); pass(l, p_cbv, rtof(s, k), g); transition(l, A, VCB, UA); }
                break;
            case 3: {
                slow_store(A, v, v, v, 0);
                transition(L.next(), A, UA, VCB);
                auto *l = L.next();
                D3D12_VERTEX_BUFFER_VIEW vb = { A->GetGPUVirtualAddress(), 16, 4 };
                pass(l, p_attr, rtof(s, k), g, [](ID3D12GraphicsCommandList *l, void *c) {
                    l->IASetVertexBuffers(0, 1, (D3D12_VERTEX_BUFFER_VIEW *)c);
                    l->DrawInstanced(3, 1, 0, 0);
                }, &vb);
                transition(l, A, VCB, UA);
                break;
            }
            case 4: {
                fast_store(A, 0, 0, 0, 0);
                slow_store(A, 0, 1, 2, 0);
                transition(L.next(), A, UA, IDX);
                auto *l = L.next();
                D3D12_INDEX_BUFFER_VIEW ib = { A->GetGPUVirtualAddress(), 16, DXGI_FORMAT_R32_UINT };
                g.value = v;
                pass(l, p_const, rtof(s, k), g, [](ID3D12GraphicsCommandList *l, void *c) {
                    l->IASetIndexBuffer((D3D12_INDEX_BUFFER_VIEW *)c);
                    l->DrawIndexedInstanced(3, 1, 0, 0, 0);
                }, &ib);
                transition(l, A, IDX, UA);
                break;
            }
            case 5: {
                fast_store(A, 3, 0, 0, 0);
                slow_store(A, 3, 1, 0, 0);
                transition(L.next(), A, UA, IND);
                auto *l = L.next();
                struct Ctx { ID3D12CommandSignature *sig; ID3D12Resource *args; } c = { draw_sig, A };
                g.value = v;
                pass(l, p_const, rtof(s, k), g, [](ID3D12GraphicsCommandList *l, void *p) {
                    Ctx *c = (Ctx *)p;
                    l->ExecuteIndirect(c->sig, 1, c->args, 0, nullptr, 0);
                }, &c);
                transition(l, A, IND, UA);
                break;
            }
            case 6: {
                Args w; w.iters = SLOW; w.value = v;
                dispatch(L.next(), cs_tex, w);
                transition(L.next(), t7, UA, PS);
                g.t1 = 0;
                auto *l = L.next();
                pass(l, p_tex, rtof(s, k), g);
                transition(l, t7, PS, UA);
                break;
            }
            case 7: {
                Args r; r.iters = SLOW; r.value = v; r.w[0] = k - 1; r.t1 = 2;
                dispatch(L.next(), cs_lateread, r);
                transition(L.next(), rt[RT_T8], NPS, RT);
                auto *l = L.next();
                g.value = v;
                pass(l, p_const, RT_T8, g);
                transition(l, rt[RT_T8], RT, NPS);
                break;
            }
            case 8: {
                slow_store(a9, v, 0, 0, 0);
                transition(L.next(), a9, UA, PS);
                g.t0 = b9->GetGPUVirtualAddress();
                auto *l = L.next();
                pass(l, p_srv, rtof(s, k), g);
                transition(l, a9, PS, UA);
                break;
            }
            }
        }
        if (!submit()) { std::printf("FAIL: GPU timeout (%s)\n", sn[s]); return 1; }
    }
    // Read back pixel (0,0) of every target and the out buffer.
    {
        auto *l = L.next();
        transition(l, out, UA, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l->CopyBufferRegion(rb, 0, out, 0, 256);
        for (UINT i = 0; i < NRT; i++) {
            transition(l, rt[i], i == RT_T8 ? NPS : RT, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
            src.pResource = rt[i]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
            dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint = { 256 + i * PITCH, { DXGI_FORMAT_R32_UINT, 1, 1, 1, PITCH } };
            D3D12_BOX box = { 0, 0, 0, 1, 1, 1 };
            l->CopyTextureRegion(&dst, 0, 0, 0, &src, &box);
        }
        if (!submit()) { std::printf("FAIL: GPU timeout (readback)\n"); return 1; }
    }
    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    const uint32_t *o = (const uint32_t *)m;
    auto px = [&](UINT i) { return *(const uint32_t *)(m + 256 + i * PITCH); };
    UINT bad = 0, checks = 0;
    for (UINT s = 0; s < NS; s++)
        for (UINT k = 1; k <= ITER; k++) {
            UINT got = s == 7 ? o[k - 1] : px(rtof(s, k));
            UINT want = s == 7 ? (k == 1 ? 0 : val(s, k - 1)) : val(s, k);
            checks++;
            if (got != want) { std::printf("  %s, iteration %u: %u, expected %u\n", sn[s], k, got, want); bad++; }
        }
    for (UINT k = 1; k <= ITER; k++) {
        checks++;
        if (px(RT_FREE + k - 1) != 777) { std::printf("  R1 unrelated draw, iteration %u: %u, expected 777\n", k, px(RT_FREE + k - 1)); bad++; }
    }
    rb->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL (%u of %u)\n", bad, checks); return 1; }
    std::printf("PASS\n");
    return 0;
}
