// SPDX-License-Identifier: LGPL-2.1-or-later
// bctest: Load every texel of a block-compressed texture into a structured buffer.
Texture2D<float4> tex : register(t0);
RWStructuredBuffer<float4> outp : register(u0);
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    outp[id.y * 8 + id.x] = tex.Load(int3(id.xy, 0));
}
