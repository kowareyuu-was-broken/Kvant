//! Пресеты модификации пакета драйвера.
//!
//! В отличие от NVCleanstall, где список «что вырезать» задан вручную и
//! устаревает с каждой версией драйвера, здесь основной источник — сам
//! `setup.cfg`: NVIDIA сама помечает свои компоненты флагом
//! `IsNvAppComponent`. Пресеты задают только политику, а состав определяется
//! по месту.

use std::collections::HashSet;

use serde::Serialize;

use crate::manifest::SetupConfig;

/// Что можно вырезать из пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    /// Всё, что NVIDIA сама относит к своему приложению: телеметрия,
    /// контейнеры обновлений, оверлей, NVIDIA App.
    NvApp,
    /// Только телеметрия — минимальное вмешательство.
    TelemetryOnly,
    /// Оверлей записи (ShadowPlay) и связанные компоненты.
    ShadowPlay,
    /// Оболочка nView и 3D Vision.
    NView,
    /// PhysX.
    PhysX,
    /// Аудиодрайвер HDMI.
    HdAudio,
    /// Интерфейс WMI для сторонних утилит (HWINFO, Afterburner через WMI).
    NvWmi,
    /// Ничего не вырезать.
    KeepAll,
}

impl Preset {
    pub const ALL: [Preset; 8] = [
        Preset::NvApp,
        Preset::TelemetryOnly,
        Preset::ShadowPlay,
        Preset::NView,
        Preset::PhysX,
        Preset::HdAudio,
        Preset::NvWmi,
        Preset::KeepAll,
    ];

    /// Идентификатор для конфига и IPC.
    pub fn id(self) -> &'static str {
        match self {
            Preset::NvApp => "nv-app",
            Preset::TelemetryOnly => "telemetry-only",
            Preset::ShadowPlay => "shadowplay",
            Preset::NView => "nview",
            Preset::PhysX => "physx",
            Preset::HdAudio => "hd-audio",
            Preset::NvWmi => "nvwmi",
            Preset::KeepAll => "keep-all",
        }
    }

    /// Человекочитаемое название для UI.
    pub fn title(self) -> &'static str {
        match self {
            Preset::NvApp => "Без NVIDIA App",
            Preset::TelemetryOnly => "Только телеметрия",
            Preset::ShadowPlay => "Без оверлея записи",
            Preset::NView => "Без nView",
            Preset::PhysX => "Без PhysX",
            Preset::HdAudio => "Без HDMI-аудио",
            Preset::NvWmi => "Без NvWMI",
            Preset::KeepAll => "Ничего не удалять",
        }
    }

    /// Пояснение для UI: что именно исчезнет.
    pub fn description(self) -> &'static str {
        match self {
            Preset::NvApp => {
                "Вырезает телеметрию, контейнеры автообновлений, оверлей записи и само приложение NVIDIA App. \
                 Драйвер, CUDA и игры работают как обычно."
            }
            Preset::TelemetryOnly => {
                "Остаётся только удаление телеметрии. NVIDIA App и оверлей продолжат устанавливаться."
            }
            Preset::ShadowPlay => {
                "Убирает ShadowPlay и FrameView SDK. Запись экрана средствами драйвера работать не будет — \
                 используйте KVIDIA."
            }
            Preset::NView => "Убирает оболочку nView и поддержку 3D Vision.",
            Preset::PhysX => {
                "Убирает PhysX. Играм, которым он нужен, потребуется отдельная установка PhysX."
            }
            Preset::HdAudio => "Убирает аудиодрайвер NVIDIA для HDMI. Звук через HDMI работать не будет.",
            Preset::NvWmi => {
                "Убирает интерфейс WMI. Часть сторонних утилит (HWINFO, LibreHardwareMonitor) перестанет \
                 видеть карту."
            }
            Preset::KeepAll => "Устанавливать все компоненты как есть.",
        }
    }

    /// Разбирает идентификатор из конфига.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    /// Пресет не удаляет ничего сам по себе — состав вычисляется по `setup.cfg`.
    pub fn is_noop(self) -> bool {
        self == Preset::KeepAll
    }
}

/// Разворачивает пресет в список имён компонентов для конкретного пакета.
///
/// `cfg` нужен, потому что состав определяется по фактическому содержимому
/// `setup.cfg`, а не по захардкоженному списку.
pub fn components_for(preset: Preset, cfg: &SetupConfig) -> HashSet<String> {
    if preset.is_noop() {
        return HashSet::new();
    }

    let mut out = HashSet::new();
    // Добавляет в набор только те имена, что реально есть в пакете: состав
    // драйверов от версии к версии меняется.
    fn add(out: &mut HashSet<String>, cfg: &SetupConfig, names: &[&str]) {
        for name in names {
            if cfg.component(name).is_some() {
                out.insert((*name).to_string());
            }
        }
    }

    match preset {
        Preset::KeepAll => {}
        Preset::NvApp => {
            // Всё, что NVIDIA сама считает своей обвязкой.
            for c in cfg.nv_app_components() {
                out.insert(c.name.clone());
            }
            // Само приложение NVIDIA App помечено `disposition="default"`,
            // но не флагом `IsNvAppComponent`, поэтому добавляется явно:
            // это крупнейший по размеру блок пакета.
            add(&mut out, cfg, &["Display.NvApp"]);
        }
        Preset::TelemetryOnly => add(&mut out, cfg, &["NvTelemetry", "NvPlugin.Watchdog"]),
        Preset::ShadowPlay => add(
            &mut out,
            cfg,
            &["ShadowPlay", "FrameViewSdk", "VirtualAudio.Driver"],
        ),
        Preset::NView => add(&mut out, cfg, &["Display.NView", "Ansel"]),
        Preset::PhysX => add(&mut out, cfg, &["Display.PhysX"]),
        Preset::HdAudio => add(&mut out, cfg, &["HDAudio.Driver"]),
        Preset::NvWmi => add(&mut out, cfg, &["Display.NVWMI"]),
    }

    out
}

