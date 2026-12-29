//! Захват экрана.
//!
//! Ядро — Windows Graphics Capture: он снимает кадр так, как его отдаёт
//! видеодрайвер, а не как «снимок экрана», поэтому не мигает и не требует
//! запускать что-то от имени пользователя.
//!
//! ## Почему не системный выбор окна
//!
//! Обычно `GraphicsCaptureItem` создаётся через `IGraphicsCaptureItemInterop`
//! из дескриптора окна, а интерфейс сначала показывает системное окно выбора
//! источника. Здесь источник выбирается настройкой (монитор, окно, область),
//! поэтому диалог не нужен: он только мешал бы и просил бы разрешение при
//! каждом запуске.
//!
//! ## Порядок работы
//!
//! 1. [`monitor`] — какой монитор снимать.
//! 2. [`wgc`] — источник кадров и пул буферов Direct3D.
//! 3. [`encoder`] — кодирование в H.264 через NVENC.
//! 4. [`remux`] — сборка паке��ов в MP4.
//! 5. [`buffer`] — кольцо последних секунд для «моментов».

pub mod audio;
pub mod buffer;
pub mod encoder;
pub mod hook;
pub mod monitor;
pub mod mp4;
pub mod present;
pub mod recorder;
pub mod remux;
pub mod ring;
pub mod shader;
pub mod stretch;
pub mod wgc;

/// Ошибка захвата с понятным пользователю описанием.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("монитор не найден: {0}")]
    MonitorNotFound(String),

    #[error("не удалось получить кадр: {0}")]
    Frame(String),

    #[error("кодек недоступен: {0}")]
    Encoder(String),

    #[error("нет свободного буфера для кадра")]
    NoBuffer,

    #[error("захват остановлен")]
    Stopped,

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Результат операции с ошибкой этого крейта.
pub type Result<T> = std::result::Result<T, Error>;
