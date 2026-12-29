//! Проверка чтения профилей драйвера. Ничего не меняет и не сохраняет.

use kv_nvapi::drs::{settings, Drs};

fn main() -> anyhow::Result<()> {
    let drs = Drs::open()?;
    println!("сессия открыта");

    let names = drs.names();
    println!("профилей: {}", names.len());
    for name in names.iter().take(15) {
        println!("  {name}");
    }

    let base = drs.base()?;
    if let Some((name, apps)) = drs.info(base) {
        println!("базовый профиль: «{name}», приложений {apps}");
    }
    let own = drs.settings(base);
    println!("настроек в базовом профиле: {}", own.len());
    for entry in own.iter().take(10) {
        println!(
            "  id 0x{:08x} = 0x{:08x} ({})",
            entry.id, entry.value, entry.owner
        );
    }

    for (label, id) in [
        ("ANSEL", 0x1075_d972),
        ("вертикальная синхронизация", settings::VSYNCMODE),
        ("режим питания", settings::PREFERRED_PSTATE),
        ("предзагрузка кадров", settings::PRERENDERLIMIT),
    ] {
        match drs.try_get_u32(base, id) {
            Ok(Some(value)) => println!("  {label}: 0x{value:08x} ({value})"),
            Ok(None) => println!("  {label}: нет в профиле"),
            Err(problem) => println!("  {label}: ошибка — {problem}"),
        }
    }

    if std::env::args().any(|arg| arg == "--write") {
        let name = format!("Kvant Probe {}", std::process::id());
        println!("временный профиль «{name}»");
        let drs = Drs::open()?;
        let profile = drs.create(&name, "kvant-probe.exe")?;
        println!("  создан, приложения: {:?}", drs.apps(profile));
        drs.set_u32(profile, settings::VSYNCMODE, settings::vsync::OFF)?;
        println!(
            "  VSync записан: {:?}",
            drs.get_u32(profile, settings::VSYNCMODE)
        );
        drs.reset_u32(profile, settings::VSYNCMODE)?;
        println!(
            "  VSync сброшен: {:?}",
            drs.get_u32(profile, settings::VSYNCMODE)
        );
        println!(
            "  поиск по exe: {:?}",
            drs.find_app("kvant-probe.exe")?.is_some()
        );
        drs.delete(profile)?;
        drs.save()?;
        println!("  профиль удалён и сохранён");
    }

    for (label, id) in [
        ("вертикальная синхронизация", settings::VSYNCMODE),
        ("разрывы", settings::VSYNC_TEAR_CONTROL),
        ("питание", settings::PREFERRED_PSTATE),
        ("кадры заранее", settings::PRERENDERLIMIT),
        ("лимит FPS", settings::FRL_FPS),
        ("MFAA", settings::MFAA),
        ("кэш шейдеров", settings::SHADER_CACHE),
    ] {
        println!("  {label}: {:?}", drs.get_u32(drs.base()?, id));
    }

    println!(
        "настроек в базовом профиле через перечисление: {}",
        drs.settings(drs.base()?).len()
    );
    let catalog: std::collections::HashSet<u32> =
        kv_nvapi::drs::catalog().iter().map(|s| s.id).collect();
    let available = drs.available_setting_ids()?;
    let missing: Vec<u32> = available
        .iter()
        .copied()
        .filter(|id| !catalog.contains(id))
        .collect();
    println!(
        "доступно драйверу {}, в каталоге {}, без описания {}",
        available.len(),
        catalog.len(),
        missing.len()
    );
    println!("  без описания: {missing:?}");
    for id in &missing {
        println!(
            "    0x{id:08X} default={:?} name={:?}",
            drs.default_u32(*id),
            drs.setting_name(*id)
        );
    }

    for name in ["Cyberpunk 2077", "Counter-Strike 2", "Dota 2"] {
        match drs.find(name)? {
            Some(profile) => {
                let value = drs.get_u32(profile, settings::VSYNCMODE);
                println!(
                    "профиль «{name}» найден, настроек {}, VSync: {value:?}",
                    drs.settings(profile).len()
                );
            }
            None => println!("профиля «{name}» нет"),
        }
    }

    Ok(())
}
