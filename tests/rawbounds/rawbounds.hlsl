// SPDX-License-Identifier: LGPL-3.0-or-later
// Out-of-bounds raw and structured buffer accesses through descriptor-table views (rawboundstest).
// D3D12 checks raw (ByteAddressBuffer) accesses per 32-bit component: the components of a vector load
// past the view's end read 0, those of a vector store are dropped, the rest are read/written. A
// structured access whose element is past the view reads 0 / is dropped. Out-of-range atomics don't
// write and return 0. Views (see rawbounds.cpp): T0 raw 7 dwords of A, T1 stride-16 structured 3
// elements of A, T2 raw 7 dwords of A read as StructuredBuffer<uint4> (undefined in D3D12), U0 raw
// 7 dwords of B at dword 16, U1 stride-16 structured 3 elements of B at dword 32, U2 stride-4
// structured 5 elements of B at dword 64, U3 raw 7 dwords of B at dword 96 written as structured
// (undefined), U4 the output.
ByteAddressBuffer T0 : register(t0);
StructuredBuffer<uint4> T1 : register(t1);
StructuredBuffer<uint4> T2 : register(t2);
RWByteAddressBuffer U0 : register(u0);
RWStructuredBuffer<uint4> U1 : register(u1);
RWStructuredBuffer<uint> U2 : register(u2);
RWStructuredBuffer<uint4> U3 : register(u3);
RWByteAddressBuffer U4 : register(u4);
cbuffer K : register(b0) { uint zero; };   // 0: keeps the offsets out of the compiler's reach

[numthreads(1, 1, 1)]
void main()
{
    uint z = zero;
    // Loads (raw: per component).
    U4.Store4(0, T0.Load4(z + 16));    // A4 A5 A6 0
    U4.Store4(16, T0.Load4(z + 28));   // 0 0 0 0
    U4.Store4(32, T0.Load4(z + 0));    // A0 A1 A2 A3
    U4.Store2(48, T0.Load2(z + 24));   // A6 0
    U4.Store3(56, T0.Load3(z + 20));   // A5 A6 0
    U4.Store(68, T0.Load(z + 24));     // A6
    U4.Store(72, T0.Load(z + 28));     // 0
    // Structured loads (per element).
    U4.Store4(80, T1[z + 2]);          // A8 A9 A10 A11
    U4.Store4(96, T1[z + 3]);          // 0 0 0 0
    // Undefined: a raw view read as stride-16 structured, element 1 straddles the end (bytes 16..31 of 28).
    U4.Store4(112, T2[z + 1]);
    // Raw stores (per component).
    U0.Store3(z + 0, uint3(0xC0, 0xC1, 0xC2));             // B16..18
    U0.Store4(z + 16, uint4(0xB0, 0xB1, 0xB2, 0xB3));      // B20..22, B23 untouched
    U0.Store2(z + 28, uint2(0xD0, 0xD1));                  // nothing
    // Structured stores (per element), full and partial masks.
    U1[z + 1] = uint4(0xE0, 0xE1, 0xE2, 0xE3);             // B36..39
    U1[z + 3] = uint4(0xF0, 0xF1, 0xF2, 0xF3);             // nothing (B44..47)
    U1[z + 2].yz = uint2(0x60, 0x61);                      // B41, B42
    // Atomics.
    uint o1, o2, o3, o4, o5;
    U0.InterlockedAdd(z + 12, 5u, o1);                      // B19 += 5, returns the old value
    U0.InterlockedAdd(z + 28, 5u, o2);                      // nothing, returns 0
    U0.InterlockedCompareExchange(z + 28, 0xAAAAAAAAu, 1u, o3); // nothing, returns 0
    InterlockedAdd(U2[z + 4], 7u, o4);                      // B68 += 7
    InterlockedAdd(U2[z + 5], 7u, o5);                      // nothing (B69), returns 0
    U4.Store4(128, uint4(o1, o2, o3, o4));
    U4.Store(144, o5);
    // Undefined: a raw view written as stride-16 structured, element 1 straddles the end. B103 (past
    // the view) must stay untouched; B100..102 get the in-range components (per-component checks) or not.
    U3[z + 1] = uint4(0x90, 0x91, 0x92, 0x93);
}
