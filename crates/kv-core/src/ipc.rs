//! Контракт между агентом (`kv-agent`) и UI (`kv-ui`).
//!
//! Транспорт — именованный канал в `%LOCALAPPDATA%\KVIDIA\run`.
//! Канал однонаправленный в обе стороны, сообщения — JSON с тегом `t`.
//! Такой формат переживает смену версий: неизвестные типы UI просто игнорирует.

use serde::{Deserialize, Serialize};

/// Запрос от UI к агенту.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Request {
    /// Полная картина состояния: конфиг, версии драйверов, GPU, буфер.
    GetState,
    /// Только конфиг.
    GetConfig,
    /// Отчёт для разбора поломок: окружение, кодеки, журнал.
    Diagnostics,
    /// Записать новый конфиг целиком.
    SetConfig {
        config: Box<crate::config::Config>,
    },
    /// Точечно изменить секцию конфига.
    PatchConfig {
        patch: Box<ConfigPatch>,
    },

    /// Обновить список доступных драйверов из сети.
    RefreshDrivers,
    /// Скачать выбранную версию.
    DownloadDriver {
        version: DriverRef,
    },
    /// Установить выбранную версию с применением профиля компонентов.
    InstallDriver {
        version: DriverRef,
        /// Профиль компонентов; `None` — взять из конфига.
        profile: Option<ComponentProfile>,
    },
    // Состав компонентов пакета выбранной версии — что будет вырезано.
    Components {
        /// Версия; `None` — последняя скачанная.
        version: Option<String>,
    },
    // Каталог настроек модификации: что вообще можно переключать.
    GetCustomizations,
    /// Отменить текущую операцию с драйвером.
    CancelDriverOp,
    /// Ход текущей операции: что скачано и сколько ещё.
    GetProgress,
    /// Удалить кэш скачанных пакетов.
    ClearDriverCache,
    /// Удалить скачанный установщик версии.
    DeleteDownload {
        version: String,
    },
    /// Подготовить скачанный установщик: распаковать и вырезать лишнее.
    OptimizeDriver {
        version: String,
    },

    /// Настройки драйвера: общие (`profile: None`) или профиль игры.
    GetNvidia {
        profile: Option<String>,
    },
    /// Найти профиль драйвера по имени исполняемого файла игры.
    FindNvidiaProfile {
        exe: String,
    },
    /// Найти профили драйвера по части имени.
    SearchNvidiaProfiles {
        query: String,
        limit: u32,
    },
    /// Изменить настройку драйвера.
    ///
    /// `value: None` — убрать значение профиля и вернуть то, что задаёт
    /// сам драйвер.
    SetNvidiaSetting {
        profile: Option<String>,
        key: String,
        value: Option<u32>,
    },
    /// Применить проверенный пресет к выбранному профилю драйвера.
    ApplyNvidiaPreset {
        profile: Option<String>,
        preset: NvidiaPreset,
    },
    /// Создать профиль драйвера для игры.
    CreateNvidiaProfile {
        name: String,
        exe: String,
    },
    /// Удалить профиль драйвера.
    DeleteNvidiaProfile {
        name: String,
    },
    /// Экспортировать управляемые DWORD-настройки простых профилей.
    ExportDrsSnapshot,
    /// Восстановить профили из проверенного JSON-снимка.
    RestoreDrsSnapshot {
        json: String,
    },

    /// Статус установленных приложений NVIDIA.
    GetNvidiaApps,
    /// Удалить NVIDIA App или старое GeForce Experience.
    RemoveNvidiaApp {
        id: String,
    },
    /// Список установленных игр из известных лаунчеров.
    GetInstalledGames,
    /// Выбрать видеокарту Windows для конкретного exe.
    SetGameGpuPreference {
        path: String,
        preference: GpuPreference,
    },
    /// Названия игр для выбора, в каких включать моменты.
    GetReplayGames,
    /// Звуковые устройства: воспроизведение (петля) и запись (микрофон).
    ListAudioDevices,
    /// Мгновенные уровни звука без полного снимка состояния.
    GetAudioLevels,

    /// Подключённые мониторы и доступные режимы.
    GetDisplays,
    /// Сменить разрешение, частоту и ориентацию монитора.
    ApplyDisplayMode {
        device: String,
        width: u32,
        height: u32,
        refresh: u32,
        orientation: u32,
    },
    /// Сменить масштабирование вывода монитора.
    SetDisplayScaling {
        device: String,
        scaling: u32,
    },
    /// Сменить глубину, формат и диапазон вывода цвета.
    SetDisplayColor {
        device: String,
        depth: u32,
        format: u32,
        range: u32,
    },
    /// Настроить яркость, контраст и гамму монитора.
    SetDisplayGamma {
        device: String,
        brightness: i32,
        contrast: i32,
        gamma: f32,
    },
    /// Включить или выключить HDR.
    SetDisplayHdr {
        device: String,
        enabled: bool,
    },
    /// Запустить CRU или его служебные утилиты.
    OpenDisplayTool {
        tool: String,
    },
    /// Подтвердить изменение дисплея и отменить автоматический откат.
    KeepDisplayChanges,
    /// Вернуть снимок дисплея, сделанный перед последним изменением.
    RevertDisplayChanges,

    /// Запустить/остановить обычную запись.
    SetRecording {
        active: bool,
        /// Пользователь разрешил DLL-режим в игре с античитом.
        ///
        /// `None` — запуск не из окна Kvant (хоткей, трей): в игре с
        /// античитом DLL тогда не используется.
        #[serde(default)]
        hook: Option<bool>,
    },
    /// Приостановить запись или продолжить её.
    SetRecordingPaused {
        paused: bool,
    },
    /// Включить/выключить режим моментов.
    ///
    /// `silent` — переключение сделано автоматически (появление игры,
    /// старт агента): уведомлять пользователя о нём не нужно.
    SetReplay {
        active: bool,
        #[serde(default)]
        silent: bool,
        /// См. [`Request::SetRecording`].
        #[serde(default)]
        hook: Option<bool>,
    },
    /// Сохранить последние N секунд буфера в файл.
    SaveMoment {
        seconds: Option<u32>,
    },
    /// Сохранить highlight заданной длительности из буфера моментов.
    SaveHighlight {
        seconds: u32,
    },
    /// Сделать снимок экрана.
    Screenshot,
    /// Получить небольшой кадр для предпросмотра записи.
    RecordingPreview,
    /// Проверить, нажимается ли назначенная клавиша push-to-talk.
    TestPushToTalk,
    /// Открыть папку с записями.
    OpenCapturesFolder,
    /// Список файлов в папке записей: снимки и видео, новые сверху.
    ListCaptures,
    /// Открыть файл записи в программе по умолчанию.
    ///
    /// Передаётся только имя файла: путь собирается внутри папки записей,
    /// и выйти за её пределы нельзя.
    OpenCapture {
        name: String,
    },
    /// Удалить файл записи.
    DeleteCapture {
        name: String,
    },
    /// Переименовать файл записи внутри её папки.
    RenameCapture {
        name: String,
        new_name: String,
    },
    /// Показать файл в Проводнике для отправки через Windows.
    ShareCapture {
        name: String,
    },
    /// Обрезать MP4 без перекодирования, начиная с ключевого кадра.
    TrimCapture {
        name: String,
        start_seconds: f64,
        end_seconds: f64,
    },
    /// Открыть папку с журналом: по нему разбираются поломки.
    OpenLogFolder,

    /// Показать/скрыть оверлей.
    SetOverlay {
        visible: bool,
    },
    /// Показать/скрыть большой оверлей с функциями.
    SetBigOverlay {
        visible: bool,
    },
    /// Зарегистрировать перехват глобальных хоткеев.
    RegisterHotkeys,

    /// Перезапустить агент (после смены языка или настроек автозапуска).
    RestartAgent,
    /// Проверить обновление самой программы.
    CheckAppUpdate,
    /// Скачать найденное обновление программы.
    DownloadAppUpdate,
    /// Установить скачанное обновление и перезапустить программу.
    InstallAppUpdate,
    /// Завершить работу агента.
    Quit,
}

