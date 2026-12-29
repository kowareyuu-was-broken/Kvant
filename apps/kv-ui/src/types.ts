/**
 * Типы, повторяющие контракт из `kv-core/src/ipc.rs`.
 *
 * Дублирование неизбежно: окно и агент собираются отдельно и не зависят друг
 * от друга на этапе сборки. Расхождение ловится тестами в `src-tauri`.
 */

export type Language = "system" | "ru" | "en";
export type DriverChannel = "game-ready" | "studio" | "beta" | "both";
export type UpdatePolicy = "notify" | "download" | "auto-install";
export type CaptureSource = "desktop" | "monitor" | "window" | "region";

/**
 * Захват эксклюзивного полного экрана через DLL внутри игры.
 *
 * `auto` — только когда игра занимает весь экран; `always` — для любой
 * найденной игры.
 */
export type HookMode = "off" | "auto" | "always";

/**
 * Как распределять биты между кадрами.
 *
 * `quality` — кодировщик сам решает, сколько бит отдать кадру: качество
 * ровное, размер файла гуляет. `size` — каждому кадру одинаковый бюджет:
 * размер известен заранее, но в сложных сценах картинка мылится.
 */
export type BitrateMode = "quality" | "size";
export type VideoCodec = "h264" | "hevc" | "av1";

/** Насколько безопасно отключать настройку. */
export type Danger = "safe" | "caution" | "dangerous" | "required";

/** Что настройка делает с пакетом. */
export type Target = "component" | "registry" | "install-mode" | "manifest";

export interface GeneralConfig {
  language: Language;
  autostart: boolean;
  start_minimized: boolean;
  close_to_tray: boolean;
  update_check_interval_hours: number;
  notifications: boolean;
  show_tray_icon: boolean;
  open_ui_on_start: boolean;
}

/** Правка реестра: хранится только идентификатор. */
export interface RegistryTweak {
  id: string;
  enabled: boolean;
}

export interface DriverConfig {
  channel: DriverChannel;
  policy: UpdatePolicy;
  clean_install: boolean;
  suppress_reboot: boolean;
  keep_downloads: boolean;
  cleanup_after_install: boolean;
  remove_components: string[];
  keep_components: string[];
  remove_files: string[];
  registry_tweaks: RegistryTweak[];
  apply_safe_preset: boolean;
  /** Оптимизировать драйвер сразу после скачивания. */
  optimize_after_download: boolean;
}

/** Обновление самой программы из GitHub Releases. */
export interface AppUpdateConfig {
  enabled: boolean;
  /** Репозиторий в виде `владелец/имя`. */
  repo: string;
  include_prerelease: boolean;
}

export interface CaptureConfig {
  source: CaptureSource;  monitor_index: number;
  window_target: string;
  region: [number, number, number, number];
  fps: number;
  target_width: number;
  target_height: number;
  bitrate_kbps: number;
  bitrate_mode: BitrateMode;
  /** Видеокодек записи. */
  codec: VideoCodec;
  /** 10-битный HEVC/AV1; H.264 всегда 8-битный. */
  ten_bit: boolean;
  /** Полная цветность (4:4:4). */
  full_color: boolean;
  /** Растягивать окно игры под широкий экран. */
  stretch_window: StretchMode;
  /** Растягивать весь экран. */
  stretch_screen: StretchMode;
  /** Ключевой кадр раз в сколько секунд. */
  keyframe_seconds: number;
  /** Рисовать курсор мыши в записи. */
  cursor: boolean;
  record_audio: boolean;
  record_microphone: boolean;
  /** Устройство системного звука: идентификатор WASAPI, пусто — по умолчанию. */
  audio_system_device: string;
  /** Устройство микрофона: идентификатор WASAPI, пусто — по умолчанию. */
  audio_microphone_device: string;
  /** Усиление микрофона: 1.0 — без изменений. */
  mic_gain: number;
  /** Писать микрофон только пока зажата клавиша. */
  push_to_talk: boolean;
  /** Клавиша push-to-talk: сочетание вида `V`. */
  ptt_key: Hotkey;
  idle_fps: number;
  /** Папка для записей: пусто — папка программы. */
  folder: string;
  /** Максимальный размер файлов, созданных Kvant, в МБ; 0 — без лимита. */
  max_folder_size_mb: number;
  /** Шаблон имени файла записи. */
  name_template: string;
  /** Захват эксклюзивного полного экрана через DLL. */
  hook: HookMode;
  /** Игра для DLL-режима: заголовок окна или имя exe. */
  hook_target: string;
}

