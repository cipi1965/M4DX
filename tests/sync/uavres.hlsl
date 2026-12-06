// SPDX-License-Identifier: LGPL-3.0-or-later
// uavrestest shaders (M4DX_UAV_RESOURCE): slow writers and readers of UAVs bound through root
// descriptors, a bounded descriptor table and an unbounded one.
cbuffer K : register(b0) { uint value; uint index; uint spin; };
RWByteAddressBuffer dst : register(u0);
RWByteAddressBuffer src : register(u1);
RWByteAddressBuffer tbl[] : register(u0, space1);

// Busy work the compiler can't drop; 0 unless the LCG hits one value.
uint burn(uint seed)
{
    uint x = seed;
    [loop] for (uint i = 0; i < spin; i++)
        x = x * 1664525u + 1013904223u;
    return x == 0x9e3779b9u ? 1u : 0u;
}

// dst word 0 = value, after spinning.
[numthreads(1, 1, 1)]
void CSWrite()
{
    uint e = burn(value);
    dst.Store(0, value + e);
}

// dst word `index` = src word 0, read after spinning.
[numthreads(1, 1, 1)]
void CSCopy()
{
    uint e = burn(value);
    dst.Store(index * 4, src.Load(0) + e);
}

// tbl[index] word 0 = value, after spinning (an unbounded table: any UAV).
[numthreads(1, 1, 1)]
void CSWriteTable()
{
    uint e = burn(value);
    tbl[index].Store(0, value + e);
}

struct V { float4 pos : SV_Position; float4 col : COLOR; };

static const float2 tri[3] = { float2(-1, -1), float2(-1, 3), float2(3, -1) };

// Reads src word 0 (only reads UAVs) after spinning; the colour carries it.
V VSRead(uint id : SV_VertexID)
{
    uint e = burn(value + id);
    V o;
    o.pos = float4(tri[id], 0, 1);
    o.col = float4((float)(src.Load(0) + e) / 255.0, 0, 0, 1);
    return o;
}

V VSPlain(uint id : SV_VertexID)
{
    V o;
    o.pos = float4(tri[id], 0, 1);
    o.col = float4(0, 0, 0, 1);
    return o;
}

float4 PSColour(V i) : SV_Target { return i.col; }

// dst word 0 = value, after spinning (one pixel).
float4 PSWrite(V i) : SV_Target
{
    uint e = burn(value);
    dst.Store(0, value + e);
    return i.col;
}
