//! Растягивание и цветокоррекция на видеокарте.
//!
//! ## Почему шейдер
//!
//! Растянуть кадр можно было бы и на процессоре, но тогда каждый кадр
//! копируется дважды: из видеопамяти в память и обратно. При 1080p это
//! почти полгигабайта в секунду — и видеокарта всё это время простаивает.
//! Шейдер делает то же самое на самой карте, без единого копирования.
//!
//! ## Почему шейдер компилируется во время работы
//!
//! Готовый байткод можно было бы положить в программу заранее, но тогда
//! сборка потребует компилятора шейдеров на каждом компьютере, где её
//! собирают. Компиляция во время работы требует только самой Windows:
//! `d3dcompiler_47.dll` есть в системе всегда.
//!
//! ## Что умеет
//!
//! * Растягивание под нужный размер — с полями или без них.
//! * Яркость, контраст и насыщенность — настраиваются пользователем.

use anyhow::{Context, Result};

use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_COMPARISON_FUNC,
    D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};

/// Параметры цветокоррекции.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Adjust {
    /// Яркость: от -1 до 1.
    pub brightness: f32,
    /// Контраст: от 0 до 3, единица — как есть.
    pub contrast: f32,
    /// Насыщенность: от 0 до 3, единица — как есть.
    pub saturation: f32,
    /// Гамма: от 0.5 до 2.5, единица — как есть.
    pub gamma: f32,
    /// Теплота: от -1 до 1.
    pub temperature: f32,
    /// Оттенок: умножители для красного, зелёного и синего.
    pub tint: [f32; 3],
}

impl Default for Adjust {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            temperature: 0.0,
            tint: [1.0, 1.0, 1.0],
        }
    }
}

/// Параметры, которые видит шейдер.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct ShaderParams {
    adjust: [f32; 4],
    tint: [f32; 4],
}

/// Готовый код шейдера вершин: собран при сборке программы.
static VERTEX_CODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vertex.bin"));

/// Готовый код шейдера пикселей: собран при сборке программы.
static PIXEL_CODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pixel.bin"));

/// Код шейдеров.
///
/// Пустой код означает, что при сборке не было компилятора шейдеров:
/// тогда растягивание и правка цвета просто не работают.
pub fn compile_shaders() -> Result<(Vec<u8>, Vec<u8>)> {
    if VERTEX_CODE.is_empty() || PIXEL_CODE.is_empty() {
        anyhow::bail!("шейдеры не собраны: нужен компилятор Windows SDK (fxc.exe)");
    }
    Ok((VERTEX_CODE.to_vec(), PIXEL_CODE.to_vec()))
}

