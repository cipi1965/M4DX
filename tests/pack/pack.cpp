/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Half-float conversion intrinsics (f32tof16, f16tof32) and the R11G11B10 packing MiniEngine
 * uses for its post-processing fallback, on runtime values (pack_cs.dxil). Compared with a CPU
 * reference (within one ulp: MSC truncates); an R11G11B10 round trip must stay within the format's precision.
 * Usage: packtest.exe <dir with pack_cs.dxil>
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

/* IEEE half from float, round to nearest even (what f32tof16 does for normal values). */
static uint32_t to_half(float f)
{
    uint32_t x; std::memcpy(&x, &f, 4);
    uint32_t sign = (x >> 16) & 0x8000;
    int e = (int)((x >> 23) & 0xff) - 127 + 15;
    uint32_t m = x & 0x7fffff;
    if (e <= 0) return sign; /* tests use normal values only */
    uint32_t h = sign | (uint32_t)e << 10 | m >> 13;
    uint32_t rest = m & 0x1fff;
    if (rest > 0x1000 || (rest == 0x1000 && (h & 1))) h++;
    return h;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/pack_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read pack_cs.dxil\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_ROOT_PARAMETER1 params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV; params[0].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV; params[1].Descriptor = { 0, 0, D3D12_ROOT_DESCRIPTOR_FLAG_NONE };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    const float in[4][4] = {
        { 0.2f, 0.3f, 0.4f, 0.5f }, { 0.8f, 0.6f, 0.4f, 1.5f }, { 1.0f, 2.0f, 4.0f, 0.125f }, { 0.01f, 100.0f, 7.5f, 3.0f },
    };
    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, sizeof(in));
    void *m; CHECK(up->Map(0, nullptr, &m)); std::memcpy(m, in, sizeof(in)); up->Unmap(0, nullptr);
    ID3D12Resource *out = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 8 * 16, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 8 * 16);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetComputeRootSignature(rs);
    list->SetComputeRootShaderResourceView(0, up->GetGPUVirtualAddress());
    list->SetComputeRootUnorderedAccessView(1, out->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    list->CopyBufferRegion(rb, 0, out, 0, 8 * 16);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    uint32_t *r; CHECK(rb->Map(0, nullptr, (void **)&r));
    UINT bad = 0;
    for (int i = 0; i < 4; i++) {
        const uint32_t *a = r + i * 8, *b = a + 4;
        /* MSC 4.0b3 truncates where D3D hardware rounds to nearest: allow one ulp. */
        for (int k = 0; k < 3; k++)
            if (a[k] != to_half(in[i][k]) && a[k] + 1 != to_half(in[i][k])) {
                std::printf("  f32tof16(%g) = 0x%04x, expected 0x%04x\n", in[i][k], a[k], to_half(in[i][k]));
                bad++;
            }
        for (int k = 0; k < 3; k++) {
            float g; std::memcpy(&g, &b[k], 4);
            float tol = in[i][k] * (k == 2 ? 1.0f / 32 : 1.0f / 64);
            if (!(std::fabs(g - in[i][k]) <= tol)) {
                std::printf("  r11g11b10 round trip of %g (channel %d, packed 0x%08x) = %g\n", in[i][k], k, a[3], g);
                bad++;
            }
        }
        float w; std::memcpy(&w, &b[3], 4);
        if (w != in[i][3]) { std::printf("  f16tof32(f32tof16(%g)) = %g\n", in[i][3], w); bad++; }
    }
    rb->Unmap(0, nullptr);
    std::printf("pack: %u wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
