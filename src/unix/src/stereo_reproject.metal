// SPDX-License-Identifier: LGPL-3.0-or-later
// M4DX_STEREO=reproject: the per-eye compose at present (research/stereo.md §3).
//
// Ported to MSL from sfstereo's compose shader (src/sfs_hlsl.h, generated from proposed.hlsl, and the pass
// sequence in src/sfs12.c), by Gioele, who wrote sfstereo as his own depth-SBS proxy and allows M4DX to adapt
// it under LGPL-3.0-or-later. Kept from it: the disparity model (zero-parallax distance, max disparity, the
// smooth pop-out knee), the temporal disparity (nearest of 3x3, EMA clamped to the 3x3 range), the per-eye
// background-side envelope, the per-eye march + bisection (each eye shifted by half the disparity, opposite
// directions), tex_fill 2/3 (mirror / clone the background strip next to a silhouette) and the HUD-layer and
// snapshot-difference UI modes. M4DX changes: compute kernels instead of pixel shaders for the two map passes,
// the scene snapshot (before the UI) fills what the UI hides at a shifted position, and a cursor.
//
// Sign convention (sfstereo's): disparity d > 0 behind the zero-parallax plane, < 0 in front. The left eye
// shows source u + kL d, the right eye u - kR d (kL + kR = 1; default kL 0, kR 1: the left eye is the game's
// camera, as in M4DX_STEREO=sbs; sfstereo's symmetric split is kL = kR = 0.5, M4DX_STEREO_LEFT_SHARE=0.5): a near object (d < 0) moves right in the left eye and left in
// the right eye (towards the centre of the side-by-side frame: crossed, in front of the screen); a far one
// moves outwards (uncrossed, behind the screen). Disparities are fractions of the eye's width.
#include <metal_stdlib>
using namespace metal;

struct P {
    float2 outSize;   // drawable, both eyes
    float2 srcSize;   // one eye (the back buffer)
    float maxDisp, zpd, nearCm, popOut;
    float hasDepth, hasScene, steps, uiThresh;   // hasScene: 0 none, 1 back-buffer snapshot (difference), 2 UI layer
    float swapEyes, debug, depthRev, envG;
    float tAlpha, popKnee, curMed, texFill;
    float2 cursor;    // cursor hot spot in eye pixels
    float cursorEye;  // -1 none, 0 left, 1 right, 2 both
    float cursorScale;
    float hasSnap, reset, eyeKL, eyeKR;   // each eye's share of the disparity: left = camera 0 / 1, symmetric 0.5 / 0.5
    float edgeClamp, cubic, bisect, aa;   // bisect: refine iterations after the march hit (3). edgeClamp 1: a source x outside the image takes the edge texel; 0: black.
    float edgeWindow, edgeRamp, edgeShrink, pad3;   // edgeWindow 1: straight black band (floating stereo window) over the
                                                    // missing strip at the warped eye's outer edge; ramp and shrink in px
                                          // aa: silhouette supersampling radius in px (0 off)
                                          // cubic 1: Catmull-Rom along x for the warped fetch (ideas §4), 0: bilinear
};

static float zdisp(constant P &p, float z) {
    float lin = p.nearCm / max(z, 1e-7f);
    float x = 1 - p.zpd / lin;
    if (p.popKnee > 0 && x < 0) return p.maxDisp * p.popOut * x / (p.popKnee - x);
    return clamp(p.maxDisp * x, -p.maxDisp * p.popOut, p.maxDisp);
}

