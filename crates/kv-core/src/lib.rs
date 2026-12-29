//! Общие типы, конфигурация, пути и схема IPC для всех крейтов KVIDIA.
//!
//! Крейт намеренно минимален: здесь нет логики захвата или драйверов, только
//! то, что нужно всем остальным — пути на диске, разбор конфига и контракт
//! между агентом и UI.

pub mod advice;
pub mod client;
pub mod config;
pub mod hotkey;
pub mod ipc;
pub mod messages;
pub mod paths;

use std::sync::OnceLock;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

/// Уровень детализации журналирования.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Off,
    Error,
    #[default]
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_filter_str(self) -> &'static str {
        match self {
            LogLevel::Off => "off",
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }

    /// Читает уровень из переменной окружения `KVIDIA_LOG`.
    /// Поддерживает сокращения `e`, `w`, `i`, `d`, `t` и полные имена.
    pub fn from_env() -> Self {
        // Старое имя тоже принимается: переименование не должно ломать
        // настройки у того, кто уже запустил программу.
        let raw = std::env::var("KVANT_LOG")
            .or_else(|_| std::env::var("KVIDIA_LOG"))
            .unwrap_or_default();
        Self::parse(&raw).unwrap_or_default()
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(LogLevel::Off),
            "error" | "e" => Some(LogLevel::Error),
            "warn" | "warning" | "w" => Some(LogLevel::Warn),
            "info" | "i" => Some(LogLevel::Info),
            "debug" | "d" => Some(LogLevel::Debug),
            "trace" | "t" => Some(LogLevel::Trace),
            _ => None,
        }
    }
}

static LOGGER: OnceLock<()> = OnceLock::new();

/// Инициализирует журналирование. Повторные вызовы безопасны и игнорируются.
///
/// В сборке без консоли писать в stderr некуда, поэтому журнал идёт в файл.
/// Иначе о сбое не остаётся ни единой записи, а разбираться приходится
/// наугад — что и вышло с неработающим значком в трее.
pub fn init_logging(level: LogLevel) -> Result<()> {
    // Если пользователь задал RUST_LOG явно, уважаем его.
    let mut filter = match std::env::var("RUST_LOG") {
        Ok(v) if !v.trim().is_empty() => EnvFilter::new(v),
        _ => EnvFilter::new(level.as_filter_str()),
    };

    // Сеть в отладке говорит без остановки: каждое соединение печатает
    // несколько строк, и собственные сообщения агента в них теряются.
    filter = filter.add_directive("hyper=warn".parse()?);
    filter = filter.add_directive("hyper_util=warn".parse()?);
    filter = filter.add_directive("reqwest=warn".parse()?);
    filter = filter.add_directive("rustls=warn".parse()?);
    filter = filter.add_directive("h2=warn".parse()?);

    LOGGER.get_or_init(|| {
        // Файл открываем здесь же: если папки нет, причина будет видна в
        // том же сообщении об ошибке, что и остальные неудачи при старте.
        match open_log_file() {
            Ok(file) => {
                let builder = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_target(false)
                    .with_ansi(false)
                    .with_writer(move || file.try_clone().expect("файл журнала копируется"));
                builder.try_init().ok();
            }
            Err(problem) => {
                // Без файла пишем хоть куда-нибудь: в отладочной сборке это
                // консоль, в обычной — потеря журнала, но не запуск.
                let builder = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_target(false);
                builder.try_init().ok();
                tracing::error!(error = %problem, "не удалось открыть файл журнала");
            }
        }
    });

    Ok(())
}

/// Предел размера журнала: после него файл начинается заново.
///
/// Без предела журнал мог бы незаметно съесть место на диске.
const LOG_LIMIT_BYTES: u64 = 4 * 1024 * 1024;

/// Открывает файл журнала, при необходимости очищая старый.
fn open_log_file() -> Result<std::fs::File> {
    let path = paths::log_file()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("не удалось создать папку журналов {}", parent.display()))?;
    }

    // Старый журнал уводим в сторону, а не удаляем: если он последний,
    // то после сбоя он единственное, что о нём известно.
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > LOG_LIMIT_BYTES {
            let _ = std::fs::rename(&path, path.with_extension("log.old"));
        }
    }

    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("не удалось открыть журнал {}", path.display()))
}

/// Диагностика окружения — попадает в лог при старте агента.
pub fn toolchain_banner() -> String {
    format!(
        "Kvant {} ({}), лог={}",
        env!("CARGO_PKG_VERSION"),
        option_env!("KV_GIT_SHA").unwrap_or("dev"),
        LogLevel::from_env().as_filter_str()
    )
}

/// Общий тип ошибок для операций, где контекст важнее кода.
pub type Result<T> = anyhow::Result<T>;

/// Расширение для добавления контекста к ошибкам IO.
pub trait IoContextExt<T> {
    fn ctx(self, what: &str) -> Result<T>;
}

impl<T> IoContextExt<T> for std::io::Result<T> {
    fn ctx(self, what: &str) -> Result<T> {
        self.with_context(|| what.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_parses_shorthand() {
        assert_eq!(LogLevel::parse("d"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("WARN"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse(" off "), Some(LogLevel::Off));
        assert_eq!(LogLevel::parse("мусор"), None);
    }
}
