//! Проверка движка на настоящем пакете драйвера.
//!
//! Тест пропускает себя, если распакованный пакет не найден. Чтобы прогнать
//! его, положите распакованный установщик в каталог, указанный переменной
//! окружения `KVIDIA_TEST_PACKAGE`:
//!
//! ```powershell
//! $env:KVIDIA_TEST_PACKAGE = "C:\путь\к\распакованному\пакету"
//! cargo test -p kv-driver --test real_package -- --nocapture
//! ```
//!
//! В каталоге должен лежать `setup.cfg` из пакета NVIDIA 581.42.

use std::collections::HashSet;

use kv_driver::manifest::{remove_components, SetupConfig};
use kv_driver::preset::{components_for, Preset};

/// Ожидаемый состав компонентов NVIDIA App в пакете 581.42.
///
/// Снят разбором настоящего `setup.cfg`: NVIDIA помечает этими флагами всё,
/// что относится к её собственному приложению.
const NV_APP_COMPONENTS: &[&str] = &[
    "Display.NvApp.MessageBus",
    "Display.NvApp.NvBackend",
    "Display.NvApp.NvCPL",
    "FrameViewSdk",
    "NvContainer",
    "NvContainer.LocalSystem",
    "NvContainer.Session",
    "NvContainer.User",
    "NvDLISR",
    "NvPlugin.Watchdog",
    "NvTelemetry",
    "ShadowPlay",
    "VirtualAudio.Driver",
];

fn package_dir() -> Option<std::path::PathBuf> {
    let raw = std::env::var("KVIDIA_TEST_PACKAGE").ok()?;
    let dir = std::path::PathBuf::from(raw);
    dir.join("setup.cfg").is_file().then_some(dir)
}

#[test]
fn состав_пакета_соответствует_ожиданиям() {
    let Some(dir) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    let xml = std::fs::read_to_string(dir.join("setup.cfg")).expect("читаем setup.cfg");
    let cfg = SetupConfig::parse(&xml).expect("разбираем setup.cfg");

    assert!(
        !cfg.components.is_empty(),
        "в пакете должны быть компоненты"
    );
    assert!(
        cfg.component("Display.Driver").is_some(),
        "ядро драйвера на месте"
    );

    let mut found: Vec<&str> = cfg
        .nv_app_components()
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    found.sort();

    // Состав компонентов NVIDIA App меняется от версии к версии, но новых
    // имён не появляется: всё, что относится к приложению NVIDIA, давно
    // перечислено здесь.
    for name in found.iter() {
        assert!(
            NV_APP_COMPONENTS.contains(name),
            "неожиданный компонент NVIDIA App: {name}"
        );
    }
    assert!(
        !found.is_empty(),
        "компоненты NVIDIA App должны распознаваться"
    );

    eprintln!("версия: {}", cfg.version);
    eprintln!("установщик: {}", cfg.installer_min);
    eprintln!("компонентов всего: {}", cfg.components.len());
    eprintln!("из них NVIDIA App: {}", found.len());
}

#[test]
fn пресет_выбирает_только_существующие_папки() {
    let Some(dir) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    let xml = std::fs::read_to_string(dir.join("setup.cfg")).expect("читаем setup.cfg");
    let cfg = SetupConfig::parse(&xml).expect("разбираем setup.cfg");
    let remove = components_for(Preset::NvApp, &cfg);

    assert!(!remove.is_empty());
    assert!(
        cfg.validate_removal(&remove).is_empty(),
        "профиль не должен быть противоречивым"
    );

    let dirs = cfg.directories_to_remove(&remove);
    for dir_name in &dirs {
        let path = dir.join(dir_name);
        assert!(
            path.exists(),
            "каталог {dir_name} есть в пакете, но не найден на диске"
        );
    }

    // Считаем, сколько освободится.
    let mut freed = 0u64;
    for dir_name in &dirs {
        freed += kv_core::paths::dir_size(&dir.join(dir_name));
    }
    eprintln!("удаляются каталоги: {}", dirs.join(", "));
    eprintln!("освободится: {} МБ", freed / 1024 / 1024);

    assert!(
        freed > 100 * 1024 * 1024,
        "ожидалось существенное освобождение места"
    );
}