// sfstereo PST: disparity at eye resolution from the scene depth (any size: texel mapped by its own
// dimensions), current = nearest of 3x3 (or lower median with curMed), EMA with last frame clamped to the 3x3
// range. out = (temporal disparity, nearest of 3x3).
kernel void sfs_pst(constant P &p [[buffer(0)]], depth2d<float, access::read> dep [[texture(0)]],
                    texture2d<float, access::read> prev [[texture(1)]], texture2d<float, access::write> out [[texture(2)]],
                    uint2 gid [[thread_position_in_grid]]) {
    if (gid.x >= uint(p.srcSize.x) || gid.y >= uint(p.srcSize.y)) return;
    float dW = dep.get_width(), dH = dep.get_height();
    int2 pd = int2((float2(gid) + 0.5f) * float2(dW, dH) / p.srcSize), mxd = int2(dW, dH) - 1;
    // zdisp is monotonic in the depth value (decreasing in linear distance): the 3x3 extremes of the raw depth give
    // the disparity extremes, so only the centre and the two extremes are converted.
    float zc = 0, zlo = 1e30f, zhi = -1e30f; float z9[9]; int n9 = 0;
    for (int y = -1; y <= 1; y++) for (int x = -1; x <= 1; x++) {
        float d = dep.read(uint2(clamp(pd + int2(x, y), int2(0), mxd)));
        float z = p.depthRev > 0.5f ? d : 1.0f - d;
        zlo = min(zlo, z); zhi = max(zhi, z); z9[n9++] = z; if (x == 0 && y == 0) zc = z;
    }
    float a0 = zdisp(p, zlo), a1 = zdisp(p, zhi), lo = min(a0, a1), hi = max(a0, a1);
    float2 r;
    if (p.tAlpha <= 0) r = float2(zdisp(p, zc), lo);
    else if (p.reset > 0.5f || (p.tAlpha >= 1 && p.curMed < 0.5f)) r = float2(lo, lo);   // no EMA: no history read
    else {
        float2 h = prev.read(gid).xy;
        float cur = lo;
        if (p.curMed > 0.5f) {
            for (int i = 0; i < 9; i++) { int lt = 0, le = 0;
                for (int j = 0; j < 9; j++) { lt += z9[j] < z9[i] ? 1 : 0; le += z9[j] <= z9[i] ? 1 : 0; }
                if (lt <= 4 && le >= 5) cur = zdisp(p, z9[i]); }
        }
        r = float2(mix(clamp(h.x, lo, hi), cur, p.tAlpha), lo);
    }
    out.write(float4(r, 0, 0), gid);
}

// sfstereo PSE: per-eye background-side envelope E_L(x) = min_k D(x+k) + g*k, E_R(x) = min_k D(x-k) + g*k.
kernel void sfs_pse(constant P &p [[buffer(0)]], texture2d<float, access::read> disp [[texture(0)]],
                    texture2d<float, access::write> out [[texture(1)]], uint2 gid [[thread_position_in_grid]]) {
    if (gid.x >= uint(p.srcSize.x) || gid.y >= uint(p.srcSize.y)) return;
    int W = int(p.srcSize.x), x0 = int(gid.x);
    float d0 = disp.read(gid).x, eL = d0, eR = d0, g = p.envG / p.srcSize.x, dmin = -p.maxDisp * p.popOut;
    int K = int(ceil(p.maxDisp * (1 + p.popOut) * p.srcSize.x / p.envG));
    for (int k = 1; k <= K; k++) {
        float c = g * k; if (c >= max(eL, eR) - dmin) break;
        eL = min(eL, disp.read(uint2(min(x0 + k, W - 1), gid.y)).x + c);
        eR = min(eR, disp.read(uint2(max(x0 - k, 0), gid.y)).x + c);
    }
    out.write(float4(eL, eR, 0, 0), gid);
}

// Floating stereo window: this frame's widest missing strip at the right eye's left edge, in px. A right-eye pixel
// u has no source when u - kR d(u) < 0; for the leftmost columns, the strip at a row is max_x (kR d(x) W - x).
// band[0]: this frame's maximum (atomic, float bits of a non-negative value), band[1]: the smoothed band.
kernel void sfs_band(constant P &p [[buffer(0)]], texture2d<float, access::read> disp [[texture(0)]],
                     device atomic_uint *band [[buffer(1)]], uint2 gid [[thread_position_in_grid]]) {
    if (gid.y >= uint(p.srcSize.y)) return;
    float d = disp.read(gid).x;
    float v = p.eyeKR * d * p.srcSize.x - float(gid.x);
    if (v > 0) atomic_fetch_max_explicit(&band[0], as_type<uint>(v), memory_order_relaxed);
}
// Grows to a new maximum at once (no smear shows), shrinks by edgeShrink px per frame (no flicker).
kernel void sfs_band_step(constant P &p [[buffer(0)]], device uint *band [[buffer(1)]], uint gid [[thread_position_in_grid]]) {
    if (gid != 0) return;
    float c = as_type<float>(band[0]), s = as_type<float>(band[1]);
    s = p.reset > 0.5f ? c : (c >= s ? c : max(c, s - p.edgeShrink));
    band[1] = as_type<uint>(s);
    band[0] = 0;
}

struct V { float4 pos [[position]]; float2 uv; };
vertex V sfs_vs(uint vid [[vertex_id]]) {
    float2 q = float2((vid << 1) & 2, vid & 2);
    V o; o.pos = float4(q * 2.0 - 1.0, 0.0, 1.0); o.uv = float2(q.x, 1.0 - q.y); return o;
}

