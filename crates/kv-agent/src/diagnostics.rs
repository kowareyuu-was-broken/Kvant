//! Отчёт диагностики.
//!
//! Собирается по запросу из окна настроек: при поломке пользователь видит
//! только «агент не ответил», а разбираться нужно по окружению. Отчёт
//! содержит всё, что обычно спрашивают: версии, карту, кодеки, пути и
//! хвост журнала.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::state::AppState;

/// Сколько последних байт журнала брать. Строки режутся по границе строки.
const LOG_BYTES: usize = 64 * 1024;
/// Сколько последних строк журнала попадает в отчёт.
const LOG_LINES: usize = 120;

/// Собирает отчёт в виде обычного текста.
pub fn report(state: &Arc<AppState>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Kvant {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "Агент: отвечает");
    let _ = writeln!(out, "Автозапуск: {}", crate::autostart::state().describe());
    let _ = writeln!(
        out,
        "Права: {}",
        if crate::scheduler::elevated() {
            "администратор"
        } else {
            "обычные"
        }
    );
    let _ = writeln!(out, "Система: {}", system_description());
    let _ = writeln!(out);

    gpu_section(state, &mut out);

    let _ = writeln!(out);
    let _ = writeln!(out, "Запись: {}", recording_line(state));
    let _ = writeln!(
        out,
        "Моменты: {}",
        if *state.replay.read() {
            "включены"
        } else {
            "выключены"
        }
    );
    let _ = writeln!(
        out,
        "Оверлей: {}",
        if *state.overlay_visible.read() {
            "показан"
        } else {
            "скрыт"
        }
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "Конфиг: {}", path_line(kv_core::paths::config_file()));
    let capture_folder = state.config.read().capture.folder.clone();
    let _ = writeln!(
        out,
        "Записи: {}",
        path_line(kv_core::paths::captures_dir_in(&capture_folder))
    );
    let _ = writeln!(out, "Журнал: {}", path_line(kv_core::paths::log_file()));
    let _ = writeln!(out);

    let _ = writeln!(out, "Последние строки журнала");
    let _ = writeln!(out, "------------------------");
    let _ = writeln!(out, "{}", log_tail());
    out
}

/// Видеокарта, драйвер, NVML и кодировщик.
fn gpu_section(state: &Arc<AppState>, out: &mut String) {
    let cards = state.gpu.read().clone();
    if cards.is_empty() {
        let _ = writeln!(out, "Видеокарта: не определена");
    } else {
        for card in &cards {
            let _ = writeln!(out, "Видеокарта: {}", card.name);
            let _ = writeln!(out, "Драйвер: {}", card.driver_version);
            if card.vram_mb > 0 {
                let _ = writeln!(out, "Видеопамять: {} МБ", card.vram_mb);
            }
        }
    }

    // NVML открывается и здесь: если агент стартовал без оверлея, сведения
    // о карте могли не заполниться, а версия библиотеки нужна всегда.
    match kv_nvapi::Monitor::new() {
        Ok(monitor) => {
            let version = monitor.library_version();
            let _ = writeln!(
                out,
                "NVML: {}",
                if version.is_empty() {
                    "версия неизвестна"
                } else {
                    version.as_str()
                }
            );
        }
        Err(e) => {
            let _ = writeln!(out, "NVML: недоступна ({e:#})");
        }
    }

    match kv_capture::encoder::nvenc::Api::max_supported_version() {
        Some(version) => {
            // Старшие биты — основная версия, младшие четыре — дополнительная.
            let _ = writeln!(out, "NVENC: API {}.{}", version >> 4, version & 0xF);
        }
        None => {
            let _ = writeln!(out, "NVENC: недоступен");
        }
    }
    let codec = match state.config.read().capture.codec {
        kv_core::config::VideoCodec::H264 => "H.264 (AVC)",
        kv_core::config::VideoCodec::Hevc => "H.265 (HEVC)",
        kv_core::config::VideoCodec::Av1 => "AV1",
    };
    let _ = writeln!(
        out,
        "Кодек записи: {codec}; доступность HEVC/AV1 зависит от GPU и драйвера"
    );
}

/// Строка о текущей записи.
fn recording_line(state: &Arc<AppState>) -> String {
    if !*state.recording.read() {
        return "не идёт".to_string();
    }
    let seconds = state.recording_elapsed();
    if state.recording_is_paused() {
        format!("на паузе, {} с записано", seconds)
    } else {
        format!("идёт, {} с", seconds)
    }
}

/// Путь или причина, по которой его нет.
fn path_line(path: anyhow::Result<std::path::PathBuf>) -> String {
    match path {
        Ok(path) => path.display().to_string(),
        Err(e) => format!("неизвестен ({e:#})"),
    }
}

/// Система: версия Windows, сборка и разрядность.
fn system_description() -> String {
    let arch = if usize::BITS == 64 {
        "64-бит"
    } else {
        "32-бит"
    };
    match windows_build() {
        Some(build) if build >= 22000 => format!("Windows 11, сборка {build}, {arch}"),
        Some(build) => format!("Windows 10, сборка {build}, {arch}"),
        None => format!("Windows, сборка неизвестна, {arch}"),
    }
}

/// Номер сборки Windows через `RtlGetVersion`.
///
/// `GetVersionEx` врёт без манифеста совместимости, а `RtlGetVersion` честно
/// возвращает настоящую версию ядра.
fn windows_build() -> Option<u32> {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    type FnRtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };

    // SAFETY: ntdll загружена в любом процессе Windows; структура живёт на
    // стеке и инициализирована размером.
    unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let address = GetProcAddress(module, windows::core::PCSTR(b"RtlGetVersion\0".as_ptr()))?;
        let function: FnRtlGetVersion = std::mem::transmute(address);
        (function(&mut info) == 0).then_some(info.dwBuildNumber)
    }
}

/// Хвост журнала: последние строки, а не весь файл.
fn log_tail() -> String {
    let Ok(path) = kv_core::paths::log_file() else {
        return "журнал недоступен: путь неизвестен".to_string();
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) => return format!("журнал не читается: {e}"),
    };

    let start = data.len().saturating_sub(LOG_BYTES);
    let text = String::from_utf8_lossy(&data[start..]);
    let mut lines: Vec<&str> = text.lines().collect();
    // Первая строка куска может быть обрезана посередине.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let from = lines.len().saturating_sub(LOG_LINES);
    lines[from..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn хвост_журнала_не_больше_лимита() {
        // Путь журнала в тестах указывает на настоящий каталог, но файл
        // может быть пустым или отсутствовать — проверяется, что вызов не
        // паникует и возвращает текст.
        let tail = log_tail();
        assert!(tail.lines().count() <= LOG_LINES + 1, "слишком много строк");
    }

    #[test]
    fn система_определяется() {
        let text = system_description();
        assert!(text.contains("Windows"), "получено: {text}");
        assert!(text.contains("сборка"), "получено: {text}");
    }
}
