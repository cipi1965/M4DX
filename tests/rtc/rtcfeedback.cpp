/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * M4DX_RT_COMPRESS's feedback check with stripped SM 5.0 DXBC (src/unix/src/rtc.rs, M4DX_DXBC_BINDINGS).
 * Two RENDER_TARGET|UNORDERED_ACCESS candidates: T (64x64) is drawn into by a pixel shader that samples T itself
 * through an SRV (a feedback draw, as HZD's history target), U (32x32) by the same shader sampling another
 * texture S. The shaders are compiled at run time (D3DCompile, vs_5_0/ps_5_0) with their reflection stripped
 * (D3DStripShader: no RDEF, as Unreal Engine 4 ships them). After the draws the test reads the RT_COMPRESS
 * profile (run with M4DX_RT_COMPRESS=2 and M4DX_RT_COMPRESS_PROFILE=<that file>):
 *   decl: T must be a feedback target and U must not (bindings read from the declarations,
 *         M4DX_DXBC_BINDINGS >= 1);
 *   any:  T must be a feedback target (U may be too: unresolved bindings count as sampling everything).
 * Usage: rtcfeedbacktest.exe <profile path> decl|any
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static const char HLSL[] =
    "Texture2D<float4> t0 : register(t0);\n"
    "float4 VSMain(uint id : SV_VertexID) : SV_Position\n"
    "{ float2 p = float2((id << 1) & 2, id & 2); return float4(p * 2.0 - 1.0, 0.5, 1.0); }\n"
    "float4 PSMain(float4 pos : SV_Position) : SV_Target\n"
    "{ return t0.Load(int3(pos.xy, 0)) * 0.5 + 0.25; }\n";

typedef HRESULT(WINAPI *D3DCompileFn)(const void *, SIZE_T, const char *, const void *, void *, const char *, const char *, UINT, UINT,
                                       ID3DBlob **, ID3DBlob **);
typedef HRESULT(WINAPI *D3DStripShaderFn)(const void *, SIZE_T, UINT, ID3DBlob **);

/* `entry` compiled for `target`, reflection stripped; empty on failure or if an RDEF part is left. */
static std::vector<char> compile_stripped(const char *entry, const char *target)
{
    HMODULE m = LoadLibraryA("d3dcompiler_47.dll");
    D3DCompileFn compile = m ? (D3DCompileFn)(void *)GetProcAddress(m, "D3DCompile") : nullptr;
    D3DStripShaderFn strip = m ? (D3DStripShaderFn)(void *)GetProcAddress(m, "D3DStripShader") : nullptr;
    std::vector<char> out;
    ID3DBlob *code = nullptr, *err = nullptr, *stripped = nullptr;
    if (!compile || !strip || FAILED(compile(HLSL, sizeof(HLSL) - 1, "rtcfeedback.hlsl", nullptr, nullptr, entry, target, 0, 0, &code, &err))) {
        std::printf("D3DCompile(%s) failed: %s\n", entry, err ? (const char *)err->GetBufferPointer() : "no d3dcompiler_47");
        return out;
    }
    /* D3DCOMPILER_STRIP_REFLECTION_DATA | D3DCOMPILER_STRIP_DEBUG_INFO */
    if (FAILED(strip(code->GetBufferPointer(), code->GetBufferSize(), 3, &stripped))) {
        std::printf("D3DStripShader(%s) failed\n", entry);
        return out;
    }
    const char *p = (const char *)stripped->GetBufferPointer();
    out.assign(p, p + stripped->GetBufferSize());
    uint32_t n = 0;
    std::memcpy(&n, p + 28, 4);
    std::string parts;
    for (uint32_t i = 0; i < n; i++) {
        uint32_t off; std::memcpy(&off, p + 32 + 4 * i, 4);
        parts += (parts.empty() ? "" : " ") + std::string(p + off, 4);
    }
    std::printf("%s %s: %zu bytes, parts %s\n", entry, target, out.size(), parts.c_str());
    if (parts.find("RDEF") != std::string::npos) out.clear();
    return out;
}

/* The profile bits (1 seen, 2 uav, 4 feedback) of the R8G8B8A8_UNORM candidate w x w, ordinal 0; -1 if absent. */
static int profile_bits(const char *path, UINT w)
{
    FILE *f = std::fopen(path, "r");
    if (!f) return -1;
    char line[256];
    int bits = -1;
    while (std::fgets(line, sizeof(line), f)) {
        unsigned dxgi, lw, lh, arr, mips, flags, ord, b;
        if (std::sscanf(line, "t %u %u %u %u %u %u %u %u", &dxgi, &lw, &lh, &arr, &mips, &flags, &ord, &b) == 8 && dxgi == 28 && lw == w && lh == w && ord == 0)
            bits = (int)b;
    }
    std::fclose(f);
    return bits;
}

int main(int argc, char **argv)
{
    if (argc < 3 || (std::strcmp(argv[2], "decl") && std::strcmp(argv[2], "any"))) { std::printf("FAIL: usage: rtcfeedbacktest.exe <profile> decl|any\n"); return 1; }
    const bool decl = !std::strcmp(argv[2], "decl");
    std::vector<char> vs = compile_stripped("VSMain", "vs_5_0"), ps = compile_stripped("PSMain", "ps_5_0");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: no stripped SM 5.0 DXBC\n"); return 1; }

    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    /* T and U: RT+UAV candidates (fully typed, single-sampled, 2D). S: a plain texture U's draw samples. */
    const UINT T = 0, U = 1, S = 2, size[3] = { 64, 32, 16 };
    ID3D12Resource *tex[3];
    for (UINT i = 0; i < 3; i++) {
        D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = size[i]; d.Height = size[i];
        d.DepthOrArraySize = 1; d.MipLevels = 1; d.Format = DXGI_FORMAT_R8G8B8A8_UNORM; d.SampleDesc.Count = 1;
        d.Flags = i == S ? D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET : D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        D3D12_RESOURCE_STATES st = i == S ? D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE : D3D12_RESOURCE_STATE_RENDER_TARGET;
        CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, st, nullptr, __uuidof(ID3D12Resource), (void **)&tex[i]));
    }
    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 2;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE rtv[2];
    for (UINT i = 0; i < 2; i++) {
        rtv[i] = rtvs->GetCPUDescriptorHandleForHeapStart(); rtv[i].ptr += i * rinc;
        dev->CreateRenderTargetView(tex[i], nullptr, rtv[i]);
    }
    /* Shader-visible heap: 0 = SRV of T (the feedback view), 1 = SRV of S. */
    D3D12_DESCRIPTOR_HEAP_DESC sh = {}; sh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; sh.NumDescriptors = 2;
    sh.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *srvs; CHECK(dev->CreateDescriptorHeap(&sh, __uuidof(ID3D12DescriptorHeap), (void **)&srvs));
    UINT sinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_GPU_DESCRIPTOR_HANDLE srv[2];
    for (UINT i = 0; i < 2; i++) {
        D3D12_CPU_DESCRIPTOR_HANDLE c = srvs->GetCPUDescriptorHandleForHeapStart(); c.ptr += i * sinc;
        srv[i] = srvs->GetGPUDescriptorHandleForHeapStart(); srv[i].ptr += i * sinc;
        dev->CreateShaderResourceView(tex[i ? S : T], nullptr, c);
    }

    /* Root signature: table { t0 }, pixel visibility. */
    D3D12_DESCRIPTOR_RANGE1 range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_ROOT_PARAMETER1 param = {};
    param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    param.DescriptorTable = { 1, &range };
    param.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 1, &param, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_GRAPHICS_PIPELINE_STATE_DESC gd = {};
    gd.pRootSignature = rs;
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
    ID3D12PipelineState *pso; CHECK(dev->CreateGraphicsPipelineState(&gd, __uuidof(ID3D12PipelineState), (void **)&pso));

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetDescriptorHeaps(1, &srvs);
    list->SetGraphicsRootSignature(rs);
    list->SetPipelineState(pso);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    const float grey[4] = { 0.5f, 0.5f, 0.5f, 1 };
    for (UINT i = 0; i < 2; i++) {
        /* T: samples T itself; U: samples S. */
        list->ClearRenderTargetView(rtv[i], grey, 0, nullptr);
        list->OMSetRenderTargets(1, &rtv[i], FALSE, nullptr);
        D3D12_VIEWPORT vp = { 0, 0, (float)size[i], (float)size[i], 0, 1 };
        D3D12_RECT sc = { 0, 0, (LONG)size[i], (LONG)size[i] };
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sc);
        list->SetGraphicsRootDescriptorTable(0, srv[i]);
        list->DrawInstanced(3, 1, 0, 0);
    }
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    /* A feedback target is written to the profile at once (rtc.rs note_feedback). */
    int bt = profile_bits(argv[1], size[T]), bu = profile_bits(argv[1], size[U]);
    std::printf("profile %s: T (64x64) bits %d, U (32x32) bits %d\n", argv[1], bt, bu);
    if (bt < 0 || !(bt & 4)) { std::printf("FAIL: T (sampled while rendered into) is not a feedback target\n"); return 1; }
    if (decl && (bu < 0 || (bu & 4))) { std::printf("FAIL: U (samples another texture) %s\n", bu < 0 ? "is not in the profile" : "is a feedback target"); return 1; }
    std::printf("PASS: feedback %s\n", decl ? "resolved from the declarations" : "found");
    return 0;
}