static float dispAt(constant P &p, texture2d<float> tDisp, sampler sl, float2 uv, float eye) {
    if (p.hasDepth < 0.5f) return 0;
    float2 e = tDisp.sample(sl, uv, level(0)).rg;
    return (p.envG > 0 && eye > 0.5f) ? e.y : e.x;
}

static float2 dl(texture2d<float> t, int x, int y, int W) { return t.read(uint2(clamp(x, 0, W - 1), uint(y))).rg; }

CURSOR_BITMAP

// Warped fetch (ideas §4): bilinear softens the synthetic eye by an amount that depends on the fractional part of the
// disparity, so texture detail pulses as things move. Catmull-Rom along x (y stays bilinear) in 3 bilinear fetches:
// the two middle taps (both weights positive) share one fetch at their weighted position.
static float4 warpFetch(constant P &p, texture2d<float> t, sampler sl, float2 su) {
    if (p.cubic < 0.5f) return t.sample(sl, su);
    float W = p.srcSize.x, x = su.x * W - 0.5f, i = floor(x), f = x - i, f2 = f * f, f3 = f2 * f;
    float w0 = -0.5f * f3 + f2 - 0.5f * f, w1 = 1.5f * f3 - 2.5f * f2 + 1, w2 = -1.5f * f3 + 2 * f2 + 0.5f * f;
    float w3 = 0.5f * f3 - 0.5f * f2, w12 = w1 + w2;
    float4 c = w0 * t.sample(sl, float2((i - 0.5f) / W, su.y)) + w12 * t.sample(sl, float2((i + w2 / w12 + 0.5f) / W, su.y))
             + w3 * t.sample(sl, float2((i + 2.5f) / W, su.y));
    return max(c, 0.0f);
}

// Source position in the left image for eye position u: the march (+ bisection), the hole fill and the screen edge.
static float2 warpSrc(constant P &p, texture2d<float> tDisp, sampler sl, float2 u, float eyeR, float k, float sgn) {
    // The march in half precision (2x ALU rate on Apple GPUs): offsets are <= ~0.03 in uv units, so half keeps them to
    // ~0.02 px at 1920 wide (offline, Hellblade frame: 0.001 % of pixels differ by more than 8 levels; compose -0.07 ms).
    float off = 0;
    if (p.hasDepth > 0.5f && k > 0) {
        bool useG = p.envG > 0 && eyeR > 0.5f;
        half hk_ = half(k), oMin = half(-p.maxDisp * p.popOut * k), oMax = half(p.maxDisp * k); int n = max(1, int(ceil(p.steps * k)));   // same step size for any share of the shift
        half offh = oMax, prevF = 1, prevO = oMin; bool hit = false; half hitO = 0; int hk = 0;
        for (int i = 0; i <= n; i++) {
            half o = mix(oMin, oMax, half(i) / half(n));
            half2 e = half2(tDisp.sample(sl, u + float2(sgn * float(o), 0), level(0)).rg);
            half f = (useG ? e.y : e.x) * hk_ - o;
            if (f <= 0) { half t = prevF / max(prevF - f, half(1e-4)); offh = i == 0 ? o : mix(prevO, o, saturate(t)); hit = true; hitO = o; hk = i; break; }
            prevF = f; prevO = o;
        }
        off = float(offh);
        if (p.envG > 0 && hit && hk > 0) {
            half lo = prevO, hi = hitO, flo = prevF;
            for (int b = 0; b < int(p.bisect); b++) { half m = half(0.5) * (lo + hi); half2 e = half2(tDisp.sample(sl, u + float2(sgn * float(m), 0), level(0)).rg); half fm = (useG ? e.y : e.x) * hk_ - m; if (fm > 0) { lo = m; flo = fm; } else hi = m; }
            half2 e = half2(tDisp.sample(sl, u + float2(sgn * float(hi), 0), level(0)).rg);
            half fhi = (useG ? e.y : e.x) * hk_ - hi;
            off = float(mix(lo, hi, saturate(flo / max(flo - fhi, half(1e-4)))));
        }
    }
    float2 su = u + float2(sgn * off, 0);
    // tex_fill 2/3: the march landed on a steep part of this eye's map (the disocclusion next to a near object):
    // 2 mirrors the background about the ramp start, 3 clones the background strip just outside the foreground edge.
    if (p.texFill > 1.5f && p.envG > 0 && p.hasDepth > 0.5f && k > 0) {
        int W = int(p.srcSize.x); int y = min(int(u.y * p.srcSize.y), int(p.srcSize.y) - 1); int xi = clamp(int(su.x * p.srcSize.x), 0, W - 1);
        int dirBg = eyeR > 0.5f ? 1 : -1; float T2 = 2.0f / p.srcSize.x;
        float2 eA = dl(tDisp, xi + dirBg, y, W), eB = dl(tDisp, xi - dirBg, y, W);
        if ((eyeR > 0.5f ? eA.g - eB.g : eA.r - eB.r) > T2) {
            int ax = -1;
            float2 pB = dl(tDisp, xi, y, W), pA = eA; float e0 = eyeR > 0.5f ? pB.g : pB.r;
            for (int j = 1; j <= 48 && ax < 0; j++) { int q = clamp(xi + dirBg * j, 0, W - 1);
                float2 n2 = dl(tDisp, q + dirBg, y, W);
                if ((eyeR > 0.5f ? n2.g - pB.g : n2.r - pB.r) <= T2) ax = q; pB = pA; pA = n2; }
            if (ax >= 0) {
                float2 ea2 = dl(tDisp, ax, y, W); float Dbg = eyeR > 0.5f ? ea2.g : ea2.r;
                if (Dbg - e0 > 2.0f / p.srcSize.x) {
                    float au = (ax + 0.5f) / p.srcSize.x; float px = u.x + sgn * k * Dbg;
                    if (p.texFill < 2.5f) su.x = saturate(2 * au - px);
                    else {
                        float2 hi2 = dl(tDisp, xi, y, W), mid2 = eB; int ex = -1; float Efg = e0;
                        for (int j = 1; j <= 48 && ex < 0; j++) { int q = clamp(xi - dirBg * j, 0, W - 1);
                            float2 lo2 = dl(tDisp, q - dirBg, y, W);
                            if ((eyeR > 0.5f ? hi2.g - lo2.g : hi2.r - lo2.r) <= T2) { ex = q; Efg = eyeR > 0.5f ? mid2.g : mid2.r; } hi2 = mid2; mid2 = lo2; }
                        if (ex >= 0) su.x = saturate(px + dirBg * ((Dbg - Efg) * k + 1.0f / p.srcSize.x));
                    }
                }
            }
        }
    }
    if (p.edgeClamp > 0.5f) su.x = clamp(su.x, 0.5f / p.srcSize.x, 1 - 0.5f / p.srcSize.x);
    return su;
}

