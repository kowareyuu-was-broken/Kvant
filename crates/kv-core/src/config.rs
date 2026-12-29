//! Конфигурация приложения (`config.toml`).
//!
//! Поля делятся на секции. У каждой секции есть `Default`, поэтому добавление
//! новых настроек не ломает старые файлы конфига: недостающие берутся из
//! значения по умолчанию, лишние игнорируются.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::paths;

/// Идентификатор языка интерфейса.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    /// Следовать языку системы.
    #[default]
    System,
    Ru,
    En,
}

/// Канал обновлений драйверов.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DriverChannel {
    /// Game Ready — для игр.
    #[default]
    GameReady,
    /// Studio — для创作 и CUDA.
    Studio,
    /// Бета-версии.
    Beta,
    /// Возвращать и Game Ready, и Studio.
    Both,
}

/// Что делать, когда найдена новая версия драйвера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum UpdatePolicy {
    /// Только уведомить.
    #[default]
    Notify,
    /// Скачать заранее, установить по запросу.
    Download,
    /// Скачать и установить, когда пользователь не играет.
    AutoInstall,
}

/// Общие настройки.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub language: Language,
    /// Запускать агент вместе с Windows.
    pub autostart: bool,
    /// Сворачивать в трей при запуске.
    pub start_minimized: bool,
    /// Закрывать окно в трей вместо завершения.
    pub close_to_tray: bool,
    /// Как часто проверять обновления, в часах. `0` — только вручную.
    pub update_check_interval_hours: u32,
    /// Показывать уведомления Windows.
    pub notifications: bool,
    /// Показывать значок в трее.
    ///
    /// Если выключен, агент при старте Windows открывает окно настроек:
    /// иначе добраться до него будет нечем.
    pub show_tray_icon: bool,
    /// Открывать окно настроек сразу при запуске агента.
    pub open_ui_on_start: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            language: Language::System,
            autostart: true,
            start_minimized: true,
            close_to_tray: true,
            update_check_interval_hours: 12,
            notifications: true,
            show_tray_icon: true,
            open_ui_on_start: false,
        }
    }
}

/// Настройки менеджера драйверов и модификатора пакетов.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverConfig {
    pub channel: DriverChannel,
    pub policy: UpdatePolicy,
    /// Удалять установленную версию перед установкой новой.
    pub clean_install: bool,
    /// Не перезагружаться после установки.
    pub suppress_reboot: bool,
    /// Хранить скачанные установщики.
    pub keep_downloads: bool,
    /// Удалять распакованный пакет после установки.
    pub cleanup_after_install: bool,
    /// Компоненты, которые нужно вырезать. Пусто = «рекомендованный набор».
    pub remove_components: Vec<String>,
    /// Компоненты, которые нужно оставить, даже если они в стоп-листе.
    pub keep_components: Vec<String>,
    /// Дополнительные файлы/папки для удаления из пакета (glob).
    pub remove_files: Vec<String>,
    /// Правки реестра, применяемые после установки (NVIDIA App это умеет).
    pub registry_tweaks: Vec<RegistryTweak>,
    /// Собирать «безопасный» набор: без телеметрии, без GeForce Experience,
    /// без ShadowPlay, без обновления через NV Container.
    pub apply_safe_preset: bool,
    /// Оптимизировать драйвер сразу после скачивания.
    ///
    /// Оптимизация — это распаковка установщика и вырезание лишнего:
    /// телеметрии, NVIDIA App, ShadowPlay. Если выключено, пакет
    /// подготавливается только по кнопке «Оптимизировать» или при
    /// установке.
    pub optimize_after_download: bool,
}

/// Какая правка реестра включена.
///
/// Хранится по идентификатору из каталога настроек: путь, имя значения и
/// данные берутся из `kv-driver`, а здесь только то, что выбрал пользователь.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryTweak {
    /// Идентификатор настройки, например `telemetry-service`.
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// По умолчанию правка включена: безопасное поведение — не трогать реестр,
/// но если запись уже есть в конфиге, значит пользователь её сознательно
/// выбрал.
fn default_true() -> bool {
    true
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            channel: DriverChannel::GameReady,
            policy: UpdatePolicy::Notify,
            clean_install: true,
            suppress_reboot: true,
            keep_downloads: true,
            cleanup_after_install: true,
            remove_components: Vec::new(),
            keep_components: Vec::new(),
            remove_files: Vec::new(),
            registry_tweaks: vec![
                RegistryTweak {
                    id: "telemetry-service".into(),
                    enabled: true,
                },
                RegistryTweak {
                    id: "telemetry-flag".into(),
                    enabled: true,
                },
                RegistryTweak {
                    id: "nvapp-services".into(),
                    enabled: true,
                },
                RegistryTweak {
                    id: "driver-update-service".into(),
                    enabled: true,
                },
            ],
            apply_safe_preset: true,
            optimize_after_download: true,
        }
    }
}

/// Настройки обновления самой программы.
///
/// Обновление берётся из GitHub Releases. Адрес репозитория хранится в
/// конфиге, чтобы форк или сборка могли указать свой источник, не
/// пересобирая программу.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppUpdateConfig {
    /// Проверять обновления автоматически.
    pub enabled: bool,
    /// Репозиторий GitHub в виде `владелец/имя`.
    pub repo: String,
    /// Учитывать предварительные релизы.
    ///
    /// По умолчанию выключено: бета может сломать работу, а откатиться
    /// пользователю будет нечем.
    pub include_prerelease: bool,
}

impl Default for AppUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Источник обновлений задаёт владелец сборки: пустой адрес
            // означает «обновления не настроены», а не чужой репозиторий.
            repo: String::new(),
            include_prerelease: false,
        }
    }
}

/// Источник видео для захвата.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureSource {
    /// Весь экран целиком (весь виртуальный рабочий стол).
    Desktop,
    /// Конкретный монитор по индексу.
    #[default]
    Monitor,
    /// Окно приложения по идентификатору.
    Window,
    /// Произвольная область, заданная пользователем.
    Region,
}

/// Как распределять биты между кадрами.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BitrateMode {
    /// Кодировщик сам решает, сколько бит отдать кадру.
    ///
    /// Статичная картинка почти не стоит бит, сложная — стоит дорого.
    /// Качество держится ровным, а размер файла гуляет. Для экрана это
    /// обычно выгоднее: рабочий стол дёшево кодируется, и деньги тратятся
    /// только на то, что действительно меняется.
    #[default]
    Quality,
    /// Каждому кадру отдаётся одинаковый бюджет.
    ///
    /// Размер файла известен заранее, но в сложных сценах кодировщик обязан
    /// уложиться в бюджет, и картинка идёт мылом. Для игр это единственный
    /// способ угадать размер записи.
    Size,
}

