use std::collections::HashSet;

use anyhow::{bail, Result};
use kv_core::ipc::NvidiaPreset;

use super::{catalog, setting_id, Drs, Profile};

pub(super) struct PresetChange {
    id: u32,
    value: u32,
}

impl Drs {
    /// Применяет пресет к загруженной сессии и сохраняет его один раз.
    ///
    /// До первой записи проверяются все идентификаторы и значения. Если
    /// драйвер не поддерживает хотя бы одну настройку, сессия остаётся
    /// неизменной; ошибка `save()` также не оставляет сохранённых правок.
    pub fn apply_preset(&self, profile: Profile, preset: NvidiaPreset) -> Result<()> {
        let changes = preset_changes(preset);
        let available: HashSet<u32> = self.available_setting_ids()?.into_iter().collect();
        validate_changes(&changes, |id| {
            available.contains(&id) && self.default_u32(id).is_some()
        })?;
        for change in &changes {
            self.set_u32(profile, change.id, change.value)?;
        }
        self.save()
    }
}

fn preset_changes(preset: NvidiaPreset) -> Vec<PresetChange> {
    match preset {
        NvidiaPreset::DlssQuality => vec![
            change("dlss_forced_quality_level", 2),
            change("dlss_override_dlss_modes_to_be_dlaa", 0),
            change("dlss_override_performance_to_be_ultra_performance", 0),
        ],
        NvidiaPreset::DlssPerformance => vec![
            change("dlss_forced_quality_level", 0),
            change("dlss_override_dlss_modes_to_be_dlaa", 0),
            change("dlss_override_performance_to_be_ultra_performance", 0),
        ],
        NvidiaPreset::GsyncOn => vec![change("gsync_global_feature", 1)],
        NvidiaPreset::GsyncOff => vec![change("gsync_global_feature", 0)],
        NvidiaPreset::RtxHdrOn => vec![change("rtx_hdr_allow", 1), change("rtx_hdr_enable", 1)],
        NvidiaPreset::RtxHdrOff => vec![change("rtx_hdr_enable", 0)],
    }
}

fn change(key: &'static str, value: u32) -> PresetChange {
    PresetChange {
        id: setting_id(key)
            .unwrap_or_else(|| panic!("пресет ссылается на неизвестную настройку {key}")),
        value,
    }
}

