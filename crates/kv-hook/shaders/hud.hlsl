cbuffer HudParams : register(b0)
{
    float opacity;
    float3 padding;
};

struct VSIn
{
    float2 position : POSITION;
    float2 uv : TEXCOORD0;
};

struct VSOut
{
    float4 position : SV_POSITION;
    float2 uv : TEXCOORD0;
};

VSOut VSMain(VSIn input)
{
    VSOut output;
    output.position = float4(input.position, 0.0, 1.0);
    output.uv = input.uv;
    return output;
}

Texture2D hudTexture : register(t0);
SamplerState hudSampler : register(s0);

float4 PSMain(VSOut input) : SV_TARGET
{
    float4 color = hudTexture.Sample(hudSampler, input.uv);
    return float4(color.rgb, color.a * opacity);
}