/// Как захватывать эксклюзивный полный экран.
///
/// В этом режиме игра владеет дисплеем напрямую, и обычный захват видит
/// чёрный кадр. DLL внутри игры перехватывает Present и отдаёт кадры
/// агенту.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HookMode {
    /// Не использовать DLL. Обычный захват.
    #[default]
    Off,
    /// DLL только для игры, которая занимает весь экран.
    Auto,
    /// DLL для любой игры, которую удалось определить.
    Always,
}

/// Видеокодек записи.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VideoCodec {
    /// H.264 (AVC) — самый совместимый.
    #[default]
    H264,
    /// H.265 (HEVC) — файл примерно вдвое меньше при том же качестве.
    Hevc,
    /// AV1 — ещё компактнее, нужен кодировщик NVIDIA Ada и новее.
    Av1,
}

/// Настройки записи экрана.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub source: CaptureSource,
    /// Индекс монитора для [`CaptureSource::Monitor`], начиная с 0.
    pub monitor_index: u32,
    /// Окно для [`CaptureSource::Window`]: заголовок или PID.
    pub window_target: String,
    /// Область для [`CaptureSource::Region`]: `x, y, w, h` в пикселях.
    pub region: (i32, i32, u32, u32),
    /// Целевой FPS.
    pub fps: u32,
    /// Целевая ширина. `0` — родное разрешение источника.
    pub target_width: u32,
    pub target_height: u32,
    /// Целевой битрейт в кбит/с.
    pub bitrate_kbps: u32,
    /// Как распределять биты между кадрами.
    pub bitrate_mode: BitrateMode,
    /// Полная цветность (4:4:4) вместо обычной (4:2:0).
    ///
    /// Цвета не теряются на полях, но файл больше и не всякая
    /// площадка такой поток примет.
    pub full_color: bool,
    /// Растягивать окно игры под широкий экран.
    ///
    /// Окно 4:3 записывается в 16:9 без чёрных полос.
    pub stretch_window: StretchMode,
    /// Растягивать весь экран.
    ///
    /// Пригодится, когда сама игра или запись не выглядит широкой.
    pub stretch_screen: StretchMode,
    /// Ключевой кадр раз в сколько секунд.
    ///
    /// Нужен для перемотки и для вырезки «моментов»: отрезок обязан
    /// начинаться с ключевого кадра, иначе он не декодируется.
    pub keyframe_seconds: u32,
    /// Записывать курсор мыши.
    ///
    /// Курсор рисует сама Windows поверх кадра, поэтому в записи он
    /// двигается плавно, а не замирает на месте между кадрами.
    pub cursor: bool,
    /// Записывать системный звук.
    pub record_audio: bool,
    /// Записывать микрофон.
    ///
    /// Отдельная дорожка: в плеере её можно убрать, не трогая звук игры.
    pub record_microphone: bool,
    /// Устройство системного звука: идентификатор WASAPI.
    ///
    /// Пусто — устройство по умолчанию. Свой идентификатор нужен, когда
    /// звук игры идёт не в те колонки, что выбраны в Windows.
    pub audio_system_device: String,
    /// Устройство микрофона: идентификатор WASAPI. Пусто — по умолчанию.
    pub audio_microphone_device: String,
    /// Усиление микрофона: 1.0 — без изменений, больше — громче.
    pub mic_gain: f32,
    /// Писать микрофон только пока зажата клавиша push-to-talk.
    pub push_to_talk: bool,
    /// Клавиша push-to-talk: сочетание вида `V`. Пусто — не назначена.
    pub ptt_key: Hotkey,
    /// Ограничить FPS, чтобы снизить нагрузку в простое.
    pub idle_fps: u32,
    /// Папка, куда складываются записи.
    ///
    /// Пусто — обычная папка программы. Свой путь нужен, когда записи
    /// должны лежать на другом диске или в общей папке с видео.
    pub folder: String,
    /// Максимальный суммарный размер файлов галереи, МБ. `0` — без лимита.
    ///
    /// При превышении агент удаляет самые старые снимки и видео, кроме
    /// файла, который записывается прямо сейчас.
    pub max_folder_size_mb: u32,
    /// Шаблон имени файла записи.
    ///
    /// Подстановки: `{date}`, `{time}`, `{width}`, `{height}`, `{fps}`,
    /// `{game}`. Пусто — имя по умолчанию: [`DEFAULT_NAME_TEMPLATE`].
    pub name_template: String,
    /// Захват эксклюзивного полного экрана через DLL внутри игры.
    ///
    /// По умолчанию выключен: это вмешательство в процесс игры, и
    /// античиты могут отнестись к нему как к читу.
    pub hook: HookMode,
    /// Игра для DLL-режима: название окна или имя exe.
    ///
    /// Пусто — агент ищет запущенную игру из установленных лаунчеров.
    pub hook_target: String,
    /// Видеокодек записи: H.264, HEVC или AV1.
    pub codec: VideoCodec,
    /// Кодировать HEVC/AV1 в 10 бит. H.264 остаётся 8-битным.
    ///
    /// Windows Graphics Capture отдаёт 8-битный BGRA, поэтому NVENC
    /// выполняет документированное преобразование 8→10 бит. Это не создаёт
    /// HDR-динамический диапазон и не добавляет детализацию к источнику.
    pub ten_bit: bool,
}

/// Имя файла записи по умолчанию: дата и время.
pub const DEFAULT_NAME_TEMPLATE: &str = "Kvant {date} {time}";

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            source: CaptureSource::Monitor,
            monitor_index: 0,
            window_target: String::new(),
            region: (0, 0, 1920, 1080),
            fps: 60,
            target_width: 0,
            target_height: 0,
            bitrate_kbps: 16_000,
            bitrate_mode: BitrateMode::default(),
            full_color: false,
            stretch_window: StretchMode::Off,
            stretch_screen: StretchMode::Off,
            keyframe_seconds: 2,
            cursor: true,
            record_audio: true,
            // Микрофон по умолчанию выключен: писать чужой разговор без
            // ведома — неприятный сюрприз.
            record_microphone: false,
            audio_system_device: String::new(),
            audio_microphone_device: String::new(),
            mic_gain: 1.0,
            push_to_talk: false,
            ptt_key: Hotkey::default(),
            idle_fps: 30,
            folder: String::new(),
            max_folder_size_mb: 0,
            name_template: DEFAULT_NAME_TEMPLATE.to_string(),
            hook: HookMode::Off,
            hook_target: String::new(),
            codec: VideoCodec::H264,
            ten_bit: false,
        }
    }
}

