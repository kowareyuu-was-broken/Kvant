//! Индекс версий драйверов.
//!
//! # Почему индекс свой
//!
//! Публичный каталог NVIDIA (`gfwsl.geforce.com/…/AjaxDriverService.php`),
//! которым пользуются сторонние менеджеры драйверов, больше не обновляется:
//! для актуальных видеокарт он возвращает пустой ответ, для старых — данные
//! 2021 года. Проверено на картах разных поколений.
//!
//! Но имя файла установщика на CDN NVIDIA устроено регулярно:
//!
//! ```text
//! https://us.download.nvidia.com/Windows/<версия>/
//!     <версия>-desktop-win10-win11-64bit-international-dch-whql.exe
//! ```
//!
//! Значит, существование версии проверяется одним HEAD-запросом. Примерно
//! 17 проверок в секунду — полный обход пространства версий занимает минуты,
//! а поиск одного нового релиза — доли секунды.
//!
//! Отсюда устройство:
//!
//! * [`VersionIndex::seed`] — встроенная история (`data/versions.json`),
//!   которую один раз сгенерировал `tools/scan-versions.mjs`;
//! * [`VersionIndex::discover`] — поиск новых релизов по фронту от самой
//!   свежей известной версии.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::urls::{DriverVersion, Installer, Target};

/// Встроенная история версий.
const SEED: &str = include_str!("../data/versions.json");

/// С какой ветки начинать поиск, если встроенный индекс по какой-то причине
/// не загрузился.
const EMPTY_SCAN_FLOOR: u16 = 555;

/// Файл встроенного индекса.
#[derive(Debug, Deserialize)]
struct Seed {
    #[allow(dead_code)]
    generated_by: String,
    /// `[[версия, размер_байт, есть_desktop, есть_notebook], …]`
    versions: Vec<(String, u64, bool, bool)>,
}

/// Известная версия драйвера.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownVersion {
    pub version: DriverVersion,
    /// Размер установщика в байтах.
    pub size_bytes: u64,
    pub desktop: bool,
    pub notebook: bool,
}

impl KnownVersion {
    pub fn supports(&self, target: Target) -> bool {
        match target {
            Target::Desktop => self.desktop,
            Target::Notebook => self.notebook,
        }
    }
}

/// Состояние поиска новых версий.
///
/// Курсор двигается только вперёд: версии выходят по возрастанию, поэтому
/// уже проверенное повторно проверять не нужно.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoveryCursor {
    /// Старшая часть последней проверенной версии.
    pub major: u16,
    /// Младшая часть последней проверенной версии.
    pub minor: u16,
    /// Сколько версий проверено за всё время — для статистики.
    pub probes: u64,
}

/// Результат поиска: найденные версии и признак полного прохода.
///
/// При сетевой ошибке курсор нельзя двигать: иначе временный сбой CDN
/// навсегда пропустит непроверенные версии.
#[derive(Debug, Default)]
pub struct DiscoveryOutcome {
    pub found: Vec<KnownVersion>,
    pub complete: bool,
}

/// Индекс известных версий драйвера.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VersionIndex {
    /// Версии по возрастанию.
    pub versions: BTreeMap<DriverVersion, KnownVersion>,
    /// Где остановился прошлый поиск.
    pub cursor: DiscoveryCursor,
}

impl Default for VersionIndex {
    fn default() -> Self {
        Self::seed()
    }
}

impl VersionIndex {
    /// Загружает встроенную историю версий.
    pub fn seed() -> Self {
        let Ok(seed) = serde_json::from_str::<Seed>(SEED) else {
            tracing::warn!("встроенный индекс версий не читается — работаем с пустым");
            return Self::default_empty();
        };

        let mut versions = BTreeMap::new();
        for (raw, size, desktop, notebook) in seed.versions {
            let Some(version) = DriverVersion::parse(&raw) else {
                continue;
            };
            versions.insert(
                version,
                KnownVersion {
                    version,
                    size_bytes: size,
                    desktop,
                    notebook,
                },
            );
        }

        Self {
            cursor: cursor_after(&versions),
            versions,
        }
    }

    fn default_empty() -> Self {
        Self {
            versions: BTreeMap::new(),
            cursor: DiscoveryCursor::default(),
        }
    }

