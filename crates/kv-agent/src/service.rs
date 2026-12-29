//! Операции с драйверами: каталог версий, скачивание, установка.
//!
//! Все долгие операции идут в отдельной задаче и отчитываются через
//! `AppState::set_progress`, чтобы окно настроек показывало ход работы.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use kv_core::ipc::{ComponentProfile, DriverEntry, DriverRef, Response};

use crate::state::AppState;

/// Сколько версий проверять за одну попытку поиска новых релизов.
///
/// Поиск идёт по фронту от самой свежей известной версии, поэтому даже
/// двадцати проверок хватает, чтобы найти вышедший релиз.
const DISCOVERY_BUDGET: usize = 64;

/// Каталог доступных версий для текущей видеокарты.
pub async fn catalog(state: &Arc<AppState>) -> Result<Vec<DriverEntry>> {
    let _refresh = state.catalog_refresh.lock().await;
    let client = http_client()?;

    let installed = state.installed.read().clone();
    let index = state.index.read().clone();
    let last_candidate = index.candidates(DISCOVERY_BUDGET).last().copied();

    let mut versions = index.sorted_desc(kv_driver::Target::Desktop);

    // Поиск новых релизов ограничен по времени, чтобы не задерживать ответ.
    let next = index.clone();
    match tokio::time::timeout(
        std::time::Duration::from_secs(20),
        next.discover(&client, DISCOVERY_BUDGET),
    )
    .await
    {
        Ok(Ok(outcome)) => {
            let mut updated = index.as_ref().clone();
            let added = updated.merge(outcome.found);
            if outcome.complete {
                if let Some(last) = last_candidate {
                    updated.advance_past(last);
                }
            } else {
                tracing::warn!("часть версий драйвера не проверена — фронт не двигаем");
            }
            versions = updated.sorted_desc(kv_driver::Target::Desktop);
            if added > 0 {
                tracing::info!(added, "найдены новые версии драйвера");
            }
            if let Ok(dir) = kv_core::paths::cache_dir() {
                if let Err(error) = updated.save(&dir.join("versions.json")) {
                    tracing::warn!(error = %error, "не удалось сохранить индекс версий");
                }
            }
            *state.index.write() = std::sync::Arc::new(updated);
        }
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "поиск новых версий драйвера не удался");
        }
        Err(_) => {
            tracing::warn!("поиск новых версий драйвера не уложился во время");
        }
    }

    Ok(crate::handler::to_entries(&versions, installed.as_ref()))
}

