//! Фоновый демон KVIDIA.
//!
//! В фоне работает только этот процесс: он держит трей, принимает команды от
//! окна настроек, следит за обновлениями и выполняет операции с драйвером.
//!
//! Запуск:
//!
//! ```text
//! kv-agent                обычный запуск, окно настроек можно открыть из трея
//! kv-agent --minimized    старт без окна (используется автозапуском)
//! kv-agent --client …     отправить команду агенту и выйти (служебный режим)
//! ```

//! В релизной сборке агент — фоновая программа: консольное окно ему не нужно.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anticheat;
mod autostart;
mod diagnostics;
mod display;
mod games;
mod gpu_preference;
mod handler;
mod hotkeys;
mod icon;
mod ipc;
mod notification;
mod nvapps;
mod overlay;
mod registry;
mod registry_read;
mod scheduler;
mod service;
mod state;
mod tray;
mod tweaks;
mod update;

use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use kv_core::ipc::{Request, Response};

use crate::tray::{ReportResult, TrayKey, TrayMessage};
use state::AppState;

/// Фоновый демон KVIDIA.
#[derive(Parser, Debug)]
#[command(name = "kv-agent", version, about, long_about = None)]
struct Cli {
    /// Запустить без окна настроек.
    #[arg(long)]
    minimized: bool,

    /// Не показывать значок в трее (для отладки).
    #[arg(long, hide = true)]
    no_tray: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Отправить агенту команду и выйти.
    Client {
        /// Запрос в виде JSON. Если не указан — читается из стандартного ввода.
        json: Option<String>,
    },
    /// Проверить и починить состояние автозапуска.
    FixAutostart,
    /// Применить правки реестра из отдельной elevated-копии.
    #[command(hide = true)]
    ApplyRegistry { config: String },
    /// Проверить, отвечает ли агент.
    Ping,
}

/// Флаг завершения: трей и IPC на него подписаны.
static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Просит агента завершиться.
pub fn shutdown_requested() {
    SHUTDOWN.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Запрошен ли остановку.
///
/// Проверяется главным циклом: выход может прийти и из окна настроек,
/// а не только из трея.
pub fn is_shutting_down() -> bool {
    SHUTDOWN.load(std::sync::atomic::Ordering::SeqCst)
}

fn ping_exit_code(alive: bool) -> i32 {
    if alive {
        0
    } else {
        1
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Client { json }) => return client_mode(json),
        Some(Command::ApplyRegistry { config }) => {
            let result = registry::decode_registry_config(&config)
                .and_then(|config| registry::apply(&config))
                .and_then(|applied| {
                    if applied.failed.is_empty() {
                        Ok(())
                    } else {
                        anyhow::bail!("часть правок реестра не применилась")
                    }
                });
            std::process::exit(if result.is_ok() { 0 } else { 1 });
        }
        Some(Command::FixAutostart) => {
            // Журнал нужен и здесь: без него сломанный автозапуск виден
            // только по тому, что программа не запустилась.
            kv_core::init_logging(kv_core::LogLevel::from_env()).ok();

            let state = autostart::state();
            println!("состояние: {}", state.describe());
            println!("команда: {}", autostart::command_line());

            match autostart::repair() {
                Ok(state) => {
                    println!("автозапуск {}", state.describe());
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("не удалось восстановить автозапуск: {e:#}");
                    return Err(e);
                }
            }
        }
        Some(Command::Ping) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let alive = runtime.block_on(kv_core::client::is_running_fast());
            println!(
                "агент {} (автозапуск {})",
                if alive {
                    "запущен"
                } else {
                    "не запущен"
                },
                if autostart::is_enabled() {
                    "включён"
                } else {
                    "выключен"
                }
            );
            std::process::exit(ping_exit_code(alive));
        }
        None => {}
    }

    // Окно настроек запускается отдельно — из трея или при ручном запуске.
    // Сам агент сразу уходит в фон.

    // Окна оверлея и трея должны создаваться уже в физических пикселях:
    // иначе на масштабе 125% часть окон рождается в виртуальных координатах
    // и выглядит крупнее остальных.
    kv_capture::monitor::be_dpi_aware();

    kv_core::init_logging(kv_core::LogLevel::from_env()).ok();
    // Паника в рабочем потоке иначе не оставляет следа: в релизе консоли
    // нет, а окно просто перестаёт рисоваться. Пишем её в журнал.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(panic = %info, "рабочий поток упал");
        previous_hook(info);
    }));
    tracing::info!("{}", kv_core::toolchain_banner());

    kv_core::paths::ensure_all()?;
    ipc::cleanup_stale_socket();

    // Если агент уже работает, второй экземпляр не нужен: он только
    // мешал бы. Пользователь при этом ожидает увидеть окно — покажем его.
    let already_running = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|runtime| runtime.block_on(kv_core::client::is_running_fast()))
        .unwrap_or(false);
    if already_running {
        tracing::info!("агент уже запущен — открываем окно настроек");
        let _ = launch_ui();
        return Ok(());
    }

    // Применяем настройку автозапуска из конфига при каждом старте: так
    // восстанавливается рассогласование после ручной правки реестра.
    //
    // Отдельно проверяем, что запись вообще рабочая. Windows запускает её
    // молча: если путь указывает на удалённый или пересобранный файл,
    // значок в трее просто не появится, и пользователь сходит с ума.
    let config = kv_core::config::Config::load();
    match autostart::state() {
        autostart::AutostartState::Broken(path) => {
            tracing::warn!(
                путь = %path,
                "запись автозапуска указывает на несуществующий файл — будет исправлена"
            );
            if let Err(e) = autostart::repair() {
                tracing::warn!(error = %e, "исправить автозапуск не удалось");
            }
        }
        other => tracing::info!(автозапуск = %other.describe(), "проверка автозапуска"),
    }

    if let Err(e) = autostart::set_enabled(config.general.autostart) {
        tracing::warn!(error = %e, "не удалось применить автозапуск");
    }

    // Runtime создаётся заранее: именованный канал Windows создаётся
    // внутри него, иначе канал не занимается.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    // IPC-канал занимается до значка в трее и до окна настроек: если канал
    // уже занят, значит агент работает. Этот экземпляр лишний, и второй
    // значок в трее пользователю не нужен.
    let listener = match runtime.block_on(ipc::bind()) {
        Ok(listener) => listener,
        Err(problem) => {
            tracing::warn!(error = %problem, "IPC-канал занят — второй агент не нужен");
            tracing::debug!(ошибка = %format!("{problem:#}"), "подробности ошибки IPC");
            // Окно всё же покажем: человек нажал на значок и ждёт его.
            let _ = launch_ui();
            return Ok(());
        }
    };

    // Кольцо моментов на диске живёт во временном файле и удаляется при
    // штатном выходе. После аварии файл остаётся и занимает сотни
    // мегабайт. Очистка идёт только после успешного занятия IPC, иначе
    // второй экземпляр мог бы удалить активное кольцо работающего агента.
    cleanup_replay_temp();

    // Установленный драйвер читается один раз при старте: иначе подсказка в
    // трее была бы пустой до первого обновления.
    let installed = kv_driver::installed::primary_driver().ok();
    let index = load_index();

    let state = Arc::new(AppState::new(config, index));
    *state.installed.write() = installed;
    crate::handler::cleanup_capture_folder(&state);

    runtime.block_on(async_main(state, listener, cli.no_tray, cli.minimized))
}

/// Убирает временные файлы кольца моментов, оставшиеся от прошлого запуска.
fn cleanup_replay_temp() {
    cleanup_replay_temp_in(&std::env::temp_dir());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayOwnerStatus {
    Alive,
    Gone,
    Unknown,
}

fn replay_owner_pid(name: &str) -> Option<u32> {
    let stem = name.strip_prefix("kvant-replay-")?.strip_suffix(".tmp")?;
    let (pid, sequence) = stem.split_once('-')?;
    if pid.is_empty()
        || sequence.is_empty()
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    pid.parse().ok()
}

fn replay_owner_status(pid: u32) -> ReplayOwnerStatus {
    use windows::core::HRESULT;
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: запрашиваются только сведения о процессе; дескриптор закрывается.
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            // SAFETY: дескриптор открыт этой функцией.
            unsafe {
                let _ = CloseHandle(process);
            }
            ReplayOwnerStatus::Alive
        }
        Err(error)
            if error.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            ReplayOwnerStatus::Gone
        }
        Err(_) => ReplayOwnerStatus::Unknown,
    }
}

fn cleanup_replay_temp_in(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(pid) = replay_owner_pid(name) else {
            continue;
        };
        match replay_owner_status(pid) {
            ReplayOwnerStatus::Alive => continue,
            ReplayOwnerStatus::Gone => {}
            ReplayOwnerStatus::Unknown => {
                tracing::debug!(%pid, файл = %path.display(), "владелец буфера моментов недоступен");
                continue;
            }
        }
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::info!(файл = %path.display(), "убран старый буфер моментов"),
            Err(e) => {
                tracing::warn!(error = %e, файл = %path.display(), "старый буфер моментов не удалён")
            }
        }
    }
}

