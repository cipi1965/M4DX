/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* FSR 2 -> Metal temporal scaler. One DLL that answers for both modules of the FidelityFX FSR 2 SDK, the API
 * (ffx_fsr2_api_x64.dll) and its D3D12 backend (ffx_fsr2_api_dx12_x64.dll), and for games that build them as Unreal
 * modules (e.g. <Game>-FFXFSR2Api-Win64-Shipping.dll / <Game>-FFXFSR2D3D12-Win64-Shipping.dll, which also export
 * InitializeModule). Install a copy under each name the game loads. ffxFsr2ContextDispatch records M4DX_OP_UPSCALE
 * into the game's command list (IM4DXCommandListExt, as M4DX's nvngx.dll does for DLSS); the unix side runs it on
 * MetalFX (src/unix/src/upscale.rs). Written from the public FSR 2 API (function names and documented parameters); no
 * AMD code. FSR 2 linked into a game's executable is not covered.
 *
 * Structure layouts: FfxFsr2ContextDescription starts { uint32 flags; {u32,u32} maxRenderSize; {u32,u32} displaySize }
 * in every 2.x release. FfxFsr2DispatchDescription starts { void *commandList; FfxResource color, depth,
 * motionVectors, exposure, reactive, transparencyAndComposition, output; float2 jitterOffset; float2
 * motionVectorScale; u32x2 renderSize; bool enableSharpening; float sharpness, frameTimeDelta, preExposure; bool reset;
 * ... }, and every FfxResource starts with the resource pointer, but sizeof(FfxResource) differs between releases.
 * So the stride is found per context from the dispatch itself: the colour, depth, motion-vector and output pointers
 * must all be live M4DX resources (same vtable as the colour, readable memory), checked without calling into them.
 *
 * M4DX_FSR_LOG=1 logs every call. */
#include <windows.h>
#include <d3d12.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <mutex>

#include "m4dx_private.h"
#include "m4dx/unixcalls.h"

typedef int32_t FfxErrorCode;
enum : int32_t {
    FFX_OK = 0,
    FFX_ERROR_INVALID_POINTER = (int32_t)0x80000000,
    FFX_ERROR_INVALID_ARGUMENT = (int32_t)0x80000005,
    FFX_ERROR_BACKEND_API_ERROR = (int32_t)0x8000000c,
};
/* FfxFsr2InitializationFlagBits */
enum {
    FSR2_HDR = 1 << 0,
    FSR2_DISPLAY_RES_MV = 1 << 1,
    FSR2_MV_JITTER_CANCELLATION = 1 << 2,
    FSR2_DEPTH_INVERTED = 1 << 3,
    FSR2_DEPTH_INFINITE = 1 << 4,
    FSR2_AUTO_EXPOSURE = 1 << 5,
    FSR2_DYNAMIC_RESOLUTION = 1 << 6,
};
/* FfxFsr2QualityMode */
enum { FSR2_QUALITY = 1, FSR2_BALANCED = 2, FSR2_PERFORMANCE = 3, FSR2_ULTRA_PERFORMANCE = 4 };

static bool log_on()
{
    static int v = -1;
    if (v < 0) {
        const char *e = getenv("M4DX_FSR_LOG");
        v = e && *e && strcmp(e, "0") != 0;
    }
    return v != 0;
}
#define FLOG(...)                                           \
    do {                                                    \
        if (log_on()) {                                     \
            fprintf(stderr, "m4dx: fsr2: " __VA_ARGS__);    \
            fflush(stderr);                                 \
        }                                                   \
    } while (0)

#define FLOG_FEW(...)                                       \
    do {                                                    \
        static int n_;                                      \
        if (n_ < 3) {                                       \
            n_++;                                           \
            FLOG(__VA_ARGS__);                              \
        }                                                   \
    } while (0)

/* ---------------------------------------------------------------- contexts */

