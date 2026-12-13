/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Sampler MipLODBias (lodbias_cs.dxil): a 16x16 RGBA8 texture with 5 mips, mip m filled with 20 + 50 m, sampled
 * trilinearly at its centre, so the red value gives the LOD used: (r - 20) / 50. Samplers s0-s3 come from the
 * sampler heap with MipLODBias 0, +1, -0.5, +0.75; s4 is a static sampler with +1.5. Per sampler: SampleLevel at
 * 0, 1, 2.25 and SampleGrad with gradients for LOD 0.5 and 1. D3D12 adds the sampler's bias to the LOD of
 * both (the explicit level of SampleLevel too), then clamps to [MinLOD, MaxLOD] = [0, 4].
 * (vkd3d-proton's test_sample_instructions checks the SampleLevel rule: bias 2 and level -1 read mip 1.)
 * MSC 4.0b3's SamplerLODBias emulation (the default) adds the bias to SampleLevel but not to SampleGrad, so the
 * SampleGrad rows are checked only with the `grad` argument, which the M4DX_NATIVE_LOD_BIAS=1 run passes (the bias
 * in the Metal sampler state: Metal adds it to explicit levels and gradients alike).
 * SampleCmpLevelZero through a comparison sampler with bias +2 is printed, not checked (R32F, mip 0 = 0.25,
 * mip 1+ = 0.75, LESS_EQUAL 0.5: 0 from mip 0, 1 from a later mip): the emulation reads mip 0, the sampler-state
 * bias reads mip 2, as SampleCmpLevel(0) would (SM 6.7 defines SampleCmpLevelZero as that; no vkd3d test).
 * Usage: lodbiastest.exe <dir with lodbias_cs.dxil> [grad]
 */
#include <windows.h>
#include <d3d12.h>
#include <cmath>
#include <cstdint>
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

static ID3D12Resource *buffer(ID3D12Device *dev, D3D12_HEAP_TYPE t, UINT64 size, D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static const int kSize = 16, kMips = 5;
static const float kBias[5] = { 0.0f, 1.0f, -0.5f, 0.75f, 1.5f };
static const float kBase[5] = { 0.0f, 1.0f, 2.25f, 0.5f, 1.0f };   // SampleLevel x3, SampleGrad x2

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    bool check_grad = argc > 2 && std::strcmp(argv[2], "grad") == 0;
    auto cs = read_file(dir + "/lodbias_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read lodbias_cs.dxil\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE1 srv_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_DESCRIPTOR_RANGE1 smp_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 4, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; params[0].DescriptorTable = { 1, &srv_range };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE; params[1].DescriptorTable = { 1, &smp_range };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; params[2].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_STATIC_SAMPLER_DESC ss[2] = {};
    ss[0].Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
    ss[0].AddressU = ss[0].AddressV = ss[0].AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    ss[0].MipLODBias = kBias[4]; ss[0].MaxLOD = D3D12_FLOAT32_MAX; ss[0].ShaderRegister = 4; ss[0].ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    ss[1] = ss[0];
    ss[1].Filter = D3D12_FILTER_COMPARISON_MIN_MAG_MIP_POINT; ss[1].ComparisonFunc = D3D12_COMPARISON_FUNC_LESS_EQUAL;
    ss[1].MipLODBias = 2.0f; ss[1].ShaderRegister = 5;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 3, params, 2, ss, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    // Textures: colour (RGBA8, mip m = 20 + 50 m) and depth-like (R32F, mip 0 = 0.25, others 0.75), 5 mips each.
    D3D12_HEAP_PROPERTIES dh = {}; dh.Type = D3D12_HEAP_TYPE_DEFAULT;
    ID3D12Resource *tex[2];
    D3D12_RESOURCE_DESC td[2] = {};
    for (int t = 0; t < 2; t++) {
        td[t].Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td[t].Width = kSize; td[t].Height = kSize; td[t].DepthOrArraySize = 1;
        td[t].MipLevels = kMips; td[t].Format = t ? DXGI_FORMAT_R32_FLOAT : DXGI_FORMAT_R8G8B8A8_UNORM; td[t].SampleDesc.Count = 1;
        CHECK(dev->CreateCommittedResource(&dh, D3D12_HEAP_FLAG_NONE, &td[t], D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&tex[t]));
    }
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp[2][kMips]; UINT64 total[2];
    for (int t = 0; t < 2; t++) dev->GetCopyableFootprints(&td[t], 0, kMips, 0, fp[t], nullptr, nullptr, &total[t]);
    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, total[0] + total[1]);
    uint8_t *m; CHECK(up->Map(0, nullptr, (void **)&m));
    for (int t = 0; t < 2; t++)
        for (int mip = 0; mip < kMips; mip++) {
            const auto &f = fp[t][mip];
            uint8_t *base = m + (t ? total[0] : 0) + f.Offset;
            for (UINT y = 0; y < f.Footprint.Height; y++)
                for (UINT x = 0; x < f.Footprint.Width; x++) {
                    if (t == 0) {
                        uint8_t v = (uint8_t)(20 + 50 * mip);
                        uint8_t *p = base + y * f.Footprint.RowPitch + x * 4;
                        p[0] = v; p[1] = v; p[2] = v; p[3] = 255;
                    } else {
                        float v = mip ? 0.75f : 0.25f;
                        std::memcpy(base + y * f.Footprint.RowPitch + x * 4, &v, 4);
                    }
                }
        }
    up->Unmap(0, nullptr);
    ID3D12Resource *out = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 32 * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 32 * 4);

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 2;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE h = heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateShaderResourceView(tex[0], nullptr, h);
    h.ptr += inc;
    dev->CreateShaderResourceView(tex[1], nullptr, h);
    D3D12_DESCRIPTOR_HEAP_DESC sd = {}; sd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER; sd.NumDescriptors = 4;
    sd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *sheap; CHECK(dev->CreateDescriptorHeap(&sd, __uuidof(ID3D12DescriptorHeap), (void **)&sheap));
    UINT sinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
    for (int i = 0; i < 4; i++) {
        D3D12_SAMPLER_DESC s = {};
        s.Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
        s.AddressU = s.AddressV = s.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
        s.MipLODBias = kBias[i]; s.MaxLOD = D3D12_FLOAT32_MAX;
        D3D12_CPU_DESCRIPTOR_HANDLE sh = sheap->GetCPUDescriptorHandleForHeapStart();
        sh.ptr += i * sinc;
        dev->CreateSampler(&s, sh);
    }

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    for (int t = 0; t < 2; t++)
        for (int mip = 0; mip < kMips; mip++) {
            D3D12_TEXTURE_COPY_LOCATION dst = {}; dst.pResource = tex[t]; dst.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; dst.SubresourceIndex = mip;
            D3D12_TEXTURE_COPY_LOCATION src = {}; src.pResource = up; src.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; src.PlacedFootprint = fp[t][mip];
            if (t) src.PlacedFootprint.Offset += total[0];
            list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
        }
    D3D12_RESOURCE_BARRIER b[2] = {};
    for (int t = 0; t < 2; t++) {
        b[t].Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION; b[t].Transition.pResource = tex[t];
        b[t].Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b[t].Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST; b[t].Transition.StateAfter = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    }
    list->ResourceBarrier(2, b);
    list->SetComputeRootSignature(rs);
    ID3D12DescriptorHeap *heaps[] = { heap, sheap };
    list->SetDescriptorHeaps(2, heaps);
    list->SetComputeRootDescriptorTable(0, heap->GetGPUDescriptorHandleForHeapStart());
    list->SetComputeRootDescriptorTable(1, sheap->GetGPUDescriptorHandleForHeapStart());
    list->SetComputeRootUnorderedAccessView(2, out->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->CopyBufferRegion(rb, 0, out, 0, 32 * 4);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    float *r; CHECK(rb->Map(0, nullptr, (void **)&r));
    const char *ops[5] = { "SampleLevel 0", "SampleLevel 1", "SampleLevel 2.25", "SampleGrad 0.5", "SampleGrad 1" };
    UINT bad = 0;
    for (int s = 0; s < 5; s++)
        for (int op = 0; op < 5; op++) {
            float lod = (r[s * 5 + op] * 255.0f - 20.0f) / 50.0f;
            float want = std::fmin(std::fmax(kBase[op] + kBias[s], 0.0f), (float)(kMips - 1));
            /* 8-bit texels and LOD fractions: allow ~2/255 of the 50-step per mip. */
            bool checked = op < 3 || check_grad || kBias[s] == 0.0f;
            bool ok = !checked || std::fabs(lod - want) < 0.05f;
            std::printf("s%d bias %+5.2f %-17s lod %5.2f (expected %5.2f)%s\n", s, kBias[s], ops[op], lod, want,
                        ok ? (checked ? "" : "  (not checked)") : "  <-- wrong");
            bad += !ok;
        }
    std::printf("SampleCmpLevelZero bias +2: %.2f (0: mip 0, 1: a later mip; not checked)\n", r[25]);
    rb->Unmap(0, nullptr);
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
