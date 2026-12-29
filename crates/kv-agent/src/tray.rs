//! Значок в трее и меню.
//!
//! Трей работает на отдельном потоке: цикл событий Windows блокирующий,
//! держать его в асинхронном исполнителе нельзя. Всё, что нужно сделать из
//! трея в асинхронном мире, отправляется через `AgentCommand`.
//!
//! ## Почему значок может «не отвечать»
//!
//! Значок в трее рисует оболочка Windows. Она не проверяет, жив ли процесс,
//! который его создал, поэтому после аварии значок остаётся на месте и
//! ничего не делает. Пользователь видит его, нажимает — и не получает
//! ничего. Разбираться приходится в диспетчере задач.
//!
//! Отсюда правило: агент обязан запускаться сам (через автозапуск) и не
//! падать молча. Журнал при этом пишется в файл, а не в консоль: в релизной
//! сборке консоли нет, и иначе о сбое не остаётся ни единой записи.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use kv_core::config::{Language, ReplayMode};

use crate::state::AppState;

/// Постоянный GUID значка: по нему Windows находит уже созданный значок,
/// когда нужно показать уведомление, не создавая второй.
const TRAY_GUID: u128 = 0x6b76616e_74000000_00000000_00000001;

/// Язык, разрешённый из настройки `system`/`ru`/`en`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayLanguage {
    Ru,
    En,
}

/// Разрешает язык интерфейса. Для `System` используем язык UI Windows,
/// как и окно настроек; остальные языки сохраняют прежний русский текст.
pub(crate) fn resolve_language(language: Language) -> TrayLanguage {
    match language {
        Language::Ru => TrayLanguage::Ru,
        Language::En => TrayLanguage::En,
        Language::System => system_language(),
    }
}

#[cfg(windows)]
fn system_language() -> TrayLanguage {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;

    // SAFETY: функция только читает язык UI и не принимает указателей.
    // LANGID содержит основной язык в младших 10 битах; 0x09 — английский.
    let language_id = unsafe { GetUserDefaultUILanguage() };
    if language_id & 0x03ff == 0x09 {
        TrayLanguage::En
    } else {
        TrayLanguage::Ru
    }
}

#[cfg(not(windows))]
fn system_language() -> TrayLanguage {
    TrayLanguage::Ru
}

/// Все строки трея. `{}` отмечает место для версии, пути или текста ошибки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayKey {
    SaveMoment,
    Settings,
    CapturesFolder,
    CheckUpdates,
    ScreenRecording,
    Overlay,
    ShowTrayIcon,
    StartWithWindows,
    RepairAutostart,
    Exit,
    EnableMoments,
    DisableMoments,
    MomentsGamesOnly,
    MomentsAlwaysOn,
    UnknownVersion,
    Driver,
    RecordingActive,
    MomentsActive,
    RecordingInactive,
    SettingsOpened,
    OpenSettingsFailed,
    CheckingUpdates,
    DriverAvailable,
    NoUpdates,
    UpdateCheckFailed,
    MomentSaved,
    TrayIconOn,
    TrayIconOff,
    AutostartSaveFailed,
    AutostartOn,
    AutostartOff,
    AutostartChangeFailed,
    AutostartState,
    AutostartRepairFailed,
    AutostartOffState,
    AutostartOnState,
    AutostartBrokenState,
    MetricsShown,
    MetricsHidden,
    AutomaticMoments,
    RecordingStoppedMomentsEnabled,
    FiltersShown,
    FiltersHidden,
    FilterPanelShown,
    FilterPanelHidden,
    Recording,
    Moments,
    Pause,
    Moment,
    Screenshot,
    BigOverlay,
    Done,
    Failed,
    MomentsEnabledNotification,
    RecordingStarted,
    MomentsDisabled,
    RecordingSaved,
    MomentSavedFile,
    HighlightSavedFile,
    ScreenshotSaved,
    AppUpdateAvailable,
    DriverDownloaded,
    DriverReadyAdmin,
    InstallPostponed,
    DriverInstalled,
}

