/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * A settings change in a running game: every size-dependent resource is released and created again at another size.
 * The scene is GPU-driven: a compute pass culls 256 moving boxes against last frame's depth pyramid and fills a visible
 * list and the draw's indirect arguments; the boxes are drawn from that list; compute passes build the pyramid, blend a
 * history and write into the colour target; a last pass combines both. Descriptor slots, pipelines and (mode "placed")
 * the heaps are kept across a change, as games do. Each frame's picture and visible count must equal those of the same
 * frame in a new process that started at that size.
 * Usage: resizetest.exe <dir with resize_*.dxil> committed|placed
 */
#include <windows.h>
#include <d3d12.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const UINT BOXES = 256, FRAMES = 12, TABLE = 8, PASSES = 6;
enum { CULL, BOX, PYRAMID, HISTORY, MARK, LAST };
static ID3D12Device *dev;
static ID3D12CommandQueue *queue;
static ID3D12CommandAllocator *alloc;
static ID3D12GraphicsCommandList *list;
static ID3D12Fence *fence;
static HANDLE ev;
static UINT64 fence_value;
static ID3D12RootSignature *rs;
static ID3D12PipelineState *pso[PASSES];
static ID3D12CommandSignature *draws;
static ID3D12DescriptorHeap *views, *rtvs, *dsvs;
static ID3D12Resource *boxes, *zero_args;
static ID3D12Heap *target_heap, *buffer_heap;
static bool placed;
static std::string dir;

static void run()
{
    CHECK(list->Close());
    ID3D12CommandList *l[] = { list };
    queue->ExecuteCommandLists(1, l);
    CHECK(queue->Signal(fence, ++fence_value));
    CHECK(fence->SetEventOnCompletion(fence_value, ev));
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); std::exit(1); }
    CHECK(alloc->Reset());
    CHECK(list->Reset(alloc, nullptr));
}
static void barrier(ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    list->ResourceBarrier(1, &br);
}
static D3D12_RESOURCE_DESC buffer_desc(UINT64 size, D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_RESOURCE_DESC d = {};
    d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = d.DepthOrArraySize = d.MipLevels = 1;
    d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    return d;
}
static ID3D12Resource *cpu_buffer(D3D12_HEAP_TYPE type, UINT64 size, const void *data)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    const D3D12_RESOURCE_DESC d = buffer_desc(size);
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, type == D3D12_HEAP_TYPE_UPLOAD ? D3D12_RESOURCE_STATE_GENERIC_READ : D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    if (data) { void *p; CHECK(r->Map(0, nullptr, &p)); std::memcpy(p, data, size); r->Unmap(0, nullptr); }
    return r;
}

