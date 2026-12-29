//! Применение пресета к пакету драйвера.
//!
//! Тесты разделяются на два вида:
//!
//! * `пресет_применяется_к_настоящему_пакету` — единственный деструктивный
//!   тест, работает с настоящим распакованным драйвером и даёт опорные
//!   значения (сколько компонентов, сколько места освобождается);
//! * остальные — на маленьком синтетическом пакете, собираемом прямо в
//!   тесте. Они проверяют логику и не требуют гигабайтных копий.
//!
//! ```powershell
//! $env:KVIDIA_TEST_PACKAGE = "C:\путь\к\распакованному\пакету"
//! cargo test -p kv-driver --test apply_preset -- --nocapture --test-threads=1
//! ```

use std::path::{Path, PathBuf};

use kv_driver::install::{apply, preview};
use kv_driver::manifest::SetupConfig;
use kv_driver::preset::Preset;

/// Состав настоящего пакета 581.42, снятый разбором его `setup.cfg`.
const REAL_COMPONENTS: usize = 19;
/// Минимальная экономия, которую обязана давать сборка «без NVIDIA App».
const MIN_SAVED_BYTES: u64 = 500 * 1024 * 1024;

fn package_dir() -> Option<PathBuf> {
    let raw = std::env::var("KVIDIA_TEST_PACKAGE").ok()?;
    let dir = PathBuf::from(raw);
    dir.join("setup.cfg").is_file().then_some(dir)
}

// ---------------------------------------------------------------- синтетика

/// Маленький пакет, повторяющий структуру настоящего.
const FAKE_SETUP_CFG: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<setup title="${{ProductTitle}}" version="581.42" installerMin="2.1002.158.1139">
	<strings>
		<localized locale="0x0409">
			<string name="ProductTitle" value="NVIDIA Graphics Driver"/>
		</localized>
	</strings>
	<install>
		<sub-package name="Display.Driver">
			<dependencies>
				<package type="after" package="NvTelemetry"/>
			</dependencies>
		</sub-package>
		<sub-package name="Display.PhysX">
			<constraints>
				<property name="Display.Driver!Feature.Physx" level="silent"/>
			</constraints>
		</sub-package>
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
	<manifest>
		<file name="setup.exe" core="true"/>
	</manifest>
</setup>"#;

/// Собирает синтетический пакет и возвращает его корень.
fn fake_package(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kv-fake-{name}"));
    let _ = std::fs::remove_dir_all(&root);

    std::fs::create_dir_all(&root).expect("создаём корень");
    std::fs::write(root.join("setup.cfg"), FAKE_SETUP_CFG).expect("пишем setup.cfg");
    std::fs::write(root.join("setup.exe"), b"MZ fake installer").expect("пишем setup.exe");

    // Каталоги компонентов: имя папки повторяет таблицу соответствий.
    for dir in [
        "Display.Driver",
        "PhysX",
        "MSVCRT",
        "NvApp",
        "NvTelemetry",
        "ShadowPlay",
    ] {
        std::fs::create_dir_all(root.join(dir)).expect("создаём каталог компонента");
        std::fs::write(root.join(dir).join("payload.bin"), vec![7u8; 4096]).expect("пишем файл");
    }

    root
}

// ------------------------------------------------------- настоящий пакет

#[test]
fn пресет_применяется_к_настоящему_пакету() {
    let Some(original) = package_dir() else {
        eprintln!("KVIDIA_TEST_PACKAGE не задан — тест пропущен");
        return;
    };

    // Копия нужна, чтобы эталонный пакет остался нетронутым.
    let package = std::env::temp_dir().join("kv-driver-real-scratch");
    if !package.join("setup.cfg").is_file() {
        let _ = std::fs::remove_dir_all(&package);
        copy_tree(&original, &package);
    }

    let (config, remove, freed_preview) = preview(&package, Preset::NvApp).expect("смотрим пресет");
    assert_eq!(config.version, "581.42");
    assert_eq!(config.components.len(), REAL_COMPONENTS);
    assert!(
        freed_preview > MIN_SAVED_BYTES,
        "ожидалось освобождение больше 500 МБ"
    );

    let result = apply(&package, Preset::NvApp, &[], &[]).expect("применяем пресет");

    assert_eq!(result.modification.removed.len(), remove.len());
    assert!(
        result.saved_bytes > MIN_SAVED_BYTES,
        "освобождено {} МБ",
        result.saved_bytes / 1024 / 1024
    );
    assert!(result.remaining_components < REAL_COMPONENTS);

    // Каталоги действительно исчезли с диска.
    for dir_name in config.directories_to_remove(&remove) {
        assert!(
            !package.join(&dir_name).exists(),
            "каталог {dir_name} должен быть удалён"
        );
    }

    // Ядро на месте — иначе драйвер не установится.
    for keep in ["Display.Driver", "PhysX", "MSVCRT"] {
        assert!(
            package.join(keep).exists(),
            "каталог {keep} должен остаться"
        );
    }
    assert!(
        package.join("setup.exe").exists(),
        "установщик должен остаться"
    );

    // Манифест после правки остаётся разбираемым и согласованным.
    let after =
        SetupConfig::parse(&std::fs::read_to_string(package.join("setup.cfg")).unwrap()).unwrap();
    assert!(after.component("Display.Driver").is_some());
    assert!(after.component("NvTelemetry").is_none());
    assert!(after.component("ShadowPlay").is_none());

    let cfg_text = std::fs::read_to_string(package.join("setup.cfg")).unwrap();
    assert!(
        cfg_text.contains("ProductTitle"),
        "локализованные строки должны сохраниться"
    );
    assert!(
        !cfg_text.contains("package=\"NvTelemetry\""),
        "висячих ссылок быть не должно"
    );

    eprintln!(
        "удалено {} компонентов, освобождено {} МБ, осталось {} из {}",
        result.modification.removed.len(),
        result.saved_bytes / 1024 / 1024,
        result.remaining_components,
        REAL_COMPONENTS
    );
}