/// Когда включать буфер «моментов».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ReplayMode {
    /// Только по кнопке: включает пользователь и буфер остаётся включённым.
    #[default]
    Manual,
    /// Буфер включается, когда игра на экране.
    Games,
    /// Буфер работает всё время, пока запущен агент.
    Always,
}

/// Настройки «моментов» (Instant Replay).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplayConfig {
    /// Буфер запущен вручную; имеет значение только в режиме `Manual`.
    pub enabled: bool,
    /// Когда включать буфер.
    pub mode: ReplayMode,
    /// Сколько секунд истории держать в буфере.
    pub buffer_seconds: u32,
    /// Сколько секунд сохранять по нажатию (не больше `buffer_seconds`).
    pub save_last_seconds: u32,
    /// Длительность клипа по кнопке в большом оверлее.
    pub overlay_clip_seconds: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Держать буфер в оперативной памяти, а не на диске.
    pub memory_only: bool,
    /// Максимум памяти под буфер, МБ. `0` — без ограничения.
    pub max_memory_mb: u32,
    /// Игры, в которых моменты не включаются в режиме «только в играх».
    ///
    /// Пусто — буфер включается во всех играх. Сравнение по части
    /// названия без учёта регистра, как и у профилей игр.
    pub excluded_games: Vec<String>,
    pub capture: CaptureConfig,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ReplayMode::Manual,
            buffer_seconds: 120,
            save_last_seconds: 30,
            overlay_clip_seconds: 30,
            fps: 60,
            bitrate_kbps: 12_000,
            memory_only: false,
            max_memory_mb: 2048,
            excluded_games: Vec::new(),
            capture: CaptureConfig::default(),
        }
    }
}

/// Угол экрана для индикатора.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    /// Сверху слева.
    TopLeft,
    /// Сверху справа.
    #[default]
    TopRight,
    /// Снизу слева.
    BottomLeft,
    /// Снизу справа.
    BottomRight,
}

/// Куда прижать панель оверлея.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayDock {
    Left,
    #[default]
    Right,
    Top,
    Bottom,
    /// Положение задаёт пользователь, перетаскивая панель.
    Manual,
}

/// Как расположить строки показателей.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MetricsLayout {
    /// Столбиком.
    #[default]
    Column,
    /// В строчку, в несколько колонок.
    Row,
}

/// Где показывать окно показателей.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MetricsPlace {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    /// Положение задаёт пользователь: Alt + перетаскивание.
    Manual,
}

/// Форма прицела.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CrosshairStyle {
    /// Крест из четырёх линий.
    #[default]
    Cross,
    /// Только точка.
    Dot,
    /// Круг с точкой.
    Circle,
    /// Крест и точка.
    CrossDot,
}

/// Настройки прицела поверх игры.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrosshairConfig {
    pub enabled: bool,
    pub style: CrosshairStyle,
    /// Длина луча и радиус круга, пиксели.
    pub size: u32,
    /// Толщина линий, пиксели.
    pub thickness: u32,
    /// Расстояние от центра до начала луча.
    pub gap: u32,
    /// Цвет в виде `#RRGGBB`.
    pub color: String,
    /// Тёмная обводка для контраста на любом фоне.
    pub outline: bool,
    pub opacity: f32,
}

impl Default for CrosshairConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            style: CrosshairStyle::Cross,
            size: 10,
            thickness: 2,
            gap: 4,
            color: "#76b900".to_string(),
            outline: true,
            opacity: 0.9,
        }
    }
}

/// Что показывать в оверлее.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub enabled: bool,
    /// Показывать счётчик FPS.
    pub show_fps: bool,
    /// Показывать frametime в мс.
    pub show_frametime: bool,
    /// Показывать 1% low — средний FPS самых медленных кадров.
    pub show_low: bool,
    /// Показывать температуру GPU.
    pub show_gpu_temp: bool,
    /// Показывать использование VRAM.
    pub show_vram: bool,
    /// Показывать частоту GPU.
    pub show_gpu_clock: bool,
    /// Показывать частоту памяти.
    pub show_mem_clock: bool,
    /// Позиция по краю экрана.
    pub position: String,
    /// На каком мониторе показывать оверлей.
    ///
    /// Номер из общего списка мониторов: 0 — первый по расположению,
    /// а не обязательно основной.
    pub monitor: u32,
    /// Последнее положение панели на экране.
    ///
    /// `None` — панель ещё не перетаскивали, и место задаёт монитор.
    pub panel_position: Option<(i32, i32)>,
    pub scale: f32,
    pub opacity: f32,
    /// Попадает ли оверлей в запись экрана.
    ///
    /// По умолчанию нет: оверлей — инструмент наблюдения, а не часть
    /// игры. Тем, кому нужно иначе, достаточно снять галочку.
    pub record_in_capture: bool,
    /// Показывать окно счётчиков производительности.
    ///
    /// Счётчики живут в отдельном окне: оверлей может перекрывать игру,
    /// а счётчики — нет, иначе цифры не прочитать.
    ///
    /// По умолчанию выключено, и при запуске агент сбрасывает флаг:
    /// мониторинг включают вручную, а не получают вместе с приложением.
    pub metrics: bool,
    /// Рисовать показатели внутри игры через DLL.
    ///
    /// Нужно для эксклюзивного полного экрана, где отдельное окно не
    /// видно. DLL загружается только в игры без античита.
    pub hook_hud: bool,
    /// Править цвет самой игры через DLL (живой фильтр).
    ///
    /// Работает вместе с внутриигровым оверлеем и включённой цветокоррекцией.
    /// По умолчанию выключен: это вмешательство в кадр игры.
    pub hook_filter: bool,
    /// Куда прижать панель записи.
    pub dock: OverlayDock,
    /// Показывать карточку записи в панели.
    pub panel_recording: bool,
    /// Показывать карточку моментов в панели.
    pub panel_moments: bool,
    /// Где показывать окно показателей.
    pub metrics_place: MetricsPlace,
    /// Положение окна показателей в ручном режиме.
    pub metrics_position: Option<(i32, i32)>,
    /// Рисовать фон под показателями.
    pub metrics_background: bool,
    /// Как расположить показатели: столбиком или в строчку.
    pub metrics_layout: MetricsLayout,
    /// Заголовок окна показателей. Пусто — без заголовка.
    pub metrics_title: String,
    pub metrics_opacity: f32,
    pub metrics_scale: f32,
    /// Показывать загрузку видеокарты.
    pub show_gpu_usage: bool,
    /// Показывать потребление видеокарты.
    pub show_gpu_power: bool,
    /// Показывать скорость вентиляторов видеокарты.
    pub show_gpu_fan: bool,
    /// Показывать загрузку процессора.
    pub show_cpu_usage: bool,
    /// Показывать температуру процессора.
    pub show_cpu_temp: bool,
    /// Показывать частоту процессора.
    pub show_cpu_clock: bool,
    /// Показывать занятую оперативную память.
    pub show_ram: bool,
    /// Показывать индикатор записи в углу.
    pub indicator: bool,
    /// Угол, в котором показывается индикатор записи.
    pub indicator_corner: Corner,
    /// Прицел поверх игры.
    pub crosshair: CrosshairConfig,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            show_fps: true,
            show_frametime: true,
            show_low: true,
            show_gpu_temp: true,
            show_vram: true,
            show_gpu_clock: false,
            show_mem_clock: false,
            position: "top-left".to_string(),
            monitor: 0,
            panel_position: None,
            scale: 1.0,
            opacity: 0.85,
            record_in_capture: false,
            metrics: false,
            hook_hud: false,
            hook_filter: false,
            dock: OverlayDock::Right,
            panel_recording: true,
            panel_moments: true,
            metrics_place: MetricsPlace::TopLeft,
            metrics_position: None,
            metrics_background: true,
            metrics_layout: MetricsLayout::Column,
            metrics_title: "Kvant".to_string(),
            metrics_opacity: 0.85,
            metrics_scale: 1.0,
            show_gpu_usage: true,
            show_gpu_power: true,
            show_gpu_fan: false,
            show_cpu_usage: true,
            show_cpu_temp: true,
            show_cpu_clock: false,
            show_ram: true,
            indicator: true,
            indicator_corner: Corner::TopRight,
            crosshair: CrosshairConfig::default(),
        }
    }
}

