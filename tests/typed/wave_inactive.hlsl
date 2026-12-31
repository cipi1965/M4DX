// SPDX-License-Identifier: LGPL-3.0-or-later
// A lane reads its neighbour's thread id with WaveReadLaneAt while the neighbour is inactive. D3D12 hardware returns
// the neighbour's own id; Metal leaves it undefined (M4DX_WAVE_READ_HOIST).
Buffer<uint> tin : register(t0);
RWBuffer<uint> tout : register(u0);
RWStructuredBuffer<uint> counted : register(u1);

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID, uint3 g : SV_GroupThreadID)
{
    uint lane = WaveGetLaneIndex();
    tout[id.x] = lane;
    [branch] if (tin[id.x] & 1)
        counted[id.x] = 1 + WaveReadLaneAt(g.x, lane - 1);
}
