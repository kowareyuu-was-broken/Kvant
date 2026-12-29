//! Установка драйвера: распаковка пакета, удаление лишних компонентов и
//! запуск установщика.
//!
//! Пакет NVIDIA — это 7z-архив с exe-заглушкой (SFX). Мы его распаковываем
//! во временный каталог, вырезаем ненужные компоненты **до** запуска
//! установщика и только потом передаём ему управление. Установщик видит
//! уменьшенный пакет и ставит именно его.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::manifest::{component_directory, remove_components, Modification, SetupConfig};
use crate::preset::Preset;

/// Имя файла манифеста в корне пакета.
pub const SETUP_CFG: &str = "setup.cfg";
/// Имя установщика в корне пакета.
pub const SETUP_EXE: &str = "setup.exe";

const MAX_EXTRACT_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_EXTRACT_ENTRIES: u32 = 200_000;

#[derive(Default)]
struct ExtractBudget {
    total: u64,
    entries: u32,
}

impl ExtractBudget {
    fn accept(&mut self, size: u64) -> Result<()> {
        self.entries = self
            .entries
            .checked_add(1)
            .context("слишком много файлов в архиве")?;
        if self.entries > MAX_EXTRACT_ENTRIES {
            bail!("архив содержит больше {MAX_EXTRACT_ENTRIES} записей");
        }
        self.total = self
            .total
            .checked_add(size)
            .context("размер архива переполнен")?;
        if self.total > MAX_EXTRACT_BYTES {
            bail!("распакованный архив превышает {MAX_EXTRACT_BYTES} байт");
        }
        Ok(())
    }
}

#[cfg(windows)]
fn available_space(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut ancestor = path;
    while !ancestor.exists() {
        ancestor = ancestor
            .parent()
            .context("у архива нет существующего родителя")?;
    }
    let wide: Vec<u16> = ancestor
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    // SAFETY: строка с нулём живёт до вызова, free — валидный out-параметр.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free), None, None) }
        .context("не удалось проверить свободное место")?;
    Ok(free)
}

#[cfg(not(windows))]
fn available_space(_path: &Path) -> Result<u64> {
    Ok(u64::MAX)
}

/// Распаковывает 7z с лимитом объёма, числа записей и свободного места.
pub fn extract_7z_limited<R: Read + Seek>(reader: R, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)
        .with_context(|| format!("не удалось создать каталог {}", dest.display()))?;
    let mut budget = ExtractBudget::default();
    sevenz_rust2::decompress_with_extract_fn(reader, dest, |entry, reader, destination| {
        budget
            .accept(entry.size())
            .map_err(|error| sevenz_rust2::Error::Other(format!("{error:#}").into()))?;
        if budget.total
            > available_space(destination)
                .map_err(|error| sevenz_rust2::Error::Other(format!("{error:#}").into()))?
        {
            return Err(sevenz_rust2::Error::Other(
                "недостаточно свободного места".into(),
            ));
        }
        if entry.is_directory() {
            std::fs::create_dir_all(destination)?;
            return Ok(true);
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output = std::fs::File::create(destination)?;
        let expected = entry.size();
        let copied = std::io::copy(&mut reader.take(expected), &mut output)?;
        if copied != expected {
            return Err(sevenz_rust2::Error::Other(
                format!(
                    "файл {} закончился раньше объявленного размера",
                    destination.display()
                )
                .into(),
            ));
        }
        Ok(true)
    })
    .map_err(|error| anyhow::anyhow!("не удалось распаковать архив: {error}"))
}
/// Копия манифеста до правок.
///
/// Нужна, чтобы вернуть компоненты при смене профиля на более мягкий: в
/// рабочем `setup.cfg` удалённых компонентов уже нет, а каталоги стёрты.
pub const ORIGINAL_CFG: &str = "kvant-original-setup.cfg";

/// Сигнатура 7z-архива.
const SEVEN_Z_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

/// Сколько байт в начале файла просматривается в поисках архива.
const SIGNATURE_SEARCH_LIMIT: u64 = 64 * 1024 * 1024;

/// Распаковывает установщик в `dest`.
///
/// Возвращает размер распакованного в байтах.
pub fn extract(installer: &Path, dest: &Path) -> Result<u64> {
    if dest.join(SETUP_CFG).is_file() {
        tracing::info!(dir = %dest.display(), "пакет уже распакован, повторно не распаковываем");
        remember_original(dest)?;
        return Ok(kv_core::paths::dir_size(dest));
    }

    std::fs::create_dir_all(dest)
        .with_context(|| format!("не удалось создать каталог {}", dest.display()))?;

    // Установщик NVIDIA — самораспаковывающийся архив: в начале файла
    // лежит PE-заглушка, а сам 7z-архив начинается дальше. Библиотека
    // такой файл не читает: сигнатуру она ищет с самого начала.
    let mut file = std::fs::File::open(installer)
        .with_context(|| format!("не удалось открыть {}", installer.display()))?;
    let offset = archive_offset(&mut file)
        .with_context(|| format!("не удалось распаковать {}", installer.display()))?;

    if offset > 0 {
        tracing::info!(offset, "в установщике найден 7z-архив за заглушкой");
    }

    let payload = PayloadReader::new(file, offset)?;
    extract_7z_limited(payload, dest)?;

    if !dest.join(SETUP_CFG).is_file() {
        bail!(
            "в распакованном пакете нет {SETUP_CFG} — это не драйвер NVIDIA? \
             (каталог {})",
            dest.display()
        );
    }

    remember_original(dest)?;

    let size = kv_core::paths::dir_size(dest);
    tracing::info!(dir = %dest.display(), mb = size / 1024 / 1024, "пакет распакован");
    Ok(size)
}