/// Как растягивать кадр под широкий экран.
///
/// Режимы не равнозначны, и выбор зависит от игры. В шутерах и гонках,
/// где важны углы и размеры объектов, искажение пропорций ломает прицел
/// и ощущение скорости — там нужны поля. Там, где важнее картинка, чем
/// геометрия, — заполнение: картинка крупнее, а плеер всё равно
/// масштабирует её под свой размер.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StretchMode {
    /// Не растягивать: кадр пишется как есть.
    #[default]
    Off,
    /// Растянуть на всю ширину без чёрных полос.
    ///
    /// Пропорции при этом меняются: изображение становится шире.
    Wide,
    /// Сохранить пропорции, добавить чёрные поля по краям.
    Bars,
}

impl StretchMode {
    /// Нужно ли что-то делать.
    pub fn is_on(self) -> bool {
        self != StretchMode::Off
    }
}
/// Сохранённый пользователем профиль цвета.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorProfile {
    pub name: String,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub temperature: f32,
    pub filter: String,
}

impl Default for ColorProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            temperature: 0.0,
            filter: "none".to_string(),
        }
    }
}

/// Правки цвета и фильтры.
///
/// Фильтр — это заготовка правок: тот же шейдер, только с другими
/// числами. Поэтому фильтров много, а кода по-прежнему мало.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorConfig {
    /// Включены ли правки цвета.
    pub enabled: bool,
    /// Яркость: от -1 до 1.
    pub brightness: f32,
    /// Контраст: от 0 до 3, единица — как есть.
    pub contrast: f32,
    /// Насыщенность: от 0 до 3, единица — как есть.
    pub saturation: f32,
    /// Гамма: 0.5–2.5, единица — как есть.
    pub gamma: f32,
    /// Теплота: -1 — холоднее, 1 — теплее.
    pub temperature: f32,
    /// Фильтр: заготовка правок.
    pub filter: String,
    /// Свои профили фильтра.
    pub profiles: Vec<ColorProfile>,
}

impl Default for ColorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            temperature: 0.0,
            filter: "none".to_string(),
            profiles: Vec::new(),
        }
    }
}

/// Заготовки фильтров.
///
/// Возвращает: яркость, контраст, насыщенность и оттенок (умножители
/// для красного, зелёного и синего).
pub fn filter_preset(name: &str) -> (f32, f32, f32, [f32; 3]) {
    match name {
        "vivid" => (0.03, 1.15, 1.35, [1.0, 1.0, 1.0]),
        "cinematic" => (0.0, 1.2, 0.85, [1.04, 1.0, 0.94]),
        "warm" => (0.02, 1.05, 1.1, [1.08, 1.0, 0.9]),
        "cold" => (0.02, 1.05, 1.1, [0.92, 1.0, 1.08]),
        "mono" => (0.0, 1.1, 0.0, [1.0, 1.0, 1.0]),
        "vintage" => (0.04, 0.95, 0.8, [1.1, 1.0, 0.86]),
        "noir" => (-0.02, 1.35, 0.0, [1.0, 1.0, 1.0]),
        "soft" => (0.03, 0.9, 1.05, [1.0, 1.0, 1.0]),
        "vibrant" => (0.02, 1.1, 1.55, [1.0, 1.0, 1.0]),
        _ => (0.0, 1.0, 1.0, [1.0, 1.0, 1.0]),
    }
}

/// Список доступных фильтров: имя и название.
pub const FILTERS: &[(&str, &str)] = &[
    ("none", "Без фильтра"),
    ("vivid", "Яркий"),
    ("cinematic", "Кинематографичный"),
    ("warm", "Тёплый"),
    ("cold", "Холодный"),
    ("mono", "Чёрно-белый"),
    ("vintage", "Винтаж"),
    ("noir", "Нуар"),
    ("soft", "Мягкий"),
    ("vibrant", "Сочный"),
];
/// Переопределения записи для одной игры.
///
/// `None` означает «оставить общую настройку»: старые профили продолжают
/// работать, а новый профиль не обязан задавать всё сразу.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GameCaptureOverrides {
    pub source: Option<CaptureSource>,
    pub monitor_index: Option<u32>,
    pub window_target: Option<String>,
    pub stretch_window: Option<StretchMode>,
    pub record_audio: Option<bool>,
    pub record_microphone: Option<bool>,
    pub audio_system_device: Option<String>,
    pub audio_microphone_device: Option<String>,
    pub mic_gain: Option<f32>,
    pub push_to_talk: Option<bool>,
}

/// Переопределения оверлея для одной игры.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GameOverlayOverrides {
    pub enabled: Option<bool>,
    pub monitor: Option<u32>,
    pub indicator: Option<bool>,
    pub indicator_corner: Option<Corner>,
    pub scale: Option<f32>,
    pub opacity: Option<f32>,
    pub record_in_capture: Option<bool>,
    pub metrics: Option<bool>,
    pub hook_hud: Option<bool>,
    pub crosshair: Option<CrosshairConfig>,
}