/* Written into the game's FfxFsr2Context (an opaque uint32_t array of FFX_FSR2_CONTEXT_SIZE, far larger than this). */
struct CtxTag {
    uint32_t magic;
    uint32_t id;
};
static const uint32_t CTX_MAGIC = 0x4d344658; /* "XF4M" */

struct Ctx {
    uint32_t id;
    uint32_t flags;
    uint32_t max_w, max_h, disp_w, disp_h;
    size_t stride; /* sizeof(FfxResource) in the game's build, 0 = not found yet */
};
static std::mutex g_lock;
static std::map<uint32_t, Ctx> g_ctx;
static uint32_t g_next = 1;

static bool readable(const void *p, size_t n)
{
    if (!p || (uintptr_t)p < 0x10000)
        return false;
    MEMORY_BASIC_INFORMATION mbi;
    if (!VirtualQuery(p, &mbi, sizeof(mbi)) || mbi.State != MEM_COMMIT)
        return false;
    if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD))
        return false;
    return (uintptr_t)p + n <= (uintptr_t)mbi.BaseAddress + mbi.RegionSize;
}

/* The vtable pointer of a COM object, or null if `p` isn't readable memory. */
static const void *vtbl(const void *p)
{
    if (!readable(p, sizeof(void *)))
        return nullptr;
    return *(const void *const *)p;
}

static void *res_at(const uint8_t *desc, size_t stride, int index)
{
    return *(void *const *)(desc + 8 + stride * (size_t)index);
}

/* sizeof(FfxResource) for this dispatch: colour (index 0), depth (1), motion vectors (2) and output (6) are
 * required and are M4DX resources; exposure (3), reactive (4) and transparency (5) are optional (null or M4DX). */
static size_t find_stride(const uint8_t *desc)
{
    const void *color = res_at(desc, 0, 0);
    const void *vt = vtbl(color);
    if (!vt)
        return 0;
    for (size_t s = 32; s <= 512; s += 8) {
        if (!readable(desc + 8, s * 7 + 64))
            break;
        bool ok = true;
        for (int i : {1, 2, 6}) {
            const void *r = res_at(desc, s, i);
            if (r == color || vtbl(r) != vt) {
                ok = false;
                break;
            }
        }
        for (int i : {3, 4, 5}) {
            const void *r = res_at(desc, s, i);
            if (ok && r && vtbl(r) != vt)
                ok = false;
        }
        if (ok)
            return s;
    }
    return 0;
}

static uint64_t handle_of(void *res)
{
    if (!res)
        return 0;
    IM4DXUnixObject *u = nullptr;
    if (FAILED(static_cast<IUnknown *>(res)->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u)))
        return 0;
    uint64_t h = u->UnixHandle();
    u->Release();
    return h;
}

static float ratio_of(int q)
{
    switch (q) {
    case FSR2_QUALITY: return 1.5f;
    case FSR2_BALANCED: return 1.7f;
    case FSR2_PERFORMANCE: return 2.0f;
    case FSR2_ULTRA_PERFORMANCE: return 3.0f;
    default: return 0.0f;
    }
}

static float halton(int index, int base)
{
    float f = 1.0f, r = 0.0f;
    for (int i = index; i > 0; i /= base) {
        f /= (float)base;
        r += f * (float)(i % base);
    }
    return r;
}

/* Unreal's IModuleInterface, for games that ship the SDK as Unreal modules: InitializeModule returns an object whose
 * vtable is { scalar deleting destructor, StartupModule, PreUnloadCallback, PostLoadCallback, ShutdownModule,
 * SupportsDynamicReloading, SupportsAutomaticShutdown, IsGameModule } (MSVC layout, no overloads). Static: the
 * destructor never frees. */
