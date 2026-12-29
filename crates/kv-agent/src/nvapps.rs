//! NVIDIA App и старое GeForce Experience: установлены ли и как удалить.
//!
//! Удаление запускает официальный деинсталлятор NVIDIA: собственное
//! выковыривание файлов и служб могло бы оставить драйвер в нерабочем
//! состоянии. Поэтому здесь только поиск записи об удалении и её запуск.

use std::path::Path;

use anyhow::{bail, Context, Result};
use kv_core::ipc::NvidiaAppInfo;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::registry_read;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Приложения, которые заменяет Kvant.
const APPS: [(&str, &str); 2] = [
    ("nvidia-app", "NVIDIA App"),
    ("geforce-experience", "GeForce Experience"),
];

/// Запись об удалении из реестра.
#[derive(Debug, Clone, Default)]
struct Entry {
    display: String,
    version: Option<String>,
    location: Option<String>,
    publisher: Option<String>,
    uninstall: Option<String>,
    quiet: Option<String>,
    /// Ключ принадлежит HKLM: только такие команды можно запускать.
    machine_wide: bool,
}

/// Определяет, к какому приложению относится запись.
fn identify(display: &str) -> Option<&'static str> {
    let name = display.trim().to_lowercase();
    if name == "nvidia app" || name.starts_with("nvidia app ") {
        return Some("nvidia-app");
    }
    if name.contains("geforce experience") {
        return Some("geforce-experience");
    }
    None
}

fn uninstall_entries() -> Vec<Entry> {
    let roots: [(HKEY, &str, bool); 3] = [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            true,
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            true,
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            false,
        ),
    ];

    let mut entries = Vec::new();
    for (root, path, machine_wide) in roots {
        for key in registry_read::subkeys(root, path) {
            let subkey = format!("{path}\\{key}");
            let Some(display) = registry_read::read_string(root, &subkey, "DisplayName") else {
                continue;
            };
            if identify(&display).is_none() {
                continue;
            }
            entries.push(Entry {
                display,
                version: registry_read::read_string(root, &subkey, "DisplayVersion")
                    .or_else(|| registry_read::read_string(root, &subkey, "Version")),
                location: registry_read::read_string(root, &subkey, "InstallLocation"),
                publisher: registry_read::read_string(root, &subkey, "Publisher"),
                uninstall: registry_read::read_string(root, &subkey, "UninstallString"),
                quiet: registry_read::read_string(root, &subkey, "QuietUninstallString"),
                machine_wide,
            });
        }
    }
    entries
}

fn is_nvidia(entry: &Entry) -> bool {
    entry
        .publisher
        .as_deref()
        .map(|publisher| publisher.to_lowercase().contains("nvidia"))
        .unwrap_or(false)
}

/// Команда удаления: тихая, если она есть, иначе обычная.
fn command_for(entry: &Entry) -> Option<String> {
    for command in [&entry.quiet, &entry.uninstall] {
        if let Some(command) = command.as_ref().map(|c| c.trim()).filter(|c| !c.is_empty()) {
            return Some(command.to_string());
        }
    }
    None
}

/// Список для интерфейса: оба приложения есть всегда, даже если не установлены.
pub fn list() -> Vec<NvidiaAppInfo> {
    let entries = uninstall_entries();
    APPS.iter()
        .map(|(id, title)| {
            let found = entries
                .iter()
                .find(|entry| identify(&entry.display) == Some(*id) && is_nvidia(entry));
            NvidiaAppInfo {
                id: (*id).to_string(),
                title: (*title).to_string(),
                installed: found.is_some(),
                version: found.and_then(|entry| entry.version.clone()),
                location: found.and_then(|entry| entry.location.clone()),
                can_uninstall: found
                    .map(|entry| entry.machine_wide && command_for(entry).is_some())
                    .unwrap_or(false),
            }
        })
        .collect()
}

