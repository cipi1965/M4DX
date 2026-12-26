// SPDX-License-Identifier: LGPL-3.0-or-later
// Typed-buffer UAVs that shaders only read (M4DX_UAV_READS): one of its own, two of an unbounded array, its size, and
// one read by the vertex shader. No UAV is written.
RWBuffer<uint> a : register(u0);
RWBuffer<uint> v : register(u1);
RWBuffer<uint> many[] : register(u0, space1);

struct VSOut { float4 pos : SV_Position; nointerpolation uint v : V; };

VSOut VSMain(uint id : SV_VertexID)
{
    VSOut o;
    o.pos = float4(id == 1 ? 3 : -1, id == 2 ? 3 : -1, 0, 1);
    o.v = v[5];
    return o;
}

uint4 PSMain(VSOut i) : SV_Target
{
    uint x = (uint)i.pos.x, n;
    a.GetDimensions(n);
    return uint4(a[x], many[NonUniformResourceIndex(1 + (x & 1))][x], n, i.v);
}

// Fills the buffer for the two above.
[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID)
{
    a[id.x] = 1000 + id.x;
}
