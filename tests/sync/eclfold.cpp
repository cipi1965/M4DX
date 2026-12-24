/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * The order between ExecuteCommandLists calls (M4DX_ECL_FOLD: the wait at a call's start). Every iteration is two
 * calls, submitted back to back with no fence wait in between:
 *   call 1: a slow dispatch (synctest's CSWrite, ~6 ms on an M5 Max) writes a new value into X
 *   call 2: the lists below; the first one, `|`-separated as all of them, only has barriers: X UNORDERED_ACCESS ->
 *           VERTEX_AND_CONSTANT_BUFFER | NON_PIXEL_SHADER_RESOURCE
 * `cs` is a dispatch that reads X, `vs` a draw that reads X as its vertex buffer. Both keep what they read (a buffer
 * element, a 1x1 render target of their own), so nothing else in call 2 waits for call 1.
 *   A  cs
 *   B  vs
 *   C  an unrelated copy | cs | vs            (the copy has a barrier of its own; the wait has to outlive its list)
 *   D  an unrelated dispatch | an unrelated draw | cs | vs            (the second encoder of each kind reads)
 *   E  a draw of 0 instances to an unrelated target | the same again | vs        (the first render pass has no work)
 *   F  the unrelated target cleared, a draw of 0 instances to it | vs
 *   G  ExecuteIndirect to it whose record has 0 instances | vs
 *   H  the target cleared, ExecuteIndirect to it with a count buffer of 0 | cs | vs
 * All iterations of a scenario are submitted at once; a lost wait shows up as an earlier iteration's value.
 * Timing races: a PASS with broken ordering is possible, a FAIL is a real bug. The test can fail at all only if a
 * run with M4DX_BARRIERS=none does (by hand, not in run-tests.sh).
 * Usage: eclfoldtest.exe <dir with sync_*.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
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

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    rb.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &rb);
}

/* Lists by call: `call` starts a new ExecuteCommandLists call, `next` a new list in it. */
struct Calls {
    ID3D12Device *dev;
    std::vector<ID3D12CommandAllocator *> allocs;
    std::vector<ID3D12GraphicsCommandList *> lists;
    std::vector<size_t> starts;
    size_t used = 0;
    void call() { starts.push_back(used); }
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
    auto cs_write = read_file(dir + "/sync_write_cs.dxil"), cs_other = read_file(dir + "/sync_other_cs.dxil");
    auto cs_read = read_file(dir + "/sync_read_cs.dxil");
    auto vs = read_file(dir + "/sync_vs.dxil"), ps = read_file(dir + "/sync_ps.dxil");
    if (cs_write.empty() || cs_other.empty() || cs_read.empty() || vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    auto compute = [&](const std::vector<char> &cs, ID3D12PipelineState **out) {
        D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
        cd.pRootSignature = rs;
        cd.CS = { cs.data(), cs.size() };
        return dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *pso_write, *pso_other, *pso_read, *pso_draw;
    CHECK(compute(cs_write, &pso_write));
    CHECK(compute(cs_other, &pso_other));
    CHECK(compute(cs_read, &pso_read));
    D3D12_INPUT_ELEMENT_DESC il[2] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 8, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
    gd.pRootSignature = rs;
    gd.VS = { vs.data(), vs.size() };
    gd.PS = { ps.data(), ps.size() };
    gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    gd.SampleMask = UINT_MAX;
    gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    gd.InputLayout = { il, 2 };
    gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    gd.NumRenderTargets = 1;
    gd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    gd.SampleDesc.Count = 1;
    CHECK(dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)&pso_draw));
    D3D12_INDIRECT_ARGUMENT_DESC ad = {}; ad.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
    D3D12_COMMAND_SIGNATURE_DESC csd = {}; csd.ByteStride = sizeof(D3D12_DRAW_ARGUMENTS); csd.NumArgumentDescs = 1; csd.pArgumentDescs = &ad;
    ID3D12CommandSignature *indirect; CHECK(dev->CreateCommandSignature(&csd, nullptr, __uuidof(ID3D12CommandSignature), (void **)&indirect));