/// Основной асинхронный цикл.
async fn async_main(
    state: Arc<AppState>,
    listener: interprocess::local_socket::tokio::prelude::LocalSocketListener,
    no_tray: bool,
    minimized: bool,
) -> anyhow::Result<()> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Команды из трея.
    let tray_rx = tray::init_commands();
    tokio::spawn(handle_tray_commands(
        state.clone(),
        tray_rx,
        shutdown_tx.clone(),
    ));

    // IPC для окна настроек.
    let ipc_state = state.clone();
    let mut ipc_shutdown = shutdown_rx.clone();
    let ipc_failed = shutdown_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = ipc::serve(ipc_state, listener, &mut ipc_shutdown).await {
            tracing::error!(error = %e, "IPC не запустился");
            // Без канала агент бесполезен: окно его не найдёт.
            crate::shutdown_requested();
            let _ = ipc_failed.send(true);
        }
    });

    // Поток трея живёт и при скрытом значке: настройку можно включить
    // из окна без перезапуска агента. Явный --no-tray отключает его целиком.
    if !no_tray {
        tray::spawn(state.clone());
    } else {
        tracing::info!("трей отключён параметром --no-tray");
    }

    // Окно открывается, когда программу запустили руками: человек нажал
    // на значок и ждёт окна. При запуске из автозапуска окно не нужно —
    // только значок в трее.
    //
    // Раньше здесь было наоборот, и при ручном запуске программа
    // сворачивалась в трей, оставляя пользователя без окна.
    let manual_launch = !minimized;
    if manual_launch || state.config.read().general.open_ui_on_start {
        if let Err(problem) = launch_ui() {
            tracing::warn!(error = %problem, "окно настроек не открылось");
        }
    }

    // Проверка обновлений.
    let mut schedule_shutdown = shutdown_rx.clone();
    let schedule_state = state.clone();
    tokio::spawn(async move { scheduler::run(schedule_state, &mut schedule_shutdown).await });

    // Горячие клавиши: работают, даже когда окно закрыто.
    tokio::spawn(run_hotkeys(state.clone()));

    // Оверлей: окно поверх игр с показателями.
    tokio::spawn(run_overlay(state.clone()));

    // Профили игр: настройки применяются сами, когда игра в фокусе.
    tokio::spawn(run_game_profiles(state.clone()));

    // Дисплей: откат работает даже если окно настроек закрылось.
    tokio::spawn(run_display_watchdog(state.clone()));

    // Моменты: режим решает, когда держать буфер включённым.
    tokio::spawn(run_replay_watch(state.clone()));

    // Внутриигровой оверлей: отдельный поток, потому что инжект и поиск
    // игры блокируют на секунды и не должны останавливать агент.
    {
        let hud_state = state.clone();
        let _ = std::thread::Builder::new()
            .name("kv-hook-hud".to_string())
            .spawn(move || run_hook_hud_watch(hud_state));
    }

    // Ждём завершения: либо команда из трея, либо сигнал из консоли.
    // Раньше здесь стоял только ctrl_c, из-за чего «Выход» из меню работал
    // только потому, что вызывал выход процесса напрямую.
    let mut wait = shutdown_rx.clone();
    tokio::select! {
        _ = wait.wait_for(|v| *v) => tracing::info!("агент завершается по команде"),
        _ = tokio::signal::ctrl_c() => tracing::info!("агент завершается по сигналу"),
        // Выход может прийти из окна настроек: тогда канал не тронут,
        // но общий флаг уже взведён.
        _ = async {
            while !is_shutting_down() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        } => tracing::info!("агент завершается по команде окна"),
    }

    // Сначала запрещаем новые команды и просим фоновые задачи завершиться.
    // Иначе горячие клавиши могли бы создать новый конвейер уже после
    // финализации прежнего.
    crate::shutdown_requested();
    state.close_recorder();
    let _ = shutdown_tx.send(true);
    let _recorder_commands = state.recorder_commands.clone().lock_owned().await;

    // Конвейер остаётся в состоянии до окончания финализации: операции
    // галереи продолжают видеть активный файл и его lifecycle-lock.
    let recorder = state.recorder.read().clone();
    if let Some(recorder) = recorder {
        if let Err(problem) = tokio::task::spawn_blocking(move || recorder.shutdown()).await {
            tracing::error!(error = %problem, "запись не финализирована перед выходом");
        }
    }
    *state.recorder.write() = None;

    // Даём подчинённым задачам дописать журнал и снять значок.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

/// Обрабатывает команды, пришедшие из трея.
async fn handle_tray_commands(
    state: Arc<AppState>,
    rx: std::sync::mpsc::Receiver<tray::AgentCommand>,
    shutdown: tokio::sync::watch::Sender<bool>,
) {
    // Приёмник блокирующий, поэтому переносим его в отдельный поток и
    // общаемся через канал tokio.
    let (tx, mut rx_async) = tokio::sync::mpsc::unbounded_channel::<tray::AgentCommand>();
    std::thread::spawn(move || {
        while let Ok(cmd) = rx.recv() {
            if tx.send(cmd).is_err() {
                break;
            }
        }
    });

    while let Some(cmd) = rx_async.recv().await {
        match cmd {
            tray::AgentCommand::OpenUi => {
                // Ответ должен быть виден: если окно не открылось, пользователь
                // обязан узнать об этом, а не гадать.
                match launch_ui() {
                    Ok(()) => tray::set_last_action(TrayMessage::text(TrayKey::SettingsOpened)),
                    Err(problem) => {
                        tracing::warn!(error = %problem, "окно настроек не открылось");
                        tray::set_last_action(TrayMessage::argument(
                            TrayKey::OpenSettingsFailed,
                            problem,
                        ));
                    }
                }
            }
            tray::AgentCommand::CheckUpdates => {
                tray::set_last_action(TrayMessage::text(TrayKey::CheckingUpdates));
                let state = state.clone();
                tokio::spawn(async move {
                    match scheduler::check_once(&state).await {
                        Ok(Some(entry)) => tray::set_last_action(TrayMessage::argument(
                            TrayKey::DriverAvailable,
                            entry.version,
                        )),
                        Ok(None) => tray::set_last_action(TrayMessage::text(TrayKey::NoUpdates)),
                        Err(e) => {
                            tracing::warn!(error = %e, "ручная проверка обновлений не удалась");
                            tray::set_last_action(TrayMessage::text(TrayKey::UpdateCheckFailed));
                        }
                    }
                });
            }
            tray::AgentCommand::SaveMoment => {
                // Момент сохраняется тем же путём, что и из окна настроек:
                // один обработчик на всех, иначе поведение разойдётся.
                let response = crate::handler::dispatch(
                    &state,
                    kv_core::ipc::Request::SaveMoment { seconds: None },
                )
                .await;
                match response {
                    kv_core::ipc::Response::Saved { path, .. } => {
                        tracing::info!(файл = %path, "момент сохранён");
                        tray::set_last_action(TrayMessage::text(TrayKey::MomentSaved));
                    }
                    kv_core::ipc::Response::Error { message } => {
                        tracing::warn!(%message, "момент не сохранён");
                        tray::set_last_action(TrayMessage::Raw(message));
                    }
                    _ => tray::set_last_action(TrayMessage::text(TrayKey::MomentSaved)),
                }
            }
            tray::AgentCommand::SetRecording(active) => {
                let response = crate::handler::dispatch(
                    &state,
                    kv_core::ipc::Request::SetRecording { active, hook: None },
                )
                .await;
                report(&response, TrayKey::Recording);
            }
            tray::AgentCommand::SetReplay(active) => {
                let response = crate::handler::dispatch(
                    &state,
                    kv_core::ipc::Request::SetReplay {
                        active,
                        silent: false,
                        hook: None,
                    },
                )
                .await;
                report(&response, TrayKey::Moments);
            }
            tray::AgentCommand::SetOverlay(active) => {
                *state.overlay_visible.write() = active;
                let response = crate::handler::dispatch(
                    &state,
                    kv_core::ipc::Request::SetOverlay { visible: active },
                )
                .await;
                report(&response, TrayKey::Overlay);
            }
            tray::AgentCommand::SetTrayIcon(active) => {
                tracing::info!(active, "значок в трее");
                tray::set_last_action(TrayMessage::text(if active {
                    TrayKey::TrayIconOn
                } else {
                    TrayKey::TrayIconOff
                }));
            }
            tray::AgentCommand::SetAutostart(active) => {
                let _transaction = state.config_transaction.lock();
                let previous = state.config.read().general.autostart;
                match autostart::set_enabled(active) {
                    Ok(()) => {
                        state.config.write().general.autostart = active;
                        if let Err(error) = state.save_config() {
                            state.config.write().general.autostart = previous;
                            if let Err(rollback) = autostart::set_enabled(previous) {
                                tracing::error!(error = %rollback, "не удалось откатить автозапуск");
                            }
                            tracing::warn!(error = %error, "не удалось сохранить автозапуск");
                            tray::set_last_action(TrayMessage::argument(
                                TrayKey::AutostartSaveFailed,
                                error.to_string(),
                            ));
                        } else {
                            tracing::info!(active, "автозапуск");
                            tray::set_last_action(TrayMessage::text(if active {
                                TrayKey::AutostartOn
                            } else {
                                TrayKey::AutostartOff
                            }));
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "не удалось изменить автозапуск");
                        tray::set_last_action(TrayMessage::argument(
                            TrayKey::AutostartChangeFailed,
                            e.to_string(),
                        ));
                    }
                }
            }
            tray::AgentCommand::RepairAutostart => match autostart::repair() {
                Ok(state_now) => {
                    tracing::info!(состояние = %state_now.describe(), "автозапуск восстановлен");
                    tray::set_last_action(TrayMessage::Autostart(state_now));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "автозапуск восстановить не удалось");
                    tray::set_last_action(TrayMessage::argument(
                        TrayKey::AutostartRepairFailed,
                        e.to_string(),
                    ));
                }
            },
            tray::AgentCommand::Quit => {
                let _ = state.save_config();

                // Выход должен закрывать программу целиком: окно настроек
                // без агента бесполезно, а оставлять его на экране значит
                // оставить висящее окно с ошибкой.
                close_ui();

                shutdown_requested();
                let _ = shutdown.send(true);
                // Возврат из функции: главный цикл заметит сигнал и завершится
                // штатно, чтобы значок исчез, а журнал дописался.
            }
        }
    }
}

/// Держит горячие клавиши и выполняет их действия.
///
/// Клавиши перерегистрируются, когда меняются настройки: пользователь может
/// перебить сочетание прямо в окне, и оно должно заработать сразу.
async fn run_hotkeys(state: Arc<AppState>) {
    let (outbox, mut actions) = tokio::sync::mpsc::unbounded_channel::<hotkeys::Action>();
    let mut settings = state.hotkey_config.subscribe();

    // Текущая регистрация живёт здесь: пока она есть, сочетания заняты.
    let registration = hotkeys::register(&settings.borrow().clone(), outbox.clone());
    *state.hotkeys_status.write() = registration.status;
    let mut current = registration.hotkeys;
    // Регистрация должна жить: пока она есть, сочетания заняты.
    let _ = &current;

    loop {
        tokio::select! {
            action = actions.recv() => {
                let Some(action) = action else { break };
                handle_hotkey(&state, action).await;
            }
            changed = settings.changed() => {
                if changed.is_err() {
                    break;
                }
                let config = settings.borrow_and_update().clone();

                // Старая регистрация снимается, новая занимает место.
                drop(current.take());
                let registration = hotkeys::register(&config, outbox.clone());
                *state.hotkeys_status.write() = registration.status;
                current = registration.hotkeys;
                let _ = &current;
            }
        }
    }
}

