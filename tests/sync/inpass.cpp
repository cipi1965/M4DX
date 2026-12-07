/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * UAV barriers between draws of ONE render pass (research/m3vm4_sync.md, `ip`): draws with the same render
 * target, a UAV barrier between them, and a dependency through UAV buffers at ANOTHER pixel (a later draw
 * reads what an earlier one wrote there, or overwrites what it read there). syncbench `ip` found Metal's
 * in-pass barriers (MTL4 encoder barriers, classic memoryBarrier) don't order such accesses natively; the
 * queue barriers M4DX puts into a pass continued from the previous list don't order the pass's own draws
 * at all. M4DX_INPASS_SPLIT=1 ends the pass instead. On the M5 Max (macOS 27.2.1) main fails E only (about
 * 40 % of the pixels; A, C, D, F, G, with M4DX's in-pass encoder barrier, are right); the flag passes all.
 *   A  write mirrored slot, UAV barrier, read own slot          (read after write, cross-pixel)
 *   B  write own slot, UAV barrier, read own slot               (read after write, same pixel: control)
 *   C  read mirrored slot, UAV barrier, write own slot          (write after read, cross-pixel)
 *   D  A with the second draw in the next command list of the same ExecuteCommandLists call
 *   E  C with the second draw in the next command list of the same ExecuteCommandLists call
 *   F  a chain of 16 draws (bench `ip`): each reads the previous one's output at a scattered other pixel
 *      and its own, and writes the buffer the previous one read; NULL UAV barriers between them
 *   G  F with every draw in its own command list of the same ExecuteCommandLists call
 * The mirrored slot of pixel (x, y) belongs to (W-1-x, W-1-y). Each scenario runs ITER times, each one
 * ExecuteCommandLists call, with new values each time.
 * Usage: inpasstest.exe <dir with inpass_*.dxil> [pixel loop iterations] [scenarios, e.g. ABC]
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

static ID3D12Resource *make_buffer(ID3D12Device *dev, D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_STATES state, bool uav = false)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = size; bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    if (uav) bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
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

static const UINT W = 512, N = W * W, K = 16;
static UINT slot(UINT x, UINT y) { return y * W + x; }
static UINT mirror(UINT x, UINT y) { return slot(W - 1 - x, W - 1 - y); }
static uint32_t init_value(UINT i, UINT it) { return 0xA0000000u + (it << 20) + i; }
static uint32_t lcg(uint32_t x, UINT iters) { for (UINT k = 0; k < iters; k++) x = x * 1664525u + 1013904223u; return x; }
// The shaders' value(c) (inpass.hlsl).
static uint32_t value(UINT s, UINT salt, UINT iters) { return salt + s + (lcg(s, iters) == 0x9e3779b9u ? 1u : 0u); }

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const UINT ITERS = argc > 2 ? (UINT)std::strtoul(argv[2], nullptr, 0) : 64;
    std::string which = argc > 3 ? argv[3] : "ABCDEFG";
    enum { VS_FULL, PS_WRITE_MIRROR, PS_WRITE_OWN, PS_READ_OWN, PS_READ_MIRROR, PS_CHAIN, NSH };
    const char *names[NSH] = { "vs_full", "ps_write_mirror", "ps_write_own", "ps_read_own", "ps_read_mirror", "ps_chain" };
    std::vector<char> sh[NSH];
    for (int i = 0; i < NSH; i++) {
        sh[i] = read_file(dir + "/inpass_" + names[i] + ".dxil");
        if (sh[i].empty()) { std::printf("FAIL: cannot read inpass_%s.dxil from %s\n", names[i], dir.c_str()); return 1; }
    }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    // b0: salt, iters | u0, u1 (root UAVs)
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = { 0, 0, 2 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].Descriptor = { 1, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    auto gfx = [&](int ps, UINT8 mask, ID3D12PipelineState **out) -> HRESULT {
        D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
        gd.pRootSignature = rs;
        gd.VS = { sh[VS_FULL].data(), sh[VS_FULL].size() };
        gd.PS = { sh[ps].data(), sh[ps].size() };
        gd.BlendState.RenderTarget[0].RenderTargetWriteMask = mask;
        gd.SampleMask = UINT_MAX;
        gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        gd.NumRenderTargets = 1;
        gd.RTVFormats[0] = DXGI_FORMAT_R32_UINT;
        gd.SampleDesc.Count = 1;
        return dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)out);
    };
    ID3D12PipelineState *p_wmirror, *p_wown, *p_rown, *p_rmirror, *p_wown_masked, *p_chain;
    CHECK(gfx(PS_WRITE_MIRROR, D3D12_COLOR_WRITE_ENABLE_ALL, &p_wmirror));
    CHECK(gfx(PS_WRITE_OWN, D3D12_COLOR_WRITE_ENABLE_ALL, &p_wown));
    CHECK(gfx(PS_READ_OWN, D3D12_COLOR_WRITE_ENABLE_ALL, &p_rown));
    CHECK(gfx(PS_READ_MIRROR, D3D12_COLOR_WRITE_ENABLE_ALL, &p_rmirror));
    CHECK(gfx(PS_WRITE_OWN, 0, &p_wown_masked));
    CHECK(gfx(PS_CHAIN, D3D12_COLOR_WRITE_ENABLE_ALL, &p_chain));

    // Per scenario: a render target, two UAV buffers (the chains' ping-pong pair; the others use the first).
    const UINT NS = 7, ITER = 4, PITCH = W * 4;
    std::vector<ID3D12Resource *> rt(NS), ub(2 * NS);
    D3D12_DESCRIPTOR_HEAP_DESC rhd = {}; rhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rhd.NumDescriptors = NS;
    ID3D12DescriptorHeap *rtv_heap; CHECK(dev->CreateDescriptorHeap(&rhd, __uuidof(ID3D12DescriptorHeap), (void **)&rtv_heap));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    auto rtv = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtv_heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * rinc; return h; };
    for (UINT i = 0; i < NS; i++) {
        D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = W; td.Height = W; td.DepthOrArraySize = 1;
        td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_UINT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        D3D12_CLEAR_VALUE cv = {}; cv.Format = DXGI_FORMAT_R32_UINT;
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, &cv, __uuidof(ID3D12Resource), (void **)&rt[i]));
        dev->CreateRenderTargetView(rt[i], nullptr, rtv(i));
    }
    for (UINT i = 0; i < 2 * NS; i++) {
        ub[i] = make_buffer(dev, D3D12_HEAP_TYPE_DEFAULT, N * 4, D3D12_RESOURCE_STATE_COPY_DEST, true);
        if (!ub[i]) { std::printf("FAIL: UAV buffer creation\n"); return 1; }
    }
    // Upload: N initial values, then N zeros. Readback: per scenario its render target, then its chain result.
    ID3D12Resource *up = make_buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 2ull * N * 4, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *rb = make_buffer(dev, D3D12_HEAP_TYPE_READBACK, 2ull * NS * N * 4, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!up || !rb) { std::printf("FAIL: buffer creation\n"); return 1; }

    std::vector<ID3D12CommandAllocator *> alloc(K); std::vector<ID3D12GraphicsCommandList *> list(K);
    for (UINT i = 0; i < K; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list[i]));
        list[i]->Close();
    }
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    auto begin = [&](UINT i) { alloc[i]->Reset(); list[i]->Reset(alloc[i], nullptr); return list[i]; };
    auto submit = [&](UINT n) -> bool {
        std::vector<ID3D12CommandList *> ls;
        for (UINT i = 0; i < n; i++) { list[i]->Close(); ls.push_back(list[i]); }
        queue->ExecuteCommandLists(n, ls.data());
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 60000) == WAIT_OBJECT_0;
    };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)W, 0, 1 };
    D3D12_RECT sc = { 0, 0, (LONG)W, (LONG)W };
    auto setup = [&](ID3D12GraphicsCommandList *l, UINT s) {
        l->SetGraphicsRootSignature(rs);
        l->RSSetViewports(1, &vp);
        l->RSSetScissorRects(1, &sc);
        l->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        D3D12_CPU_DESCRIPTOR_HANDLE h = rtv(s);
        l->OMSetRenderTargets(1, &h, FALSE, nullptr);
    };
    auto draw = [&](ID3D12GraphicsCommandList *l, ID3D12PipelineState *p, ID3D12Resource *u0, ID3D12Resource *u1, UINT salt) {
        l->SetPipelineState(p);
        l->SetGraphicsRootUnorderedAccessView(1, u0->GetGPUVirtualAddress());
        l->SetGraphicsRootUnorderedAccessView(2, u1->GetGPUVirtualAddress());
        UINT k[2] = { salt, ITERS };
        l->SetGraphicsRoot32BitConstants(0, 2, k, 0);
        l->DrawInstanced(3, 1, 0, 0);
    };

    std::vector<uint32_t> ref(N), tmp(N);
    int bad_total = 0;
    for (UINT it = 0; it < ITER; it++) {
        UINT salt = 0x1000u * (it + 1);
        // Fresh UAV contents: the first buffer of each scenario init_value, the second zeros.
        { uint32_t *p; CHECK(up->Map(0, nullptr, (void **)&p)); for (UINT i = 0; i < N; i++) { p[i] = init_value(i, it); p[N + i] = 0; } up->Unmap(0, nullptr); }
        ID3D12GraphicsCommandList *l = begin(0);
        for (UINT b = 0; b < 2 * NS; b++) {
            if (it) transition(l, ub[b], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
            l->CopyBufferRegion(ub[b], 0, up, (b & 1) ? N * 4 : 0, N * 4);
            transition(l, ub[b], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        }
        if (!submit(1)) { std::printf("FAIL: timeout (init)\n"); return 1; }

        for (UINT s = 0; s < NS; s++) {
            char c = (char)('A' + s);
            if (which.find(c) == std::string::npos) continue;
            ID3D12Resource *u = ub[2 * s], *u2 = ub[2 * s + 1];
            if (c == 'F' || c == 'G') {
                UINT n = 0;
                l = begin(0); setup(l, s);
                for (UINT d = 0; d < K; d++) {
                    if (d && c == 'G') { l = begin(++n); setup(l, s); }
                    if (d) uav_barrier(l, nullptr);
                    draw(l, p_chain, (d & 1) ? u2 : u, (d & 1) ? u : u2, d + 1 + salt);
                }
                if (!submit(n + 1)) { std::printf("FAIL: timeout in scenario %c\n", c); return 1; }
                continue;
            }
            bool two = c == 'D' || c == 'E';
            ID3D12PipelineState *first = c == 'B' ? p_wown : (c == 'C' || c == 'E') ? p_rmirror : p_wmirror;
            ID3D12PipelineState *second = (c == 'C' || c == 'E') ? p_wown_masked : p_rown;
            l = begin(0);
            setup(l, s);
            draw(l, first, u, u2, salt);
            if (two) { l = begin(1); setup(l, s); }
            uav_barrier(l, u);
            draw(l, second, u, u2, salt);
            if (!submit(two ? 2 : 1)) { std::printf("FAIL: timeout in scenario %c\n", c); return 1; }
        }

        // Read back every render target and the chains' final buffer (the first one: K is even).
        l = begin(0);
        for (UINT s = 0; s < NS; s++) {
            transition(l, rt[s], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION dst = {}, src = {};
            dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint.Offset = (UINT64)2 * s * N * 4;
            dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R32_UINT, W, W, 1, PITCH };
            src.pResource = rt[s]; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = 0;
            l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
            transition(l, rt[s], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
            transition(l, ub[2 * s], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
            l->CopyBufferRegion(rb, (UINT64)(2 * s + 1) * N * 4, ub[2 * s], 0, N * 4);
            transition(l, ub[2 * s], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        }
        if (!submit(1)) { std::printf("FAIL: timeout in readback\n"); return 1; }
        // The chain on the CPU.
        for (UINT i = 0; i < N; i++) ref[i] = init_value(i, it);
        for (UINT d = 0; d < K; d++) {
            for (UINT i = 0; i < N; i++) tmp[i] = lcg(ref[(i * 7u + 13u) % N] ^ (d + 1 + salt), ITERS) + ref[i];
            ref.swap(tmp);
        }
        uint32_t *p; CHECK(rb->Map(0, nullptr, (void **)&p));
        for (UINT s = 0; s < NS; s++) {
            char c = (char)('A' + s);
            if (which.find(c) == std::string::npos) continue;
            bool chain = c == 'F' || c == 'G';
            const uint32_t *got_p = p + (2 * s + (chain ? 1 : 0)) * N;
            UINT bad = 0, first = 0; uint32_t first_got = 0, first_want = 0;
            for (UINT y = 0; y < W; y++)
                for (UINT x = 0; x < W; x++) {
                    UINT i = slot(x, y), m = mirror(x, y);
                    uint32_t want;
                    if (chain) want = ref[i];
                    else if (c == 'A' || c == 'D') want = value(m, salt, ITERS);  // the mirrored pixel wrote our slot
                    else if (c == 'B') want = value(i, salt, ITERS);
                    else want = init_value(m, it);                                  // read before the overwrite
                    if (got_p[i] != want) {
                        if (!bad) { first = i; first_got = got_p[i]; first_want = want; }
                        bad++;
                    }
                }
            if (bad) {
                std::printf("%c iteration %u: %u of %u pixels wrong, first (%u,%u) got 0x%08x want 0x%08x\n", c, it, bad, N, first % W, first / W, first_got, first_want);
                bad_total++;
            }
        }
        rb->Unmap(0, nullptr);
    }
    if (bad_total) { std::printf("FAIL: %d wrong scenario runs\n", bad_total); return 1; }
    std::printf("PASS: scenarios %s x %u iterations\n", which.c_str(), ITER);
    return 0;
}
