//! Обновление самой программы из GitHub Releases.
//!
//! Порядок: проверить релизы, скачать подходящий файл, подменить исполняемые
//! файлы и перезапустить агент. Окно обновляется тем же путём, что и драйвер:
//! через IPC, чтобы у интерфейса был один источник состояния.
//!
//! ## Почему подмена, а не установщик
//!
//! Свой установщик — это отдельная сборка, подпись и права администратора.
//! Программа портативная: достаточно заменить два exe рядом с текущим. Поэтому
//! основной вариант — архив `.zip`/`.7z` с `kv-agent.exe` и `kv-ui.exe`.
//! Если в релизе лежит `.exe`, он запускается как установщик.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kv_core::ipc::{Progress, ReleaseInfo, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::state::AppState;

/// Адрес GitHub API.
const API: &str = "https://api.github.com";

/// Сколько последних релизов просматривать.
const RELEASES_PER_PAGE: u32 = 30;

/// Сведения о релизе из GitHub API.
#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

/// Файл, приложенный к релизу.
#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
    browser_download_url: String,
}

/// Проверяет, есть ли версия новее текущей.
///
/// Состояние обновления обновляется в любом исходе: ошибку интерфейс
/// показывает в той же карточке, а не отдельным сообщением.
pub async fn check(state: &Arc<AppState>) -> Response {
    let (repo, include_prerelease) = {
        let config = state.config.read();
        (config.update.repo.clone(), config.update.include_prerelease)
    };

    // Пустой адрес — это «источник не настроен», а не ошибка сети.
    // Автоматическая проверка такие настройки пропускает, а явная кнопка
    // должна сказать, чего не хватает.
    if repo.trim().is_empty() {
        let mut update = state.app_update.write();
        update.current_version = env!("CARGO_PKG_VERSION").to_string();
        update.busy = false;
        update.checked = false;
        update.latest = None;
        update.downloaded = false;
        update.error = Some("репозиторий обновлений не указан".to_string());
        return Response::AppUpdate(Box::new(update.clone()));
    }

    let current = env!("CARGO_PKG_VERSION").to_string();
    {
        let mut update = state.app_update.write();
        update.current_version = current.clone();
        update.busy = true;
        update.error = None;
    }

    let result = fetch_latest(&repo, include_prerelease, &current).await;

    let mut update = state.app_update.write();
    update.busy = false;
    update.checked = true;
    match result {
        Ok(latest) => {
            update.downloaded = latest
                .as_ref()
                .map(|release| {
                    download_path(release)
                        .ok()
                        .and_then(|path| verify_download(release, &path).ok())
                        .is_some()
                })
                .unwrap_or(false);
            update.latest = latest;
            update.error = None;
            if let Some(release) = update.latest.clone() {
                tracing::info!(version = %release.version, "доступно обновление программы");
            }
        }
        Err(e) => {
            update.latest = None;
            update.downloaded = false;
            update.error = Some(format!("{e:#}"));
            tracing::warn!(error = %e, "проверка обновления программы не удалась");
        }
    }

    Response::AppUpdate(Box::new(update.clone()))
}

