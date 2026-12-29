//! Планировщик проверки обновлений.
//!
//! Демон не должен просыпаться часто: пользователь жаловался именно на это
//! в NVIDIA App. Проверка идёт раз в N часов (по умолчанию 12) и только если
//! пользователь не работает с менеджером.
//!
//! Что делать с найденной версией, решает настройка `driver.policy`:
//! только сообщить, скачать заранее или скачать и поставить.

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use kv_core::config::UpdatePolicy;
use kv_core::ipc::{DriverEntry, DriverRef, Response};

use crate::state::AppState;
use crate::tray::{TrayKey, TrayMessage};

/// Проверка обновлений раз в сутки — «часовой» интервал в часах.
const MIN_INTERVAL_HOURS: u32 = 1;

/// Сколько компьютер должен простоять без ввода, чтобы установка не мешала.
const IDLE_BEFORE_INSTALL: Duration = Duration::from_secs(5 * 60);

/// Как часто перепроверять простой, пока ждём установку.
const IDLE_POLL: Duration = Duration::from_secs(60);

/// Сколько ждать тишины, прежде чем отложить установку до следующей проверки.
const IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 3600);

/// Фоновый цикл проверки обновлений.
pub async fn run(state: Arc<AppState>, shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    // Небольшая задержка на старте: пусть остальное приложение поднимется.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut schedule = state.update_schedule.subscribe();

    loop {
        let hours = *schedule.borrow();

        if hours == 0 {
            // Пользователь отключил автопроверку. Ждём только изменения
            // настройки или выхода — часовая пауза здесь не нужна.
            tracing::debug!("автопроверка обновлений отключена");
            tokio::select! {
                _ = shutdown.changed() => return,
                changed = schedule.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        match check_once(&state).await {
            Ok(Some(entry)) => {
                if let Err(e) = apply_policy(&state, &entry, shutdown).await {
                    tracing::warn!(error = %e, "обновление не удалось");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "проверка обновлений не удалась"),
        }

        // Обновление самой программы проверяется тем же расписанием:
        // отдельный счётчик только запутал бы настройку. Без адреса
        // репозитория проверять нечего.
        let (update_enabled, update_repo) = {
            let config = state.config.read();
            (config.update.enabled, config.update.repo.clone())
        };
        if update_enabled && !update_repo.trim().is_empty() {
            if let Response::AppUpdate(update) = crate::update::check(&state).await {
                if let Some(release) = &update.latest {
                    notify(
                        &state,
                        TrayMessage::argument(TrayKey::AppUpdateAvailable, release.version.clone()),
                    );
                }
            }
        }

        let hours = hours.clamp(MIN_INTERVAL_HOURS, 24 * 7);
        tracing::debug!(hours, "следующая проверка обновлений");

        tokio::select! {
            _ = shutdown.changed() => {
                tracing::debug!("планировщик остановлен");
                return;
            }
            // Изменение интервала будит планировщик немедленно: новый
            // срок не ждёт окончания старой суточной паузы.
            changed = schedule.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(hours as u64 * 3600)) => {}
        }
    }
}

/// Одна проверка: обновляет каталог и сравнивает с установленной версией.
///
/// Возвращает самую свежую версию, если она новее установленной.
pub async fn check_once(state: &Arc<AppState>) -> anyhow::Result<Option<DriverEntry>> {
    if state.is_busy() {
        tracing::debug!("пропускаем проверку: идёт операция");
        return Ok(None);
    }

    // Установленный драйвер нужен, чтобы понять, есть ли что обновлять.
    if state.installed.read().is_none() {
        let found = kv_driver::installed::primary_driver().ok();
        *state.installed.write() = found;
    }

    let entries = crate::service::catalog(state).await?;
    *state.catalog.write() = Some(entries.clone());

    let newest = newest_update(&entries).cloned();

    if let Some(entry) = &newest {
        tracing::info!(version = %entry.version, "доступна новая версия драйвера");
    } else {
        tracing::debug!("установленная версия — самая свежая из известных");
    }

    Ok(newest)
}

/// Самая свежая версия из тех, что новее установленной.
fn newest_update(entries: &[DriverEntry]) -> Option<&DriverEntry> {
    entries.iter().find(|entry| entry.is_newer)
}

/// Выполняет то, что выбрано в настройках обновлений.
async fn apply_policy(
    state: &Arc<AppState>,
    entry: &DriverEntry,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let policy = state.config.read().driver.policy;
    let available = TrayMessage::argument(TrayKey::DriverAvailable, entry.version.clone());

    match policy {
        UpdatePolicy::Notify => notify(state, available),
        UpdatePolicy::Download => {
            ensure_downloaded(state, entry).await?;
            notify(
                state,
                TrayMessage::argument(TrayKey::DriverDownloaded, entry.version.clone()),
            );
        }
        UpdatePolicy::AutoInstall => {
            ensure_downloaded(state, entry).await?;

            // Установщик меняет системные файлы: без прав администратора он
            // молча завершится ошибкой. Честнее сказать об этом, чем делать
            // вид, что обновление прошло.
            if !elevated() {
                notify(
                    state,
                    TrayMessage::argument(TrayKey::DriverReadyAdmin, entry.version.clone()),
                );
                return Ok(());
            }

            if !wait_idle(state, shutdown).await {
                notify(state, TrayMessage::text(TrayKey::InstallPostponed));
                return Ok(());
            }

            let response = crate::service::install(
                state,
                DriverRef {
                    version: entry.version.clone(),
                    catalog_id: None,
                    channel: entry.channel,
                },
                None,
            )
            .await;
            match response {
                Response::Ok => notify(
                    state,
                    TrayMessage::argument(TrayKey::DriverInstalled, entry.version.clone()),
                ),
                Response::Error { message } => return Err(anyhow!(message)),
                _ => {}
            }
        }
    }

    Ok(())
}

/// Скачивает версию, если её ещё нет на диске.
async fn ensure_downloaded(state: &Arc<AppState>, entry: &DriverEntry) -> anyhow::Result<()> {
    if crate::service::downloaded_versions(state)
        .iter()
        .any(|v| v == &entry.version)
    {
        return Ok(());
    }

    let response = crate::service::download(
        state,
        DriverRef {
            version: entry.version.clone(),
            catalog_id: None,
            channel: entry.channel,
        },
    )
    .await;
    match response {
        Response::Ok => Ok(()),
        Response::Error { message } => Err(anyhow!(message)),
        _ => Ok(()),
    }
}

/// Ждёт, пока за компьютером не будет ввода и запись не идёт.
///
/// Возвращает `false`, если так и не дождались: тогда установку лучше
/// отложить, чем запускать посреди игры.
async fn wait_idle(
    state: &Arc<AppState>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let started = std::time::Instant::now();

    loop {
        if *shutdown.borrow() {
            return false;
        }
        if state.is_busy() || *state.recording.read() {
            return false;
        }
        if user_idle().map(|idle| idle >= IDLE_BEFORE_INSTALL) == Some(true) {
            return true;
        }
        if started.elapsed() >= IDLE_TIMEOUT {
            return false;
        }

        tokio::select! {
            _ = shutdown.changed() => return false,
            _ = tokio::time::sleep(IDLE_POLL) => {}
        }
    }
}

/// Сообщает пользователю о событии: в журнал и в строку трея.
fn notify(state: &Arc<AppState>, message: TrayMessage) {
    let language = crate::tray::resolve_language(state.config.read().general.language);
    let text = crate::tray::translate(language, &message);
    tracing::info!(%text, "обновление драйвера");
    if state.config.read().general.notifications {
        crate::tray::set_last_action(message);
        crate::tray::show_notification("Kvant", &text);
    }
}

/// Запущен ли агент с правами администратора.
#[cfg(windows)]
pub(crate) fn elevated() -> bool {
    // SAFETY: проверка прав не трогает память и не меняет состояние системы.
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

#[cfg(not(windows))]
pub(crate) fn elevated() -> bool {
    false
}

/// Сколько секунд прошло с последнего ввода с клавиатуры или мыши.
#[cfg(windows)]
fn user_idle() -> Option<Duration> {
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };

    // SAFETY: структура инициализирована, размер указан.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return None;
    }

    // SAFETY: обычный вызов, не трогает память.
    let now = unsafe { GetTickCount64() };
    Some(Duration::from_millis(
        now.saturating_sub(info.dwTime as u64),
    ))
}

#[cfg(not(windows))]
fn user_idle() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use kv_core::config::Config;
    use kv_driver::discover::VersionIndex;

    fn state() -> Arc<AppState> {
        Arc::new(AppState::ephemeral(Config::default(), VersionIndex::seed()))
    }

    fn entry(is_newer: bool) -> DriverEntry {
        DriverEntry {
            version: if is_newer { "999.0" } else { "1.0" }.into(),
            release_date: String::new(),
            download_url: String::new(),
            size_mb: 0.0,
            channel: kv_core::config::DriverChannel::GameReady,
            is_beta: false,
            is_whql: true,
            is_installed: !is_newer,
            is_newer,
            release_notes_url: None,
        }
    }

    #[test]
    fn интервал_зажимается_в_разумные_пределы() {
        for (input, expected) in [(0, 1u32), (1, 1), (12, 12), (1000, 24 * 7)] {
            assert_eq!(input.clamp(MIN_INTERVAL_HOURS, 24 * 7), expected);
        }
    }

    #[test]
    fn выбирается_только_более_новая_версия() {
        assert!(newest_update(&[entry(false)]).is_none());
        let entries = [entry(false), entry(true)];
        let newest = newest_update(&entries).expect("новая версия есть");
        assert_eq!(newest.version, "999.0");
    }

    #[tokio::test]
    async fn проверка_пропускается_во_время_операции() {
        let s = state();
        let _busy = s
            .try_begin_operation("Установка")
            .expect("операция свободна");

        // Не должно ни ходить в сеть, ни падать.
        assert!(check_once(&s)
            .await
            .expect("проверка пропускается молча")
            .is_none());
    }
}