/// Запрос на частичное обновление конфига.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    pub general: Option<PartialGeneral>,
    pub driver: Option<PartialDriver>,
    pub update: Option<PartialUpdate>,
    pub replay: Option<PartialReplay>,
    pub capture: Option<PartialCapture>,
    pub overlay: Option<PartialOverlay>,
    pub hotkeys: Option<PartialHotkeys>,
    pub color: Option<PartialColor>,
    pub games: Option<Vec<StrictGameProfile>>,
}

const COLOR_PROFILE_PATCH_FIELDS: &[&str] = &[
    "name",
    "brightness",
    "contrast",
    "saturation",
    "gamma",
    "temperature",
    "filter",
];
const GAME_PROFILE_PATCH_FIELDS: &[&str] = &[
    "title",
    "fps",
    "bitrate_kbps",
    "stretch",
    "filter",
    "capture",
    "overlay",
];

fn strict_object<'de, D>(
    deserializer: D,
    allowed: &'static [&'static str],
) -> Result<serde_json::Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    let object = value
        .as_object()
        .ok_or_else(|| D::Error::custom("ожидался объект"))?;
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(D::Error::unknown_field(key, allowed));
        }
    }
    Ok(value)
}

macro_rules! strict_patch_type {
    ($name:ident, $target:ty, $fields:ident) => {
        #[derive(Debug, Clone, Serialize)]
        #[serde(transparent)]
        pub struct $name(pub $target);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                use serde::de::Error as _;
                let value = strict_object(deserializer, $fields)?;
                let inner = <$target>::deserialize(value).map_err(D::Error::custom)?;
                Ok(Self(inner))
            }
        }

        impl std::ops::Deref for $name {
            type Target = $target;
            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl std::ops::DerefMut for $name {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.0
            }
        }
    };
}

strict_patch_type!(
    StrictColorProfile,
    crate::config::ColorProfile,
    COLOR_PROFILE_PATCH_FIELDS
);
strict_patch_type!(
    StrictGameProfile,
    crate::config::GameProfile,
    GAME_PROFILE_PATCH_FIELDS
);

/// Все структуры `Partial*` — те же поля, но `Option`, чтобы можно было
// отличить «не менялось» от «сбросить в ноль».
macro_rules! partial {
    ($($name:ident { $($field:ident : $ty:ty),* $(,)? })*) => {
        $(
            #[derive(Debug, Clone, Default, Serialize, Deserialize)]
            #[serde(default, deny_unknown_fields)]
            pub struct $name {
                $(pub $field: Option<$ty>,)*
            }
        )*
    };
}

