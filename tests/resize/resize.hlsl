// SPDX-License-Identifier: LGPL-3.0-or-later
// resizetest shaders (resize.cpp), compiled ahead of time with dxc (SM 6.0): resize_<entry>.dxil.
cbuffer C : register(b0) { uint2 size; uint frame; uint count; };
struct Inst { float2 c; float2 h; float z; float3 col; };
StructuredBuffer<Inst> inst : register(t0);
Texture2D<float4> t1 : register(t1);
Texture2D<float4> t2 : register(t2);
StructuredBuffer<uint> vis : register(t3);
RWStructuredBuffer<uint> list : register(u0);
RWStructuredBuffer<uint> args : register(u1);
RWTexture2D<float4> o : register(u2);
RWTexture2D<float> pyr : register(u3);
float2 centre(uint i) { return inst[i].c + 0.15 * float2(sin(frame * 0.21 + i), cos(frame * 0.17 + i * 0.7)); }
[numthreads(64, 1, 1)] void Cull(uint i : SV_DispatchThreadID)
{
    float2 c = centre(i), h = inst[i].h;
    int2 n = int2((size + 7) / 8);
    int2 a = clamp(int2((c - h) * n) - 1, 0, n - 1), b = clamp(int2((c + h) * n) + 1, 0, n - 1);
    float far = 0;
    for (int y = a.y; y <= b.y; y++) for (int x = a.x; x <= b.x; x++) far = max(far, t1.Load(int3(x, y, 0)).x);
    if (inst[i].z <= far) { uint s; InterlockedAdd(args[1], 1, s); list[s] = i | 0x80000000u; }
}
struct V { float4 p : SV_Position; nointerpolation float3 col : COLOR; };
V BoxVS(uint v : SV_VertexID, uint n : SV_InstanceID)
{
    uint i = vis[n] & 0x7fffffffu;
    float2 q = float2(v == 1 || v == 2 || v == 4, v == 2 || v == 4 || v == 5);
    float2 p = centre(i) + inst[i].h * (q * 2 - 1);
    V r; r.p = float4(p.x * 2 - 1, 1 - p.y * 2, inst[i].z, 1); r.col = inst[i].col; return r;
}
float4 BoxPS(V v) : SV_Target { return float4(v.col, 1); }
[numthreads(8, 8, 1)] void Pyramid(uint2 p : SV_DispatchThreadID)
{
    float m = 0;
    for (uint y = 0; y < 8; y++) for (uint x = 0; x < 8; x++) { uint2 q = min(p * 8 + uint2(x, y), size - 1); m = max(m, t1.Load(int3(q, 0)).x); }
    pyr[p] = m;
}
[numthreads(8, 8, 1)] void History(uint2 p : SV_DispatchThreadID) { if (all(p < size)) o[p] = lerp(t2.Load(int3(p, 0)), t1.Load(int3(p, 0)), 0.25); }
[numthreads(8, 8, 1)] void Mark(uint2 p : SV_DispatchThreadID) { if (all(p < size) && (p.x + p.y + frame) % 16 == 0) o[p] = float4(1, 1, 1, 1); }
float4 FullVS(uint id : SV_VertexID) : SV_Position { float2 p = float2((id << 1) & 2, id & 2); return float4(p * 2 - 1, 0.5, 1); }
float4 LastPS(float4 p : SV_Position) : SV_Target { return 0.5 * t1.Load(int3(p.xy, 0)) + 0.5 * t2.Load(int3(p.xy, 0)); }