/// Скачивает найденный релиз.
pub async fn download(state: &Arc<AppState>) -> Response {
    let Some(release) = state.app_update.read().latest.clone() else {
        return Response::Error {
            message: "обновление ещё не найдено".into(),
        };
    };
    if !release.download_url.starts_with("https://") {
        // Адрес приходит из ответа GitHub; всё остальное — не наш случай.
        return Response::Error {
            message: "файл обновления должен скачиваться по https".into(),
        };
    }
    let dest = match download_path(&release) {
        Ok(path) => path,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };

    // Уже скачано — второй раз не качаем только после полной проверки.
    if let Ok(meta) = std::fs::metadata(&dest) {
        if release.asset_size > 0
            && meta.len() == release.asset_size
            && verify_download(&release, &dest).is_ok()
        {
            mark_downloaded(state);
            return Response::AppUpdate(Box::new(state.app_update.read().clone()));
        }
    }

    let Some(ticket) = state.try_begin_operation("Обновление программы") else {
        return Response::Error {
            message: "другая операция уже выполняется".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;
    state.app_update.write().busy = true;

    // Скачивание блокирующее — уводим его в отдельный поток, чтобы не
    // занимать асинхронный исполнитель.
    let progress_state = state.clone();
    let download_release = release.clone();
    let download_dest = dest.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<u64> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("не удалось создать исполнитель для загрузки")?;

        runtime.block_on(async {
            let client = crate::service::download_client()?;
            let request = kv_driver::download::DownloadRequest {
                url: download_release.download_url.clone(),
                dest: download_dest.clone(),
            };

            let mut last_report = Instant::now();
            let cancel_state = progress_state.clone();
            let stats = kv_driver::download::download(
                &client,
                &request,
                &mut |done, total| {
                    if last_report.elapsed() < Duration::from_millis(250) {
                        return;
                    }
                    last_report = Instant::now();
                    let total = total.unwrap_or(download_release.asset_size);
                    let fraction = if total > 0 {
                        done as f32 / total as f32
                    } else {
                        0.0
                    };
                    progress_state.set_progress(Some(Progress {
                        operation: "Обновление программы".into(),
                        fraction: fraction.clamp(0.0, 1.0),
                        message: format!(
                            "скачано {} из {}",
                            crate::service::human_bytes(done),
                            crate::service::human_bytes(total)
                        ),
                        bytes: Some((done, total)),
                        cancellable: true,
                        finished: false,
                        success: false,
                    }));
                },
                &|| cancel_state.is_cancelled(operation_id),
            )
            .await?;

            Ok(stats.bytes)
        })
    })
    .await;

    match result {
        Ok(Ok(bytes)) => {
            if let Err(error) = verify_download(&release, &dest) {
                let text = format!("обновление скачано, но проверка не прошла: {error:#}");
                state.app_update.write().busy = false;
                state.end_operation(operation_id, false, text.clone());
                return Response::Error { message: text };
            }
            mark_downloaded(state);
            state.end_operation(
                operation_id,
                true,
                format!("обновление скачано: {}", crate::service::human_bytes(bytes)),
            );
            Response::AppUpdate(Box::new(state.app_update.read().clone()))
        }
        Ok(Err(e)) => {
            let text = format!("{e:#}");
            state.app_update.write().busy = false;
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
        Err(e) => {
            let text = format!("задача загрузки не завершилась: {e}");
            state.app_update.write().busy = false;
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
    }
}

/// Устанавливает скачанное обновление и перезапускает программу.
///
/// Ответ возвращается до завершения процесса: оконный интерфейс успевает
/// получить подтверждение, а агент затем штатно выходит.
pub async fn install(state: &Arc<AppState>) -> Response {
    let Some(release) = state.app_update.read().latest.clone() else {
        return Response::Error {
            message: "обновление ещё не найдено".into(),
        };
    };
    let dest = match download_path(&release) {
        Ok(path) => path,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };
    if !dest.is_file() {
        return Response::Error {
            message: "обновление ещё не скачано".into(),
        };
    }
    if let Err(error) = verify_download(&release, &dest) {
        return Response::Error {
            message: format!("проверка обновления не прошла: {error:#}"),
        };
    }
    let Some(ticket) = state.try_begin_operation_with_cancel("Установка обновления", false)
    else {
        return Response::Error {
            message: "другая операция уже выполняется".into(),
        };
    };
    let operation_id = ticket.id;
    let _cancel = ticket.cancel;
    let result = tokio::task::spawn_blocking(move || install_blocking(&release, &dest)).await;

    match result {
        Ok(Ok(())) => {
            state.end_operation(
                operation_id,
                true,
                "обновление установлено, программа перезапускается".into(),
            );
            Response::AppUpdate(Box::new(state.app_update.read().clone()))
        }
        Ok(Err(e)) => {
            let text = format!("{e:#}");
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
        Err(e) => {
            let text = format!("задача установки не завершилась: {e}");
            state.end_operation(operation_id, false, text.clone());
            Response::Error { message: text }
        }
    }
}

/// Отмечает релиз скачанным.
fn mark_downloaded(state: &Arc<AppState>) {
    let mut update = state.app_update.write();
    update.downloaded = true;
    update.busy = false;
    update.error = None;
}

/// Куда складывается скачанный файл релиза.
pub fn download_path(release: &ReleaseInfo) -> Result<PathBuf> {
    if release.version.is_empty()
        || !release
            .version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        bail!("неверная версия обновления: {:?}", release.version);
    }
    let asset = Path::new(&release.asset_name);
    if asset.components().count() != 1
        || !asset
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        bail!("неверное имя файла обновления: {:?}", release.asset_name);
    }
    Ok(kv_core::paths::updates_dir()?
        .join(&release.version)
        .join(asset))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("не удалось открыть {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn verify_download(release: &ReleaseInfo, path: &Path) -> Result<()> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("файл обновления не найден: {}", path.display()))?;
    if release.asset_size > 0 && metadata.len() != release.asset_size {
        bail!(
            "размер обновления не совпал: ожидалось {}, получено {}",
            release.asset_size,
            metadata.len()
        );
    }

    let expected = release
        .asset_sha256
        .as_ref()
        .context("обновление не имеет SHA-256 digest из GitHub")?;
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("SHA-256 обновления не совпал");
    }

    if release.asset_name.to_ascii_lowercase().ends_with(".exe") {
        #[cfg(windows)]
        kv_driver::install::verify_trusted_executable(path)
            .with_context(|| format!("недоверенный установщик обновления {}", path.display()))?;
    }
    Ok(())
}

/// Запрашивает релизы и выбирает самый свежий подходящий.
async fn fetch_latest(
    repo: &str,
    include_prerelease: bool,
    current: &str,
) -> Result<Option<ReleaseInfo>> {
    let (owner, name) = parse_repo(repo)?;
    let current_key = version_key(current)
        .with_context(|| format!("не удалось разобрать текущую версию {current:?}"))?;

    let client = crate::service::http_client()?;
    let url = format!("{API}/repos/{owner}/{name}/releases?per_page={RELEASES_PER_PAGE}");
    let response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("GitHub не ответил")?;

    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!("репозиторий {owner}/{name} не найден");
    }
    let response = response
        .error_for_status()
        .with_context(|| format!("GitHub вернул ошибку {status}"))?;

    let releases: Vec<GithubRelease> = response
        .json()
        .await
        .context("не удалось разобрать список релизов GitHub")?;

    let mut best: Option<(Vec<u64>, ReleaseInfo)> = None;
    for release in releases {
        if release.draft || (release.prerelease && !include_prerelease) {
            continue;
        }
        let Some(key) = version_key(&release.tag_name) else {
            tracing::debug!(tag = %release.tag_name, "версия релиза не разобрана");
            continue;
        };
        if key <= current_key {
            continue;
        }
        if best
            .as_ref()
            .map(|(found, _)| key <= *found)
            .unwrap_or(false)
        {
            continue;
        }
        // Релиз без подходящего файла пропускаем: ставить нечего.
        let Some(info) = release.into_info() else {
            tracing::debug!("в релизе нет файла для обновления");
            continue;
        };
        best = Some((key, info));
    }

    Ok(best.map(|(_, info)| info))
}