/// Сохраняет копию манифеста до правок.
///
/// Копия создаётся один раз: если пакет уже обработан старой версией
/// программы (есть отметка о профиле, а копии нет), его `setup.cfg` — не
/// оригинал, и сохранять его нельзя.
fn remember_original(package: &Path) -> Result<()> {
    let original = package.join(ORIGINAL_CFG);
    if original.is_file() || applied_profile(package).is_some() {
        return Ok(());
    }

    let cfg = package.join(SETUP_CFG);
    if !cfg.is_file() {
        return Ok(());
    }

    std::fs::copy(&cfg, &original)
        .with_context(|| format!("не удалось сохранить исходный {}", cfg.display()))?;
    Ok(())
}

/// Исходный манифест пакета, до вырезания компонентов.
///
/// `None` — копии нет: пакет распакован старой версией программы.
pub fn original_config(package: &Path) -> Option<SetupConfig> {
    let xml = std::fs::read_to_string(package.join(ORIGINAL_CFG)).ok()?;
    SetupConfig::parse(&xml).ok()
}

/// Смещение, на котором начинается 7z-архив внутри файла.
///
/// Возвращает 0 для обычного архива. Поиск идёт по началу файла: заглушка
/// самораспаковывающегося архива занимает первые мегабайты.
fn archive_offset(file: &mut std::fs::File) -> Result<u64> {
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut position = 0u64;

    loop {
        let read = file
            .read(&mut buffer)
            .context("не удалось прочитать файл")?;
        if read < 6 {
            break;
        }

        for index in 0..=read - 6 {
            if buffer[index..index + 6] == SEVEN_Z_SIGNATURE {
                return Ok(position + index as u64);
            }
        }

        position += read as u64;
        if position >= SIGNATURE_SEARCH_LIMIT {
            break;
        }
        if read < buffer.len() {
            break;
        }
    }

    bail!("в файле нет 7z-архива")
}

/// Читатель, отбрасывающий начало файла.
///
/// Отдаёт библиотеке только 7z-поток: смещения в заголовке архива отсчитываются
/// от конца файла, а он у самораспаковывающегося установщика общий.
struct PayloadReader<R> {
    /// Сам файл.
    inner: R,
    /// Сколько байт в начале файла пропускается.
    offset: u64,
    /// Сколько байт осталось после пропуска.
    length: u64,
    /// Текущая позиция внутри оставшейся части.
    position: u64,
}

impl<R: Read + Seek> PayloadReader<R> {
    /// Готовит читатель: пропускает начало файла.
    fn new(mut inner: R, offset: u64) -> Result<Self> {
        let total = inner
            .seek(SeekFrom::End(0))
            .context("не удалось измерить файл")?;
        inner
            .seek(SeekFrom::Start(offset))
            .context("не удалось перейти к архиву")?;
        Ok(Self {
            inner,
            offset,
            length: total.saturating_sub(offset),
            position: 0,
        })
    }
}

impl<R: Read> Read for PayloadReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.length || buf.is_empty() {
            return Ok(0);
        }

        let wanted = ((self.length - self.position) as usize).min(buf.len());
        let read = self.inner.read(&mut buf[..wanted])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for PayloadReader<R> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let target = match from {
            SeekFrom::Start(pos) => pos as i128,
            SeekFrom::Current(delta) => self.position as i128 + delta as i128,
            SeekFrom::End(delta) => self.length as i128 + delta as i128,
        };

        let clamped = target.clamp(0, self.length as i128) as u64;
        self.inner.seek(SeekFrom::Start(self.offset + clamped))?;
        self.position = clamped;
        Ok(clamped)
    }
}

/// Что и в каком объёме удалили.
#[derive(Debug, Clone, Default)]
pub struct Applied {
    pub modification: Modification,
    /// Сколько байт освободилось на диске.
    pub saved_bytes: u64,
    /// Сколько компонентов осталось в пакете.
    pub remaining_components: usize,
    /// Сколько весит готовый пакет.
    pub package_size: u64,
    /// Пакет был уже подготовлен: заново его не трогали.
    pub reused: bool,
    /// Пакет распакован заново: прошлый профиль удалил больше, чем нужно
    /// новому.
    pub restored: bool,
    /// Размеры вырезанных компонентов, замеренные до удаления.
    pub removed_sizes: std::collections::BTreeMap<String, u64>,
}

/// Файлы, которые нельзя стирать вместе с компонентом.
///
/// NVI2 кэширует EULA и политику конфиденциальности NVIDIA App по путям из
/// корневых строк `setup.cfg`, даже если сам компонент не устанавливается.
/// Если удалить каталог целиком, установщик падает на этапе кэширования:
/// `missing source directory ...\NvApp\Unified_EULA`.
fn keep_entries(dir_name: &str) -> &'static [&'static str] {
    match dir_name {
        "NvApp" => &["Unified_EULA", "PrivacyPolicy", "FunctionalConsent_"],
        _ => &[],
    }
}

/// Удаляет каталог, сохраняя перечисленные записи верхнего уровня.
///
/// Имена сравниваются целиком, а записи, оканчивающиеся подчёркиванием,
/// считаются префиксом (`FunctionalConsent_ru-RU.txt`).
fn remove_keeping(target: &Path, keep: &[&str]) -> std::io::Result<()> {
    if keep.is_empty() {
        return std::fs::remove_dir_all(target);
    }

    for entry in std::fs::read_dir(target)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let preserved = keep
            .iter()
            .any(|k| name == *k || (k.ends_with('_') && name.starts_with(k)));
        if preserved {
            continue;
        }

        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }

    // Пустой каталог тоже убираем; если что-то сохранили — оставляем.
    let _ = std::fs::remove_dir(target);
    Ok(())
}

