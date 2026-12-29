// Шейдер растягивания и цветокоррекции.
//
// Шейдер делает две вещи: растягивает кадр под нужный размер и правит
// цвет. Оба делания — на видеокарте, без копирований через процессор.
//
// Растягивание сделано через область рисования: шейдер всегда рисует
// во весь прямоугольник, а куда именно — решает вызывающий код. Так поля
// появляются сами собой: рисуем не на всю текстуру, остальное остаётся
// чёрным.

cbuffer Params : register(b0)
{
    float4 adjust; // яркость, контраст, насыщенность, гамма
    float4 tint;   // оттенок: умножители для красного, зелёного, синего
};

struct VSOut
{
    float4 position : SV_POSITION;
    float2 uv : TEXCOORD0;
};

VSOut VSMain(uint vertex : SV_VertexID)
{
    // Полноэкранный треугольник: он не делит кадр на части, и шва между
    // ними не бывает.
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

    // Оттенок: умножаем каналы. Тёплый оттенок поднимает красный и
    // опускает синий, холодный — наоборот.
    color.rgb *= tint.rgb;

    // Яркость и контраст: контраст считается вокруг середины, иначе
    // картинка уезжает в темноту или в белое.
    color.rgb = saturate((color.rgb - 0.5) * adjust.y + 0.5 + adjust.x);

    // Насыщенность: смешиваем с серым, у серого насыщенность нулевая.
    float gray = dot(color.rgb, float3(0.2126, 0.7152, 0.0722));
    color.rgb = saturate(lerp(gray, color.rgb, adjust.z));

    // Гамма: 1.0 — без изменений, больше — светлее полутона.
    color.rgb = pow(color.rgb, 1.0 / max(adjust.w, 0.01));

    return color;
}
