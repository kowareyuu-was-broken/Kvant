//! Значок в трее.
//!
//! Рисуется кодом, а не хранится файлом: нечего терять при сборке, нечему
//! рассинхронизироваться с настройками темы, и размер подставляется под
//! требования оболочки.

use tray_icon::Icon;

/// Собирает RGBA-пиксели значка заданного размера.
pub fn rgba(size: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            let px = (x as f32, y as f32);
            let (r, g, b, a) = pixel(px, size as f32);
            let i = ((y * size + x) * 4) as usize;
            pixels[i] = r;
            pixels[i + 1] = g;
            pixels[i + 2] = b;
            pixels[i + 3] = a;
        }
    }

    pixels
}

/// Цвет одного пикселя значка.
fn pixel((x, y): (f32, f32), size: f32) -> (u8, u8, u8, u8) {
    let u = x / size;
    let v = y / size;

    // Скруглённый квадрат тёмно-серого цвета.
    const RADIUS: f32 = 0.22;
    let corner = corner_distance(u, v);
    let shape = 1.0 - smoothstep(RADIUS - 0.03, RADIUS, corner);

    // Зелёная «шевронка» — фирменный цвет NVIDIA.
    let chevron = chevron(u, v);
    let inner = chevron * 0.92;

    // Обводка светлее заливки.
    let outline = (chevron - inner).clamp(0.0, 1.0);

    let base = (0x14u8, 0x17u8, 0x1au8);
    let green = (0x76u8, 0xb9u8, 0x00u8);
    let white = (0xe8u8, 0xf2u8, 0xe0u8);

    let alpha = (shape * 255.0) as u8;
    if alpha == 0 {
        return (0, 0, 0, 0);
    }

    // Смешиваем: фон → зелёная заливка → светлая обводка.
    let mut rgb = base;
    rgb = mix(rgb, green, inner);
    rgb = mix(rgb, white, outline * 0.75);

    (rgb.0, rgb.1, rgb.2, alpha)
}

/// Буква «K» из двух диагоналей и вертикальной стойки.
fn chevron(u: f32, v: f32) -> f32 {
    // Вертикальная стойка.
    let stem = rect(u, v, 0.24, 0.30, 0.42, 0.72);

    // Верхняя диагональ: из центра стойки вверх-вправо.
    let upper = rect(u, v, 0.46, 0.30, 0.76, 0.50);

    // Нижняя диагональ: из центра стойки вниз-вправо.
    let lower = rect(u, v, 0.46, 0.52, 0.76, 0.72);

    stem.max(upper).max(lower)
}

/// Прямоугольник с параметрами в долях размера.
fn rect(u: f32, v: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    // Небольшое сглаживание по краям.
    let soft = 0.012;
    let mx = smoothstep(x0 - soft, x0 + soft, u) * (1.0 - smoothstep(x1 - soft, x1 + soft, u));
    let my = smoothstep(y0 - soft, y0 + soft, v) * (1.0 - smoothstep(y1 - soft, y1 + soft, v));
    mx * my
}

/// Расстояние до скруглённого угла — для формы значка.
fn corner_distance(u: f32, v: f32) -> f32 {
    let radius: f32 = 0.22;
    let dx = (radius - u).max(0.0);
    let dy = (radius - v).max(0.0);
    let corner = (dx * dx + dy * dy).sqrt();
    let edges = (0.5 - u).abs().max(0.0).max((0.5 - v).abs().max(0.0));
    // Считаем расстояние до границы скруглённого прямоугольника.
    corner.min(0.5 - (0.5 - u).abs()).max(edges)
}

/// Плавный переход.
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() < f32::EPSILON {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Линейное смешение цветов.
fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t) as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t) as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t) as u8,
    )
}

/// Готовый значок для `tray-icon`.
///
/// Оболочка Windows просит 32 px; на других платформах обычно достаточно 22.
pub const TRAY_SIZE: u32 = 32;

/// Значок для `tray-icon`.
pub fn tray_icon() -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(rgba(TRAY_SIZE), TRAY_SIZE, TRAY_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn картинка_нужного_размера() {
        for size in [16u32, 32, 64] {
            assert_eq!(
                rgba(size).len(),
                (size * size * 4) as usize,
                "размер {size}"
            );
        }
    }

    #[test]
    fn углы_прозрачные_центр_нет() {
        let size = 32u32;
        let pixels = rgba(size);
        let alpha_at = |x: u32, y: u32| pixels[((y * size + x) * 4 + 3) as usize];

        assert_eq!(alpha_at(0, 0), 0, "угол должен быть прозрачным");
        assert!(alpha_at(16, 16) > 0, "центр должен быть непрозрачным");
    }

    #[test]
    fn значок_собирается() {
        // `Icon` хранит платформенный ресурс, проверить можно только факт
        // успешного создания — иначе трей покажет пустое место.
        tray_icon().expect("значок собирается");
    }
}
