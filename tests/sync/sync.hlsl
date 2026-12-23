// SPDX-License-Identifier: LGPL-3.0-or-later
// synctest shaders: a slow compute pass writes a vertex buffer, a draw reads it.
cbuffer K : register(b0) { uint value; };
RWByteAddressBuffer buf : register(u0);

// One thread: spin (400k dependent steps: ~6 ms on an M5 Max, ~12 ms on an M2 Pro; ten times that, macOS killed
// the command buffers on the M2 Pro as "Impacting Interactivity"), then write a full-screen triangle (float2 position, float4 colour per vertex)
// whose colour encodes `value`.
[numthreads(1, 1, 1)]
void CSWrite()
{
    uint x = value;
    [loop] for (uint i = 0; i < 400000; i++)
        x = x * 1664525u + 1013904223u;
    float c = (float)(value + (x == 0x9e3779b9u ? 1u : 0u)) / 255.0;
    float2 p[3] = { float2(-1, -1), float2(-1, 3), float2(3, -1) };
    for (uint v = 0; v < 3; v++) {
        uint o = v * 24;
        buf.Store2(o, asuint(p[v]));
        buf.Store4(o + 8, asuint(float4(c, 0, 0, 1)));
    }
}

// An unrelated dispatch (the one that took the barrier before #87).
[numthreads(1, 1, 1)]
void CSOther()
{
    buf.Store(0, value);
}

// Scenario 2: copy word 0 of the slow pass's buffer (read through a root SRV) to out[value].
ByteAddressBuffer src : register(t0);
[numthreads(1, 1, 1)]
void CSRead()
{
    buf.Store(value * 4, src.Load(8));
}

struct V { float4 pos : SV_Position; float4 col : COLOR; };
V VSMain(float2 pos : POSITION, float4 col : COLOR)
{
    V o; o.pos = float4(pos, 0, 1); o.col = col; return o;
}
float4 PSMain(V i) : SV_Target { return i.col; }
