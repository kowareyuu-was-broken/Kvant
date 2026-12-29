use super::*;
use anyhow::Context;
use serde::Serialize;

const MAX_PROFILES: usize = 4096;
const MAX_APPS_PER_PROFILE: usize = 256;
const MAX_SETTINGS_PER_PROFILE: usize = 4096;
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;

/// Версионированный снимок простых профилей драйвера.
///
/// Это не полная копия DRS: сюда входят только пользовательские профили с
/// простыми привязками exe и собственные DWORD-настройки. Двоичные, строковые
/// и QWORD-настройки, метаданные приложений и предопределённые профили сюда
/// не входят.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrsSnapshot {
    pub schema: String,
    pub version: u32,
    pub profiles: Vec<DrsProfileSnapshot>,
}

impl DrsSnapshot {
    pub const SCHEMA: &'static str = "kvidia-drs";
    pub const VERSION: u32 = 1;
    pub const MAX_JSON_BYTES: usize = MAX_JSON_BYTES;

    /// Разбирает и полностью проверяет JSON до открытия сессии драйвера.
    pub fn from_json(json: &[u8]) -> Result<Self> {
        if json.len() > MAX_JSON_BYTES {
            bail!("файл резервной копии слишком большой");
        }
        let snapshot: Self =
            serde_json::from_slice(json).context("не удалось разобрать резервную копию DRS")?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Сериализует уже проверенный снимок в читаемый JSON.
    pub fn to_json(&self) -> Result<String> {
        let mut bytes = serde_json::to_vec_pretty(self).context("не удалось записать JSON DRS")?;
        bytes.push(b'\n');
        String::from_utf8(bytes).context("JSON DRS не является UTF-8")
    }

    /// Проверяет схему, имена, привязки, идентификаторы и значения.
    pub fn validate(&self) -> Result<()> {
        if self.schema != Self::SCHEMA {
            bail!("неизвестная схема резервной копии DRS: {}", self.schema);
        }
        if self.version != Self::VERSION {
            bail!(
                "версия резервной копии DRS {} не поддерживается (ожидается {})",
                self.version,
                Self::VERSION
            );
        }
        if self.profiles.len() > MAX_PROFILES {
            bail!("в резервной копии слишком много профилей");
        }

        let mut profile_names = HashSet::new();
        for profile in &self.profiles {
            profile.validate()?;
            let key = profile.name.to_lowercase();
            if !profile_names.insert(key) {
                bail!("профиль «{}» повторяется в резервной копии", profile.name);
            }
        }
        Ok(())
    }
}

/// Один простый профиль в снимке.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrsProfileSnapshot {
    pub name: String,
    pub apps: Vec<String>,
    pub settings: Vec<DrsSettingSnapshot>,
}

impl DrsProfileSnapshot {
    fn validate(&self) -> Result<()> {
        if !valid_profile_name(&self.name) {
            bail!("некорректное имя профиля {:?}", self.name);
        }
        if self.apps.is_empty() {
            bail!("профиль «{}» не содержит привязок exe", self.name);
        }
        if self.apps.len() > MAX_APPS_PER_PROFILE {
            bail!("в профиле «{}» слишком много приложений", self.name);
        }
        if self.settings.len() > MAX_SETTINGS_PER_PROFILE {
            bail!("в профиле «{}» слишком много настроек", self.name);
        }

        let mut apps = HashSet::new();
        for app in &self.apps {
            if !valid_executable_name(app) {
                bail!("некорректное имя приложения {:?} в профиле «{}»", app, self.name);
            }
            if !apps.insert(app.to_lowercase()) {
                bail!("приложение «{app}» повторяется в профиле «{}»", self.name);
            }
        }

        let mut setting_ids = HashSet::new();
        for setting in &self.settings {
            setting.validate(&self.name)?;
            if !setting_ids.insert(setting.id) {
                bail!(
                    "настройка 0x{:08x} повторяется в профиле «{}»",
                    setting.id,
                    self.name
                );
            }
        }
        Ok(())
    }
}

/// Собственная DWORD-настройка профиля.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrsSettingSnapshot {
    pub id: u32,
    pub value: u32,
    /// `NVDRS_SETTING_LOCATION`; в снимке допустим только CURRENT_PROFILE.
    pub owner: u32,
}

