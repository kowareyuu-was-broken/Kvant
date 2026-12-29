// Живой цветовой фильтр игры.
//
// Тот же расчёт, что и в шейдере записи (kv-capture/shaders/quad.hlsl):
// картинка, которую видит игрок, и картинка в записи правятся одинаково.
// Полноэкранный треугольник по SV_VertexID: вершинный буфер не нужен.

cbuffer Params : register(b0)
{
    float4 adjust; // яркость, контраст, насыщенность, гамма
    float4 tint;   // умножители для красного, зелёного, синего
};

struct VSOut
{
    float4 position : SV_POSITION;
    float2 uv : TEXCOORD0;
};

VSOut VSMain(uint vertex : SV_VertexID)
{
    float2 corner = float2((vertex << 1) & 2, vertex & 2);

    VSOut output;
    output.position = float4(corner * 2.0 - 1.0, 0.0, 1.0);
    output.uv = float2(corner.x, 1.0 - corner.y);
    return output;
}

Texture2D source : register(t0);
SamplerState linearSampler : register(s0);

float4 PSMain(VSOut input) : SV_TARGET
{
    float4 color = source.Sample(linearSampler, input.uv);

    // Оттенок: тёплый поднимает красный и опускает синий.
    color.rgb *= tint.rgb;

    // Яркость и контраст вокруг середины.
    color.rgb = saturate((color.rgb - 0.5) * adjust.y + 0.5 + adjust.x);

    // Насыщенность: смешиваем с серым.
    float gray = dot(color.rgb, float3(0.2126, 0.7152, 0.0722));
    color.rgb = saturate(lerp(gray, color.rgb, adjust.z));

    // Гамма: 1.0 — без изменений.
    color.rgb = pow(color.rgb, 1.0 / max(adjust.w, 0.01));

    return color;
}