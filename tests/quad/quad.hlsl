// SPDX-License-Identifier: LGPL-3.0-or-later
// Textured quad exercising every root parameter kind: root constants (b0), a root CBV (b1),
// an SRV descriptor table (t0) and a sampler descriptor table (s0).
cbuffer Tint : register(b0) { float4 tint; };
cbuffer Offset : register(b1) { float4 offset; };
Texture2D tex : register(t0);
SamplerState samp : register(s0);

struct PSInput { float4 position : SV_POSITION; float2 uv : TEXCOORD; };

PSInput VSMain(float2 position : POSITION, float2 uv : TEXCOORD)
{
    PSInput r;
    r.position = float4(position + offset.xy, 0.0, 1.0);
    r.uv = uv;
    return r;
}

float4 PSMain(PSInput input) : SV_TARGET
{
    return tex.Sample(samp, input.uv) * tint;
}
