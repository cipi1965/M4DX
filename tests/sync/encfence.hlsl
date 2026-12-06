// SPDX-License-Identifier: LGPL-3.0-or-later
// encfencetest shaders (M4DX_ENC_FENCE): slow render passes that produce data, unrelated slow passes, and
// dispatches that read the data as soon as they start.
cbuffer K : register(b0) { uint value; uint iters; };
RWByteAddressBuffer u0 : register(u0);
RWByteAddressBuffer u1 : register(u1);
ByteAddressBuffer t0 : register(t0);
Texture2D<uint> t1 : register(t1);

float4 VSFull(uint id : SV_VertexID) : SV_Position
{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * 2.0 - 1.0, 0.5, 1.0);
}

uint spin(float4 pos)
{
    uint x = (uint)pos.x * 7u + (uint)pos.y;
    [loop] for (uint i = 0; i < iters; i++)
        x = x * 1664525u + 1013904223u;
    return x == 0x9e3779b9u ? 1u : 0u;  // never in practice; keeps the loop
}

// Producer: every pixel = value, written after the loop.
uint PSValue(float4 pos : SV_Position) : SV_Target
{
    return value + spin(pos);
}

// Producer through a UAV: pixel (0,0) stores value into u0 after the loop.
uint PSUav(float4 pos : SV_Position) : SV_Target
{
    uint s = spin(pos);
    if ((uint)pos.x == 0 && (uint)pos.y == 0)
        u0.Store(0, value + s);
    return value;
}

// Unrelated slow pass.
float4 PSHeavy(float4 pos : SV_Position) : SV_Target
{
    return float4((float)spin(pos), 0, 0, 1);
}

// Reads t0 (a root SRV buffer) after the loop: the dispatch after it must not have overwritten it yet.
uint PSReadLate(float4 pos : SV_Position) : SV_Target
{
    uint s = spin(pos);
    return t0.Load(0) + s;
}

// Consumers: read first, no loop.
[numthreads(1, 1, 1)]
void CSReadTex() { u0.Store(value * 4, t1.Load(int3(0, 0, 0))); }
[numthreads(1, 1, 1)]
void CSReadBuf() { u0.Store(value * 4, t0.Load(0)); }
[numthreads(1, 1, 1)]
void CSCopyUav() { u1.Store(value * 4, u0.Load(0)); }
[numthreads(1, 1, 1)]
void CSWrite() { u0.Store(0, value); }