/// Настройки для одной игры.
///
/// Профиль применяется сам, когда игра оказывается в фокусе: не нужно
/// каждый раз заходить в настройки перед записью.
///
/// Название игры ищется по заголовку окна. Заголовок меняют обновления
/// игр, поэтому в названии допускается часть слова — «Valorant» найдёт и
/// «VALORANT — 无畏契约».
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameProfile {
    /// Название окна игры.
    pub title: String,
    /// Кадров в секунду при записи.
    pub fps: u32,
    /// Битрейт при записи, в кбит/с.
    pub bitrate_kbps: u32,
    /// Как растягивать кадр.
    pub stretch: StretchMode,
    /// Фильтр записи.
    pub filter: String,
    /// Переопределения захвата и звука.
    pub capture: GameCaptureOverrides,
    /// Переопределения оверлея.
    pub overlay: GameOverlayOverrides,
}

impl Default for GameProfile {
    fn default() -> Self {
        Self {
            title: String::new(),
            fps: 60,
            bitrate_kbps: 16_000,
            stretch: StretchMode::Off,
            filter: "none".to_string(),
            capture: GameCaptureOverrides::default(),
            overlay: GameOverlayOverrides::default(),
        }
    }
}

impl GameProfile {
    /// Нормализует значения, пришедшие из файла или IPC.
    pub fn sanitize(&mut self) {
        self.title = self.title.trim().chars().take(120).collect();
        self.fps = self.fps.clamp(1, 240);
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 200_000);
        if !FILTERS.iter().any(|(name, _)| *name == self.filter) {
            self.filter = "none".to_string();
        }
        if let Some(value) = self.capture.window_target.as_mut() {
            *value = value.trim().chars().take(500).collect();
        }
        for value in [
            &mut self.capture.audio_system_device,
            &mut self.capture.audio_microphone_device,
        ]
        .into_iter()
        .flatten()
        {
            *value = value.trim().chars().take(500).collect();
        }
        if let Some(value) = self.capture.mic_gain.as_mut() {
            *value = if value.is_finite() {
                value.clamp(0.0, 4.0)
            } else {
                1.0
            };
        }
        if let Some(value) = self.overlay.scale.as_mut() {
            *value = if value.is_finite() {
                value.clamp(0.5, 2.0)
            } else {
                1.0
            };
        }
        if let Some(value) = self.overlay.opacity.as_mut() {
            *value = if value.is_finite() {
                value.clamp(0.1, 1.0)
            } else {
                0.85
            };
        }
        if let Some(crosshair) = self.overlay.crosshair.as_mut() {
            crosshair.size = crosshair.size.clamp(1, 100);
            crosshair.thickness = crosshair.thickness.clamp(1, 20);
            crosshair.gap = crosshair.gap.clamp(0, 50);
            crosshair.opacity = if crosshair.opacity.is_finite() {
                crosshair.opacity.clamp(0.1, 1.0)
            } else {
                0.9
            };
            let valid_color = crosshair
                .color
                .strip_prefix('#')
                .map(|hex| {
                    hex.len() == 6 && hex.chars().all(|character| character.is_ascii_hexdigit())
                })
                .unwrap_or(false);
            if !valid_color {
                crosshair.color = CrosshairConfig::default().color;
            }
        }
    }

    /// Применяет профиль к общим настройкам без изменения незаданных полей.
    pub fn apply_to(&self, config: &mut Config) {
        let capture = &mut config.capture;
        capture.fps = self.fps.clamp(1, 240);
        capture.bitrate_kbps = self.bitrate_kbps.clamp(500, 200_000);
        capture.stretch_screen = self.stretch;
        if let Some(value) = self.capture.source {
            capture.source = value;
        }
        if let Some(value) = self.capture.monitor_index {
            capture.monitor_index = value;
        }
        if let Some(value) = &self.capture.window_target {
            capture.window_target = value.trim().chars().take(500).collect();
        }
        if let Some(value) = self.capture.stretch_window {
            capture.stretch_window = value;
        }
        if let Some(value) = self.capture.record_audio {
            capture.record_audio = value;
        }
        if let Some(value) = self.capture.record_microphone {
            capture.record_microphone = value;
        }
        if let Some(value) = &self.capture.audio_system_device {
            capture.audio_system_device = value.trim().to_string();
        }
        if let Some(value) = &self.capture.audio_microphone_device {
            capture.audio_microphone_device = value.trim().to_string();
        }
        if let Some(value) = self.capture.mic_gain {
            capture.mic_gain = if value.is_finite() {
                value.clamp(0.0, 4.0)
            } else {
                1.0
            };
        }
        if let Some(value) = self.capture.push_to_talk {
            capture.push_to_talk = value;
        }

        config.color.filter = self.filter.clone();
        config.color.enabled = self.filter != "none";

        let overlay = &mut config.overlay;
        if let Some(value) = self.overlay.enabled {
            overlay.enabled = value;
        }
        if let Some(value) = self.overlay.monitor {
            overlay.monitor = value;
        }
        if let Some(value) = self.overlay.indicator {
            overlay.indicator = value;
        }
        if let Some(value) = self.overlay.indicator_corner {
            overlay.indicator_corner = value;
        }
        if let Some(value) = self.overlay.scale {
            overlay.scale = if value.is_finite() {
                value.clamp(0.5, 2.0)
            } else {
                1.0
            };
        }
        if let Some(value) = self.overlay.opacity {
            overlay.opacity = if value.is_finite() {
                value.clamp(0.1, 1.0)
            } else {
                0.85
            };
        }
        if let Some(value) = self.overlay.record_in_capture {
            overlay.record_in_capture = value;
        }
        if let Some(value) = self.overlay.metrics {
            overlay.metrics = value;
        }
        if let Some(value) = self.overlay.hook_hud {
            overlay.hook_hud = value;
        }
        if let Some(value) = &self.overlay.crosshair {
            overlay.crosshair = value.clone();
        }
    }

    /// Подходит ли профиль к окну.
    ///
    /// Сравнение без учёта регистра и по части названия: у окон игр
    /// заголовки длинные и меняются.
    pub fn matches(&self, window_title: &str) -> bool {
        let wanted = self.title.trim().to_lowercase();
        if wanted.is_empty() {
            return false;
        }
        window_title.to_lowercase().contains(&wanted)
    }
}
/// Глобальный хоткей.
///
/// Разбор сочетания живёт в [`crate::hotkey`]: он нужен и агенту, и окну
/// настроек, и понимать его должны оба одинаково.
pub use crate::hotkey::Hotkey;