impl DrsSettingSnapshot {
    fn validate(&self, profile: &str) -> Result<()> {
        if self.id == 0 {
            bail!("нулевой идентификатор настройки в профиле «{profile}»");
        }
        if self.owner != CURRENT_PROFILE_LOCATION {
            bail!(
                "настройка 0x{:08x} в профиле «{profile}» не принадлежит профилю",
                self.id
            );
        }
        if let Some(spec) = catalog().iter().find(|spec| spec.id == self.id) {
            let valid = if spec.options.is_empty() {
                self.value >= spec.min && self.value <= spec.max
            } else {
                spec.options.iter().any(|option| option.value == self.value)
            };
            if !valid {
                bail!(
                    "недопустимое значение {} для настройки «{}» в профиле «{profile}»",
                    self.value,
                    spec.key
                );
            }
        }
        Ok(())
    }
}

/// Итог восстановления, который агент отдаёт интерфейсу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreSummary {
    pub profiles: usize,
    pub settings: usize,
    pub created_profiles: usize,
    pub deleted_profiles: usize,
}

/// Текущее состояние профиля для чистого планирования без NVAPI.
#[derive(Debug, Clone)]
struct CurrentProfile {
    name: String,
    apps: Vec<String>,
    settings: Vec<SettingEntry>,
    predefined: bool,
    base: bool,
    simple: bool,
}

impl CurrentProfile {
    fn managed(&self) -> bool {
        !self.predefined && !self.base && self.simple
    }
}

#[derive(Debug)]
struct PlannedProfile {
    snapshot_index: usize,
    create: bool,
    apps_add: Vec<String>,
    apps_remove: Vec<String>,
    settings_set: Vec<DrsSettingSnapshot>,
    settings_reset: Vec<u32>,
}

#[derive(Debug)]
struct RestorePlan {
    delete: Vec<String>,
    upsert: Vec<PlannedProfile>,
}

fn plan_restore(snapshot: &DrsSnapshot, current: &[CurrentProfile]) -> Result<RestorePlan> {
    snapshot.validate()?;

    let mut current_by_name = HashMap::new();
    for (index, profile) in current.iter().enumerate() {
        let key = profile.name.to_lowercase();
        if current_by_name.insert(key, index).is_some() {
            bail!("профиль «{}» повторяется в драйвере", profile.name);
        }
    }

    let snapshot_names: HashSet<String> = snapshot
        .profiles
        .iter()
        .map(|profile| profile.name.to_lowercase())
        .collect();
    let mut delete: Vec<String> = current
        .iter()
        .filter(|profile| profile.managed())
        .filter(|profile| !snapshot_names.contains(&profile.name.to_lowercase()))
        .map(|profile| profile.name.clone())
        .collect();
    delete.sort_by_key(|name| name.to_lowercase());

    let mut upsert = Vec::with_capacity(snapshot.profiles.len());
    for (index, profile) in snapshot.profiles.iter().enumerate() {
        let existing = current_by_name.get(&profile.name.to_lowercase()).copied();
        if let Some(current_index) = existing {
            if !current[current_index].managed() {
                bail!(
                    "профиль «{}» предопределён, базовый или не поддерживается снимком",
                    profile.name
                );
            }
        }

        let current = existing.map(|current_index| &current[current_index]);
        let wanted_apps: HashSet<String> = profile
            .apps
            .iter()
            .map(|app| app.to_lowercase())
            .collect();
        let current_apps: HashSet<String> = current
            .into_iter()
            .flat_map(|profile| profile.apps.iter())
            .map(|app| app.to_lowercase())
            .collect();
        let apps_add = if existing.is_none() {
            // Первую привязку создаёт Drs::create вместе с профилем.
            profile.apps.iter().skip(1).cloned().collect()
        } else {
            profile
                .apps
                .iter()
                .filter(|app| !current_apps.contains(&app.to_lowercase()))
                .cloned()
                .collect()
        };
        let apps_remove = current
            .into_iter()
            .flat_map(|profile| profile.apps.iter())
            .filter(|app| !wanted_apps.contains(&app.to_lowercase()))
            .cloned()
            .collect();

        let current_settings: HashMap<u32, u32> = current
            .into_iter()
            .flat_map(|profile| profile.settings.iter())
            .map(|setting| (setting.id, setting.value))
            .collect();
        let wanted_settings: HashMap<u32, u32> = profile
            .settings
            .iter()
            .map(|setting| (setting.id, setting.value))
            .collect();
        let settings_set = profile
            .settings
            .iter()
            .filter(|setting| current_settings.get(&setting.id) != Some(&setting.value))
            .copied()
            .collect();
        let settings_reset = current_settings
            .keys()
            .filter(|id| !wanted_settings.contains_key(id))
            .copied()
            .collect();

        upsert.push(PlannedProfile {
            snapshot_index: index,
            create: existing.is_none(),
            apps_add,
            apps_remove,
            settings_set,
            settings_reset,
        });
    }

    Ok(RestorePlan { delete, upsert })
}