/// Держит оверлей и обновляет его показатели.
///
/// Показатели собираются здесь, а не в окне: окно только рисует то, что
/// ему дали. Так оверлей остаётся лёгким, а данные для него берутся из
/// драйвера, а не с экрана.
async fn run_overlay(state: Arc<AppState>) {
    // Счётчики производительности не поднимаются вместе с приложением:
    // их включают вручную. Флаг мог остаться с прошлого сеанса — тогда его
    // надо снять до создания окон, иначе настройка снова покажет мониторинг
    // сразу после запуска.
    {
        let _transaction = state.config_transaction.lock();
        let mut config = state.config.write();
        if config.overlay.metrics {
            config.overlay.metrics = false;
            drop(config);
            if let Err(e) = state.save_config() {
                tracing::warn!(error = %e, "не удалось сохранить настройку счётчиков");
            }
        }
    }

    let config = state.config.read().overlay.clone();

    // Окно создаётся один раз: показывается и прячется по требованию.
    let Some(window) = overlay::Overlay::start(config.clone()) else {
        tracing::warn!("оверлей не создался");
        return;
    };

    // Оверлей по умолчанию не попадает в запись: он нужен для наблюдения,
    // а не для того, чтобы попасть в файл.
    window.set_excluded_from_capture(!config.record_in_capture);
    *state.overlay.write() = Some(Arc::new(window));

    // Показатели видеокарты собирает отдельный поток: библиотека NVML
    // хранит сырые указатели и не умеет переезжать между потоками.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<overlay::MetricLine>>();
    let gpu_state = state.clone();
    std::thread::Builder::new()
        .name("kv-metrics".to_string())
        .spawn(move || {
            let monitor = kv_nvapi::Monitor::new().ok();
            let mut system = SystemTelemetry::new();
            // Имя карты не меняется: спрашиваем его один раз, а не на
            // каждом обороте вместе с показателями.
            let mut gpu_name = String::new();
            if monitor.is_none() {
                tracing::warn!("NVML не ответила: показатели видеокарты недоступны");
            } else if let Some(monitor) = monitor.as_ref() {
                // Сведения о карте нужны для рекомендаций по записи: без них
                // подсказка была бы общей для всех.
                let info = monitor.info().clone();
                gpu_name = info.name.clone();
                let vram = monitor.stats().vram_total_mb;
                *gpu_state.gpu.write() = vec![kv_core::ipc::GpuInfo {
                    index: info.index,
                    name: info.name,
                    vendor: "NVIDIA".to_string(),
                    bus_id: info.bus_id,
                    vram_mb: vram,
                    driver_version: info.driver_version,
                    is_integrated: false,
                }];
            }
            loop {
                let mut lines = system.metrics();
                lines.extend(collect_gpu_metrics(monitor.as_ref()));
                if tx.send(lines).is_err() {
                    break;
                }
                // Живые цифры: оверлей показывает их, не опрашивая агента.
                if let Some(monitor) = monitor.as_ref() {
                    *gpu_state.telemetry.write() = Some(monitor.stats().telemetry(0, &gpu_name));
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        })
        .ok();

    // Канал действий панели: по нему приходят щелчки по кнопкам.
    let (actions_tx, mut actions_rx) = tokio::sync::mpsc::unbounded_channel::<overlay::Action>();
    overlay::set_actions(actions_tx);

    let action_state = state.clone();
    tokio::spawn(async move {
        while let Some(action) = actions_rx.recv().await {
            apply_overlay_action(&action_state, action).await;
        }
    });

    let mut previous_frames = 0u64;
    let mut previous_at = std::time::Instant::now();
    // Счётчик кадров игры: включается вместе с окном показателей.
    let mut present: Option<kv_capture::present::PresentCounter> = None;
    let mut game_fps = GameFps::default();
    // Что показывается сейчас: окна переключаются только при изменении,
    // иначе система лишний раз перерисовывала бы их.
    let mut metrics_shown = false;
    let mut indicator_shown = false;
    let mut indicator_corner = state.config.read().overlay.indicator_corner;
    let mut capture_excluded = !state.config.read().overlay.record_in_capture;
    let mut overlay_monitor = state.config.read().overlay.monitor;

    while let Some(gpu) = rx.recv().await {
        let overlay_now = state.config.read().overlay.clone();
        let want_metrics = overlay_now.metrics;
        // Настоящий FPS нужен и окну показателей, и внутриигровому HUD,
        // и большому оверлею с графиком кадров.
        let want_counter = want_metrics || overlay_now.hook_hud || *state.big_overlay.read();

        // Трассировка живёт только пока показываются показатели: она
        // забирает системные ресурсы, и держать её постоянно незачем.
        if want_counter {
            if present.is_none() {
                match kv_capture::present::PresentCounter::start() {
                    Ok(counter) => present = Some(counter),
                    Err(e) => tracing::warn!(error = %e, "счётчик кадров не запустился"),
                }
            }
        } else if present.is_some() {
            present = None;
        }

        let mut lines = collect_frame_metrics(
            &state,
            present.as_ref(),
            &mut game_fps,
            &mut previous_frames,
            &mut previous_at,
        );
        lines.extend(gpu);

        let overlay_config = state.config.read().overlay.clone();
        let recording = recording_state(&state);

        // Внутриигровой оверлей получает те же строки, что и окно
        // показателей. Он живёт в процессе игры, поэтому данные едут
        // через общий блок управления.
        if overlay_config.hook_hud {
            if let Some(hud) = state.hook_hud.read().as_ref() {
                let hud_lines: Vec<(String, String)> = lines
                    .iter()
                    .map(|line| (line.label.clone(), line.value.clone()))
                    .collect();
                let cross = &overlay_config.crosshair;
                let style = match cross.style {
                    kv_core::config::CrosshairStyle::Cross => 0,
                    kv_core::config::CrosshairStyle::Dot => 1,
                    kv_core::config::CrosshairStyle::Circle => 2,
                    kv_core::config::CrosshairStyle::CrossDot => 3,
                };
                hud.update(
                    &overlay_config.metrics_title,
                    &hud_lines,
                    overlay_config.metrics_scale,
                    overlay_config.metrics_opacity,
                    hud_position(overlay_config.metrics_place),
                    kv_capture::hook::HudRecording {
                        active: recording.active,
                        paused: recording.paused,
                        replay: recording.replay,
                        elapsed: recording.elapsed,
                    },
                    overlay_config.record_in_capture,
                    kv_capture::hook::HudCrosshair {
                        enabled: cross.enabled,
                        style,
                        size: cross.size,
                        thickness: cross.thickness,
                        gap: cross.gap,
                        color: crosshair_color(&cross.color),
                        outline: cross.outline,
                        opacity: cross.opacity,
                    },
                );

                // Живой фильтр правит сам кадр игры теми же настройками
                // цвета, что и запись (включая пресет). Включается отдельной
                // галочкой и только вместе с цветокоррекцией.
                let color = state.config.read().color.clone();
                let adjust = crate::handler::color_adjust(&color);
                hud.set_filter(kv_capture::hook::HudFilter {
                    enabled: overlay_config.hook_filter && color.enabled,
                    brightness: adjust.brightness,
                    contrast: adjust.contrast,
                    saturation: adjust.saturation,
                    gamma: adjust.gamma,
                    temperature: adjust.temperature,
                });
            }
        }

        if let Some(window) = state.overlay.read().clone() {
            let color = state.config.read().color.clone();

            // Галочку «попадает в запись» можно снять на ходу: окно
            // переключается без перезапуска агента.
            let want_excluded = !overlay_config.record_in_capture;
            if want_excluded != capture_excluded {
                capture_excluded = want_excluded;
                window.set_excluded_from_capture(want_excluded);
            }

            // Монитор могли поменять: окна переезжают целиком. Новое
            // положение панели сохраняется, иначе после перезапуска она
            // вернулась бы на прежнее место.
            if overlay_config.monitor != overlay_monitor {
                overlay_monitor = overlay_config.monitor;
                let position = window.set_monitor(overlay_monitor, overlay_config.indicator_corner);
                let _transaction = state.config_transaction.lock();
                state.config.write().overlay.panel_position = Some(position);
                if let Err(e) = state.save_config() {
                    tracing::warn!(error = %e, "не удалось сохранить положение панели");
                }
            }

            // Панель перетащили мышью: запоминаем, чтобы она осталась там же
            // и после перезапуска агента.
            if let Some(position) = overlay::take_panel_position() {
                let _transaction = state.config_transaction.lock();
                let changed = state.config.read().overlay.panel_position != Some(position);
                if changed {
                    {
                        let mut config = state.config.write();
                        config.overlay.panel_position = Some(position);
                        // Перетаскивание — это и есть выбор ручного места.
                        config.overlay.dock = kv_core::config::OverlayDock::Manual;
                    }
                    if let Err(e) = state.save_config() {
                        tracing::warn!(error = %e, "не удалось сохранить положение панели");
                    }
                    overlay::set_config(state.config.read().overlay.clone());
                }
            }

            // Показатели перетащили с Alt: запоминаем место и переводим
            // окно в ручной режим.
            if let Some(position) = overlay::take_metrics_position() {
                let _transaction = state.config_transaction.lock();
                {
                    let mut config = state.config.write();
                    config.overlay.metrics_position = Some(position);
                    config.overlay.metrics_place = kv_core::config::MetricsPlace::Manual;
                }
                if let Err(e) = state.save_config() {
                    tracing::warn!(error = %e, "не удалось сохранить положение показателей");
                }
                overlay::set_config(state.config.read().overlay.clone());
            }

            window.set_content(overlay::Content {
                metrics: lines,
                recording: recording.clone(),
                filters_open: window.filters_open(),
                filters: kv_core::config::FILTERS
                    .iter()
                    .map(|(name, title)| ((*name).to_string(), (*title).to_string()))
                    .collect(),
                adjust: (
                    color.brightness,
                    color.contrast,
                    color.saturation,
                    color.gamma,
                    color.temperature,
                ),
                filter: color.filter.clone(),
            });

            // Счётчики производительности — отдельное окно: панель может
            // перекрывать игру целиком, а цифры должны читаться всегда.
            if want_metrics != metrics_shown {
                window.set_metrics_visible(want_metrics);
                metrics_shown = want_metrics;
            }

            // Индикатор записи: зелёная точка и время в углу. Показывается,
            // только когда идёт запись.
            let want_indicator = overlay_config.indicator && recording.active;
            if want_indicator != indicator_shown {
                window.set_indicator_visible(want_indicator);
                indicator_shown = want_indicator;
            }

            // Угол могли поменять в настройках: окно переезжает.
            if overlay_config.indicator_corner != indicator_corner {
                indicator_corner = overlay_config.indicator_corner;
                window.place_indicator(indicator_corner, overlay_config.monitor);
            }
        }
    }
}

/// Состояние записи для панели оверлея.
///
/// Панель должна показывать, идёт ли запись и сколько она идёт: иначе
/// не видно, что запись вообще идёт.
fn recording_state(state: &Arc<AppState>) -> overlay::Recording {
    let active = *state.recording.read();
    let elapsed = if active { state.recording_elapsed() } else { 0 };

    let file = state
        .recorder
        .read()
        .as_ref()
        .and_then(|recorder| recorder.current_file())
        .map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();

    overlay::Recording {
        active,
        paused: state.recording_is_paused(),
        elapsed,
        file,
        replay: *state.replay.read(),
    }
}

/// Переключает окно счётчиков производительности.
///
/// Флажок в настройках — та же самая видимость: если менять только окно,
/// интерфейс показывал бы одно, а на экране было бы другое.
fn toggle_metrics(state: &Arc<AppState>) {
    let Some(window) = state.overlay.read().clone() else {
        return;
    };
    let visible = !window.metrics_visible();
    window.set_metrics_visible(visible);

    let _transaction = state.config_transaction.lock();
    state.config.write().overlay.metrics = visible;
    if let Err(e) = state.save_config() {
        tracing::warn!(error = %e, "не удалось сохранить настройку счётчиков");
    }
    overlay::set_config(state.config.read().overlay.clone());

    tray::set_last_action(TrayMessage::text(if visible {
        TrayKey::MetricsShown
    } else {
        TrayKey::MetricsHidden
    }));
}

/// Применяет действие панели оверлея.
///
/// Действие меняет настройки и, если идёт запись, применяется к ней
/// сразу: пользователь видит результат, не перезаписывая файл.
async fn apply_overlay_action(state: &Arc<AppState>, action: overlay::Action) {
    use overlay::{Action, AdjustKind};

    match action {
        Action::ToggleRecording => {
            let active = !*state.recording.read();
            let response =
                crate::handler::dispatch(state, Request::SetRecording { active, hook: None }).await;
            report(&response, TrayKey::Recording);
        }
        Action::TogglePause => {
            let paused = !state.recording_is_paused();
            let response =
                crate::handler::dispatch(state, Request::SetRecordingPaused { paused }).await;
            report(&response, TrayKey::Pause);
        }
        Action::SaveOverlayClip => {
            if !*state.replay.read() {
                if state.config.read().replay.mode != kv_core::config::ReplayMode::Manual {
                    tray::set_last_action(TrayMessage::text(TrayKey::AutomaticMoments));
                    return;
                }
                let was_recording = *state.recording.read();
                let response = crate::handler::dispatch(
                    state,
                    Request::SetReplay {
                        active: true,
                        silent: false,
                        hook: None,
                    },
                )
                .await;
                report(&response, TrayKey::Moments);
                if was_recording {
                    tray::set_last_action(TrayMessage::text(
                        TrayKey::RecordingStoppedMomentsEnabled,
                    ));
                }
                return;
            }
            let seconds = state.config.read().replay.overlay_clip_seconds.max(1);
            let response = crate::handler::dispatch(state, Request::SaveHighlight { seconds }).await;
            report(&response, TrayKey::Moment);
        }
        Action::OpenFolder => {
            let response = crate::handler::dispatch(state, Request::OpenCapturesFolder).await;
            report(&response, TrayKey::CapturesFolder);
        }
        Action::ToggleMetrics => toggle_metrics(state),
        Action::ToggleFilters => {
            if let Some(window) = state.overlay.read().clone() {
                let open = !window.filters_open();
                window.set_filters_open(open);
                window.set_visible(true);
                *state.overlay_visible.write() = true;
                tray::set_last_action(TrayMessage::text(if open {
                    TrayKey::FiltersShown
                } else {
                    TrayKey::FiltersHidden
                }));
            }
        }
        Action::Filter(name) => {
            let _transaction = state.config_transaction.lock();
            {
                let mut config = state.config.write();
                config.color.filter = name.clone();
                config.color.enabled = true;
            }
            if let Err(problem) = state.save_config() {
                tracing::warn!(error = %problem, "настройки цвета не сохранились");
            }
            tracing::info!(filter = %name, "фильтр выбран");
        }
        Action::Adjust(kind, delta) => {
            let _transaction = state.config_transaction.lock();
            let mut config = state.config.write();
            let color = &mut config.color;
            match kind {
                AdjustKind::Brightness => {
                    color.brightness = (color.brightness + delta).clamp(-1.0, 1.0)
                }
                AdjustKind::Contrast => color.contrast = (color.contrast + delta).clamp(0.0, 3.0),
                AdjustKind::Saturation => {
                    color.saturation = (color.saturation + delta).clamp(0.0, 3.0)
                }
                AdjustKind::Gamma => color.gamma = (color.gamma + delta).clamp(0.5, 2.5),
                AdjustKind::Temperature => {
                    color.temperature = (color.temperature + delta).clamp(-1.0, 1.0)
                }
            }
            color.enabled = true;
            drop(config);
            if let Err(problem) = state.save_config() {
                tracing::warn!(error = %problem, "настройки цвета не сохранились");
            }
        }
    }

    // Запись, если идёт, должна показать новое сразу.
    let color = state.config.read().color.clone();
    let adjust = crate::handler::color_adjust(&color);

    if let Some(recorder) = state.recorder.read().clone() {
        if let Err(problem) = recorder.request(kv_capture::recorder::Request::Adjust(adjust)) {
            tracing::warn!(error = %problem, "правки не дошли до записи");
        }
    }
}

/// Замер частоты кадров по счётчику показов.
///
/// Счётчик только растёт, а частота — это разница за интервал. Отдельная
/// структура нужна потому, что окно на экране может смениться: тогда
/// прошлое значение относится к другому процессу и не годится.
#[derive(Default)]
struct GameFps {
    pid: Option<u32>,
    count: u64,
    at: Option<std::time::Instant>,
    /// Последняя измеренная частота: между пакетами ETW её держим, иначе
    /// цифра на один тик падала бы в ноль.
    last: f64,
    last_at: Option<std::time::Instant>,
}

impl GameFps {
    fn update(&mut self, pid: u32, count: u64, now: std::time::Instant) -> f64 {
        let elapsed = self
            .at
            .map(|at| now.duration_since(at).as_secs_f64())
            .unwrap_or(0.0);
        let same_process = self.pid == Some(pid);
        // При смене окна прошлый счётчик не переходит на новое: иначе
        // первая же цифра была бы выдуманной.
        let delta = if same_process {
            count.saturating_sub(self.count)
        } else {
            0
        };
        if !same_process {
            self.last = 0.0;
            self.last_at = None;
        }

        self.pid = Some(pid);
        self.count = count;
        self.at = Some(now);

        if delta > 0 && elapsed > 0.0 {
            self.last = delta as f64 / elapsed;
            self.last_at = Some(now);
            return self.last;
        }

        // События трассировки приходят пачками: если за тик новых кадров
        // не было, показываем последнее измерение, пока оно не устарело.
        match self.last_at {
            Some(at) if now.duration_since(at) <= std::time::Duration::from_secs(2) => self.last,
            _ => 0.0,
        }
    }

    /// Сбрасывает измерение, когда игра перестала быть активным окном.
    fn forget(&mut self) {
        self.pid = None;
        self.count = 0;
        self.at = None;
        self.last = 0.0;
        self.last_at = None;
    }
}

/// Системные показатели: процессор и оперативная память.
struct SystemTelemetry {
    system: sysinfo::System,
    components: sysinfo::Components,
    components_at: std::time::Instant,
}

impl SystemTelemetry {
    fn new() -> Self {
        let mut system = sysinfo::System::new();
        system.refresh_cpu_all();
        system.refresh_memory();
        Self {
            system,
            components: sysinfo::Components::new_with_refreshed_list(),
            components_at: std::time::Instant::now(),
        }
    }

    fn metrics(&mut self) -> Vec<overlay::MetricLine> {
        let config = overlay::config().unwrap_or_default();
        self.system.refresh_cpu_all();
        self.system.refresh_memory();

        // Датчики температуры опрашиваются через WMI и стоят дороже
        // остальных цифр: обновляем их раз в две секунды.
        if self.components_at.elapsed() >= std::time::Duration::from_secs(2) {
            self.components.refresh(true);
            self.components_at = std::time::Instant::now();
        }

        let mut lines = Vec::new();
        if config.show_cpu_usage {
            lines.push(overlay::MetricLine {
                label: "CPU".to_string(),
                value: format!("{:.0}%", self.system.global_cpu_usage()),
            });
        }
        if config.show_cpu_clock {
            let frequency = self
                .system
                .cpus()
                .first()
                .map(|cpu| cpu.frequency())
                .unwrap_or(0);
            lines.push(overlay::MetricLine {
                label: "CPU MHz".to_string(),
                value: format!("{frequency} MHz"),
            });
        }
        if config.show_cpu_temp {
            let temperature = self
                .components
                .iter()
                .filter_map(|component| component.temperature())
                .filter(|value| value.is_finite() && *value > 0.0)
                .reduce(f32::max);
            lines.push(overlay::MetricLine {
                label: "CPU °C".to_string(),
                value: temperature
                    .map(|value| format!("{value:.0} °C"))
                    .unwrap_or_else(|| "—".to_string()),
            });
        }
        if config.show_ram {
            let total = self.system.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
            let used = self.system.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
            lines.push(overlay::MetricLine {
                label: "RAM".to_string(),
                value: format!("{used:.1} / {total:.0} GB"),
            });
        }
        lines
    }
}

/// Показатели кадров: их считает игра, а если её нет — кодировщик.
fn collect_frame_metrics(
    state: &Arc<AppState>,
    present: Option<&kv_capture::present::PresentCounter>,
    game: &mut GameFps,
    previous_frames: &mut u64,
    previous_at: &mut std::time::Instant,
) -> Vec<overlay::MetricLine> {
    let config = state.config.read().overlay.clone();
    let mut lines = Vec::new();

    let frames = state
        .recorder
        .read()
        .as_ref()
        .map(|recorder| {
            recorder
                .counters()
                .frames
                .load(std::sync::atomic::Ordering::Relaxed)
        })
        .unwrap_or(0);

    let now = std::time::Instant::now();
    let elapsed = now.duration_since(*previous_at).as_secs_f64();
    let encoded_fps = if elapsed > 0.0 {
        (frames.saturating_sub(*previous_frames)) as f64 / elapsed
    } else {
        0.0
    };
    *previous_frames = frames;
    *previous_at = now;

    // Настоящая частота кадров: сколько раз игра показала кадр. Пока
    // показов нет (рабочий стол, свёрнутая игра), остаётся частота
    // кодировщика — она полезна, когда идёт запись.
    let fps = match (present, foreground_pid()) {
        (Some(counter), Some(pid)) => {
            let count = counter.count(pid);
            let measured = game.update(pid, count, now);
            if count > 0 {
                measured
            } else {
                encoded_fps
            }
        }
        _ => {
            game.forget();
            encoded_fps
        }
    };

    if config.show_fps {
        lines.push(overlay::MetricLine {
            label: "FPS".to_string(),
            value: if fps > 0.0 {
                format!("{fps:.0}")
            } else {
                "—".to_string()
            },
        });
    }
    if config.show_frametime {
        lines.push(overlay::MetricLine {
            label: "FRAME".to_string(),
            value: if fps > 0.0 {
                format!("{:.2} ms", 1000.0 / fps)
            } else {
                "—".to_string()
            },
        });
    }

    // 1% low и интервалы кадров считаются по тем же меткам Present, что и
    // FPS. Интервалы уезжают в окно оверлея для графика, а 1% low — ещё и
    // строкой в счётчики и внутриигровой HUD.
    let mut low = 0.0f32;
    let mut frame_times = Vec::new();
    if let (Some(counter), Some(pid)) = (present, foreground_pid()) {
        if counter.count(pid) > 0 {
            low = counter.one_percent_low(pid).unwrap_or(0.0) as f32;
            frame_times = counter.recent_intervals(pid, 120);
        }
    }
    *state.frame_stats.write() = if frame_times.is_empty() {
        None
    } else {
        Some(kv_core::ipc::FrameStats {
            low_fps: low,
            frame_times_ms: frame_times,
        })
    };

    if config.show_low {
        lines.push(overlay::MetricLine {
            label: "1% LOW".to_string(),
            value: if low > 0.0 {
                format!("{low:.0}")
            } else {
                "—".to_string()
            },
        });
    }

    lines
}

/// Показатели видеокарты: их знает драйвер.
fn collect_gpu_metrics(monitor: Option<&kv_nvapi::Monitor>) -> Vec<overlay::MetricLine> {
    let Some(monitor) = monitor else {
        return Vec::new();
    };

    let config = overlay::config().unwrap_or_default();
    let stats = monitor.stats();
    let mut lines = Vec::new();

    if config.show_gpu_usage {
        lines.push(overlay::MetricLine {
            label: "GPU".to_string(),
            value: format!("{}%", stats.gpu_percent),
        });
    }
    if config.show_gpu_temp {
        lines.push(overlay::MetricLine {
            label: "GPU °C".to_string(),
            value: format!("{} °C", stats.temperature_c),
        });
    }
    if config.show_vram {
        lines.push(overlay::MetricLine {
            label: "VRAM".to_string(),
            value: format!("{} / {} MiB", stats.vram_used_mb, stats.vram_total_mb),
        });
    }
    if config.show_gpu_power {
        lines.push(overlay::MetricLine {
            label: "POWER".to_string(),
            value: format!("{} W", stats.power_watts),
        });
    }
    if config.show_gpu_fan {
        lines.push(overlay::MetricLine {
            label: "FAN".to_string(),
            value: format!("{}%", stats.fan_percent),
        });
    }
    if config.show_gpu_clock {
        lines.push(overlay::MetricLine {
            label: "GPU MHz".to_string(),
            value: format!("{} MHz", stats.gpu_clock_mhz),
        });
    }
    if config.show_mem_clock {
        lines.push(overlay::MetricLine {
            label: "MEM MHz".to_string(),
            value: format!("{} MHz", stats.mem_clock_mhz),
        });
    }

    lines
}

/// Заголовок окна, которое сейчас на экране.
///
/// Именно по нему узнаётся игра: у игр окна с названием, а у программ —
/// с названием документа.
pub fn foreground_title() -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

    // SAFETY: дескриптор окна настоящий.
    let handle = unsafe { GetForegroundWindow() };
    if handle.0.is_null() {
        return None;
    }

    let mut buffer = [0u16; 512];
    // SAFETY: буфер живой, окно настоящее.
    let length = unsafe { GetWindowTextW(handle, &mut buffer) };
    if length <= 0 {
        return None;
    }

    Some(String::from_utf16_lossy(&buffer[..length as usize]))
}

/// Процесс окна, которое сейчас на экране.
///
/// По нему считаются кадры игры: события Present приходят с её процесса.
pub fn foreground_pid() -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    // SAFETY: дескриптор окна настоящий; идентификатор процесса — обычное
    // значение, его можно читать без дополнительных условий.
    let handle = unsafe { GetForegroundWindow() };
    if handle.0.is_null() {
        return None;
    }

    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(handle, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

/// Полный путь к файлу процесса, окно которого сейчас на экране.
fn foreground_path() -> Option<String> {
    process_path(foreground_pid()?)
}

/// Идентификаторы и пути запущенных процессов.
///
/// Нужны и моментам (игра работает, даже когда её окно не в фокусе), и
/// выбору цели для DLL-режима.
fn running_processes() -> Vec<(u32, String)> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut processes = Vec::new();
    // SAFETY: снимок процессов закрывается ниже.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return processes;
    };

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: структура инициализирована, снимок живой.
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while next {
        if entry.th32ProcessID != 0 {
            if let Some(path) = process_path(entry.th32ProcessID) {
                processes.push((entry.th32ProcessID, path));
            }
        }
        // SAFETY: снимок и структура те же, что и выше.
        next = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }

    // SAFETY: дескриптор снимка больше не нужен.
    let _ = unsafe { CloseHandle(snapshot) };
    processes
}