    const UINT NS = 8, ITER = 8, NT = NS * ITER + 1, PITCH = 256; /* targets: one per iteration, then the unrelated one */
    const D3D12_RESOURCE_FLAGS UAV = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *x = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *scratch = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *copied = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *out = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, NS * ITER * 4, UAV, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *up = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, NT * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!x || !scratch || !copied || !out || !up || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }
    /* Upload: a triangle (3 x 24 bytes), at ZERO_DRAW a record with 0 instances, at DRAW one with 1, at COUNT a count of 0. */
    const UINT ZERO_DRAW = 128, DRAW = 144, COUNT = 192;
    {
        char *m; CHECK(up->Map(0, nullptr, (void **)&m));
        std::memset(m, 0, 256);
        const float tri[3][6] = { { -1, -1, 0, 0, 0, 1 }, { -1, 3, 0, 0, 0, 1 }, { 3, -1, 0, 0, 0, 1 } };
        std::memcpy(m, tri, sizeof(tri));
        const D3D12_DRAW_ARGUMENTS zero = { 3, 0, 0, 0 }, one = { 3, 1, 0, 0 };
        std::memcpy(m + ZERO_DRAW, &zero, sizeof(zero));
        std::memcpy(m + DRAW, &one, sizeof(one));
        up->Unmap(0, nullptr);
    }
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 1; td.Height = 1; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = NT;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    auto rtv = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += (SIZE_T)i * rinc; return h; };
    std::vector<ID3D12Resource *> rt(NT);
    for (UINT i = 0; i < NT; i++) {
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt[i]));
        dev->CreateRenderTargetView(rt[i], nullptr, rtv(i));
    }

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    Calls L{dev};
    auto submit = [&]() -> bool {
        for (size_t i = 0; i < L.used; i++) L.lists[i]->Close();
        for (size_t c = 0; c < L.starts.size(); c++) {
            size_t end = c + 1 < L.starts.size() ? L.starts[c + 1] : L.used;
            std::vector<ID3D12CommandList *> ls(L.lists.begin() + L.starts[c], L.lists.begin() + end);
            queue->ExecuteCommandLists((UINT)ls.size(), ls.data());
        }
        L.used = 0;
        L.starts.clear();
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 20000) == WAIT_OBJECT_0;
    };

    const float clear[4] = { 0, 0, 0, 1 };
    const D3D12_VIEWPORT vp = { 0, 0, 1, 1, 0, 1 };
    const D3D12_RECT sc = { 0, 0, 1, 1 };
    const D3D12_VERTEX_BUFFER_VIEW vb_x = { x->GetGPUVirtualAddress(), 72, 24 }, vb_up = { up->GetGPUVirtualAddress(), 72, 24 };
    const D3D12_RESOURCE_STATES READ = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    auto dispatch = [&](ID3D12PipelineState *pso, UINT value, ID3D12Resource *uav) {
        auto *l = L.next();
        l->SetComputeRootSignature(rs);
        l->SetPipelineState(pso);
        l->SetComputeRoot32BitConstant(0, value, 0);
        l->SetComputeRootUnorderedAccessView(1, uav->GetGPUVirtualAddress());
        if (pso == pso_read) l->SetComputeRootShaderResourceView(2, x->GetGPUVirtualAddress());
        l->Dispatch(1, 1, 1);
    };
    /* A new list ready to draw into target `i`, cleared first or not. */
    auto pass = [&](UINT i, const D3D12_VERTEX_BUFFER_VIEW &vb, bool cleared) {
        auto *l = L.next();
        auto h = rtv(i);
        l->SetGraphicsRootSignature(rs);
        l->SetPipelineState(pso_draw);
        if (cleared) l->ClearRenderTargetView(h, clear, 0, nullptr);
        l->OMSetRenderTargets(1, &h, FALSE, nullptr);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        l->IASetVertexBuffers(0, 1, &vb);
        return l;
    };
    auto value = [&](UINT s, UINT k) { return (s * ITER + k + 1) * 3; }; /* <= 192, a new one each time */
    const UINT OTHER = NS * ITER;
    /* Which scenarios read X in a dispatch / in a draw. */
    const char *with_cs = "ACDH", *with_vs = "BCDEFGH";
    for (UINT s = 0; s < NS; s++) {
        const char name = (char)('A' + s);
        for (UINT k = 0; k < ITER; k++) {
            const UINT slot = s * ITER + k;
            L.call();
            if (slot) transition(L.next(), x, READ, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            dispatch(pso_write, value(s, k), x);
            L.call();
            transition(L.next(), x, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, READ);
            switch (name) {
            case 'C': L.next()->CopyBufferRegion(copied, 0, up, 0, 72); break;
            case 'D':
                dispatch(pso_other, 0, scratch);
                pass(OTHER, vb_up, false)->DrawInstanced(3, 1, 0, 0);
                break;
            case 'E':
                pass(OTHER, vb_up, false)->DrawInstanced(3, 0, 0, 0);
                pass(OTHER, vb_up, false)->DrawInstanced(3, 0, 0, 0);
                break;
            case 'F': pass(OTHER, vb_up, true)->DrawInstanced(3, 0, 0, 0); break;
            case 'G': pass(OTHER, vb_up, false)->ExecuteIndirect(indirect, 1, up, ZERO_DRAW, nullptr, 0); break;
            case 'H': pass(OTHER, vb_up, true)->ExecuteIndirect(indirect, 1, up, DRAW, up, COUNT); break;
            }
            if (std::strchr(with_cs, name)) dispatch(pso_read, slot, out);
            if (std::strchr(with_vs, name)) pass(slot, vb_x, false)->DrawInstanced(3, 1, 0, 0);
        }
        if (!submit()) { std::printf("FAIL: GPU timeout (%c)\n", name); return 1; }
    }

    /* Read back every target and `out`, after everything has completed. */
    L.call();
    auto *l = L.next();
    for (UINT i = 0; i < OTHER; i++) {
        transition(l, rt[i], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = rt[i]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dst.PlacedFootprint = { (UINT64)i * PITCH, { DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 1, PITCH } };
        l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    }
    transition(l, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    l->CopyBufferRegion(rb, (UINT64)OTHER * PITCH, out, 0, NS * ITER * 4);
    if (!submit()) { std::printf("FAIL: GPU timeout (readback)\n"); return 1; }

    UINT bad = 0, reads = 0;
    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    for (UINT s = 0; s < NS; s++) {
        const char name = (char)('A' + s);
        for (UINT k = 0; k < ITER; k++) {
            const UINT slot = s * ITER + k, want = value(s, k);
            auto check = [&](const char *what, UINT got) {
                reads++;
                if (got != want) { std::printf("  %c, iteration %u: %s read %u, expected %u\n", name, k, what, got, want); bad++; }
            };
            if (std::strchr(with_cs, name)) check("the dispatch", (UINT)(((float *)(m + OTHER * PITCH))[slot] * 255.0f + 0.5f));
            if (std::strchr(with_vs, name)) check("the draw", m[slot * PITCH]);
        }
    }
    rb->Unmap(0, nullptr);
    if (bad) { std::printf("FAIL: %u of %u reads wrong\n", bad, reads); return 1; }
    std::printf("PASS: %u reads\n", reads);
    return 0;
}
