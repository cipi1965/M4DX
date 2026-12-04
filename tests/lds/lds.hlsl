// SPDX-License-Identifier: LGPL-2.1-or-later
// ldstest: several groupshared arrays filled by a strided loop (like MiniEngine's TAA/sharpen),
// then read back at neighbouring indices after a group barrier.
#define TILE 100
groupshared float gs_R[TILE];
groupshared float gs_G[TILE];
groupshared float gs_B[TILE];
groupshared float gs_W[TILE];
RWStructuredBuffer<float4> outp : register(u0);
[numthreads(8, 8, 1)]
void main(uint3 GTid : SV_GroupThreadID, uint GI : SV_GroupIndex)
{
    for (uint i = GI; i < TILE; i += 64)
    {
        gs_R[i] = i;
        gs_G[i] = 1000 + i;
        gs_B[i] = 2000 + i;
        gs_W[i] = 3000 + i;
    }
    GroupMemoryBarrierWithGroupSync();
    uint idx = (GTid.x + 1) + (GTid.y + 1) * 10;
    outp[GI * 2] = float4(gs_R[idx], gs_G[idx], gs_B[idx], gs_W[idx]);
    outp[GI * 2 + 1] = float4(gs_R[idx - 1], gs_G[idx + 1], gs_B[idx - 10], gs_W[idx + 10]);
}