impl GithubRelease {
    /// Превращает релиз в сведения для интерфейса, выбирая файл.
    fn into_info(self) -> Option<ReleaseInfo> {
        let asset = pick_asset(&self.assets)?;
        let version = version_text(&self.tag_name)?;
        let title = self
            .name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.tag_name.clone());

        Some(ReleaseInfo {
            version,
            title,
            notes: self.body.unwrap_or_default(),
            published_at: self.published_at.unwrap_or_default(),
            asset_name: asset.name.clone(),
            asset_size: asset.size,
            asset_sha256: asset.digest.as_deref().and_then(sha256_from_digest),
            download_url: asset.browser_download_url.clone(),
            page_url: self.html_url.unwrap_or_default(),
            prerelease: self.prerelease,
        })
    }
}

/// Разбирает `владелец/имя`.
fn parse_repo(repo: &str) -> Result<(String, String)> {
    let trimmed = repo.trim().trim_end_matches('/');
    let (owner, name) = trimmed
        .split_once('/')
        .with_context(|| format!("репозиторий задан неверно: {repo:?} (ожидается владелец/имя)"))?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    if !valid(owner) || !valid(name) {
        bail!("репозиторий задан неверно: {repo:?} (ожидается владелец/имя)");
    }
    Ok((owner.to_string(), name.to_string()))
}