fn running_process_paths() -> Vec<String> {
    running_processes()
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

/// Запущенная игра из установленных лаунчеров.
///
/// Нужна DLL-режиму, когда пользователь не указал игру вручную: кадры
/// всё равно надо у кого-то забирать. Список строится по манифестам
/// лаунчеров, поэтому обход дисков не нужен.
pub fn running_game() -> Option<(u32, String)> {
    let watch = GameWatch::scan();
    for (pid, path) in running_processes() {
        if pid == std::process::id() {
            continue;
        }
        if let Some(title) = watch.location_title(&path) {
            return Some((pid, title.to_string()));
        }
    }

    // Игра без лаунчера: подходит полноэкранное окно, которое не
    // принадлежит браузеру или плееру.
    let pid = foreground_pid()?;
    let title = foreground_title()?;
    let path = process_path(pid);
    let exe = path
        .as_deref()
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str());
    if fullscreen_app() && !is_known_non_game(exe) {
        return Some((pid, title));
    }
    None
}

/// Полный путь к файлу процесса.
pub(crate) fn process_path(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: права только на чтение сведений о процессе.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;

    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: буфер живой, размер соответствует буферу.
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    };
    // SAFETY: дескриптор получен выше и больше не нужен.
    let _ = unsafe { CloseHandle(process) };

    result.ok()?;
    Some(String::from_utf16_lossy(&buffer[..size as usize]))
}