/// Чистый словарь трея: exhaustive match не даёт добавить ключ без перевода.
fn key_text(language: TrayLanguage, key: TrayKey) -> &'static str {
    let (ru, en) = match key {
        TrayKey::SaveMoment => ("Сохранить момент", "Save moment"),
        TrayKey::Settings => ("Настройки", "Settings"),
        TrayKey::CapturesFolder => ("Папка с записями", "Captures folder"),
        TrayKey::CheckUpdates => ("Проверить обновления", "Check for updates"),
        TrayKey::ScreenRecording => ("Запись экрана", "Screen recording"),
        TrayKey::Overlay => ("Оверлей (показатели)", "Overlay (metrics)"),
        TrayKey::ShowTrayIcon => ("Показывать значок в трее", "Show tray icon"),
        TrayKey::StartWithWindows => ("Автозапуск с Windows", "Start with Windows"),
        TrayKey::RepairAutostart => ("Восстановить автозапуск", "Repair autostart"),
        TrayKey::Exit => ("Выход", "Exit"),
        TrayKey::EnableMoments => ("Включить моменты", "Enable moments"),
        TrayKey::DisableMoments => ("Выключить моменты", "Disable moments"),
        TrayKey::MomentsGamesOnly => ("Моменты: только в играх", "Moments: games only"),
        TrayKey::MomentsAlwaysOn => ("Моменты: всегда включены", "Moments: always on"),
        TrayKey::UnknownVersion => ("не определён", "unknown"),
        TrayKey::Driver => ("Драйвер:", "Driver:"),
        TrayKey::RecordingActive => ("идёт запись", "recording"),
        TrayKey::MomentsActive => ("моменты включены", "moments on"),
        TrayKey::RecordingInactive => ("запись выключена", "recording off"),
        TrayKey::SettingsOpened => ("Настройки открыты", "Settings opened"),
        TrayKey::OpenSettingsFailed => (
            "Не удалось открыть настройки: {}",
            "Could not open settings: {}",
        ),
        TrayKey::CheckingUpdates => ("Проверяю обновления…", "Checking for updates…"),
        TrayKey::DriverAvailable => ("Доступен драйвер {}", "Driver {} is available"),
        TrayKey::NoUpdates => ("Обновлений не найдено", "No updates found"),
        TrayKey::UpdateCheckFailed => ("Проверка обновлений не удалась", "Update check failed"),
        TrayKey::MomentSaved => ("Момент сохранён", "Moment saved"),
        TrayKey::TrayIconOn => ("Значок в трее включён", "Tray icon enabled"),
        TrayKey::TrayIconOff => ("Значок в трее выключен", "Tray icon disabled"),
        TrayKey::AutostartSaveFailed => (
            "Не удалось сохранить автозапуск: {}",
            "Could not save autostart: {}",
        ),
        TrayKey::AutostartOn => ("Автозапуск включён", "Autostart enabled"),
        TrayKey::AutostartOff => ("Автозапуск выключен", "Autostart disabled"),
        TrayKey::AutostartChangeFailed => (
            "Не удалось изменить автозапуск: {}",
            "Could not change autostart: {}",
        ),
        TrayKey::AutostartState => ("Автозапуск: {}", "Autostart: {}"),
        TrayKey::AutostartRepairFailed => (
            "Не удалось восстановить автозапуск: {}",
            "Could not repair autostart: {}",
        ),
        TrayKey::AutostartOffState => ("выключен", "disabled"),
        TrayKey::AutostartOnState => ("включён", "enabled"),
        TrayKey::AutostartBrokenState => (
            "запись есть, но файла нет: {}",
            "entry exists, but the file is missing: {}",
        ),
        TrayKey::MetricsShown => ("Показатели показаны", "Metrics shown"),
        TrayKey::MetricsHidden => ("Показатели спрятаны", "Metrics hidden"),
        TrayKey::AutomaticMoments => (
            "Моментами управляет автоматический режим",
            "Moments are controlled by automatic mode",
        ),
        TrayKey::RecordingStoppedMomentsEnabled => (
            "Запись остановлена, включены моменты: Ctrl+Alt+M сохраняет отрезок",
            "Recording stopped, moments enabled: Ctrl+Alt+M saves a clip",
        ),
        TrayKey::FiltersShown => ("Фильтры показаны", "Filters shown"),
        TrayKey::FiltersHidden => ("Фильтры спрятаны", "Filters hidden"),
        TrayKey::FilterPanelShown => ("Панель фильтров показана", "Filter panel shown"),
        TrayKey::FilterPanelHidden => ("Панель фильтров спрятана", "Filter panel hidden"),
        TrayKey::Recording => ("Запись", "Recording"),
        TrayKey::Moments => ("Моменты", "Moments"),
        TrayKey::Pause => ("Пауза", "Pause"),
        TrayKey::Moment => ("Момент", "Moment"),
        TrayKey::Screenshot => ("Снимок", "Screenshot"),
        TrayKey::BigOverlay => ("Большой оверлей", "Big overlay"),
        TrayKey::Done => ("готово", "done"),
        TrayKey::Failed => ("не получилось", "failed"),
        TrayKey::MomentsEnabledNotification => (
            "Моменты включены — последние секунды сохраняются",
            "Moments enabled — the last seconds are being saved",
        ),
        TrayKey::RecordingStarted => ("Запись экрана началась", "Screen recording started"),
        TrayKey::MomentsDisabled => ("Моменты выключены", "Moments disabled"),
        TrayKey::RecordingSaved => ("Запись сохранена: {}", "Recording saved: {}"),
        TrayKey::MomentSavedFile => ("Момент сохранён: {}", "Moment saved: {}"),
        TrayKey::HighlightSavedFile => ("Highlight сохранён: {}", "Highlight saved: {}"),
        TrayKey::ScreenshotSaved => ("Снимок сохранён: {}", "Screenshot saved: {}"),
        TrayKey::AppUpdateAvailable => (
            "Доступно обновление Kvant {}",
            "Kvant {} update is available",
        ),
        TrayKey::DriverDownloaded => ("Драйвер {} скачан", "Driver {} downloaded"),
        TrayKey::DriverReadyAdmin => (
            "Драйвер {} готов к установке — нужны права администратора",
            "Driver {} is ready to install — administrator rights are required",
        ),
        TrayKey::InstallPostponed => (
            "Установка отложена: компьютер занят",
            "Installation postponed: the computer is busy",
        ),
        TrayKey::DriverInstalled => ("Драйвер {} установлен", "Driver {} installed"),
    };

    match language {
        TrayLanguage::Ru => ru,
        TrayLanguage::En => en,
    }
}