static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("у setup.cfg нет родительской папки")?;
    let name = path
        .file_name()
        .context("у setup.cfg нет имени")?
        .to_string_lossy();
    let nonce = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{name}.{}-{nonce}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("не удалось создать {}", temp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("не удалось записать {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("не удалось синхронизировать {}", temp.display()))?;
        drop(file);
        std::fs::rename(&temp, path)
            .with_context(|| format!("не удалось заменить {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn planned_removals(
    config: &SetupConfig,
    preset: Preset,
    extra_removals: &[String],
    keep_components: &[String],
) -> HashSet<String> {
    let mut remove = crate::preset::components_for(preset, config);
    for name in extra_removals {
        if config.component(name).is_some() {
            remove.insert(name.clone());
        }
    }
    for name in keep_components {
        remove.remove(name);
    }
    remove
}

/// Применяет пресет к распакованному пакету на диске.
///
/// Шаги: вырезать компоненты из `setup.cfg`, удалить их каталоги, применить
/// дополнительные правки реестра из конфигурации.
///
/// Операция необратима — вызывать её нужно на копии, а не на кэше.
pub fn apply(
    package: &Path,
    preset: Preset,
    extra_removals: &[String],
    keep_components: &[String],
) -> Result<Applied> {
    let cfg_path = package.join(SETUP_CFG);
    let xml = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("не удалось прочитать {}", cfg_path.display()))?;

    let config = SetupConfig::parse(&xml)?;
    let remove = planned_removals(&config, preset, extra_removals, keep_components);

    let problems = config.validate_removal(&remove);
    if !problems.is_empty() {
        bail!("профиль нельзя применить:\n  {}", problems.join("\n  "));
    }

    let (edited, modification) = remove_components(&xml, &remove)?;
    atomic_write(&cfg_path, edited.as_bytes())
        .context("не удалось записать изменённый setup.cfg")?;

    // Каталоги удаляются после правки манифеста: если что-то пойдёт не так,
    // пакет останется согласованным.
    let mut saved = 0u64;
    let mut dir_sizes = std::collections::HashMap::new();
    for dir_name in config.directories_to_remove(&remove) {
        let target = package.join(&dir_name);
        if !target.exists() {
            continue;
        }
        let size = kv_core::paths::dir_size(&target);
        match remove_keeping(&target, keep_entries(&dir_name)) {
            Ok(()) => {
                // Часть файлов могла остаться: вырезано ровно столько,
                // сколько действительно исчезло с диска.
                let left = if target.exists() {
                    kv_core::paths::dir_size(&target)
                } else {
                    0
                };
                let freed = size.saturating_sub(left);
                saved += freed;
                dir_sizes.insert(dir_name.clone(), freed);
                tracing::debug!(dir = %dir_name, mb = freed / 1024 / 1024, "каталог удалён");
            }
            Err(e) => tracing::warn!(dir = %dir_name, error = %e, "не удалось удалить каталог"),
        }
    }

    // Размеры вырезанных компонентов: после удаления узнать их уже неоткуда,
    // а интерфейсу они нужны, чтобы показать вырезанное честно.
    let mut component_sizes = std::collections::BTreeMap::new();
    for component in &config.components {
        let Some(dir) = component_directory(&component.name) else {
            continue;
        };
        if let Some(size) = dir_sizes.get(dir) {
            component_sizes.insert(component.name.clone(), *size);
        }
    }

    let remaining = SetupConfig::parse(&std::fs::read_to_string(&cfg_path)?)?
        .components
        .len();

    tracing::info!(
        version = %config.version,
        removed = modification.removed.len(),
        saved_mb = saved / 1024 / 1024,
        "пакет модифицирован"
    );

    Ok(Applied {
        modification,
        saved_bytes: saved,
        remaining_components: remaining,
        package_size: kv_core::paths::dir_size(package),
        reused: false,
        restored: false,
        removed_sizes: component_sizes,
    })
}

/// Каталоги, которые удалит пресет, без применения правок.
///
/// Нужен UI, чтобы показать пользователю, что именно исчезнет, до того как
/// он нажмёт «установить».
pub fn preview(package: &Path, preset: Preset) -> Result<(SetupConfig, HashSet<String>, u64)> {
    let xml = std::fs::read_to_string(package.join(SETUP_CFG))
        .context("не удалось прочитать setup.cfg")?;
    let config = SetupConfig::parse(&xml)?;
    let remove = crate::preset::components_for(preset, &config);

    let freed: u64 = config
        .directories_to_remove(&remove)
        .iter()
        .map(|d| kv_core::paths::dir_size(&package.join(d)))
        .sum();

    Ok((config, remove, freed))
}

/// Имя файла с отметкой о профиле.
const PROFILE_MARKER: &str = "kvant-profile.txt";

/// Имя файла с размерами пакета до обработки.
const PACKAGE_STATS: &str = "kvant-package-stats.json";

/// Что мы знаем о пакете до вырезания компонентов.
///
/// После удаления каталогов их размер уже не восстановить, а интерфейс должен
/// показывать, сколько именно было вырезано — иначе после автооптимизации
/// список компонентов выглядит пустым.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackageStats {
    /// Размер пакета сразу после распаковки.
    pub original_size: u64,
    /// Размеры каталогов вырезанных компонентов до удаления.
    pub component_sizes: std::collections::BTreeMap<String, u64>,
}

/// Сохранённые размеры пакета, если они есть.
pub fn package_stats(package: &Path) -> Option<PackageStats> {
    let text = std::fs::read_to_string(package.join(PACKAGE_STATS)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_package_stats(package: &Path, stats: &PackageStats) -> Result<()> {
    let json = serde_json::to_vec_pretty(stats)?;
    std::fs::write(package.join(PACKAGE_STATS), json).context("не удалось сохранить размеры пакета")
}

/// Ключ профиля: чем и с какими правками обработан пакет.
///
/// Сравнивается с тем, что лежит в пакете: если пользователь поменял
/// настройки, пакет надо готовить заново.
pub fn profile_key(
    preset: Preset,
    extra_removals: &[String],
    tweaks: &[String],
    keep_components: &[String],
) -> String {
    let mut names: Vec<&str> = extra_removals.iter().map(|name| name.as_str()).collect();
    names.sort_unstable();
    let mut tweaks: Vec<&str> = tweaks.iter().map(|name| name.as_str()).collect();
    tweaks.sort_unstable();
    let mut keep: Vec<&str> = keep_components.iter().map(|name| name.as_str()).collect();
    keep.sort_unstable();
    format!(
        "{:?}|{}|{}|{}",
        preset,
        names.join(","),
        tweaks.join(","),
        keep.join(",")
    )
}

/// Каким профилем обработан распакованный пакет.
pub fn applied_profile(package: &Path) -> Option<String> {
    std::fs::read_to_string(package.join(PROFILE_MARKER))
        .ok()
        .map(|text| text.trim().to_string())
}

/// Запоминает, каким профилем обработан пакет.
pub fn remember_profile(package: &Path, key: &str) -> Result<()> {
    std::fs::write(package.join(PROFILE_MARKER), key)
        .context("не удалось записать отметку о профиле")
}

/// Готов ли пакет к установке: распакован и обработан тем же профилем.
pub fn is_ready(package: &Path, key: &str) -> bool {
    package.join(SETUP_CFG).is_file() && applied_profile(package).as_deref() == Some(key)
}

/// Применяет правки самого манифеста установщика.
///
/// В отличие от вырезания компонентов, такие правки меняют сам `setup.cfg`:
/// например, убирают файл согласия на телеметрию. Возвращает список
/// применённых правок.
pub fn apply_manifest_tweaks(package: &Path, enabled: &[String]) -> Result<Vec<String>> {
    let mut applied = Vec::new();
    let cfg_path = package.join(SETUP_CFG);
    if !cfg_path.is_file() {
        return Ok(applied);
    }

    if enabled.iter().any(|id| id == "installer-consent") {
        let xml = std::fs::read_to_string(&cfg_path).context("не удалось прочитать setup.cfg")?;
        let (edited, removed) = crate::manifest::remove_installer_consent(&xml)?;
        if removed {
            atomic_write(&cfg_path, edited.as_bytes())
                .context("не удалось записать изменённый setup.cfg")?;
            tracing::info!("из манифеста убран файл согласия на телеметрию");
        }
        applied.push("installer-consent".to_string());
    }

    Ok(applied)
}

/// Придётся ли распаковывать пакет заново.
///
/// Пакет мог быть обрезан прошлым профилем. Если новый профиль оставляет
/// хотя бы один ранее удалённый компонент, правки манифеста мало: каталоги
/// уже стёрты с диска, и их нужно вернуть из установщика.
fn requires_restore(
    package: &Path,
    preset: Preset,
    extra_removals: &[String],
    keep_components: &[String],
) -> Result<bool> {
    let cfg_path = package.join(SETUP_CFG);
    if !cfg_path.is_file() {
        return Ok(false);
    }

    let Some(original) = original_config(package) else {
        // Отметка о профиле есть, а копии манифеста нет: пакет обработан
        // версией программы без этой копии. Надёжнее распаковать заново.
        return Ok(applied_profile(package).is_some());
    };

    let current = SetupConfig::parse(&std::fs::read_to_string(&cfg_path)?)?;
    let present: HashSet<&str> = current
        .components
        .iter()
        .map(|component| component.name.as_str())
        .collect();
    let removed_before: HashSet<&str> = original
        .components
        .iter()
        .map(|component| component.name.as_str())
        .filter(|name| !present.contains(name))
        .collect();

    if removed_before.is_empty() {
        return Ok(false);
    }

    let desired = planned_removals(&original, preset, extra_removals, keep_components);

    Ok(removed_before.iter().any(|name| !desired.contains(*name)))
}

/// Готовит установщик: распаковывает и вырезает лишнее.
///
/// Возвращает, что именно вырезано и сколько освободилось. Если пакет уже
/// готов, ничего не делается: повторная обработка только тратит время.
///
/// Если пакет обрезан прошлым профилем, а новый оставляет часть удалённого,
/// установщик распаковывается заново: вернуть стёртые каталоги иначе нельзя.
pub fn optimize(
    installer: &Path,
    package: &Path,
    preset: Preset,
    extra_removals: &[String],
    tweaks: &[String],
    keep_components: &[String],
) -> Result<Applied> {
    #[cfg(windows)]
    verify_authenticode(installer)
        .with_context(|| format!("не удалось проверить установщик {}", installer.display()))?;
    let key = profile_key(preset, extra_removals, tweaks, keep_components);

    if is_ready(package, &key) {
        let size = kv_core::paths::dir_size(package);
        tracing::info!(dir = %package.display(), "пакет уже готов к установке");
        return Ok(Applied {
            modification: Modification::default(),
            saved_bytes: 0,
            remaining_components: 0,
            package_size: size,
            reused: true,
            restored: false,
            removed_sizes: Default::default(),
        });
    }

    let restored = requires_restore(package, preset, extra_removals, keep_components)?;
    if restored {
        if !installer.is_file() {
            bail!(
                "пакет уже обрезан прошлым профилем, а для возврата компонентов нужен \
                 скачанный установщик {} — скачайте версию заново",
                installer.display()
            );
        }
        tracing::info!(
            dir = %package.display(),
            "новый профиль мягче прошлого — распаковываем пакет заново"
        );
        std::fs::remove_dir_all(package)
            .with_context(|| format!("не удалось очистить {}", package.display()))?;
    }

    extract(installer, package)?;
    // Размер до правок: после вырезания его уже не узнать.
    let original_size = kv_core::paths::dir_size(package);
    let applied = apply(package, preset, extra_removals, keep_components)?;
    apply_manifest_tweaks(package, tweaks)?;
    remember_profile(package, &key)?;

    // При повторной обработке (профиль стал строже) старые размеры остаются
    // верными: каталоги, вырезанные в прошлый раз, уже не измерить. Новые
    // удаления добавляются к ним.
    let mut stats = package_stats(package).unwrap_or_default();
    if stats.original_size == 0 {
        stats.original_size = original_size;
    }
    for (name, size) in &applied.removed_sizes {
        stats.component_sizes.entry(name.clone()).or_insert(*size);
    }
    if let Err(e) = save_package_stats(package, &stats) {
        tracing::warn!(error = %e, "не удалось сохранить размеры компонентов");
    }

    Ok(Applied {
        package_size: kv_core::paths::dir_size(package),
        reused: false,
        restored,
        ..applied
    })
}

/// Параметры запуска установщика.
#[derive(Debug, Clone, Copy)]
pub struct InstallOptions {
    /// Полная (чистая) установка поверх текущей.
    pub clean: bool,
    /// Не перезагружать компьютер после установки.
    pub suppress_reboot: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            clean: true,
            suppress_reboot: true,
        }
    }
}

/// Параметры NVI2 для конкретного режима установки.
fn setup_arguments(options: InstallOptions) -> String {
    let mut arguments = vec!["-s", "-n", "-passive"];
    if options.clean {
        arguments.push("-clean");
    }
    if !options.suppress_reboot {
        arguments.push("-reboot");
    }
    arguments.join(" ")
}

/// Подпись должна принадлежать NVIDIA, а не любому доверенному издателю.
fn publisher_is_nvidia(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("NVIDIA") || name.eq_ignore_ascii_case("NVIDIA Corporation")
}

/// Проверяет доверенную Authenticode-подпись без привязки к издателю.
#[cfg(windows)]
pub fn verify_trusted_executable(path: &Path) -> Result<()> {
    verify_authenticode_with_publisher(path, None)
}

/// Проверяет Authenticode-подпись и требует издателя NVIDIA.
#[cfg(windows)]
fn verify_authenticode(path: &Path) -> Result<()> {
    verify_authenticode_with_publisher(path, Some("NVIDIA"))
}

#[cfg(windows)]
fn verify_authenticode_with_publisher(path: &Path, expected_publisher: Option<&str>) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::core::{BOOL, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{HANDLE, HWND, S_OK, TRUST_E_NOSIGNATURE};
    use windows::Win32::Security::Cryptography::{
        CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    };
    use windows::Win32::Security::WinTrust::{
        WinVerifyTrust, CRYPT_PROVIDER_SGNR, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA,
        WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE,
        WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UICONTEXT_EXECUTE, WTD_UI_NONE,
    };

    // windows 0.62 скрывает эти helper'ы за features Catalog/Sip. Их ABI
    // стабилен, а CRYPT_PROVIDER_DATA здесь нужен только как непрозрачный указатель.
    #[link(name = "wintrust")]
    extern "system" {
        #[link_name = "WTHelperProvDataFromStateData"]
        fn provider_data_from_state_data(state: HANDLE) -> *mut std::ffi::c_void;

        #[link_name = "WTHelperGetProvSignerFromChain"]
        fn signer_from_chain(
            provider: *mut std::ffi::c_void,
            index: u32,
            counter_signer: BOOL,
            counter_signer_index: u32,
        ) -> *mut CRYPT_PROVIDER_SGNR;
    }

    let path_wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path_wide.as_ptr()),
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwUIContext: WTD_UICONTEXT_EXECUTE,
        ..Default::default()
    };

    // SAFETY: action — требуемый GUID, data — полностью заполненная структура,
    // а path_wide и file живут до конца синхронного вызова WinVerifyTrust.
    let status = HRESULT(unsafe {
        WinVerifyTrust(
            HWND::default(),
            &mut action,
            std::ptr::from_mut(&mut data).cast(),
        )
    });

    // Издателя читаем только после успешной проверки доверия и до освобождения
    // состояния. Результат возвращаем после закрытия состояния ниже.
    let publisher_result = if status == S_OK && expected_publisher.is_some() {
        Some((|| -> Result<()> {
            if data.hWVTStateData.is_invalid() {
                bail!(
                    "Authenticode: у {} нет данных проверки подписи",
                    path.display()
                );
            }

            // SAFETY: состояние получено от успешного WinVerifyTrust и ещё открыто.
            let provider = unsafe { provider_data_from_state_data(data.hWVTStateData) };
            if provider.is_null() {
                bail!(
                    "Authenticode: не удалось получить данные поставщика {}",
                    path.display()
                );
            }

            // SAFETY: provider указывает на данные открытого состояния; helper
            // возвращает первого signer без countersigner.
            let signer = unsafe { signer_from_chain(provider, 0, BOOL::from(false), 0) };
            if signer.is_null() {
                bail!(
                    "Authenticode: не удалось получить подписанта {}",
                    path.display()
                );
            }

            // SAFETY: ненулевой signer принадлежит открытому состоянию.
            let signer = unsafe { &*signer };
            if signer.csCertChain == 0 || signer.pasCertChain.is_null() {
                bail!(
                    "Authenticode: у подписанта {} нет сертификата",
                    path.display()
                );
            }

            // SAFETY: csCertChain и pasCertChain подтверждают наличие первой записи.
            let provider_cert = unsafe { &*signer.pasCertChain };
            if provider_cert.pCert.is_null() {
                bail!(
                    "Authenticode: у подписанта {} нет контекста сертификата",
                    path.display()
                );
            }

            // SAFETY: pCert ненулевой и принадлежит открытому состоянию.
            let cert = unsafe { &*provider_cert.pCert };

            // SAFETY: cert действителен до закрытия состояния; null-буфер запрашивает
            // требуемую длину имени, включая завершающий нуль.
            let name_length =
                unsafe { CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, None) };
            if name_length == 0 {
                let error = std::io::Error::last_os_error();
                bail!(
                    "Authenticode: не удалось прочитать издателя {}: {error}",
                    path.display()
                );
            }

            let mut name = vec![0u16; name_length as usize];
            // SAFETY: cert действителен, а name имеет длину, которую вернул
            // предыдущий вызов CertGetNameStringW.
            let written = unsafe {
                CertGetNameStringW(
                    cert,
                    CERT_NAME_SIMPLE_DISPLAY_TYPE,
                    0,
                    None,
                    Some(&mut name),
                )
            };
            if written == 0 {
                let error = std::io::Error::last_os_error();
                bail!(
                    "Authenticode: не удалось прочитать издателя {}: {error}",
                    path.display()
                );
            }
            if written > name.len() as u32 || name[written as usize - 1] != 0 {
                bail!(
                    "Authenticode: {} вернул некорректное имя издателя",
                    path.display()
                );
            }

            let publisher = String::from_utf16(&name[..written as usize - 1])
                .context("Authenticode: имя издателя не является корректным UTF-16")?;
            if !publisher_is_nvidia(&publisher) {
                bail!(
                    "Authenticode: файл {} подписан не NVIDIA (издатель: {publisher})",
                    path.display()
                );
            }
            Ok(())
        })())
    } else {
        None
    };

    // Поставщик мог выделить состояние даже при ошибке проверки.
    if !data.hWVTStateData.is_invalid() {
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: action и data по-прежнему валидны; hWVTStateData получен
        // от предыдущего вызова и освобождается ровно один раз.
        let _ = unsafe {
            WinVerifyTrust(
                HWND::default(),
                &mut action,
                std::ptr::from_mut(&mut data).cast(),
            )
        };
    }

    if let Some(result) = publisher_result {
        result?;
    }

    if status == S_OK {
        return Ok(());
    }
    if status == TRUST_E_NOSIGNATURE {
        bail!("Authenticode: файл {} не подписан", path.display());
    }
    bail!(
        "Authenticode: не удалось подтвердить доверенную подпись {}: {status}",
        path.display()
    )
}

