// SPDX-License-Identifier: LGPL-3.0-or-later
// shaderbench MSC workload: an ALU-heavy compute shader that goes DXC -> DXIL -> Metal Shader Converter -> metallib,
// so bench/shaderbench.m can time the same MSC-made code built with the classic and the MTL4Compiler pipeline APIs.
//   tools/compile-hlsl.sh cs_6_0 main bench/shaderbench_msc.hlsl <out>/msc_cs.dxil
//   ~/Developer/toolchains/msc-4.0b3/bin/metal-shaderconverter <out>/msc_cs.dxil -o <out>/msc_cs.metallib
// No root signature: MSC's default layout puts u0 in the top-level argument buffer (buffer(2)).
RWByteAddressBuffer outp : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    float x = float(tid.x & 1023) * 1e-3f, y = 1.0f, z = float(tid.x >> 10) * 1e-4f;
    [loop] for (uint i = 0; i < 384; i++)
    {
        x = mad(x, 1.000001f, 0.5f);
        y = mad(y, x, -0.25f);
        z = mad(z, y, x * 0.125f);
        x = frac(x + y);
        y = frac(y * 1.5f + z);
    }
    outp.Store(tid.x * 4, asuint(x + y + z));
}