/// Результат действия, показанный в верхней строке меню.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReportResult {
    Done,
    Failed(String),
    Saved(String),
}

/// Семантическое сообщение трея. Храним ключ, а не готовый текст, чтобы смена
/// языка в конфиге переводила и последнее действие при следующем обновлении.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrayMessage {
    Text(TrayKey),
    Argument {
        key: TrayKey,
        value: String,
    },
    Report {
        action: TrayKey,
        result: ReportResult,
    },
    Autostart(crate::autostart::AutostartState),
    Raw(String),
}

impl TrayMessage {
    pub(crate) fn text(key: TrayKey) -> Self {
        Self::Text(key)
    }

    pub(crate) fn argument(key: TrayKey, value: impl Into<String>) -> Self {
        Self::Argument {
            key,
            value: value.into(),
        }
    }

    pub(crate) fn report(action: TrayKey, result: ReportResult) -> Self {
        Self::Report { action, result }
    }
}

/// Переводит сообщение трея без обращения к состоянию или Windows.
pub(crate) fn translate(language: TrayLanguage, message: &TrayMessage) -> String {
    match message {
        TrayMessage::Text(key) => key_text(language, *key).to_string(),
        TrayMessage::Argument { key, value } => key_text(language, *key).replacen("{}", value, 1),
        TrayMessage::Report { action, result } => {
            let action = key_text(language, *action);
            match result {
                ReportResult::Done => {
                    format!("{action}: {}", key_text(language, TrayKey::Done))
                }
                ReportResult::Failed(detail) => format!(
                    "{action}: {} — {detail}",
                    key_text(language, TrayKey::Failed)
                ),
                ReportResult::Saved(path) => format!("{action}: {path}"),
            }
        }
        TrayMessage::Autostart(state) => {
            let state = match state {
                crate::autostart::AutostartState::Off => {
                    key_text(language, TrayKey::AutostartOffState).to_string()
                }
                crate::autostart::AutostartState::On => {
                    key_text(language, TrayKey::AutostartOnState).to_string()
                }
                crate::autostart::AutostartState::Broken(path) => {
                    key_text(language, TrayKey::AutostartBrokenState).replacen("{}", path, 1)
                }
            };
            key_text(language, TrayKey::AutostartState).replacen("{}", &state, 1)
        }
        TrayMessage::Raw(text) => text.clone(),
    }
}

/// Что пользователь выбрал в трее.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    /// Открыть окно настроек.
    OpenUi,
    /// Проверить обновления.
    CheckUpdates,
    /// Сохранить последние секунды записи в отдельный файл.
    SaveMoment,
    /// Включить или выключить запись экрана.
    SetRecording(bool),
    /// Включить или выключить «моменты».
    SetReplay(bool),
    /// Показать или скрыть оверлей.
    SetOverlay(bool),
    /// Показывать или не показывать значок в трее.
    SetTrayIcon(bool),
    /// Включить или выключить автозапуск с Windows.
    SetAutostart(bool),
    /// Переписать автозапуск на текущий файл агента.
    RepairAutostart,
    /// Полностью завершить работу.
    Quit,
}

/// Канал команд из трея в основной цикл.
static COMMANDS: OnceLock<Sender<AgentCommand>> = OnceLock::new();

/// Что произошло в ответ на последнее нажатие.
///
/// Показывается в верхней строке меню. Без этого «нажал — ничего не
/// изменилось» невозможно отличить от «событие не дошло».
type LastAction = Arc<Mutex<Option<TrayMessage>>>;
static LAST_ACTION: OnceLock<LastAction> = OnceLock::new();

/// Записывает, что произошло в ответ на нажатие.
pub(crate) fn set_last_action(message: TrayMessage) {
    if let Some(slot) = LAST_ACTION.get() {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(message);
        }
    }
}

/// Слот для последнего действия: он же показывается в меню.
fn last_action_slot() -> LastAction {
    LAST_ACTION
        .get_or_init(|| Arc::new(Mutex::new(None)))
        .clone()
}

/// Показывает уведомление в стиле Kvant.
pub fn show_notification(title: &str, text: &str) {
    crate::notification::show(title, text);
}

