// SPDX-License-Identifier: LGPL-3.0-or-later
// renderdepstest shaders (M4DX_RENDER_DEPS): slow dispatches that write (or read) a resource only at the end,
// and draws that read it (or write it) first thing, through every kind of binding.
cbuffer K : register(b0) { uint value; uint iters; uint4 w; };
cbuffer C : register(b1) { uint cval; };
RWByteAddressBuffer u0 : register(u0);
ByteAddressBuffer t0 : register(t0);
Texture2D<uint> t1 : register(t1);
RWTexture2D<uint> u1 : register(u1);

struct VSOut { float4 pos : SV_Position; nointerpolation uint v : VALUE; };

float4 corner(uint id)
{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * 2.0 - 1.0, 0.5, 1.0);
}

uint spin(uint seed)
{
    uint x = seed;
    [loop] for (uint i = 0; i < iters; i++)
        x = x * 1664525u + 1013904223u;
    return x == 0x9e3779b9u ? 1u : 0u;  // never in practice; keeps the loop
}

// A full-screen triangle (index or vertex id 0..2).
VSOut VSFull(uint id : SV_VertexID) { VSOut o; o.pos = corner(id); o.v = 0; return o; }
// The vertex attribute VALUE (a vertex buffer written by a dispatch).
VSOut VSAttr(uint id : SV_VertexID, uint a : VALUE) { VSOut o; o.pos = corner(id); o.v = a; return o; }
// t0 read by the vertex shader.
VSOut VSSrv(uint id : SV_VertexID) { VSOut o; o.pos = corner(id); o.v = t0.Load(0); return o; }

uint PSConst(VSOut i) : SV_Target { return value; }
uint PSAttr(VSOut i) : SV_Target { return i.v; }
uint PSCbv(VSOut i) : SV_Target { return cval; }
uint PSSrv(VSOut i) : SV_Target { return t0.Load(0); }
uint PSTex(VSOut i) : SV_Target { return t1.Load(int3(0, 0, 0)); }

// Unrelated slow pass.
uint PSHeavy(VSOut i) : SV_Target
{
    uint x = (uint)i.pos.x * 7u + (uint)i.pos.y;
    [loop] for (uint k = 0; k < iters; k++)
        x = x * 1664525u + 1013904223u;
    return x;
}

// Writes w to u0 after the loop (iters 0: at once).
[numthreads(1, 1, 1)]
void CSStore4() { u0.Store4(0, w + spin(value)); }
// Writes value to texel (0,0) of u1 after the loop.
[numthreads(1, 1, 1)]
void CSTex() { u1[uint2(0, 0)] = value + spin(value); }
// Reads texel (0,0) of t1 after the loop into u0 word w.x.
[numthreads(1, 1, 1)]
void CSLateRead() { uint s = spin(value); u0.Store(w.x * 4, t1.Load(int3(0, 0, 0)) + s); }