fn validate_changes(
    changes: &[PresetChange],
    mut is_available: impl FnMut(u32) -> bool,
) -> Result<()> {
    for change in changes {
        let spec = catalog()
            .iter()
            .find(|spec| spec.id == change.id)
            .ok_or_else(|| {
                anyhow::anyhow!("настройка 0x{:08x} отсутствует в каталоге", change.id)
            })?;
        if !is_available(change.id) {
            bail!("драйвер не поддерживает настройку «{}»", spec.name);
        }
        let valid = if spec.options.is_empty() {
            (spec.min..=spec.max).contains(&change.value)
        } else {
            spec.options
                .iter()
                .any(|option| option.value == change.value)
        };
        if !valid {
            bail!(
                "значение {} недопустимо для настройки «{}»",
                change.value,
                spec.name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlss_пресеты_сбрасывают_конфликтующие_override() {
        let quality = preset_changes(NvidiaPreset::DlssQuality);
        assert_eq!(
            quality
                .iter()
                .map(|change| (change.id, change.value))
                .collect::<Vec<_>>(),
            vec![(279951208, 2), (283385332, 0), (279951212, 0),]
        );
        let performance = preset_changes(NvidiaPreset::DlssPerformance);
        assert_eq!(performance[0].value, 0);
        assert_eq!(performance.len(), 3);
    }

    #[test]
    fn gsync_меняет_только_global_feature() {
        assert_eq!(
            preset_changes(NvidiaPreset::GsyncOn)
                .iter()
                .map(|change| (change.id, change.value))
                .collect::<Vec<_>>(),
            vec![(278196567, 1)]
        );
        assert_eq!(
            preset_changes(NvidiaPreset::GsyncOff)
                .iter()
                .map(|change| (change.id, change.value))
                .collect::<Vec<_>>(),
            vec![(278196567, 0)]
        );
    }

    #[test]
    fn rtx_hdr_on_включает_разрешение_и_обработку() {
        assert_eq!(
            preset_changes(NvidiaPreset::RtxHdrOn)
                .iter()
                .map(|change| (change.id, change.value))
                .collect::<Vec<_>>(),
            vec![(276275482, 1), (14502139, 1)]
        );
        assert_eq!(
            preset_changes(NvidiaPreset::RtxHdrOff)
                .iter()
                .map(|change| (change.id, change.value))
                .collect::<Vec<_>>(),
            vec![(14502139, 0)]
        );
    }

    #[test]
    fn недоступная_настройка_отклоняется_до_записи() {
        let changes = preset_changes(NvidiaPreset::DlssQuality);
        let available: HashSet<u32> = changes.iter().skip(1).map(|change| change.id).collect();
        let result = validate_changes(&changes, |id| available.contains(&id));
        assert!(result.is_err());
    }

    #[test]
    fn значение_вне_каталога_отклоняется() {
        let mut changes = preset_changes(NvidiaPreset::GsyncOn);
        let available: HashSet<u32> = changes.iter().map(|change| change.id).collect();
        changes[0].value = 7;
        assert!(validate_changes(&changes, |id| available.contains(&id)).is_err());
    }

    #[test]
    fn корректный_план_проходит_проверку() {
        let changes = preset_changes(NvidiaPreset::RtxHdrOn);
        let available: HashSet<u32> = changes.iter().map(|change| change.id).collect();
        assert!(validate_changes(&changes, |id| available.contains(&id)).is_ok());
        for change in changes {
            assert!(catalog().iter().any(|spec| spec.id == change.id));
        }
    }

    #[test]
    #[ignore = "requires a real NVIDIA driver; mutates only a temporary profile"]
    fn real_nvapi_applies_presets_to_a_temporary_profile() -> anyhow::Result<()> {
        let drs = Drs::open()?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let name = format!("Kvant preset test {}-{nonce}", std::process::id());
        let exe = format!("kvant-preset-test-{}-{nonce}.exe", std::process::id());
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

        let available: HashSet<u32> = drs.available_setting_ids()?.into_iter().collect();
        let mut applied = 0usize;
        for (preset, expected) in [
            (
                NvidiaPreset::DlssQuality,
                vec![(279951208, 2), (283385332, 0), (279951212, 0)],
            ),
            (
                NvidiaPreset::DlssPerformance,
                vec![(279951208, 0), (283385332, 0), (279951212, 0)],
            ),
            (NvidiaPreset::GsyncOn, vec![(278196567, 1)]),
            (NvidiaPreset::GsyncOff, vec![(278196567, 0)]),
            (NvidiaPreset::RtxHdrOn, vec![(276275482, 1), (14502139, 1)]),
            (NvidiaPreset::RtxHdrOff, vec![(14502139, 0)]),
        ] {
            let supported = preset_changes(preset).iter().all(|change| {
                available.contains(&change.id) && drs.default_u32(change.id).is_some()
            });
            if !supported {
                let before: Vec<_> = preset_changes(preset)
                    .iter()
                    .map(|change| drs.get_u32(profile, change.id))
                    .collect();
                assert!(drs.apply_preset(profile, preset).is_err());
                let after: Vec<_> = preset_changes(preset)
                    .iter()
                    .map(|change| drs.get_u32(profile, change.id))
                    .collect();
                assert_eq!(
                    after, before,
                    "неподдерживаемый пресет не должен менять профиль"
                );
                continue;
            }
            drs.apply_preset(profile, preset)?;
            applied += 1;
            for (id, value) in expected {
                assert_eq!(drs.get_u32(profile, id), Some(value));
            }
        }
        assert!(applied > 0, "ни один пресет не поддержан драйвером");
        Ok(())
    }
}