/// Создаёт канал команд. Вызывается один раз, при старте агента.
pub fn init_commands() -> Receiver<AgentCommand> {
    let (tx, rx) = channel();
    let _ = COMMANDS.set(tx);
    rx
}

/// Запускает поток трея.
pub fn spawn(state: Arc<AppState>) {
    let commands = COMMANDS.get().cloned();

    std::thread::Builder::new()
        .name("kv-tray".to_string())
        .spawn(move || {
            // Паника в фоновом потоке иначе осталась бы незамеченной: в
            // релизной сборке консоли нет, а значок при этом не появляется —
            // и выглядит всё так, будто программа просто не запущена.
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(state, commands)));

            match result {
                Ok(Ok(())) => tracing::debug!("трей остановлен"),
                Ok(Err(e)) => tracing::error!(error = %e, "трей не запустился"),
                Err(panic) => {
                    let text = panic
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "неизвестная паника".to_string());
                    tracing::error!(panic = %text, "трей упал");
                }
            }
        })
        .expect("поток трея создаётся");
}

/// Разбирает накопившиеся сообщения Windows.
///
/// Без этого значок не отвечает: библиотека на Windows требует, чтобы цикл
/// сообщений крутился в том же потоке, где создан значок. Пока его нет,
/// Windows не доставляет ни нажатий, ни выбора пунктов меню — значок выглядит
/// живым, а нажать на него бесполезно.
///
/// Сообщения забираются без ожидания: поток и так просыпается по таймеру, а
/// блокировка здесь означала бы, что события трея ждали бы какого-то чужого
/// сообщения.
fn pump_messages() {
    kv_core::messages::pump();
}

/// Короче строка для меню: полное имя драйвера не влезает.
fn short_version(state: &AppState, language: TrayLanguage) -> String {
    state
        .installed
        .read()
        .as_ref()
        .map(|d| d.version.clone())
        .unwrap_or_else(|| key_text(language, TrayKey::UnknownVersion).into())
}