// Silhouette antialiasing: the march picks the foreground or the background for the whole pixel, so silhouettes come
// out stair-stepped and the game's own edge antialiasing is lost. Where this eye's disparity map jumps within +-aa px
// of the source, average the warped colour over a 2x2 sub-pixel grid (4 marches) instead of one sample.
static float4 warpColor(constant P &p, texture2d<float> t, texture2d<float> tDisp, sampler sl, float2 u, float2 su,
                        float eyeR, float k, float sgn) {
    float4 c = warpFetch(p, t, sl, su);
    if (p.aa <= 0 || p.hasDepth < 0.5f || k <= 0) return c;
    float2 dx = float2(p.aa / p.srcSize.x, 0);
    float2 a = tDisp.sample(sl, su - dx, level(0)).rg, b = tDisp.sample(sl, su + dx, level(0)).rg;
    float jump = abs(p.envG > 0 && eyeR > 0.5f ? a.y - b.y : a.x - b.x) * p.srcSize.x * k;
    if (jump < 1.0f) return c;
    float2 h = 0.25f / p.srcSize; float4 acc = 0;
    for (int i = 0; i < 4; i++) {
        float2 o = float2((i & 1) ? h.x : -h.x, (i & 2) ? h.y : -h.y);
        acc += warpFetch(p, t, sl, warpSrc(p, tDisp, sl, u + o, eyeR, k, sgn));
    }
    return acc * 0.25f;
}

// Cursor: the system cursor is drawn by macOS in one eye; the same arrow in the other eye (or both).
static float4 withCursor(constant P &p, float4 c, float2 u, float half_) {
    if (p.cursorEye >= 0 && (p.cursorEye > 1.5f || p.cursorEye == half_)) {
        int2 q = int2(floor((u * p.srcSize - p.cursor) / p.cursorScale));
        if (q.x >= 0 && q.y >= 0 && q.x < 12 && q.y < 19) {
            uint code = (kArrow[q.y] >> (2 * q.x)) & 3u;
            if (code == 1) c = float4(0, 0, 0, 1); else if (code == 2) c = float4(1, 1, 1, 1);
        }
    }
    return c;
}