/// Держит проверенный файл открытым только для чтения до запуска или копирования.
#[cfg(windows)]
pub fn lock_executable(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .context("не удалось заблокировать исполняемый файл от замены")
}

/// Запускает только setup.exe от имени администратора.
///
/// Подпись проверяется до UAC. Возвращает настоящий код завершения установщика;
/// stdout и stderr пусты, потому что ShellExecuteExW их не перехватывает.
#[cfg(windows)]
pub fn run_setup(package: &Path, options: InstallOptions) -> Result<std::process::Output> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::ExitStatusExt;

    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let setup = package.join(SETUP_EXE);
    if !setup.is_file() {
        bail!("в пакете нет {SETUP_EXE}");
    }
    let _setup_lock = lock_executable(&setup)?;
    verify_authenticode(&setup)?;

    let setup_wide: Vec<u16> = setup
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let package_wide: Vec<u16> = package
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let arguments = setup_arguments(options);
    let arguments_wide: Vec<u16> = arguments.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: windows::core::w!("runas"),
        lpFile: windows::core::PCWSTR(setup_wide.as_ptr()),
        lpParameters: windows::core::PCWSTR(arguments_wide.as_ptr()),
        lpDirectory: windows::core::PCWSTR(package_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    tracing::info!(package = %package.display(), "запуск setup.exe с запросом прав администратора");
    // SAFETY: структура заполнена, cbSize точен, все строки с нулевым
    // терминатором живут до завершения синхронного вызова ShellExecuteExW.
    unsafe { ShellExecuteExW(&mut info) }.with_context(|| {
        format!(
            "не удалось запустить {} от имени администратора",
            setup.display()
        )
    })?;

    let process = info.hProcess;
    if process.is_invalid() {
        bail!("ShellExecuteExW не вернул дескриптор setup.exe");
    }

    // SAFETY: process — открытый дескриптор, полученный от ShellExecuteExW;
    // ожидание не меняет владение дескриптором.
    let wait = unsafe { WaitForSingleObject(process, INFINITE) };
    if wait != WAIT_OBJECT_0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: этот поток единолично владеет process и закрывает его один раз.
        let _ = unsafe { CloseHandle(process) };
        bail!("не удалось дождаться setup.exe: {error}");
    }

    let mut exit_code = 0u32;
    // SAFETY: process ещё открыт, а exit_code — валидный указатель на u32.
    let exit_result = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    // SAFETY: этот поток единолично владеет process и закрывает его один раз.
    let close_result = unsafe { CloseHandle(process) };
    exit_result.context("не удалось получить код завершения setup.exe")?;
    close_result.context("не удалось закрыть дескриптор setup.exe")?;

    tracing::info!(code = exit_code, "setup.exe завершился");
    Ok(std::process::Output {
        status: std::process::ExitStatus::from_raw(exit_code),
        stdout: Vec::new(),
        stderr: Vec::new(),
    })
}