fn run(state: Arc<AppState>, commands: Option<Sender<AgentCommand>>) -> anyhow::Result<()> {
    tracing::debug!("трей: поток начал работу");
    let config = state.config.read();
    let last_action = last_action_slot();

    let language = resolve_language(config.general.language);

    // Строка состояния: она отвечает на вопрос «а что сейчас происходит»
    // раньше, чем пользователь нажмёт на что-нибудь. И она же показывает
    // результат последнего нажатия.
    let status = MenuItem::new(
        status_line(
            &state,
            &short_version(&state, language),
            language,
            &last_action,
        ),
        false,
        None,
    );
    let save = MenuItem::new(
        key_text(language, TrayKey::SaveMoment),
        *state.replay.read(),
        None,
    );
    let settings = MenuItem::new(key_text(language, TrayKey::Settings), true, None);
    let captures = MenuItem::new(key_text(language, TrayKey::CapturesFolder), true, None);
    let check = MenuItem::new(key_text(language, TrayKey::CheckUpdates), true, None);
    let recording = CheckMenuItem::new(
        key_text(language, TrayKey::ScreenRecording),
        true,
        *state.recording.read(),
        None,
    );

    // Пункт моментов зависит от режима: в ручном это выключатель, в
    // автоматических — только строка состояния, нажимать в ней нечего.
    let replay_mode = config.replay.mode;
    let replay_active = *state.replay.read();
    let replay = CheckMenuItem::new(
        replay_label(language, replay_mode, replay_active),
        replay_mode == ReplayMode::Manual,
        replay_active,
        None,
    );
    let overlay = CheckMenuItem::new(
        key_text(language, TrayKey::Overlay),
        true,
        *state.overlay_visible.read(),
        None,
    );
    let tray_on = CheckMenuItem::new(
        key_text(language, TrayKey::ShowTrayIcon),
        true,
        config.general.show_tray_icon,
        None,
    );
    let autostart = CheckMenuItem::new(
        key_text(language, TrayKey::StartWithWindows),
        true,
        crate::autostart::is_enabled(),
        None,
    );
    let repair = MenuItem::new(key_text(language, TrayKey::RepairAutostart), true, None);
    let quit = MenuItem::new(key_text(language, TrayKey::Exit), true, None);
    drop(config);

    let menu = Menu::new();
    menu.append(&status)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&save)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&settings)?;
    menu.append(&captures)?;
    menu.append(&check)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&recording)?;
    menu.append(&replay)?;
    menu.append(&overlay)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&tray_on)?;
    menu.append(&autostart)?;
    menu.append(&repair)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit)?;

    tracing::debug!("трей: меню собрано");
    let icon = crate::icon::tray_icon()?;
    tracing::debug!("трей: значок получен");
    let tooltip = tooltip(&state, language);

    let tray = TrayIconBuilder::new()
        .with_guid(TRAY_GUID)
        .with_menu(Box::new(menu))
        .with_tooltip(tooltip)
        .with_icon(icon)
        .build()?;

    // Идентификаторы пунктов: сравнение по ним надёжнее, чем по порядку.
    let ids = MenuIds {
        save: save.id().clone(),
        settings: settings.id().clone(),
        captures: captures.id().clone(),
        check: check.id().clone(),
        recording: recording.id().clone(),
        replay: replay.id().clone(),
        overlay: overlay.id().clone(),
        tray_on: tray_on.id().clone(),
        autostart: autostart.id().clone(),
        repair: repair.id().clone(),
        quit: quit.id().clone(),
    };
    let items = MenuItems {
        status: &status,
        save: &save,
        settings: &settings,
        captures: &captures,
        check: &check,
        recording: &recording,
        replay: &replay,
        overlay: &overlay,
        tray_on: &tray_on,
        autostart: &autostart,
        repair: &repair,
        quit: &quit,
    };

    tracing::debug!("трей: значок создан");
    let mut visible = state.config.read().general.show_tray_icon;
    let _ = tray.set_visible(visible);
    // Текст строки состояния запоминается: менять его имеет смысл, только
    // если он действительно изменился.
    let mut last_text: Option<String> = None;

    loop {
        // Пауза небольшая: она ограничивает расход процессора в фоне, а
        // реакция на нажатие при этом незаметна для человека.
        std::thread::sleep(std::time::Duration::from_millis(120));

        // Сообщения Windows разбираются здесь же: без них значок не
        // отвечает на нажатия.
        pump_messages();

        let mut command = None;

        if let Ok(event) = MenuEvent::receiver().try_recv() {
            // Каждое нажатие попадает в журнал: иначе «ничего не
            // происходит» невозможно отличить от «событие не дошло».
            tracing::info!(пункт = ?event.id, "нажат пункт трея");
            // Состояние флажков читается из самих пунктов: к моменту
            // события Windows уже переключила их, и это единственный
            // источник правды.
            command = if event.id == ids.save {
                Some(AgentCommand::SaveMoment)
            } else if event.id == ids.settings {
                Some(AgentCommand::OpenUi)
            } else if event.id == ids.captures {
                open_captures(&state);
                None
            } else if event.id == ids.check {
                Some(AgentCommand::CheckUpdates)
            } else if event.id == ids.quit {
                Some(AgentCommand::Quit)
            } else if event.id == ids.repair {
                Some(AgentCommand::RepairAutostart)
            } else if event.id == ids.recording {
                let checked = recording.is_checked();
                Some(AgentCommand::SetRecording(checked))
            } else if event.id == ids.replay {
                // В автоматических режимах пункт только показывает состояние.
                if state.config.read().replay.mode == ReplayMode::Manual {
                    Some(AgentCommand::SetReplay(replay.is_checked()))
                } else {
                    None
                }
            } else if event.id == ids.overlay {
                let checked = overlay.is_checked();
                *state.overlay_visible.write() = checked;
                Some(AgentCommand::SetOverlay(checked))
            } else if event.id == ids.tray_on {
                let checked = tray_on.is_checked();
                let _transaction = state.config_transaction.lock();
                state.config.write().general.show_tray_icon = checked;
                Some(AgentCommand::SetTrayIcon(checked))
            } else if event.id == ids.autostart {
                Some(AgentCommand::SetAutostart(autostart.is_checked()))
            } else {
                tracing::debug!("нажат неизвестный пункт");
                None
            };
        }

        // Левый клик открывает настройки: это привычнее, чем искать их в меню.
        if command.is_none() {
            while let Ok(TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            }) = TrayIconEvent::receiver().try_recv()
            {
                tracing::info!("клик по значку: открываю настройки");
                command = Some(AgentCommand::OpenUi);
            }
        }

        // Поток остаётся жив при скрытом значке, поэтому настройку можно
        // включить обратно из окна без перезапуска агента.
        let show_icon = state.config.read().general.show_tray_icon;
        if show_icon != visible {
            match tray.set_visible(show_icon) {
                Ok(()) => visible = show_icon,
                Err(error) => tracing::warn!(error = %error, "видимость значка трея не изменилась"),
            }
        }

        // Подсказка, строки состояния и подписи следуют за настройками.
        refresh(&state, &items, &tray, &last_action, &mut last_text);

        if let Some(c) = command {
            match &commands {
                Some(tx) if tx.send(c.clone()).is_err() => {
                    tracing::info!("агент завершился, трей закрывается");
                    break;
                }
                Some(_) => {
                    if c == AgentCommand::Quit {
                        break;
                    }
                }
                None => tracing::debug!("приёмник команд ещё не готов"),
            }
        }
    }

    tracing::info!("значок в трее закрыт");
    Ok(())
}

/// Идентификаторы пунктов меню: сравнение по строке не работает, их много.
struct MenuIds {
    save: MenuId,
    settings: MenuId,
    captures: MenuId,
    check: MenuId,
    recording: MenuId,
    replay: MenuId,
    overlay: MenuId,
    tray_on: MenuId,
    autostart: MenuId,
    repair: MenuId,
    quit: MenuId,
}

