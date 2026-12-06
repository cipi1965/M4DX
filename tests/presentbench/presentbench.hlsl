// SPDX-License-Identifier: LGPL-3.0-or-later
// presentbench: a compute load whose GPU cost is set per dispatch (root constant `iters`).
cbuffer K : register(b0) { uint iters; };
RWByteAddressBuffer buf : register(u0);

[numthreads(64, 1, 1)]
void CSLoad(uint3 id : SV_DispatchThreadID)
{
    uint x = id.x;
    [loop] for (uint i = 0; i < iters; i++)
        x = x * 1664525u + 1013904223u;
    if (x == 0x9e3779b9u)
        buf.Store(0, x);
}