#[cfg(not(windows))]
pub fn run_setup(_package: &Path, _options: InstallOptions) -> Result<std::process::Output> {
    bail!("установка драйвера поддерживается только на Windows")
}

/// Путь к рабочему каталогу пакета заданной версии.
pub fn workdir(version: &str) -> Result<PathBuf> {
    Ok(kv_core::paths::driver_workdir()?.join(version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn lock_исполняемого_файла_запрещает_замену() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("setup.exe");
        std::fs::write(&path, b"signed").unwrap();
        let lock = lock_executable(&path).unwrap();
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
            .is_err());
        drop(lock);
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_ok());
    }

    #[test]
    fn путь_работы_включает_версию() {
        let dir = workdir("581.42").unwrap();
        assert!(dir.to_string_lossy().contains("581.42"));
        assert!(dir.to_string_lossy().contains("work"));
    }

    #[test]
    fn параметры_установщика_зависят_от_опций() {
        let cases = [
            (
                InstallOptions {
                    clean: false,
                    suppress_reboot: true,
                },
                "-s -n -passive",
            ),
            (
                InstallOptions {
                    clean: true,
                    suppress_reboot: true,
                },
                "-s -n -passive -clean",
            ),
            (
                InstallOptions {
                    clean: false,
                    suppress_reboot: false,
                },
                "-s -n -passive -reboot",
            ),
            (
                InstallOptions {
                    clean: true,
                    suppress_reboot: false,
                },
                "-s -n -passive -clean -reboot",
            ),
        ];

        for (options, expected) in cases {
            let arguments = setup_arguments(options);
            assert_eq!(arguments, expected, "опции: {options:?}");
            assert_eq!(
                arguments.contains("-reboot"),
                !options.suppress_reboot,
                "нельзя одновременно запрещать и разрешать перезагрузку: {arguments}"
            );
            assert_eq!(
                arguments.contains("-clean"),
                options.clean,
                "опции: {options:?}"
            );
        }
    }

    #[test]
    fn publisher_is_nvidia_accepts_nvidia_publishers() {
        for name in [
            "NVIDIA Corporation",
            "NVIDIA",
            "nvidia",
            "  nViDiA Corporation\t",
        ] {
            assert!(
                publisher_is_nvidia(name),
                "должен принять издателя {name:?}"
            );
        }
    }

    #[test]
    fn publisher_is_nvidia_rejects_other_publishers() {
        for name in ["", "   ", "Not NVIDIA", "Advanced Micro Devices"] {
            assert!(
                !publisher_is_nvidia(name),
                "должен отклонить издателя {name:?}"
            );
        }
    }

    #[test]
    fn extract_budget_ограничивает_объём_и_число_файлов() {
        let mut budget = ExtractBudget::default();
        budget.accept(MAX_EXTRACT_BYTES - 1).unwrap();
        assert!(budget.accept(2).is_err());
        let mut many = ExtractBudget::default();
        for _ in 0..MAX_EXTRACT_ENTRIES {
            many.accept(1).unwrap();
        }
        assert!(many.accept(1).is_err());
    }

    #[test]
    fn keep_components_исключают_компонент_из_пресета() {
        let xml = r#"<setup version="1.0"><install>
            <sub-package name="NvTelemetry"><properties><bool name="IsNvAppComponent" value="true"/></properties></sub-package>
            <sub-package name="ShadowPlay"><properties><bool name="IsNvAppComponent" value="true"/></properties></sub-package>
        </install></setup>"#;
        let cfg = SetupConfig::parse(xml).unwrap();
        let remove = planned_removals(
            &cfg,
            Preset::NvApp,
            &["NvTelemetry".to_string()],
            &["NvTelemetry".to_string()],
        );
        assert!(!remove.contains("NvTelemetry"));
        assert!(remove.contains("ShadowPlay"));
    }

    #[test]
    fn atomic_write_заменяет_файл_без_временных_остатков() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("setup.cfg");
        std::fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(windows)]
    fn optimize_отклоняет_неподписанный_исходник_до_использования_кэша() {
        let temp = tempfile::tempdir().unwrap();
        let installer = temp.path().join("setup.exe");
        std::fs::write(&installer, b"not a signed NVIDIA installer").unwrap();
        let package = temp.path().join("package");
        std::fs::create_dir(&package).unwrap();
        std::fs::write(package.join(SETUP_CFG), b"<setup/>").unwrap();
        std::fs::write(
            package.join(PROFILE_MARKER),
            profile_key(Preset::KeepAll, &[], &[], &[]),
        )
        .unwrap();

        let error = optimize(&installer, &package, Preset::KeepAll, &[], &[], &[]).unwrap_err();
        assert!(format!("{error:#}").contains("Authenticode"), "{error:#}");
    }

    #[test]
    #[cfg(windows)]
    fn verify_authenticode_rejects_unsigned_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"arbitrary unsigned bytes").unwrap();

        let error = verify_authenticode(file.path()).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("Authenticode"), "получено: {text}");
        assert!(
            text.contains(file.path().to_string_lossy().as_ref()),
            "получено: {text}"
        );
    }

    /// Отметка о профиле: пакет готов, только если профиль тот же.
    #[test]
    fn отметка_о_профиле_помнит_обработку() {
        let tmp = std::env::temp_dir().join("kv-test-profile");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join(SETUP_CFG),
            "<setup version=\"1.0\"><install/></setup>",
        )
        .unwrap();

        let key = profile_key(Preset::NvApp, &["NvTelemetry".to_string()], &[], &[]);
        assert!(!is_ready(&tmp, &key), "без отметки пакет не готов");

        remember_profile(&tmp, &key).unwrap();
        assert!(is_ready(&tmp, &key), "с отметкой пакет готов");
        assert!(
            !is_ready(&tmp, "другой профиль"),
            "другой профиль — другой пакет"
        );

        // Порядок в списке не важен: иначе перезапуск агента заставил бы
        // готовить пакет заново.
        let same = profile_key(Preset::NvApp, &["NvTelemetry".to_string()], &[], &[]);
        assert_eq!(key, same);
        assert_ne!(
            key,
            profile_key(
                Preset::NvApp,
                &["NvTelemetry".to_string()],
                &["installer-consent".to_string()],
                &[]
            ),
            "manifest-tweaks должны влиять на ключ обработки"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn удаление_сохраняет_файлы_для_установщика() {
        let tmp = std::env::temp_dir().join("kv-test-keep");
        let _ = std::fs::remove_dir_all(&tmp);
        let nvapp = tmp.join("NvApp");
        std::fs::create_dir_all(nvapp.join("Unified_EULA")).unwrap();
        std::fs::create_dir_all(nvapp.join("PrivacyPolicy")).unwrap();
        std::fs::create_dir_all(nvapp.join("payload")).unwrap();
        std::fs::write(nvapp.join("Unified_EULA/eula.html"), "eula").unwrap();
        std::fs::write(nvapp.join("PrivacyPolicy/privacy.htm"), "privacy").unwrap();
        std::fs::write(nvapp.join("FunctionalConsent_ru-RU.txt"), "consent").unwrap();
        std::fs::write(nvapp.join("payload/big.bin"), "payload").unwrap();

        remove_keeping(&nvapp, keep_entries("NvApp")).unwrap();

        assert!(nvapp.join("Unified_EULA/eula.html").is_file());
        assert!(nvapp.join("PrivacyPolicy/privacy.htm").is_file());
        assert!(nvapp.join("FunctionalConsent_ru-RU.txt").is_file());
        assert!(!nvapp.join("payload").exists(), "полезная нагрузка удалена");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn на_не_существующем_файле_даётся_понятная_ошибка() {
        let err = extract(Path::new("нет-такого-файла.exe"), Path::new("куда")).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("не удалось"), "получено: {text}");
        assert!(text.contains("нет-такого-файла.exe"), "получено: {text}");
    }

    #[test]
    fn уже_распакованный_пакет_не_трогаем() {
        let tmp = std::env::temp_dir().join("kv-test-already-extracted");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join(SETUP_CFG),
            "<setup version=\"1.0\"><install/></setup>",
        )
        .unwrap();

        let size =
            extract(Path::new("нет-такого-файла.exe"), &tmp).expect("повторно не распаковываем");
        assert!(size > 0, "размер считывается с диска");

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Мини-манифест с перечисленными компонентами.
    fn manifest(names: &[&str]) -> String {
        manifest_with_nv_app(names, &[])
    }

    /// Мини-манифест: часть компонентов помечена как обвязка NVIDIA App.
    fn manifest_with_nv_app(names: &[&str], nv_app: &[&str]) -> String {
        let body = names
            .iter()
            .map(|name| {
                if nv_app.contains(name) {
                    format!(
                        "<sub-package name=\"{name}\"><properties>\
                         <bool name=\"IsNvAppComponent\" value=\"true\"/>\
                         </properties></sub-package>"
                    )
                } else {
                    format!("<sub-package name=\"{name}\"/>")
                }
            })
            .collect::<Vec<_>>()
            .join("");
        format!("<setup version=\"617.42\"><install>{body}</install></setup>")
    }

    /// Пакет, обработанный прошлым профилем: оригинал и текущий манифест.
    fn stripped_package(name: &str, original: &[&str], current: &[&str]) -> PathBuf {
        stripped_package_with_nv_app(name, original, current, &[])
    }

    fn stripped_package_with_nv_app(
        name: &str,
        original: &[&str],
        current: &[&str],
        nv_app: &[&str],
    ) -> PathBuf {
        let tmp = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join(ORIGINAL_CFG),
            manifest_with_nv_app(original, nv_app),
        )
        .unwrap();
        std::fs::write(tmp.join(SETUP_CFG), manifest_with_nv_app(current, nv_app)).unwrap();
        tmp
    }

    #[test]
    fn мягкий_профиль_требует_восстановления() {
        let original = [
            "Display.Driver",
            "Display.NvApp",
            "NvTelemetry",
            "ShadowPlay",
        ];
        let nv_app = ["Display.NvApp", "NvTelemetry", "ShadowPlay"];
        let current = ["Display.Driver"];
        let tmp = stripped_package_with_nv_app("kv-test-restore", &original, &current, &nv_app);

        assert!(
            requires_restore(&tmp, Preset::KeepAll, &[], &[]).unwrap(),
            "KeepAll должен вернуть удалённое"
        );
        assert!(
            requires_restore(&tmp, Preset::PhysX, &[], &[]).unwrap(),
            "PhysX оставляет удалённые ранее компоненты — нужна пересборка"
        );
        assert!(
            !requires_restore(&tmp, Preset::NvApp, &[], &[]).unwrap(),
            "NvApp вырезает то же самое — хватит правки манифеста"
        );
        assert!(
            !requires_restore(
                &tmp,
                Preset::TelemetryOnly,
                &["Display.NvApp".to_string(), "ShadowPlay".to_string()],
                &[],
            )
            .unwrap(),
            "явно выбранные правки покрывают прошлое удаление"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn нетронутый_пакет_не_пересобирается() {
        let original = ["Display.Driver", "NvTelemetry"];
        let tmp = stripped_package("kv-test-restore-same", &original, &original);
        assert!(!requires_restore(&tmp, Preset::KeepAll, &[], &[]).unwrap());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn пакет_без_исходного_манифеста_пересобирается() {
        let tmp = std::env::temp_dir().join("kv-test-restore-no-original");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(SETUP_CFG), manifest(&["Display.Driver"])).unwrap();

        assert!(
            !requires_restore(&tmp, Preset::KeepAll, &[], &[]).unwrap(),
            "свежий пакет без отметки восстанавливать не нужно"
        );
        remember_profile(&tmp, "NvApp|").unwrap();
        assert!(
            requires_restore(&tmp, Preset::KeepAll, &[], &[]).unwrap(),
            "с отметкой, но без копии манифеста — надёжнее пересобрать"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Проверка на настоящем установщике NVIDIA.
    ///
    /// Файл скачивается заранее и лежит в кэше: без него проверять нечего.
    #[test]
    #[ignore = "нужен скачанный установщик NVIDIA"]
    fn установщик_nvidia_распаковывается() {
        let cache = kv_core::paths::cache_dir().expect("кэш");
        let installer = std::fs::read_dir(&cache)
            .expect("каталог кэша")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| path.extension().map(|ext| ext == "exe").unwrap_or(false))
            .expect("в кэше нет скачанного установщика");

        let dest = std::env::temp_dir().join("kv-test-extract");
        let _ = std::fs::remove_dir_all(&dest);

        let size = extract(&installer, &dest).expect("установщик должен распаковаться");
        assert!(size > 100 * 1024 * 1024, "распаковано слишком мало: {size}");
        assert!(
            dest.join(SETUP_CFG).is_file(),
            "в пакете должен быть манифест"
        );

        std::fs::remove_dir_all(&dest).ok();
    }
}