/// Полноэкранное приложение на экране.
///
/// Так ловятся игры, которых нет в лаунчерах и профилях: они занимают экран
/// целиком, и Windows сообщает об этом отдельным состоянием.
pub fn fullscreen_app() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};

    // SAFETY: функция только читает состояние сеанса.
    matches!(
        unsafe { SHQueryUserNotificationState() },
        Ok(state) if state == QUNS_RUNNING_D3D_FULL_SCREEN
    )
}

fn session_fullscreen_for(pid: u32, foreground: Option<u32>, fullscreen: bool) -> bool {
    fullscreen && foreground == Some(pid)
}

pub fn fullscreen_for_process(pid: u32) -> bool {
    kv_capture::hook::window_looks_fullscreen(pid)
        || session_fullscreen_for(pid, foreground_pid(), fullscreen_app())
}

/// Программы, которые тоже бывают на весь экран, но играми не являются.
fn is_known_non_game(exe: Option<&str>) -> bool {
    const NOT_GAMES: &[&str] = &[
        "chrome.exe",
        "msedge.exe",
        "firefox.exe",
        "opera.exe",
        "brave.exe",
        "vivaldi.exe",
        "vlc.exe",
        "mpv.exe",
        "mpc-hc.exe",
        "mpc-hc64.exe",
        "mpc-be.exe",
        "mpc-be64.exe",
        "potplayermini.exe",
        "potplayermini64.exe",
        "video.ui.exe",
        "explorer.exe",
        "kv-ui.exe",
        "kvant.exe",
        "zoom.exe",
        "teams.exe",
        "ms-teams.exe",
        "discord.exe",
    ];

    let Some(exe) = exe else {
        return false;
    };
    NOT_GAMES.iter().any(|name| name.eq_ignore_ascii_case(exe))
}

