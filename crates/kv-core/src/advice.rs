//! Рекомендации по настройкам записи.
//!
//! ## Зачем это нужно
//!
//! Битрейт — это не число, которое придумывают: слишком маленький, и картинка
//! рассыпается на пёстрых сценах, слишком большой, и файл занимает место впустую.
//! Пользователю, который не знает, сколько ставить, нужна подсказка.
//!
//! ## Как считается
//!
//! Берётся класс видеокарты (новее — больше бит), поправка на разрешение
//! (4K требует заметно больше бит, чем 1080p) и поправка на число ядер
//! (кодирование идёт на видеокарте, но кадры к ней тоже едут через
//! процессор).
//!
//! Это рекомендация, а не запрет: значение можно поставить любое.

use serde::{Deserialize, Serialize};

/// Рекомендации для записи.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    /// Рекомендуемый битрейт, кбит/с.
    pub bitrate_kbps: u32,
    /// Рекомендуемая частота кадров.
    pub fps: u32,
    /// Из чего посчитано: видно, почему значение такое.
    pub reason: String,
}

/// Класс видеокарты.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Неизвестно или встроенная: экономим.
    Weak,
    /// Старая дискретка.
    Middle,
    /// RTX 20 или GTX 16.
    Good,
    /// RTX 30.
    Strong,
    /// RTX 40 и новее.
    Top,
}

impl Class {
    /// Определяет класс по названию видеокарты.
    ///
    /// Название — единственное, что есть у видеокарты без лишних запросов:
    /// точная модель известна, а поколение видно по нему.
    fn of(name: &str) -> Self {
        let name = name.to_uppercase();
        if name.contains("RTX 50") || name.contains("RTX 40") {
            Class::Top
        } else if name.contains("RTX 30") {
            Class::Strong
        } else if name.contains("RTX 20") || name.contains("GTX 16") {
            Class::Good
        } else if name.contains("GTX") || name.contains("GT ") {
            Class::Middle
        } else {
            Class::Weak
        }
    }

    /// Базовый битрейт для 1080p, кбит/с.
    fn base(self) -> u32 {
        match self {
            Class::Weak => 8_000,
            Class::Middle => 12_000,
            Class::Good => 16_000,
            Class::Strong => 25_000,
            Class::Top => 40_000,
        }
    }

    /// Рекомендуемая частота кадров.
    fn fps(self) -> u32 {
        match self {
            Class::Weak | Class::Middle => 30,
            _ => 60,
        }
    }
}

/// Поправка на разрешение.
///
/// Четырёхкиловое разрешение требует примерно в полтора раза больше бит, чем
/// 1080p: в кадре в четыре раза больше пикселей, и детализации там больше.
fn resolution_factor(width: u32, height: u32) -> f32 {
    if width == 0 || height == 0 {
        return 1.0;
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels >= 3840 * 2160 {
        1.6
    } else if pixels >= 2560 * 1440 {
        1.25
    } else {
        1.0
    }
}

/// Поправка на число потоков процессора.
///
/// Кодирование идёт на видеокарте, но кадры к ней едут через процессор, и
/// на слабом процессоре высокая частота кадров не вытянет.
fn cpu_factor(threads: usize) -> f32 {
    match threads {
        0..=2 => 0.7,
        3..=4 => 0.85,
        5..=8 => 1.0,
        9..=16 => 1.1,
        _ => 1.2,
    }
}

/// Считает рекомендацию для записи.
///
/// `gpu_name` — название видеокарты, `threads` — число потоков
/// процессора, `width`/`height` — разрешение записи (ноль — родное
/// разрешение источника).
pub fn recommend(gpu_name: Option<&str>, threads: usize, width: u32, height: u32) -> Advice {
    let name = gpu_name.unwrap_or("").trim();
    let class = Class::of(name);

    let raw = f64::from(class.base())
        * f64::from(resolution_factor(width, height))
        * f64::from(cpu_factor(threads));
    let bitrate_kbps = (((raw / 1000.0).round() as u32) * 1000).clamp(4_000, 150_000);

    let mut reason = String::new();
    if !name.is_empty() {
        reason.push_str(name);
    }
    if threads > 0 {
        if !reason.is_empty() {
            reason.push_str(", ");
        }
        reason.push_str(&format!("{threads} потоков"));
    }
    if width > 0 && height > 0 {
        if !reason.is_empty() {
            reason.push_str(", ");
        }
        reason.push_str(&format!("{width}×{height}"));
    }
    if reason.is_empty() {
        reason.push_str("универсальные значения");
    }

    Advice {
        bitrate_kbps,
        fps: class.fps(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn мощная_видеокарта_даёт_больше_бит() {
        let weak = recommend(Some("GTX 1050"), 8, 1920, 1080);
        let strong = recommend(Some("NVIDIA GeForce RTX 4070"), 8, 1920, 1080);
        assert!(strong.bitrate_kbps > weak.bitrate_kbps);
    }

    #[test]
    fn мощный_процессор_даёт_больше_бит() {
        let slow = recommend(Some("RTX 3060"), 4, 1920, 1080);
        let fast = recommend(Some("RTX 3060"), 16, 1920, 1080);
        assert!(fast.bitrate_kbps > slow.bitrate_kbps);
    }

    #[test]
    fn четыре_ки_дают_больше_бит_чем_full_hd() {
        let hd = recommend(Some("RTX 3060"), 8, 1920, 1080);
        let uhd = recommend(Some("RTX 3060"), 8, 3840, 2160);
        assert!(uhd.bitrate_kbps > hd.bitrate_kbps);
    }

    #[test]
    fn значения_остаются_в_разумных_пределах() {
        let advice = recommend(Some("RTX 5090"), 32, 3840, 2160);
        assert!(advice.bitrate_kbps <= 150_000);
        assert!(advice.bitrate_kbps >= 4_000);
        assert_eq!(advice.bitrate_kbps % 1000, 0, "битрейт должен быть круглым");
    }

    #[test]
    fn без_видеокарты_рекомендация_скромная() {
        let advice = recommend(None, 4, 1920, 1080);
        assert!(advice.bitrate_kbps <= 12_000);
        assert_eq!(advice.fps, 30);
        assert!(!advice.reason.is_empty());
    }

    #[test]
    fn причина_объясняет_выбор() {
        let advice = recommend(Some("RTX 4070"), 16, 1920, 1080);
        assert!(advice.reason.contains("RTX 4070"));
        assert!(advice.reason.contains("16"));
        assert!(advice.reason.contains("1920×1080"));
    }
}
