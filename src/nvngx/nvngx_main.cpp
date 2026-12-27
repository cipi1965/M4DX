/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* nvngx.dll: the NGX runtime surface games use for DLSS Super Resolution, implemented on M4DX: the upscale is recorded into
 * the game's command list (IM4DXCommandListExt, M4DX_OP_UPSCALE) and runs on Metal's temporal scaler (MetalFX) on the
 * unix side (src/unix/src/upscale.rs). Written from the public NGX API (function names, parameter names, the
 * NVSDK_NGX_Parameter interface); no NVIDIA or CrossOver code.
 *
 * Games find the runtime through HKLM\Software\NVIDIA Corporation\Global\NGXCore\FullPath (system32 in CrossOver
 * bottles) and load nvngx.dll / _nvngx.dll from there. CrossOver ships a builtin nvngx.dll of its own (for D3DMetal),
 * so ours is selected with the DLL override nvngx=n (and _nvngx=n). Games offer DLSS only on NVIDIA adapters:
 * M4DX_VENDOR=nvidia.
 *
 * NVSDK_NGX_Parameter is a C++ abstract class the game calls through its vtable. Games are built with MSVC, which lays
 * out overloaded virtual functions in reverse declaration order (checked with clang -target x86_64-pc-windows-msvc);
 * llvm-mingw uses the Itanium ABI, so the vtable is built by hand below.
 *
 * M4DX_NGX_LOG=1 logs every call and every parameter set/get by name (stderr). */
#include <windows.h>
#include <d3d12.h>
#include <dxgi.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <mutex>
#include <string>

#include "m4dx_private.h"
#include "m4dx/unixcalls.h"

typedef int NVSDK_NGX_Result;
enum : int {
    NGX_SUCCESS = 0x1,
    NGX_FAIL = (int)0xBAD00000,
    NGX_FAIL_FEATURE_NOT_SUPPORTED = (int)0xBAD00001,
    NGX_FAIL_FEATURE_NOT_FOUND = (int)0xBAD00004,
    NGX_FAIL_INVALID_PARAMETER = (int)0xBAD00005,
    NGX_FAIL_UNSUPPORTED_PARAMETER = (int)0xBAD00011,
};
enum { NGX_FEATURE_SUPER_SAMPLING = 1 };
/* NVSDK_NGX_PerfQuality_Value */
enum { PQ_MAX_PERF = 0, PQ_BALANCED = 1, PQ_MAX_QUALITY = 2, PQ_ULTRA_PERFORMANCE = 3, PQ_ULTRA_QUALITY = 4, PQ_DLAA = 5 };
/* NVSDK_NGX_DLSS_Feature_Flags */
enum {
    DLSS_IS_HDR = 1 << 0,
    DLSS_MV_LOW_RES = 1 << 1,
    DLSS_MV_JITTERED = 1 << 2,
    DLSS_DEPTH_INVERTED = 1 << 3,
    DLSS_DO_SHARPENING = 1 << 5,
    DLSS_AUTO_EXPOSURE = 1 << 6,
};

struct NVSDK_NGX_Handle {
    unsigned int Id;
};

static bool log_on()
{
    static int v = -1;
    if (v < 0) {
        const char *e = getenv("M4DX_NGX_LOG");
        v = e && *e && strcmp(e, "0") != 0;
    }
    return v != 0;
}
#define NLOG(...)                                \
    do {                                         \
        if (log_on()) {                          \
            fprintf(stderr, "m4dx: ngx: " __VA_ARGS__); \
            fflush(stderr);                      \
        }                                        \
    } while (0)

/* Parameter names for logs: newer NGX SDKs encode some names as "#" + a byte ("#\x01" = SuperSampling.Available). */
static std::string esc(const char *n)
{
    std::string o;
    for (const unsigned char *c = (const unsigned char *)(n ? n : "(null)"); *c; c++) {
        if (*c >= 32 && *c < 127) {
            o += (char)*c;
        } else {
            char b[8];
            snprintf(b, sizeof(b), "\\x%02x", *c);
            o += b;
        }
    }
    return o;
}

/* ---------------------------------------------------------------- parameters */