// ---------------------------------------------------------- синтетика

#[test]
fn keep_all_ничего_не_меняет() {
    let package = fake_package("keep-all");
    let before = kv_core::paths::dir_size(&package);
    let cfg_before = std::fs::read_to_string(package.join("setup.cfg")).unwrap();

    let result = apply(&package, Preset::KeepAll, &[], &[]).expect("применяем пустой пресет");

    assert!(result.modification.removed.is_empty());
    assert_eq!(result.saved_bytes, 0);
    assert_eq!(
        std::fs::read_to_string(package.join("setup.cfg")).unwrap(),
        cfg_before
    );
    assert_eq!(kv_core::paths::dir_size(&package), before);

    std::fs::remove_dir_all(&package).ok();
}

#[test]
fn пользовательские_правки_применяются() {
    let package = fake_package("custom");
    assert!(package.join("PhysX").exists());

    let result = apply(
        &package,
        Preset::KeepAll,
        &["Display.PhysX".to_string()],
        &[],
    )
    .expect("применяем пользовательский список");

    assert_eq!(
        result.modification.removed,
        vec!["Display.PhysX".to_string()]
    );
    assert!(!package.join("PhysX").exists(), "каталог PhysX удалён");
    assert!(package.join("Display.Driver").exists(), "ядро на месте");

    std::fs::remove_dir_all(&package).ok();
}

#[test]
fn попытка_удалить_ядро_отклоняется() {
    let package = fake_package("core");

    for core in ["Display.Driver", "MSVCRuntime2019"] {
        let err = apply(&package, Preset::KeepAll, &[core.to_string()], &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("системный компонент"),
            "получено для {core}: {err:#}"
        );
        assert!(
            package.join("Display.Driver").exists(),
            "ядро не должно пострадать"
        );
    }

    std::fs::remove_dir_all(&package).ok();
}

#[test]
fn неизвестное_имя_в_правках_молча_игнорируется() {
    let package = fake_package("unknown");
    let before = kv_core::paths::dir_size(&package);

    // Пользователь мог оставить в конфиге имя компонента от другой версии.
    let result = apply(
        &package,
        Preset::KeepAll,
        &["Display.Driver.HyperX".to_string()],
        &[],
    )
    .expect("неизвестное имя не должно ломать установку");

    assert!(result.modification.removed.is_empty());
    assert_eq!(kv_core::paths::dir_size(&package), before);

    std::fs::remove_dir_all(&package).ok();
}

#[test]
fn повторное_применение_ничего_не_ломает() {
    let package = fake_package("twice");

    apply(&package, Preset::NvApp, &[], &[]).expect("первый раз");
    let after_first = kv_core::paths::dir_size(&package);

    let second = apply(&package, Preset::NvApp, &[], &[]).expect("второй раз");
    assert!(
        second.modification.removed.is_empty(),
        "повторно удалять уже нечего"
    );
    assert_eq!(kv_core::paths::dir_size(&package), after_first);

    let cfg =
        SetupConfig::parse(&std::fs::read_to_string(package.join("setup.cfg")).unwrap()).unwrap();
    assert!(cfg.component("Display.Driver").is_some());

    std::fs::remove_dir_all(&package).ok();
}

#[test]
fn превью_показывает_то_же_что_применится() {
    let package = fake_package("preview");

    let (config, remove, freed) = preview(&package, Preset::NvApp).expect("превью");
    assert_eq!(
        remove,
        kv_driver::preset::components_for(Preset::NvApp, &config)
    );
    assert!(freed > 0, "превью должно считать освобождаемое место");

    std::fs::remove_dir_all(&package).ok();
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("создаём корень копии");
    for entry in std::fs::read_dir(from).expect("читаем эталонный пакет") {
        let entry = entry.expect("читаем запись");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("тип записи").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("копируем файл");
        }
    }
}