/// Выбирает файл релиза для скачивания.
///
/// Архив предпочтительнее установщика: его можно распаковать и подменить
/// файлы без прав администратора. Между архивами `.7z` чуть предпочтительнее:
/// он меньше.
fn pick_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    assets
        .iter()
        .filter_map(|asset| asset_rank(&asset.name).map(|rank| (rank, asset)))
        .min_by_key(|(rank, asset)| (*rank, std::cmp::Reverse(asset.size)))
        .map(|(_, asset)| asset)
}

fn sha256_from_digest(digest: &str) -> Option<String> {
    let hash = digest
        .strip_prefix("sha256:")
        .or_else(|| digest.strip_prefix("SHA256:"))?;
    (hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

/// Пригодность файла: меньше — лучше.
fn asset_rank(name: &str) -> Option<u8> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".7z") {
        Some(0)
    } else if lower.ends_with(".zip") {
        Some(1)
    } else if lower.ends_with(".exe") && !lower.contains("uninstall") {
        Some(2)
    } else {
        None
    }
}

/// Версия без ведущей `v` и без служебных пометок.
fn version_text(tag: &str) -> Option<String> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?.trim();
    (!core.is_empty()).then(|| core.to_string())
}

/// Числовой ключ версии для сравнения.
///
/// `1.2.3`, `v1.2.3` и `1.2.3-beta.1` дают `[1, 2, 3]`: предварительная
/// версия того же номера не считается новее.
fn version_key(text: &str) -> Option<Vec<u64>> {
    let core = version_text(text)?;
    let mut parts = Vec::new();
    for part in core.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        parts.push(digits.parse().ok()?);
    }
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// Распаковывает и подменяет файлы программы.
fn install_blocking(release: &ReleaseInfo, archive: &Path) -> Result<()> {
    let install_dir = install_dir()?;
    #[cfg(windows)]
    let _archive_lock = kv_driver::install::lock_executable(archive)?;
    verify_download(release, archive)?;

    if release.asset_name.to_ascii_lowercase().ends_with(".exe") {
        launch_installer(archive)?;
        crate::close_ui();
        crate::shutdown_requested();
        return Ok(());
    }

    let staging = kv_core::paths::updates_dir()?
        .join(&release.version)
        .join("unpacked");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .with_context(|| format!("не удалось очистить {}", staging.display()))?;
    }
    std::fs::create_dir_all(&staging)
        .with_context(|| format!("не удалось создать {}", staging.display()))?;
    extract_archive(archive, &staging)?;

    let new_agent =
        find_file(&staging, "kv-agent.exe").context("в архиве обновления нет kv-agent.exe")?;
    let new_ui = find_file(&staging, "kv-ui.exe");
    #[cfg(windows)]
    let _agent_lock = kv_driver::install::lock_executable(&new_agent)?;
    #[cfg(windows)]
    let _ui_lock = new_ui
        .as_ref()
        .map(|path| kv_driver::install::lock_executable(path))
        .transpose()?;

    #[cfg(windows)]
    {
        kv_driver::install::verify_trusted_executable(&new_agent)
            .context("новый kv-agent.exe не имеет доверенной подписи")?;
        if let Some(ui) = &new_ui {
            kv_driver::install::verify_trusted_executable(ui)
                .context("новый kv-ui.exe не имеет доверенной подписи")?;
        }
    }

    // Проверяем, что ставить есть куда: программа должна быть рядом.
    let agent_target = install_dir.join("kv-agent.exe");
    if !agent_target.is_file() {
        bail!("рядом с агентом нет kv-agent.exe — установка обновления невозможна");
    }

    swap_program_files(&new_agent, new_ui.as_deref(), &install_dir)?;

    schedule_restart(&install_dir)?;
    crate::close_ui();
    crate::shutdown_requested();
    Ok(())
}