fragment float4 sfs_compose(V in [[stage_in]], constant P &p [[buffer(0)]], device const uint *band [[buffer(1)]],
                            texture2d<float> tFinal [[texture(0)]], texture2d<float> tUi [[texture(1)]],
                            texture2d<float> tScene [[texture(2)]], texture2d<float> tDisp [[texture(3)]]) {
    constexpr sampler sp(filter::nearest, address::clamp_to_edge);
    constexpr sampler sl(filter::linear, address::clamp_to_edge);
    float2 uv = in.uv;
    float half_ = uv.x >= 0.5f ? 1 : 0;
    float eyeR = half_; if (p.swapEyes > 0.5f) eyeR = 1 - eyeR;
    float2 u = float2(fract(uv.x * 2), uv.y);
    float k = eyeR > 0.5f ? p.eyeKR : p.eyeKL;     // this eye's share of the disparity (0: shows the game's image)
    float sgn = eyeR > 0.5f ? -1.0f : 1.0f;        // left eye: src = u + kL d ; right eye: src = u - kR d
    // An eye with no share of the disparity shows the game's image as is (the default left eye): one fetch, no march,
    // no UI test (it would resolve to the same texel). Debug views keep the full path.
    if (k <= 0 && p.debug < 0.5f) return withCursor(p, float4(tFinal.sample(sp, u).rgb, 1), u, half_);
    float2 su = warpSrc(p, tDisp, sl, u, eyeR, k, sgn);
    float4 c;
    // Screen edge (ideas §3): the band the right eye sees past the left image's edge takes the edge texel instead of
    // black (a black bar in one eye reads as a window violation and flickers; offline haze 0.5022 -> 0.4968).
    if (p.hasScene > 1.5f) {
        // UI layer (alpha): solid UI (a > uiThresh) stays flat at screen depth in both eyes; translucent UI is warped
        // with the scene. A shifted sample may not carry more UI than this pixel has: there the scene snapshot
        // (taken before the UI) gives what the UI hides; without one, step away along the row (sfstereo).
        float au = tUi.sample(sp, u).a, lim = au + 0.06f;
        float4 cw = warpColor(p, tFinal, tDisp, sl, u, su, eyeR, k, sgn); float as0 = tUi.sample(sl, su).a;
        if (as0 > lim) {
            if (p.hasSnap > 0.5f) cw = float4(warpColor(p, tScene, tDisp, sl, u, su, eyeR, k, sgn).rgb, 1);
            else {
                float2 st = float2(sgn * 2 / p.srcSize.x, 0); float2 q = su; bool ok = false;
                for (int h = 1; h <= 24 && !ok; h++) { q = su + st * h; if (tUi.sample(sl, q).a <= lim) ok = true; }
                cw = ok ? tFinal.sample(sl, q) : tFinal.sample(sp, u);
            }
        }
        c = mix(cw, tFinal.sample(sp, u), smoothstep(p.uiThresh * 0.75f, p.uiThresh * 1.25f, au));
    } else c = warpColor(p, p.hasScene > 0.5f ? tScene : tFinal, tDisp, sl, u, su, eyeR, k, sgn);
    if ((su.x < 0 || su.x > 1) && p.edgeClamp < 0.5f) c = float4(0, 0, 0, 1);
    // Floating stereo window: a straight black band over the strip the right eye has no data for.
    if (p.edgeWindow > 0.5f && p.hasDepth > 0.5f && sgn < 0) {
        float bw = as_type<float>(band[1]);
        if (bw > 0) c.rgb *= smoothstep(bw, bw + p.edgeRamp, u.x * p.srcSize.x);
    }
    if (p.hasScene > 0.5f && p.hasScene < 1.5f) {   // back-buffer snapshot: what differs from it is UI, kept flat
        float4 f0 = tFinal.sample(sp, u); float4 s0 = tScene.sample(sp, u);
        float3 dd = abs(f0.rgb - s0.rgb); if (max(dd.r, max(dd.g, dd.b)) > p.uiThresh) c = f0;
    }
    if (p.debug > 0.5f && p.debug < 1.5f && p.hasDepth > 0.5f) { float d = dispAt(p, tDisp, sl, u, eyeR) / p.maxDisp; c = float4(saturate(d), saturate(-d * 3), 0, 1); }
    if (p.debug > 4.5f && p.debug < 5.5f) c = half_ > 0.5f ? tFinal.sample(sp, u) : (p.hasScene > 1.5f ? float4(tUi.sample(sp, u).aaa, 1) : tScene.sample(sp, u));
    if (p.debug > 7.5f && p.debug < 8.5f) c = half_ > 0.5f ? float4(tUi.sample(sp, u).rgb, 1) : float4(tScene.sample(sp, u).rgb, 1);
    c.a = 1;
    return withCursor(p, c, u, half_);
}