/// Что сейчас с игрой на экране.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GameState {
    /// Игры нет.
    Idle,
    /// Игра запущена; внутри — название для журнала и проверки исключений.
    Running(String),
    /// Игра запущена, но пользователь выключил в ней моменты.
    Excluded,
}

/// Попадает ли игра под исключение.
///
/// Сравнение по части названия: заголовки окон обрастают приставками,
/// а список хранит короткое название из лаунчера.
fn is_excluded(title: &str, excluded: &[String]) -> bool {
    let title = title.to_lowercase();
    excluded.iter().any(|game| {
        let game = game.trim().to_lowercase();
        !game.is_empty() && title.contains(&game)
    })
}

/// Список игр для определения «на экране игра».
///
/// Хранятся только каталоги установки: процесс игры запускается из её
/// каталога, а чтение манифестов лаунчеров не требует обхода дисков.
#[derive(Default, Clone)]
struct GameWatch {
    /// Каталог установки (строчными) и название игры.
    locations: Vec<(String, String)>,
}

impl GameWatch {
    fn scan() -> Self {
        Self {
            locations: games::installed_locations()
                .into_iter()
                .filter(|game| !game.path.is_empty())
                .map(|game| (game.path.to_lowercase(), game.title))
                .collect(),
        }
    }

    /// Что происходит с игрой в окне на экране.
    fn find(
        &self,
        title: &str,
        path: Option<&str>,
        profiles: &[kv_core::config::GameProfile],
        fullscreen: bool,
        excluded: &[String],
    ) -> GameState {
        // Профиль игры — самый точный признак: пользователь сам указал
        // название, и оно сравнивается с заголовком окна.
        if let Some(profile) = profiles.iter().find(|profile| profile.matches(title)) {
            return if is_excluded(&profile.title, excluded) || is_excluded(title, excluded) {
                GameState::Excluded
            } else {
                GameState::Running(profile.title.clone())
            };
        }

        if let Some(game) = path.and_then(|path| self.location_title(path)) {
            return if is_excluded(game, excluded) {
                GameState::Excluded
            } else {
                GameState::Running(game.to_string())
            };
        }

        // Запасной признак: полноэкранное приложение. Браузеры и плееры
        // тоже умеют занимать весь экран, поэтому они исключены.
        let exe = path
            .and_then(|path| std::path::Path::new(path).file_name())
            .and_then(|name| name.to_str());
        if fullscreen && !is_known_non_game(exe) {
            return if is_excluded(title, excluded) {
                GameState::Excluded
            } else {
                GameState::Running(title.to_string())
            };
        }

        GameState::Idle
    }

    /// Игра, которая работает сейчас, даже если её окно не в фокусе.
    fn running(&self, excluded: &[String]) -> GameState {
        let mut excluded_hit = false;
        for path in running_process_paths() {
            let Some(game) = self.location_title(&path) else {
                continue;
            };
            if is_excluded(game, excluded) {
                excluded_hit = true;
                continue;
            }
            return GameState::Running(game.to_string());
        }

        if excluded_hit {
            GameState::Excluded
        } else {
            GameState::Idle
        }
    }

    /// Название игры, в каталоге которой лежит файл процесса.
    fn location_title(&self, path: &str) -> Option<&str> {
        let lower = path.to_lowercase();
        // Сравнивается именно каталог: иначе «C:\Games\Foo» совпал бы с
        // процессом из соседнего «C:\Games\Foobar».
        self.locations
            .iter()
            .find(|(dir, _)| {
                lower
                    .strip_prefix(dir)
                    .map(|rest| rest.starts_with('\\'))
                    .unwrap_or(false)
            })
            .map(|(_, title)| title.as_str())
    }
}

/// Когда включать буфер моментов.
///
/// Режим задаёт пользователь: по кнопке, только в играх или всегда. Буфер
/// снимается на время обычной записи: они делят один конвейер.
async fn run_replay_watch(state: Arc<AppState>) {
    use std::time::{Duration, Instant};

    use kv_core::config::ReplayMode;
    use kv_core::ipc::Response;

    // Список игр нужен только режиму «только в играх»; поиск ходит по
    // дискам, поэтому сканирование откладывается до первого такого режима.
    let mut library = GameWatch::default();
    let mut library_at: Option<Instant> = None;
    let mut game: Option<String> = None;
    // Когда игра виделась в последний раз: после выхода из игры буфер
    // живёт ещё немного, чтобы переключение окна не обрывало запись.
    let mut game_seen_at: Option<Instant> = None;

    // После отказа кодировщика повторять попытку каждые две секунды
    // бессмысленно: причина не исчезнет сама, а журнал забьётся.
    let mut retry_at = Instant::now();
    // Автозапуск моментов в игре с античитом отложен до окна Kvant:
    // предупреждение нельзя показать поверх полного экрана.
    let mut hook_block_reported = false;

    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        let (mode, manual) = {
            let config = state.config.read();
            (config.replay.mode, config.replay.enabled)
        };

        // Список игр обновляется редко и только пока он нужен: установленные
        // игры не меняются каждую минуту, а чтение дисков стоит времени.
        if mode == ReplayMode::Games
            && library_at
                .map(|at| at.elapsed() >= Duration::from_secs(600))
                .unwrap_or(true)
        {
            library = tokio::task::spawn_blocking(GameWatch::scan)
                .await
                .unwrap_or_default();
            library_at = Some(Instant::now());
        }

        let detection = if mode == ReplayMode::Games {
            let config = state.config.read();
            let excluded = &config.replay.excluded_games;
            let foreground = foreground_title()
                .map(|title| {
                    let path = foreground_path();
                    library.find(
                        &title,
                        path.as_deref(),
                        &config.games,
                        fullscreen_app(),
                        excluded,
                    )
                })
                .unwrap_or(GameState::Idle);
            // Окно игры могло уйти в фон: сама игра при этом работает.
            match foreground {
                GameState::Idle => library.running(excluded),
                other => other,
            }
        } else {
            GameState::Idle
        };

        if mode == ReplayMode::Games {
            match &detection {
                GameState::Running(_) => game_seen_at = Some(Instant::now()),
                // Игра исключена — буфер снимается сразу, без запаса
                // времени: пользователь только что выключил её в списке.
                GameState::Excluded => game_seen_at = None,
                GameState::Idle => {}
            }
        } else {
            game_seen_at = None;
        }

        let running_title = match &detection {
            GameState::Running(title) => Some(title.as_str()),
            _ => None,
        };
        if running_title != game.as_deref() {
            if let Some(title) = running_title {
                tracing::info!(игра = %title, "игра запущена");
            }
            game = running_title.map(str::to_string);
        }

        let recent = game_seen_at
            .map(|at| at.elapsed() < Duration::from_secs(90))
            .unwrap_or(false);
        let want = match mode {
            ReplayMode::Always => true,
            ReplayMode::Games => matches!(detection, GameState::Running(_)) || recent,
            ReplayMode::Manual => manual,
        };

        let recording = *state.recording.read();
        let live = *state.replay.read();

        // Запись важнее: пока она идёт, SetRecording уже снял буфер.
        if recording || live == want || Instant::now() < retry_at {
            continue;
        }

        // Между проверкой и переключением пользователь мог нажать кнопку
        // или начать запись: решение принимается по свежему состоянию.
        {
            let config = state.config.read();
            let stale = config.replay.mode != mode
                || (mode == ReplayMode::Manual && config.replay.enabled != want);
            drop(config);
            if stale || *state.recording.read() {
                continue;
            }
        }

        // DLL-режим в игре с античитом включается только вручную из окна
        // Kvant. Автоматический запуск молча использовал бы обычный захват,
        // и в эксклюзивном полном экране записал бы чёрный кадр.
        let hook_blocked = !live
            && want
            && state.config.read().capture.hook != kv_core::config::HookMode::Off
            && crate::running_game()
                .map(|(pid, _)| matches!(crate::anticheat::for_process(pid), Ok(Some(_)) | Err(_)))
                .unwrap_or(false);
        if hook_blocked {
            if !hook_block_reported {
                tracing::info!(
                    "моменты не включены автоматически: в игре античит, DLL-режим требует подтверждения в окне Kvant"
                );
                hook_block_reported = true;
            }
            continue;
        }
        hook_block_reported = false;

        let response = crate::handler::dispatch(
            &state,
            Request::SetReplay {
                active: want,
                silent: true,
                hook: None,
            },
        )
        .await;

        if let Response::Error { message } = &response {
            tracing::warn!(%message, "моменты не переключились");
            retry_at = Instant::now() + Duration::from_secs(30);
        } else {
            tracing::info!(active = want, "моменты переключены автоматически");
        }
    }
}