impl Drs {
    /// Снимает собственные DWORD-настройки простых пользовательских профилей.
    ///
    /// Собственные значения определяются через `settings()`/перечисление и
    /// `CURRENT_PROFILE_LOCATION`; значения по умолчанию никогда не добавляются.
    pub fn export_snapshot(&self) -> Result<DrsSnapshot> {
        let base = self.base()?;
        let mut profiles = Vec::new();

        for handle in self.profile_handles()? {
            let details = self.profile_details(handle)?;
            if details.is_predefined || handle == base {
                continue;
            }

            let Some(apps) = self.simple_apps(handle)? else {
                // Профиль с launcher, путями, командной строкой или флагами
                // нельзя честно восстановить через простой формат.
                continue;
            };
            if apps.is_empty() {
                continue;
            }

            let settings = self
                .setting_entries(handle)?
                .into_iter()
                .filter(|entry| entry.owner == CURRENT_PROFILE_LOCATION)
                .map(|entry| DrsSettingSnapshot {
                    id: entry.id,
                    value: entry.value,
                    owner: entry.owner,
                })
                .collect();
            let profile = DrsProfileSnapshot {
                name: details.name,
                apps,
                settings,
            };
            // Если простой профиль не проходит проверку, экспорт обрывается:
            // молча пропустить его означало бы опасное удаление при restore.
            profile.validate()?;
            profiles.push(profile);
        }

        profiles.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        let snapshot = DrsSnapshot {
            schema: DrsSnapshot::SCHEMA.to_string(),
            version: DrsSnapshot::VERSION,
            profiles,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Восстанавливает снимокDiff текущего состояния и снимка выполняется до
    /// первой записи. Любая ошибка до `save()` уничтожает несохранённую сессию.
    pub fn restore_snapshot(&self, snapshot: &DrsSnapshot) -> Result<RestoreSummary> {
        snapshot.validate()?;
        let base = self.base()?;
        let mut current = Vec::new();

        for handle in self.profile_handles()? {
            let details = self.profile_details(handle)?;
            let is_base = handle == base;
            let apps = if is_base {
                Vec::new()
            } else {
                self.application_names(handle)?
            };
            let simple = !details.is_predefined
                && !is_base
                && self.simple_apps(handle)?.is_some()
                && !apps.is_empty()
                && valid_profile_name(&details.name)
                && apps.iter().all(|app| valid_executable_name(app));
            let settings = if simple {
                self.setting_entries(handle)?
                    .into_iter()
                    .filter(|entry| entry.owner == CURRENT_PROFILE_LOCATION)
                    .collect()
            } else {
                Vec::new()
            };
            current.push(CurrentProfile {
                name: details.name,
                apps,
                settings,
                predefined: details.is_predefined,
                base: is_base,
                simple,
            });
        }

        let plan = plan_restore(snapshot, &current)?;

        // Драйвер должен подтвердить тип каждого идентификатора до mutations.
        let setting_ids: HashSet<u32> = snapshot
            .profiles
            .iter()
            .flat_map(|profile| profile.settings.iter().map(|setting| setting.id))
            .collect();
        if !setting_ids.is_empty() {
            let available: HashSet<u32> = self.available_setting_ids()?.into_iter().collect();
            for id in setting_ids {
                if !available.contains(&id) || self.default_u32(id).is_none() {
                    bail!("настройка 0x{id:08x} недоступна или не является DWORD");
                }
            }
        }

        // Привязки exe должны быть свободны либо принадлежать профилю, который
        // будет удалён этим же restore. Проверяем это до первого изменения.
        let deleting: HashSet<String> = plan
            .delete
            .iter()
            .map(|name| name.to_lowercase())
            .collect();
        let mut app_owners = HashMap::new();
        for profile in &current {
            for app in &profile.apps {
                let key = app.to_lowercase();
                if let Some(previous) = app_owners.insert(key, profile.name.to_lowercase()) {
                    if previous != profile.name.to_lowercase() {
                        bail!("приложение «{app}» привязано к нескольким профилям");
                    }
                }
            }
        }
        for profile in &snapshot.profiles {
            for app in &profile.apps {
                if let Some(owner) = app_owners.get(&app.to_lowercase()) {
                    if owner != &profile.name.to_lowercase() && !deleting.contains(owner) {
                        bail!(
                            "приложение «{app}» уже привязано к профилю «{owner}», который не удаляется"
                        );
                    }
                }
            }
        }

        // Сначала освобождаем имена и привязки. Все проверки уже завершены.
        for name in &plan.delete {
            let profile = self
                .find(name)?
                .ok_or_else(|| anyhow!("профиль «{name}» исчез до восстановления"))?;
            self.delete(profile)?;
        }

        let mut created_profiles = 0usize;
        for planned in plan.upsert {
            let saved = &snapshot.profiles[planned.snapshot_index];
            let profile = if planned.create {
                created_profiles += 1;
                let first = saved
                    .apps
                    .first()
                    .ok_or_else(|| anyhow!("профиль «{}» без приложений", saved.name))?;
                self.create(&saved.name, first)?
            } else {
                self.find(&saved.name)?
                    .ok_or_else(|| anyhow!("профиль «{}» исчез до восстановления", saved.name))?
            };

            for app in &planned.apps_remove {
                self.delete_app(profile, app)?;
            }
            for app in &planned.apps_add {
                self.add_app(profile, app, &saved.name)?;
            }
            for setting in &planned.settings_set {
                self.set_u32(profile, setting.id, setting.value)?;
            }
            for id in &planned.settings_reset {
                self.reset_u32(profile, *id)?;
            }
        }

        // Единственное сохранение: до этой строки все изменения жили в сессии.
        self.save()?;
        Ok(RestoreSummary {
            profiles: snapshot.profiles.len(),
            settings: snapshot
                .profiles
                .iter()
                .map(|profile| profile.settings.len())
                .sum(),
            created_profiles,
            deleted_profiles: plan.delete.len(),
        })
    }
}

fn valid_profile_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name == name.trim()
        && name.encode_utf16().count() <= STRING_MAX - 1
        && !name.chars().any(char::is_control)
}

fn valid_executable_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name == name.trim()
        && name != "."
        && name != ".."
        && name.encode_utf16().count() <= STRING_MAX - 1
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> DrsSnapshot {
        DrsSnapshot {
            schema: DrsSnapshot::SCHEMA.to_string(),
            version: DrsSnapshot::VERSION,
            profiles: vec![
                DrsProfileSnapshot {
                    name: "Zero is explicit".to_string(),
                    apps: vec!["zero.exe".to_string()],
                    settings: vec![DrsSettingSnapshot {
                        id: settings::PREFERRED_PSTATE,
                        value: 0,
                        owner: CURRENT_PROFILE_LOCATION,
                    }],
                },
                DrsProfileSnapshot {
                    name: "Unset stays unset".to_string(),
                    apps: vec!["unset.exe".to_string()],
                    settings: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn snapshot_roundtrip_preserves_unset_versus_zero() {
        let original = sample_snapshot();
        let json = original.to_json().unwrap();
        let restored = DrsSnapshot::from_json(json.as_bytes()).unwrap();

        assert_eq!(restored, original);
        assert_eq!(restored.profiles[0].settings[0].value, 0);
        assert!(restored.profiles[1].settings.is_empty());
    }

    #[test]
    fn malformed_and_future_snapshots_are_rejected() {
        assert!(DrsSnapshot::from_json(b"{not json").is_err());

        let mut future = sample_snapshot();
        future.version = DrsSnapshot::VERSION + 1;
        assert!(DrsSnapshot::from_json(future.to_json().unwrap().as_bytes()).is_err());

        let mut wrong_schema = sample_snapshot();
        wrong_schema.schema = "other-program".to_string();
        assert!(DrsSnapshot::from_json(wrong_schema.to_json().unwrap().as_bytes()).is_err());
    }

    #[test]
    fn restore_plan_never_deletes_predefined_or_base_profiles() {
        let snapshot = DrsSnapshot {
            schema: DrsSnapshot::SCHEMA.to_string(),
            version: DrsSnapshot::VERSION,
            profiles: vec![DrsProfileSnapshot {
                name: "Keep".to_string(),
                apps: vec!["keep.exe".to_string()],
                settings: Vec::new(),
            }],
        };
        let current = vec![
            CurrentProfile {
                name: "Keep".to_string(),
                apps: vec!["keep.exe".to_string()],
                settings: Vec::new(),
                predefined: false,
                base: false,
                simple: true,
            },
            CurrentProfile {
                name: "Obsolete custom profile".to_string(),
                apps: vec!["old.exe".to_string()],
                settings: Vec::new(),
                predefined: false,
                base: false,
                simple: true,
            },
            CurrentProfile {
                name: "Predefined game".to_string(),
                apps: vec!["predefined.exe".to_string()],
                settings: Vec::new(),
                predefined: true,
                base: false,
                simple: true,
            },
            CurrentProfile {
                name: "Base profile".to_string(),
                apps: Vec::new(),
                settings: Vec::new(),
                predefined: false,
                base: true,
                simple: false,
            },
            CurrentProfile {
                name: "Complex custom profile".to_string(),
                apps: vec!["complex.exe".to_string()],
                settings: Vec::new(),
                predefined: false,
                base: false,
                simple: false,
            },
        ];

        let plan = plan_restore(&snapshot, &current).unwrap();
        assert_eq!(plan.delete, vec!["Obsolete custom profile".to_string()]);
    }

    #[test]
    fn restore_plan_diffs_values_apps_and_absent_own_settings() {
        let snapshot = DrsSnapshot {
            schema: DrsSnapshot::SCHEMA.to_string(),
            version: DrsSnapshot::VERSION,
            profiles: vec![DrsProfileSnapshot {
                name: "Keep".to_string(),
                apps: vec!["keep.exe".to_string(), "new.exe".to_string()],
                settings: vec![
                    DrsSettingSnapshot {
                        id: settings::VSYNCMODE,
                        value: settings::vsync::OFF,
                        owner: CURRENT_PROFILE_LOCATION,
                    },
                    DrsSettingSnapshot {
                        id: settings::PREFERRED_PSTATE,
                        value: 0,
                        owner: CURRENT_PROFILE_LOCATION,
                    },
                ],
            }],
        };
        let current = vec![CurrentProfile {
            name: "Keep".to_string(),
            apps: vec!["keep.exe".to_string(), "old.exe".to_string()],
            settings: vec![
                SettingEntry {
                    id: settings::VSYNCMODE,
                    value: settings::vsync::ON,
                    owner: CURRENT_PROFILE_LOCATION,
                },
                SettingEntry {
                    id: settings::PRERENDERLIMIT,
                    value: 3,
                    owner: CURRENT_PROFILE_LOCATION,
                },
            ],
            predefined: false,
            base: false,
            simple: true,
        }];

        let plan = plan_restore(&snapshot, &current).unwrap();
        assert!(plan.delete.is_empty());
        assert_eq!(plan.upsert.len(), 1);
        let planned = &plan.upsert[0];
        assert!(!planned.create);
        assert_eq!(planned.apps_add, vec!["new.exe".to_string()]);
        assert_eq!(planned.apps_remove, vec!["old.exe".to_string()]);
        assert_eq!(planned.settings_set.len(), 2);
        assert_eq!(planned.settings_reset, vec![settings::PRERENDERLIMIT]);
    }

    #[test]
    #[ignore = "requires a real NVIDIA driver; mutates only a temporary profile"]
    fn real_nvapi_export_uses_a_temporary_profile() -> anyhow::Result<()> {
        let drs = Drs::open()?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let name = format!("Kvant DRS test {}-{nonce}", std::process::id());
        let exe = format!("kvant-drs-test-{}-{nonce}.exe", std::process::id());
        let profile = drs.create(&name, &exe)?;

        struct Cleanup<'a> {
            drs: &'a Drs,
            profile: Profile,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = self.drs.delete(self.profile);
                let _ = self.drs.save();
            }
        }
        let _cleanup = Cleanup { drs: &drs, profile };

        drs.set_u32(profile, settings::VSYNCMODE, settings::vsync::OFF)?;
        let snapshot = drs.export_snapshot()?;
        let exported = snapshot
            .profiles
            .iter()
            .find(|profile| profile.name == name)
            .expect("temporary profile is exported");

        assert_eq!(exported.apps, vec![exe]);
        assert!(exported.settings.iter().any(|setting| {
            setting.id == settings::VSYNCMODE
                && setting.value == settings::vsync::OFF
                && setting.owner == CURRENT_PROFILE_LOCATION
        }));
        assert!(!exported
            .settings
            .iter()
            .any(|setting| setting.id == settings::PREFERRED_PSTATE));
        Ok(())
    }
}
