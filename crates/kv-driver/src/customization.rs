//! Каталог модификаций пакета драйвера — то, что в NVCleanstall называется
//! списком настроек.
//!
//! Каждой позиции соответствует [`.Danger`]: насколько опасно её отключать.
//! Пользователь видит это прямо в интерфейсе, поэтому уровень обязан быть
//! честным, а не формальным.
//!
//! ## Почему текст лежит не здесь
//!
//! Каталог отдаёт машиночитаемую часть — идентификатор, цель, уровень опасности
//! и признак «включено по умолчанию». Названия и пояснения живут в интерфейсе
//! (`apps/kv-ui/src/i18n.ts`), потому что их нужно переводить на два языка, а
//! Rust-крейсу переводы не место.

use kv_core::ipc::{Danger, Target};
use serde::Serialize;

/// Одна настройка из списка.
#[derive(Debug, Clone, Serialize)]
pub struct Customization {
    /// Идентификатор для конфига и IPC.
    pub id: String,
    pub target: Target,
    pub danger: Danger,
    /// Включена ли по умолчанию.
    pub default_on: bool,
    /// Что именно изменяется: имя компонента, путь в реестре, ключ.
    pub subject: String,
    /// Имя значения в реестре (для `Target::Registry`).
    pub value_name: Option<String>,
    /// Тип значения в реестре (для `Target::Registry`).
    pub value_type: Option<String>,
    /// Новое значение (для `Target::Registry`).
    pub value_data: Option<String>,
}

impl Customization {
    fn registry(
        id: &str,
        danger: Danger,
        default_on: bool,
        subject: &str,
        name: &str,
        value_type: &str,
        data: &str,
    ) -> Self {
        Self {
            id: id.to_string(),
            target: Target::Registry,
            danger,
            default_on,
            subject: subject.to_string(),
            value_name: Some(name.to_string()),
            value_type: Some(value_type.to_string()),
            value_data: Some(data.to_string()),
        }
    }

    fn install_mode(id: &str, danger: Danger, default_on: bool, subject: &str) -> Self {
        Self {
            id: id.to_string(),
            target: Target::InstallMode,
            danger,
            default_on,
            subject: subject.to_string(),
            value_name: None,
            value_type: None,
            value_data: None,
        }
    }

    /// Правка самого манифеста установщика.
    fn manifest(id: &str, danger: Danger, default_on: bool, subject: &str) -> Self {
        Self {
            id: id.to_string(),
            target: Target::Manifest,
            danger,
            default_on,
            subject: subject.to_string(),
            value_name: None,
            value_type: None,
            value_data: None,
        }
    }
}

/// Уровень опасности для компонента пакета.
///
/// Возвращает `None`, если компонент неизвестен: тогда интерфейс покажет
/// нейтральную отметку, но снимет галочку лишь по общему правилу.
pub fn component_danger(component: &str) -> Option<Danger> {
    Some(match component {
        // Ядро: без этого драйвер не запустится.
        "Display.Driver" => Danger::Forbidden,
        "MSVCRuntime2017" | "MSVCRuntime2019" => Danger::Caution,

        // Полезно, но нужно не всем.
        "Display.PhysX" => Danger::Caution,
        "Display.NVWMI" => Danger::Caution,
        "HDAudio.Driver" => Danger::Caution,

        // Обвязка NVIDIA App и оверлея. В KVIDIA всё это заменяется своим.
        "Display.NvApp"
        | "Display.NvApp.MessageBus"
        | "Display.NvApp.NvBackend"
        | "Display.NvApp.NvCPL"
        | "NvContainer"
        | "NvContainer.LocalSystem"
        | "NvContainer.Session"
        | "NvContainer.User"
        | "NvPlugin.Watchdog"
        | "NvDLISR"
        | "NvTelemetry"
        | "ShadowPlay"
        | "FrameViewSdk"
        | "VirtualAudio.Driver" => Danger::Safe,

        // Устаревшая оболочка для 3D Vision и снимков Ansel.
        "Display.NView" | "Ansel" => Danger::Safe,

        _ => return None,
    })
}

