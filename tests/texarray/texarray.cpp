/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Views whose array-ness differs from what the shader declares (D3D12 allows both ways: a Texture2D reads the first slice of
 * a TEXTURE2DARRAY view, a Texture2DArray reads a TEXTURE2D view as its slice 0).
 *  same   Shader and view agree, and a cleared TEXTURE2D UAV: the control, right in every mode.
 *  mixed  A Texture2D reads a one-slice array view: in Metal undefined without M4DX_TEXTURE_ARRAYS=1. An M5 Max is right all
 *         the same; an M2 Pro loses the UAV writes.
 *  reverse  A Texture2DArray reads a 2D view: M4DX doesn't handle it (right on an M5 Max).
 * Each case reads a colour texture and a depth texture (256x256, slices filled by clears: Resident Evil 4's shadow maps).
 * The depth cases copy their descriptors from a CPU heap, the colour ones create them in the shader-visible one.
 * Shaders are compiled at run time (SM 5.0 DXBC). Usage: texarraytest.exe [same|mixed|reverse] (default same and mixed)
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); std::exit(1); } } while (0)

static const char SRC[] =
    "#ifdef ARRAY\n"
    "Texture2DArray<float> t : register(t0); RWTexture2DArray<float> u : register(u1);\n"
    "#define AT(x) uint3(x, 0)\n#define LOD0 int4(1, 1, 0, 0)\n#define MID float3(0.5, 0.5, 0)\n"
    "#else\n"
    "Texture2D<float> t : register(t0); RWTexture2D<float> u : register(u1);\n"
    "#define AT(x) uint2(x)\n#define LOD0 int3(1, 1, 0)\n#define MID float2(0.5, 0.5)\n"
    "#endif\n"
    "RWByteAddressBuffer o : register(u0); SamplerState s : register(s0);\n"
    "[numthreads(1, 1, 1)] void main() {\n"
    "    o.Store3(0, asuint(float3(t.Load(LOD0), t.SampleLevel(s, MID, 0), u[AT(uint2(2, 2))])));\n"
    "    u[AT(uint2(0, 0))] = 9;\n"
    "}\n";

struct Macro { const char *name, *def; };

static ID3DBlob *compile(bool array)
{
    typedef HRESULT(WINAPI * Fn)(const void *, SIZE_T, const char *, const Macro *, void *, const char *, const char *, UINT, UINT, ID3DBlob **, ID3DBlob **);
    HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
    Fn fn = m ? (Fn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    const Macro on[] = { { "ARRAY", "1" }, { nullptr, nullptr } };
    ID3DBlob *code = nullptr, *err = nullptr;
    if (!fn || FAILED(fn(SRC, sizeof(SRC) - 1, "texarray", array ? on : nullptr, nullptr, "main", "cs_5_0", 0, 0, &code, &err))) {
        std::printf("FAIL: D3DCompile: %s\n", err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        std::exit(1);
    }
    return code;
}

static const UINT N = 4, SLICES = 3, PITCH = 256;
static ID3D12Device *dev;

static ID3D12Resource *buffer(D3D12_HEAP_TYPE type, UINT64 size, D3D12_RESOURCE_STATES st, D3D12_RESOURCE_FLAGS fl = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = type;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1;
    d.DepthOrArraySize = 1; d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = fl;
    ID3D12Resource *r;
    CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, st, nullptr, __uuidof(ID3D12Resource), (void **)&r));
    return r;
}

static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER x = {};
    x.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &x);
}