static void init()
{
    auto shader = [&](const char *entry) {
        const std::string path = dir + "/resize_" + entry + ".dxil";
        FILE *f = std::fopen(path.c_str(), "rb");
        if (!f) { std::printf("FAIL: cannot read %s\n", path.c_str()); std::exit(1); }
        std::fseek(f, 0, SEEK_END);
        auto *code = new std::vector<char>((size_t)std::ftell(f)); /* kept: the pipeline descriptions point at it */
        std::rewind(f);
        const bool ok = std::fread(code->data(), 1, code->size(), f) == code->size();
        std::fclose(f);
        if (!ok) { std::printf("FAIL: cannot read %s\n", path.c_str()); std::exit(1); }
        return D3D12_SHADER_BYTECODE{ code->data(), code->size() };
    };
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {};
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);

    D3D12_DESCRIPTOR_RANGE range[2] = { { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0, 0 }, { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 4, 0, 0, 4 } };
    D3D12_ROOT_PARAMETER param[2] = {};
    param[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; param[0].Constants = { 0, 0, 4 };
    param[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; param[1].DescriptorTable = { 2, range };
    D3D12_ROOT_SIGNATURE_DESC rd = { 2, param, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig, *err;
    CHECK(D3D12SerializeRootSignature(&rd, D3D_ROOT_SIGNATURE_VERSION_1, &sig, &err));
    CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    const struct { UINT pass; const char *entry; } cs[] = { { CULL, "Cull" }, { PYRAMID, "Pyramid" }, { HISTORY, "History" }, { MARK, "Mark" } };
    for (auto &c : cs) {
        D3D12_COMPUTE_PIPELINE_STATE_DESC d = {}; d.pRootSignature = rs; d.CS = shader(c.entry);
        CHECK(dev->CreateComputePipelineState(&d, __uuidof(ID3D12PipelineState), (void **)&pso[c.pass]));
    }
    D3D12_GRAPHICS_PIPELINE_STATE_DESC g = {};
    g.pRootSignature = rs; g.SampleMask = UINT_MAX; g.SampleDesc.Count = 1; g.NumRenderTargets = 1;
    g.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    g.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID; g.RasterizerState.CullMode = D3D12_CULL_MODE_NONE; g.RasterizerState.DepthClipEnable = TRUE;
    g.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    g.VS = shader("FullVS"); g.PS = shader("LastPS"); g.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    CHECK(dev->CreateGraphicsPipelineState(&g, __uuidof(ID3D12PipelineState), (void **)&pso[LAST]));
    g.VS = shader("BoxVS"); g.PS = shader("BoxPS"); g.RTVFormats[0] = DXGI_FORMAT_R16G16B16A16_FLOAT;
    g.DSVFormat = DXGI_FORMAT_D32_FLOAT;
    g.DepthStencilState.DepthEnable = TRUE; g.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL; g.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_LESS;
    CHECK(dev->CreateGraphicsPipelineState(&g, __uuidof(ID3D12PipelineState), (void **)&pso[BOX]));
    D3D12_INDIRECT_ARGUMENT_DESC ad = {}; ad.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
    D3D12_COMMAND_SIGNATURE_DESC csd = { sizeof(D3D12_DRAW_ARGUMENTS), 1, &ad, 0 };
    CHECK(dev->CreateCommandSignature(&csd, nullptr, __uuidof(ID3D12CommandSignature), (void **)&draws));

    D3D12_DESCRIPTOR_HEAP_DESC h = {}; h.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; h.NumDescriptors = 2 * PASSES * TABLE; h.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    CHECK(dev->CreateDescriptorHeap(&h, __uuidof(ID3D12DescriptorHeap), (void **)&views));
    h.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_NONE; h.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; h.NumDescriptors = 5;
    CHECK(dev->CreateDescriptorHeap(&h, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    h.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV; h.NumDescriptors = 1;
    CHECK(dev->CreateDescriptorHeap(&h, __uuidof(ID3D12DescriptorHeap), (void **)&dsvs));

    struct Inst { float c[2], h[2], z, col[3]; } b[BOXES];
    uint32_t s = 12345;
    auto rnd = [&] { s = s * 1664525u + 1013904223u; return (float)(s >> 8) / 16777216.0f; };
    for (UINT i = 0; i < BOXES; i++) {
        float k = i % 8 ? 0.02f + 0.05f * rnd() : 0.1f + 0.15f * rnd(); /* some big ones hide many small ones */
        b[i] = { { rnd(), rnd() }, { k, k }, (i % 8 ? 0.3f : 0.1f) + 0.6f * (float)i / BOXES, { 0.1f + rnd(), 0.1f + rnd(), 0.1f + rnd() } };
    }
    boxes = cpu_buffer(D3D12_HEAP_TYPE_UPLOAD, sizeof(b), b);
    const D3D12_DRAW_ARGUMENTS a = { 6, 0, 0, 0 };
    zero_args = cpu_buffer(D3D12_HEAP_TYPE_UPLOAD, sizeof(a), &a);
    if (placed) {
        D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 96 << 20; hd.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
        hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
        CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&target_heap));
        hd.SizeInBytes = 4 << 20; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
        CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&buffer_heap));
    }
}

/* Everything that depends on the size. */
struct Set {
    UINT w, h;
    ID3D12Resource *colour, *hist[2], *pyr, *out, *depth, *vis, *args, *back;
    UINT64 at_t = 0, at_b = 0;