/// Идентификаторы правок реестра, включённых по умолчанию.
///
/// Конкретные пути и значения лежат в [`crate::customization`] — здесь только
/// то, что нужно для настроек по умолчанию.
pub fn default_tweak_ids() -> Vec<String> {
    crate::customization::catalog()
        .into_iter()
        .filter(|c| c.target == kv_core::ipc::Target::Registry && c.default_on)
        .map(|c| c.id)
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_from(names: &[(&str, bool)]) -> SetupConfig {
        let xml = format!(
            "<setup version=\"581.42\">\n<install>\n{}</install>\n</setup>",
            names
                .iter()
                .map(|(name, nvapp)| {
                    let flag = if *nvapp {
                        "<properties><bool name=\"IsNvAppComponent\" value=\"true\"/></properties>"
                    } else {
                        ""
                    };
                    format!("<sub-package name=\"{name}\">{flag}</sub-package>")
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
        SetupConfig::parse(&xml).unwrap()
    }

    /// Состав реального пакета 581.42, снятый разбором `setup.cfg`.
    fn real_package() -> SetupConfig {
        cfg_from(&[
            ("Display.Driver", false),
            ("Display.NvApp", false),
            ("Display.NvApp.MessageBus", true),
            ("Display.NvApp.NvBackend", true),
            ("Display.NvApp.NvCPL", true),
            ("Display.NVWMI", false),
            ("Display.PhysX", false),
            ("FrameViewSdk", true),
            ("MSVCRuntime2017", false),
            ("MSVCRuntime2019", false),
            ("NvContainer", true),
            ("NvContainer.LocalSystem", true),
            ("NvContainer.Session", true),
            ("NvContainer.User", true),
            ("NvDLISR", true),
            ("NvPlugin.Watchdog", true),
            ("NvTelemetry", true),
            ("ShadowPlay", true),
            ("VirtualAudio.Driver", true),
        ])
    }

    #[test]
    fn пресет_nv_app_берёт_компоненты_из_самого_пакета() {
        let cfg = real_package();
        let set = components_for(Preset::NvApp, &cfg);

        // Ядро не должно попасть под нож.
        assert!(!set.contains("Display.Driver"));
        assert!(!set.contains("MSVCRuntime2017"));

        // А вот что должно.
        for name in [
            "NvTelemetry",
            "NvContainer",
            "ShadowPlay",
            "FrameViewSdk",
            "Display.NvApp.NvCPL",
            "VirtualAudio.Driver",
            "NvDLISR",
            "NvPlugin.Watchdog",
        ] {
            assert!(set.contains(name), "{name} должен вырезаться");
        }
    }

    #[test]
    fn новый_компонент_nvidia_подхватится_автоматически() {
        // Если NVIDIA добавит новый компонент с флагом IsNvAppComponent,
        // он попадёт в набор без изменения кода.
        let cfg = cfg_from(&[("Display.Driver", false), ("НовыйКомпонентNvApp", true)]);
        let set = components_for(Preset::NvApp, &cfg);
        assert!(set.contains("НовыйКомпонентNvApp"));
    }

    #[test]
    fn отсутствующие_компоненты_молча_пропускаются() {
        let cfg = cfg_from(&[("Display.Driver", false)]);
        let set = components_for(Preset::NvApp, &cfg);
        assert!(
            set.is_empty(),
            "старая версия пакета без NVIDIA App — не падаем"
        );
    }

    #[test]
    fn keep_all_пустой() {
        let cfg = real_package();
        assert!(components_for(Preset::KeepAll, &cfg).is_empty());
    }

    #[test]
    fn только_телеметрия_не_трогает_остальное() {
        let cfg = real_package();
        let set = components_for(Preset::TelemetryOnly, &cfg);
        assert!(set.contains("NvTelemetry"));
        assert!(!set.contains("ShadowPlay"));
        assert!(!set.contains("Display.NvApp.NvCPL"));
    }

    #[test]
    fn идентификаторы_и_названия_согласованы() {
        for preset in Preset::ALL {
            assert_eq!(
                Preset::from_id(preset.id()),
                Some(preset),
                "id для {}",
                preset.title()
            );
            assert!(!preset.title().is_empty());
            assert!(!preset.description().is_empty());
        }
        assert_eq!(Preset::from_id("нет такого"), None);
    }

    #[test]
    fn правки_реестра_имеют_осмысленные_имена() {
        let ids = crate::customization::registry_tweak_ids();
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|id| !id.is_empty()));
        // Имена должны быть пригодны для конфига: без пробелов и в kebab-case.
        for id in &ids {
            assert!(
                id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "плохой id: {id}"
            );
        }
    }
}