/** Когда включать буфер моментов. */
export type ReplayMode = "manual" | "games" | "always";

export interface ReplayConfig {
  /** Буфер запущен вручную; действует только в режиме `manual`. */
  enabled: boolean;
  mode: ReplayMode;
  buffer_seconds: number;
  save_last_seconds: number;
  /** Длительность клипа по кнопке большого оверлея. */
  overlay_clip_seconds: number;
  fps: number;
  bitrate_kbps: number;
  memory_only: boolean;
  max_memory_mb: number;
  /** Игры, в которых моменты не включаются в режиме «только в играх». */
  excluded_games: string[];
  capture: CaptureConfig;
}

export type OverlayDock = "left" | "right" | "top" | "bottom" | "manual";
export type MetricsPlace = "top-left" | "top-right" | "bottom-left" | "bottom-right" | "manual";
export type MetricsLayout = "column" | "row";
export type CrosshairStyle = "cross" | "dot" | "circle" | "cross-dot";

export interface CrosshairConfig {
  enabled: boolean;
  style: CrosshairStyle;
  size: number;
  thickness: number;
  gap: number;
  color: string;
  outline: boolean;
  opacity: number;
}

export interface OverlayConfig {
  enabled: boolean;
  show_fps: boolean;
  show_frametime: boolean;
  show_low: boolean;
  show_gpu_temp: boolean;
  show_vram: boolean;
  show_gpu_clock: boolean;
  show_mem_clock: boolean;
  position: string;
  /** Монитор, на котором показывается оверлей. */
  monitor: number;
  /** Последнее положение панели; null — ещё не перетаскивали. */
  panel_position: [number, number] | null;
  scale: number;
  opacity: number;
  /** Попадает ли оверлей в запись экрана. */
  record_in_capture: boolean;
  /** Показывать ли окно счётчиков. */
  metrics: boolean;
  /** Рисовать показатели внутри игры через DLL. */
  hook_hud: boolean;
  /** Править цвет самой игры через DLL (живой фильтр). */
  hook_filter: boolean;
  dock: OverlayDock;
  panel_recording: boolean;
  panel_moments: boolean;
  metrics_place: MetricsPlace;
  metrics_position: [number, number] | null;
  metrics_background: boolean;
  metrics_layout: MetricsLayout;
  metrics_title: string;
  metrics_opacity: number;
  metrics_scale: number;
  show_gpu_usage: boolean;
  show_gpu_power: boolean;
  show_gpu_fan: boolean;
  show_cpu_usage: boolean;
  show_cpu_temp: boolean;
  show_cpu_clock: boolean;
  show_ram: boolean;
  /** Показывать ли индикатор записи. */
  indicator: boolean;
  /** Угол индикатора записи. */
  indicator_corner: "top-left" | "top-right" | "bottom-left" | "bottom-right";
  crosshair: CrosshairConfig;
}

export interface Progress {
  operation: string;
  fraction: number;
  message: string;
  bytes: [number, number] | null;
  cancellable?: boolean;
  finished: boolean;
  success: boolean;
}

export interface GameCaptureOverrides {
  source?: CaptureSource;
  monitor_index?: number;
  window_target?: string;
  stretch_window?: StretchMode;
  record_audio?: boolean;
  record_microphone?: boolean;
  audio_system_device?: string;
  audio_microphone_device?: string;
  mic_gain?: number;
  push_to_talk?: boolean;
}

export interface GameOverlayOverrides {
  enabled?: boolean;
  monitor?: number;
  indicator?: boolean;
  indicator_corner?: OverlayConfig["indicator_corner"];
  scale?: number;
  opacity?: number;
  record_in_capture?: boolean;
  metrics?: boolean;
  hook_hud?: boolean;
  crosshair?: CrosshairConfig;
}

export interface GameProfile {
  title: string;
  fps: number;
  bitrate_kbps: number;
  stretch: StretchMode;
  filter: string;
  capture: GameCaptureOverrides;
  overlay: GameOverlayOverrides;
}

export interface ColorProfile {
  name: string;
  brightness: number;
  contrast: number;
  saturation: number;
  gamma: number;
  temperature: number;
  filter: string;
}

export interface ColorConfig {
  enabled: boolean;
  brightness: number;
  contrast: number;
  saturation: number;
  gamma: number;
  temperature: number;
  filter: string;
  profiles: ColorProfile[];
}