int main(int argc, char **argv)
{
    const char *only = argc > 1 ? argv[1] : "";
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {};
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE ranges[2] = { { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 0 }, { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, 1 } };
    D3D12_ROOT_PARAMETER rp = {}; rp.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; rp.DescriptorTable = { 2, ranges };
    D3D12_STATIC_SAMPLER_DESC ss = {}; ss.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    ss.AddressU = ss.AddressV = ss.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP; ss.MaxLOD = D3D12_FLOAT32_MAX;
    D3D12_ROOT_SIGNATURE_DESC rsd = { 1, &rp, 1, &ss, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    ID3D12PipelineState *pso[2];
    for (int i = 0; i < 2; i++) {
        ID3DBlob *cs = compile(i != 0);
        D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs->GetBufferPointer(), cs->GetBufferSize() };
        CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso[i]));
    }

    /* Sources and targets with one slice and with three. Slice i holds 1 + i. */
    D3D12_HEAP_PROPERTIES def = {}; def.Type = D3D12_HEAP_TYPE_DEFAULT;
    auto texture = [&](UINT slices) {
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = N; td.Height = N;
        td.DepthOrArraySize = (UINT16)slices; td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_TYPELESS; td.SampleDesc.Count = 1;
        td.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        ID3D12Resource *r; CHECK(dev->CreateCommittedResource(&def, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&r));
        return r;
    };
    ID3D12Resource *src[2] = { texture(1), texture(SLICES) }, *dst[2] = { texture(1), texture(SLICES) };
    ID3D12Resource *depth[2];
    for (int a = 0; a < 2; a++) {
        D3D12_RESOURCE_DESC td = {}; td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = td.Height = 256;
        td.DepthOrArraySize = a ? SLICES : 1; td.MipLevels = 1; td.Format = DXGI_FORMAT_R32_TYPELESS; td.SampleDesc.Count = 1;
        td.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        const D3D12_CLEAR_VALUE cv = { DXGI_FORMAT_D32_FLOAT, {} };
        CHECK(dev->CreateCommittedResource(&def, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_DEPTH_WRITE, &cv, __uuidof(ID3D12Resource), (void **)&depth[a]));
    }
    ID3D12Resource *up = buffer(D3D12_HEAP_TYPE_UPLOAD, PITCH * N * SLICES, D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *back = buffer(D3D12_HEAP_TYPE_READBACK, 512 + PITCH, D3D12_RESOURCE_STATE_COPY_DEST);
    char *m; CHECK(up->Map(0, nullptr, (void **)&m));
    for (UINT z = 0; z < SLICES; z++)
        for (UINT y = 0; y < N; y++)
            for (UINT x = 0; x < N; x++)
                ((float *)(m + PITCH * (z * N + y)))[x] = 1.0f + z;
    up->Unmap(0, nullptr);

    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 3, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 }, cd = hd;
    cd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_NONE;
    cd.NumDescriptors = 4; /* the table, and the UAV for the clear */
    ID3D12DescriptorHeap *heap, *cpu;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    CHECK(dev->CreateDescriptorHeap(&cd, __uuidof(ID3D12DescriptorHeap), (void **)&cpu));
    const UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);

    D3D12_DESCRIPTOR_HEAP_DESC dd = { D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    ID3D12DescriptorHeap *dsv; CHECK(dev->CreateDescriptorHeap(&dd, __uuidof(ID3D12DescriptorHeap), (void **)&dsv));

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    auto run = [&](const char *what) {
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: %s: fence timeout\n", what); std::exit(1); }
        CHECK(alloc->Reset());
        CHECK(list->Reset(alloc, nullptr));
    };
    for (int a = 0; a < 2; a++) {
        for (UINT z = 0; z < (a ? SLICES : 1); z++) {
            D3D12_TEXTURE_COPY_LOCATION d = {}, s = {};
            s.pResource = up; s.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            s.PlacedFootprint = { PITCH * N * z, { DXGI_FORMAT_R32_TYPELESS, N, N, 1, PITCH } };
            d.pResource = src[a]; d.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; d.SubresourceIndex = z;
            list->CopyTextureRegion(&d, 0, 0, 0, &s, nullptr);
            D3D12_DEPTH_STENCIL_VIEW_DESC vd = {}; vd.Format = DXGI_FORMAT_D32_FLOAT; vd.ViewDimension = D3D12_DSV_DIMENSION_TEXTURE2DARRAY;
            vd.Texture2DArray.FirstArraySlice = z; vd.Texture2DArray.ArraySize = 1;
            const D3D12_CPU_DESCRIPTOR_HANDLE h = dsv->GetCPUDescriptorHandleForHeapStart();
            dev->CreateDepthStencilView(depth[a], &vd, h);
            list->ClearDepthStencilView(h, D3D12_CLEAR_FLAG_DEPTH, (1.0f + z) / 8, 0, 0, nullptr);
        }
        transition(list, depth[a], D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        transition(list, src[a], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        transition(list, dst[a], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    }
    run("upload");

    struct Case { const char *name; bool shader_array, view_array; UINT res_array, slice; };
    const Case cases[] = {
        { "Texture2D, 2D view", false, false, 0, 0 },
        { "Texture2D, 2D view of an array", false, false, 1, 0 },
        { "Texture2DArray, array view", true, true, 1, 0 },
        { "Texture2DArray, one-slice array view of slice 2", true, true, 1, 2 },
        { "Texture2D, one-slice array view of slice 2", false, true, 1, 2 },
        { "Texture2D, array view of a single texture", false, true, 0, 0 },
        { "Texture2DArray, 2D view", true, false, 0, 0 },
        { "Texture2DArray, 2D view of an array", true, false, 1, 0 },
    };
    int bad = 0;
    for (int i = 0; i < 2 * (int)(sizeof(cases) / sizeof(cases[0])); i++) {
        const Case &c = cases[i / 2];
        const bool from_depth = i & 1;
        if (std::strcmp(only, c.shader_array == c.view_array ? "same" : c.shader_array ? "reverse" : "mixed") && (*only || (c.shader_array && !c.view_array)))
            continue;
        D3D12_SHADER_RESOURCE_VIEW_DESC sd = {}; sd.Format = DXGI_FORMAT_R32_FLOAT; sd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        D3D12_UNORDERED_ACCESS_VIEW_DESC ud = {}; ud.Format = DXGI_FORMAT_R32_FLOAT;
        if (c.view_array) {
            sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY; sd.Texture2DArray.MipLevels = 1;
            sd.Texture2DArray.FirstArraySlice = c.slice; sd.Texture2DArray.ArraySize = 1;
            ud.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY; ud.Texture2DArray.FirstArraySlice = c.slice; ud.Texture2DArray.ArraySize = 1;
        } else {
            sd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D; sd.Texture2D.MipLevels = 1;
            ud.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
        }
        D3D12_UNORDERED_ACCESS_VIEW_DESC od = {}; od.Format = DXGI_FORMAT_R32_TYPELESS; od.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
        od.Buffer.NumElements = 64; od.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
        const D3D12_CPU_DESCRIPTOR_HANDLE h0 = heap->GetCPUDescriptorHandleForHeapStart(), c0 = cpu->GetCPUDescriptorHandleForHeapStart();
        D3D12_CPU_DESCRIPTOR_HANDLE h = from_depth ? c0 : h0, hc = c0;
        hc.ptr += 3 * inc;
        D3D12_GPU_DESCRIPTOR_HANDLE hg = heap->GetGPUDescriptorHandleForHeapStart();
        dev->CreateShaderResourceView((from_depth ? depth : src)[c.res_array], &sd, h);
        h.ptr += inc; dev->CreateUnorderedAccessView(out, nullptr, &od, h);
        h.ptr += inc; dev->CreateUnorderedAccessView(dst[c.res_array], nullptr, &ud, h);
        dev->CreateUnorderedAccessView(dst[c.res_array], nullptr, &ud, hc);
        if (from_depth)
            dev->CopyDescriptorsSimple(3, h0, c0, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        const D3D12_GPU_DESCRIPTOR_HANDLE table = hg;
        hg.ptr += 2 * inc;
        const float five[4] = { 5, 5, 5, 5 };
        ID3D12DescriptorHeap *heaps[] = { heap };
        list->SetDescriptorHeaps(1, heaps);
        list->ClearUnorderedAccessViewFloat(hg, hc, dst[c.res_array], five, 0, nullptr);
        D3D12_RESOURCE_BARRIER ub = {}; ub.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        list->ResourceBarrier(1, &ub);
        list->SetPipelineState(pso[c.shader_array]);
        list->SetComputeRootSignature(rs);
        list->SetComputeRootDescriptorTable(0, table);
        list->Dispatch(1, 1, 1);
        transition(list, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(list, dst[c.res_array], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list->CopyBufferRegion(back, 0, out, 0, 256);
        D3D12_TEXTURE_COPY_LOCATION d = {}, s = {};
        d.pResource = back; d.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; d.PlacedFootprint = { 512, { DXGI_FORMAT_R32_TYPELESS, N, 1, 1, PITCH } };
        s.pResource = dst[c.res_array]; s.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; s.SubresourceIndex = c.slice;
        D3D12_BOX row = { 0, 0, 0, N, 1, 1 };
        list->CopyTextureRegion(&d, 0, 0, 0, &s, &row);
        transition(list, out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        transition(list, dst[c.res_array], D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        run(c.name);
        const char *px; CHECK(back->Map(0, nullptr, (void **)&px));
        float v[3], w[2]; std::memcpy(v, px, 12); std::memcpy(w, px + 512, 8);
        back->Unmap(0, nullptr);
        const float want = (1.0f + c.slice) / (from_depth ? 8 : 1);
        const bool ok = v[0] == want && v[1] == want && v[2] == 5 && w[0] == 9 && w[1] == 5;
        std::printf("%-50s %-6s %s (Load %g, Sample %g, want %g; UAV read %g, want 5; written %g %g, want 9 5)\n", c.name, from_depth ? "depth" : "colour", ok ? "ok" : "BAD", v[0], v[1], want, v[2], w[0], w[1]);
        bad += !ok;
    }
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
