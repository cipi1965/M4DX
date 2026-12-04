// SPDX-License-Identifier: LGPL-2.1-or-later
// gathertest: Gather / GatherRed / GatherGreen / GatherBlue / GatherAlpha at the centre of a 4x4 texture.
Texture2D<float4> tex : register(t0);
SamplerState samp : register(s0);
RWStructuredBuffer<float4> outp : register(u0);
[numthreads(1, 1, 1)]
void main()
{
    float2 uv = float2(0.5, 0.5); // between texels (1,1), (2,1), (1,2), (2,2)
    outp[0] = tex.Gather(samp, uv);
    outp[1] = tex.GatherRed(samp, uv);
    outp[2] = tex.GatherGreen(samp, uv);
    outp[3] = tex.GatherBlue(samp, uv);
    outp[4] = tex.GatherAlpha(samp, uv);
}