partial! {
    PartialGeneral {
        language: crate::config::Language,
        autostart: bool,
        start_minimized: bool,
        close_to_tray: bool,
        update_check_interval_hours: u32,
        notifications: bool,
        show_tray_icon: bool,
        open_ui_on_start: bool,
    }
    PartialDriver {
        channel: crate::config::DriverChannel,
        policy: crate::config::UpdatePolicy,
        clean_install: bool,
        suppress_reboot: bool,
        keep_downloads: bool,
        cleanup_after_install: bool,
        remove_components: Vec<String>,
        keep_components: Vec<String>,
        remove_files: Vec<String>,
        // Правки реестра по идентификатору: путь и значение берутся из
        // каталога, в конфиге хранится только выбор пользователя.
        registry_tweaks: Vec<crate::config::RegistryTweak>,
        apply_safe_preset: bool,
        optimize_after_download: bool,
    }
    PartialUpdate {
        enabled: bool,
        repo: String,
        include_prerelease: bool,
    }
    PartialReplay {
        enabled: bool,
        mode: crate::config::ReplayMode,
        buffer_seconds: u32,
        save_last_seconds: u32,
        overlay_clip_seconds: u32,
        fps: u32,
        bitrate_kbps: u32,
        memory_only: bool,
        max_memory_mb: u32,
        excluded_games: Vec<String>,
    }
    PartialCapture {
        source: crate::config::CaptureSource,
        monitor_index: u32,
        window_target: String,
        region: (i32, i32, u32, u32),
        fps: u32,
        target_width: u32,
        target_height: u32,
        bitrate_kbps: u32,
        bitrate_mode: crate::config::BitrateMode,
        codec: crate::config::VideoCodec,
        ten_bit: bool,
        full_color: bool,
        stretch_window: crate::config::StretchMode,
        stretch_screen: crate::config::StretchMode,
        keyframe_seconds: u32,
        cursor: bool,
        record_audio: bool,
        record_microphone: bool,
        audio_system_device: String,
        audio_microphone_device: String,
        mic_gain: f32,
        push_to_talk: bool,
        ptt_key: crate::config::Hotkey,
        idle_fps: u32,
        folder: String,
        max_folder_size_mb: u32,
        name_template: String,
        hook: crate::config::HookMode,
        hook_target: String,
    }
    PartialColor {
        enabled: bool,
        brightness: f32,
        contrast: f32,
        saturation: f32,
        gamma: f32,
        temperature: f32,
        filter: String,
        profiles: Vec<StrictColorProfile>,
    }
    PartialHotkeys {
        toggle_recording: crate::config::Hotkey,
        toggle_pause: crate::config::Hotkey,
        save_moment: crate::config::Hotkey,
        screenshot: crate::config::Hotkey,
        toggle_overlay: crate::config::Hotkey,
        open_ui: crate::config::Hotkey,
        toggle_filters: crate::config::Hotkey,
        toggle_metrics: crate::config::Hotkey,
        open_overlay: crate::config::Hotkey,
    }
    PartialCrosshair {
        enabled: bool,
        style: crate::config::CrosshairStyle,
        size: u32,
        thickness: u32,
        gap: u32,
        color: String,
        outline: bool,
        opacity: f32,
    }
    PartialOverlay {
        enabled: bool,
        show_fps: bool,
        show_frametime: bool,
        show_low: bool,
        show_gpu_temp: bool,
        show_vram: bool,
        show_gpu_clock: bool,
        show_mem_clock: bool,
        position: String,
        monitor: u32,
        scale: f32,
        opacity: f32,
        record_in_capture: bool,
        metrics: bool,
        hook_hud: bool,
        hook_filter: bool,
        dock: crate::config::OverlayDock,
        panel_recording: bool,
        panel_moments: bool,
        metrics_place: crate::config::MetricsPlace,
        metrics_background: bool,
        metrics_layout: crate::config::MetricsLayout,
        metrics_title: String,
        metrics_opacity: f32,
        metrics_scale: f32,
        show_gpu_usage: bool,
        show_gpu_power: bool,
        show_gpu_fan: bool,
        show_cpu_usage: bool,
        show_cpu_temp: bool,
        show_cpu_clock: bool,
        show_ram: bool,
        indicator: bool,
        indicator_corner: crate::config::Corner,
        crosshair: PartialCrosshair,
    }
}