export interface Hotkey {
  binding: string;
}

/** Что вышло при попытке занять сочетание. */
export type HotkeyState = "registered" | "off" | "invalid" | "duplicate" | "occupied";

/** Итог проверки одного сочетания. */
export interface HotkeyStatus {
  /** Поле настройки: `toggle_recording`, `save_moment` и т.п. */
  field: string;
  /** Сочетание так, как его поняла программа. */
  binding: string;
  state: HotkeyState;
  /** Поля, с которыми сочетание совпало. */
  conflicts: string[];
  /** Пояснение: ошибка разбора или причина отказа. */
  detail: string | null;
}

/** Как растягивать кадр под широкий экран. */
export type StretchMode = "off" | "wide" | "bars";

export interface HotkeysConfig {
  toggle_recording: Hotkey;
  toggle_pause: Hotkey;
  save_moment: Hotkey;
  screenshot: Hotkey;
  toggle_overlay: Hotkey;
  open_ui: Hotkey;
  toggle_filters: Hotkey;
  open_overlay: Hotkey;
  toggle_metrics: Hotkey;
}

export interface Config {
  schema_version: number;
  general: GeneralConfig;
  driver: DriverConfig;
  update: AppUpdateConfig;
  capture: CaptureConfig;
  replay: ReplayConfig;
  overlay: OverlayConfig;
  hotkeys: HotkeysConfig;
  color: ColorConfig;
  /** Профили игр. */
  games: GameProfile[];
}

export interface InstalledDriver {
  version: string;
  branch: string;
  release_date: string;
  inf_name: string;
}

export interface GpuInfo {
  index: number;
  name: string;
  vendor: string;
  bus_id: string;
  vram_mb: number;
  driver_version: string;
  is_integrated: boolean;
}

export interface DriverEntry {
  version: string;
  release_date: string;
  download_url: string;
  size_mb: number;
  channel: DriverChannel;
  is_beta: boolean;
  is_whql: boolean;
  is_installed: boolean;
  is_newer: boolean;
  release_notes_url: string | null;
}

/** Компонент пакета драйвера. */
export interface ComponentInfo {
  id: string;
  display_name: string;
  description: string;
  size: number;
  required: boolean;
  removed_by_safe_preset: boolean;
  removed: boolean;
  already_removed: boolean;
  group: string;
  danger: Danger;
}

export interface ComponentCatalog {
  package_version: string;
  components: ComponentInfo[];
  size_before: number;
  size_after_estimate: number;
}

/** Настройка модификации: правка реестра или режим установки. */
export interface TweakInfo {
  id: string;
  target: Target;
  danger: Danger;
  default_on: boolean;
  enabled: boolean;
  subject: string;
  value_name: string | null;
  value_type: string | null;
  value_data: string | null;
}

/** Настройки драйвера для одного профиля. */
export interface NvidiaView {
  /** Имя профиля; `null` — общие настройки системы. */
  profile: string | null;
  /** Исполняемые файлы профиля. */
  apps: string[];
  settings: NvidiaSetting[];
}

/** Одна настройка драйвера. */
export interface NvidiaSetting {
  /** Стабильный ключ: по нему находятся подпись и варианты. */
  key: string;
  /** Название на языке драйвера. */
  name: string;
  /** Категория: sync, aa, texture и так далее. */
  group: string;
  /** Идентификатор настройки в базе драйвера. */
  id: number;
  /** Текущее значение; `null` — действует значение драйвера. */
  value: number | null;
  /** Значение драйвера по умолчанию, если профиль ничего не задаёт. */
  default_value: number | null;
  /** Варианты для списка. Пусто — значение вводится числом. */
  options: NvidiaOption[];
  min: number;
  max: number;
  /** Пояснение для известных настроек. */
  description: string | null;
}

export interface NvidiaOption {
  key: string;
  /** Подпись варианта из метаданных драйвера. */
  label: string;
  value: number;
}

/** Профиль драйвера в результатах поиска. */
export interface NvidiaProfileEntry {
  name: string;
  apps: number;
}

/** Установленное приложение NVIDIA, которое заменяет Kvant. */
export interface NvidiaAppInfo {
  id: "nvidia-app" | "geforce-experience";
  title: string;
  installed: boolean;
  version: string | null;
  location: string | null;
  can_uninstall: boolean;
}

export type GpuPreference = "auto" | "power_saving" | "high_performance";