/// Правит цвета кадра на процессоре.
///
/// Это запасной путь: он нужен, когда видеокарта недоступна или шейдеры не
/// собраны. Работает медленно — на кадр в полном разрешении уходит
/// несколько миллисекунд, — но работает всегда.
///
/// Пиксели в формате BGRA, как их отдаёт захват.
pub fn adjust_pixels(pixels: &mut [u8], adjust: Adjust) {
    if adjust == Adjust::default() {
        return;
    }

    let warmth = 0.15 * adjust.temperature.clamp(-1.0, 1.0);
    let tint_r = adjust.tint[0] * (1.0 + warmth);
    let tint_g = adjust.tint[1];
    let tint_b = adjust.tint[2] * (1.0 - warmth);
    let gamma = adjust.gamma.clamp(0.5, 2.5);

    for pixel in pixels.chunks_exact_mut(4) {
        // Значения каналов: 0 — чёрный, 255 — белый.
        let mut blue = pixel[0] as f32 / 255.0;
        let mut green = pixel[1] as f32 / 255.0;
        let mut red = pixel[2] as f32 / 255.0;

        // Оттенок.
        red *= tint_r;
        green *= tint_g;
        blue *= tint_b;

        // Яркость и контраст: контраст считается вокруг середины.
        red = (red - 0.5) * adjust.contrast + 0.5 + adjust.brightness;
        green = (green - 0.5) * adjust.contrast + 0.5 + adjust.brightness;
        blue = (blue - 0.5) * adjust.contrast + 0.5 + adjust.brightness;

        // Насыщенность: смешиваем с серым.
        let gray = red * 0.2126 + green * 0.7152 + blue * 0.0722;
        red = gray + (red - gray) * adjust.saturation;
        green = gray + (green - gray) * adjust.saturation;
        blue = gray + (blue - gray) * adjust.saturation;

        // Гамма применяется последней: так она не ломает контраст.
        red = red.clamp(0.0, 1.0).powf(1.0 / gamma);
        green = green.clamp(0.0, 1.0).powf(1.0 / gamma);
        blue = blue.clamp(0.0, 1.0).powf(1.0 / gamma);

        pixel[0] = (blue.clamp(0.0, 1.0) * 255.0) as u8;
        pixel[1] = (green.clamp(0.0, 1.0) * 255.0) as u8;
        pixel[2] = (red.clamp(0.0, 1.0) * 255.0) as u8;
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Яркость просто сдвигает каналы.
    #[test]
    fn яркость_сдвигает_каналы() {
        let mut pixels = vec![0u8; 4];
        pixels[0] = 100;
        pixels[1] = 100;
        pixels[2] = 100;

        adjust_pixels(
            &mut pixels,
            Adjust {
                brightness: 0.1,
                ..Adjust::default()
            },
        );

        // 100 + 0.1 * 255 = 125,5 — округляем вниз.
        assert_eq!(pixels[0], 125);
        assert_eq!(pixels[1], 125);
        assert_eq!(pixels[2], 125);
    }

    /// Нулевая насыщенность делает кадр серым.
    #[test]
    fn нулевая_насыщенность_делает_серым() {
        let mut pixels = vec![0u8; 4];
        pixels[0] = 20; // синий
        pixels[1] = 200; // зелёный
        pixels[2] = 90; // красный

        adjust_pixels(
            &mut pixels,
            Adjust {
                saturation: 0.0,
                ..Adjust::default()
            },
        );

        assert_eq!(pixels[0], pixels[1]);
        assert_eq!(pixels[1], pixels[2]);
    }

    /// Обычные настройки не трогают кадр.
    #[test]
    fn обычные_настройки_кадр_не_трогают() {
        let mut pixels = vec![1u8, 2, 3, 255];
        let before = pixels.clone();
        adjust_pixels(&mut pixels, Adjust::default());
        assert_eq!(pixels, before);
    }
}

/// Конвейер обработки кадра.
pub struct Effect {
    /// Шейдер вершин.
    vertex: ID3D11VertexShader,
    /// Шейдер пикселей.
    pixel: ID3D11PixelShader,
    /// Линейный сэмплер: без него картинка после растягивания будет рваной.
    sampler: ID3D11SamplerState,
    /// Буфер с параметрами.
    constants: ID3D11Buffer,
    /// Состояние растеризатора: полный экран рисуется без отсечения.
    rasterizer: ID3D11RasterizerState,
    /// Устройство: нужно для создания видов текстур.
    device: ID3D11Device,
}

impl Effect {
    /// Создаёт конвейер.
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let (vertex_code, pixel_code) = compile_shaders()?;

        let mut vertex: Option<ID3D11VertexShader> = None;
        // SAFETY: байткод скомпилирован и жив.
        unsafe {
            device
                .CreateVertexShader(&vertex_code, None, Some(&mut vertex))
                .context("не удалось создать шейдер вершин")?;
        }
        let vertex = vertex.context("видеокарта не вернула шейдер вершин")?;

        let mut pixel: Option<ID3D11PixelShader> = None;
        // SAFETY: байткод скомпилирован и жив.
        unsafe {
            device
                .CreatePixelShader(&pixel_code, None, Some(&mut pixel))
                .context("не удалось создать шейдер пикселей")?;
        }
        let pixel = pixel.context("видеокарта не вернула шейдер пикселей")?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_FUNC(1),
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: 8000.0,
        };

        let mut sampler: Option<ID3D11SamplerState> = None;
        // SAFETY: описание настоящее.
        unsafe {
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .context("не удалось создать сэмплер")?;
        }
        let sampler = sampler.context("видеокарта не вернула сэмплер")?;

        // Буфер параметров: в него пишутся яркость, контраст и насыщенность.
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<ShaderParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        // Начальные значения — те же, что у правок по умолчанию. Буфер
        // не должен оставаться нулевым: нулевой контраст и гамма
        // превращают любой кадр в чёрный.
        let initial = ShaderParams {
            adjust: [0.0, 1.0, 1.0, 1.0],
            tint: [1.0, 1.0, 1.0, 1.0],
        };
        let initial_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&initial as *const ShaderParams).cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut constants: Option<ID3D11Buffer> = None;
        // SAFETY: описание и начальные данные настоящие.
        unsafe {
            device
                .CreateBuffer(&desc, Some(&initial_data), Some(&mut constants))
                .context("не удалось создать буфер параметров")?;
        }
        let constants = constants.context("видеокарта не вернула буфер параметров")?;

        let rasterizer_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: windows::core::BOOL(0),
            DepthClipEnable: windows::core::BOOL(0),
            ScissorEnable: windows::core::BOOL(0),
            MultisampleEnable: windows::core::BOOL(0),
            AntialiasedLineEnable: windows::core::BOOL(0),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
        };
        let mut rasterizer: Option<ID3D11RasterizerState> = None;
        // SAFETY: описание настоящее, указатель на результат жив.
        unsafe {
            device
                .CreateRasterizerState(&rasterizer_desc, Some(&mut rasterizer))
                .context("не удалось создать состояние растеризатора")?;
        }
        let rasterizer = rasterizer.context("видеокарта не вернула состояние растеризатора")?;

        Ok(Self {
            vertex,
            pixel,
            sampler,
            constants,
            rasterizer,
            device: device.clone(),
        })
    }

    /// Рисует исходный кадр в целевой текстуре.
    ///
    /// `viewport` — куда именно рисовать в целевой текстуре: ширина,
    /// высота и смещение. Он же определяет, будут ли поля: если рисовать
    /// не на всю текстуру, остальное остаётся чёрным.
    pub fn render(
        &self,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        destination: &ID3D11Texture2D,
        viewport: (f32, f32, f32, f32),
        adjust: Adjust,
    ) -> Result<()> {
        // Параметры шейдера пишем в буфер.
        let warmth = 0.15 * adjust.temperature.clamp(-1.0, 1.0);
        let params = ShaderParams {
            adjust: [
                adjust.brightness,
                adjust.contrast,
                adjust.saturation,
                adjust.gamma.clamp(0.5, 2.5),
            ],
            tint: [
                adjust.tint[0] * (1.0 + warmth),
                adjust.tint[1],
                adjust.tint[2] * (1.0 - warmth),
                1.0,
            ],
        };
        // SAFETY: буфер создан для записи с процессора.
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if context
                .Map(
                    &self.constants,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
                .is_ok()
            {
                std::ptr::copy_nonoverlapping(
                    (&params as *const ShaderParams).cast::<u8>(),
                    mapped.pData.cast::<u8>(),
                    std::mem::size_of::<ShaderParams>(),
                );
                let _ = context.Unmap(&self.constants, 0);
            }
        }

        // Вид исходной текстуры для шейдера.
        let mut source_view: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: текстура настоящая.
        unsafe {
            self.device
                .CreateShaderResourceView(source, None, Some(&mut source_view))
                .context("не удалось создать вид текстуры")?;
        }
        let source_view = source_view.context("видеокарта не вернула вид текстуры")?;

        // Куда рисуем.
        let mut target_view: Option<ID3D11RenderTargetView> = None;
        // SAFETY: текстура настоящая.
        unsafe {
            self.device
                .CreateRenderTargetView(destination, None, Some(&mut target_view))
                .context("не удалось создать вид для рисования")?;
        }
        let target_view = target_view.context("видеокарта не вернула вид для рисования")?;

        let view = D3D11_VIEWPORT {
            TopLeftX: viewport.2,
            TopLeftY: viewport.3,
            Width: viewport.0,
            Height: viewport.1,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: все ресурсы настоящие и живут до конца вызова.
        unsafe {
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.pixel, None);
            context.PSSetShaderResources(0, Some(&[Some(source_view.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            // Параметры читает пиксельный шейдер: без отдельной привязки
            // он получил бы нули, а с ними контраст 0 превращает кадр
            // в чёрный.
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.OMSetRenderTargets(Some(&[Some(target_view.clone())]), None);
            context.RSSetState(&self.rasterizer);
            context.RSSetViewports(Some(&[view]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.Draw(3, 0);
        }

        Ok(())
    }
}
