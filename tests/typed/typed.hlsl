// SPDX-License-Identifier: LGPL-2.1-or-later
// Typed buffer SRV (Buffer<uint>), typed UAV (RWBuffer<uint>), and a structured UAV with a hidden
// counter (IncrementCounter): out[i] = in[i] * 2, and the counter ends at the thread count.
Buffer<uint> tin : register(t0);
RWBuffer<uint> tout : register(u0);
RWStructuredBuffer<uint> counted : register(u1);

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID)
{
    tout[id.x] = tin[id.x] * 2;
    uint slot = counted.IncrementCounter();
    counted[slot] = id.x;
}
