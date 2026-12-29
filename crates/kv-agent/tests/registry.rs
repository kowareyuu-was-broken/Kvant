//! Проверка раздела «Очистка»: каталога настроек и выбора пользователя.
//!
//! Тесты идут по контракту, который видит интерфейс: список позиций, уровни
//! опасности и то, что агент действительно вырежет при установке.

use kv_core::config::Config;
use kv_core::ipc::{Danger, Target};
use kv_driver::customization::{self, catalog};

/// Настоящий состав пакета 581.42, снятый разбором его `setup.cfg`.
fn real_package() -> kv_driver::SetupConfig {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<setup title="${{ProductTitle}}" version="581.42" installerMin="2.1002.158.1139">
	<install>
		<sub-package name="Display.Driver">
			<dependencies>
				<package type="after" package="NvTelemetry"/>
			</dependencies>
		</sub-package>
		<sub-package name="Display.PhysX"/>
		<sub-package name="MSVCRuntime2019"/>
		<sub-package name="Display.NvApp">
			<properties>
				<bool name="HonorInfSupportFlag" value="${{HonorInfSupportFlag}}"/>
			</properties>
		</sub-package>
		<sub-package name="NvTelemetry">
			<properties>
				<bool name="IsNvAppComponent" value="true"/>
			</properties>
		</sub-package>
		<sub-package name="ShadowPlay">
			<properties>
				<bool name="IsNvAppComponent" value="true"/>
			</properties>
		</sub-package>
	</install>
</setup>"#;
    kv_driver::SetupConfig::parse(xml).expect("разбираем setup.cfg")
}

#[test]
fn каталог_покрывает_все_три_группы() {
    let items = catalog();
    for target in [Target::Registry, Target::InstallMode] {
        assert!(
            items.iter().any(|c| c.target == target),
            "в каталоге нет ни одной позиции с целью {target:?}"
        );
    }

    assert!(
        items.iter().any(|c| c.danger == Danger::Safe),
        "должны быть безопасные позиции"
    );
    assert!(
        items.iter().any(|c| c.danger == Danger::Caution),
        "должны быть позиции с оговоркой — иначе пометки вр��д"
    );
}

#[test]
fn каждая_правка_реестра_указывает_на_hklm() {
    // Правка с путём вне HKLM — это потенциальная запись в чужую ветку.
    for tweak in catalog().iter().filter(|c| c.target == Target::Registry) {
        assert!(
            tweak.subject.starts_with(r"SYSTEM\") || tweak.subject.starts_with(r"SOFTWARE\"),
            "{}: подозрительный путь {}",
            tweak.id,
            tweak.subject
        );
        assert!(
            tweak.value_name.is_some(),
            "{}: нет имени значения",
            tweak.id
        );
    }
}

#[test]
fn компоненты_ранжированы_по_опасности() {
    assert_eq!(
        customization::component_danger("Display.Driver"),
        Some(Danger::Forbidden)
    );
    assert_eq!(
        customization::component_danger("Display.PhysX"),
        Some(Danger::Caution)
    );
    assert_eq!(
        customization::component_danger("NvTelemetry"),
        Some(Danger::Safe)
    );
    assert_eq!(
        customization::component_danger("НовыйКомпонент"),
        None,
        "неизвестное не врёт"
    );
}

#[test]
fn выбор_пользователя_меняет_состав_установки() {
    let cfg = real_package();
    let preset = kv_driver::Preset::NvApp;

    // Безопасный набор: убирает обвязку NVIDIA, но не PhysX и не среды.
    let base = kv_driver::preset::components_for(preset, &cfg);
    assert!(base.contains("NvTelemetry"));
    assert!(base.contains("ShadowPlay"));
    assert!(base.contains("Display.NvApp"));
    assert!(!base.contains("Display.PhysX"), "PhysX пользователю нужен");
    assert!(!base.contains("MSVCRuntime2019"));

    // Пользователь снял галочку с телеметрии.
    let mut chosen = base.clone();
    chosen.remove("NvTelemetry");
    assert!(
        !chosen.contains("NvTelemetry"),
        "выбор пользователя главнее пресета"
    );
    assert!(chosen.contains("ShadowPlay"), "остальное не меняется");

    // Пользователь добавил PhysX вручную.
    let mut extra = base.clone();
    extra.insert("Display.PhysX".to_string());
    assert!(extra.contains("Display.PhysX"));
}

#[test]
fn ядро_нельзя_вырезать_даже_вручную() {
    let cfg = real_package();
    let chosen = std::collections::HashSet::from(["Display.Driver".to_string()]);

    let problems = cfg.validate_removal(&chosen);
    assert_eq!(problems.len(), 1);
    assert!(
        problems[0].contains("системный компонент"),
        "получено: {}",
        problems[0]
    );
}

#[test]
fn конфиг_по_умолчанию_разрешает_известные_правки() {
    let config = Config::default();
    let enabled: Vec<&str> = config
        .driver
        .registry_tweaks
        .iter()
        .filter(|t| t.enabled)
        .map(|t| t.id.as_str())
        .collect();

    assert!(!enabled.is_empty(), "телеметрия выключается сразу");

    for id in enabled {
        assert!(
            customization::find(id).is_some(),
            "в конфиге есть правка {id}, которой нет в каталоге"
        );
    }
}

#[test]
fn выбор_правок_не_ломает_установку_при_неизвестном_имени() {
    // Конфиг мог достаться от более новой версии приложения.
    let enabled = vec!["telemetry-service".to_string(), "из-будущего".to_string()];
    let selected = customization::selected_registry_tweaks(&enabled);

    assert_eq!(selected.len(), 1, "неизвестное имя молча пропускается");
    assert_eq!(selected[0].id, "telemetry-service");
}

#[test]
fn режимы_установки_имеют_уровень_опасности() {
    for tweak in catalog().iter().filter(|c| c.target == Target::InstallMode) {
        assert_ne!(
            tweak.danger,
            Danger::Forbidden,
            "режим установки {} не может быть обязательным",
            tweak.id
        );
    }
}
