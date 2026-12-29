//! Каталоги данных приложения.
//!
//! Всё состояние живёт в `%LOCALAPPDATA%\KVIDIA`, чтобы не требовать прав
//! администратора и не мешать установленному NVIDIA App.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `%LOCALAPPDATA%\KVIDIA` — корень всех данных приложения.
///
/// Путь задаётся вручную, а не через `ProjectDirs`: тот добавляет к имени
/// ещё и подкаталог на Windows, из-за чего данные оказываются в
/// `KVIDIA\KVIDIA\data`.
pub fn root() -> Result<PathBuf> {
    let base =
        directories::BaseDirs::new().context("не удалось определить каталоги пользователя")?;
    Ok(base.data_local_dir().join("Kvant"))
}

/// Конфигурация пользователя.
pub fn config_file() -> Result<PathBuf> {
    Ok(root()?.join("config.toml"))
}

/// Журнал агента.
pub fn log_file() -> Result<PathBuf> {
    Ok(root()?.join("logs").join("agent.log"))
}

/// Кэш скачанных пакетов драйверов и распакованных установщиков.
pub fn cache_dir() -> Result<PathBuf> {
    Ok(root()?.join("cache"))
}

/// Рабочая папка распакованного драйвера перед установкой.
pub fn driver_workdir() -> Result<PathBuf> {
    Ok(cache_dir()?.join("work"))
}

/// Метаданные установленного/использованного драйвера.
pub fn driver_state_file() -> Result<PathBuf> {
    Ok(root()?.join("state").join("driver.json"))
}

/// Скачанные обновления самой программы.
pub fn updates_dir() -> Result<PathBuf> {
    Ok(root()?.join("updates"))
}

/// Каталог с готовыми записями экрана.
pub fn captures_dir() -> Result<PathBuf> {
    Ok(root()?.join("captures"))
}

/// Каталог записей с учётом настройки пользователя.
///
/// Пустая настройка — обычная папка программы. Свой путь нужен, когда
/// записи должны лежать на другом диске.
pub fn captures_dir_in(configured: &str) -> Result<PathBuf> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return captures_dir();
    }
    Ok(PathBuf::from(trimmed))
}

/// Директория кольцевого буфера Instant Replay.
pub fn replay_buffer_dir() -> Result<PathBuf> {
    Ok(root()?.join("replay"))
}

/// IPC-сокеты (по одному на пользователя).
pub fn ipc_dir() -> Result<PathBuf> {
    Ok(root()?.join("run"))
}

/// Пользовательский каталог с настройками UI (кэш иконок, состояние окон).
pub fn ui_cache_dir() -> Result<PathBuf> {
    Ok(root()?.join("ui"))
}

/// Резервная копия конфига, создаётся перед каждой записью.
pub fn config_backup() -> Result<PathBuf> {
    Ok(root()?.join("config.toml.bak"))
}

/// Каталоги, оставшиеся от прошлой версии, где путь строился через
/// `ProjectDirs` и уезжал в `%LOCALAPPDATA%\KVIDIA\KVIDIA\data`.
///
/// Указываются относительно `%LOCALAPPDATA%`: от вложенного варианта к
/// плоскому, чтобы данные обоих появились в новом корне.
#[cfg(windows)]
const LEGACY_ROOTS: &[&str] = &[r"KVIDIA\KVIDIA\data", r"KVIDIA\KVIDIA", r"KVIDIA"];

/// Ссылки и точки повторного разбора не являются обычными каталогами:
/// обход мог бы привести за пределы старого или нового корня.
#[cfg(windows)]
fn is_link_or_reparse(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(windows)]
fn is_plain_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir() && !is_link_or_reparse(&metadata))
        .unwrap_or(false)
}

