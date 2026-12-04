// SPDX-License-Identifier: LGPL-3.0-or-later
// out[i] += in[i] * k, with k a root constant, `in` an SRV table entry and `out` a root UAV.
cbuffer K : register(b0) { uint k; };
StructuredBuffer<uint> input : register(t0);
RWStructuredBuffer<uint> output : register(u0);

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID)
{
    output[id.x] += input[id.x] * k;
}
