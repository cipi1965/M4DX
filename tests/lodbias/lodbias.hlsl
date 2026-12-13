// SPDX-License-Identifier: LGPL-3.0-or-later
// lodbiastest: sampler MipLODBias with SampleLevel and SampleGrad (and SampleCmpLevelZero), through four
// descriptor-heap samplers (s0-s3) and one static sampler (s4). The texture's mips hold distinct constant
// values, so the trilinear result gives the LOD the sampler used.
Texture2D<float4> tex : register(t0);
Texture2D<float> dtex : register(t1);
SamplerState s0 : register(s0);
SamplerState s1 : register(s1);
SamplerState s2 : register(s2);
SamplerState s3 : register(s3);
SamplerState s4 : register(s4);
SamplerComparisonState sc : register(s5);
RWStructuredBuffer<float> outp : register(u0);

float probe(SamplerState s, uint op)
{
    float2 uv = float2(0.5, 0.5);
    const float levels[3] = { 0.0, 1.0, 2.25 };
    if (op < 3) return tex.SampleLevel(s, uv, levels[op]).r;
    float g = op == 3 ? 1.41421356 / 16.0 : 2.0 / 16.0; // gradient LOD 0.5 / 1.0 on the 16x16 mip 0
    return tex.SampleGrad(s, uv, float2(g, 0), float2(0, g)).r;
}

[numthreads(1, 1, 1)]
void main()
{
    for (uint op = 0; op < 5; op++) {
        outp[0 * 5 + op] = probe(s0, op);
        outp[1 * 5 + op] = probe(s1, op);
        outp[2 * 5 + op] = probe(s2, op);
        outp[3 * 5 + op] = probe(s3, op);
        outp[4 * 5 + op] = probe(s4, op);
    }
    outp[25] = dtex.SampleCmpLevelZero(sc, float2(0.5, 0.5), 0.5);
}