/// Назначенные хоткеи.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    /// Начать/остановить обычную запись.
    pub toggle_recording: Hotkey,
    /// Приостановить запись или продолжить её.
    pub toggle_pause: Hotkey,
    /// Сохранить последние секунды из буфера моментов.
    pub save_moment: Hotkey,
    /// Скриншот.
    pub screenshot: Hotkey,
    /// Показать/скрыть оверлей.
    pub toggle_overlay: Hotkey,
    /// Открыть окно приложения.
    pub open_ui: Hotkey,
    /// Показать или спрятать панель фильтров.
    pub toggle_filters: Hotkey,
    /// Показать или спрятать большой оверлей.
    pub open_overlay: Hotkey,
    /// Показать или спрятать показатели производительности.
    ///
    /// Показатели живут отдельно от панели записи: их включают, когда
    /// смотрят на игру, и выключают, когда мешают.
    pub toggle_metrics: Hotkey,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            toggle_recording: Hotkey {
                binding: "Ctrl+Alt+R".into(),
            },
            toggle_pause: Hotkey {
                binding: "Ctrl+Alt+T".into(),
            },
            save_moment: Hotkey {
                binding: "Ctrl+Alt+M".into(),
            },
            screenshot: Hotkey {
                binding: "Ctrl+Alt+S".into(),
            },
            toggle_overlay: Hotkey {
                binding: "Ctrl+Alt+O".into(),
            },
            open_ui: Hotkey {
                binding: "Ctrl+Alt+K".into(),
            },
            toggle_filters: Hotkey {
                binding: "Ctrl+Alt+F".into(),
            },
            open_overlay: Hotkey {
                binding: "Ctrl+Alt+Z".into(),
            },
            toggle_metrics: Hotkey {
                binding: "Ctrl+Alt+P".into(),
            },
        }
    }
}

/// Текущая версия формама сохранённого конфига.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Корневой конфиг приложения.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub general: GeneralConfig,
    pub driver: DriverConfig,
    /// Обновление самой программы.
    pub update: AppUpdateConfig,
    pub capture: CaptureConfig,
    pub replay: ReplayConfig,
    pub overlay: OverlayConfig,
    pub color: ColorConfig,
    /// Профили игр: настройки применяются сами, когда игра в фокусе.
    pub games: Vec<GameProfile>,
    pub hotkeys: HotkeysConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            general: GeneralConfig::default(),
            driver: DriverConfig::default(),
            update: AppUpdateConfig::default(),
            capture: CaptureConfig::default(),
            replay: ReplayConfig::default(),
            overlay: OverlayConfig::default(),
            color: ColorConfig::default(),
            games: Vec::new(),
            hotkeys: HotkeysConfig::default(),
        }
    }
}

static SAVE_MUTEX: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Удаляет только созданный этим сохранением временный файл.
struct SaveTempFile {
    path: std::path::PathBuf,
}

impl Drop for SaveTempFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(error = %e, path = %self.path.display(), "не удалось убрать временный конфиг")
            }
        }
    }
}

