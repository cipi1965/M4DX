// SPDX-License-Identifier: LGPL-3.0-or-later
// dispatchordertest shaders (dispatch.cpp): one-thread dispatches, some slow, that read and write words of
// raw buffers bound as root UAVs/SRVs (u0, u1, t0) or through a descriptor table (u2, u3).
cbuffer K : register(b0) { uint value; };
RWByteAddressBuffer dst : register(u0);
RWByteAddressBuffer src : register(u1);
ByteAddressBuffer srv : register(t0);
RWByteAddressBuffer tdst : register(u2);
RWByteAddressBuffer tsrc : register(u3);

// ~3 ms (M5 Max) to ~6 ms (M2 Pro) of dependent ALU work (keep it short, see CSWrite in sync.hlsl); always returns 0, which the compiler can't know.
uint spin(uint v)
{
    uint x = v;
    [loop] for (uint i = 0; i < 200000; i++)
        x = x * 1664525u + 1013904223u;
    return x == 0x9e3779b9u ? 1u : 0u;
}

// u0[0] = value, at the end of a slow pass.
[numthreads(1, 1, 1)] void CSSlowWrite() { dst.Store(0, value + spin(value)); }
// u0[0] = value.
[numthreads(1, 1, 1)] void CSWrite() { dst.Store(0, value); }
// u0[value] = u1[0].
[numthreads(1, 1, 1)] void CSCopy() { dst.Store(value * 4, src.Load(0)); }
// u0[value] = t0[0].
[numthreads(1, 1, 1)] void CSCopySrv() { dst.Store(value * 4, srv.Load(0)); }
// u0[value] = u1[0], read at the end of a slow pass (the address depends on the spin).
[numthreads(1, 1, 1)] void CSSlowRead() { uint s = spin(value); dst.Store(value * 4, src.Load(s * 4)); }
// The same through the table: u2[0] = value slowly; u2[value] = u3[0].
[numthreads(1, 1, 1)] void CSSlowWriteT() { tdst.Store(0, value + spin(value)); }
[numthreads(1, 1, 1)] void CSCopyT() { tdst.Store(value * 4, tsrc.Load(0)); }