/// Скачивает установщик выбранной версии.
pub async fn download(state: &Arc<AppState>, reference: DriverRef) -> Response {
    let Some(version) = kv_driver::DriverVersion::parse(&reference.version) else {
        return Response::Error {
            message: format!("не понял версию {:?}", reference.version),
        };
    };

    let Some(installer) = state
        .index
        .read()
        .installer(version, kv_driver::Target::Desktop)
    else {
        return Response::Error {
            message: format!("версия {} неизвестна", reference.version),
        };
    };

    let Some(ticket) = state.try_begin_operation("Скачивание драйвера") else {
        return Response::Error {
            message: "другая операция уже выполняется".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;
    let progress = state.clone();

    // Скачивание блокирующее — уводим его в поток, чтобы не занимать
    // асинхронный исполнитель.
    let result = tokio::task::spawn_blocking(move || -> Result<u64> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("не удалось создать исполнитель для загрузки")?;

        let dest = download_path(&version);
        rt.block_on(async {
            // Клиент для загрузки: общий таймаут обрывал файл в гигабайт.
            let client = download_client()?;
            let req = kv_driver::download::DownloadRequest {
                url: installer.url(),
                dest,
            };

            // Прогресс пишем в общее состояние из потока скачивания.
            // Отмену проверяем здесь же: она приходит из окна настроек.
            let progress_state = progress.clone();
            let cancel_state = progress.clone();
            let stats = kv_driver::download::download(
                &client,
                &req,
                &mut |done, total| {
                    let fraction = total
                        .filter(|t| *t > 0)
                        .map(|t| done as f32 / t as f32)
                        .unwrap_or(0.0);
                    progress_state.set_progress(Some(kv_core::ipc::Progress {
                        operation: "Скачивание драйвера".into(),
                        fraction,
                        message: format!(
                            "{} из {}",
                            human_bytes(done),
                            human_bytes(total.unwrap_or(0))
                        ),
                        bytes: Some((done, total.unwrap_or(0))),
                        cancellable: true,
                        finished: false,
                        success: false,
                    }));
                },
                &|| cancel_state.is_cancelled(operation_id),
            )
            .await?;

            if progress.is_cancelled(operation_id) {
                // Частичный файл остаётся на диске: следующий запуск докачает.
                anyhow::bail!("загрузка отменена");
            }
            Ok(stats.bytes)
        })
    })
    .await;

    match result {
        Ok(Ok(bytes)) => {
            state.end_operation(
                operation_id,
                true,
                format!("скачано {}", human_bytes(bytes)),
            );

            // Оптимизация может пойти сразу: так к моменту установки пакет
            // уже готов, и ждать не придётся.
            if state.config.read().driver.optimize_after_download {
                let state = state.clone();
                let reference = reference.clone();
                tokio::spawn(async move {
                    if let Response::Error { message } = optimize(&state, reference).await {
                        tracing::warn!(error = %message, "автоматическая оптимизация не удалась");
                    }
                });
            }

            Response::Ok
        }
        Ok(Err(e)) => {
            let text = format!("{e:#}");
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
        Err(e) => {
            state.end_operation(operation_id, false, "задача загрузки не завершилась".into());
            Response::Error {
                message: format!("{e}"),
            }
        }
    }
}

/// Готовит скачанный установщик: распаковывает и вырезает лишнее.
///
/// Отдельный шаг, а не часть установки: пользователь видит, что именно
/// вырезано, до того как что-то ставить. Ничего страшного в этом шаге нет —
/// файлы установщика не трогаются, работа идёт с копией.
pub async fn optimize(state: &Arc<AppState>, reference: DriverRef) -> Response {
    let Some(version) = kv_driver::DriverVersion::parse(&reference.version) else {
        return Response::Error {
            message: format!("не понял версию {:?}", reference.version),
        };
    };

    let installer_path = download_path(&version);
    if !installer_path.is_file() {
        return Response::Error {
            message: format!("версия {} ещё не скачана", reference.version),
        };
    }

    let Some(ticket) = state.try_begin_operation_with_cancel("Оптимизация драйвера", false)
    else {
        return Response::Error {
            message: "другая операция уже выполняется".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;
    let config = state.config.read().clone();

    let result = tokio::task::spawn_blocking(move || -> Result<String> {
        let package = kv_driver::install::workdir(&version.to_string())?;
        let preset = preset_for(&config);
        let extra = extra_removals(&config, &None);
        let tweaks = enabled_tweaks(&config);

        let applied = kv_driver::install::optimize(
            &installer_path,
            &package,
            preset,
            &extra,
            &tweaks,
            &config.driver.keep_components,
        )?;
        tracing::info!(
            removed = applied.modification.removed.len(),
            saved_mb = applied.saved_bytes / 1024 / 1024,
            "пакет подготовлен"
        );

        Ok(if applied.reused {
            format!(
                "пакет уже был подготовлен: пакет: {}",
                human_bytes(applied.package_size)
            )
        } else if applied.restored {
            format!(
                "профиль стал мягче: пакет собран заново, вырезано компонентов: {}, \
                 освобождено {}, пакет: {}",
                applied.modification.removed.len(),
                human_bytes(applied.saved_bytes),
                human_bytes(applied.package_size)
            )
        } else {
            format!(
                "подготовлено: вырезано компонентов: {}, освобождено {}, пакет: {}",
                applied.modification.removed.len(),
                human_bytes(applied.saved_bytes),
                human_bytes(applied.package_size)
            )
        })
    })
    .await;

    match result {
        Ok(Ok(message)) => {
            state.end_operation(operation_id, true, message.clone());
            Response::Ok
        }
        Ok(Err(e)) => {
            let text = format!("{e:#}");
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
        Err(e) => {
            state.end_operation(
                operation_id,
                false,
                "задача оптимизации не завершилась".into(),
            );
            Response::Error {
                message: format!("{e}"),
            }
        }
    }
}

fn cleanup_install_cache(
    installer: &Path,
    package: &Path,
    keep_downloads: bool,
    cleanup_after_install: bool,
) -> Result<()> {
    if !keep_downloads {
        match std::fs::remove_file(installer) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("не удалось удалить скачанный установщик"),
        }
    }
    if cleanup_after_install {
        match std::fs::remove_dir_all(package) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("не удалось удалить распакованный пакет"),
        }
    }
    Ok(())
}

/// Список включённых правок установки.
///
/// Правки хранятся в конфиге по идентификатору: и реестровые, и те, что
/// меняют манифест установщика.
pub(crate) fn enabled_tweaks(config: &kv_core::config::Config) -> Vec<String> {
    kv_driver::customization::enabled_tweaks(config)
        .into_iter()
        .map(|t| t.id)
        .collect()
}

/// Какой пресет выбрать: безопасный набор или всё без изменений.
pub(crate) fn preset_for(config: &kv_core::config::Config) -> kv_driver::Preset {
    if config.driver.apply_safe_preset {
        kv_driver::Preset::NvApp
    } else {
        kv_driver::Preset::KeepAll
    }
}

/// Какие компоненты вырезать сверх пресета.
pub(crate) fn extra_removals(
    config: &kv_core::config::Config,
    profile: &Option<ComponentProfile>,
) -> Vec<String> {
    let mut extra = config.driver.remove_components.clone();
    if let Some(p) = profile {
        extra.extend(p.remove.iter().cloned());
    }
    extra
}

/// Устанавливает выбранную версию с применением профиля компонентов.
pub async fn install(
    state: &Arc<AppState>,
    reference: DriverRef,
    profile: Option<ComponentProfile>,
) -> Response {
    let Some(version) = kv_driver::DriverVersion::parse(&reference.version) else {
        return Response::Error {
            message: format!("не понял версию {:?}", reference.version),
        };
    };

    let installer_path = download_path(&version);
    if !installer_path.is_file() {
        return Response::Error {
            message: format!("версия {} ещё не скачана", reference.version),
        };
    }

    let Some(ticket) = state.try_begin_operation_with_cancel("Установка драйвера", false)
    else {
        return Response::Error {
            message: "другая операция уже выполняется".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;
    let package = match kv_driver::install::workdir(&version.to_string()) {
        Ok(p) => p,
        Err(e) => {
            state.end_operation(operation_id, false, format!("{e:#}"));
            return Response::Error {
                message: format!("{e:#}"),
            };
        }
    };
    let config = state.config.read().clone();

    // Конфиг уходит в поток установки, а после неё по нему же
    // применяются правки реестра: нужна копия.
    let install_config = config.clone();
    let installer_for_task = installer_path.clone();
    let package_for_task = package.clone();

    let result = tokio::task::spawn_blocking(move || -> Result<String> {
        // 1. Подготовка пакета: распаковка и вырезание лишнего.
        //
        // Если пакет уже подготовлен с тем же профилем, этот шаг не тратит
        // время: он просто запускается.
        let config = install_config;
        let preset = preset_for(&config);
        let extra = extra_removals(&config, &profile);
        let tweaks = enabled_tweaks(&config);
        let applied = kv_driver::install::optimize(
            &installer_for_task,
            &package_for_task,
            preset,
            &extra,
            &tweaks,
            &config.driver.keep_components,
        )?;
        tracing::info!(
            removed = applied.modification.removed.len(),
            saved_mb = applied.saved_bytes / 1024 / 1024,
            "пакет подготовлен"
        );

        // 2. Установка. Права администратора запрашивает только setup.exe.
        let options = kv_driver::install::InstallOptions {
            clean: config.driver.clean_install,
            suppress_reboot: config.driver.suppress_reboot,
        };

        let output = kv_driver::install::run_setup(&package_for_task, options)?;
        if !output.status.success() {
            anyhow::bail!(
                "установщик завершился с кодом {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(format!(
            "установлено, удалено компонентов: {}, освобождено {}",
            applied.modification.removed.len(),
            human_bytes(applied.saved_bytes)
        ))
    })
    .await;

    match result {
        Ok(Ok(message)) => {
            // Правки реестра применяются после установки: установщик мог
            // переписать значения, а выбранные галочки должны победить.
            let registry = match crate::registry::apply_elevated(&config).await {
                Ok(applied) if applied.failed.is_empty() => applied.summary(),
                Ok(applied) => {
                    let text = format!("{message}; {}", applied.summary());
                    state.end_operation(operation_id, false, text.clone());
                    return Response::Error { message: text };
                }
                Err(error) => {
                    let text = format!("{message}; правки реестра не применились: {error:#}");
                    state.end_operation(operation_id, false, text.clone());
                    return Response::Error { message: text };
                }
            };

            if let Err(error) = cleanup_install_cache(
                &installer_path,
                &package,
                config.driver.keep_downloads,
                config.driver.cleanup_after_install,
            ) {
                let text = format!("{message}; кэш не очищен: {error:#}");
                state.end_operation(operation_id, false, text.clone());
                return Response::Error { message: text };
            }

            state.end_operation(operation_id, true, format!("{message}; {registry}"));
            *state.installed.write() = kv_driver::installed::primary_driver().ok();
            Response::Ok
        }
        Ok(Err(e)) => {
            let text = format!("{e:#}");
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
        Err(e) => {
            state.end_operation(
                operation_id,
                false,
                "задача установки не завершилась".into(),
            );
            Response::Error {
                message: format!("{e}"),
            }
        }
    }
}

/// Очищает кэш скачанных установщиков и распакованных пакетов.
pub async fn clear_cache(state: &Arc<AppState>) -> Response {
    let Some(ticket) = state.try_begin_operation_with_cancel("Очистка кэша", false)
    else {
        return Response::Error {
            message: "дождитесь окончания текущей операции".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;

    let result = tokio::task::spawn_blocking(|| -> Result<u64> {
        let cache = kv_core::paths::cache_dir()?;
        let before = kv_core::paths::dir_size(&cache);
        std::fs::remove_dir_all(&cache).ok();
        std::fs::create_dir_all(&cache).ok();
        Ok(before)
    })
    .await;

    match result {
        Ok(Ok(bytes)) => {
            let message = format!("освобождено {}", human_bytes(bytes));
            state.end_operation(operation_id, true, message.clone());
            Response::Ok
        }
        _ => {
            state.end_operation(operation_id, false, "не удалось очистить кэш".into());
            Response::Error {
                message: "не удалось очистить кэш".into(),
            }
        }
    }
}

/// Открывает папку в проводнике.
pub fn open_folder(path: &Path) -> Response {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("explorer.exe");
        command.arg(path);
        if let Err(e) = command.spawn() {
            return Response::Error {
                message: format!("не удалось открыть папку: {e}"),
            };
        }
        Response::Ok
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Response::Error {
            message: "открытие папки поддерживается только на Windows".into(),
        }
    }
}

/// Путь к распакованному пакету версии, если он уже на диске.
///
/// Интерфейсу нужно показать состав компонентов до установки, а распаковка
/// занимает минуты — поэтому смотрим только на то, что уже развёрнуто.
pub fn package_dir(version: Option<&str>) -> Option<PathBuf> {
    let workdir = kv_driver::install::workdir("").ok()?;

    match version {
        Some(v) => {
            let dir = workdir.join(v);
            dir.join("setup.cfg").is_file().then_some(dir)
        }
        // Версия не указана — берём единственный распакованный пакет.
        None => {
            let mut found: Vec<PathBuf> = std::fs::read_dir(&workdir)
                .ok()?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.join("setup.cfg").is_file())
                .collect();
            (found.len() == 1).then(|| found.remove(0))
        }
    }
}

/// Путь к скачанному установщику версии.
fn download_path(version: &kv_driver::DriverVersion) -> PathBuf {
    kv_core::paths::cache_dir()
        .map(|d| d.join(format!("{version}-desktop.exe")))
        .unwrap_or_else(|_| PathBuf::from(format!("{version}-desktop.exe")))
}

/// Версии драйверов, установщики которых уже скачаны целиком.
///
/// Интерфейсу это нужно, чтобы показать правильную кнопку: скачанный, но
/// не установленный драйвер можно поставить, а установленный — удалить.
///
/// Файл считается скачанным, только если его размер сходится с размером
/// из каталога. Оборванная загрузка иной раз оставляет файл на диске, и
/// без проверки он выглядел бы готовым к установке.
pub fn downloaded_versions(state: &Arc<AppState>) -> Vec<String> {
    let Ok(cache) = kv_core::paths::cache_dir() else {
        return Vec::new();
    };

    let Ok(entries) = std::fs::read_dir(&cache) else {
        return Vec::new();
    };

    // Ожидаемые размеры: из каталога версий.
    let expected: Vec<(String, u64)> = state
        .catalog
        .read()
        .iter()
        .flatten()
        .map(|driver| {
            (
                driver.version.clone(),
                (f64::from(driver.size_mb) * 1024.0 * 1024.0) as u64,
            )
        })
        .collect();

    let mut versions: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.ends_with("-desktop.exe"))
        .filter_map(|name| {
            let version = name.trim_end_matches("-desktop.exe").to_string();

            let file = cache.join(&name);
            let size = file.metadata().ok()?.len();

            // Файл должен быть исполняемым: оборванная загрузка или
            // страница ошибки с расширением .exe не должны выглядеть
            // готовым установщиком.
            let mut head = [0u8; 2];
            let mut handle = std::fs::File::open(&file).ok()?;
            handle.read_exact(&mut head).ok()?;
            if &head != b"MZ" {
                return None;
            }

            // Сверяем с каталогом: расхождение больше двух процентов
            // означает, что файл недокачан или повреждён.
            if let Some((_, expected_bytes)) = expected.iter().find(|(name, _)| *name == version) {
                let tolerance = expected_bytes / 50;
                if size + tolerance < *expected_bytes {
                    return None;
                }
            }

            Some(version)
        })
        .collect();

    versions.sort();
    versions
}

/// Удаляет скачанный установщик версии.
///
/// Файл занимает сотни мегабайт, а после установки он больше не нужен:
/// оставлять его на диске незачем.
pub fn delete_download(version: &str) -> Response {
    let cache = match kv_core::paths::cache_dir() {
        Ok(dir) => dir,
        Err(e) => {
            return Response::Error {
                message: format!("не удалось найти кэш: {e:#}"),
            }
        }
    };
    delete_download_in(&cache, version)
}

fn delete_download_in(cache: &std::path::Path, version: &str) -> Response {
    let Some(version) = kv_driver::DriverVersion::parse(version) else {
        return Response::Error {
            message: "некорректная версия драйвера".into(),
        };
    };
    let file = cache.join(format!("{version}-desktop.exe"));
    let cache = match std::fs::canonicalize(cache) {
        Ok(path) => path,
        Err(e) => {
            return Response::Error {
                message: format!("не удалось найти кэш: {e:#}"),
            }
        }
    };
    let file = match std::fs::canonicalize(&file) {
        Ok(path) => path,
        Err(_) => {
            return Response::Error {
                message: format!("установщик версии {version} не скачан"),
            };
        }
    };
    if !file.starts_with(&cache) || !file.is_file() {
        return Response::Error {
            message: "установщик лежит вне кэша".into(),
        };
    }

    match std::fs::remove_file(&file) {
        Ok(()) => Response::Ok,
        Err(e) => Response::Error {
            message: format!("не удалось удалить установщик: {e:#}"),
        },
    }
}
/// HTTP-клиент агента.
///
/// Для коротких запросов (список версий, описание пакета) хватает
/// полуминутного таймаута.
pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(kv_driver::USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .context("не удалось создать HTTP-клиент")
}

/// HTTP-клиент для скачивания файлов.
///
/// Таймаут здесь — на всю загрузку, а не на соединение: установщик
/// драйвера весит около гигабайта и на быстром интернете идёт несколько
/// минут. Общий таймаут в полминуты обрывал загрузку на середине, и
/// пользователь получал ошибку вместо файла.
pub fn download_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(kv_driver::USER_AGENT)
        // Загрузка может идти долго: ограничиваем только подключение и
        // паузу между пакетами, а не всю операцию.
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
        .context("не удалось создать HTTP-клиент для загрузки")
}

/// «1,4 ГБ» — размеры читаются человеком, а не байтами.
pub fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} ГБ", b / GB)
    } else if b >= MB {
        format!("{:.0} МБ", b / MB)
    } else if b >= KB {
        format!("{:.0} КБ", b / KB)
    } else {
        format!("{bytes} Б")
    }
}

/// Расширение трейта, чтобы не тянуть `futures` ради одной проверки.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_download_не_выходит_за_кэш() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let outside = temp.path().join("581.42-desktop.exe");
        std::fs::write(&outside, b"outside").unwrap();

        let response = delete_download_in(&cache, "../581.42");
        assert!(matches!(response, Response::Error { .. }));
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn cleanup_install_cache_уважает_настройки() {
        let temp = tempfile::tempdir().unwrap();
        let installer = temp.path().join("setup.exe");
        let package = temp.path().join("package");
        std::fs::write(&installer, b"installer").unwrap();
        std::fs::create_dir(&package).unwrap();
        std::fs::write(package.join("setup.cfg"), b"cfg").unwrap();

        cleanup_install_cache(&installer, &package, true, false).unwrap();
        assert!(installer.is_file());
        assert!(package.is_dir());
        cleanup_install_cache(&installer, &package, false, true).unwrap();
        assert!(!installer.exists());
        assert!(!package.exists());
    }

    #[test]
    fn размеры_читаются_человеком() {
        assert_eq!(human_bytes(0), "0 Б");
        assert_eq!(human_bytes(512), "512 Б");
        assert_eq!(human_bytes(1536), "2 КБ");
        assert_eq!(human_bytes(855 * 1024 * 1024), "855 МБ");
        assert_eq!(human_bytes(4 * 1024 * 1024 * 1024), "4.0 ГБ");
    }

    #[test]
    fn путь_установщика_содержит_версию() {
        let path = download_path(&kv_driver::DriverVersion::new(581, 42));
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.contains("581.42"), "получено: {name}");
        assert!(name.ends_with(".exe"));
    }

    #[tokio::test]
    async fn две_операции_подряд_не_запускаются() {
        let state = Arc::new(AppState::new(
            kv_core::config::Config::default(),
            kv_driver::discover::VersionIndex::seed(),
        ));

        let ticket = state
            .try_begin_operation("Скачивание")
            .expect("операция свободна");

        let busy = crate::service::download(
            &state,
            DriverRef {
                version: "581.42".into(),
                catalog_id: None,
                channel: kv_core::config::DriverChannel::GameReady,
            },
        )
        .await;
        assert!(
            matches!(busy, Response::Error { .. }),
            "вторая операция должна быть отклонена"
        );
        assert_eq!(state.operation.read().as_ref().unwrap().id, ticket.id);
        assert_eq!(
            state.progress.read().as_ref().unwrap().operation,
            "Скачивание"
        );
    }

    #[tokio::test]
    #[ignore = "requires network access to the NVIDIA CDN"]
    async fn real_catalog_updates_the_saved_front() {
        use kv_driver::discover::{DiscoveryCursor, VersionIndex};
        use kv_driver::urls::DriverVersion;

        let mut index = VersionIndex::seed();
        index.versions.remove(&DriverVersion::new(621, 47));
        index.cursor = DiscoveryCursor {
            major: 621,
            minor: 40,
            probes: 2,
        };
        let state = Arc::new(AppState::ephemeral(
            kv_core::config::Config::default(),
            index,
        ));

        let entries = crate::service::catalog(&state).await.unwrap();

        assert_eq!(entries[0].version, "621.47");
        assert_eq!(
            state.index.read().latest().map(|known| known.version),
            Some(DriverVersion::new(621, 47))
        );
    }

    #[tokio::test]
    async fn неизвестная_версия_отклоняется_без_сети() {
        let state = Arc::new(AppState::new(
            kv_core::config::Config::default(),
            kv_driver::discover::VersionIndex::seed(),
        ));

        let bad = crate::service::download(
            &state,
            DriverRef {
                version: "не-версия".into(),
                catalog_id: None,
                channel: kv_core::config::DriverChannel::GameReady,
            },
        )
        .await;
        match bad {
            Response::Error { message } => assert!(message.contains("не понял версию")),
            _ => panic!("ожидалась ошибка"),
        }
    }
}
