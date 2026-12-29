//! Опознание античитов.
//!
//! Это не защита и не приговор, а предупреждение: DLL-режим загружает
//! библиотеку в процесс игры, и античиты вправе счесть это вмешательством.
//! Список процессов неполон — неизвестные игры всё равно считаются
//! рискованными, если пользователь включил DLL-режим.
//!
//! Steam определяется отдельно: VAC не держит свой процесс, но игра из
//! `steamapps` почти всегда им защищена.

use anyhow::{Context, Result};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};

/// Игры, которые точно защищены VAC.
///
/// Steam не сообщает приложению, включён ли VAC, поэтому список ведётся
/// вручную. Остальные игры из Steam считаются обычными: предупреждение
/// и так приблизительное, а блокировать оверлей во всей библиотеке
/// было бы бесполезно.
const VAC_TITLES: &[&str] = &[
    "cs2.exe",
    "csgo.exe",
    "dota2.exe",
    "tf_win64.exe",
    "hl2.exe",
    "left4dead2.exe",
    "portal2.exe",
];

/// Известные процессы античитов: имя файла строчными и название для людей.
const KNOWN: &[(&str, &str)] = &[
    ("vgc.exe", "Riot Vanguard"),
    ("vgtray.exe", "Riot Vanguard"),
    ("easyanticheat.exe", "Easy Anti-Cheat"),
    ("easyanticheat_eos.exe", "Easy Anti-Cheat"),
    ("beservice.exe", "BattlEye"),
    ("beservice_x64.exe", "BattlEye"),
    ("pnkbstra.exe", "PunkBuster"),
    ("pnkbstrb.exe", "PunkBuster"),
    ("xigncode.exe", "XIGNCODE3"),
    ("xigncode3.exe", "XIGNCODE3"),
    ("xmag.xem", "XIGNCODE3"),
    ("gameguard.des", "nProtect GameGuard"),
    ("npgmup.exe", "nProtect GameGuard"),
    ("mhyprot2.exe", "HoYoverse Protect"),
    ("mhyprot3.exe", "HoYoverse Protect"),
    ("ace-anticheat.exe", "ACE"),
    ("sguard64.exe", "ACE"),
    ("anticheatexpert.exe", "ACE"),
    ("faceitclient.exe", "FACEIT AC"),
    ("faceitac.exe", "FACEIT AC"),
    ("faceit.exe", "FACEIT AC"),
];

/// Модули античитов, которые могут загружаться прямо в процесс игры.
const KNOWN_MODULES: &[(&str, &str)] = &[
    ("easyanticheat.dll", "Easy Anti-Cheat"),
    ("easyanticheat_eos.dll", "Easy Anti-Cheat"),
    ("beclient.dll", "BattlEye"),
    ("beservice.dll", "BattlEye"),
    ("pbcl.dll", "PunkBuster"),
    ("x3.xem", "XIGNCODE3"),
    ("xigncode3.dll", "XIGNCODE3"),
    ("npguard.des", "nProtect GameGuard"),
    ("npgmup.dll", "nProtect GameGuard"),
    ("mhyprot.dll", "HoYoverse Protect"),
    ("ace-core.dll", "ACE"),
    ("ace-b64.dll", "ACE"),
    ("faceit.dll", "FACEIT AC"),
];

/// Процессы, которые держат античит в памяти.
fn running_process_names() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: снимок процессов закрывается ниже.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return names;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while next {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        names.push(String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase());
        next = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    // SAFETY: снимок больше не нужен.
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    names
}

fn known_in(names: &[String]) -> Option<&'static str> {
    for (exe, title) in KNOWN {
        if names.iter().any(|name| name == exe) {
            return Some(title);
        }
    }
    None
}

/// Есть ли запущенный античит.
pub fn running() -> Option<String> {
    let names = running_process_names();
    known_in(&names).map(str::to_string)
}

fn known_module(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    KNOWN_MODULES
        .iter()
        .find_map(|(module, title)| (name == *module).then_some(*title))
}

