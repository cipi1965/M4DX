// SPDX-License-Identifier: LGPL-3.0-or-later
// Same shape as DirectX-Graphics-Samples HelloTriangle: position + colour in, colour out.
struct PSInput { float4 position : SV_POSITION; float4 color : COLOR; };

PSInput VSMain(float4 position : POSITION, float4 color : COLOR)
{
    PSInput r;
    r.position = position;
    r.color = color;
    return r;
}

float4 PSMain(PSInput input) : SV_TARGET
{
    return input.color;
}