/// Ответ агента на [`Request`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Error {
        message: String,
    },
    State(Box<State>),
    Config(Box<crate::config::Config>),
    /// Прогресс долгой операции (загрузка/установка драйвера).
    Progress(Box<Progress>),
    /// Список доступных версий драйверов.
    //
    /// Именованное поле, а не кортеж: `#[serde(tag)]` не умеет оборачивать
    // последовательности, `Drivers(Box<Vec<_>>)` не сериализуется вовсе.
    Drivers {
        drivers: Vec<DriverEntry>,
    },
    /// Показать или спрятать большой оверлей.
    ///
    /// Оверлей живёт в окне приложения, а не в агенте: так его можно
    /// нарисовать средствами интерфейса, а не голым GDI.
    Overlay {
        visible: bool,
    },
    /// Полный список компонентов пакета для выбранной версии.
    Components(Box<ComponentCatalog>),
    /// Каталог настроек модификации: реестр и режим установки.
    //
    /// Именованное поле по той же причине, что и у Drivers:
    // #[serde(tag)] не умеет оборачивать последовательности.
    Customizations {
        tweaks: Vec<TweakInfo>,
    },
    /// Настройки драйвера для выбранного профиля.
    Nvidia(Box<NvidiaView>),
    /// Найденные профили драйвера.
    NvidiaProfiles {
        profiles: Vec<NvidiaProfileEntry>,
    },
    /// JSON-снимок управляемых профилей DRS.
    DrsSnapshot {
        json: String,
    },
    /// Итог восстановления DRS-снимка.
    DrsRestored {
        profiles: usize,
        settings: usize,
        created_profiles: usize,
        deleted_profiles: usize,
    },
    /// Состояние приложений NVIDIA: установлены ли и можно ли их удалить.
    NvidiaApps {
        apps: Vec<NvidiaAppInfo>,
    },
    /// Установленные игры на этой машине.
    InstalledGames {
        games: Vec<GameInfo>,
    },
    /// Названия игр для выбора моментов.
    ReplayGames {
        games: Vec<String>,
    },
    /// Звуковые устройства для выбора в настройках записи.
    AudioDevices {
        system: Vec<AudioDevice>,
        microphone: Vec<AudioDevice>,
    },
    /// Уровни системного звука и микрофона.
    AudioLevels {
        levels: AudioLevels,
    },
    /// Уменьшенный PNG-кадр для предпросмотра.
    RecordingPreview {
        png_base64: String,
        width: u32,
        height: u32,
    },
    /// Текущее состояние клавиши push-to-talk.
    PttTest {
        binding: String,
        configured: bool,
        pressed: bool,
    },
    /// Подключённые мониторы с режимами и параметрами цвета.
    Displays {
        displays: Vec<DisplayInfo>,
    },
    /// Результат подтверждения изменения дисплея.
    DisplayConfirmation {
        /// Осталось ли изменение, ожидающее подтверждения или отката.
        pending: bool,
    },
    /// Мгновенный снимок телеметрии GPU.
    Telemetry(Box<GpuTelemetry>),
    /// Состояние обновления самой программы.
    AppUpdate(Box<AppUpdateState>),
    /// Файл записан или сохранён.
    Saved {
        path: String,
        kind: SavedKind,
    },
    /// Файлы в папке записей, новые сверху.
    Captures {
        captures: Vec<CaptureEntry>,
    },
    /// Итог обрезки: новый файл и фактические границы по ключевым кадрам.
    CaptureTrimmed {
        path: String,
        actual_start_seconds: f64,
        actual_end_seconds: f64,
    },
    /// Текстовый отчёт диагностики: его можно скопировать и показать.
    Diagnostics {
        report: String,
    },
}

/// Что лежит в файле записи.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    /// Снимок экрана: PNG или JPG.
    Image,
    /// Запись или момент: MP4.
    Video,
}

/// Файл в папке записей.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureEntry {
    /// Имя файла без пути: по нему файл открывается и удаляется.
    pub name: String,
    pub kind: CaptureKind,
    /// Размер в байтах.
    pub size: u64,
    /// Время изменения, секунды от начала эпохи.
    pub modified: u64,
}

/// Сведения о релизе программы на GitHub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// Версия без ведущей `v`, например `0.2.0`.
    pub version: String,
    pub title: String,
    /// Текст релиза в Markdown.
    pub notes: String,
    pub published_at: String,
    /// Имя скачиваемого файла.
    pub asset_name: String,
    /// Размер файла в байтах.
    pub asset_size: u64,
    /// SHA-256 из GitHub digest, если релиз его публикует.
    pub asset_sha256: Option<String>,
    pub download_url: String,
    /// Страница релиза в браузере.
    pub page_url: String,
    pub prerelease: bool,
}

/// Состояние обновления самой программы.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppUpdateState {
    pub current_version: String,
    /// Найденный релиз, если он новее текущей версии.
    pub latest: Option<ReleaseInfo>,
    /// Проверка уже выполнялась.
    pub checked: bool,
    /// Релиз скачан и готов к установке.
    pub downloaded: bool,
    /// Идёт проверка или скачивание.
    pub busy: bool,
    /// Последняя ошибка: не удалось проверить или скачать.
    pub error: Option<String>,
}

impl AppUpdateState {
    /// Исходное состояние: ещё ничего не проверяли.
    pub fn new(current_version: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            latest: None,
            checked: false,
            downloaded: false,
            busy: false,
            error: None,
        }
    }
}

/// Что именно было сохранено.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedKind {
    Video,
    Screenshot,
    Moment,
}

/// Полное состояние агента — UI запрашивает его при открытии окна.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: String,
    pub config: crate::config::Config,
    pub gpu: Vec<GpuInfo>,
    /// Установленная версия драйвера.
    pub installed_driver: Option<InstalledDriver>,
    pub recording: bool,
    /// Запись идёт, но стоит на паузе.
    pub recording_paused: bool,
    /// Сколько секунд идёт текущая запись. Ноль, если записи нет.
    ///
    /// Время паузы не считается: пользователю важно, сколько материала
    /// уже записано, а не сколько прошло по часам.
    pub recording_seconds: u64,
    /// Имя файла текущей записи. Пусто, если записи нет.
    pub recording_file: String,
    pub replay_enabled: bool,
    /// Сколько секунд реально лежит в буфере моментов.
    pub replay_seconds_available: f32,
    pub overlay_visible: bool,
    /// Показан ли большой оверлей.
    pub big_overlay: bool,
    /// Живые показатели видеокарты.
    pub telemetry: Option<GpuTelemetry>,
    /// Кадры игры: 1% low и интервалы для графика.
    #[serde(default)]
    pub frame_stats: Option<FrameStats>,
    /// Уровни системного звука и микрофона.
    #[serde(default)]
    pub audio_levels: AudioLevels,
    /// Ход текущей операции: что скачано и сколько осталось.
    pub progress: Option<Progress>,
    /// Рекомендации по записи: считаются под конкретную систему.
    pub advice: Option<crate::advice::Advice>,
    /// Папка, куда складываются записи.
    pub captures_dir: String,
    /// Версии драйверов, установщики которых уже скачаны.
    pub downloaded: Vec<String>,
    /// Версии, чей установщик уже распакован и очищен от лишнего.
    pub optimized: Vec<String>,
    /// Заголовок окна, которое сейчас на экране.
    ///
    /// Нужен, чтобы добавить профиль для игры, не выписывая её название
    /// вручную.
    pub foreground_title: Option<String>,
    pub agent_version: String,
    /// Мониторы системы: из них выбирают, где показывать оверлей.
    pub monitors: Vec<MonitorInfo>,
    /// Состояние глобальных сочетаний: заняты ли они и нет ли совпадений.
    #[serde(default)]
    pub hotkeys: Vec<crate::hotkey::HotkeyStatus>,
    /// Состояние обновления самой программы.
    pub app_update: AppUpdateState,
    /// Запущенный античит, если его удалось опознать.
    ///
    /// Это подсказка, а не приговор: список античитов неполон, а
    /// неизвестные игры предупреждаются отдельно.
    #[serde(default)]
    pub anticheat: Option<String>,
    /// Найден ли kv-hook.dll рядом с агентом.
    #[serde(default)]
    pub hook_ready: bool,
    /// Занимает ли игра весь экран прямо сейчас.
    #[serde(default)]
    pub exclusive_fullscreen: bool,
}