fn classify_game(exe: &str, path: &str, modules: &[String]) -> Option<String> {
    for module in modules {
        if let Some(title) = known_module(module) {
            return Some(title.to_string());
        }
    }
    let lower = path.to_ascii_lowercase();
    if VAC_TITLES.contains(&exe) && lower.contains(r"\steamapps\common\") {
        return Some("VAC (Steam)".to_string());
    }
    None
}

fn is_no_more_modules(error: &windows::core::Error) -> bool {
    use windows::core::HRESULT;
    use windows::Win32::Foundation::ERROR_NO_MORE_FILES;

    error.code() == HRESULT::from_win32(ERROR_NO_MORE_FILES.0)
}

fn process_modules(pid: u32) -> Result<Vec<String>> {
    // SAFETY: снимок модулей закрывается ниже при любом исходе.
    let snapshot =
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) }
            .context("не удалось получить снимок модулей процесса")?;
    let result = (|| -> Result<Vec<String>> {
        let mut modules = Vec::new();
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: entry полностью инициализирован размером, снимок жив.
        unsafe { Module32FirstW(snapshot, &mut entry) }
            .context("не удалось перечислить модули процесса")?;
        loop {
            let end = entry
                .szModule
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szModule.len());
            modules.push(String::from_utf16_lossy(&entry.szModule[..end]).to_ascii_lowercase());
            // SAFETY: снимок и entry живы, следующий модуль читается в ту же структуру.
            if let Err(error) = unsafe { Module32NextW(snapshot, &mut entry) } {
                if is_no_more_modules(&error) {
                    break;
                }
                return Err(error).context("перечень модулей процесса оборвался");
            }
        }
        if modules.is_empty() {
            anyhow::bail!("список модулей процесса пуст");
        }
        Ok(modules)
    })();
    // SAFETY: снимок больше не нужен.
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    result
}

/// Античит для конкретной игры. Ошибка проверки возвращается явно:
/// автоматический DLL-режим обязан считать её запретом.
pub fn for_process(pid: u32) -> Result<Option<String>> {
    let path = crate::process_path(pid).context("не удалось получить путь процесса игры")?;
    let lower = path.to_ascii_lowercase();
    let exe = std::path::Path::new(&lower)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let modules = process_modules(pid)?;
    Ok(classify_game(exe, &lower, &modules))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn конец_списка_модулей_отличается_от_ошибки() {
        use windows::core::HRESULT;
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES};

        let end = windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_NO_MORE_FILES.0));
        let denied = windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_ACCESS_DENIED.0));
        assert!(is_no_more_modules(&end));
        assert!(!is_no_more_modules(&denied));
    }

    #[test]
    fn известный_модуль_опознаётся() {
        assert_eq!(
            known_module("EasyAntiCheat_EOS.dll"),
            Some("Easy Anti-Cheat")
        );
        assert_eq!(known_module("BEClient.dll"), Some("BattlEye"));
        assert_eq!(known_module("mhyprot.dll"), Some("HoYoverse Protect"));
        assert_eq!(known_module("kernel32.dll"), None);
    }

    #[test]
    fn классификация_использует_модули_только_конкретного_процесса() {
        let modules = [
            "kernel32.dll".to_string(),
            "EasyAntiCheat_EOS.dll".to_string(),
        ];
        assert_eq!(
            classify_game("game.exe", r"C:\Games\Safe\game.exe", &modules),
            Some("Easy Anti-Cheat".to_string())
        );
        assert_eq!(
            classify_game(
                "game.exe",
                r"C:\Games\Safe\game.exe",
                &["kernel32.dll".to_string()]
            ),
            None
        );
        assert_eq!(
            classify_game(
                "cs2.exe",
                r"C:\Steam\steamapps\common\Counter-Strike\cs2.exe",
                &[]
            ),
            Some("VAC (Steam)".to_string())
        );
    }

    #[test]
    fn module_snapshot_текущего_процесса_читается() {
        let modules = process_modules(std::process::id()).expect("модули текущего процесса");
        assert!(modules.iter().any(|name| name == "kernel32.dll"));
    }

    #[test]
    fn module_snapshot_несуществующего_процесса_возвращает_ошибку() {
        assert!(process_modules(u32::MAX).is_err());
    }
}