    ID3D12Resource *make(const D3D12_RESOURCE_DESC &d, D3D12_RESOURCE_STATES st)
    {
        ID3D12Resource *r;
        const bool buf = d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
        D3D12_CLEAR_VALUE cv = {}; cv.Format = d.Format == DXGI_FORMAT_R32_TYPELESS ? DXGI_FORMAT_D32_FLOAT : d.Format;
        if (d.Format == DXGI_FORMAT_R32_TYPELESS) cv.DepthStencil.Depth = 1; else if (d.Format == DXGI_FORMAT_R32_FLOAT) cv.Color[0] = 1;
        if (placed) {
            UINT64 &at = buf ? at_b : at_t;
            D3D12_RESOURCE_ALLOCATION_INFO i;
            i = dev->GetResourceAllocationInfo(0, 1, &d);
            at = (at + i.Alignment - 1) / i.Alignment * i.Alignment;
            CHECK(dev->CreatePlacedResource(buf ? buffer_heap : target_heap, at, &d, st, buf ? nullptr : &cv, __uuidof(ID3D12Resource), (void **)&r));
            at += i.SizeInBytes;
            D3D12_RESOURCE_BARRIER br = {}; br.Type = D3D12_RESOURCE_BARRIER_TYPE_ALIASING; br.Aliasing.pResourceAfter = r;
            list->ResourceBarrier(1, &br);
        } else {
            D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
            CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, st, buf ? nullptr : &cv, __uuidof(ID3D12Resource), (void **)&r));
        }
        return r;
    }
    ID3D12Resource *target(DXGI_FORMAT f, UINT tw, UINT th, bool uav)
    {
        D3D12_RESOURCE_DESC d = {};
        d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = tw; d.Height = th; d.DepthOrArraySize = d.MipLevels = 1; d.Format = f; d.SampleDesc.Count = 1;
        const bool ds = f == DXGI_FORMAT_R32_TYPELESS;
        d.Flags = ds ? D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL : D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | (uav ? D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS : D3D12_RESOURCE_FLAG_NONE);
        return make(d, ds ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET);
    }
    D3D12_CPU_DESCRIPTOR_HANDLE rtv(UINT i)
    {
        D3D12_CPU_DESCRIPTOR_HANDLE c = rtvs->GetCPUDescriptorHandleForHeapStart();
        c.ptr += i * dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        return c;
    }
    UINT row() const { return (w * 4 + 255) & ~255u; }

    Set(UINT w_, UINT h_, UINT shift) : w(w_), h(h_), at_t((UINT64)shift << 20), at_b((UINT64)shift << 16)
    {
        const DXGI_FORMAT hdr = DXGI_FORMAT_R16G16B16A16_FLOAT;
        const UINT pw = (w + 7) / 8, ph = (h + 7) / 8;
        colour = target(hdr, w, h, true); hist[0] = target(hdr, w, h, true); hist[1] = target(hdr, w, h, true);
        depth = target(DXGI_FORMAT_R32_TYPELESS, w, h, false); pyr = target(DXGI_FORMAT_R32_FLOAT, pw, ph, true); out = target(DXGI_FORMAT_R8G8B8A8_UNORM, w, h, false);
        vis = make(buffer_desc(BOXES * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COMMON);
        args = make(buffer_desc(256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COMMON);
        back = cpu_buffer(D3D12_HEAP_TYPE_READBACK, (UINT64)row() * h + 256, nullptr);
        ID3D12Resource *t[5] = { colour, hist[0], hist[1], pyr, out };
        for (UINT i = 0; i < 5; i++) {
            const float c[4] = { i == 3 ? 1.f : 0.f, 0, 0, 0 };
            dev->CreateRenderTargetView(t[i], nullptr, rtv(i));
            list->ClearRenderTargetView(rtv(i), c, 0, nullptr);
        }
        D3D12_DEPTH_STENCIL_VIEW_DESC dd = {}; dd.Format = DXGI_FORMAT_D32_FLOAT; dd.ViewDimension = D3D12_DSV_DIMENSION_TEXTURE2D;
        dev->CreateDepthStencilView(depth, &dd, dsvs->GetCPUDescriptorHandleForHeapStart());
        list->ClearDepthStencilView(dsvs->GetCPUDescriptorHandleForHeapStart(), D3D12_CLEAR_FLAG_DEPTH, 1, 0, 0, nullptr);

        const UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        for (UINT p = 0; p < 2; p++) for (UINT q = 0; q < PASSES; q++) {
            auto at = [&](UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE c = views->GetCPUDescriptorHandleForHeapStart(); c.ptr += (SIZE_T)((p * PASSES + q) * TABLE + i) * inc; return c; };
            auto srv_buf = [&](UINT i, ID3D12Resource *r, UINT stride) {
                D3D12_SHADER_RESOURCE_VIEW_DESC s = {}; s.ViewDimension = D3D12_SRV_DIMENSION_BUFFER; s.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
                s.Buffer.NumElements = BOXES; s.Buffer.StructureByteStride = stride; dev->CreateShaderResourceView(r, &s, at(i)); };
            auto srv_tex = [&](UINT i, ID3D12Resource *r, DXGI_FORMAT f) {
                D3D12_SHADER_RESOURCE_VIEW_DESC s = {}; s.Format = f; s.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D; s.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
                s.Texture2D.MipLevels = 1; dev->CreateShaderResourceView(r, &s, at(i)); };
            auto uav_tex = [&](UINT i, ID3D12Resource *r, DXGI_FORMAT f) {
                D3D12_UNORDERED_ACCESS_VIEW_DESC u = {}; u.Format = f; u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D; dev->CreateUnorderedAccessView(r, nullptr, &u, at(i)); };
            srv_buf(0, boxes, 32);
            srv_tex(1, q == CULL ? pyr : q == PYRAMID ? depth : q == LAST ? hist[p] : q == HISTORY ? colour : nullptr, q == CULL || q == PYRAMID ? DXGI_FORMAT_R32_FLOAT : hdr);
            srv_tex(2, q == HISTORY ? hist[!p] : q == LAST ? colour : nullptr, hdr);
            srv_buf(3, q == BOX ? vis : nullptr, 4);
            D3D12_UNORDERED_ACCESS_VIEW_DESC u = {}; u.ViewDimension = D3D12_UAV_DIMENSION_BUFFER; u.Buffer.NumElements = BOXES; u.Buffer.StructureByteStride = 4;
            dev->CreateUnorderedAccessView(q == CULL ? vis : nullptr, nullptr, &u, at(4));
            u.Buffer.NumElements = 64;
            dev->CreateUnorderedAccessView(q == CULL ? args : nullptr, nullptr, &u, at(5));
            uav_tex(6, q == HISTORY ? hist[p] : q == MARK ? colour : nullptr, hdr);
            uav_tex(7, q == PYRAMID ? pyr : nullptr, DXGI_FORMAT_R32_FLOAT);
        }
        const D3D12_RESOURCE_STATES rt = D3D12_RESOURCE_STATE_RENDER_TARGET, sr = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE;
        barrier(hist[0], rt, sr); barrier(hist[1], rt, sr); barrier(pyr, rt, sr);
        run();
    }
    ~Set() { for (ID3D12Resource *r : { colour, hist[0], hist[1], pyr, out, depth, vis, args, back }) r->Release(); }

    /* Hash of the picture; `count`: visible boxes; `lit`: texels that aren't black. */
    uint64_t frame(UINT n, UINT *count, UINT *lit)
    {
        const D3D12_RESOURCE_STATES rt = D3D12_RESOURCE_STATE_RENDER_TARGET, sr = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE, ua = D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            common = D3D12_RESOURCE_STATE_COMMON, dst = D3D12_RESOURCE_STATE_COPY_DEST, src = D3D12_RESOURCE_STATE_COPY_SOURCE, ind = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
        const UINT p = n & 1, inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        const UINT k[4] = { w, h, n, BOXES };
        const D3D12_CPU_DESCRIPTOR_HANDLE c = rtv(0), o = rtv(4), z = dsvs->GetCPUDescriptorHandleForHeapStart();
        const float black[4] = {};
        list->SetDescriptorHeaps(1, &views);
        list->SetComputeRootSignature(rs); list->SetGraphicsRootSignature(rs);
        list->SetComputeRoot32BitConstants(0, 4, k, 0); list->SetGraphicsRoot32BitConstants(0, 4, k, 0);
        auto pass = [&](UINT q) {
            D3D12_GPU_DESCRIPTOR_HANDLE t = views->GetGPUDescriptorHandleForHeapStart(); t.ptr += (UINT64)(p * PASSES + q) * TABLE * inc;
            list->SetPipelineState(pso[q]);
            if (q == BOX || q == LAST) list->SetGraphicsRootDescriptorTable(1, t); else list->SetComputeRootDescriptorTable(1, t);
        };
        barrier(args, common, dst); list->CopyBufferRegion(args, 0, zero_args, 0, 16); barrier(args, dst, ua); barrier(vis, common, ua);
        pass(CULL); list->Dispatch(BOXES / 64, 1, 1);
        barrier(args, ua, ind); barrier(vis, ua, sr);
        const D3D12_VIEWPORT vp = { 0, 0, (float)w, (float)h, 0, 1 }; const D3D12_RECT sc = { 0, 0, (LONG)w, (LONG)h };
        list->RSSetViewports(1, &vp); list->RSSetScissorRects(1, &sc); list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->ClearRenderTargetView(c, black, 0, nullptr); list->ClearDepthStencilView(z, D3D12_CLEAR_FLAG_DEPTH, 1, 0, 0, nullptr);
        list->OMSetRenderTargets(1, &c, FALSE, &z);
        pass(BOX); list->ExecuteIndirect(draws, 1, args, 0, nullptr, 0);
        barrier(depth, D3D12_RESOURCE_STATE_DEPTH_WRITE, sr); barrier(pyr, sr, ua);
        pass(PYRAMID); list->Dispatch(((w + 7) / 8 + 7) / 8, ((h + 7) / 8 + 7) / 8, 1);
        barrier(pyr, ua, sr); barrier(depth, sr, D3D12_RESOURCE_STATE_DEPTH_WRITE);
        barrier(colour, rt, sr); barrier(hist[p], sr, ua);
        pass(HISTORY); list->Dispatch((w + 7) / 8, (h + 7) / 8, 1);
        barrier(hist[p], ua, sr); barrier(colour, sr, ua);
        pass(MARK); list->Dispatch((w + 7) / 8, (h + 7) / 8, 1);
        barrier(colour, ua, sr);
        list->OMSetRenderTargets(1, &o, FALSE, nullptr);
        pass(LAST); list->DrawInstanced(3, 1, 0, 0);
        barrier(colour, sr, rt); barrier(out, rt, src); barrier(args, ind, src);
        D3D12_TEXTURE_COPY_LOCATION s = {}, d = {};
        s.pResource = out; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        d.pResource = back; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; d.PlacedFootprint.Footprint = { DXGI_FORMAT_R8G8B8A8_UNORM, w, h, 1, row() };
        list->CopyTextureRegion(&d, 0, 0, 0, &s, nullptr);
        list->CopyBufferRegion(back, (UINT64)row() * h, args, 0, 16);
        barrier(out, src, rt); barrier(args, src, common); barrier(vis, sr, common);
        run();
        const uint8_t *m; CHECK(back->Map(0, nullptr, (void **)&m));
        uint64_t hash = 1469598103934665603ull;
        *lit = 0;
        for (UINT y = 0; y < h; y++) for (UINT x = 0; x < w; x++) {
            uint32_t v; std::memcpy(&v, m + (size_t)y * row() + x * 4, 4);
            hash = (hash ^ v) * 1099511628211ull; *lit += (v & 0xffffff) != 0;
        }
        std::memcpy(count, m + (size_t)row() * h + 4, 4);
        back->Unmap(0, nullptr);
        return hash;
    }
};

struct Result { uint64_t hash; UINT count, lit; };
static const UINT SIZES[][2] = { { 1280, 720 }, { 1920, 1080 }, { 853, 480 } };

int main(int argc, char **argv)
{
    if (argc < 3) { std::printf("FAIL: usage: resizetest.exe <dir> committed|placed\n"); return 1; }
    dir = argv[1];
    placed = !std::strcmp(argv[2], "placed");
    char tmp[MAX_PATH], path[MAX_PATH + 40];
    GetTempPathA(sizeof(tmp), tmp);
    if (argc == 5) { /* child: a fresh start at one size, results to a file */
        const UINT s = std::atoi(argv[3]);
        init();
        Set set(SIZES[s][0], SIZES[s][1], 0);
        FILE *f = std::fopen(argv[4], "wb");
        if (!f) { std::printf("FAIL: cannot write %s\n", argv[4]); return 1; }
        for (UINT n = 0; n < FRAMES; n++) { Result r; r.hash = set.frame(n, &r.count, &r.lit); std::fwrite(&r, sizeof(r), 1, f); }
        std::fclose(f);
        return 0;
    }
    Result want[3][FRAMES];
    for (UINT s = 0; s < 3; s++) {
        std::snprintf(path, sizeof(path), "%sm4dx-resize-%lu-%u.bin", tmp, GetCurrentProcessId(), s);
        char exe[MAX_PATH]; GetModuleFileNameA(nullptr, exe, sizeof(exe));
        std::string cmd = std::string("\"") + exe + "\" \"" + dir + "\" " + argv[2] + " " + std::to_string(s) + " \"" + path + "\"";
        STARTUPINFOA si = {}; si.cb = sizeof(si); PROCESS_INFORMATION pi = {};
        DWORD code = 1;
        if (!CreateProcessA(nullptr, &cmd[0], nullptr, nullptr, FALSE, 0, nullptr, nullptr, &si, &pi)) { std::printf("FAIL: CreateProcess\n"); return 1; }
        WaitForSingleObject(pi.hProcess, 60000); GetExitCodeProcess(pi.hProcess, &code);
        FILE *f = code ? nullptr : std::fopen(path, "rb");
        const bool ok = f && std::fread(want[s], sizeof(Result), FRAMES, f) == FRAMES;
        if (f) std::fclose(f);
        DeleteFileA(path);
        if (!ok) { std::printf("FAIL: fresh start at %ux%u (exit code %lu)\n", SIZES[s][0], SIZES[s][1], code); return 1; }
        const Result &l = want[s][FRAMES - 1];
        std::printf("fresh %ux%u: %u of %u boxes visible in the last frame, %u texels lit\n", SIZES[s][0], SIZES[s][1], l.count, BOXES, l.lit);
        if (l.count < 16 || l.count >= BOXES || !l.lit) { std::printf("FAIL: the scene doesn't test culling\n"); return 1; }
    }
    init();
    const UINT order[] = { 0, 1, 0, 2, 1, 2, 0, 1 };
    UINT bad = 0, step = 0;
    for (UINT s : order) {
        Set set(SIZES[s][0], SIZES[s][1], step % 3);
        for (UINT n = 0; n < FRAMES; n++) {
            Result r; r.hash = set.frame(n, &r.count, &r.lit);
            const Result &e = want[s][n];
            if ((r.hash != e.hash || r.count != e.count) && bad++ < 8)
                std::printf("  change %u (%ux%u) frame %u: %s, %u boxes (expected %u), %u lit (%u)\n", step, set.w, set.h, n, r.hash == e.hash ? "same picture" : "another picture", r.count, e.count, r.lit, e.lit);
        }
        step++;
    }
    std::printf("%s, %u sizes in a row: %u of %u frames differ from a fresh start\n%s\n", argv[2], step, bad, step * FRAMES, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