/// Каталог, где лежат исполняемые файлы программы.
fn install_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("не удалось определить путь к агенту")?;
    exe.parent()
        .map(Path::to_path_buf)
        .context("у агента нет родительского каталога")
}

/// Ищет файл по имени во вложенных каталогах.
fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path
            .file_name()
            .map(|file| file.to_string_lossy().eq_ignore_ascii_case(name))
            .unwrap_or(false)
        {
            return Some(path);
        }
    }
    None
}

/// Подменяет agent/UI одной транзакцией и оставляет `.old` до health-check.
fn swap_program_files(
    agent_source: &Path,
    ui_source: Option<&Path>,
    install_dir: &Path,
) -> Result<()> {
    let agent_target = install_dir.join("kv-agent.exe");
    if !agent_target.is_file() {
        bail!("рядом с агентом нет kv-agent.exe — установка обновления невозможна");
    }
    let ui_target = install_dir.join("kv-ui.exe");
    let agent_backup = install_dir.join("kv-agent.exe.old");
    let ui_backup = install_dir.join("kv-ui.exe.old");
    let agent_temp = install_dir.join(".kv-agent-update.tmp");
    let ui_temp = install_dir.join(".kv-ui-update.tmp");

    std::fs::copy(agent_source, &agent_temp)
        .with_context(|| format!("не удалось подготовить {}", agent_target.display()))?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&agent_temp)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("не удалось синхронизировать {}", agent_temp.display()))?;
    if let Some(source) = ui_source {
        std::fs::copy(source, &ui_temp)
            .with_context(|| format!("не удалось подготовить {}", ui_target.display()))?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&ui_temp)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("не удалось синхронизировать {}", ui_temp.display()))?;
    }

    let _ = std::fs::remove_file(&agent_backup);
    let _ = std::fs::remove_file(&ui_backup);
    let mut agent_moved = false;
    let mut ui_moved = false;
    let mut agent_installed = false;
    let mut ui_installed = false;
    let result = (|| -> Result<()> {
        std::fs::rename(&agent_target, &agent_backup)
            .with_context(|| format!("не удалось отодвинуть {}", agent_target.display()))?;
        agent_moved = true;
        std::fs::rename(&agent_temp, &agent_target)
            .with_context(|| format!("не удалось заменить {}", agent_target.display()))?;
        agent_installed = true;

        if ui_source.is_some() {
            if ui_target.exists() {
                std::fs::rename(&ui_target, &ui_backup)
                    .with_context(|| format!("не удалось отодвинуть {}", ui_target.display()))?;
                ui_moved = true;
            }
            std::fs::rename(&ui_temp, &ui_target)
                .with_context(|| format!("не удалось заменить {}", ui_target.display()))?;
            ui_installed = true;
        }
        Ok(())
    })();

    if result.is_err() {
        if agent_installed {
            let _ = std::fs::remove_file(&agent_target);
        }
        if ui_installed {
            let _ = std::fs::remove_file(&ui_target);
        }
        if agent_moved {
            let _ = std::fs::rename(&agent_backup, &agent_target);
        }
        if ui_moved {
            let _ = std::fs::rename(&ui_backup, &ui_target);
        }
        let _ = std::fs::remove_file(&agent_temp);
        let _ = std::fs::remove_file(&ui_temp);
    }
    result
}