#[test]
fn правка_setup_cfg_оставляет_файл_пригодным() {
    let Some(dir) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    let original = std::fs::read_to_string(dir.join("setup.cfg")).expect("читаем setup.cfg");
    let cfg = SetupConfig::parse(&original).expect("разбираем setup.cfg");
    let remove = components_for(Preset::NvApp, &cfg);

    let (edited, modif) = remove_components(&original, &remove).expect("правим setup.cfg");

    assert_eq!(
        modif.removed.len(),
        remove.len(),
        "все запрошенные компоненты вырезаны"
    );
    assert!(modif.kept.is_empty());
    assert!(edited.len() < original.len(), "файл должен уменьшиться");

    // Главная проверка: результат обязан снова разбираться, а состав
    // компонентов — измениться ровно на запрошенный набор.
    let reparsed = SetupConfig::parse(&edited).expect("изменённый setup.cfg должен разбираться");

    let survivors: HashSet<&str> = reparsed
        .components
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    let expected_survivors: HashSet<&str> = cfg
        .components
        .iter()
        .map(|c| c.name.as_str())
        .filter(|name| !remove.contains(*name))
        .collect();

    assert_eq!(
        survivors, expected_survivors,
        "остался ровно тот состав, который не трогали"
    );
    assert!(
        reparsed.component("Display.Driver").is_some(),
        "ядро драйвера на месте"
    );
    assert!(
        reparsed.component("Display.PhysX").is_some(),
        "PhysX на месте"
    );
    assert!(
        reparsed.component("MSVCRuntime2019").is_some(),
        "среды выполнения на месте"
    );

    for removed in &remove {
        assert!(
            reparsed.component(removed).is_none(),
            "{removed} должен исчезнуть"
        );
    }

    // Висячих ссылок на удалённые компоненты быть не должно.
    for removed in &modif.removed {
        assert!(
            !edited.contains(&format!("package=\"{removed}\"")),
            "осталась ссылка на удалённый {removed}"
        );
    }

    // Локализованные строки и формы не должны пострадать.
    for marker in [
        "<localized locale=\"0x0409\">",
        "<manifest>",
        "ProductTitle",
        "NvAppUpgradeMessage",
    ] {
        assert!(edited.contains(marker), "фрагмент {marker:?} потерян");
    }

    eprintln!("было {} байт, стало {} байт", original.len(), edited.len());
    eprintln!("удалено компонентов: {}", modif.removed.join(", "));
}

#[test]
fn повторная_правка_идемпотентна() {
    let Some(dir) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    let original = std::fs::read_to_string(dir.join("setup.cfg")).expect("читаем setup.cfg");
    let cfg = SetupConfig::parse(&original).expect("разбираем setup.cfg");
    let remove: HashSet<String> = components_for(Preset::NvApp, &cfg);

    let (once, _) = remove_components(&original, &remove).unwrap();
    let (twice, modif2) = remove_components(&once, &remove).unwrap();

    assert_eq!(once, twice, "повторная правка не должна ничего менять");
    assert!(modif2.removed.is_empty(), "второй раз удалять уже нечего");
}

#[test]
fn каталог_physx_не_трогается_при_стандартном_профиле() {
    let Some(dir) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    let original = std::fs::read_to_string(dir.join("setup.cfg")).expect("читаем setup.cfg");
    let cfg = SetupConfig::parse(&original).expect("разбираем setup.cfg");
    let remove = components_for(Preset::NvApp, &cfg);

    // PhysX нужен играм, а не только CUDA. Профиль «без NVIDIA App» его
    // не трогает — отдельный пресет для этого есть.
    assert!(!remove.contains("Display.PhysX"));
    assert!(dir.join("PhysX").exists());
}