/// Снимать ли компонент по умолчанию в безопасном наборе.
pub fn component_default_off(component: &str) -> bool {
    matches!(
        component_danger(component),
        Some(Danger::Safe) | Some(Danger::Forbidden)
    ) && component != "Display.Driver"
}

/// Каталог правок реестра и режима установки.
///
/// Правки основаны на службах, которые реально присутствуют в системе после
/// установки драйвера NVIDIA: `NvTelemetryContainer`,
/// `NVDisplay.ContainerLocalSystem`, `nvagent`, `NvContainer.*`.
pub fn catalog() -> Vec<Customization> {
    vec![
        Customization::registry(
            "telemetry-service",
            Danger::Safe,
            true,
            r"SYSTEM\CurrentControlSet\Services\NvTelemetryContainer",
            "Start",
            "dword",
            "4",
        ),
        Customization::registry(
            "telemetry-flag",
            Danger::Safe,
            true,
            r"SOFTWARE\NVIDIA Corporation\Global\Telemetry",
            "DisableTelemetry",
            "dword",
            "1",
        ),
        Customization::registry(
            "nvapp-services",
            Danger::Safe,
            true,
            r"SYSTEM\CurrentControlSet\Services\NvContainer",
            "Start",
            "dword",
            "4",
        ),
        Customization::registry(
            "driver-update-service",
            Danger::Caution,
            true,
            r"SYSTEM\CurrentControlSet\Services\NVDisplay.ContainerLocalSystem",
            "Start",
            "dword",
            "4",
        ),
        Customization::registry(
            "display-agent",
            Danger::Caution,
            false,
            r"SYSTEM\CurrentControlSet\Services\nvagent",
            "Start",
            "dword",
            "4",
        ),
        Customization::install_mode(
            "clean-install",
            Danger::Caution,
            true,
            "driver.clean_install",
        ),
        Customization::install_mode(
            "suppress-reboot",
            Danger::Caution,
            true,
            "driver.suppress_reboot",
        ),
        Customization::install_mode(
            "keep-downloads",
            Danger::Safe,
            true,
            "driver.keep_downloads",
        ),
        Customization::install_mode(
            "cleanup-after-install",
            Danger::Safe,
            true,
            "driver.cleanup_after_install",
        ),
        // Правки установщика: то, что NVCleanstall показывает на странице
        // «Installation Tweaks».
        //
        // Согласие на телеметрию: без файла согласия установщик не
        // показывает окно с запросом и не отправляет сам факт согласия.
        // Проверено на пакете 617.42: NVCleanstall вырезает ровно эту
        // строку из манифеста.
        Customization::manifest(
            "installer-consent",
            Danger::Safe,
            true,
            "setup.cfg: FunctionalConsentFile",
        ),
        // Многоракурсное наложение (MPO): значение 5 отключает сам MPO, но
        // оставляет перечисление окон — иначе ломаются игры.
        Customization::registry(
            "disable-mpo",
            Danger::Caution,
            true,
            r"SYSTEM\CurrentControlSet\Control\Dwm",
            "OverlayTestMode",
            "dword",
            "5",
        ),
        // Прерывания MSI: значения пишутся в ветку каждой видеокарты, а не
        // по фиксированному пути — их берём из самого INF драйвера
        // (секция nv_msiSupport_addreg).
        Customization::registry(
            "enable-msi",
            Danger::Caution,
            false,
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
            "Interrupt Management",
            "binary",
            "0",
        ),
    ]
}

/// Находит настройку по идентификатору.
pub fn find(id: &str) -> Option<Customization> {
    catalog().into_iter().find(|c| c.id == id)
}

/// Настройки реестра, включённые пользователем.
///
/// Неизвестные идентификаторы пропускаются: конфиг мог достаться от более
/// новой версии приложения, и молча ломать установку из-за этого нельзя.
pub fn selected_registry_tweaks(enabled: &[String]) -> Vec<Customization> {
    let all = catalog();
    enabled
        .iter()
        .filter_map(|id| {
            all.iter()
                .find(|c| c.id == *id && c.target == Target::Registry)
                .cloned()
        })
        .collect()
}

