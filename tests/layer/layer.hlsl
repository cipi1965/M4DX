// SPDX-License-Identifier: LGPL-3.0-or-later
// layertest: a pass-through "write to slice" GS (the shape of UE4's translucency-volume WriteToSliceMainGS).
cbuffer C : register(b0) { uint MinZ; };
struct VSOut { float2 uv : TEXCOORD0; float4 pos : SV_Position; uint layer : TEXCOORD1; };
struct GSOut { float2 uv : TEXCOORD0; float4 pos : SV_Position; uint layer : SV_RenderTargetArrayIndex; };

VSOut VSMain(float2 p : POSITION, uint inst : SV_InstanceID)
{
    VSOut o;
    o.uv = p * 0.5 + 0.5;
    o.pos = float4(p, 0, 1);
    o.layer = inst + MinZ;
    return o;
}

// Variant adding a vertex attribute (0 in every vertex) to the layer: equal across each triangle, but not
// provably so, so M4DX keeps the GS emulation for it. Same image expected.
VSOut VSAttr(float2 p : POSITION, uint extra : LAYER, uint inst : SV_InstanceID)
{
    VSOut o = VSMain(p, inst);
    o.layer += extra;
    return o;
}

[maxvertexcount(3)]
void GSMain(triangle VSOut i[3], inout TriangleStream<GSOut> s)
{
    GSOut o;
    o.uv = i[0].uv; o.pos = i[0].pos; o.layer = i[0].layer; s.Append(o);
    o.uv = i[1].uv; o.pos = i[1].pos; o.layer = i[1].layer; s.Append(o);
    o.uv = i[2].uv; o.pos = i[2].pos; o.layer = i[2].layer; s.Append(o);
}

float4 PSMain(GSOut i) : SV_Target
{
    return float4((i.layer * 40 + 10) / 255.0, i.uv.x, 0, 1);
}