/// Монитор, на котором можно показать оверлей.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    /// Номер из общего списка мониторов.
    pub index: u32,
    /// Имя, понятное человеку.
    pub name: String,
    pub width: i32,
    pub height: i32,
    /// Является ли основным.
    pub primary: bool,
}

/// Описание видеокарты.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
    pub vendor: String,
    /// PCI bus id.
    pub bus_id: String,
    pub vram_mb: u32,
    pub driver_version: String,
    pub is_integrated: bool,
}

/// Установленная версия драйвера.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledDriver {
    pub version: String,
    pub branch: String,
    pub release_date: String,
    pub inf_name: String,
}

/// Ссылка на конкретную версию драйвера в каталоге NVIDIA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverRef {
    pub version: String,
    /// Идентификатор из ответа AjaxDriverService (`ID`).
    pub catalog_id: Option<String>,
    /// Канал, из которого взята версия.
    pub channel: crate::config::DriverChannel,
}

/// Одна строка в списке доступных драйверов.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverEntry {
    pub version: String,
    pub release_date: String,
    pub download_url: String,
    pub size_mb: f32,
    pub channel: crate::config::DriverChannel,
    pub is_beta: bool,
    pub is_whql: bool,
    pub is_installed: bool,
    /// `true`, если версия новее установленной.
    pub is_newer: bool,
    pub release_notes_url: Option<String>,
}

/// Профиль компонентов для установки.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComponentProfile {
    /// Идентификаторы компонентов, которые нужно удалить.
    pub remove: Vec<String>,
    /// Идентификаторы, которые нужно оставить в любом случае.
    pub keep: Vec<String>,
    /// Дополнительные пути внутри пакета для удаления.
    pub remove_files: Vec<String>,
    // Применить «безопасный набор» (вырезать телеметрию).
    pub safe_preset: bool,
}

/// Каталог компонентов, разобранный из `setup.cfg` пакета.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComponentCatalog {
    pub package_version: String,
    pub components: Vec<ComponentInfo>,
    /// Итоговый размер пакета до и после модификации, в байтах.
    pub size_before: u64,
    pub size_after_estimate: u64,
}

/// Насколько безопасно отключать конкретную настройку.
//
/// Живёт в общем коде, потому что и движок модификации, и интерфейс должны
// трактовать уровень одинаково.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Danger {
    /// Отключение ни на что не влияет.
    Safe,
    /// Есть побочный эффект: часть програмт или функций перестанет работать.
    Caution,
    /// Может сломать драйвер или систему.
    Dangerous,
    /// Отключить нельзя — это ядро.
    Forbidden,
}

impl Danger {
    /// Можно ли вообще снимать галочку.
    pub fn is_optional(self) -> bool {
        self != Danger::Forbidden
    }

    /// Короткая пометка для интерфейса.
    pub fn label(self) -> &'static str {
        match self {
            Danger::Safe => "safe",
            Danger::Caution => "caution",
            Danger::Dangerous => "dangerous",
            Danger::Forbidden => "required",
        }
    }
}

/// Что настройка делает с пакетом.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    /// Компонент `setup.cfg`.
    Component,
    /// Значение в реестре Windows.
    Registry,
    /// Режим установки.
    InstallMode,
    /// Правка самого манифеста `setup.cfg`.
    ///
    /// Отдельный вид нужен для правок, которые не удаляют компонент, а
    /// меняют сам манифест: например, вырезают из него файл согласия на
    /// телеметрию установщика.
    Manifest,
}

/// Описание одного компонента пакета драйвера.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentInfo {
    /// Идентификатор в `setup.cfg`, например `NV_Telemetry`.
    pub id: String,
    pub display_name: String,
    /// Описание из манифеста.
    pub description: String,
    /// Размер в байтах.
    pub size: u64,
    /// Обязательный компонент — его нельзя удалить.
    pub required: bool,
    /// Удалён по умолчанию в «безопасном наборе».
    pub removed_by_safe_preset: bool,
    /// Удалён по текущим настройкам пользователя.
    pub removed: bool,
    /// Каталоги компонента уже вырезаны из распакованного пакета.
    ///
    /// Пакет мог быть оптимизирован сразу после скачивания: тогда в текущем
    /// `setup.cfg` компонента нет, а его размер известен только по
    /// сохранённым замерам.
    pub already_removed: bool,
    /// Группа: `driver`, `telemetry`, `experience`, `audio`, `usb-c`, `physx`.
    pub group: String,
    /// Насколько безопасно его убирать.
    pub danger: Danger,
}