    /// Читает индекс из файла; если файла нет — берёт встроенный.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::seed();
        };

        let mut index: Self = match serde_json::from_str(&text) {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!(error = %e, "сохранённый индекс повреждён, берём встроенный");
                Self::seed()
            }
        };

        // Новые версии из встроенной истории добавляем в сохранённый индекс:
        // он всегда новее файла на диске.
        for (_, known) in Self::seed().versions {
            index.versions.entry(known.version).or_insert(known);
        }
        index
    }

    /// Сохраняет индекс.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let text = serde_json::to_string(self).context("не удалось сериализовать индекс версий")?;
        std::fs::write(path, text)
            .with_context(|| format!("не удалось записать {}", path.display()))?;
        Ok(())
    }

    /// Самая свежая известная версия.
    pub fn latest(&self) -> Option<&KnownVersion> {
        self.versions.values().next_back()
    }

    /// Версии, отсортированные от новых к старым.
    pub fn sorted_desc(&self, target: Target) -> Vec<KnownVersion> {
        self.versions
            .values()
            .filter(|k| k.supports(target))
            .rev()
            .cloned()
            .collect()
    }

    /// Установщик для версии и архитектуры.
    pub fn installer(&self, version: DriverVersion, target: Target) -> Option<Installer> {
        self.versions
            .get(&version)
            .filter(|k| k.supports(target))
            .map(|_| Installer::new(version, target))
    }

    /// Ищет новые версии, начиная с текущего фронта.
    ///
    /// `budget` ограничивает число запросов: проверка обновлений не должна
    /// забивать канал связи. Возвращает найденные версии.
    pub async fn discover(
        self: &Arc<Self>,
        client: &reqwest::Client,
        budget: usize,
    ) -> Result<DiscoveryOutcome> {
        use futures_util::stream::{self, StreamExt};

        let candidates = self.candidates(budget);
        if candidates.is_empty() {
            return Ok(DiscoveryOutcome {
                found: Vec::new(),
                complete: true,
            });
        }

        tracing::info!(
            from = %self.cursor_label(),
            count = candidates.len(),
            "ищем новые версии драйвера"
        );

        let probe = |version: DriverVersion| {
            let client = client.clone();
            let existing = self.versions.get(&version).cloned();
            async move {
                // Известную версию перепроверять незачем: размер уже есть.
                if let Some(known) = existing {
                    return Ok(Some(known));
                }
                // Новая версия: проверяем оба варианта — для ноутбуков
                // набор файлов отличается от настольного.
                let desktop = probe_exists(&client, version, Target::Desktop).await?;
                let notebook = probe_exists(&client, version, Target::Notebook).await?;
                if !desktop.0 && !notebook.0 {
                    return Ok(None);
                }
                let size = desktop.1.or(notebook.1).unwrap_or(0);
                Ok(Some(KnownVersion {
                    version,
                    size_bytes: size,
                    desktop: desktop.0,
                    notebook: notebook.0,
                }))
            }
        };

        // `buffer_unordered` отдаёт результаты по мере готовности.
        let results: Vec<Result<Option<KnownVersion>>> = stream::iter(candidates)
            .map(probe)
            .buffer_unordered(16)
            .collect()
            .await;

        let mut outcome = DiscoveryOutcome {
            found: Vec::new(),
            complete: true,
        };
        for result in results {
            match result {
                Ok(Some(known)) => outcome.found.push(known),
                Ok(None) => {}
                Err(error) => {
                    outcome.complete = false;
                    tracing::debug!(error = %error, "проверка версии драйвера не удалась");
                }
            }
        }

        Ok(outcome)
    }

    /// Добавляет версии в индекс и двигает курсор.
    pub fn merge(&mut self, found: Vec<KnownVersion>) -> usize {
        let mut added = 0;
        for known in found {
            match self.versions.get(&known.version) {
                Some(old) if old.size_bytes >= known.size_bytes => {}
                _ => {
                    self.versions.insert(known.version, known);
                    added += 1;
                }
            }
        }
        added
    }

    /// Продвигает курсор до последней проверенной версии.
    pub fn advance_past(&mut self, version: DriverVersion) {
        self.cursor = DiscoveryCursor {
            major: version.major(),
            minor: version.minor(),
            probes: self.cursor.probes.saturating_add(1),
        };
    }

    /// Следующие версии для проверки.
    ///
    /// Версии выходят по возрастанию, поэтому проверяем окрестности фронта:
    /// следующие младшие части в текущей ветке и начало следующих веток.
    /// Так новая версия находится за десяток запросов вместо тысячи.
    pub fn candidates(&self, budget: usize) -> Vec<DriverVersion> {
        let Some(newest) = self.versions.keys().next_back().copied() else {
            // Индекс пуст — такого в норме не бывает (встроенная история всегда
            // есть), но и падать нельзя. Начинаем с ветки, где сосредоточены
            // актуальные релизы, и идём вперёд.
            let mut out = Vec::with_capacity(budget);
            'outer: for major in EMPTY_SCAN_FLOOR..u16::MAX {
                for minor in 0..100u16 {
                    if out.len() >= budget {
                        break 'outer;
                    }
                    out.push(DriverVersion::new(major, minor));
                }
            }
            return out;
        };

        // Уже проверенные версии повторно не трогаем. Фронт — максимум из
        // известной версии и курсора: иначе после проверки следующей ветки
        // курсор откатывался бы к последней сохранённой версии и цикл
        // застревал между двумя ветками.
        let cursor = DriverVersion::new(self.cursor.major, self.cursor.minor);
        let start = newest.max(cursor);
        let from = start.minor() + 1;
        let mut out = Vec::with_capacity(budget);

        // Текущая ветка: хвост вперёд.
        for minor in from..100 {
            if out.len() >= budget {
                return out;
            }
            out.push(DriverVersion::new(start.major(), minor));
        }

        // Следующие ветки: их релизы начинаются с малых младших частей.
        'outer: for delta in 1..=4u16 {
            let major = start.major() + delta;
            for minor in 0..100u16 {
                if out.len() >= budget {
                    break 'outer;
                }
                out.push(DriverVersion::new(major, minor));
            }
        }

        out
    }

    /// Человекочитаемое положение курсора — для журнала.
    pub fn cursor_label(&self) -> String {
        if self.cursor.probes == 0 {
            return "начало".to_string();
        }
        format!("{}.{}", self.cursor.major, self.cursor.minor)
    }
}