/// Распаковывает архив обновления.
fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let lower = archive
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if lower.ends_with(".7z") {
        let file = std::fs::File::open(archive)
            .with_context(|| format!("не удалось открыть {}", archive.display()))?;
        kv_driver::install::extract_7z_limited(file, dest)
            .with_context(|| format!("не удалось распаковать {}", archive.display()))?;
        return Ok(());
    }

    // ZIP распаковывает системный tar из Windows 10. Путь абсолютный:
    // PATH и рабочий каталог не должны подменить исполняемый файл.
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let tar = PathBuf::from(root).join("System32").join("tar.exe");
        let mut command = std::process::Command::new(&tar);
        command.arg("-xf").arg(archive).arg("-C").arg(dest);
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
        let output = command
            .output()
            .context("не удалось запустить распаковку архива")?;
        if !output.status.success() {
            bail!(
                "не удалось распаковать {}: {}",
                archive.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    #[cfg(not(windows))]
    bail!("распаковка обновления поддерживается только на Windows")
}

/// Запускает установщик обновления.
fn launch_installer(installer: &Path) -> Result<()> {
    std::process::Command::new(installer)
        .spawn()
        .with_context(|| format!("не удалось запустить {}", installer.display()))?;
    Ok(())
}

fn cmd_escape(path: &Path) -> String {
    path.display().to_string().replace('%', "%%")
}

/// Готовит перезапуск: скрипт ждёт выхода агента и запускает новую версию.
///
/// Запускать новый агент сразу нельзя: старый ещё держит IPC-канал, и новый
/// решил бы, что уже работает, и открыл окно вместо фоновой работы.
fn build_restart_script(install_dir: &Path) -> String {
    let agent = install_dir.join("kv-agent.exe");
    let ui = install_dir.join("kv-ui.exe");
    let ui_backup = install_dir.join("kv-ui.exe.old");
    let agent_backup = install_dir.join("kv-agent.exe.old");
    let agent = cmd_escape(&agent);
    let ui = cmd_escape(&ui);
    let agent_backup = cmd_escape(&agent_backup);
    let ui_backup = cmd_escape(&ui_backup);

    format!(
        "@echo off\r\nsetlocal DisableDelayedExpansion\r\n\
         ping -n 5 127.0.0.1 >nul\r\n\
         start \"\" \"{agent}\" --minimized\r\n\
         set \"KVANT_OK=0\"\r\n\
         for /L %%i in (1,1,20) do (\r\n\
           ping -n 2 127.0.0.1 >nul\r\n\
           \"{agent}\" ping >nul 2>&1\r\n\
           if not errorlevel 1 set \"KVANT_OK=1\" & goto health_done\r\n\
         )\r\n\
         :health_done\r\n\
         if \"%KVANT_OK%\"==\"1\" (\r\n\
           del /f /q \"{agent_backup}\" >nul 2>&1\r\n\
           del /f /q \"{ui_backup}\" >nul 2>&1\r\n\
         ) else (\r\n\
           \"%SystemRoot%\\System32\\taskkill.exe\" /F /IM kv-agent.exe >nul 2>&1\r\n\
           move /y \"{agent_backup}\" \"{agent}\" >nul 2>&1\r\n\
           if exist \"{ui_backup}\" move /y \"{ui_backup}\" \"{ui}\" >nul 2>&1\r\n\
           start \"\" \"{agent}\" --minimized\r\n\
         )\r\n\
         del /f /q \"%~f0\" >nul 2>&1\r\n"
    )
}

fn schedule_restart(install_dir: &Path) -> Result<()> {
    let script = kv_core::paths::updates_dir()?.join("restart.cmd");
    let text = build_restart_script(install_dir);
    std::fs::write(&script, text)
        .with_context(|| format!("не удалось записать {}", script.display()))?;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let cmd = PathBuf::from(root).join("System32").join("cmd.exe");
        std::process::Command::new(cmd)
            .arg("/C")
            .arg(&script)
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn()
            .context("не удалось запустить перезапуск")?;
        Ok(())
    }

    #[cfg(not(windows))]
    bail!("перезапуск поддерживается только на Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_завершает_нового_агента_до_восстановления() {
        let script = build_restart_script(Path::new(r"C:\Kvant"));
        let kill = script.find("taskkill").expect("есть завершение процесса");
        let restore = script.find("move /y").expect("есть восстановление");
        assert!(kill < restore, "сначала процесс, затем откат");
    }

    #[test]
    fn версии_сравниваются_численно() {
        assert!(version_key("0.2.0") > version_key("0.1.9"));
        assert_eq!(version_key("v1.2.0"), version_key("1.2"));
        assert_eq!(version_key("1.2.3-beta.1"), version_key("1.2.3"));
        assert_eq!(version_key("мусор"), None);
        assert_eq!(version_key("v"), None);
    }

    #[test]
    fn репозиторий_разбирается() {
        assert_eq!(
            parse_repo("owner/repo").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            parse_repo(" https://example ").is_err(),
            true,
            "ссылка вместо владелец/имя — ошибка"
        );
        assert!(parse_repo("один").is_err());
        assert!(parse_repo("/имя").is_err());
    }

    #[test]
    fn архив_предпочтительнее_установщика() {
        let assets = vec![
            GithubAsset {
                name: "KvantSetup.exe".into(),
                size: 10,
                digest: None,
                browser_download_url: "u".into(),
            },
            GithubAsset {
                name: "Kvant.zip".into(),
                size: 20,
                digest: None,
                browser_download_url: "u".into(),
            },
            GithubAsset {
                name: "Kvant.7z".into(),
                size: 5,
                digest: None,
                browser_download_url: "u".into(),
            },
            GithubAsset {
                name: "checksums.txt".into(),
                size: 1,
                digest: None,
                browser_download_url: "u".into(),
            },
        ];
        assert_eq!(pick_asset(&assets).unwrap().name, "Kvant.7z");
    }

    #[test]
    fn без_подходящего_файла_обновления_нет() {
        let assets = vec![GithubAsset {
            name: "checksums.txt".into(),
            size: 1,
            digest: None,
            browser_download_url: "u".into(),
        }];
        assert!(pick_asset(&assets).is_none());
    }

    fn test_release(asset_name: &str, size: u64, sha256: Option<String>) -> ReleaseInfo {
        ReleaseInfo {
            version: "9.9.9".into(),
            title: "test".into(),
            notes: String::new(),
            published_at: String::new(),
            asset_name: asset_name.into(),
            asset_size: size,
            asset_sha256: sha256,
            download_url: "https://example.invalid/update".into(),
            page_url: String::new(),
            prerelease: false,
        }
    }

    #[test]
    fn github_digest_parses_only_sha256() {
        assert_eq!(
            sha256_from_digest(
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            ),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string())
        );
        assert_eq!(sha256_from_digest("sha512:abcd"), None);
        assert_eq!(sha256_from_digest("sha256:not-hex"), None);
    }

    #[test]
    fn download_path_rejects_traversal_components() {
        assert!(download_path(&test_release("../evil.7z", 1, None)).is_err());
        let mut release = test_release("update.7z", 1, None);
        release.version = "../escape".into();
        assert!(download_path(&release).is_err());
    }

    #[test]
    fn downloaded_exe_requires_sha256_before_signature_check() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("update.exe");
        std::fs::write(&path, b"MZ fake").unwrap();
        let error = verify_download(&test_release("update.exe", 7, None), &path).unwrap_err();
        assert!(error.to_string().contains("SHA-256"), "{error:#}");
    }

    #[test]
    fn downloaded_archive_requires_matching_size_and_sha256() {
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("update.7z");
        std::fs::write(&path, b"payload").unwrap();
        let hash = Sha256::digest(b"payload");
        let sha = hash
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let release = test_release("update.7z", 7, Some(sha));
        verify_download(&release, &path).unwrap();
        std::fs::write(&path, b"tamper!").unwrap();
        assert!(verify_download(&release, &path).is_err());
        assert!(verify_download(
            &test_release(
                "update.7z",
                8,
                Some(hash.iter().map(|byte| format!("{byte:02x}")).collect())
            ),
            &path
        )
        .is_err());
    }

    #[test]
    fn updater_swap_replaces_pair_and_keeps_backups() {
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("install");
        std::fs::create_dir(&install).unwrap();
        std::fs::write(install.join("kv-agent.exe"), b"old agent").unwrap();
        std::fs::write(install.join("kv-ui.exe"), b"old ui").unwrap();
        let staging = temp.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("kv-agent.exe"), b"new agent").unwrap();
        std::fs::write(staging.join("kv-ui.exe"), b"new ui").unwrap();

        swap_program_files(
            &staging.join("kv-agent.exe"),
            Some(&staging.join("kv-ui.exe")),
            &install,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(install.join("kv-agent.exe")).unwrap(),
            b"new agent"
        );
        assert_eq!(std::fs::read(install.join("kv-ui.exe")).unwrap(), b"new ui");
        assert_eq!(
            std::fs::read(install.join("kv-agent.exe.old")).unwrap(),
            b"old agent"
        );
        assert_eq!(
            std::fs::read(install.join("kv-ui.exe.old")).unwrap(),
            b"old ui"
        );
    }

    #[test]
    fn updater_swap_rolls_back_agent_when_ui_source_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("install");
        std::fs::create_dir(&install).unwrap();
        std::fs::write(install.join("kv-agent.exe"), b"old agent").unwrap();
        std::fs::write(install.join("kv-ui.exe"), b"old ui").unwrap();
        let staging = temp.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("kv-agent.exe"), b"new agent").unwrap();

        assert!(swap_program_files(
            &staging.join("kv-agent.exe"),
            Some(&staging.join("missing-ui.exe")),
            &install,
        )
        .is_err());
        assert_eq!(
            std::fs::read(install.join("kv-agent.exe")).unwrap(),
            b"old agent"
        );
        assert_eq!(std::fs::read(install.join("kv-ui.exe")).unwrap(), b"old ui");
    }

    #[test]
    fn архив_распаковывается_и_находится_агент() {
        // Собираем настоящий zip: та же проверка, что и для релиза.
        let root = std::env::temp_dir().join("kv-test-update-zip");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("archive").join("Kvant")).unwrap();
        std::fs::write(
            root.join("archive").join("Kvant").join("kv-agent.exe"),
            b"MZ",
        )
        .unwrap();
        std::fs::write(root.join("archive").join("Kvant").join("kv-ui.exe"), b"MZ").unwrap();

        let archive = root.join("update.zip");
        let output = std::process::Command::new("tar")
            .arg("-a")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(root.join("archive"))
            .arg("Kvant")
            .output()
            .expect("tar должен запуститься");
        assert!(output.status.success(), "архив не собрался: {:?}", output);

        let staging = root.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        extract_archive(&archive, &staging).expect("архив должен распаковаться");

        assert!(find_file(&staging, "kv-agent.exe").is_some());
        assert!(find_file(&staging, "kv-ui.exe").is_some());
        assert!(find_file(&staging, "setup.exe").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
