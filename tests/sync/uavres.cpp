/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Per-resource UAV barrier test (M4DX_UAV_RESOURCE). A slow pass (spinning shader) and a pass after it
 * share a UAV; the D3D12 UAV barrier between them names that UAV (or none). Per iteration k, with
 * A, B, C buffers in UNORDERED_ACCESS:
 *   S1 RAW, root UAVs:      write A=k*20 (slow) | barrier C, barrier A | copy A -> B[k] | barrier A, B
 *   S2 RAW, bounded table:  write A (slow) | barrier A | copy A (u1 from a descriptor table) -> B[k]
 *   S3 RAW, unbounded table (any UAV): write A through tbl[0] (slow) | barrier A | copy A -> B[k]
 *   S4 NULL barrier:        write A (slow) | barrier NULL | copy A -> B[k]
 *   S5 aliasing placed buffers P, Q (same heap range): write P+128 (slow) | barrier P | copy P+128 -> B[k];
 *      then aliasing barrier P->Q, write Q+128 (slow) | barrier Q | copy Q+128 -> B[8+k] | aliasing Q->P
 *   S6 render after compute: write A (slow) | barrier A | draw whose VS reads A into a 1x1 target
 *   S7 compute write after a render read (WAR): write A=k*20 | barrier A | draw, VS reads A (slow) |
 *      barrier A | write A=250 (fast); the draw must see k*20. S7x: the same with the last write in the
 *      next command list of the same ExecuteCommandLists call.
 *   S8 compute after a pixel-shader write: draw whose PS writes A=k*20 (slow) | barrier A | copy A -> B[k]
 * Every mismatch is a missing wait (a timing race: a PASS with a broken wait is possible).
 * Usage: uavrestest.exe <dir with uavres_*.dxil> [rounds]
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

