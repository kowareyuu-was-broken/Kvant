//! Разбор сочетаний клавиш.
//!
//! ## Зачем
//!
//! Хоткей задаётся строкой: `Ctrl+Alt+R`. Пользователю так понятнее, чем
//! набор чисел, а программе нужны конкретные коды. Значит, нужно место, где
//! строка превращается в числа, — и это место должно быть одно на всех:
//! и агент, и окно настроек должны понимать сочетание одинаково.
//!
//! ## Почему без клавиатуры Windows
//!
//! Разбор не требует системы: коды клавиш и модификаторов в Windows
//! не менялись с 1995 года. Поэтому разбор живёт в общем коде, а агент
//! занимается только регистрацией.

use serde::{Deserialize, Serialize};

/// Модификатор Ctrl.
pub const MOD_CONTROL: u32 = 0x0002;
/// Модификатор Alt.
pub const MOD_ALT: u32 = 0x0001;
/// Модификатор Shift.
pub const MOD_SHIFT: u32 = 0x0004;
/// Модификатор Windows.
pub const MOD_WIN: u32 = 0x0008;

/// Разобранное сочетание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Combination {
    /// Коды модификаторов: побитовое «или».
    pub modifiers: u32,
    /// Код основной клавиши.
    pub virtual_key: u32,
}

/// Что вышло при попытке занять сочетание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyState {
    /// Сочетание занято программой и работает.
    Registered,
    /// Не назначено: пустая строка.
    Off,
    /// Не разобрано: в записи ошибка.
    Invalid,
    /// Совпадает с другим действием Kvant.
    Duplicate,
    /// Занято другой программой или системой.
    Occupied,
}

/// Итог проверки одного сочетания.
///
/// Проверка нужна не ради галочки: Windows молча не занимает занятое
/// сочетание, и без неё пользователь видел бы, что хоткей записан, но
/// ничего не нажималось.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyStatus {
    /// Поле настройки: `toggle_recording`, `save_moment` и т.п.
    pub field: String,
    /// Сочетание так, как его поняла программа.
    pub binding: String,
    pub state: HotkeyState,
    /// Поля, с которыми сочетание совпало.
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// Пояснение: ошибка разбора или причина отказа.
    #[serde(default)]
    pub detail: Option<String>,
}

impl Combination {
    /// Нужны ли модификаторы.
    ///
    /// Без них сочетание — это просто клавиша, а она перехватывается у
    /// пользователя постоянно: буквы и цифры нужны для работы.
    pub fn has_modifier(&self) -> bool {
        self.modifiers != 0
    }
}

/// Разбирает сочетание из строки.
///
/// Пустая строка — это «хоткей не назначен», и это не ошибка.
pub fn parse(binding: &str) -> Result<Option<Combination>, String> {
    let binding = binding.trim();
    if binding.is_empty() {
        return Ok(None);
    }

    let mut modifiers = 0u32;
    let mut key: Option<u32> = None;

    for part in binding.split('+') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }

        // Сначала модификаторы: они могут идти в любом порядке и в любом
        // количестве.
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => {
                modifiers |= MOD_CONTROL;
                continue;
            }
            "alt" => {
                modifiers |= MOD_ALT;
                continue;
            }
            "shift" => {
                modifiers |= MOD_SHIFT;
                continue;
            }
            "win" | "super" | "meta" | "windows" => {
                modifiers |= MOD_WIN;
                continue;
            }
            _ => {}
        }

        if key.is_some() {
            return Err(format!("в сочетании «{binding}» две основные клавиши"));
        }
        key = Some(
            parse_key(part)
                .ok_or_else(|| format!("в сочетании «{binding}» не понятна клавиша «{part}»"))?,
        );
    }

    let Some(virtual_key) = key else {
        return Err(format!("в сочетании «{binding}» нет основной клавиши"));
    };

    Ok(Some(Combination {
        modifiers,
        virtual_key,
    }))
}

/// Код клавиши по названию.
fn parse_key(part: &str) -> Option<u32> {
    let upper = part.to_ascii_uppercase();

    // Одиночная «F» — это клавиша F, а не начало «F1».
    if upper == "F" {
        return Some(0x70);
    }

    // Функциональные клавиши: F1 — F24.
    if let Some(number) = upper.strip_prefix('F') {
        if let Ok(index) = number.parse::<u32>() {
            if (1..=24).contains(&index) {
                // F1 начинается с 0x70 и идут подряд.
                return Some(0x70 + index - 1);
            }
        }
        return None;
    }

    // Буквы и цифры: код совпадает с ASCII.
    let mut chars = upper.chars();
    let (first, rest) = (chars.next()?, chars.next());
    if rest.is_some() {
        return None;
    }
    if first.is_ascii_alphabetic() || first.is_ascii_digit() {
        return Some(first as u32);
    }

    None
}

