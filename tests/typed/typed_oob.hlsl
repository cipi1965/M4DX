// SPDX-License-Identifier: LGPL-3.0-or-later
// Typed reads and writes at indices just below 0 (0xfffffffc..0xffffffff): out of bounds, so loads
// return 0 and stores are dropped, also when the view starts at an unaligned element.
Buffer<uint> tin : register(t0);
RWBuffer<uint> tout : register(u0);
RWStructuredBuffer<uint> counted : register(u1);

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID)
{
    uint j = id.x - 4;
    tout[j] = 7000 + id.x;
    counted.IncrementCounter();
    counted[id.x] = tin[j];
}