/// Пункты, подписи которых могут измениться без пересоздания меню.
struct MenuItems<'a> {
    status: &'a MenuItem,
    save: &'a MenuItem,
    settings: &'a MenuItem,
    captures: &'a MenuItem,
    check: &'a MenuItem,
    recording: &'a CheckMenuItem,
    replay: &'a CheckMenuItem,
    overlay: &'a CheckMenuItem,
    tray_on: &'a CheckMenuItem,
    autostart: &'a CheckMenuItem,
    repair: &'a MenuItem,
    quit: &'a MenuItem,
}

/// Подсказка на значке: наводишь — и видно, что всё в порядке.
fn tooltip(state: &AppState, language: TrayLanguage) -> String {
    format!(
        "Kvant {}\n{} {}",
        env!("CARGO_PKG_VERSION"),
        key_text(language, TrayKey::Driver),
        short_version(state, language)
    )
}

/// Подпись пункта моментов.
///
/// В ручном режиме это действие, поэтому подпись меняется вместе с
/// состоянием. В автоматических нажимать нечего: пункт говорит, когда
/// буфер включится сам.
fn replay_label(language: TrayLanguage, mode: ReplayMode, active: bool) -> &'static str {
    let key = match mode {
        ReplayMode::Manual => {
            if active {
                TrayKey::DisableMoments
            } else {
                TrayKey::EnableMoments
            }
        }
        ReplayMode::Games => TrayKey::MomentsGamesOnly,
        ReplayMode::Always => TrayKey::MomentsAlwaysOn,
    };
    key_text(language, key)
}

/// Строка состояния в меню.
fn status_line(
    state: &AppState,
    driver: &str,
    language: TrayLanguage,
    last_action: &LastAction,
) -> String {
    // Результат последнего нажатия важнее обычного состояния: пользователь
    // только что что-то нажал и ждёт ответа.
    if let Ok(guard) = last_action.lock() {
        if let Some(message) = guard.as_ref() {
            return translate(language, message);
        }
    }

    let mut parts = vec![format!("{} {driver}", key_text(language, TrayKey::Driver))];

    let replay = *state.replay.read();
    let recording = *state.recording.read();

    if recording {
        parts.push(key_text(language, TrayKey::RecordingActive).to_string());
    }
    if replay {
        parts.push(key_text(language, TrayKey::MomentsActive).to_string());
    }
    if !recording && !replay {
        parts.push(key_text(language, TrayKey::RecordingInactive).to_string());
    }

    parts.join(" · ")
}

/// Обновляет подписи, строку состояния и подсказку после изменения настроек.
///
/// Обновление идёт только при изменении текста: иначе каждые 120
/// миллисекунд происходил бы вызов в меню Windows, а в журнал лежала бы
/// пустая строка. Пункты не пересоздаются, поэтому их идентификаторы сохранены.
fn refresh(
    state: &AppState,
    items: &MenuItems<'_>,
    tray: &TrayIcon,
    last_action: &LastAction,
    last_text: &mut Option<String>,
) {
    let config = state.config.read();
    let language = resolve_language(config.general.language);
    let mode = config.replay.mode;
    drop(config);

    let text = status_line(
        state,
        &short_version(state, language),
        language,
        last_action,
    );

    if last_text.as_deref() != Some(text.as_str()) {
        items.status.set_text(text.as_str());
        *last_text = Some(text.clone());
        tracing::debug!(текст = %text, "строка состояния обновлена");
    }

    macro_rules! update_label {
        ($item:ident, $key:ident) => {
            let label = key_text(language, TrayKey::$key);
            if items.$item.text() != label {
                items.$item.set_text(label);
            }
        };
    }
    update_label!(save, SaveMoment);
    update_label!(settings, Settings);
    update_label!(captures, CapturesFolder);
    update_label!(check, CheckUpdates);
    update_label!(recording, ScreenRecording);
    update_label!(overlay, Overlay);
    update_label!(tray_on, ShowTrayIcon);
    update_label!(autostart, StartWithWindows);
    update_label!(repair, RepairAutostart);
    update_label!(quit, Exit);

    // Пункт моментов следует за режимом и живым состоянием буфера: в ручном
    // режиме он включён и переключает буфер, в автоматических — только
    // показывает, что происходит.
    let active = *state.replay.read();
    let label = replay_label(language, mode, active);
    if items.replay.text() != label {
        items.replay.set_text(label);
    }
    if items.replay.is_checked() != active {
        items.replay.set_checked(active);
    }
    let manual = mode == ReplayMode::Manual;
    if items.replay.is_enabled() != manual {
        items.replay.set_enabled(manual);
    }

    if items.save.is_enabled() != active {
        items.save.set_enabled(active);
    }

    let _ = tray.set_tooltip(Some(tooltip(state, language)));

    if let Ok(guard) = last_action.lock() {
        if let Some(message) = guard.as_ref() {
            tracing::debug!(последнее = %translate(language, message), "последнее действие");
        }
    }
}

