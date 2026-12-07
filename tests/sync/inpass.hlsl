// SPDX-License-Identifier: LGPL-3.0-or-later
// inpasstest shaders: draws of ONE render pass (same render target) that depend on each other through a
// UAV, with a D3D12 UAV barrier between them. "Mirror" accesses go to the slot of pixel (W-1-x, W-1-y),
// i.e. another pixel, usually in another tile; "own" accesses go to the pixel's own slot.
cbuffer K : register(b0) { uint salt; uint iters; };
RWStructuredBuffer<uint> u0 : register(u0);  // one uint per pixel, W x W
RWStructuredBuffer<uint> u1 : register(u1);  // the chain's output (PSChain)

static const uint W = 512;

struct VSOut { float4 pos : SV_Position; };

VSOut VSFull(uint id : SV_VertexID)
{
    float2 p = float2((id << 1) & 2, id & 2);
    VSOut o; o.pos = float4(p * 2.0 - 1.0, 0.5, 1.0); return o;
}

uint slot(uint2 c) { return c.y * W + c.x; }
uint mirror(uint2 c) { return slot(uint2(W - 1 - c.x, W - 1 - c.y)); }

// A little ALU work before the store (iters loop), so a missing wait isn't hidden by short shaders.
uint value(uint2 c)
{
    uint x = slot(c);
    [loop] for (uint k = 0; k < iters; k++)
        x = x * 1664525u + 1013904223u;
    return salt + slot(c) + (x == 0x9e3779b9u ? 1u : 0u);
}

// Producer, cross-pixel: writes its value into the MIRRORED pixel's slot.
uint PSWriteMirror(VSOut i) : SV_Target { uint2 c = uint2(i.pos.xy); u0[mirror(c)] = value(c); return 0; }
// Producer, same pixel: writes its value into its own slot. Also the writer of the write-after-read case
// (with the render target masked off in its pipeline).
uint PSWriteOwn(VSOut i) : SV_Target { uint2 c = uint2(i.pos.xy); u0[slot(c)] = value(c); return 0; }
// Consumer: its own slot to the render target.
uint PSReadOwn(VSOut i) : SV_Target { return u0[slot(uint2(i.pos.xy))]; }
// Reader for the write-after-read case: the MIRRORED pixel's slot to the render target.
uint PSReadMirror(VSOut i) : SV_Target { return u0[mirror(uint2(i.pos.xy))]; }
// One step of a chain (bench/syncbench.m `ip`): reads u0 at a scattered other pixel and at its own, writes
// u1 at its own pixel. The next step swaps u0 and u1, so it reads what this one wrote (read after write)
// and overwrites what this one read (write after read), at other pixels.
uint PSChain(VSOut i) : SV_Target
{
    uint s = slot(uint2(i.pos.xy));
    uint x = u0[(s * 7u + 13u) % (W * W)] ^ salt;
    [loop] for (uint k = 0; k < iters; k++)
        x = x * 1664525u + 1013904223u;
    uint r = x + u0[s];
    u1[s] = r;
    return r;
}