/// Описание одной настройки из раздела NVCleanstall.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TweakInfo {
    pub id: String,
    /// `component`, `registry` или `install-mode`.
    pub target: Target,
    pub danger: Danger,
    pub default_on: bool,
    /// Включена ли текущими настройками пользователя.
    pub enabled: bool,
    /// Что изменяется: имя компонента, путь в реестре, ключ настройки.
    pub subject: String,
    pub value_name: Option<String>,
    pub value_type: Option<String>,
    pub value_data: Option<String>,
}

/// Настройки драйвера для одного профиля.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvidiaView {
    /// Имя профиля; `None` — общие настройки системы.
    pub profile: Option<String>,
    /// Исполняемые файлы, привязанные к профилю.
    pub apps: Vec<String>,
    pub settings: Vec<NvidiaSetting>,
}

/// Одна настройка драйвера в интерфейсе.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvidiaSetting {
    /// Стабильный ключ: по нему интерфейс находит подпись и варианты.
    pub key: String,
    /// Название на языке драйвера.
    pub name: String,
    /// Категория настройки: sync, aa, texture и так далее.
    pub group: String,
    /// Идентификатор настройки в базе драйвера.
    pub id: u32,
    /// Текущее значение профиля; `None` — действует значение драйвера.
    pub value: Option<u32>,
    /// Значение драйвера по умолчанию: показывается, пока профиль ничего
    /// не задаёт. Может отсутствовать, если драйвер его не сообщает.
    pub default_value: Option<u32>,
    /// Варианты для списка. Пусто — значение вводится числом.
    pub options: Vec<NvidiaOption>,
    /// Границы числового значения.
    pub min: u32,
    pub max: u32,
    /// Пояснение для известных настроек.
    pub description: Option<String>,
}

/// Вариант значения настройки.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvidiaOption {
    pub key: String,
    /// Подпись варианта из метаданных драйвера.
    pub label: String,
    pub value: u32,
}

/// Профиль драйвера в результатах поиска.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvidiaProfileEntry {
    pub name: String,
    /// Сколько приложений привязано к профилю.
    pub apps: u32,
}

/// Установленное приложение NVIDIA, которое заменяет Kvant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvidiaAppInfo {
    /// `nvidia-app` или `geforce-experience`.
    pub id: String,
    /// Название для интерфейса.
    pub title: String,
    pub installed: bool,
    pub version: Option<String>,
    pub location: Option<String>,
    /// Есть ли официальный деинсталлятор.
    pub can_uninstall: bool,
}

/// Как Windows выбирает видеокарту для приложения.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuPreference {
    #[default]
    Auto,
    PowerSaving,
    HighPerformance,
}

/// Проверенные наборы DWORD-настроек драйвера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NvidiaPreset {
    DlssQuality,
    DlssPerformance,
    GsyncOn,
    GsyncOff,
    RtxHdrOn,
    RtxHdrOff,
}

/// Установленная игра, найденная в одном из лаунчеров.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInfo {
    pub title: String,
    /// Имя исполняемого файла без пути: по нему драйвер узнаёт игру.
    pub exe: String,
    /// Каталог установки.
    pub path: String,
    /// Полный путь к выбранному exe для per-app GPU preference.
    #[serde(default)]
    pub executable_path: String,
    /// Текущий выбор видеокарты Windows.
    #[serde(default)]
    pub gpu_preference: GpuPreference,
    /// Откуда игра: Steam, Epic Games, GOG.
    pub source: String,
    /// Имя профиля драйвера, если он уже есть.
    #[serde(default)]
    pub profile: Option<String>,
    /// Удалось ли проверить профиль: без NVAPI поля профиля неизвестны.
    #[serde(default)]
    pub profile_known: bool,
}

/// Подключённый монитор.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Имя устройства Windows, например `DISPLAY1`.
    pub device: String,
    /// Видеоадаптер, к которому подключён монитор.
    pub adapter: String,
    /// Название монитора, если Windows его сообщает.
    pub monitor: String,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
    pub bits: u32,
    /// Ориентация: 0 — обычная, 1 — 90°, 2 — 180°, 3 — 270°.
    pub orientation: u32,
    /// Параметры цвета NVIDIA; `None`, если монитор подключён не к NVIDIA
    /// или драйвер их не сообщает.
    pub color: Option<DisplayColorInfo>,
    pub hdr_supported: bool,
    pub hdr_enabled: bool,
    /// Текущее масштабирование вывода: 0 — неизвестно, 1 — без масштаба,
    /// 2 — по центру, 3 — растянуть, 4 — сохранить пропорции.
    pub scaling: u32,
    /// Доступные разрешения и частоты.
    pub modes: Vec<DisplayModeInfo>,
}

/// Режим монитора.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModeInfo {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
    pub bits: u32,
}

/// Глубина, формат и диапазон вывода цвета.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayColorInfo {
    /// Бит на канал: 8, 10 или 12.
    pub depth: u32,
    /// 0 — RGB, 1 — YCbCr 4:2:2, 2 — YCbCr 4:4:4, 3 — YCbCr 4:2:0.
    pub format: u32,
    /// 0 — полный, 1 — ограниченный.
    pub range: u32,
}