static void alias_barrier(ID3D12GraphicsCommandList *l, ID3D12Resource *before, ID3D12Resource *after)
{
    D3D12_RESOURCE_BARRIER rb = {};
    rb.Type = D3D12_RESOURCE_BARRIER_TYPE_ALIASING;
    rb.Aliasing = { before, after };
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
    int rounds = argc > 2 ? std::atoi(argv[2]) : 1;
    auto cs_write = read_file(dir + "/uavres_write_cs.dxil"), cs_copy = read_file(dir + "/uavres_copy_cs.dxil");
    auto cs_table = read_file(dir + "/uavres_table_cs.dxil");
    auto vs_read = read_file(dir + "/uavres_read_vs.dxil"), vs_plain = read_file(dir + "/uavres_plain_vs.dxil");
    auto ps_colour = read_file(dir + "/uavres_colour_ps.dxil"), ps_write = read_file(dir + "/uavres_write_ps.dxil");
    if (cs_write.empty() || cs_copy.empty() || cs_table.empty() || vs_read.empty() || vs_plain.empty() || ps_colour.empty() || ps_write.empty()) {
        std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str());
        return 1;
    }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    /* rs1: b0 constants, u0 and u1 root UAVs, an unbounded UAV table at u0 space1.
     * rs2: b0 constants, u0 root UAV, u1 from a one-descriptor table. */
    D3D12_DESCRIPTOR_RANGE1 unbounded = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, UINT_MAX, 0, 1, D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE, 0 };
    D3D12_DESCRIPTOR_RANGE1 one = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 p1[4] = {}, p2[3] = {};
    p1[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; p1[0].Constants = { 0, 0, 3 };
    p1[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; p1[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    p1[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; p1[2].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    p1[3].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; p1[3].DescriptorTable = { 1, &unbounded };
    p2[0] = p1[0]; p2[1] = p1[1];
    p2[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; p2[2].DescriptorTable = { 1, &one };
    ID3D12RootSignature *rs[2];
    for (int i = 0; i < 2; i++) {
        D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
        rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
        rsd.Desc_1_1 = { i ? 3u : 4u, i ? p2 : p1, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
        ID3DBlob *sig = nullptr, *err = nullptr;
        CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
        CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs[i]));
    }

    auto compute = [&](ID3D12RootSignature *r, const std::vector<char> &cs, ID3D12PipelineState **out) {
        D3D12_COMPUTE_PIPELINE_STATE_DESC cd = {};
        cd.pRootSignature = r;
        cd.CS = { cs.data(), cs.size() };
        return dev->CreateComputePipelineState(&cd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *pso_write, *pso_copy, *pso_copy_t, *pso_table;
    CHECK(compute(rs[0], cs_write, &pso_write));
    CHECK(compute(rs[0], cs_copy, &pso_copy));
    CHECK(compute(rs[1], cs_copy, &pso_copy_t));
    CHECK(compute(rs[0], cs_table, &pso_table));
    auto graphics = [&](const std::vector<char> &vs, const std::vector<char> &ps, ID3D12PipelineState **out) {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = rs[0];
        gd.VS = { vs.data(), vs.size() };
        gd.PS = { ps.data(), ps.size() };
        gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
        gd.SampleMask = UINT_MAX;
        gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        gd.NumRenderTargets = 1;
        gd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        gd.SampleDesc.Count = 1;
        return dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *pso_vsread, *pso_pswrite;
    CHECK(graphics(vs_read, ps_colour, &pso_vsread));
    CHECK(graphics(vs_plain, ps_write, &pso_pswrite));

    const UINT ITER = 8, PITCH = 256;
    const D3D12_RESOURCE_FLAGS UAV = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    const D3D12_RESOURCE_STATES U = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
    ID3D12Resource *a = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, U);
    ID3D12Resource *c = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, U);
    const int NB = 8;  /* one B per scenario */
    ID3D12Resource *b[NB], *rb[NB];
    for (int i = 0; i < NB; i++) {
        b[i] = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, UAV, U);
        rb[i] = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 2 * ITER * PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        if (!b[i] || !rb[i]) { std::printf("FAIL: buffer creation\n"); return 1; }
    }
    if (!a || !c) { std::printf("FAIL: buffer creation\n"); return 1; }
    /* Two placed buffers over the same memory. */
    D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 1 << 16; hd.Properties.Type = D3D12_HEAP_TYPE_DEFAULT; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_RESOURCE_DESC pd = buffer_desc(1 << 16, UAV);
    ID3D12Resource *pp, *pq;
    CHECK(dev->CreatePlacedResource(heap, 0, &pd, U, nullptr, __uuidof(ID3D12Resource), (void **)&pp));
    CHECK(dev->CreatePlacedResource(heap, 0, &pd, U, nullptr, __uuidof(ID3D12Resource), (void **)&pq));

    /* Shader-visible heap: entry 0 = a raw UAV of A. */
    D3D12_DESCRIPTOR_HEAP_DESC dhd = {}; dhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; dhd.NumDescriptors = 4; dhd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *dh; CHECK(dev->CreateDescriptorHeap(&dhd, __uuidof(ID3D12DescriptorHeap), (void **)&dh));
    D3D12_UNORDERED_ACCESS_VIEW_DESC ud = {};
    ud.Format = DXGI_FORMAT_R32_TYPELESS; ud.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    ud.Buffer.NumElements = 64; ud.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    dev->CreateUnorderedAccessView(a, nullptr, &ud, dh->GetCPUDescriptorHandleForHeapStart());
    D3D12_GPU_DESCRIPTOR_HANDLE table = dh->GetGPUDescriptorHandleForHeapStart();

    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 1; td.Height = 1; td.DepthOrArraySize = 1;
    td.MipLevels = 1; td.Format = DXGI_FORMAT_R8G8B8A8_UNORM; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *rt;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&rt));
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateRenderTargetView(rt, nullptr, rtv);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    Lists L{dev};
    const UINT SLOW = 4000000;
    /* A dispatch of `pso` with root signature r: constants (value, index, spin), root UAVs u0/u1 (0 = keep). */
    auto dispatch = [&](ID3D12GraphicsCommandList *l, ID3D12RootSignature *r, ID3D12PipelineState *pso, UINT value, UINT index, UINT spin,
                        D3D12_GPU_VIRTUAL_ADDRESS u0, D3D12_GPU_VIRTUAL_ADDRESS u1) {
        ID3D12DescriptorHeap *heaps[] = { dh };
        l->SetDescriptorHeaps(1, heaps);
        l->SetComputeRootSignature(r);
        l->SetPipelineState(pso);
        UINT k[3] = { value, index, spin };
        l->SetComputeRoot32BitConstants(0, 3, k, 0);
        l->SetComputeRootUnorderedAccessView(1, u0);
        if (r == rs[0]) {
            l->SetComputeRootUnorderedAccessView(2, u1 ? u1 : u0);
            l->SetComputeRootDescriptorTable(3, table);
        } else {
            l->SetComputeRootDescriptorTable(2, table);
        }
        l->Dispatch(1, 1, 1);
    };
    const float clear[4] = { 0, 0, 0, 1 };
    D3D12_VIEWPORT vp = { 0, 0, 1, 1, 0, 1 };
    D3D12_RECT sc = { 0, 0, 1, 1 };
    auto draw = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *pso, UINT value, UINT spin, D3D12_GPU_VIRTUAL_ADDRESS u0, D3D12_GPU_VIRTUAL_ADDRESS u1) {
        ID3D12DescriptorHeap *heaps[] = { dh };
        l->SetDescriptorHeaps(1, heaps);
        l->SetGraphicsRootSignature(rs[0]);
        l->SetPipelineState(pso);
        UINT k[3] = { value, 0, spin };
        l->SetGraphicsRoot32BitConstants(0, 3, k, 0);
        l->SetGraphicsRootUnorderedAccessView(1, u0);
        l->SetGraphicsRootUnorderedAccessView(2, u1);
        l->SetGraphicsRootDescriptorTable(3, table);
        l->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        l->DrawInstanced(3, 1, 0, 0);
    };
    /* The pixel of rt -> rb[s] word `slot`. */
    auto pixel_out = [&](ID3D12GraphicsCommandList *l, int s, UINT slot) {
        transition(l, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = rt; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        dst.pResource = rb[s]; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dst.PlacedFootprint = { slot * PITCH, { DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 1, PITCH } };
        l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
        transition(l, rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
        l->ClearRenderTargetView(rtv, clear, 0, nullptr);
    };
    auto b_out = [&](ID3D12GraphicsCommandList *l, int s) {
        transition(l, b[s], U, D3D12_RESOURCE_STATE_COPY_SOURCE);
        l->CopyBufferRegion(rb[s], 0, b[s], 0, 256);
        transition(l, b[s], D3D12_RESOURCE_STATE_COPY_SOURCE, U);
    };
    auto submit = [&]() -> bool {
        std::vector<ID3D12CommandList *> ls;
        for (size_t i = 0; i < L.used; i++) { L.lists[i]->Close(); ls.push_back(L.lists[i]); }
        queue->ExecuteCommandLists((UINT)ls.size(), ls.data());
        L.used = 0;
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 30000) == WAIT_OBJECT_0;
    };
    auto VA = [](ID3D12Resource *r) { return r->GetGPUVirtualAddress(); };

    UINT bad_total = 0;
    for (int round = 0; round < rounds; round++) {
        /* S1-S5 and S8 in one list each; S6, S7 and S7x write rb directly. */
        auto *l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S1 */
            dispatch(l, rs[0], pso_write, k * 20, 0, SLOW, VA(a), 0);
            uav_barrier(l, c);
            uav_barrier(l, a);
            dispatch(l, rs[0], pso_copy, 0, k - 1, 0, VA(b[0]), VA(a));
            uav_barrier(l, a);
            uav_barrier(l, b[0]);
        }
        b_out(l, 0);
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S2 */
            dispatch(l, rs[0], pso_write, k * 20, 0, SLOW, VA(a), 0);
            uav_barrier(l, a);
            dispatch(l, rs[1], pso_copy_t, 0, k - 1, 0, VA(b[1]), 0);
            uav_barrier(l, a);
            uav_barrier(l, b[1]);
        }
        b_out(l, 1);
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S3 */
            dispatch(l, rs[0], pso_table, k * 20, 0, SLOW, VA(c), 0);
            uav_barrier(l, a);
            dispatch(l, rs[0], pso_copy, 0, k - 1, 0, VA(b[2]), VA(a));
            uav_barrier(l, a);
            uav_barrier(l, b[2]);
        }
        b_out(l, 2);
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S4 */
            dispatch(l, rs[0], pso_write, k * 20, 0, SLOW, VA(a), 0);
            uav_barrier(l, nullptr);
            dispatch(l, rs[0], pso_copy, 0, k - 1, 0, VA(b[3]), VA(a));
            uav_barrier(l, nullptr);
        }
        b_out(l, 3);
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S5 */
            dispatch(l, rs[0], pso_write, k * 20, 0, SLOW, VA(pp) + 128, 0);
            uav_barrier(l, pp);
            dispatch(l, rs[0], pso_copy, 0, k - 1, 0, VA(b[4]), VA(pp) + 128);
            uav_barrier(l, pp);
            alias_barrier(l, pp, pq);
            dispatch(l, rs[0], pso_write, k * 20 + 1, 0, SLOW, VA(pq) + 128, 0);
            uav_barrier(l, pq);
            dispatch(l, rs[0], pso_copy, 0, ITER + k - 1, 0, VA(b[4]), VA(pq) + 128);
            uav_barrier(l, pq);
            uav_barrier(l, b[4]);
            alias_barrier(l, pq, pp);
        }
        b_out(l, 4);
        l = L.next();
        l->ClearRenderTargetView(rtv, clear, 0, nullptr);
        for (UINT k = 1; k <= ITER; k++) {   /* S6 */
            dispatch(l, rs[0], pso_write, k * 20, 0, SLOW, VA(a), 0);
            uav_barrier(l, a);
            draw(l, pso_vsread, 0, 0, VA(c), VA(a));
            uav_barrier(l, a);
            pixel_out(l, 5, k - 1);
        }
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S7 */
            dispatch(l, rs[0], pso_write, k * 20, 0, 0, VA(a), 0);
            uav_barrier(l, a);
            draw(l, pso_vsread, 0, SLOW / 32, VA(c), VA(a));
            uav_barrier(l, a);
            dispatch(l, rs[0], pso_write, 250, 0, 0, VA(a), 0);
            uav_barrier(l, a);
            pixel_out(l, 6, k - 1);
        }
        for (UINT k = 1; k <= ITER; k++) {   /* S7x: the overwrite in the next list */
            l = L.next();
            dispatch(l, rs[0], pso_write, k * 20, 0, 0, VA(a), 0);
            uav_barrier(l, a);
            draw(l, pso_vsread, 0, SLOW / 32, VA(c), VA(a));
            uav_barrier(l, a);
            l = L.next();
            dispatch(l, rs[0], pso_write, 250, 0, 0, VA(a), 0);
            uav_barrier(l, a);
            pixel_out(l, 6, ITER + k - 1);
        }
        l = L.next();
        for (UINT k = 1; k <= ITER; k++) {   /* S8 */
            draw(l, pso_pswrite, k * 20, SLOW / 16, VA(a), VA(c));
            uav_barrier(l, a);
            dispatch(l, rs[0], pso_copy, 0, k - 1, 0, VA(b[7]), VA(a));
            uav_barrier(l, a);
            uav_barrier(l, b[7]);
        }
        b_out(l, 7);
        if (!submit()) { std::printf("FAIL: GPU timeout\n"); return 1; }

        UINT bad = 0;
        const char *names[NB] = { "S1 root", "S2 table", "S3 unbounded table", "S4 NULL", "S5 aliased", "S6 render after compute", "S7 WAR VS->CS", "S8 PS->CS" };
        for (int s = 0; s < NB; s++) {
            uint8_t *m; CHECK(rb[s]->Map(0, nullptr, (void **)&m));
            UINT n = (s == 4 || s == 6) ? 2 * ITER : ITER;
            for (UINT i = 0; i < n; i++) {
                UINT k = i % ITER + 1, want = k * 20 + (s == 4 && i >= ITER ? 1 : 0), got;
                if (s == 5 || s == 6) got = m[i * PITCH];
                else got = ((UINT *)m)[i];
                if (got != want) { std::printf("  round %d %s%s, iteration %u: %u, expected %u\n", round, names[s], i >= ITER ? " (2nd)" : "", k, got, want); bad++; }
            }
            rb[s]->Unmap(0, nullptr);
        }
        bad_total += bad;
    }
    if (bad_total) { std::printf("FAIL (%u)\n", bad_total); return 1; }
    std::printf("PASS\n");
    return 0;
}
