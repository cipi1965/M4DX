/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * P3 test: assorted APIs engines use (no window).
 *  1. ClearUnorderedAccessViewUint on a raw buffer UAV, ClearUnorderedAccessViewFloat on an
 *     RGBA32F texture UAV (mip 1 of 2) -> readback.
 *  2. Timestamp queries: EndQuery x2 + ResolveQueryData -> monotonic, non-zero.
 *  3. ExecuteIndirect with a dispatch signature, using compute_cs.dxil (out[i] += in[i] * k).
 *  4. D3D12CreateVersionedRootSignatureDeserializer round trip.
 *  5. Heap properties of placed resources, allocation totals against offsets, 70 fences in one wait.
 *  6. DXGI answers: driver version, budget event, and a swapchain's device and refresh rate (a window that is never shown).
 * Usage: misctest.exe <dir with compute_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)
static int failures;
#define EXPECT(c) do { if (!(c)) { std::printf("  FAIL line %d: %s\n", __LINE__, #c); failures++; } } while (0)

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

static ID3D12Resource *buffer(ID3D12Device *dev, D3D12_HEAP_TYPE t, UINT64 size, D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static int api_answers(ID3D12Device *dev, ID3D12CommandQueue *queue)
{
    std::printf("resource, fence and DXGI answers\n");
    D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 1 << 20; hd.Properties.Type = D3D12_HEAP_TYPE_UPLOAD; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 4096; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *placed, *committed = buffer(dev, D3D12_HEAP_TYPE_READBACK, 4096);
    CHECK(dev->CreatePlacedResource(heap, 0, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&placed));
    D3D12_HEAP_PROPERTIES hp = {}; D3D12_HEAP_FLAGS hf = D3D12_HEAP_FLAG_NONE;
    CHECK(placed->GetHeapProperties(&hp, &hf));
    EXPECT(hp.Type == D3D12_HEAP_TYPE_UPLOAD && hf == D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS);
    CHECK(committed->GetHeapProperties(&hp, nullptr));
    EXPECT(hp.Type == D3D12_HEAP_TYPE_READBACK);
    placed->Release(); committed->Release(); heap->Release();

    ID3D12Device4 *dev4; CHECK(dev->QueryInterface(__uuidof(ID3D12Device4), (void **)&dev4));
    D3D12_RESOURCE_DESC two[2] = {};
    two[0].Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; two[0].Width = two[0].Height = 64; two[0].DepthOrArraySize = 1; two[0].MipLevels = 1;
    two[0].Format = DXGI_FORMAT_R8G8B8A8_UNORM; two[0].SampleDesc.Count = 4; two[0].Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    two[1] = bd;
    D3D12_RESOURCE_ALLOCATION_INFO1 in[2] = {}; D3D12_RESOURCE_ALLOCATION_INFO all;
    dev4->GetResourceAllocationInfo1(&all, 0, 2, two, in);
    std::printf("  total %llu, last offset %llu + %llu\n", (unsigned long long)all.SizeInBytes, (unsigned long long)in[1].Offset, (unsigned long long)in[1].SizeInBytes);
    EXPECT(all.SizeInBytes >= in[1].Offset + in[1].SizeInBytes);
    dev4->Release();

    ID3D12Device1 *dev1; CHECK(dev->QueryInterface(__uuidof(ID3D12Device1), (void **)&dev1));
    const UINT N = 70;
    std::vector<ID3D12Fence *> f(N); std::vector<UINT64> v(N, 1);
    for (auto &x : f) CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&x));
    HANDLE e_all = CreateEventW(nullptr, TRUE, FALSE, nullptr), e_any = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    CHECK(dev1->SetEventOnMultipleFenceCompletion(f.data(), v.data(), N, D3D12_MULTIPLE_FENCE_WAIT_FLAG_ALL, e_all));
    CHECK(dev1->SetEventOnMultipleFenceCompletion(f.data(), v.data(), N, D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY, e_any));
    EXPECT(WaitForSingleObject(e_any, 50) == WAIT_TIMEOUT);
    f[N - 1]->Signal(1);
    EXPECT(WaitForSingleObject(e_any, 5000) == WAIT_OBJECT_0);
    EXPECT(WaitForSingleObject(e_all, 50) == WAIT_TIMEOUT);
    for (auto *x : f) x->Signal(1);
    EXPECT(WaitForSingleObject(e_all, 5000) == WAIT_OBJECT_0);
    for (auto *x : f) x->Release();
    dev1->Release();

    IDXGIFactory4 *fac; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&fac));
    IDXGIAdapter1 *a1; CHECK(fac->EnumAdapters1(0, &a1));
    IDXGIAdapter3 *a3; CHECK(a1->QueryInterface(__uuidof(IDXGIAdapter3), (void **)&a3));
    LARGE_INTEGER ver = {};
    EXPECT(a3->CheckInterfaceSupport(__uuidof(IDXGIDevice), &ver) == S_OK && ver.QuadPart);
    EXPECT(a3->CheckInterfaceSupport(__uuidof(ID3D12Device), &ver) == DXGI_ERROR_UNSUPPORTED);
    HANDLE budget = CreateEventW(nullptr, TRUE, FALSE, nullptr); DWORD cookie = 0;
    EXPECT(a3->RegisterVideoMemoryBudgetChangeNotificationEvent(budget, &cookie) == S_OK && cookie && WaitForSingleObject(budget, 0) == WAIT_OBJECT_0);
    a3->UnregisterVideoMemoryBudgetChangeNotification(cookie);

    HWND hwnd = CreateWindowW(L"STATIC", L"M4DX answers (hidden)", WS_OVERLAPPEDWINDOW, 0, 0, 320, 240, nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
    DXGI_SWAP_CHAIN_DESC1 sd = {}; sd.Width = 320; sd.Height = 240; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = 2; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    DXGI_SWAP_CHAIN_FULLSCREEN_DESC fd = {}; fd.RefreshRate = { 120000, 1001 }; fd.Windowed = TRUE;
    IDXGISwapChain1 *sc; CHECK(fac->CreateSwapChainForHwnd(queue, hwnd, &sd, &fd, nullptr, &sc));
    ID3D12Device *got = nullptr; ID3D12CommandQueue *gq = nullptr;
    EXPECT(sc->GetDevice(__uuidof(ID3D12Device), (void **)&got) == S_OK && got == dev);
    EXPECT(sc->GetDevice(__uuidof(ID3D12CommandQueue), (void **)&gq) == S_OK && gq == queue);
    if (got) got->Release();
    if (gq) gq->Release();
    DXGI_SWAP_CHAIN_FULLSCREEN_DESC back = {}; DXGI_SWAP_CHAIN_DESC old = {};
    CHECK(sc->GetFullscreenDesc(&back)); CHECK(sc->GetDesc(&old));
    EXPECT(back.RefreshRate.Numerator == 120000 && back.RefreshRate.Denominator == 1001 && back.Windowed);
    EXPECT(old.BufferDesc.RefreshRate.Numerator == 120000 && old.Windowed);
    sc->Release(); DestroyWindow(hwnd); a3->Release(); a1->Release(); fac->Release();
    return 0;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/compute_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read %s/compute_cs.dxil\n", dir.c_str()); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    auto submit_and_wait = [&]() -> bool {
        if (FAILED(list->Close())) return false;
        ID3D12CommandList *l[] = { list };
        queue->ExecuteCommandLists(1, l);
        queue->Signal(fence, ++fv);
        fence->SetEventOnCompletion(fv, ev);
        return WaitForSingleObject(ev, 5000) == WAIT_OBJECT_0;
    };

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 8;
    ID3D12DescriptorHeap *cpu_heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&cpu_heap));
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *gpu_heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&gpu_heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);

    /* 1. UAV clears */
    std::printf("UAV clears\n");
    const UINT N = 256;
    ID3D12Resource *ubuf = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, N * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 64 * 1024);
    D3D12_UNORDERED_ACCESS_VIEW_DESC uv = {};
    uv.Format = DXGI_FORMAT_R32_TYPELESS; uv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    uv.Buffer.NumElements = N; uv.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    D3D12_CPU_DESCRIPTOR_HANDLE c0 = cpu_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateUnorderedAccessView(ubuf, nullptr, &uv, c0);
    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 16; td.Height = 16; td.DepthOrArraySize = 1; td.MipLevels = 2;
    td.Format = DXGI_FORMAT_R32G32B32A32_FLOAT; td.SampleDesc.Count = 1; td.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *tex; CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, nullptr, __uuidof(ID3D12Resource), (void **)&tex));
    D3D12_UNORDERED_ACCESS_VIEW_DESC tv = {};
    tv.Format = DXGI_FORMAT_R32G32B32A32_FLOAT; tv.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D; tv.Texture2D.MipSlice = 1;
    D3D12_CPU_DESCRIPTOR_HANDLE c1 = { c0.ptr + inc };
    dev->CreateUnorderedAccessView(tex, nullptr, &tv, c1);
    const UINT uval[4] = { 0xdeadbeef, 0, 0, 0 };
    const float fval[4] = { 0.25f, 0.5f, 0.75f, 1.0f };
    list->ClearUnorderedAccessViewUint({ 0 }, c0, ubuf, uval, 0, nullptr);
    list->ClearUnorderedAccessViewFloat({ 0 }, c1, tex, fval, 0, nullptr);
    list->CopyBufferRegion(rb, 0, ubuf, 0, N * 4);
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.pResource = tex; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = 1;
    dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    dst.PlacedFootprint.Offset = 4096;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R32G32B32A32_FLOAT, 8, 8, 1, 256 };
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    if (!submit_and_wait()) { std::printf("FAIL: timeout\n"); return 1; }
    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    for (UINT i = 0; i < N; i++) bad += ((uint32_t *)m)[i] != 0xdeadbeef;
    std::printf("  buffer: %u of %u words wrong (word0 = 0x%08x)\n", bad, N, ((uint32_t *)m)[0]);
    EXPECT(bad == 0);
    const float *t = (const float *)(m + 4096 + 7 * 256 + 7 * 16);
    std::printf("  texture mip 1 texel (7,7) = %g %g %g %g\n", t[0], t[1], t[2], t[3]);
    EXPECT(t[0] == 0.25f && t[1] == 0.5f && t[2] == 0.75f && t[3] == 1.0f);
    rb->Unmap(0, nullptr);

    /* 1b. The same clears through copies of the descriptors: engines create views in a staging heap and copy them. */
    std::printf("UAV clears through copied descriptors\n");
    D3D12_CPU_DESCRIPTOR_HANDLE c4 = { c0.ptr + 4 * inc }, c5 = { c0.ptr + 5 * inc };
    dev->CopyDescriptorsSimple(1, c4, c0, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    const UINT one = 1;
    dev->CopyDescriptors(1, &c5, &one, 1, &c1, &one, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    const UINT uval2[4] = { 0x12345678, 0, 0, 0 };
    const float fval2[4] = { 4.0f, 3.0f, 2.0f, 1.0f };
    alloc->Reset();
    list->Reset(alloc, nullptr);
    list->ClearUnorderedAccessViewUint({ 0 }, c4, ubuf, uval2, 0, nullptr);
    list->ClearUnorderedAccessViewFloat({ 0 }, c5, tex, fval2, 0, nullptr);
    list->CopyBufferRegion(rb, 0, ubuf, 0, N * 4);
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    if (!submit_and_wait()) { std::printf("FAIL: timeout\n"); return 1; }
    CHECK(rb->Map(0, nullptr, (void **)&m));
    bad = 0;
    for (UINT i = 0; i < N; i++) bad += ((uint32_t *)m)[i] != 0x12345678;
    std::printf("  buffer: %u of %u words wrong (word0 = 0x%08x)\n", bad, N, ((uint32_t *)m)[0]);
    EXPECT(bad == 0);
    t = (const float *)(m + 4096 + 7 * 256 + 7 * 16);
    std::printf("  texture mip 1 texel (7,7) = %g %g %g %g\n", t[0], t[1], t[2], t[3]);
    EXPECT(t[0] == 4.0f && t[1] == 3.0f && t[2] == 2.0f && t[3] == 1.0f);
    rb->Unmap(0, nullptr);

    /* 1c. A structured UAV with a counter, elements 8..23 of 8 bytes, through a copy: only its own bytes change. */
    D3D12_CPU_DESCRIPTOR_HANDLE c6 = { c0.ptr + 6 * inc }, c7 = { c0.ptr + 7 * inc };
    ID3D12Resource *count = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    D3D12_UNORDERED_ACCESS_VIEW_DESC stv = {};
    stv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    stv.Buffer.FirstElement = 8; stv.Buffer.NumElements = 16; stv.Buffer.StructureByteStride = 8;
    dev->CreateUnorderedAccessView(ubuf, count, &stv, c6);
    dev->CopyDescriptorsSimple(1, c7, c6, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    const UINT uval3[4] = { 0x0badf00d, 0, 0, 0 };
    alloc->Reset();
    list->Reset(alloc, nullptr);
    list->ClearUnorderedAccessViewUint({ 0 }, c7, ubuf, uval3, 0, nullptr);
    list->CopyBufferRegion(rb, 0, ubuf, 0, N * 4);
    if (!submit_and_wait()) { std::printf("FAIL: timeout\n"); return 1; }
    CHECK(rb->Map(0, nullptr, (void **)&m));
    bad = 0;
    for (UINT i = 0; i < N; i++) bad += ((uint32_t *)m)[i] != (i >= 16 && i < 48 ? 0x0badf00d : 0x12345678);
    std::printf("  structured with counter: %u of %u words wrong\n", bad, N);
    EXPECT(bad == 0);
    rb->Unmap(0, nullptr);

    /* 2. timestamps */
    std::printf("timestamp queries\n");
    D3D12_QUERY_HEAP_DESC qhd = { D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2, 0 };
    ID3D12QueryHeap *qh; CHECK(dev->CreateQueryHeap(&qhd, __uuidof(ID3D12QueryHeap), (void **)&qh));
    alloc->Reset();
    list->Reset(alloc, nullptr);
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0);
    list->ClearUnorderedAccessViewUint({ 0 }, c0, ubuf, uval, 0, nullptr);
    list->EndQuery(qh, D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, rb, 8192);
    if (!submit_and_wait()) { std::printf("FAIL: timeout\n"); return 1; }
    CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT64 t0 = ((UINT64 *)(m + 8192))[0], t1 = ((UINT64 *)(m + 8192))[1];
    rb->Unmap(0, nullptr);
    UINT64 freq = 0; queue->GetTimestampFrequency(&freq);
    std::printf("  t0 %llu t1 %llu (freq %llu)\n", (unsigned long long)t0, (unsigned long long)t1, (unsigned long long)freq);
    EXPECT(t0 != 0 && t1 >= t0 && freq != 0);

    /* 3. ExecuteIndirect dispatch */
    std::printf("ExecuteIndirect dispatch\n");
    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS; params[0].Constants = { 0, 0, 1 };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; params[1].DescriptorTable = { 1, &srv_range };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));
    D3D12_INDIRECT_ARGUMENT_DESC arg = {}; arg.Type = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH;
    D3D12_COMMAND_SIGNATURE_DESC csd = { sizeof(D3D12_DISPATCH_ARGUMENTS), 1, &arg, 0 };
    ID3D12CommandSignature *csig; CHECK(dev->CreateCommandSignature(&csd, nullptr, __uuidof(ID3D12CommandSignature), (void **)&csig));
    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 4096);
    CHECK(up->Map(0, nullptr, (void **)&m));
    for (UINT i = 0; i < N; i++) ((uint32_t *)m)[i] = i + 1;
    D3D12_DISPATCH_ARGUMENTS da = { N / 64, 1, 1 };
    std::memcpy(m + 2048, &da, sizeof(da));
    up->Unmap(0, nullptr);
    ID3D12Resource *in = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, N * 4);
    D3D12_SHADER_RESOURCE_VIEW_DESC sv = {};
    sv.ViewDimension = D3D12_SRV_DIMENSION_BUFFER; sv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    sv.Buffer.NumElements = N; sv.Buffer.StructureByteStride = 4;
    dev->CreateShaderResourceView(in, &sv, gpu_heap->GetCPUDescriptorHandleForHeapStart());
    alloc->Reset();
    list->Reset(alloc, pso);
    list->CopyBufferRegion(in, 0, up, 0, N * 4);
    const UINT zero[4] = { 0, 0, 0, 0 };
    list->ClearUnorderedAccessViewUint({ 0 }, c0, ubuf, zero, 0, nullptr);
    list->SetComputeRootSignature(rs);
    list->SetDescriptorHeaps(1, &gpu_heap);
    list->SetComputeRootDescriptorTable(1, gpu_heap->GetGPUDescriptorHandleForHeapStart());
    list->SetComputeRootUnorderedAccessView(2, ubuf->GetGPUVirtualAddress());
    list->SetComputeRoot32BitConstant(0, 3, 0);
    list->ExecuteIndirect(csig, 1, up, 2048, nullptr, 0);
    list->CopyBufferRegion(rb, 0, ubuf, 0, N * 4);
    if (!submit_and_wait()) { std::printf("FAIL: timeout\n"); return 1; }
    CHECK(rb->Map(0, nullptr, (void **)&m));
    bad = 0;
    for (UINT i = 0; i < N; i++) bad += ((uint32_t *)m)[i] != 3 * (i + 1);
    std::printf("  %u of %u wrong (out[0] = %u, expect 3)\n", bad, N, ((uint32_t *)m)[0]);
    EXPECT(bad == 0);
    rb->Unmap(0, nullptr);

    /* 4. deserializer */
    std::printf("root signature deserializer\n");
    ID3D12VersionedRootSignatureDeserializer *ds = nullptr;
    CHECK(D3D12CreateVersionedRootSignatureDeserializer(sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12VersionedRootSignatureDeserializer), (void **)&ds));
    const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *v = ds->GetUnconvertedRootSignatureDesc();
    EXPECT(v && v->Version == D3D_ROOT_SIGNATURE_VERSION_1_1 && v->Desc_1_1.NumParameters == 3 &&
           v->Desc_1_1.pParameters[2].ParameterType == D3D12_ROOT_PARAMETER_TYPE_UAV);
    const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *v10 = nullptr;
    CHECK(ds->GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_0, &v10));
    EXPECT(v10->Desc_1_0.NumParameters == 3 && v10->Desc_1_0.pParameters[1].DescriptorTable.NumDescriptorRanges == 1);
    ds->Release();

    if (api_answers(dev, queue)) return 1;

    std::printf("%s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures ? 1 : 0;
}
