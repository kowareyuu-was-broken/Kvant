//! Растягивание и цветокоррекция кадра.
//!
//! ## Как это устроено
//!
//! Всё делает шейдер на видеокарте: он читает исходный кадр и рисует его
//! в готовую текстуру нужного размера, попутно поправляя цвет. Копирований
//! через процессор нет ни одного.
//!
//! ## Два режима растягивания
//!
//! * Заполнить (`Wide`): кадр растягивается на всю ширину, чёрных полос
//!   нет, но пропорции меняются — круг становится овалом.
//! * С полями (`Bars`): пропорции сохраняются, по краям чёрные поля.
//!
//! Что выбрать — решает игра. В шутерах и гонках, где важны углы и
//! размеры объектов, искажение пропорций ломает прицел и ощущение
//! скорости: там нужны поля. В шутерах от первого лица, в стратегиях и
//! там, где картинка важнее геометрии, — заполнение: картинка крупнее, а
//! плеер всё равно масштабирует её под свой размер.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::shader::{Adjust, Effect};

/// Режим растягивания: живёт в конфиге, потому что это настройка.
pub use kv_core::config::StretchMode as Mode;

/// Растягивает кадры и правит цвет.
///
/// Текстура-приёмник и шейдеры создаются один раз: пересоздавать их
/// каждый кадр незачем.
pub struct Scaler {
    /// Режим растягивания.
    mode: Mode,
    /// Размер результата.
    target: (u32, u32),
    /// Текстура, в которую рисуется результат.
    texture: Option<ID3D11Texture2D>,
    /// Шейдеры.
    effect: Option<Effect>,
    /// Правки цвета.
    adjust: Adjust,
    /// Переставлять ли каналы RGBA → BGRA.
    ///
    /// Даже без масштабирования и правок шейдер обязателен: кодировщик
    /// принимает только BGRA8.
    convert: bool,
}

impl Scaler {
    /// Создаёт растягиватель.
    ///
    /// `target` — размер результата в пикселях.
    pub fn new(mode: Mode, target: (u32, u32), adjust: Adjust) -> Self {
        Self {
            mode,
            target,
            texture: None,
            effect: None,
            adjust,
            convert: false,
        }
    }

    /// Включает перестановку каналов RGBA → BGRA.
    pub fn with_conversion(mut self, convert: bool) -> Self {
        self.convert = convert;
        self
    }

    /// Размер результата.
    pub fn target(&self) -> (u32, u32) {
        self.target
    }

    /// Меняет правки цвета на ходу.
    pub fn set_adjust(&mut self, adjust: Adjust) {
        self.adjust = adjust;
    }

    /// Нужно ли что-то делать с кадром.
    pub fn is_active(&self) -> bool {
        self.convert || self.mode.is_on() || self.adjust != Adjust::default()
    }

    /// Растягивает кадр и возвращает текстуру с результатом.
    ///
    /// Возвращает исходную текстуру, если делать нечего: лишнего
    /// копирования в этом случае не происходит вовсе.
    pub fn apply(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let (target_width, target_height) = self.target;
        let (source_width, source_height) = texture_size(source);

        // Рисовать нечего, только если кадр уже нужного размера и правок
        // цвета нет. Пресет разрешения включает шейдер даже без
        // растягивания: иначе запись осталась бы в родном размере.
        if !self.is_active() && (source_width, source_height) == self.target {
            return Ok(source.clone());
        }

        self.ensure_texture(device)?;
        if self.effect.is_none() {
            self.effect = Some(Effect::new(device)?);
        }

        // Прямоугольник, куда ложится кадр. При сохранении пропорций он
        // исходного размера и стоит по центру: поля по краям.
        let (viewport_width, viewport_height, offset_x, offset_y) = match self.mode {
            Mode::Bars => {
                // Масштаб по высоте: высота остаётся, ширина добирается
                // полями.
                let scale = f64::from(target_height) / f64::from(source_height.max(1));
                let width = (f64::from(source_width) * scale).round() as f32;
                let width = width.min(target_width as f32);
                (
                    width,
                    target_height as f32,
                    (target_width as f32 - width) / 2.0,
                    0.0,
                )
            }
            _ => (target_width as f32, target_height as f32, 0.0, 0.0),
        };

        let texture = self.texture.clone().context("текстура не создана")?;
        let effect = self.effect.as_ref().context("шейдеры не созданы")?;

        effect.render(
            context,
            source,
            &texture,
            (viewport_width, viewport_height, offset_x, offset_y),
            self.adjust,
        )?;

        Ok(texture)
    }

    /// Создаёт текстуру-приёмник, если её ещё нет.
    fn ensure_texture(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.texture.is_some() {
            return Ok(());
        }

        let (width, height) = self.target;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: описание настоящее, указатель на результат жив.
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("не удалось создать текстуру результата")?;
        }

        self.texture = Some(texture.context("видеокарта не вернула текстуру")?);
        Ok(())
    }
}

/// Размер текстуры в пикселях.
fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// Размер кадра под широкий экран: высота та же, ширина — по пропорциям 16:9.
///
/// Ширина округляется к чётному числу: кодировщик работает с парами
/// пикселей, нечётный размер он принимает через раз.
pub fn wide_size(source: (u32, u32)) -> (u32, u32) {
    let (width, height) = source;
    if width == 0 || height == 0 {
        return source;
    }

    let wide = (u64::from(height) * 16 / 9) as u32;
    // Чётное число вверх: лучше лишний пиксель, чем отказ кодировщика.
    let wide = if wide % 2 == 0 { wide } else { wide + 1 };
    (wide, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Режим «выключено» ничего не меняет.
    #[test]
    fn выключенный_режим_не_меняет() {
        assert!(!Mode::Off.is_on());
        assert!(Mode::Wide.is_on());
        assert!(Mode::Bars.is_on());
    }

    /// Ширина для широкого экрана считается по пропорциям 16:9.
    #[test]
    fn ширина_считается_по_пропорциям() {
        assert_eq!(wide_size((1024, 768)), (1366, 768));
        assert_eq!(wide_size((1920, 1080)), (1920, 1080));
    }

    /// Размер должен быть чётным: кодировщик такие принимает.
    #[test]
    fn размер_чётный() {
        let (width, _) = wide_size((800, 600));
        assert_eq!(width % 2, 0, "ширина {width} нечётная");
    }
}