export type NvidiaPreset =
  | "dlss_quality"
  | "dlss_performance"
  | "gsync_on"
  | "gsync_off"
  | "rtx_hdr_on"
  | "rtx_hdr_off";

/** Установленная игра из Steam, Epic Games или GOG. */
export interface GameInfo {
  title: string;
  /** Имя исполняемого файла без пути. */
  exe: string;
  path: string;
  executable_path: string;
  gpu_preference: GpuPreference;
  source: string;
  /** Имя профиля драйвера, если он уже есть. */
  profile: string | null;
  /** Удалось ли проверить профиль через NVAPI. */
  profile_known: boolean;
}

export interface DisplayModeInfo {
  width: number;
  height: number;
  refresh: number;
  bits: number;
}

export interface DisplayColorInfo {
  /** Бит на канал: 8, 10 или 12. */
  depth: number;
  /** 0 — RGB, 1 — YCbCr 4:2:2, 2 — YCbCr 4:4:4, 3 — YCbCr 4:2:0. */
  format: number;
  /** 0 — полный, 1 — ограниченный. */
  range: number;
}

export interface DisplayInfo {
  device: string;
  adapter: string;
  monitor: string;
  primary: boolean;
  width: number;
  height: number;
  refresh: number;
  bits: number;
  orientation: number;
  color: DisplayColorInfo | null;
  hdr_supported: boolean;
  hdr_enabled: boolean;
  /** 0 — неизвестно, 1 — без масштаба, 2 — по центру, 3 — растянуть, 4 — пропорции. */
  scaling: number;
  modes: DisplayModeInfo[];
}

export interface State {
  version: string;
  agent_version: string;
  config: Config;
  gpu: GpuInfo[];
  installed_driver: InstalledDriver | null;
  recording: boolean;
  /** Запись идёт, но стоит на паузе. */
  recording_paused: boolean;
  /** Сколько секунд идёт текущая запись. */
  recording_seconds: number;
  /** Имя файла текущей записи: пустая строка, если записи нет. */
  recording_file: string;
  replay_enabled: boolean;
  replay_seconds_available: number;
  overlay_visible: boolean;
  /** Версии драйверов, установщики которых уже скачаны. */
  downloaded: string[];
  /** Версии, чей установщик уже распакован и очищен от лишнего. */
  optimized: string[];
  /** Ход текущей операции. */
  progress: Progress | null;
  /** Рекомендации по записи под эту систему. */
  advice: Advice | null;
  /** Живые показатели видеокарты. */
  telemetry: GpuTelemetry | null;
  /** 1% low и время кадров для графика. */
  frame_stats: FrameStats | null;
  /** Уровни системного звука и микрофона. */
  audio_levels: AudioLevels;
  /** Показан ли большой оверлей. */
  big_overlay: boolean;
  /** Папка, куда складываются записи. */
  captures_dir: string;
  /** Заголовок окна, которое сейчас на экране. */
  foreground_title: string | null;
  /** Мониторы системы: из них выбирают, где показывать оверлей. */
  monitors: MonitorInfo[];
  /** Состояние глобальных сочетаний: заняты ли они. */
  hotkeys: HotkeyStatus[];
  /** Состояние обновления самой программы. */
  app_update: AppUpdateState;
  /** Запущенный античит, если удалось опознать. */
  anticheat: string | null;
  /** Найден ли kv-hook.dll рядом с агентом. */
  hook_ready: boolean;
  /** Занимает ли игра весь экран прямо сейчас. */
  exclusive_fullscreen: boolean;
}

/** Сведения о релизе программы на GitHub. */
export interface ReleaseInfo {
  /** Версия без ведущей `v`. */
  version: string;
  title: string;
  /** Текст релиза в Markdown. */
  notes: string;
  published_at: string;
  asset_name: string;
  asset_size: number;
  asset_sha256?: string | null;
  download_url: string;
  page_url: string;
  prerelease: boolean;
}

/** Состояние обновления программы. */
export interface AppUpdateState {
  current_version: string;
  /** Найденный релиз, если он новее текущей версии. */
  latest: ReleaseInfo | null;
  checked: boolean;
  downloaded: boolean;
  busy: boolean;
  error: string | null;
}

/** Монитор, на котором можно показать оверлей. */
export interface MonitorInfo {
  index: number;
  name: string;
  width: number;
  height: number;
  primary: boolean;
}