/// Удаляет каталог только если после рекурсивной очистки он пуст.
///
/// Файлы и ссылки никогда не удаляются. Если остался хоть один элемент,
/// `remove_dir` верёт ошибку, а каталог и всё его содержимое сохранятся.
#[cfg(windows)]
fn remove_empty_dirs(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Ok(());
    }

    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() && !is_link_or_reparse(&metadata) {
            remove_empty_dirs(&entry.path())?;
        }
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(e) => Err(e),
    }
}

/// Убирает остатки старой вложенной раскладки из нового корня.
///
/// При переносе вложенная папка `KVIDIA\KVIDIA` попадает внутрь нового
/// корня как вложенная. Удаляются только пустые каталоги: содержимое могло
/// оказаться важным и не должно исчезать вместе с «оболочкой».
#[cfg(windows)]
fn remove_nested_legacy(root: &Path) {
    for name in ["KVIDIA", "data"] {
        let leftover = root.join(name);
        if let Err(e) = remove_empty_dirs(&leftover) {
            tracing::warn!(error = %e, path = %leftover.display(), "не удалось убрать пустые остатки старой раскладки");
        }
    }
}

/// Переносит данные из старого расположения в текущее.
///
/// Нужно из-за смены пути: пользователь, у которого уже был настроен агент,
/// иначе потерял бы настройки. Переносится только то, чего ещё нет на новом
/// месте. После копирования убираются лишь пустые каталоги; исходные файлы
/// остаются на месте, даже если не были перенесены.
#[cfg(windows)]
fn migrate_legacy_data() {
    let Some(base) = directories::BaseDirs::new() else {
        return;
    };
    let Ok(current) = root() else { return };
    migrate_legacy_data_from(base.data_local_dir(), &current);
}

#[cfg(windows)]
fn migrate_legacy_data_from(local: &Path, current: &Path) {
    for legacy in LEGACY_ROOTS {
        let legacy = local.join(legacy);
        if !is_plain_dir(&legacy) || legacy == current {
            continue;
        }

        tracing::info!(from = %legacy.display(), "переносим данные из старого расположения");
        if let Err(e) = copy_tree(&legacy, current) {
            tracing::warn!(error = %e, "не удалось перенести старые данные");
            continue;
        }

        if let Err(e) = remove_empty_dirs(&legacy) {
            tracing::warn!(error = %e, path = %legacy.display(), "не удалось убрать пустые каталоги старого расположения");
        }
    }
}

#[cfg(not(windows))]
fn migrate_legacy_data() {}

/// Рекурсивно копирует содержимое `from` в `to`, не затирая существующее.
///
/// Уже существующие файлы не трогаются: на новом месте лежит актуальная
/// версия, и подменять её старой нельзя. Ссылки и точки повторного разбора
/// пропускаются, чтобы не читать и не писать за пределами этих каталогов.
#[cfg(windows)]
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    if !is_plain_dir(from) {
        return Ok(());
    }
    match std::fs::symlink_metadata(to) {
        Ok(metadata) if !metadata.is_dir() || is_link_or_reparse(&metadata) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} не является обычным каталогом", to.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(to)?;
        }
        Err(e) => return Err(e),
    }

    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let metadata = std::fs::symlink_metadata(&source)?;
        if is_link_or_reparse(&metadata) {
            continue;
        }
        if metadata.is_dir() {
            copy_tree(&source, &target)?;
        } else if metadata.is_file() {
            match std::fs::symlink_metadata(&target) {
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// Создаёт все каталоги, которые нужны для нормальной работы агента.
pub fn ensure_all() -> Result<()> {
    migrate_legacy_data();
    ensure_all_in(&root()?)
}

fn ensure_all_in(root: &Path) -> Result<()> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) => {
            #[cfg(windows)]
            let is_reparse = is_link_or_reparse(&metadata);
            #[cfg(not(windows))]
            let is_reparse = false;

            if !metadata.is_dir() || is_reparse {
                anyhow::bail!("{} не является обычным каталогом", root.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("не удалось проверить каталог {}", root.display()));
        }
    }

    #[cfg(windows)]
    remove_nested_legacy(root);

    for path in [
        root.to_path_buf(),
        root.join("logs"),
        root.join("cache").join("work"),
        root.join("updates"),
        root.join("captures"),
        root.join("replay"),
        root.join("run"),
        root.join("state"),
    ] {
        std::fs::create_dir_all(&path)
            .with_context(|| format!("не удалось создать каталог {}", path.display()))?;
    }
    Ok(())
}