/// Разбирает клавишу push-to-talk в виртуальный код.
///
/// В отличие от [`parse`], здесь годится одна клавиша без модификаторов:
/// push-to-talk опрашивается напрямую (`GetAsyncKeyState`), а не
/// регистрируется как глобальное сочетание. Поэтому подходят и сами
/// модификаторы (Shift, Ctrl, Alt), и CapsLock, и кнопки мыши — то, что
/// удобно держать большим пальцем. Пустая строка — клавиша не назначена.
pub fn parse_ptt_key(binding: &str) -> Option<u32> {
    let part = binding.trim();
    if part.is_empty() || part.contains('+') {
        return None;
    }
    let code = match part.to_ascii_lowercase().as_str() {
        "capslock" | "caps" => 0x14,
        "space" => 0x20,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "escape" | "esc" => 0x1B,
        "backspace" => 0x08,
        "shift" => 0x10,
        "ctrl" | "control" => 0x11,
        "alt" => 0x12,
        "pause" => 0x13,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "printscreen" | "prtsc" => 0x2C,
        "scrolllock" => 0x91,
        "numlock" => 0x90,
        "mouse3" | "mbutton" => 0x04,
        "mouse4" | "xbutton1" => 0x05,
        "mouse5" | "xbutton2" => 0x06,
        "mouse1" | "lbutton" => 0x01,
        "mouse2" | "rbutton" => 0x02,
        _ => return parse_key(part),
    };
    Some(code)
}

/// Приводит сочетание к виду для показа: `Ctrl+Alt+R`.
pub fn describe(binding: &str) -> String {
    match parse(binding) {
        Ok(Some(combination)) => {
            let mut parts: Vec<&str> = Vec::new();
            if combination.modifiers & MOD_CONTROL != 0 {
                parts.push("Ctrl");
            }
            if combination.modifiers & MOD_ALT != 0 {
                parts.push("Alt");
            }
            if combination.modifiers & MOD_SHIFT != 0 {
                parts.push("Shift");
            }
            if combination.modifiers & MOD_WIN != 0 {
                parts.push("Win");
            }
            let key = key_name(combination.virtual_key);
            parts.push(&key);
            parts.join("+")
        } // Нераспознанное сочетание показываем как есть: пользователь должен
        // видеть, что написал он, а не то, что поняла программа.
        _ => binding.to_string(),
    }
}

/// Название клавиши по коду.
fn key_name(virtual_key: u32) -> String {
    if (0x70..=0x87).contains(&virtual_key) {
        return format!("F{}", virtual_key - 0x70 + 1);
    }
    if let Some(letter) = char::from_u32(virtual_key) {
        return letter.to_string();
    }
    format!("код {virtual_key}")
}

/// Хоткей в виде, пригодном для показа и разбора.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    /// Комбинация в виде `Ctrl+Alt+R`. Пустая строка — не назначена.
    pub binding: String,
}

impl Hotkey {
    /// Разобранное сочетание.
    pub fn parse(&self) -> Result<Option<Combination>, String> {
        parse(&self.binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn пустой_хоткей_это_не_ошибка() {
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("   ").unwrap(), None);
    }

    #[test]
    fn сочетание_разбирается() {
        let combination = parse("Ctrl+Alt+R").unwrap().expect("сочетание есть");
        assert_eq!(combination.modifiers, MOD_CONTROL | MOD_ALT);
        assert_eq!(combination.virtual_key, 'R' as u32);
    }

    #[test]
    fn порядок_модификаторов_не_важен() {
        let first = parse("Ctrl+Alt+F9").unwrap().unwrap();
        let second = parse("Alt+Ctrl+F9").unwrap().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn функциональные_клавиши_разбираются() {
        let combination = parse("Ctrl+F12").unwrap().unwrap();
        assert_eq!(combination.virtual_key, 0x7B);

        // Одиночная «F» — это клавиша F, а не начало «F1».
        let single = parse("Ctrl+F").unwrap().unwrap();
        assert_eq!(single.virtual_key, 0x70);
    }

    #[test]
    fn цифры_разбираются() {
        let combination = parse("Ctrl+Shift+5").unwrap().unwrap();
        assert_eq!(combination.virtual_key, '5' as u32);
    }

    #[test]
    fn без_модификатора_сочетание_считается_опасным() {
        let combination = parse("R").unwrap().unwrap();
        assert!(!combination.has_modifier());
        assert!(parse("Ctrl+R").unwrap().unwrap().has_modifier());
    }

    #[test]
    fn две_основные_клавиши_ошибка() {
        let error = parse("Ctrl+A+B").unwrap_err();
        assert!(error.contains("две основные"), "{error}");
    }

    #[test]
    fn неведомая_клавиша_ошибка() {
        assert!(parse("Ctrl+Нет").is_err());
        assert!(parse("Ctrl").is_err());
    }

    #[test]
    fn клавиша_push_to_talk_разбирается() {
        assert_eq!(parse_ptt_key("V"), Some('V' as u32));
        assert_eq!(parse_ptt_key("capslock"), Some(0x14));
        assert_eq!(parse_ptt_key("Space"), Some(0x20));
        assert_eq!(parse_ptt_key("shift"), Some(0x10));
        assert_eq!(parse_ptt_key("Mouse4"), Some(0x05));
        assert_eq!(parse_ptt_key("F9"), Some(0x78));
        // Пусто и сочетание — не клавиша push-to-talk.
        assert_eq!(parse_ptt_key(""), None);
        assert_eq!(parse_ptt_key("  "), None);
        assert_eq!(parse_ptt_key("Ctrl+V"), None);
        assert_eq!(parse_ptt_key("ерунда"), None);
    }

    #[test]
    fn показ_сочетания_понятен_человеку() {
        assert_eq!(describe("ctrl+alt+r"), "Ctrl+Alt+R");
        assert_eq!(describe("F9"), "F9");
        // Нераспознанное показывается как есть.
        assert_eq!(describe("ерунда"), "ерунда");
    }
}