enum class Ty { U64, F32, F64, U32, I32, D3D11, D3D12, PTR };
struct Val {
    Ty ty;
    union {
        unsigned long long u64;
        float f32;
        double f64;
        unsigned int u32;
        int i32;
        void *ptr;
    };
};

struct Params;
/* MSVC vtable of NVSDK_NGX_Parameter: Set(void*), Set(ID3D12Resource*), Set(ID3D11Resource*), Set(int), Set(unsigned),
 * Set(double), Set(float), Set(unsigned long long), the Get overloads in the same order, Reset. */
struct ParamsVtbl {
    void (*set_ptr)(Params *, const char *, void *);
    void (*set_d3d12)(Params *, const char *, void *);
    void (*set_d3d11)(Params *, const char *, void *);
    void (*set_i32)(Params *, const char *, int);
    void (*set_u32)(Params *, const char *, unsigned int);
    void (*set_f64)(Params *, const char *, double);
    void (*set_f32)(Params *, const char *, float);
    void (*set_u64)(Params *, const char *, unsigned long long);
    NVSDK_NGX_Result (*get_ptr)(const Params *, const char *, void **);
    NVSDK_NGX_Result (*get_d3d12)(const Params *, const char *, void **);
    NVSDK_NGX_Result (*get_d3d11)(const Params *, const char *, void **);
    NVSDK_NGX_Result (*get_i32)(const Params *, const char *, int *);
    NVSDK_NGX_Result (*get_u32)(const Params *, const char *, unsigned int *);
    NVSDK_NGX_Result (*get_f64)(const Params *, const char *, double *);
    NVSDK_NGX_Result (*get_f32)(const Params *, const char *, float *);
    NVSDK_NGX_Result (*get_u64)(const Params *, const char *, unsigned long long *);
    void (*reset)(Params *);
};

struct Params {
    const ParamsVtbl *vtbl;
    std::map<std::string, Val> map;
    mutable std::mutex lock;

    void put(const char *name, Val v)
    {
        if (!name)
            return;
        std::lock_guard<std::mutex> g(lock);
        map[name] = v;
    }
    bool find(const char *name, Val *out) const
    {
        if (!name)
            return false;
        std::lock_guard<std::mutex> g(lock);
        auto it = map.find(name);
        if (it == map.end())
            return false;
        *out = it->second;
        return true;
    }
    /* Numeric values convert between the numeric types: what a game sets with one overload it may read with another. */
    bool num(const char *name, double *out) const
    {
        Val v;
        if (!find(name, &v))
            return false;
        switch (v.ty) {
        case Ty::U64: *out = (double)v.u64; break;
        case Ty::F32: *out = v.f32; break;
        case Ty::F64: *out = v.f64; break;
        case Ty::U32: *out = v.u32; break;
        case Ty::I32: *out = v.i32; break;
        default: return false;
        }
        return true;
    }
    void *res(const char *name) const
    {
        Val v;
        if (!find(name, &v) || (v.ty != Ty::D3D12 && v.ty != Ty::PTR && v.ty != Ty::D3D11 && v.ty != Ty::U64))
            return nullptr;
        return v.ty == Ty::U64 ? (void *)(uintptr_t)v.u64 : v.ptr;
    }
    double numd(const char *name, double dflt) const
    {
        double d;
        return num(name, &d) ? d : dflt;
    }
};