/// Размер каталога в байтах (рекурсивно). Используется для «очистить кэш».
pub fn dir_size(path: &Path) -> u64 {
    fn walk(dir: &std::path::Path, acc: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                walk(&entry.path(), acc);
            } else {
                *acc = acc.saturating_add(meta.len());
            }
        }
    }
    let mut total = 0;
    walk(path, &mut total);
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn все_каталоги_создаются() {
        let dir = temp_dir("ensure-all");
        let current = dir.join("Kvant");

        ensure_all_in(&current).expect("каталоги должны создаваться");
        assert!(current.is_dir());
        assert!(current.join("cache").is_dir());
        assert!(current.join("logs").is_dir());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn ensure_all_отвергает_junction_в_корне() {
        let dir = temp_dir("ensure-all-junction");
        let current = dir.join("Kvant");
        let outside = dir.join("outside");
        std::fs::create_dir_all(
            outside
                .join("KVIDIA")
                .join("data")
                .join("empty")
                .join("deep"),
        )
        .unwrap();
        std::fs::create_dir_all(outside.join("data")).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"outside").unwrap();

        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&current)
            .arg(&outside)
            .output()
            .expect("не удалось создать junction для теста");
        assert!(
            output.status.success(),
            "mklink /J завершился ошибкой: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let result = ensure_all_in(&current);

        assert!(
            result.is_err(),
            "junction в корне не должен приниматься за обычный каталог"
        );
        let err = result.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains(current.to_str().unwrap()),
            "нет пути в ошибке: {message}"
        );
        assert!(
            !outside.join("logs").exists(),
            "каталоги не должны создаваться через junction"
        );
        assert!(
            outside.join("KVIDIA").is_dir(),
            "legacy-очистка не должна затронуть цель junction"
        );
        assert!(
            outside.join("data").is_dir(),
            "legacy-очистка не должна затронуть цель junction"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"outside"
        );

        std::fs::remove_dir(&current).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn корень_лежит_прямо_в_localappdata() {
        let root = root().unwrap();
        let local = directories::BaseDirs::new()
            .unwrap()
            .data_local_dir()
            .to_path_buf();

        // Регрессия: `ProjectDirs::from("dev", "KVIDIA", "KVIDIA")` на Windows
        // добавлял подкаталог, и данные оказывались в `KVIDIA\KVIDIA\data` —
        // две копии конфига в разных местах.
        assert_eq!(
            root.parent().unwrap(),
            local,
            "корень должен быть прямым потомком"
        );
        assert_eq!(
            root.file_name().unwrap().to_string_lossy(),
            "Kvant",
            "имя каталога фиксировано"
        );
        assert!(root.to_string_lossy().ends_with(r"\Kvant"));
    }

    #[test]
    fn конфиг_лежит_рядом_с_прочими_данными() {
        let root = root().unwrap();
        assert_eq!(config_file().unwrap().parent().unwrap(), root);
        assert_eq!(cache_dir().unwrap().parent().unwrap(), root);
        assert_eq!(
            log_file().unwrap().parent().unwrap().parent().unwrap(),
            root
        );
    }

    #[cfg(windows)]
    #[test]
    fn непустой_вложенный_legacy_сохраняет_файл() {
        let dir = temp_dir("nested-legacy-nonempty");
        let current = dir.join("Kvant");
        let nested = current.join("KVIDIA").join("data");
        std::fs::create_dir_all(nested.join("empty").join("deep")).unwrap();
        std::fs::create_dir_all(current.join("data").join("empty").join("deep")).unwrap();
        let sentinel = nested.join("sentinel.txt");
        std::fs::write(&sentinel, b"keep me").unwrap();

        remove_nested_legacy(&current);

        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
        assert!(
            current.join("KVIDIA").is_dir(),
            "непустой родитель должен остаться"
        );
        assert!(
            !nested.join("empty").exists(),
            "пустые дочерние каталоги удаляются"
        );
        assert!(!current.join("data").exists(), "пустой data удаляется");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn пустые_вложенные_legacy_каталоги_удаляются() {
        let dir = temp_dir("nested-legacy-empty");
        let current = dir.join("Kvant");
        std::fs::create_dir_all(current.join("KVIDIA").join("data").join("deep")).unwrap();
        std::fs::create_dir_all(current.join("data").join("deep")).unwrap();

        remove_nested_legacy(&current);

        assert!(!current.join("KVIDIA").exists());
        assert!(!current.join("data").exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn миграция_legacy_сохраняет_исходники_и_убирает_лишь_пустое() {
        let dir = temp_dir("legacy-migration");
        let local = dir.join("LocalAppData");
        let current = local.join("Kvant");
        let legacy = local.join("KVIDIA");
        std::fs::create_dir_all(legacy.join("empty").join("deep")).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(legacy.join("sentinel.txt"), b"old").unwrap();
        std::fs::write(legacy.join("config.toml"), b"old config").unwrap();
        std::fs::write(current.join("config.toml"), b"current config").unwrap();

        migrate_legacy_data_from(&local, &current);

        assert_eq!(std::fs::read(current.join("sentinel.txt")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(current.join("config.toml")).unwrap(),
            b"current config"
        );
        assert_eq!(
            std::fs::read(legacy.join("sentinel.txt")).unwrap(),
            b"old",
            "исходный файл не удаляется"
        );
        assert_eq!(
            std::fs::read(legacy.join("config.toml")).unwrap(),
            b"old config"
        );
        assert!(!legacy.join("empty").exists(), "пустые каталоги удаляются");
        assert!(legacy.is_dir(), "непустое старое расположение сохраняется");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn копирование_legacy_не_затирает_текущие_файлы() {
        let dir = temp_dir("legacy-copy");
        let source = dir.join("old");
        let target = dir.join("new");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(source.join("nested").join("config.toml"), b"old").unwrap();
        std::fs::write(source.join("only-old.txt"), b"copy me").unwrap();
        std::fs::write(target.join("nested").join("config.toml"), b"current").unwrap();

        copy_tree(&source, &target).unwrap();

        assert_eq!(
            std::fs::read(target.join("nested").join("config.toml")).unwrap(),
            b"current"
        );
        assert_eq!(
            std::fs::read(target.join("only-old.txt")).unwrap(),
            b"copy me"
        );
        assert_eq!(
            std::fs::read(source.join("only-old.txt")).unwrap(),
            b"copy me",
            "источник сохраняется"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn копирование_legacy_пропускает_символические_ссылки() {
        use std::os::windows::fs::symlink_dir;

        let dir = temp_dir("legacy-symlink");
        let source = dir.join("old");
        let target = dir.join("new");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"outside").unwrap();
        if let Err(err) = symlink_dir(&outside, source.join("link")) {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                // Создание ссылок может быть запрещено без Developer Mode.
                std::fs::remove_dir_all(dir).unwrap();
                return;
            }
            panic!("не удалось создать символическую ссылку: {err}");
        }

        copy_tree(&source, &target).unwrap();

        assert!(
            std::fs::symlink_metadata(target.join("link")).is_err(),
            "ссылку копировать нельзя"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"outside"
        );
        assert!(std::fs::symlink_metadata(source.join("link"))
            .unwrap()
            .file_type()
            .is_symlink());

        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kv-core-paths-{label}-{}-{nonce}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("создаём изолированный тестовый каталог");
        path
    }
}