static void *__cdecl mod_dtor(void *self, unsigned) { return self; }
static void __cdecl mod_nop(void *) {}
static bool __cdecl mod_false(void *) { return false; }
static bool __cdecl mod_true(void *) { return true; }
static void *const g_mod_vtbl[8] = {(void *)&mod_dtor, (void *)&mod_nop, (void *)&mod_nop, (void *)&mod_nop,
                                    (void *)&mod_nop, (void *)&mod_false, (void *)&mod_true, (void *)&mod_false};
static struct {
    void *const *vtbl;
} g_module = {g_mod_vtbl};

/* Only the first field of FfxResource (the resource) is known across releases. */
struct FfxResHead {
    void *resource;
};

extern "C" {

#define FFX_EXPORT __declspec(dllexport)

FFX_EXPORT void *InitializeModule(void)
{
    FLOG("InitializeModule (Unreal module)\n");
    return &g_module;
}

/* ---- API module */

FFX_EXPORT FfxErrorCode ffxFsr2ContextCreate(void *context, const void *desc)
{
    if (!context || !desc)
        return FFX_ERROR_INVALID_POINTER;
    const uint32_t *d = (const uint32_t *)desc;
    Ctx c = {};
    c.flags = d[0];
    c.max_w = d[1];
    c.max_h = d[2];
    c.disp_w = d[3];
    c.disp_h = d[4];
    {
        std::lock_guard<std::mutex> g(g_lock);
        c.id = g_next++;
        g_ctx[c.id] = c;
    }
    CtxTag *t = (CtxTag *)context;
    t->magic = CTX_MAGIC;
    t->id = c.id;
    fprintf(stderr, "m4dx: fsr2: context %u: max render %ux%u -> display %ux%u, flags 0x%x (MetalFX temporal)\n", c.id, c.max_w, c.max_h,
            c.disp_w, c.disp_h, c.flags);
    return FFX_OK;
}

static Ctx *lookup(void *context)
{
    const CtxTag *t = (const CtxTag *)context;
    if (!t || t->magic != CTX_MAGIC)
        return nullptr;
    auto it = g_ctx.find(t->id);
    return it == g_ctx.end() ? nullptr : &it->second;
}

FFX_EXPORT FfxErrorCode ffxFsr2ContextDestroy(void *context)
{
    std::lock_guard<std::mutex> g(g_lock);
    Ctx *c = lookup(context);
    if (!c)
        return FFX_ERROR_INVALID_POINTER;
    FLOG("context %u destroyed\n", c->id);
    g_ctx.erase(c->id);
    ((CtxTag *)context)->magic = 0;
    return FFX_OK;
}

FFX_EXPORT FfxErrorCode ffxFsr2ContextDispatch(void *context, const void *desc_)
{
    if (!context || !desc_)
        return FFX_ERROR_INVALID_POINTER;
    const uint8_t *desc = (const uint8_t *)desc_;
    Ctx c;
    {
        std::lock_guard<std::mutex> g(g_lock);
        Ctx *p = lookup(context);
        if (!p)
            return FFX_ERROR_INVALID_POINTER;
        if (!p->stride) {
            p->stride = find_stride(desc);
            if (p->stride)
                fprintf(stderr, "m4dx: fsr2: context %u: FfxResource is %zu bytes in this build\n", p->id, p->stride);
        }
        c = *p;
    }
    if (!c.stride) {
        static int warned;
        if (warned++ < 4)
            fprintf(stderr, "m4dx: fsr2: dispatch: can't lay out the dispatch description (inputs not M4DX resources?)\n");
        return FFX_ERROR_INVALID_ARGUMENT;
    }
    const size_t S = c.stride;
    const uint8_t *tail = desc + 8 + S * 7;
    float jx, jy, mvx, mvy, sharp, pre;
    uint32_t rw, rh;
    memcpy(&jx, tail + 0, 4);
    memcpy(&jy, tail + 4, 4);
    memcpy(&mvx, tail + 8, 4);
    memcpy(&mvy, tail + 12, 4);
    memcpy(&rw, tail + 16, 4);
    memcpy(&rh, tail + 20, 4);
    bool sharpen = tail[24] != 0;
    memcpy(&sharp, tail + 28, 4);
    memcpy(&pre, tail + 36, 4);
    bool reset = tail[40] != 0;

    m4dx_cmd_upscale u = {};
    u.feature = 0x80000000u | c.id; /* apart from nvngx's feature ids */
    u.color = handle_of(res_at(desc, S, 0));
    u.depth = handle_of(res_at(desc, S, 1));
    u.motion = handle_of(res_at(desc, S, 2));
    u.exposure = (c.flags & FSR2_AUTO_EXPOSURE) ? 0 : handle_of(res_at(desc, S, 3));
    u.output = handle_of(res_at(desc, S, 6));
    u.jitter_x = jx;
    u.jitter_y = jy;
    u.mv_scale_x = mvx;
    u.mv_scale_y = mvy;
    u.pre_exposure = pre > 0 ? pre : 1.0f;
    u.sharpness = sharpen ? sharp : 0.0f;
    u.in_w = c.max_w;
    u.in_h = c.max_h;
    u.out_w = c.disp_w;
    u.out_h = c.disp_h;
    u.content_w = rw;
    u.content_h = rh;
    uint32_t fl = 0;
    if (c.flags & FSR2_HDR)
        fl |= M4DX_UPSCALE_HDR;
    if (!(c.flags & FSR2_DISPLAY_RES_MV))
        fl |= M4DX_UPSCALE_MV_LOW_RES;
    if (c.flags & FSR2_MV_JITTER_CANCELLATION)
        fl |= M4DX_UPSCALE_MV_JITTERED;
    if (c.flags & FSR2_DEPTH_INVERTED)
        fl |= M4DX_UPSCALE_DEPTH_REVERSED;
    if (c.flags & FSR2_AUTO_EXPOSURE)
        fl |= M4DX_UPSCALE_AUTO_EXPOSURE;
    if (reset)
        fl |= M4DX_UPSCALE_RESET;
    u.flags = fl;
    FLOG("dispatch %u: color %llx depth %llx mv %llx out %llx exp %llx jitter %.3f,%.3f mvscale %.3f,%.3f render %ux%u flags 0x%x\n", c.id,
         (unsigned long long)u.color, (unsigned long long)u.depth, (unsigned long long)u.motion, (unsigned long long)u.output,
         (unsigned long long)u.exposure, jx, jy, mvx, mvy, rw, rh, fl);
    if (!u.color || !u.depth || !u.motion || !u.output)
        return FFX_ERROR_INVALID_ARGUMENT;
    void *list = *(void *const *)desc;
    if (!list)
        return FFX_ERROR_INVALID_POINTER;
    IM4DXCommandListExt *ext = nullptr;
    if (FAILED(static_cast<IUnknown *>(list)->QueryInterface(__uuidof(IM4DXCommandListExt), (void **)&ext))) {
        static int warned;
        if (warned++ < 4)
            fprintf(stderr, "m4dx: fsr2: the command list isn't M4DX's (d3d12.dll not M4DX?)\n");
        return FFX_ERROR_BACKEND_API_ERROR;
    }
    HRESULT hr = ext->AppendRecord(M4DX_OP_UPSCALE, &u, sizeof(u));
    ext->Release();
    return SUCCEEDED(hr) ? FFX_OK : FFX_ERROR_BACKEND_API_ERROR;
}

/* The reactive mask only feeds FSR 2's own passes; MetalFX doesn't take it here. */
FFX_EXPORT FfxErrorCode ffxFsr2ContextGenerateReactiveMask(void *context, const void *)
{
    return context ? FFX_OK : FFX_ERROR_INVALID_POINTER;
}

FFX_EXPORT float ffxFsr2GetUpscaleRatioFromQualityMode(int quality)
{
    FLOG_FEW("GetUpscaleRatioFromQualityMode(%d)\n", quality);
    return ratio_of(quality);
}

FFX_EXPORT FfxErrorCode ffxFsr2GetRenderResolutionFromQualityMode(uint32_t *rw, uint32_t *rh, uint32_t dw, uint32_t dh, int quality)
{
    FLOG_FEW("GetRenderResolutionFromQualityMode(%ux%u, %d)\n", dw, dh, quality);
    if (!rw || !rh)
        return FFX_ERROR_INVALID_POINTER;
    float r = ratio_of(quality);
    if (r <= 0)
        return FFX_ERROR_INVALID_ARGUMENT;
    *rw = (uint32_t)((float)dw / r);
    *rh = (uint32_t)((float)dh / r);
    return FFX_OK;
}

FFX_EXPORT int32_t ffxFsr2GetJitterPhaseCount(int32_t render_w, int32_t display_w)
{
    FLOG_FEW("GetJitterPhaseCount(%d, %d)\n", render_w, display_w);
    if (render_w <= 0)
        return 8;
    float s = (float)display_w / (float)render_w;
    return (int32_t)(8.0f * s * s);
}

FFX_EXPORT FfxErrorCode ffxFsr2GetJitterOffset(float *x, float *y, int32_t index, int32_t phases)
{
    if (!x || !y)
        return FFX_ERROR_INVALID_POINTER;
    if (phases <= 0)
        return FFX_ERROR_INVALID_ARGUMENT;
    int32_t i = (index % phases) + 1;
    *x = halton(i, 2) - 0.5f;
    *y = halton(i, 3) - 0.5f;
    return FFX_OK;
}

/* FfxResource is passed by value: under the Windows x64 ABI that's a pointer to the caller's copy. */
FFX_EXPORT bool ffxFsr2ResourceIsNull(const FfxResHead *r)
{
    return !r || !r->resource;
}

FFX_EXPORT void ffxAssertReport(const char *file, int32_t line, const char *cond, const char *msg)
{
    fprintf(stderr, "m4dx: fsr2: assert %s:%d %s %s\n", file ? file : "", line, cond ? cond : "", msg ? msg : "");
}
FFX_EXPORT void ffxAssertSetPrintingCallback(void *, void *) {}

/* ---- D3D12 backend module */

/* The game passes the interface to ffxFsr2ContextCreate, which doesn't use it: nothing to fill in. */
FFX_EXPORT FfxErrorCode ffxFsr2GetInterfaceDX12(void *iface, ID3D12Device *, void *scratch, size_t)
{
    FLOG("GetInterfaceDX12\n");
    return iface && scratch ? FFX_OK : FFX_ERROR_INVALID_POINTER;
}
FFX_EXPORT size_t ffxFsr2GetScratchMemorySizeDX12(void)
{
    FLOG_FEW("GetScratchMemorySizeDX12\n");
    return 256;
}
FFX_EXPORT void *ffxGetDeviceDX12(ID3D12Device *dev)
{
    FLOG_FEW("ffxGetDeviceDX12(%p)\n", (void *)dev);
    return dev;
}
FFX_EXPORT void *ffxGetCommandListDX12(ID3D12CommandList *list)
{
    return list;
}
/* Returns FfxResource by value: the caller passes the return slot first (Windows x64 ABI for large structs). Only its
 * resource pointer is set (the one field every release puts first, and the only one the dispatch reads). */
FFX_EXPORT FfxResHead *ffxGetResourceDX12(FfxResHead *ret, void *, ID3D12Resource *res, const wchar_t *, int, unsigned)
{
    if (ret)
        ret->resource = res;
    return ret;
}
FFX_EXPORT ID3D12Resource *ffxGetDX12ResourcePtr(void *, uint32_t)
{
    return nullptr;
}

} /* extern "C" */

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID)
{
    if (reason == DLL_PROCESS_ATTACH)
        FLOG("FSR 2 provider (M4DX) loaded\n");
    return TRUE;
}