/// Ход долгой операции.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// Человекочитаемое имя операции.
    pub operation: String,
    /// `0.0..=1.0`.
    pub fraction: f32,
    /// Сообщение для пользователя.
    pub message: String,
    /// Скачано байт / всего байт, если применимо.
    pub bytes: Option<(u64, u64)>,
    #[serde(default)]
    pub cancellable: bool,
    pub finished: bool,
    pub success: bool,
}

/// Мгновенная телеметрия GPU — агент шлёт это в UI и в оверлей.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuTelemetry {
    pub index: u32,
    pub name: String,
    pub fps: f32,
    pub frame_time_ms: f32,
    pub gpu_utilization: u32,
    pub gpu_clock_mhz: u32,
    pub memory_clock_mhz: u32,
    pub memory_used_mb: u32,
    pub memory_total_mb: u32,
    pub temperature_c: u32,
    pub power_draw_w: f32,
    pub power_limit_w: f32,
    pub fan_speed_percent: u32,
}

/// Показатели кадров игры по реальным интервалам Present.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrameStats {
    /// Средний FPS самых медленных 1% кадров; 0 — данных нет.
    pub low_fps: f32,
    /// Последние интервалы кадров в мс, от старых к новым.
    pub frame_times_ms: Vec<f32>,
}

