// SPDX-License-Identifier: LGPL-3.0-or-later
// rrnarrowtest shaders (M4DX_RR_NARROW): a slow pixel shader writes a render target only at the end of a
// loop; later passes read it in the pixel shader only, or in the vertex shader (or a geometry shader).
// rrnarrowtest's `dxbc` modes compile this file at run time (vs_5_0/gs_5_0/ps_5_0) and strip its reflection.
cbuffer K : register(b0) { uint value; uint iters; };
ByteAddressBuffer t0 : register(t0);   // unrelated buffer (all zeros), read by vertex shaders
Texture2D<uint> t1 : register(t1);     // the texture the slow pass rendered

struct VSOut { float4 pos : SV_Position; nointerpolation uint v : VALUE; };

float4 corner(uint id)
{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * 2.0 - 1.0, 0.5, 1.0);
}

// Reads the unrelated buffer t0 (so the draw's vertex shader reads resources).
VSOut VSOther(uint id : SV_VertexID) { VSOut o; o.pos = corner(id); o.v = t0.Load(0); return o; }
// Reads the rendered texture t1 in the vertex shader.
VSOut VSTex(uint id : SV_VertexID) { VSOut o; o.pos = corner(id); o.v = t1.Load(int3(0, 0, 0)); return o; }

// Reads the rendered texture t1 in a geometry shader (after VSOther): an emulated GS.
[maxvertexcount(3)]
void GSTex(triangle VSOut i[3], inout TriangleStream<VSOut> s)
{
    uint v = t1.Load(int3(0, 0, 0));
    for (uint k = 0; k < 3; k++) { VSOut o = i[k]; o.v += v; s.Append(o); }
}

// Writes value + 1 after a slow loop (iters iterations).
uint PSSlow(VSOut i) : SV_Target
{
    uint x = (uint)i.pos.x * 7u + (uint)i.pos.y;
    [loop] for (uint k = 0; k < iters; k++)
        x = x * 1664525u + 1013904223u;
    return value + 1u + (x == 0x9e3779b9u ? 1u : 0u);
}
// Reads the rendered texture in the pixel shader (plus the vertex shader's zero).
uint PSTex(VSOut i) : SV_Target { return t1.Load(int3(0, 0, 0)) + i.v; }
// Passes on what the vertex shader read.
uint PSAttr(VSOut i) : SV_Target { return i.v; }
// An unrelated pass: a constant.
uint PSConst(VSOut i) : SV_Target { return value; }