/**
 * Живые показатели видеокарты.
 */
export interface GpuTelemetry {
  index: number;
  name: string;
  fps: number;
  frame_time_ms: number;
  gpu_utilization: number;
  gpu_clock_mhz: number;
  memory_clock_mhz: number;
  memory_used_mb: number;
  memory_total_mb: number;
  temperature_c: number;
  power_draw_w: number;
  power_limit_w: number;
  fan_speed_percent: number;
}

/** Показатели кадров из ETW-счётчика Present. */
export interface FrameStats {
  /** 1% low — средний FPS самых медленных кадров. */
  low_fps: number;
  /** Время последних кадров в миллисекундах. */
  frame_times_ms: number[];
}

/** Звуковое устройство для выбора в настройках записи. */
export interface AudioDevice {
  /** Идентификатор WASAPI. */
  id: string;
  /** Понятное имя устройства. */
  name: string;
}

/** Списки устройств: воспроизведение (петля) и запись (микрофон). */
export interface AudioDevices {
  system: AudioDevice[];
  microphone: AudioDevice[];
}

export interface AudioLevels {
  system: number;
  microphone: number;
  ptt_pressed: boolean;
}

export interface RecordingPreview {
  png_base64: string;
  width: number;
  height: number;
}

export interface PttTest {
  binding: string;
  configured: boolean;
  pressed: boolean;
}

/**
 * Рекомендации по записи.
 *
 * Считаются агентом под конкретную систему: у мощной машины и значения
 * другие.
 */
export interface Advice {
  bitrate_kbps: number;
  fps: number;
  reason: string;
}

/** Частичное обновление: отсутствующие поля не трогаются. */
export interface ConfigPatch {
  general?: Partial<GeneralConfig>;
  driver?: Partial<DriverConfig>;
  update?: Partial<AppUpdateConfig>;
  replay?: Partial<Omit<ReplayConfig, "capture">>;
  capture?: Partial<CaptureConfig>;
  overlay?: Partial<OverlayConfig>;
  hotkeys?: Partial<HotkeysConfig>;
  color?: Partial<ColorConfig>;
  games?: GameProfile[];
}

/** Что лежит в файле записи. */
export type CaptureKind = "image" | "video";

/** Файл в папке записей. */
export interface CaptureEntry {
  /** Имя файла без пути. */
  name: string;
  kind: CaptureKind;
  /** Размер в байтах. */
  size: number;
  /** Время изменения, секунды от начала эпохи. */
  modified: number;
}

/** Ответ агента — на те же `t`, что описаны в `kv-core/src/ipc.rs`. */
export type Response =
  | { t: "ok" }
  | { t: "error"; message: string }
  | ({ t: "state" } & State)
  | ({ t: "config" } & Config)
  | {
      t: "progress";
      operation: string;
      fraction: number;
      message: string;
      bytes: [number, number] | null;
      finished: boolean;
      success: boolean;
    }
  | { t: "drivers"; drivers: DriverEntry[] }
  | { t: "components" } & ComponentCatalog
  | { t: "customizations"; tweaks: TweakInfo[] }
  | ({ t: "nvidia" } & NvidiaView)
  | { t: "nvidia_profiles"; profiles: NvidiaProfileEntry[] }
  | { t: "drs_snapshot"; json: string }
  | {
      t: "drs_restored";
      profiles: number;
      settings: number;
      created_profiles: number;
      deleted_profiles: number;
    }
  | { t: "nvidia_apps"; apps: NvidiaAppInfo[] }
  | { t: "installed_games"; games: GameInfo[] }
  | { t: "replay_games"; games: string[] }
  | { t: "audio_devices"; system: AudioDevice[]; microphone: AudioDevice[] }
  | { t: "audio_levels"; levels: AudioLevels }
  | ({ t: "recording_preview" } & RecordingPreview)
  | ({ t: "ptt_test" } & PttTest)
  | { t: "displays"; displays: DisplayInfo[] }
  | { t: "display_confirmation"; pending: boolean }
  | ({ t: "app_update" } & AppUpdateState)
  | ({ t: "telemetry" } & Record<string, unknown>)
  | { t: "diagnostics"; report: string }
  | { t: "captures"; captures: CaptureEntry[] }
  | {
      t: "capture_trimmed";
      path: string;
      actual_start_seconds: number;
      actual_end_seconds: number;
    }
  | { t: "saved"; path: string; kind: "video" | "screenshot" | "moment" };