/// Звуковое устройство для выбора в настройках.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioDevice {
    /// Идентификатор WASAPI: по нему устройство открывается при записи.
    pub id: String,
    /// Понятное имя устройства для списка.
    pub name: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioLevels {
    pub system: f32,
    pub microphone: f32,
    pub ptt_pressed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn вложенные_patch_объекты_отвергают_опечатки() {
        assert!(serde_json::from_str::<ConfigPatch>(r#"{"unknown":{}}"#).is_err());
        assert!(serde_json::from_str::<ConfigPatch>(
            r#"{"overlay":{"crosshair":{"opactiy":0.5}}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ConfigPatch>(
            r#"{"color":{"profiles":[{"name":"x","brigthness":0.2}]}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ConfigPatch>(
            r#"{"games":[{"title":"Doom","fps":60,"bitrate_kbps":16000,"stretch":"off","filter":"none","unknown":1}]}"#
        )
        .is_err());
    }

    #[test]
    fn запрос_сериализуется_с_тегом() {
        let json = serde_json::to_string(&Request::GetState).unwrap();
        assert_eq!(json, r#"{"t":"get_state"}"#);
    }

    #[test]
    fn запросы_предпросмотра_и_ptt_сериализуются() {
        assert_eq!(
            serde_json::to_string(&Request::RecordingPreview).unwrap(),
            r#"{"t":"recording_preview"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::TestPushToTalk).unwrap(),
            r#"{"t":"test_push_to_talk"}"#
        );
    }

    #[test]
    fn запросы_галереи_называются_как_в_окне() {
        // Окно собирает запросы строками: расхождение имён сломало бы
        // галерею молча, без ошибки разбора.
        assert_eq!(
            serde_json::to_string(&Request::ListCaptures).unwrap(),
            r#"{"t":"list_captures"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::OpenCapture {
                name: "снимок.png".into()
            })
            .unwrap(),
            r#"{"t":"open_capture","name":"снимок.png"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::DeleteCapture {
                name: "снимок.png".into()
            })
            .unwrap(),
            r#"{"t":"delete_capture","name":"снимок.png"}"#
        );
    }

    #[test]
    fn корневой_patch_отвергает_неизвестные_поля() {
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"replay":{"buffer_seconds":300}}"#).unwrap();
        assert_eq!(patch.replay.unwrap().buffer_seconds, Some(300));
        assert!(serde_json::from_str::<ConfigPatch>(r#"{"unknown":1}"#).is_err());
    }

    #[test]
    fn crosshair_patch_сохраняет_отсутствующие_поля() {
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"overlay":{"crosshair":{"size":20}}}"#).unwrap();
        let crosshair = patch.overlay.unwrap().crosshair.unwrap();
        assert_eq!(crosshair.size, Some(20));
        assert_eq!(crosshair.thickness, None);
        assert_eq!(crosshair.color, None);
    }

    #[test]
    fn partial_general_отвергает_неизвестное_поле() {
        let err = serde_json::from_str::<ConfigPatch>(r#"{"general":{"field_from_future":true}}"#)
            .unwrap_err();
        assert!(err.to_string().contains("field_from_future"));
    }

    #[test]
    fn partial_general_принимает_настройки_трея_и_запуска() {
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"general":{"show_tray_icon":false,"open_ui_on_start":true}}"#)
                .unwrap();
        let general = patch.general.unwrap();
        assert_eq!(general.show_tray_icon, Some(false));
        assert_eq!(general.open_ui_on_start, Some(true));
    }

    #[test]
    fn gpu_preference_сериализуется_стабильно() {
        assert_eq!(
            serde_json::to_string(&GpuPreference::Auto).unwrap(),
            r#""auto""#
        );
        assert_eq!(
            serde_json::from_str::<GpuPreference>(r#""high_performance""#).unwrap(),
            GpuPreference::HighPerformance
        );
    }

    #[test]
    fn nvidia_preset_сериализуется_стабильно() {
        assert_eq!(
            serde_json::to_string(&NvidiaPreset::DlssQuality).unwrap(),
            r#""dlss_quality""#
        );
        assert_eq!(
            serde_json::from_str::<NvidiaPreset>(r#""rtx_hdr_on""#).unwrap(),
            NvidiaPreset::RtxHdrOn
        );
    }

    #[test]
    fn каждый_вариант_ответа_сериализуется() {
        // Регрессия: `Drivers(Box<Vec<_>>)` нельзя было сериализовать внутри
        // тега `t` — serde отказывается оборачивать последовательности.
        // Агент при этом молча рвал соединение, и UI получал «нет ответа».
        let responses = [
            Response::Ok,
            Response::Error {
                message: "ошибка".into(),
            },
            Response::Config(Box::default()),
            Response::Progress(Box::new(Progress {
                operation: "Скачивание".into(),
                fraction: 0.5,
                message: "половина".into(),
                bytes: Some((1, 2)),
                cancellable: true,
                finished: false,
                success: false,
            })),
            Response::Drivers {
                drivers: vec![sample_driver()],
            },
            Response::Drivers {
                drivers: Vec::new(),
            },
            Response::Overlay { visible: true },
            Response::Components(Box::default()),
            Response::Telemetry(Box::default()),
            Response::Saved {
                path: "C:\\video.mp4".into(),
                kind: SavedKind::Video,
            },
            Response::Captures {
                captures: vec![CaptureEntry {
                    name: "Kvant-screenshot-2026-11-05 21-12-00.png".into(),
                    kind: CaptureKind::Image,
                    size: 1024,
                    modified: 1_760_000_000,
                }],
            },
            Response::Diagnostics {
                report: "Kvant 0.1.0".into(),
            },
            Response::Nvidia(Box::new(NvidiaView {
                profile: Some("Dota 2".into()),
                apps: vec!["dota2.exe".into()],
                settings: vec![NvidiaSetting {
                    key: "vsync".into(),
                    name: "Vertical Sync".into(),
                    group: "sync".into(),
                    id: 0x00a8_79cf,
                    value: None,
                    default_value: Some(1),
                    options: vec![NvidiaOption {
                        key: "off".into(),
                        label: "Force off".into(),
                        value: 1,
                    }],
                    min: 0,
                    max: 0,
                    description: None,
                }],
            })),
            Response::NvidiaProfiles {
                profiles: vec![sample_profile()],
            },
            Response::DrsSnapshot {
                json: "{}".to_string(),
            },
            Response::DrsRestored {
                profiles: 1,
                settings: 2,
                created_profiles: 3,
                deleted_profiles: 4,
            },
            Response::NvidiaApps {
                apps: vec![NvidiaAppInfo {
                    id: "nvidia-app".into(),
                    title: "NVIDIA App".into(),
                    installed: true,
                    version: Some("11.0".into()),
                    location: Some("C:\\Program Files\\NVIDIA Corporation\\NVIDIA App".into()),
                    can_uninstall: true,
                }],
            },
            Response::ReplayGames {
                games: vec!["Dota 2".into()],
            },
            Response::InstalledGames {
                games: vec![GameInfo {
                    title: "Dota 2".into(),
                    exe: "dota2.exe".into(),
                    path: "D:\\Steam\\steamapps\\common\\dota 2 beta".into(),
                    executable_path: "D:\\Steam\\steamapps\\common\\dota 2 beta\\game\\bin\\win64\\dota2.exe".into(),
                    gpu_preference: GpuPreference::Auto,
                    source: "Steam".into(),
                    profile: Some("Dota 2".into()),
                    profile_known: true,
                }],
            },
            Response::Displays {
                displays: vec![DisplayInfo {
                    device: r"\.\DISPLAY1".into(),
                    adapter: "NVIDIA GeForce RTX 4050".into(),
                    monitor: "Generic PnP Monitor".into(),
                    primary: true,
                    width: 1920,
                    height: 1080,
                    refresh: 165,
                    bits: 32,
                    orientation: 0,
                    color: Some(DisplayColorInfo {
                        depth: 8,
                        format: 0,
                        range: 0,
                    }),
                    hdr_supported: false,
                    hdr_enabled: false,
                    scaling: 1,
                    modes: vec![DisplayModeInfo {
                        width: 1920,
                        height: 1080,
                        refresh: 165,
                        bits: 32,
                    }],
                }],
            },
            Response::DisplayConfirmation { pending: false },
            Response::AppUpdate(Box::new(AppUpdateState::new("0.1.0"))),
        ];

        for response in responses {
            let text = serde_json::to_string(&response)
                .unwrap_or_else(|e| panic!("вариант не сериализуется: {e}"));
            assert!(text.contains("\"t\""), "нет тега типа: {text}");
            assert!(
                serde_json::from_str::<Response>(&text).is_ok(),
                "не разбирается обратно: {text}"
            );
        }
    }

    fn sample_profile() -> NvidiaProfileEntry {
        NvidiaProfileEntry {
            name: "Dota 2".into(),
            apps: 1,
        }
    }

    fn sample_driver() -> DriverEntry {
        DriverEntry {
            version: "581.42".into(),
            release_date: String::new(),
            download_url: "https://example/driver.exe".into(),
            size_mb: 855.0,
            channel: crate::config::DriverChannel::GameReady,
            is_beta: false,
            is_whql: true,
            is_installed: false,
            is_newer: true,
            release_notes_url: None,
        }
    }

    #[test]
    fn драйвер_сравнивается_по_версии() {
        let a = DriverRef {
            version: "566.36".into(),
            catalog_id: None,
            channel: crate::config::DriverChannel::GameReady,
        };
        let b = a.clone();
        assert_eq!(a, b);
    }
}