/// Следит за окном на экране и применяет профиль игры, когда она в фокусе.
///
/// Профиль применяется сам: пользователю не нужно каждый раз заходить в
/// настройки перед записью.
/// Следит за внутриигровым оверлеем.
///
/// DLL загружается только в игру без античита и только когда она занимает
/// весь экран: в окне обычный оверлей Kvant и так виден. Поток отдельный:
/// инжект и поиск игры блокируют на секунды.
fn run_hook_hud_watch(state: Arc<AppState>) {
    use std::time::Duration;

    let mut blocked: Option<(u32, String)> = None;

    loop {
        if crate::is_shutting_down() {
            break;
        }

        let config = state.config.read().clone();
        let want = config.overlay.hook_hud && kv_capture::hook::locate_dll().is_some();
        let game = if want { hud_game(&config) } else { None };

        let Some((pid, title)) = game else {
            *state.hook_hud.write() = None;
            blocked = None;
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };

        // DLL-оверлей нужен только там, где обычное окно не видно:
        // в эксклюзивном полном экране. В безрамочном и оконном режиме
        // работает GDI-оверлей Kvant.
        if !crate::fullscreen_for_process(pid) {
            *state.hook_hud.write() = None;
            blocked = None;
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        match crate::anticheat::for_process(pid) {
            Ok(Some(name)) => {
                if blocked.as_ref() != Some(&(pid, name.clone())) {
                    tracing::info!(
                        %name,
                        %title,
                        "внутриигровой оверлей отключён: обнаружен античит"
                    );
                    blocked = Some((pid, name));
                }
                // Никакого подтверждения здесь нет: в игру с античитом DLL
                // не загружается вообще.
                *state.hook_hud.write() = None;
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %title, "античит не удалось проверить — DLL-оверлей запрещён");
                *state.hook_hud.write() = None;
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        }
        blocked = None;

        let need_open = {
            let slot = state.hook_hud.read();
            slot.as_ref().is_none_or(|hud| hud.pid() != pid)
        };
        if need_open {
            match kv_capture::hook::HookHud::open(pid) {
                Ok(hud) => {
                    tracing::info!(pid, %title, "внутриигровой оверлей открыт");
                    *state.hook_hud.write() = Some(hud);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        pid,
                        "внутриигровой оверлей не открылся"
                    );
                    *state.hook_hud.write() = None;
                    std::thread::sleep(Duration::from_secs(8));
                    continue;
                }
            }
        }

        if let Some(hud) = state.hook_hud.read().as_ref() {
            hud.activate();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Игра, в которой показывать внутриигровой оверлей.
fn hud_game(config: &kv_core::config::Config) -> Option<(u32, String)> {
    // Тот же список разрешённых игр, что и у записи: оверлей не должен
    // внедряться туда, куда пользователь не разрешил DLL.
    config
        .capture
        .hook_target
        .split([';', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .find_map(|entry| {
            kv_capture::hook::find_game_pid(entry).map(|pid| (pid, entry.to_string()))
        })
}

/// Цвет прицела из `#RRGGBB` в 0x00RRGGBB.
fn crosshair_color(value: &str) -> u32 {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() == 6 {
        if let Ok(rgb) = u32::from_str_radix(hex, 16) {
            return rgb & 0x00FF_FFFF;
        }
    }
    0x76B900
}

/// Угол внутриигрового оверлея.
fn hud_position(place: kv_core::config::MetricsPlace) -> u32 {
    use kv_core::config::MetricsPlace;
    match place {
        MetricsPlace::TopLeft => 0,
        MetricsPlace::TopRight => 1,
        MetricsPlace::BottomLeft => 2,
        MetricsPlace::BottomRight => 3,
        // Ручное положение задаёт окно на рабочем столе. Внутри игры
        // перетаскивания нет, поэтому берём левый верхний угол.
        MetricsPlace::Manual => 0,
    }
}

async fn run_display_watchdog(state: Arc<AppState>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let now = std::time::Instant::now();
        let mut watchdog = state.display_watchdog.lock();
        let expired = watchdog
            .as_ref()
            .map(|watchdog| watchdog.expired(now))
            .unwrap_or(false);
        if expired {
            if let Err(problem) = crate::handler::restore_pending_display(&mut watchdog) {
                tracing::error!(error = %problem, "автоматический откат дисплея не удался");
            }
        }
    }
}

async fn run_game_profiles(state: Arc<AppState>) {
    let mut applied: Option<kv_core::config::GameProfile> = None;
    let mut last_title = String::new();

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        let Some(title) = foreground_title() else {
            continue;
        };
        let title_changed = title != last_title;
        last_title = title.clone();

        let profile = state
            .config
            .read()
            .games
            .iter()
            .find(|profile| profile.matches(&title))
            .cloned();

        let Some(profile) = profile else {
            applied = None;
            continue;
        };

        if !title_changed && applied.as_ref() == Some(&profile) {
            continue;
        }

        applied = Some(profile.clone());
        apply_game_profile(&state, &profile);
    }
}

/// Применяет профиль игры: настройки записи и правки цвета.
fn apply_game_profile(state: &Arc<AppState>, profile: &kv_core::config::GameProfile) {
    tracing::info!(игра = %profile.title, "применён профиль игры");
    let _transaction = state.config_transaction.lock();

    {
        let mut config = state.config.write();
        profile.apply_to(&mut config);
    }

    if let Err(problem) = state.save_config() {
        tracing::warn!(error = %problem, "профиль игры не сохранился");
    }

    if let Some(visible) = profile.overlay.enabled {
        *state.overlay_visible.write() = visible;
        if let Some(window) = state.overlay.read().clone() {
            window.set_visible(visible);
        }
    }
    if profile.overlay != kv_core::config::GameOverlayOverrides::default() {
        crate::overlay::set_config(state.config.read().overlay.clone());
    }

    // Если запись идёт, к ней применяется фильтр: остальное изменится со
    // следующей записью.
    let color = state.config.read().color.clone();
    let adjust = crate::handler::color_adjust(&color);
    if let Some(recorder) = state.recorder.read().clone() {
        let _ = recorder.request(kv_capture::recorder::Request::Adjust(adjust));
    }
}
/// Показывает или прячет панель оверлея.
///
/// Состояние берётся у самого окна: оно истина, даже если записанное
/// состояние разошлось с тем, что на экране.
async fn toggle_overlay_panel(state: &Arc<AppState>) {
    let current = state
        .overlay
        .read()
        .as_ref()
        .map(|window| window.is_visible())
        .unwrap_or(*state.overlay_visible.read());
    let visible = !current;
    *state.overlay_visible.write() = visible;
    let response = crate::handler::dispatch(state, Request::SetOverlay { visible }).await;
    report(&response, TrayKey::Overlay);
}

/// Выполняет действие, вызванное горячей клавишей.
async fn handle_hotkey(state: &Arc<AppState>, action: hotkeys::Action) {
    use hotkeys::Action;

    match action {
        Action::ToggleRecording => {
            let active = !*state.recording.read();
            let response =
                crate::handler::dispatch(state, Request::SetRecording { active, hook: None }).await;
            report(&response, TrayKey::Recording);
        }
        Action::TogglePause => {
            let paused = !state.recording_is_paused();
            let response =
                crate::handler::dispatch(state, Request::SetRecordingPaused { paused }).await;
            report(&response, TrayKey::Pause);
        }
        Action::SaveMoment => {
            let response =
                crate::handler::dispatch(state, Request::SaveMoment { seconds: None }).await;
            report(&response, TrayKey::Moment);
        }
        Action::Screenshot => {
            let response = crate::handler::dispatch(state, Request::Screenshot).await;
            report(&response, TrayKey::Screenshot);
        }
        Action::ToggleOverlay => toggle_overlay_panel(state).await,
        Action::ToggleFilters => {
            // Фильтры живут в панели записи: если панели не видно, её надо
            // показать, иначе нажатие ничего не даст.
            if let Some(window) = state.overlay.read().clone() {
                let open = !window.filters_open();
                window.set_filters_open(open);
                window.set_visible(true);
                *state.overlay_visible.write() = true;
                tray::set_last_action(TrayMessage::text(if open {
                    TrayKey::FilterPanelShown
                } else {
                    TrayKey::FilterPanelHidden
                }));
            }
        }
        Action::ToggleMetrics => toggle_metrics(state),
        Action::OpenOverlay => {
            let visible = !*state.big_overlay.read();
            let response =
                crate::handler::dispatch(state, Request::SetBigOverlay { visible }).await;
            report(&response, TrayKey::BigOverlay);
        }
        Action::OpenUi => match launch_ui() {
            Ok(()) => tray::set_last_action(TrayMessage::text(TrayKey::SettingsOpened)),
            Err(problem) => {
                tracing::warn!(error = %problem, "окно настроек не открылось");
                tray::set_last_action(TrayMessage::argument(TrayKey::OpenSettingsFailed, problem));
            }
        },
    }
}

/// Показывает результат операции в строке состояния трея.
///
/// Ответ должен быть виден: пользователь только что нажал пункт и ждёт
/// результата.
fn report(response: &kv_core::ipc::Response, action: TrayKey) {
    use kv_core::ipc::Response;

    let message = match response {
        Response::Error { message } => {
            tracing::warn!(%message, ?action, "не получилось");
            TrayMessage::report(action, ReportResult::Failed(message.clone()))
        }
        Response::Saved { path, .. } => {
            tracing::info!(%path, ?action, "готово");
            TrayMessage::report(action, ReportResult::Saved(path.clone()))
        }
        _ => {
            tracing::info!(?action, "готово");
            TrayMessage::report(action, ReportResult::Done)
        }
    };
    tray::set_last_action(message);
}

/// PID окна настроек, запущенного этим агентом.
static UI_PID: AtomicU32 = AtomicU32::new(0);

/// Закрывает окно настроек.
///
/// Сначала окну предлагается закрыться самому — так приложение успевает
/// дописать свои файлы. Если оно не закрылось, процесс завершается
/// принудительно: оставлять висящее окно после выхода из программы нельзя.
fn close_ui() {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, LPARAM, WPARAM};
    use windows::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    /// Ожидание не закончилось: процесс жив.
    ///
    /// Значение стандартное для Windows и не менялось с 1995 года.
    const WAIT_TIMEOUT: windows::Win32::Foundation::WAIT_EVENT =
        windows::Win32::Foundation::WAIT_EVENT(0x0000_0102);
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    let pid = UI_PID.load(std::sync::atomic::Ordering::SeqCst);
    if pid == 0 {
        tracing::info!("окно настроек не запускалось этим агентом");
        return;
    }

    // Сначала проверяем executable: PID мог быть переиспользован, а заголовок
    // окна вообще не доказывает владение процессом.
    let expected_ui = ui_executable();
    let peer_path = process_path(pid);
    let same_executable = expected_ui
        .as_ref()
        .zip(peer_path.as_ref())
        .is_some_and(|(left, right)| left.to_string_lossy().eq_ignore_ascii_case(right));
    if !same_executable {
        tracing::warn!(pid, "процесс UI не совпал с ожидаемым — не закрываю");
        let _ = UI_PID.compare_exchange(
            pid,
            0,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        );
        return;
    }

    // Если окно видимо, предлагаем ему закрыться. Скрытое «в трей» окно
    // тоже завершается ниже, иначе после выхода агента останется фоновый UI.
    if let Ok(window) = unsafe { FindWindowW(None, w!("Kvant")) } {
        let mut window_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut window_pid));
        }
        if window_pid == pid {
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    // SAFETY: права нужны для ожидания и завершения проверенного процесса.
    let Ok(process) = (unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            false,
            pid,
        )
    }) else {
        return;
    };

    // SAFETY: дескриптор процесса настоящий.
    unsafe {
        let _ = WaitForSingleObject(process, 2000);
        if WaitForSingleObject(process, 0) == WAIT_TIMEOUT {
            tracing::warn!("окно настроек не закрылось — завершаем процесс");
            let _ = TerminateProcess(process, 0);
        }
        let _ = CloseHandle(process);
    }
    let _ = UI_PID.compare_exchange(
        pid,
        0,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
}