impl Config {
    /// Загружает конфиг. Отсутствующий файл — дефолт.
    ///
    /// Ошибка чтения или разбора журналируется, но не приводит к падению:
    /// применяются значения по умолчанию, а исходный файл остаётся на месте.
    pub fn load() -> Self {
        let path = match paths::config_file() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "не удалось определить путь конфига");
                return Self::default();
            }
        };
        match Self::load_from(&path) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "не удалось загрузить конфиг, применены значения по умолчанию");
                Self::default()
            }
        }
    }

    /// Загружает конфиг, не изменяя исходный файл.
    ///
    /// При ошибке разбора TOML создаётся копия `.broken`, если это удалось.
    /// Более новая `schema_version` отвергается: старый код не должен
    /// перезаписать настройки, смысл которых он не понимает.
    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("не удалось прочитать конфиг {}", path.display()));
            }
        };
        let mut cfg: Self = match toml::from_str(&raw) {
            Ok(cfg) => cfg,
            Err(e) => {
                let broken = path.with_extension("toml.broken");
                if let Err(copy_error) = std::fs::copy(path, &broken) {
                    tracing::warn!(path = %path.display(), backup = %broken.display(), error = %copy_error, "не удалось сохранить копию повреждённого конфига");
                }
                return Err(e).with_context(|| {
                    format!(
                        "не удалось разобрать TOML {}; исходный файл сохранён",
                        path.display()
                    )
                });
            }
        };
        if cfg.schema_version > CURRENT_SCHEMA_VERSION {
            anyhow::bail!(
                "конфиг {} использует schema_version {}, поддерживается только {CURRENT_SCHEMA_VERSION}; обновите приложение",
                path.display(),
                cfg.schema_version
            );
        }
        if cfg.schema_version == 0 {
            cfg.schema_version = CURRENT_SCHEMA_VERSION;
        }
        Ok(cfg)
    }

    /// Сохраняет конфиг атомарно: сначала во временный файл, затем замена.
    /// Перед записью сохраняется резервная копия.
    pub fn save(&self) -> anyhow::Result<()> {
        let path = paths::config_file()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let text = toml::to_string_pretty(self).context("не удалось сериализовать конфиг")?;
        // Один процесс не должен параллельно писать даже в разные конфиги:
        // так резервные копии и последовательность замен остаются согласованными.
        let _guard = SAVE_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let existing: Config = toml::from_str(&raw).with_context(|| {
                    format!(
                        "не удалось разобрать TOML {}; исходный файл не изменён",
                        path.display()
                    )
                })?;
                if existing.schema_version > CURRENT_SCHEMA_VERSION {
                    anyhow::bail!(
                        "конфиг {} использует schema_version {}, поддерживается только {CURRENT_SCHEMA_VERSION}; обновите приложение",
                        path.display(),
                        existing.schema_version
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("не удалось прочитать конфиг {}", path.display()));
            }
        }

        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("не удалось создать {}", parent.display()))?;
        }
        let backup = path.with_extension("toml.bak");
        if let Err(e) = std::fs::copy(path, &backup) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), backup = %backup.display(), error = %e, "не удалось сохранить резервную копию конфига");
            }
        }

        let file_name = path.file_name().context("у пути конфига нет имени файла")?;
        let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut temp_name = OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(".{}.{nonce}.{timestamp}.tmp", std::process::id()));
        let tmp = path.with_file_name(temp_name);

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("не удалось создать временный конфиг {}", tmp.display()))?;
        let _temp_guard = SaveTempFile { path: tmp.clone() };
        let write_result = file
            .write_all(text.as_bytes())
            .with_context(|| format!("не удалось записать {}", tmp.display()))
            .and_then(|_| {
                file.sync_all()
                    .with_context(|| format!("не удалось синхронизировать {}", tmp.display()))
            });
        // На Windows файл нужно закрыть до удаления временного пути.
        drop(file);
        write_result?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("не удалось заменить {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn старый_профиль_игры_не_меняет_новые_настройки() {
        let profile = GameProfile::default();
        let mut config = Config::default();
        config.capture.source = CaptureSource::Window;
        config.capture.record_audio = false;
        config.overlay.monitor = 7;
        profile.apply_to(&mut config);

        assert_eq!(config.capture.source, CaptureSource::Window);
        assert!(!config.capture.record_audio);
        assert_eq!(config.overlay.monitor, 7);
    }

    #[test]
    fn профиль_игры_применяет_только_заданные_переопределения() {
        let profile = GameProfile {
            title: "Test Game".into(),
            fps: 144,
            bitrate_kbps: 30_000,
            stretch: StretchMode::Bars,
            filter: "vivid".into(),
            capture: GameCaptureOverrides {
                source: Some(CaptureSource::Window),
                window_target: Some("Test Game".into()),
                stretch_window: Some(StretchMode::Wide),
                record_audio: Some(false),
                record_microphone: Some(true),
                mic_gain: Some(1.5),
                ..GameCaptureOverrides::default()
            },
            overlay: GameOverlayOverrides {
                enabled: Some(true),
                monitor: Some(2),
                indicator_corner: Some(Corner::BottomRight),
                crosshair: Some(CrosshairConfig {
                    enabled: true,
                    ..CrosshairConfig::default()
                }),
                ..GameOverlayOverrides::default()
            },
        };
        let mut config = Config::default();
        config.capture.monitor_index = 9;
        config.capture.audio_system_device = "speakers".into();
        config.overlay.opacity = 0.4;
        profile.apply_to(&mut config);

        assert_eq!(config.capture.fps, 144);
        assert_eq!(config.capture.bitrate_kbps, 30_000);
        assert_eq!(config.capture.source, CaptureSource::Window);
        assert_eq!(config.capture.window_target, "Test Game");
        assert_eq!(config.capture.stretch_screen, StretchMode::Bars);
        assert_eq!(config.capture.stretch_window, StretchMode::Wide);
        assert!(!config.capture.record_audio);
        assert!(config.capture.record_microphone);
        assert_eq!(config.capture.mic_gain, 1.5);
        assert_eq!(config.capture.monitor_index, 9);
        assert_eq!(config.capture.audio_system_device, "speakers");
        assert_eq!(config.color.filter, "vivid");
        assert!(config.color.enabled);
        assert!(config.overlay.enabled);
        assert_eq!(config.overlay.monitor, 2);
        assert_eq!(config.overlay.indicator_corner, Corner::BottomRight);
        assert_eq!(config.overlay.opacity, 0.4);
        assert!(config.overlay.crosshair.enabled);
    }

    #[test]
    fn неизвестное_поле_переопределения_игры_отклоняется() {
        let result = toml::from_str::<GameProfile>(
            "title = 'Test'\n[capture]\nsource = 'window'\nfuture_field = true\n",
        );
        assert!(result.is_err());
    }

    #[test]
    fn профиль_игры_очищает_граничные_значения() {
        let mut profile = GameProfile {
            title: "  Test Game  ".into(),
            fps: 999,
            bitrate_kbps: 1,
            stretch: StretchMode::Off,
            filter: "unknown".into(),
            capture: GameCaptureOverrides {
                window_target: Some("  Test  ".into()),
                mic_gain: Some(f32::NAN),
                ..GameCaptureOverrides::default()
            },
            overlay: GameOverlayOverrides {
                scale: Some(f32::INFINITY),
                opacity: Some(-1.0),
                ..GameOverlayOverrides::default()
            },
        };
        profile.sanitize();

        assert_eq!(profile.title, "Test Game");
        assert_eq!(profile.fps, 240);
        assert_eq!(profile.bitrate_kbps, 500);
        assert_eq!(profile.filter, "none");
        assert_eq!(profile.capture.window_target.as_deref(), Some("Test"));
        assert_eq!(profile.capture.mic_gain, Some(1.0));
        assert_eq!(profile.overlay.scale, Some(1.0));
        assert_eq!(profile.overlay.opacity, Some(0.1));
    }

    #[test]
    fn дефолт_имеет_разумные_значения() {
        let cfg = Config::default();
        assert!(
            cfg.driver.apply_safe_preset,
            "безопасный набор включён по умолчанию"
        );
        assert_eq!(cfg.replay.buffer_seconds, 120);
        assert!(cfg.general.close_to_tray);
    }

    #[test]
    fn пустой_файл_даёт_дефолт() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn частичный_конфиг_дополняется_дефолтами() {
        let cfg: Config = toml::from_str("[general]\nlanguage = \"ru\"\n").unwrap();
        assert_eq!(cfg.general.language, Language::Ru);
        assert_eq!(
            cfg.replay.buffer_seconds, 120,
            "остальные секции из дефолта"
        );
    }

    #[test]
    fn старый_конфиг_включает_моменты_по_кнопке() {
        let cfg: Config = toml::from_str("[replay]\nenabled = true\n").unwrap();
        assert_eq!(
            cfg.replay.mode,
            ReplayMode::Manual,
            "без нового поля буфер не должен включаться сам"
        );
        assert!(
            cfg.replay.excluded_games.is_empty(),
            "список выключенных игр по умолчанию пуст"
        );
    }

    #[test]
    fn старый_конфиг_пишет_курсор() {
        let text = "[capture]\nfps = 30\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.capture.fps, 30);
        assert!(
            cfg.capture.cursor,
            "курсор должен записываться по умолчанию"
        );
        assert_eq!(
            cfg.capture.name_template, DEFAULT_NAME_TEMPLATE,
            "шаблон имени должен появиться сам"
        );
    }

    #[test]
    fn старый_конфиг_получает_настройки_highlights_и_лимита_папки() {
        let config: Config = toml::from_str("[replay]\nbuffer_seconds = 120\n").unwrap();
        assert_eq!(config.replay.overlay_clip_seconds, 30);
        assert_eq!(config.capture.max_folder_size_mb, 0);
    }

    #[test]
    fn roundtrip_сохраняет_значения() {
        let mut cfg = Config::default();
        cfg.replay.enabled = true;
        cfg.replay.buffer_seconds = 300;
        cfg.replay.excluded_games.push("Dota 2".into());
        cfg.driver.remove_components.push("NVTelemetry".into());
        cfg.overlay.monitor = 1;
        cfg.overlay.panel_position = Some((120, 80));

        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn старый_конфиг_хоткеев_дополняется_паузой() {
        let text = "[hotkeys]\ntoggle_recording = { binding = \"Ctrl+Alt+R\" }\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.hotkeys.toggle_recording.binding, "Ctrl+Alt+R");
        assert_eq!(
            cfg.hotkeys.toggle_pause.binding,
            HotkeysConfig::default().toggle_pause.binding,
            "новый хоткей должен появиться сам"
        );
    }

    #[test]
    fn неизвестные_поля_сохранённого_конфига_игнорируются() {
        let raw = r#"schema_version = 1
future_root = "значение из новой версии"

[general]
language = "en"
future_general = true

[capture]
fps = 45
future_capture = { enabled = true }
"#;
        let parsed: Config = toml::from_str(raw).expect("неизвестные поля не должны ломать конфиг");
        assert_eq!(parsed.general.language, Language::En);
        assert_eq!(parsed.capture.fps, 45);

        let dir = temp_dir("unknown-fields");
        let path = dir.join("config.toml");
        std::fs::write(&path, raw.as_bytes()).unwrap();

        let loaded = Config::load_from(&path).expect("конфиг должен загрузиться");
        assert_eq!(loaded, parsed);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw.as_bytes(),
            "загрузка не должна перезаписывать исходный файл"
        );
        assert!(!dir.join("config.toml.broken").exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn повреждённый_toml_сохраняет_исходный_файл() {
        let dir = temp_dir("broken-config");
        let path = dir.join("config.toml");
        let raw = b"[general\nlanguage = \"ru\"\n";
        std::fs::write(&path, raw).unwrap();

        let result = Config::load_from(&path);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "ошибка разбора не должна удалять или переименовывать оригинал"
        );
        let err = result.expect_err("повреждённый TOML должен вернуть ошибку");
        let message = format!("{err:#}");
        assert!(
            message.contains(path.to_str().unwrap()),
            "нет пути в ошибке: {message}"
        );
        assert!(
            message.contains("TOML") || message.contains("toml"),
            "нет причины: {message}"
        );

        let broken = dir.join("config.toml.broken");
        if broken.exists() {
            assert_eq!(
                std::fs::read(broken).unwrap(),
                raw,
                "копия должна совпадать с оригиналом"
            );
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn новая_схема_отвергается_без_изменения_файла() {
        let dir = temp_dir("new-schema");
        let path = dir.join("config.toml");
        let raw = b"schema_version = 2\n\n[general]\nlanguage = \"en\"\n";
        std::fs::write(&path, raw).unwrap();

        let result = Config::load_from(&path);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "оригинал должен остаться нетронутым"
        );
        let err = result.expect_err("схема из будущего должна быть отвергнута");
        let message = format!("{err:#}");
        assert!(
            message.contains("schema_version"),
            "нет названия поля: {message}"
        );
        assert!(
            message.contains('2'),
            "нет неподдерживаемой версии: {message}"
        );
        assert!(
            message.contains(path.to_str().unwrap()),
            "нет пути: {message}"
        );
        assert!(
            !dir.join("config.toml.broken").exists(),
            "это не ошибка разбора TOML"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_to_отвергает_новую_схему_без_изменения_файла() {
        let dir = temp_dir("save-new-schema");
        let path = dir.join("config.toml");
        let raw = format!(
            "schema_version = {}\n\n[general]\nlanguage = \"en\"\n",
            CURRENT_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, raw.as_bytes()).unwrap();

        let result = Config::default().save_to(&path);

        assert!(
            result.is_err(),
            "save_to не должен перезаписывать конфиг из новой версии"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw.as_bytes(),
            "исходные байты должны остаться нетронутыми"
        );
        let err = result.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("schema_version"),
            "нет названия поля в ошибке: {message}"
        );
        assert!(
            !path.with_extension("toml.bak").exists(),
            "резервная копия не должна создаваться до проверки"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_to_отвергает_повреждённый_toml_без_изменения_файла() {
        let dir = temp_dir("save-malformed-config");
        let path = dir.join("config.toml");
        let raw = b"schema_version = 1\n\n[general\nlanguage = \"ru\"\n";
        std::fs::write(&path, raw).unwrap();

        let result = Config::default().save_to(&path);

        assert!(
            result.is_err(),
            "save_to не должен перезаписывать повреждённый TOML"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "исходные байты должны остаться нетронутыми"
        );
        let err = result.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("TOML") || message.contains("toml"),
            "нет причины в ошибке: {message}"
        );
        assert!(
            !path.with_extension("toml.bak").exists(),
            "резервная копия не должна создаваться до проверки"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_to_отвергает_неверный_тип_известного_поля_без_изменения_файла() {
        let dir = temp_dir("save-invalid-field-type");
        let path = dir.join("config.toml");
        let raw = b"[capture]\nfps = -1\n";
        std::fs::write(&path, raw).unwrap();

        let result = Config::default().save_to(&path);

        assert!(
            result.is_err(),
            "save_to не должен перезаписывать конфиг с неверным типом известного поля"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "исходные байты должны остаться нетронутыми"
        );
        assert!(
            !path.with_extension("toml.bak").exists(),
            "резервная копия не должна создаваться до проверки"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn нулевая_схема_считается_legacy() {
        let dir = temp_dir("legacy-schema");
        let path = dir.join("config.toml");
        let raw = b"schema_version = 0\n\n[general]\nautostart = false\n";
        std::fs::write(&path, raw).unwrap();

        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg.schema_version, 1);
        assert!(
            !cfg.general.autostart,
            "известные значения должны сохраниться"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "загрузка не перезаписывает файл"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_save_to_оставляет_целый_toml_без_временных_файлов() {
        let dir = temp_dir("concurrent-save");
        let path = dir.join("config.toml");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();

        for thread in 0..8 {
            let path = path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for round in 0..4 {
                    let mut cfg = Config::default();
                    cfg.capture.fps = 30 + thread * 4 + round;
                    cfg.save_to(&path)?;
                }
                anyhow::Ok(())
            }));
        }

        let failures: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter_map(Result::err)
            .map(|err| err.to_string())
            .collect();
        assert!(
            failures.is_empty(),
            "параллельные сохранения завершились ошибкой: {failures:?}"
        );

        let text = std::fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&text).expect("итоговый конфиг должен разбираться");
        assert_eq!(cfg.schema_version, 1);
        assert!(
            (30..62).contains(&cfg.capture.fps),
            "неожиданное значение FPS: {}",
            cfg.capture.fps
        );

        let temp_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            temp_files.is_empty(),
            "остались временные файлы: {temp_files:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ошибка_записи_удаляет_свой_временный_файл() {
        let dir = temp_dir("failed-save");
        let path = dir.join("config.toml");
        std::fs::create_dir(&path).unwrap();

        assert!(
            Config::default().save_to(&path).is_err(),
            "замена каталога файлом должна Fail"
        );
        let temp_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            temp_files.is_empty(),
            "остались временные файлы: {temp_files:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kv-core-{label}-{}-{nonce}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("создаём изолированный тестовый каталог");
        path
    }
}