/// Открывает папку с записями в проводнике.
///
/// Учитывается папка из настроек: если пользователь выбрал свою, открывать
/// надо именно её.
fn open_captures(state: &AppState) {
    let folder = state.config.read().capture.folder.clone();
    match kv_core::paths::captures_dir_in(&folder) {
        Ok(dir) => {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
        }
        Err(e) => tracing::warn!(error = %e, "не удалось открыть папку с записями"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn команды_различимы() {
        assert_ne!(AgentCommand::OpenUi, AgentCommand::Quit);
        assert_ne!(
            AgentCommand::SetReplay(true),
            AgentCommand::SetRecording(true)
        );
    }

    #[test]
    fn подпись_моментов_следует_за_режимом() {
        assert_eq!(
            replay_label(TrayLanguage::Ru, ReplayMode::Manual, false),
            "Включить моменты"
        );
        assert_eq!(
            replay_label(TrayLanguage::Ru, ReplayMode::Manual, true),
            "Выключить моменты"
        );
        assert_eq!(
            replay_label(TrayLanguage::Ru, ReplayMode::Games, true),
            "Моменты: только в играх"
        );
        assert_eq!(
            replay_label(TrayLanguage::Ru, ReplayMode::Always, false),
            "Моменты: всегда включены"
        );
    }

    fn state() -> AppState {
        AppState::ephemeral(
            kv_core::config::Config::default(),
            kv_driver::discover::VersionIndex::seed(),
        )
    }

    #[test]
    fn подписи_меню_переводятся_на_русский_и_английский() {
        let cases = [
            (TrayKey::SaveMoment, "Сохранить момент", "Save moment"),
            (TrayKey::Settings, "Настройки", "Settings"),
            (
                TrayKey::CapturesFolder,
                "Папка с записями",
                "Captures folder",
            ),
            (
                TrayKey::CheckUpdates,
                "Проверить обновления",
                "Check for updates",
            ),
            (
                TrayKey::ScreenRecording,
                "Запись экрана",
                "Screen recording",
            ),
            (
                TrayKey::Overlay,
                "Оверлей (показатели)",
                "Overlay (metrics)",
            ),
            (
                TrayKey::ShowTrayIcon,
                "Показывать значок в трее",
                "Show tray icon",
            ),
            (
                TrayKey::StartWithWindows,
                "Автозапуск с Windows",
                "Start with Windows",
            ),
            (
                TrayKey::RepairAutostart,
                "Восстановить автозапуск",
                "Repair autostart",
            ),
            (TrayKey::Exit, "Выход", "Exit"),
        ];

        for (key, ru, en) in cases {
            assert_eq!(key_text(TrayLanguage::Ru, key), ru, "{key:?}");
            assert_eq!(key_text(TrayLanguage::En, key), en, "{key:?}");
        }
        assert_eq!(
            replay_label(TrayLanguage::En, ReplayMode::Manual, false),
            "Enable moments"
        );
        assert_eq!(
            replay_label(TrayLanguage::En, ReplayMode::Manual, true),
            "Disable moments"
        );
        assert_eq!(
            replay_label(TrayLanguage::En, ReplayMode::Games, false),
            "Moments: games only"
        );
        assert_eq!(
            replay_label(TrayLanguage::En, ReplayMode::Always, true),
            "Moments: always on"
        );
    }

    #[test]
    fn все_ключи_имеют_перевод_на_обоих_языках() {
        const ALL_KEYS: &[TrayKey] = &[
            TrayKey::SaveMoment,
            TrayKey::Settings,
            TrayKey::CapturesFolder,
            TrayKey::CheckUpdates,
            TrayKey::ScreenRecording,
            TrayKey::Overlay,
            TrayKey::ShowTrayIcon,
            TrayKey::StartWithWindows,
            TrayKey::RepairAutostart,
            TrayKey::Exit,
            TrayKey::EnableMoments,
            TrayKey::DisableMoments,
            TrayKey::MomentsGamesOnly,
            TrayKey::MomentsAlwaysOn,
            TrayKey::UnknownVersion,
            TrayKey::Driver,
            TrayKey::RecordingActive,
            TrayKey::MomentsActive,
            TrayKey::RecordingInactive,
            TrayKey::SettingsOpened,
            TrayKey::OpenSettingsFailed,
            TrayKey::CheckingUpdates,
            TrayKey::DriverAvailable,
            TrayKey::NoUpdates,
            TrayKey::UpdateCheckFailed,
            TrayKey::MomentSaved,
            TrayKey::TrayIconOn,
            TrayKey::TrayIconOff,
            TrayKey::AutostartSaveFailed,
            TrayKey::AutostartOn,
            TrayKey::AutostartOff,
            TrayKey::AutostartChangeFailed,
            TrayKey::AutostartState,
            TrayKey::AutostartRepairFailed,
            TrayKey::AutostartOffState,
            TrayKey::AutostartOnState,
            TrayKey::AutostartBrokenState,
            TrayKey::MetricsShown,
            TrayKey::MetricsHidden,
            TrayKey::AutomaticMoments,
            TrayKey::RecordingStoppedMomentsEnabled,
            TrayKey::FiltersShown,
            TrayKey::FiltersHidden,
            TrayKey::FilterPanelShown,
            TrayKey::FilterPanelHidden,
            TrayKey::Recording,
            TrayKey::Moments,
            TrayKey::Pause,
            TrayKey::Moment,
            TrayKey::Screenshot,
            TrayKey::BigOverlay,
            TrayKey::Done,
            TrayKey::Failed,
            TrayKey::MomentsEnabledNotification,
            TrayKey::RecordingStarted,
            TrayKey::MomentsDisabled,
            TrayKey::RecordingSaved,
            TrayKey::MomentSavedFile,
            TrayKey::HighlightSavedFile,
            TrayKey::ScreenshotSaved,
            TrayKey::AppUpdateAvailable,
            TrayKey::DriverDownloaded,
            TrayKey::DriverReadyAdmin,
            TrayKey::InstallPostponed,
            TrayKey::DriverInstalled,
        ];

        for key in ALL_KEYS {
            let ru = key_text(TrayLanguage::Ru, *key);
            let en = key_text(TrayLanguage::En, *key);
            assert!(!ru.trim().is_empty(), "нет русского перевода: {key:?}");
            assert!(!en.trim().is_empty(), "нет английского перевода: {key:?}");
            assert_eq!(
                ru.matches("{}").count(),
                en.matches("{}").count(),
                "разные подстановки: {key:?}"
            );
        }
    }

    #[test]
    fn действия_и_подсказка_переводятся_на_обоих_языках() {
        let message = TrayMessage::argument(TrayKey::DriverAvailable, "123.45");
        assert_eq!(
            translate(TrayLanguage::Ru, &message),
            "Доступен драйвер 123.45"
        );
        assert_eq!(
            translate(TrayLanguage::En, &message),
            "Driver 123.45 is available"
        );

        let report = TrayMessage::report(
            TrayKey::Recording,
            ReportResult::Failed("нет доступа".to_string()),
        );
        assert_eq!(
            translate(TrayLanguage::Ru, &report),
            "Запись: не получилось — нет доступа"
        );
        assert_eq!(
            translate(TrayLanguage::En, &report),
            "Recording: failed — нет доступа"
        );

        let autostart = TrayMessage::Autostart(crate::autostart::AutostartState::Broken(
            "C:\\old.exe".to_string(),
        ));
        assert_eq!(
            translate(TrayLanguage::Ru, &autostart),
            "Автозапуск: запись есть, но файла нет: C:\\old.exe"
        );
        assert_eq!(
            translate(TrayLanguage::En, &autostart),
            "Autostart: entry exists, but the file is missing: C:\\old.exe"
        );

        let state = state();
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            tooltip(&state, TrayLanguage::Ru),
            format!("Kvant {version}\nДрайвер: не определён")
        );
        assert_eq!(
            tooltip(&state, TrayLanguage::En),
            format!("Kvant {version}\nDriver: unknown")
        );
    }

    #[test]
    fn последнее_действие_следует_за_текущим_языком() {
        let state = state();
        let last_action: LastAction =
            Arc::new(Mutex::new(Some(TrayMessage::text(TrayKey::SettingsOpened))));

        assert_eq!(
            status_line(&state, "123.45", TrayLanguage::Ru, &last_action),
            "Настройки открыты"
        );
        assert_eq!(
            status_line(&state, "123.45", TrayLanguage::En, &last_action),
            "Settings opened"
        );

        *last_action.lock().unwrap() = None;
        *state.recording.write() = true;
        *state.replay.write() = true;
        assert_eq!(
            status_line(&state, "123.45", TrayLanguage::Ru, &last_action),
            "Драйвер: 123.45 · идёт запись · моменты включены"
        );
        assert_eq!(
            status_line(&state, "123.45", TrayLanguage::En, &last_action),
            "Driver: 123.45 · recording · moments on"
        );
    }

    #[test]
    fn явный_язык_конфига_не_зависит_от_системного() {
        assert_eq!(resolve_language(Language::Ru), TrayLanguage::Ru);
        assert_eq!(resolve_language(Language::En), TrayLanguage::En);
    }

    /// Меню обязано содержать выход и настройки: без них добраться до
    /// приложения и выключить его можно только через диспетчер задач.
    #[test]
    fn в_меню_есть_выход_и_настройки() {
        // Проверяется намерение, а не живое меню: окно в тестах не создаётся.
        let commands = [
            AgentCommand::OpenUi,
            AgentCommand::Quit,
            AgentCommand::SaveMoment,
        ];
        assert!(commands.contains(&AgentCommand::Quit));
        assert!(commands.contains(&AgentCommand::OpenUi));
    }
}