#define SETTER(fn, T, TY, FIELD, FMT)                                              \
    static void fn(Params *p, const char *name, T v)                               \
    {                                                                              \
        Val x;                                                                     \
        x.ty = TY;                                                                 \
        x.u64 = 0;                                                                 \
        x.FIELD = v;                                                               \
        p->put(name, x);                                                           \
        NLOG("set %s = " FMT " (" #TY ")\n", esc(name).c_str(), v);                \
    }
SETTER(set_ptr, void *, Ty::PTR, ptr, "%p")
SETTER(set_d3d12, void *, Ty::D3D12, ptr, "%p")
SETTER(set_d3d11, void *, Ty::D3D11, ptr, "%p")
SETTER(set_i32, int, Ty::I32, i32, "%d")
SETTER(set_u32, unsigned int, Ty::U32, u32, "%u")
SETTER(set_f64, double, Ty::F64, f64, "%f")
SETTER(set_f32, float, Ty::F32, f32, "%f")
SETTER(set_u64, unsigned long long, Ty::U64, u64, "%llu")

static NVSDK_NGX_Result get_res(const Params *p, const char *name, void **out)
{
    void *r = p->res(name);
    NLOG("get %s -> %p\n", esc(name).c_str(), r);
    if (!r || !out)
        return NGX_FAIL_UNSUPPORTED_PARAMETER;
    *out = r;
    return NGX_SUCCESS;
}
template <typename T> static NVSDK_NGX_Result get_num(const Params *p, const char *name, T *out)
{
    double d;
    if (!p->num(name, &d) || !out) {
        /* Encoded availability names of other features ("#\x02" ...): not available. */
        if (out && name && name[0] == '#' && name[1] && !name[2]) {
            *out = (T)0;
            NLOG("get %s -> 0 (other feature)\n", esc(name).c_str());
            return NGX_SUCCESS;
        }
        NLOG("get %s -> (unset)\n", esc(name).c_str());
        return NGX_FAIL_UNSUPPORTED_PARAMETER;
    }
    *out = (T)d;
    NLOG("get %s -> %f\n", esc(name).c_str(), d);
    return NGX_SUCCESS;
}
static NVSDK_NGX_Result get_i32(const Params *p, const char *n, int *o) { return get_num(p, n, o); }
static NVSDK_NGX_Result get_u32(const Params *p, const char *n, unsigned int *o) { return get_num(p, n, o); }
static NVSDK_NGX_Result get_f64(const Params *p, const char *n, double *o) { return get_num(p, n, o); }
static NVSDK_NGX_Result get_f32(const Params *p, const char *n, float *o) { return get_num(p, n, o); }
static NVSDK_NGX_Result get_u64(const Params *p, const char *n, unsigned long long *o)
{
    Val v;
    /* Pointers stored as 64-bit values (callbacks) read back exactly. */
    if (p->find(n, &v) && (v.ty == Ty::PTR || v.ty == Ty::U64 || v.ty == Ty::D3D12)) {
        if (o)
            *o = v.ty == Ty::U64 ? v.u64 : (unsigned long long)(uintptr_t)v.ptr;
        return o ? NGX_SUCCESS : NGX_FAIL_INVALID_PARAMETER;
    }
    return get_num(p, n, o);
}
static void reset(Params *p)
{
    std::lock_guard<std::mutex> g(p->lock);
    p->map.clear();
}

static const ParamsVtbl params_vtbl = {
    set_ptr, set_d3d12, set_d3d11, set_i32, set_u32, set_f64, set_f32, set_u64,
    get_res, get_res, get_res, get_i32, get_u32, get_f64, get_f32, get_u64, reset,
};

static Params *new_params()
{
    auto *p = new Params();
    p->vtbl = &params_vtbl;
    return p;
}

/* ---------------------------------------------------------------- DLSS helpers the game calls through the parameters */

static double mode_scale(int mode)
{
    switch (mode) {
    case PQ_MAX_PERF: return 0.5;
    case PQ_BALANCED: return 0.58;
    case PQ_MAX_QUALITY: return 2.0 / 3.0;
    case PQ_ULTRA_PERFORMANCE: return 1.0 / 3.0;
    case PQ_ULTRA_QUALITY: return 0.77;
    case PQ_DLAA: return 1.0;
    default: return 2.0 / 3.0;
    }
}

/* NGX_DLSS_GET_OPTIMAL_SETTINGS: in Width, Height (output) and PerfQualityValue; out OutWidth/OutHeight (the render size)
 * and the dynamic-resolution range. M4DX_NGX_SCALE=<0.33..1> overrides the scale of every mode. */
static NVSDK_NGX_Result optimal_settings(Params *p)
{
    double w = p->numd("Width", 0), h = p->numd("Height", 0);
    int mode = (int)p->numd("PerfQualityValue", PQ_MAX_QUALITY);
    double s = mode_scale(mode);
    if (const char *e = getenv("M4DX_NGX_SCALE")) {
        double v = atof(e);
        if (v >= 0.33 && v <= 1.0)
            s = v;
    }
    unsigned ow = (unsigned)std::lround(w * s), oh = (unsigned)std::lround(h * s);
    set_u32(p, "OutWidth", ow);
    set_u32(p, "OutHeight", oh);
    set_u32(p, "DLSS.Get.Dynamic.Max.Render.Width", (unsigned)w);
    set_u32(p, "DLSS.Get.Dynamic.Max.Render.Height", (unsigned)h);
    set_u32(p, "DLSS.Get.Dynamic.Min.Render.Width", (unsigned)std::lround(w / 3.0));
    set_u32(p, "DLSS.Get.Dynamic.Min.Render.Height", (unsigned)std::lround(h / 3.0));
    set_f32(p, "Sharpness", 0.0f);
    NLOG("optimal settings %gx%g mode %d -> %ux%u\n", w, h, mode, ow, oh);
    return NGX_SUCCESS;
}

static NVSDK_NGX_Result get_stats(Params *p)
{
    set_u64(p, "SizeInBytes", 0);
    return NGX_SUCCESS;
}

static void fill_caps(Params *p)
{
    set_i32(p, "SuperSampling.Available", 1);
    set_i32(p, "#\x01", 1); /* SuperSampling.Available, encoded (newer SDKs) */
    set_i32(p, "SuperSampling.NeedsUpdatedDriver", 0);
    set_u32(p, "SuperSampling.MinDriverVersionMajor", 0);
    set_u32(p, "SuperSampling.MinDriverVersionMinor", 0);
    set_i32(p, "SuperSampling.FeatureInitResult", NGX_SUCCESS);
    set_i32(p, "SuperSamplingDenoising.Available", 0);
    set_i32(p, "SuperSamplingDenoising.NeedsUpdatedDriver", 0);
    set_i32(p, "FrameInterpolation.Available", 0);
    set_i32(p, "ImageSignalProcessing.Available", 0);
    set_i32(p, "DeepResolve.Available", 0);
    set_i32(p, "DeepDVC.Available", 0);
    set_ptr(p, "DLSSOptimalSettingsCallback", (void *)&optimal_settings);
    set_ptr(p, "DLSSGetStatsCallback", (void *)&get_stats);
}

/* ---------------------------------------------------------------- features */

struct Feature {
    unsigned id;
    unsigned in_w, in_h, out_w, out_h;
    int create_flags;
    NVSDK_NGX_Handle handle;
    IM4DXUpscaleDevice *dev; /* frees the scaler at the end */

    ~Feature()
    {
        if (dev) {
            dev->ReleaseUpscale(id);
            dev->Release();
        }
    }
};
static std::mutex g_lock;
static std::map<unsigned, Feature *> g_features;
static unsigned g_next_id = 1;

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

static void desc_size(void *res, unsigned *w, unsigned *h)
{
    if (!res)
        return;
    D3D12_RESOURCE_DESC d = static_cast<ID3D12Resource *>(res)->GetDesc();
    *w = (unsigned)d.Width;
    *h = d.Height;
}

extern "C" {

#define NGX_EXPORT __declspec(dllexport) NVSDK_NGX_Result

NGX_EXPORT NVSDK_NGX_D3D12_Init(unsigned long long app_id, const wchar_t *, ID3D12Device *dev, const void *, int sdk)
{
    NLOG("D3D12_Init app %llu device %p sdk 0x%x\n", app_id, (void *)dev, sdk);
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_Init_Ext(unsigned long long app_id, const wchar_t *, ID3D12Device *dev, int sdk, const void *)
{
    NLOG("D3D12_Init_Ext app %llu device %p sdk 0x%x\n", app_id, (void *)dev, sdk);
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_Init_ProjectID(const char *project, int engine, const char *engine_version, const wchar_t *, ID3D12Device *dev,
                                          const void *, int sdk)
{
    NLOG("D3D12_Init_ProjectID %s engine %d %s device %p sdk 0x%x\n", project ? project : "", engine, engine_version ? engine_version : "",
         (void *)dev, sdk);
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_Shutdown(void)
{
    NLOG("D3D12_Shutdown\n");
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_Shutdown1(ID3D12Device *)
{
    NLOG("D3D12_Shutdown1\n");
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_AllocateParameters(Params **out)
{
    if (!out)
        return NGX_FAIL_INVALID_PARAMETER;
    *out = new_params();
    NLOG("D3D12_AllocateParameters -> %p\n", (void *)*out);
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_GetCapabilityParameters(Params **out)
{
    if (!out)
        return NGX_FAIL_INVALID_PARAMETER;
    *out = new_params();
    fill_caps(*out);
    NLOG("D3D12_GetCapabilityParameters -> %p\n", (void *)*out);
    return NGX_SUCCESS;
}
/* Deprecated: one parameter object owned by the runtime. */
NGX_EXPORT NVSDK_NGX_D3D12_GetParameters(Params **out)
{
    static Params *p = [] {
        Params *q = new_params();
        fill_caps(q);
        return q;
    }();
    if (!out)
        return NGX_FAIL_INVALID_PARAMETER;
    *out = p;
    NLOG("D3D12_GetParameters -> %p\n", (void *)p);
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_DestroyParameters(Params *p)
{
    NLOG("D3D12_DestroyParameters %p\n", (void *)p);
    delete p;
    return NGX_SUCCESS;
}
NGX_EXPORT NVSDK_NGX_D3D12_GetScratchBufferSize(int feature, const Params *, size_t *out)
{
    NLOG("D3D12_GetScratchBufferSize feature %d\n", feature);
    if (!out)
        return NGX_FAIL_INVALID_PARAMETER;
    *out = 0;
    return NGX_SUCCESS;
}

/* NVSDK_NGX_FeatureRequirement: FeatureSupported (0 = supported), MinHWArchitecture, MinOSVersion[255]. */
struct FeatureDiscovery { /* the start of NVSDK_NGX_FeatureDiscoveryInfo */
    int sdk_version;
    int feature;
};
struct FeatureRequirement {
    int supported;
    unsigned min_arch;
    char min_os[255];
};
NGX_EXPORT NVSDK_NGX_D3D12_GetFeatureRequirements(IDXGIAdapter *, const FeatureDiscovery *info, FeatureRequirement *out)
{
    NLOG("D3D12_GetFeatureRequirements feature %d\n", info ? info->feature : -1);
    if (!out)
        return NGX_FAIL_INVALID_PARAMETER;
    /* Only what CreateFeature makes; frame generation, ray reconstruction and the rest: adapter unsupported. */
    out->supported = !info || info->feature == NGX_FEATURE_SUPER_SAMPLING ? 0 : 4;
    out->min_arch = 0;
    out->min_os[0] = 0;
    return NGX_SUCCESS;
}

NGX_EXPORT NVSDK_NGX_D3D12_CreateFeature(ID3D12GraphicsCommandList *list, int feature, Params *p, NVSDK_NGX_Handle **out)
{
    if (!p || !out)
        return NGX_FAIL_INVALID_PARAMETER;
    if (feature != NGX_FEATURE_SUPER_SAMPLING) {
        NLOG("D3D12_CreateFeature %d: not supported\n", feature);
        return NGX_FAIL_FEATURE_NOT_SUPPORTED;
    }
    auto *f = new Feature();
    ID3D12Device *dev = nullptr;
    if (list && SUCCEEDED(list->GetDevice(__uuidof(ID3D12Device), (void **)&dev)) && dev) {
        dev->QueryInterface(__uuidof(IM4DXUpscaleDevice), (void **)&f->dev);
        dev->Release();
    }
    f->in_w = (unsigned)p->numd("Width", 0);
    f->in_h = (unsigned)p->numd("Height", 0);
    f->out_w = (unsigned)p->numd("OutWidth", 0);
    f->out_h = (unsigned)p->numd("OutHeight", 0);
    f->create_flags = (int)p->numd("DLSS.Feature.Create.Flags", 0);
    {
        std::lock_guard<std::mutex> g(g_lock);
        f->id = g_next_id++;
        g_features[f->id] = f;
    }
    f->handle.Id = f->id;
    *out = &f->handle;
    fprintf(stderr, "m4dx: ngx: DLSS feature %u: %ux%u -> %ux%u, quality %d, flags 0x%x (MetalFX temporal)\n", f->id, f->in_w, f->in_h,
            f->out_w, f->out_h, (int)p->numd("PerfQualityValue", -1), f->create_flags);
    return NGX_SUCCESS;
}

NGX_EXPORT NVSDK_NGX_D3D12_ReleaseFeature(NVSDK_NGX_Handle *h)
{
    if (!h)
        return NGX_FAIL_INVALID_PARAMETER;
    std::lock_guard<std::mutex> g(g_lock);
    auto it = g_features.find(h->Id);
    if (it == g_features.end())
        return NGX_FAIL_FEATURE_NOT_FOUND;
    NLOG("D3D12_ReleaseFeature %u\n", h->Id);
    delete it->second;
    g_features.erase(it);
    return NGX_SUCCESS;
}

NGX_EXPORT NVSDK_NGX_D3D12_EvaluateFeature(ID3D12GraphicsCommandList *list, const NVSDK_NGX_Handle *h, const Params *p, void *)
{
    if (!list || !h || !p)
        return NGX_FAIL_INVALID_PARAMETER;
    struct { unsigned id, in_w, in_h, out_w, out_h; int create_flags; } f;
    {
        std::lock_guard<std::mutex> g(g_lock);
        auto it = g_features.find(h->Id);
        if (it == g_features.end())
            return NGX_FAIL_FEATURE_NOT_FOUND;
        const Feature &o = *it->second;
        f = { o.id, o.in_w, o.in_h, o.out_w, o.out_h, o.create_flags };
    }
    void *color = p->res("Color"), *output = p->res("Output"), *depth = p->res("Depth"), *mv = p->res("MotionVectors");
    void *exposure = p->res("ExposureTexture");
    m4dx_cmd_upscale c = {};
    c.feature = f.id;
    c.color = handle_of(color);
    c.depth = handle_of(depth);
    c.motion = handle_of(mv);
    c.output = handle_of(output);
    c.exposure = handle_of(exposure);
    /* The "bias current colour" mask: 1 where the game wants the current picture over the history. Only one that starts at the
     * texture's corner, like the other inputs. */
    void *mask = p->res("DLSS.Input.Bias.Current.Color.Mask");
    if (p->numd("DLSS.Input.Bias.Current.Color.Subrect.Base.X", 0) == 0 && p->numd("DLSS.Input.Bias.Current.Color.Subrect.Base.Y", 0) == 0)
        c.mask = handle_of(mask);
    static bool told;
    if (mask && !told) {
        told = true;
        D3D12_RESOURCE_DESC d = static_cast<ID3D12Resource *>(mask)->GetDesc();
        fprintf(stderr, "m4dx: ngx: the game sends a bias mask: %ux%u, dxgi format %d%s\n", (unsigned)d.Width, d.Height, (int)d.Format,
                c.mask ? "" : " (not usable)");
    }
    c.jitter_x = (float)p->numd("Jitter.Offset.X", 0);
    c.jitter_y = (float)p->numd("Jitter.Offset.Y", 0);
    c.mv_scale_x = (float)p->numd("MV.Scale.X", 1);
    c.mv_scale_y = (float)p->numd("MV.Scale.Y", 1);
    c.pre_exposure = (float)p->numd("DLSS.Pre.Exposure", 1);
    if (c.pre_exposure <= 0)
        c.pre_exposure = 1;
    c.sharpness = (float)p->numd("Sharpness", 0);
    c.in_w = f.in_w;
    c.in_h = f.in_h;
    c.out_w = f.out_w;
    c.out_h = f.out_h;
    if (!c.out_w || !c.out_h)
        desc_size(output, &c.out_w, &c.out_h);
    c.content_w = (unsigned)p->numd("DLSS.Render.Subrect.Dimensions.Width", 0);
    c.content_h = (unsigned)p->numd("DLSS.Render.Subrect.Dimensions.Height", 0);
    uint32_t fl = 0;
    if (f.create_flags & DLSS_IS_HDR)
        fl |= M4DX_UPSCALE_HDR;
    if (f.create_flags & DLSS_MV_LOW_RES)
        fl |= M4DX_UPSCALE_MV_LOW_RES;
    if (f.create_flags & DLSS_MV_JITTERED)
        fl |= M4DX_UPSCALE_MV_JITTERED;
    if (f.create_flags & DLSS_DEPTH_INVERTED)
        fl |= M4DX_UPSCALE_DEPTH_REVERSED;
    if (f.create_flags & DLSS_AUTO_EXPOSURE)
        fl |= M4DX_UPSCALE_AUTO_EXPOSURE;
    if (p->numd("Reset", 0) != 0)
        fl |= M4DX_UPSCALE_RESET;
    c.flags = fl;
    NLOG("EvaluateFeature %u: color %llx depth %llx mv %llx out %llx exp %llx mask %llx jitter %.3f,%.3f mvscale %.3f,%.3f content %ux%u flags 0x%x\n", f.id,
         (unsigned long long)c.color, (unsigned long long)c.depth, (unsigned long long)c.motion, (unsigned long long)c.output,
         (unsigned long long)c.exposure, (unsigned long long)c.mask, c.jitter_x, c.jitter_y, c.mv_scale_x, c.mv_scale_y, c.content_w, c.content_h, fl);
    if (!c.color || !c.output || !c.depth || !c.motion) {
        static int warned;
        if (warned++ < 4)
            fprintf(stderr, "m4dx: ngx: EvaluateFeature %u: missing input (color %p depth %p mv %p output %p)\n", f.id, color, depth, mv, output);
        return NGX_FAIL_INVALID_PARAMETER;
    }
    IM4DXCommandListExt *ext = nullptr;
    if (FAILED(list->QueryInterface(__uuidof(IM4DXCommandListExt), (void **)&ext))) {
        static int warned;
        if (warned++ < 4)
            fprintf(stderr, "m4dx: ngx: the command list isn't M4DX's (d3d12.dll not M4DX?)\n");
        return NGX_FAIL;
    }
    HRESULT hr = ext->AppendRecord(M4DX_OP_UPSCALE, &c, sizeof(c));
    ext->Release();
    return SUCCEEDED(hr) ? NGX_SUCCESS : NGX_FAIL;
}
/* Same as EvaluateFeature, with a C progress callback. */
NGX_EXPORT NVSDK_NGX_D3D12_EvaluateFeature_C(ID3D12GraphicsCommandList *list, const NVSDK_NGX_Handle *h, const Params *p, void *cb)
{
    return NVSDK_NGX_D3D12_EvaluateFeature(list, h, p, cb);
}

/* D3D11: not supported (M4DX's d3d11 is a different path). */
NGX_EXPORT NVSDK_NGX_D3D11_Init(unsigned long long, const wchar_t *, void *, const void *, int) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_Init_Ext(unsigned long long, const wchar_t *, void *, int, const void *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_Init_ProjectID(const char *, int, const char *, const wchar_t *, void *, const void *, int) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_Shutdown(void) { return NGX_SUCCESS; }
NGX_EXPORT NVSDK_NGX_D3D11_Shutdown1(void *) { return NGX_SUCCESS; }
NGX_EXPORT NVSDK_NGX_D3D11_GetParameters(Params **) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_AllocateParameters(Params **) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_GetCapabilityParameters(Params **) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_DestroyParameters(Params *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_GetScratchBufferSize(int, const Params *, size_t *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_CreateFeature(void *, int, Params *, NVSDK_NGX_Handle **) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_ReleaseFeature(NVSDK_NGX_Handle *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_EvaluateFeature(void *, const NVSDK_NGX_Handle *, const Params *, void *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }
NGX_EXPORT NVSDK_NGX_D3D11_GetFeatureRequirements(void *, const void *, FeatureRequirement *) { return NGX_FAIL_FEATURE_NOT_SUPPORTED; }

} /* extern "C" */

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID)
{
    if (reason == DLL_PROCESS_ATTACH)
        NLOG("nvngx.dll (M4DX) loaded\n");
    return TRUE;
}