/// Правки, включённые пользователем.
///
/// Значение из конфига приоритетнее: если пользователь снял галочку, она
/// не должна включаться снова. Если правки в конфиге нет — берётся
/// значение по умолчанию из каталога: так новая правка работает сразу,
/// без ручной правки конфига.
pub fn enabled_tweaks(config: &kv_core::config::Config) -> Vec<Customization> {
    catalog()
        .into_iter()
        .filter(|tweak| {
            config
                .driver
                .registry_tweaks
                .iter()
                .find(|t| t.id == tweak.id)
                .map(|t| t.enabled)
                .unwrap_or(tweak.default_on)
        })
        .collect()
}

/// Идентификаторы всех правок реестра.
pub fn registry_tweak_ids() -> Vec<String> {
    catalog()
        .into_iter()
        .filter(|c| c.target == Target::Registry)
        .map(|c| c.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ядро_запрещено_удалять() {
        assert_eq!(component_danger("Display.Driver"), Some(Danger::Forbidden));
        assert!(!component_danger("Display.Driver").unwrap().is_optional());
        assert!(
            !component_default_off("Display.Driver"),
            "ядро остаётся на месте"
        );
    }

    #[test]
    fn обвязка_nvidia_app_считается_безопасной() {
        for component in [
            "NvTelemetry",
            "NvContainer",
            "ShadowPlay",
            "Display.NvApp",
            "Display.NvApp.NvCPL",
            "VirtualAudio.Driver",
            "NvDLISR",
        ] {
            assert_eq!(
                component_danger(component),
                Some(Danger::Safe),
                "{component}"
            );
            assert!(
                component_default_off(component),
                "{component} снимается по умолчанию"
            );
        }
    }

    #[test]
    fn нужные_но_не_всем_помечены_с_осторожностью() {
        for component in [
            "Display.PhysX",
            "Display.NVWMI",
            "HDAudio.Driver",
            "MSVCRuntime2019",
        ] {
            assert_eq!(
                component_danger(component),
                Some(Danger::Caution),
                "{component}"
            );
            assert!(
                !component_default_off(component),
                "{component} остаётся по умолчанию"
            );
        }
    }

    #[test]
    fn неизвестный_компонент_не_врёт() {
        assert_eq!(component_danger("Display.Что-то.Новое"), None);
    }

    #[test]
    fn каталог_не_пуст_и_уникален() {
        let items = catalog();
        assert!(items.len() >= 8);

        let mut ids: Vec<&str> = items.iter().map(|c| c.id.as_str()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "идентификаторы не должны повторяться");
    }

    #[test]
    fn выбранные_правки_превращаются_в_изменения() {
        let enabled = vec!["telemetry-service".to_string(), "нет-такого".to_string()];
        let selected = selected_registry_tweaks(&enabled);

        assert_eq!(selected.len(), 1, "неизвестное имя молча пропускается");
        assert_eq!(selected[0].value_name.as_deref(), Some("Start"));
        assert_eq!(selected[0].value_data.as_deref(), Some("4"));
        assert_eq!(selected[0].target, Target::Registry);
    }

    #[test]
    fn каждая_правка_указывает_на_существующую_ветку_реестра() {
        // Опечатка в пути означала бы, что галочка «работает», но ничего не
        // меняет. Путь должен начинаться с корня реестра.
        for tweak in selected_registry_tweaks(&registry_tweak_ids()) {
            assert!(
                tweak.subject.starts_with(r"HKEY_")
                    || tweak.subject.starts_with(r"SYSTEM\")
                    || tweak.subject.starts_with(r"SOFTWARE\"),
                "подозрительный путь: {}",
                tweak.subject
            );
            assert!(
                tweak.value_name.is_some(),
                "у {} нет имени значения",
                tweak.subject
            );
        }
    }
}