/// Запускает окно настроек отдельным процессом.
///
/// Окно живёт ровно столько, сколько открыто: закрыли — процесс завершился,
/// память освободилась.
fn launch_ui() -> Result<(), String> {
    launch_ui_with(&[])
}

fn launch_ui_with(args: &[&str]) -> Result<(), String> {
    if let Some(exe) = ui_executable() {
        match std::process::Command::new(&exe).args(args).spawn() {
            Ok(child) => {
                UI_PID.store(child.id(), std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            Err(e) => return Err(format!("не удалось запустить: {e}")),
        }
    }
    Err("окно настроек не собрано — работает только агент".to_string())
}

/// Ищет исполняемый файл окна рядом с агентом.
fn ui_executable() -> Option<std::path::PathBuf> {
    let agent = std::env::current_exe().ok()?;
    let dir = agent.parent()?;

    for name in ["kv-ui.exe", "Kvant.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Режим клиента: отправляет один запрос агенту и печатает ответ.
fn client_mode(json: Option<String>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let text = match json {
            Some(t) => t,
            None => {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            }
        };

        let request: Request = serde_json::from_str(text.trim()).map_err(|e| {
            anyhow::anyhow!(
                "не удалось разобрать запрос: {e}\nожидался JSON вида {{\"t\":\"get_state\"}}"
            )
        })?;

        let response = kv_core::client::send(&request).await?;
        println!("{}", serde_json::to_string_pretty(&response)?);

        if matches!(response, Response::Error { .. }) {
            std::process::exit(1);
        }
        Ok(())
    })
}

/// Читает индекс версий из кэша, иначе — встроенный.
fn load_index() -> kv_driver::discover::VersionIndex {
    match kv_core::paths::cache_dir() {
        Ok(dir) => kv_driver::discover::VersionIndex::load(&dir.join("versions.json")),
        Err(_) => kv_driver::discover::VersionIndex::seed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn ping_возвращает_ошибку_если_агент_не_жив() {
        assert_eq!(ping_exit_code(true), 0);
        assert_eq!(ping_exit_code(false), 1);
    }

    #[test]
    fn системный_fullscreen_привязан_к_foreground_процессу() {
        assert!(session_fullscreen_for(42, Some(42), true));
        assert!(!session_fullscreen_for(42, Some(43), true));
        assert!(!session_fullscreen_for(42, None, true));
        assert!(!session_fullscreen_for(42, Some(42), false));
    }

    #[test]
    fn fps_держит_последнее_значение_между_пакетами_etw() {
        let mut game = GameFps::default();
        let start = Instant::now();
        assert_eq!(game.update(1, 100, start), 0.0);
        assert!((game.update(1, 200, start + Duration::from_millis(500)) - 200.0).abs() < 0.01);
        // Событий за тик не пришло: цифра не должна падать в ноль.
        assert!((game.update(1, 200, start + Duration::from_secs(1)) - 200.0).abs() < 0.01);
        // Но и вечно держать устаревшее значение нельзя.
        assert_eq!(game.update(1, 200, start + Duration::from_secs(4)), 0.0);
    }

    #[test]
    fn fps_сбрасывается_при_смене_процесса() {
        let mut game = GameFps::default();
        let start = Instant::now();
        game.update(1, 100, start);
        assert!((game.update(1, 200, start + Duration::from_millis(500)) - 200.0).abs() < 0.01);
        assert_eq!(game.update(2, 10, start + Duration::from_secs(1)), 0.0);
        assert!((game.update(2, 20, start + Duration::from_secs(2)) - 10.0).abs() < 0.01);
    }

    #[test]
    fn ключи_разбираются() {
        let cli = Cli::try_parse_from(["kv-agent", "--minimized"]).unwrap();
        assert!(cli.minimized);
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from(["kv-agent", "client", r#"{"t":"get_state"}"#]).unwrap();
        assert!(matches!(cli.command, Some(Command::Client { .. })));
    }

    #[test]
    fn неизвестный_ключ_даёт_понятную_ошибку() {
        let err = Cli::try_parse_from(["kv-agent", "--несуществующий"]).unwrap_err();
        assert!(err.to_string().contains("несуществующий"));
    }

    #[test]
    fn флаг_завершения_переключается() {
        assert!(!SHUTDOWN.load(std::sync::atomic::Ordering::SeqCst));
        shutdown_requested();
        assert!(SHUTDOWN.load(std::sync::atomic::Ordering::SeqCst));
        SHUTDOWN.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn встроенный_индекс_читается_на_старте() {
        assert!(!load_index().versions.is_empty());
    }

    #[test]
    fn имя_буфера_моментов_разбирается_только_с_pid() {
        assert_eq!(replay_owner_pid("kvant-replay-123-4.tmp"), Some(123));
        assert_eq!(replay_owner_pid("kvant-replay-selftest-123.tmp"), None);
        assert_eq!(replay_owner_pid("kvant-replay-123.tmp"), None);
        assert_eq!(replay_owner_pid("kvant-replay-123-4.tmp.bak"), None);
    }

    #[test]
    fn буфер_живого_процесса_не_трогается() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(format!("kvant-replay-{}-0.tmp", std::process::id()));
        std::fs::write(&path, b"x").unwrap();

        cleanup_replay_temp_in(dir.path());

        assert!(path.exists(), "активное кольцо нельзя удалять");
    }

    #[test]
    fn буфер_завершившегося_процесса_убирается() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("kvant-replay-{}-0.tmp", u32::MAX));
        std::fs::write(&path, b"x").unwrap();

        cleanup_replay_temp_in(dir.path());

        assert!(!path.exists(), "старый буфер должен быть удалён");
    }

    #[test]
    fn неизвестное_имя_не_удаляется() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kvant-replay-selftest.tmp");
        std::fs::write(&path, b"x").unwrap();

        cleanup_replay_temp_in(dir.path());

        assert!(path.exists(), "неизвестный файл нельзя принимать за кольцо");
    }

    fn watch(games: &[(&str, &str)]) -> GameWatch {
        GameWatch {
            locations: games
                .iter()
                .map(|(dir, title)| (dir.to_lowercase(), title.to_string()))
                .collect(),
        }
    }

    fn game(title: &str) -> GameState {
        GameState::Running(title.to_string())
    }

    #[test]
    fn игра_находится_по_профилю() {
        let profiles = vec![kv_core::config::GameProfile {
            title: "Dota 2".to_string(),
            ..Default::default()
        }];
        assert_eq!(
            watch(&[]).find("Dota 2 — Main", None, &profiles, false, &[]),
            game("Dota 2")
        );
    }

    #[test]
    fn игра_находится_по_каталогу_установки() {
        let found = watch(&[(r"d:\games\cs2", "Counter-Strike 2")]).find(
            "Counter-Strike 2",
            Some(r"D:\Games\CS2\game\bin\win64\cs2.exe"),
            &[],
            false,
            &[],
        );
        assert_eq!(found, game("Counter-Strike 2"));
    }

    #[test]
    fn соседний_каталог_не_считается_игрой() {
        let found = watch(&[(r"d:\games\foo", "Foo")]).find(
            "Bar",
            Some(r"D:\Games\Foobar\bar.exe"),
            &[],
            false,
            &[],
        );
        assert_eq!(found, GameState::Idle);
    }

    #[test]
    fn полноэкранная_игра_находится_без_лаунчера() {
        let found = watch(&[]).find(
            "Неизвестная игра",
            Some(r"C:\Games\Other\game.exe"),
            &[],
            true,
            &[],
        );
        assert_eq!(found, game("Неизвестная игра"));
    }

    #[test]
    fn браузер_на_весь_экран_не_считается_игрой() {
        let found = watch(&[]).find(
            "Видео",
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            &[],
            true,
            &[],
        );
        assert_eq!(found, GameState::Idle);
    }

    #[test]
    fn исключённая_игра_не_включает_моменты() {
        let profiles = vec![kv_core::config::GameProfile {
            title: "Dota 2".to_string(),
            ..Default::default()
        }];
        let excluded = vec!["Dota 2".to_string()];
        assert_eq!(
            watch(&[]).find("Dota 2 — Main", None, &profiles, false, &excluded),
            GameState::Excluded
        );
    }

    #[test]
    fn исключение_действует_по_части_названия_и_каталогу() {
        let excluded = vec!["counter-strike".to_string()];
        let found = watch(&[(r"d:\games\cs2", "Counter-Strike 2")]).find(
            "Counter-Strike 2",
            Some(r"D:\Games\CS2\game\bin\win64\cs2.exe"),
            &[],
            false,
            &excluded,
        );
        assert_eq!(found, GameState::Excluded);
    }

    #[test]
    fn пустое_исключение_ничего_не_выключает() {
        assert!(!is_excluded("Dota 2", &[]));
        assert!(!is_excluded("Dota 2", &["  ".to_string()]));
        assert!(is_excluded("Dota 2 — Main", &["dota 2".to_string()]));
    }
}
