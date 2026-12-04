// SPDX-License-Identifier: LGPL-3.0-or-later
// packtest: f32tof16 / f16tof32 and MiniEngine-style R11G11B10 packing on runtime values.
StructuredBuffer<float4> inp : register(t0);
RWStructuredBuffer<uint4> outp : register(u0);

uint Pack_R11G11B10_FLOAT(float3 rgb)
{
    rgb = min(rgb, asfloat(0x477C0000));
    uint r = ((f32tof16(rgb.x) + 8) >> 4) & 0x000007FF;
    uint g = ((f32tof16(rgb.y) + 8) << 7) & 0x003FF800;
    uint b = ((f32tof16(rgb.z) + 16) << 17) & 0xFFC00000;
    return r | g | b;
}

float3 Unpack_R11G11B10_FLOAT(uint rgb)
{
    float r = f16tof32((rgb << 4) & 0x7FF0);
    float g = f16tof32((rgb >> 7) & 0x7FF0);
    float b = f16tof32((rgb >> 17) & 0x7FE0);
    return float3(r, g, b);
}

[numthreads(4, 1, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    float4 v = inp[id.x];
    uint p = Pack_R11G11B10_FLOAT(v.xyz);
    outp[id.x * 2] = uint4(f32tof16(v.x), f32tof16(v.y), f32tof16(v.z), p);
    outp[id.x * 2 + 1] = uint4(asuint(Unpack_R11G11B10_FLOAT(p)), asuint(f16tof32(f32tof16(v.w))));
}