/// Запускает официальный деинсталлятор приложения.
///
/// Возвращает текст для пользователя: удаление идёт в окне NVIDIA и может
/// занять время, поэтому Kvant не ждёт его завершения.
pub fn remove(id: &str) -> Result<String> {
    let Some((_, title)) = APPS.iter().find(|(known, _)| *known == id) else {
        bail!("неизвестное приложение NVIDIA");
    };

    let entries = uninstall_entries();
    let entry = entries
        .iter()
        .find(|entry| identify(&entry.display) == Some(id) && is_nvidia(entry))
        .with_context(|| format!("{title} не найдена в списке установленных"))?;
    if !entry.machine_wide {
        bail!("{title} установлена только для текущего пользователя — удалите её через Параметры Windows");
    }
    let command = command_for(entry).with_context(|| {
        format!("у {title} нет деинсталлятора — удалите её через Параметры Windows")
    })?;
    let (program, arguments) = split_command(&command);
    if program.is_empty() {
        bail!("у {title} пустая команда удаления");
    }
    // Деинсталлятор NVIDIA лежит на месте; если путь не существует, запуск
    // только покажет системную ошибку — лучше сказать об этом сразу.
    if program.contains(['\\', '/']) && !Path::new(&program).is_file() {
        bail!("деинсталлятор не найден: {program}");
    }

    launch_elevated(&program, &arguments)?;
    Ok(format!(
        "Запущен деинсталлятор {title}. Завершите удаление в его окне; драйвер останется на месте."
    ))
}

/// Делит строку команды на программу и аргументы.
///
/// В реестре встречаются оба вида: с кавычками вокруг пути и без них.
fn split_command(command: &str) -> (String, String) {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('"') {
        if let Some(quote) = rest.find('"') {
            return (
                rest[..quote].to_string(),
                rest[quote + 1..].trim().to_string(),
            );
        }
    }

    // Без кавычек путь может содержать пробелы: режем по `.exe`.
    let lower = command.to_lowercase();
    if let Some(position) = lower.find(".exe") {
        let end = position + 4;
        return (
            command[..end].to_string(),
            command[end..].trim().to_string(),
        );
    }

    let mut parts = command.splitn(2, char::is_whitespace);
    (
        parts.next().unwrap_or_default().to_string(),
        parts.next().unwrap_or_default().trim().to_string(),
    )
}

/// Запускает программу от имени администратора.
///
/// `runas` показывает UAC: программа меняет систему, и без этого она не
/// сможет работать.
pub(crate) fn launch_elevated(program: &str, arguments: &str) -> Result<()> {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    // SAFETY: COM нужен оболочке; повторная инициализация в потоке безвредна.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let file = wide(program);
    let parameters = wide(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: 0,
        hwnd: HWND::default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR::null(),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY: структура заполнена, строки живут до конца вызова.
    unsafe { ShellExecuteExW(&mut info) }
        .with_context(|| format!("не удалось запустить программу {program}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn приложения_распознаются_по_имени() {
        assert_eq!(identify("NVIDIA App"), Some("nvidia-app"));
        assert_eq!(identify("NVIDIA App 11.0"), Some("nvidia-app"));
        assert_eq!(
            identify("NVIDIA GeForce Experience"),
            Some("geforce-experience")
        );
        assert_eq!(
            identify("GeForce Experience 3.28"),
            Some("geforce-experience")
        );
        assert_eq!(identify("NVIDIA Graphics Driver"), None);
    }

    #[test]
    fn список_всегда_содержит_оба_приложения() {
        let apps = list();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].id, "nvidia-app");
        assert_eq!(apps[1].id, "geforce-experience");
    }

    #[test]
    fn команда_с_кавычками_разбирается() {
        let (program, args) = split_command(
            r#""C:\Program Files\NVIDIA Corporation\NVIDIA App\Installer\setup.exe" --uninstall"#,
        );
        assert_eq!(
            program,
            r"C:\Program Files\NVIDIA Corporation\NVIDIA App\Installer\setup.exe"
        );
        assert_eq!(args, "--uninstall");
    }

    #[test]
    fn команда_без_кавычек_разбирается() {
        let (program, args) = split_command(r"C:\Program Files\App\uninstall.exe /S");
        assert_eq!(program, r"C:\Program Files\App\uninstall.exe");
        assert_eq!(args, "/S");
    }

    #[test]
    fn тихая_команда_важнее_обычной() {
        let entry = Entry {
            quiet: Some("quiet.exe /S".into()),
            uninstall: Some("normal.exe".into()),
            ..Default::default()
        };
        assert_eq!(command_for(&entry).as_deref(), Some("quiet.exe /S"));
    }
}