/// Курсор после последней версии в наборе.
fn cursor_after(versions: &BTreeMap<DriverVersion, KnownVersion>) -> DiscoveryCursor {
    match versions.keys().next_back() {
        Some(last) => DiscoveryCursor {
            major: last.major(),
            minor: last.minor(),
            probes: 1,
        },
        None => DiscoveryCursor::default(),
    }
}

/// Проверяет, есть ли установщик под нужную архитектуру.
///
/// Возвращает `(существует, размер_в_байтах)`. Отсутствие версии на CDN —
/// это нормальный `404`, а не ошибка.
async fn probe_exists(
    client: &reqwest::Client,
    version: DriverVersion,
    target: Target,
) -> Result<(bool, Option<u64>)> {
    let installer = Installer::new(version, target);
    let result = crate::urls::probe(client, installer)
        .await
        .with_context(|| format!("HEAD {version} {target:?}"))?;
    Ok((result.exists, result.size_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn встроенный_индекс_читается() {
        let index = VersionIndex::seed();
        assert!(
            !index.versions.is_empty(),
            "во встроенном индексе должны быть версии"
        );

        let latest = index.latest().expect("есть максимальная версия");
        assert!(
            latest.version.as_u32() > 50000,
            "максимальная версия должна быть современной"
        );
    }

    #[test]
    fn индекс_отсортирован_по_возрастанию() {
        let index = VersionIndex::seed();
        let list = index.sorted_desc(Target::Desktop);
        assert!(list.len() >= 5);

        for pair in list.windows(2) {
            assert!(
                pair[0].version > pair[1].version,
                "список должен идти от новых к старым"
            );
        }
    }

    #[test]
    fn курсор_не_возвращается_на_ветку_известной_версии() {
        let mut index = VersionIndex::seed();
        index.cursor = DiscoveryCursor {
            major: 622,
            minor: 38,
            probes: 2,
        };

        let candidates = index.candidates(5);

        assert_eq!(candidates[0], DriverVersion::new(622, 39));
        assert!(
            candidates
                .iter()
                .all(|version| *version > DriverVersion::new(622, 38)),
            "кандидаты не должны повторять уже проверенный фронт: {candidates:?}"
        );
    }

    #[test]
    fn встроенная_история_содержит_актуальный_фронт() {
        let index = VersionIndex::seed();
        assert!(
            index.latest().unwrap().version >= DriverVersion::new(621, 47),
            "встроенная база должна включать 621.47"
        );
    }

    #[test]
    fn конструктор_версии_не_переполняется() {
        let index = VersionIndex::seed();
        let newest = index.latest().unwrap().version;

        let cands = index.candidates(20);
        assert!(!cands.is_empty());
        assert!(
            cands.iter().all(|v| *v > newest),
            "кандидаты только новее известного"
        );
    }

    #[test]
    fn бюджет_ограничивает_число_запросов() {
        let index = VersionIndex::seed();
        assert!(index.candidates(10).len() <= 10);
        assert!(index.candidates(50).len() <= 50);
    }

    #[test]
    fn пустой_индекс_начинает_с_нуля() {
        let empty = VersionIndex::default_empty();
        assert!(empty.versions.is_empty());

        // Кандидаты всё равно предлагаются: иначе приложение никогда не
        // найдёт первый же релиз.
        let cands = empty.candidates(5);
        assert_eq!(cands.len(), 5);
        assert!(
            cands.iter().all(|v| v.major() >= 500),
            "начинаем с актуальных веток"
        );
        assert!(
            cands.windows(2).all(|w| w[0] != w[1]),
            "кандидаты не повторяются"
        );
    }

    #[tokio::test]
    #[ignore = "requires network access to the NVIDIA CDN"]
    async fn real_discovery_finds_621_47_from_a_stale_front() {
        let mut index = VersionIndex::seed();
        index.versions.remove(&DriverVersion::new(621, 47));
        index.cursor = DiscoveryCursor {
            major: 621,
            minor: 40,
            probes: 2,
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap();
        let outcome = Arc::new(index).discover(&client, 48).await.unwrap();

        assert!(
            outcome
                .found
                .iter()
                .any(|known| known.version == DriverVersion::new(621, 47)),
            "621.47 должна находиться с устаревшего фронта: {:?}",
            outcome.found
        );
    }

    #[test]
    fn встроенный_индекс_не_содержит_нулевых_размеров() {
        let index = VersionIndex::seed();
        assert!(
            index.versions.values().all(|k| k.size_bytes > 0),
            "в индексе не должно быть версий нулевого размера"
        );
    }

    #[test]
    fn слияние_не_понижает_известный_размер() {
        let mut index = VersionIndex::seed();
        let v = DriverVersion::new(999, 1);
        index.versions.insert(
            v,
            KnownVersion {
                version: v,
                size_bytes: 900_000_000,
                desktop: true,
                notebook: true,
            },
        );

        // Пришёл «худший» размер — игнорируем.
        index.merge(vec![KnownVersion {
            version: v,
            size_bytes: 1,
            desktop: true,
            notebook: true,
        }]);
        assert_eq!(index.versions[&v].size_bytes, 900_000_000);

        // Пришёл «лучший» — обновляем.
        index.merge(vec![KnownVersion {
            version: v,
            size_bytes: 950_000_000,
            desktop: true,
            notebook: true,
        }]);
        assert_eq!(index.versions[&v].size_bytes, 950_000_000);
    }

    #[test]
    fn сохранение_и_чтение_не_теряют_данные() {
        let index = VersionIndex::seed();
        let path = std::env::temp_dir().join("kv-version-index-test.json");

        index.save(&path).expect("сохраняем");
        let loaded = VersionIndex::load(&path);
        assert_eq!(loaded.versions.len(), index.versions.len());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn повреждённый_файл_не_ломает_загрузку() {
        let path = std::env::temp_dir().join("kv-version-index-broken.json");
        std::fs::write(&path, "не json").unwrap();

        let index = VersionIndex::load(&path);
        assert!(
            !index.versions.is_empty(),
            "должен подставиться встроенный индекс"
        );

        std::fs::remove_file(&path).ok();
    }
}
