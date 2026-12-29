//! Менеджер драйверов NVIDIA: каталог версий, загрузка, распаковка пакета
//! и модификация состава компонентов.
//!
//! # Устройство модуля
//!
//! Типичная установка состоит из четырёх шагов, и каждый живёт в своём файле:
//!
//! 1. [`catalog`] — какие версии вообще существуют;
//! 2. [`urls`] — где лежит установщик конкретной версии;
//! 3. [`download`] — как его скачать;
//! 4. [`manifest`] + [`preset`] — что вырезать из распакованного пакета.
//!
//! Шаг установки (`setup.exe -s`) находится в одноимённом модуле `install`.

pub mod catalog;
pub mod customization;
pub mod discover;
pub mod download;
pub mod install;
pub mod installed;
pub mod manifest;
pub mod preset;
pub mod urls;

/// User-Agent, которым ходим на CDN NVIDIA.
///
/// Отправлять настоящий браузерный UA здесь незачем: идентифицируемся честно,
/// но с версией приложения — так проще отслеживать нагрузку в логах на стороне
/// NVIDIA.
pub const USER_AGENT: &str = concat!("Kvant/", env!("CARGO_PKG_VERSION"));

pub use catalog::Catalog;
pub use discover::VersionIndex;
pub use manifest::SetupConfig;
pub use preset::Preset;
pub use urls::{DriverVersion, Installer, Target};
