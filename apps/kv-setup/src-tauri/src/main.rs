//! Установщик Kvant.
//!
//! Файлы программы лежат в хвосте этого же exe: сборка приклеивает к
//! установщику простой поток [манифест][файлы][размер][метка]. Поэтому
//! установщик один, без рядом лежащих архивов.
//!
//! Два режима: для текущего пользователя (`%LOCALAPPDATA%\Programs\Kvant`)
//! и для всех пользователей (`%ProgramFiles%\Kvant`). Второй требует UAC:
//! окно остаётся обычным, а работу выполняет этот же exe, запущенный с
//! правами администратора через `runas`; прогресс идёт через файл состояния.
//!
//! Копия exe без хвоста кладётся в папку установки как `uninstall.exe`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directories::{BaseDirs, UserDirs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, WebviewWindow};
use winreg::enums::*;
use winreg::RegKey;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::Shell::{IShellLinkW, IsUserAnAdmin, ShellExecuteW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Kvant";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const PAYLOAD_MAGIC: &[u8; 8] = b"KVPAY001";
const INSTALL_MARKER: &str = ".kvant-install";
const INSTALL_MANIFEST: &str = ".kvant-install-files.txt";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FOOTER_SCAN: u64 = 1024 * 1024;
const ELEVATED_INSTALL: &str = "--elevated-install";
const ELEVATED_UNINSTALL: &str = "--elevated-uninstall";
const DELETE_INSTALL_DIR: &str = "--delete-install-dir";
const WORKER_TIMEOUT: Duration = Duration::from_secs(300);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    User,
    Machine,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Machine => "machine",
        }
    }

    fn parse(value: &str) -> Self {
        if value.eq_ignore_ascii_case("machine") {
            Self::Machine
        } else {
            Self::User
        }
    }
}

#[derive(Serialize)]
struct SetupInfo {
    mode: String,
    version: String,
    default_path: String,
    default_all_users_path: String,
    install_path: String,
    installed: bool,
    installed_version: Option<String>,
    installed_scope: Option<String>,
    payload_size: u64,
    running: bool,
    elevated: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct InstallOptions {
    path: String,
    /// Ярлык на рабочем столе. Старые сборки установщика этого поля не
    /// передавали — для них сохраняем прежнее поведение.
    #[serde(default = "default_true")]
    desktop_shortcut: bool,
    /// Папка Kvant в меню «Пуск» с запуском и удалением.
    #[serde(default = "default_true")]
    start_menu_shortcut: bool,
    all_users: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct ProgressEvent {
    percent: u8,
    stage: String,
    file: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct WorkerStatus {
    done: bool,
    ok: bool,
    error: Option<String>,
    progress: Option<ProgressEvent>,
}

#[derive(Clone, Copy)]
struct Payload {
    start: u64,
    len: u64,
}

struct Installed {
    path: PathBuf,
    version: String,
    scope: Scope,
}

fn current_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("не удалось определить путь установщика: {e}"))
}

fn is_uninstall_mode() -> bool {
    std::env::args().any(|arg| arg == "--uninstall")
}

fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

fn program_files() -> PathBuf {
    std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
}

fn user_install_dir() -> Result<PathBuf, String> {
    let base = BaseDirs::new().ok_or("не удалось определить папки пользователя")?;
    Ok(base.data_local_dir().join("Programs").join("Kvant"))
}

fn machine_install_dir() -> PathBuf {
    program_files().join("Kvant")
}

fn scope_of_path(path: &Path) -> Scope {
    if path.starts_with(program_files()) {
        Scope::Machine
    } else {
        Scope::User
    }
}

fn uninstall_root(scope: Scope) -> RegKey {
    match scope {
        Scope::Machine => RegKey::predef(HKEY_LOCAL_MACHINE),
        Scope::User => RegKey::predef(HKEY_CURRENT_USER),
    }
}

fn read_installed(scope: Scope) -> Option<Installed> {
    let key = uninstall_root(scope).open_subkey(UNINSTALL_KEY).ok()?;
    let path: String = key.get_value("InstallLocation").ok()?;
    let version: String = key
        .get_value("DisplayVersion")
        .unwrap_or_else(|_| VERSION.to_string());
    let path = PathBuf::from(path);
    path.join("kv-ui.exe").is_file().then_some(Installed {
        path,
        version,
        scope,
    })
}

fn installed_info() -> Option<Installed> {
    read_installed(Scope::Machine).or_else(|| read_installed(Scope::User))
}

fn read_payload(exe: &Path) -> Result<Option<Payload>, String> {
    let mut file = File::open(exe)
        .map_err(|e| format!("не удалось открыть установщик {}: {e}", exe.display()))?;
    let size = file
        .metadata()
        .map_err(|e| format!("не удалось прочитать установщик: {e}"))?
        .len();
    if size < 16 {
        return Ok(None);
    }

    // Подпись Authenticode после упаковки дописывается в самый конец файла,
    // поэтому хвост ищем не строго в последних 16 байтах, а назад по файлу.
    let scan = size.min(FOOTER_SCAN);
    file.seek(SeekFrom::Start(size - scan))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; scan as usize];
    file.read_exact(&mut tail).map_err(|e| e.to_string())?;

    if tail.len() < 16 {
        return Ok(None);
    }
    for index in (8..=tail.len() - 8).rev() {
        if &tail[index..index + 8] != PAYLOAD_MAGIC {
            continue;
        }
        let len = u64::from_le_bytes(tail[index - 8..index].try_into().expect("восемь байт"));
        let magic_at = size - scan + index as u64;
        let Some(start) = magic_at.checked_sub(8 + len) else {
            continue;
        };
        if len < 4 || start < 64 {
            continue;
        }
        return Ok(Some(Payload { start, len }));
    }

    Ok(None)
}

fn process_running(names: &[&str]) -> bool {
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;

        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|value| *value == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if names.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)) {
                    found = true;
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }

        let _ = CloseHandle(snapshot);
        found
    }
}

fn pid_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = Process32FirstW(snapshot, &mut entry).is_ok();
        while found && entry.th32ProcessID != pid {
            found = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found && entry.th32ProcessID == pid
    }
}

fn kvant_running() -> bool {
    process_running(&["kv-agent.exe", "kv-ui.exe"])
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn report(emit: &dyn Fn(ProgressEvent), percent: u8, stage: &str, file: Option<&str>) {
    emit(ProgressEvent {
        percent,
        stage: stage.to_string(),
        file: file.map(str::to_string),
    });
}

fn emit_progress(app: &AppHandle, event: ProgressEvent) {
    let _ = app.emit("setup-progress", event);
}

#[tauri::command]
fn setup_info() -> Result<SetupInfo, String> {
    let exe = current_exe()?;
    let user_default = user_install_dir()?;
    let machine_default = machine_install_dir();
    let installed = installed_info();
    let uninstall = is_uninstall_mode();
    let payload = read_payload(&exe)?;

    let install_path = if uninstall {
        exe.parent().ok_or("у установщика нет папки")?.to_path_buf()
    } else {
        installed
            .as_ref()
            .map(|item| item.path.clone())
            .unwrap_or_else(|| user_default.clone())
    };

    Ok(SetupInfo {
        mode: if uninstall { "uninstall" } else { "install" }.to_string(),
        version: VERSION.to_string(),
        default_path: user_default.to_string_lossy().to_string(),
        default_all_users_path: machine_default.to_string_lossy().to_string(),
        install_path: install_path.to_string_lossy().to_string(),
        installed: installed.is_some(),
        installed_version: installed.as_ref().map(|item| item.version.clone()),
        installed_scope: installed
            .as_ref()
            .map(|item| item.scope.as_str().to_string()),
        payload_size: payload.map(|item| item.len).unwrap_or(0),
        running: kvant_running(),
        elevated: is_elevated(),
    })
}

fn is_regular_file_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| {
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        })
        .unwrap_or(false)
}

fn is_kvant_install_dir(path: &Path) -> bool {
    is_regular_file_no_follow(&path.join(INSTALL_MARKER))
        || is_regular_file_no_follow(&path.join(INSTALL_MANIFEST))
        || (is_regular_file_no_follow(&path.join("kv-agent.exe"))
            && is_regular_file_no_follow(&path.join("kv-ui.exe")))
}

fn validate_no_reparse_points(path: &Path) -> Result<(), String> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                return Err(format!(
                    "путь {} содержит символическую ссылку или junction",
                    ancestor.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "не удалось проверить путь {}: {error}",
                    ancestor.display()
                ));
            }
        }
    }
    Ok(())
}

fn validate_path_characters(path: &Path) -> Result<(), String> {
    if path.to_string_lossy().chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '<' | '>' | '"' | '|' | '?' | '*' | '&' | '%' | '!' | '^'
            )
    }) {
        return Err("путь содержит недопустимые символы".to_string());
    }
    Ok(())
}

fn validate_install_ownership(path: &Path) -> Result<(), String> {
    validate_path_characters(path)?;
    validate_no_reparse_points(path)?;
    for name in [INSTALL_MARKER, INSTALL_MANIFEST] {
        let entry = path.join(name);
        match fs::symlink_metadata(&entry) {
            Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                return Err(format!(
                    "путь {} содержит символическую ссылку или junction",
                    entry.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "не удалось проверить путь {}: {error}",
                    entry.display()
                ));
            }
        }
    }
    if !is_kvant_install_dir(path) {
        return Err(format!(
            "папка {} не является установкой Kvant",
            path.display()
        ));
    }
    Ok(())
}

fn unique_sibling_path(destination: &Path, tag: &str) -> PathBuf {
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{tag}-{}-{timestamp}-{nonce}.tmp",
        std::process::id()
    ));
    destination.with_file_name(name)
}

fn reject_reparse_destination(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
            return Err(format!(
                "путь {} содержит символическую ссылку или junction",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "не удалось проверить путь {}: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn atomic_write_no_follow(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("у файла {} нет папки", destination.display()))?;
    validate_no_reparse_points(parent)?;
    reject_reparse_destination(destination)?;
    let temp = unique_sibling_path(destination, "kvant-write");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("не удалось создать временный файл {}: {e}", temp.display()))?;
    let result = (|| {
        output
            .write_all(bytes)
            .map_err(|e| format!("не удалось записать {}: {e}", temp.display()))?;
        output
            .sync_all()
            .map_err(|e| format!("не удалось записать {}: {e}", temp.display()))?;
        drop(output);
        reject_reparse_destination(destination)?;
        fs::rename(&temp, destination).map_err(|e| {
            format!(
                "не удалось заменить {} временным файлом: {e}",
                destination.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_install_marker(target: &Path) -> Result<(), String> {
    atomic_write_no_follow(&target.join(INSTALL_MARKER), VERSION.as_bytes())
        .map_err(|e| format!("не удалось записать маркер установки: {e}"))
}

fn validate_install_path(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("папка установки не указана".to_string());
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err("укажите полный путь к папке установки".to_string());
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err("путь не должен содержать «..» или «.». ".to_string());
    }
    if path
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count()
        == 0
    {
        return Err("нельзя установить программу в корень диска".to_string());
    }
    validate_path_characters(&path)?;
    validate_no_reparse_points(&path)?;

    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!("{} не является папкой", path.display()));
        }
        Ok(_) => {
            let mut entries = fs::read_dir(&path)
                .map_err(|e| format!("не удалось прочитать папку {}: {e}", path.display()))?;
            if entries.next().is_some() {
                validate_install_ownership(&path)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "не удалось проверить папку {}: {error}",
                path.display()
            ));
        }
    }
    Ok(path)
}

#[tauri::command]
async fn install(app: AppHandle, options: InstallOptions) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let target = validate_install_path(&options.path)?;
        let options = InstallOptions {
            path: target.to_string_lossy().to_string(),
            ..options
        };
        if options.all_users && !is_elevated() {
            install_elevated(&options, &|event| emit_progress(&app, event))
        } else {
            install_core(&options, &|event| emit_progress(&app, event))
        }
    })
    .await
    .map_err(|e| format!("установка прервана: {e}"))?
}

fn install_core(options: &InstallOptions, emit: &dyn Fn(ProgressEvent)) -> Result<(), String> {
    if is_uninstall_mode() {
        return Err("это копия удаления, а не установщик".to_string());
    }
    if options.all_users && !is_elevated() {
        return Err("для установки всем пользователям нужны права администратора".to_string());
    }
    if kvant_running() {
        return Err(
            "Kvant сейчас запущен. Закройте окно программы и повторите установку.".to_string(),
        );
    }

    let exe = current_exe()?;
    let payload = read_payload(&exe)?
        .ok_or_else(|| "в установщике нет данных программы. Скачайте его заново.".to_string())?;
    let target = validate_install_path(&options.path)?;
    let scope = if options.all_users {
        Scope::Machine
    } else {
        Scope::User
    };

    report(emit, 2, "prepare", None);
    fs::create_dir_all(&target).map_err(|e| {
        format!(
            "не удалось создать папку установки {}: {e}",
            target.display()
        )
    })?;

    // Загруженная в игру DLL занята: перезаписать её нельзя, пока игра
    // открыта. Лучше сказать об этом сразу, чем оборвать установку на
    // середине распаковки.
    let hook = target.join("kv-hook.dll");
    if hook.exists() {
        if let Err(error) = fs::OpenOptions::new().write(true).open(&hook) {
            return Err(format!(
                "Игра использует DLL-захват Kvant. Закройте игру и повторите установку. ({error})"
            ));
        }
    }

    extract_payload(&exe, payload, &target, emit)?;
    write_install_marker(&target)?;

    report(emit, 82, "uninstaller", None);
    copy_uninstaller(&exe, payload.start, &target.join("uninstall.exe"))?;

    report(emit, 88, "shortcuts", None);
    create_shortcuts(
        &target,
        scope,
        options.desktop_shortcut,
        options.start_menu_shortcut,
    )?;

    report(emit, 94, "registry", None);
    register_uninstall(&target, scope)?;

    report(emit, 100, "finish", None);
    Ok(())
}

fn validate_relative_install_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("манифест установщика содержит недопустимый путь".to_string());
    }
    if path.to_string_lossy().contains(':') {
        return Err("манифест установщика содержит недопустимый путь".to_string());
    }
    validate_path_characters(path)
}

fn write_install_manifest(target: &Path, installed_paths: &[PathBuf]) -> Result<(), String> {
    if installed_paths.is_empty() {
        return Err("манифест установщика не содержит файлов".to_string());
    }
    let mut text = String::new();
    for path in installed_paths {
        validate_relative_install_path(path)?;
        text.push_str(&path.to_string_lossy());
        text.push('\n');
    }
    atomic_write_no_follow(&target.join(INSTALL_MANIFEST), text.as_bytes())
        .map_err(|e| format!("не удалось записать список установленных файлов: {e}"))
}

fn extract_payload(
    exe: &Path,
    payload: Payload,
    target: &Path,
    emit: &dyn Fn(ProgressEvent),
) -> Result<(), String> {
    let mut file = File::open(exe).map_err(|e| format!("не удалось открыть установщик: {e}"))?;
    file.seek(SeekFrom::Start(payload.start))
        .map_err(|e| e.to_string())?;

    let mut size_bytes = [0u8; 4];
    file.read_exact(&mut size_bytes)
        .map_err(|e| format!("манифест установщика повреждён: {e}"))?;
    let manifest_len = u32::from_le_bytes(size_bytes) as usize;
    if manifest_len == 0 || manifest_len as u64 + 4 > payload.len {
        return Err("манифест установщика повреждён".to_string());
    }

    let mut manifest_bytes = vec![0u8; manifest_len];
    file.read_exact(&mut manifest_bytes)
        .map_err(|e| format!("манифест установщика повреждён: {e}"))?;
    let manifest = String::from_utf8(manifest_bytes)
        .map_err(|_| "манифест установщика повреждён".to_string())?;

    let mut entries = Vec::new();
    let mut total = 0u64;
    for line in manifest.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split('|');
        let name = parts
            .next()
            .ok_or_else(|| "манифест установщика повреждён".to_string())?;
        let size = parts
            .next()
            .ok_or_else(|| "манифест установщика повреждён".to_string())?;
        let hash = parts
            .next()
            .ok_or_else(|| "манифест установщика повреждён".to_string())?;
        if parts.next().is_some() {
            return Err("манифест установщика повреждён".to_string());
        }
        let rel = PathBuf::from(name);
        validate_relative_install_path(&rel)?;
        if entries.iter().any(|(installed, _, _)| installed == &rel) {
            return Err("манифест установщика содержит повторяющийся путь".to_string());
        }
        let size: u64 = size
            .parse()
            .map_err(|_| "манифест установщика повреждён".to_string())?;
        let expected_hash = decode_sha256_hex(hash)?;
        total = total
            .checked_add(size)
            .ok_or_else(|| "манифест установщика повреждён".to_string())?;
        entries.push((rel, size, expected_hash));
    }
    if total == 0 || 4 + manifest_len as u64 + total > payload.len {
        return Err("в установщике нет полного набора файлов".to_string());
    }

    fs::create_dir_all(target).map_err(|e| {
        format!(
            "не удалось создать папку установки {}: {e}",
            target.display()
        )
    })?;
    let staging = unique_sibling_path(target, "kvant-install");
    fs::create_dir_all(&staging)
        .map_err(|e| format!("не удалось создать staging {}: {e}", staging.display()))?;

    let result = (|| -> Result<(), String> {
        let mut done = 0u64;
        let mut installed_paths = Vec::with_capacity(entries.len());
        for (rel, size, expected_hash) in entries {
            let dest = staging.join(&rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("не удалось создать папку {}: {e}", parent.display()))?;
            }
            let mut output = File::create(&dest)
                .map_err(|e| format!("не удалось записать {}: {e}", dest.display()))?;
            let written = (|| -> Result<(), String> {
                let actual_hash = copy_exact_hashed(&mut file, &mut output, size)
                    .map_err(|e| format!("не удалось записать {}: {e}", dest.display()))?;
                output
                    .sync_all()
                    .map_err(|e| format!("не удалось синхронизировать {}: {e}", dest.display()))?;
                if actual_hash != expected_hash {
                    return Err(format!("SHA-256 не совпал для {}", rel.display()));
                }
                Ok(())
            })();
            if let Err(error) = written {
                drop(output);
                let _ = fs::remove_file(&dest);
                return Err(error);
            }
            done += size;
            installed_paths.push(rel.clone());
            let percent = 5 + (done.saturating_mul(75) / total) as u8;
            report(emit, percent, "extract", Some(&rel.to_string_lossy()));
        }

        if !is_regular_file_no_follow(&staging.join("kv-agent.exe"))
            || !is_regular_file_no_follow(&staging.join("kv-ui.exe"))
        {
            return Err("в установщике нет kv-agent.exe или kv-ui.exe".to_string());
        }
        write_install_manifest(&staging, &installed_paths)?;
        commit_install_files(&staging, target, &installed_paths)
    })();

    let _ = fs::remove_dir_all(&staging);
    result
}

fn copy_file_atomic(source: &Path, destination: &Path) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("не удалось создать папку {}: {e}", parent.display()))?;
    }
    reject_reparse_destination(destination)?;
    let temp = unique_sibling_path(destination, "kvant-commit");
    let result = (|| -> Result<(), String> {
        fs::copy(source, &temp)
            .map_err(|e| format!("не удалось скопировать {}: {e}", temp.display()))?;
        OpenOptions::new()
            .write(true)
            .open(&temp)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("не удалось синхронизировать {}: {e}", temp.display()))?;
        reject_reparse_destination(destination)?;
        fs::rename(&temp, destination)
            .map_err(|e| format!("не удалось заменить {}: {e}", destination.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn commit_install_files(staging: &Path, target: &Path, files: &[PathBuf]) -> Result<(), String> {
    let backup_root = staging.join(".backup");
    let mut committed: Vec<(PathBuf, bool)> = Vec::new();
    let result = (|| -> Result<(), String> {
        for relative in files {
            let source = staging.join(relative);
            let destination = target.join(relative);
            validate_no_reparse_points(&destination)?;
            let had_previous = destination.exists();
            let backup = backup_root.join(relative);
            if had_previous {
                if let Some(parent) = backup.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!("не удалось создать backup {}: {e}", parent.display())
                    })?;
                }
                fs::copy(&destination, &backup)
                    .map_err(|e| format!("не удалось сохранить {}: {e}", destination.display()))?;
            }
            copy_file_atomic(&source, &destination)?;
            committed.push((relative.clone(), had_previous));
        }
        let manifest = fs::read(staging.join(INSTALL_MANIFEST))
            .map_err(|e| format!("не удалось прочитать список установленных файлов: {e}"))?;
        atomic_write_no_follow(&target.join(INSTALL_MANIFEST), &manifest)
            .map_err(|e| format!("не удалось записать список установленных файлов: {e}"))?;
        Ok(())
    })();

    if let Err(error) = &result {
        let mut rollback_errors = Vec::new();
        for (relative, had_previous) in committed.iter().rev() {
            let destination = target.join(relative);
            if *had_previous {
                if let Err(error) = copy_file_atomic(&backup_root.join(relative), &destination) {
                    rollback_errors.push(format!("{}: {error}", relative.display()));
                }
            } else {
                let _ = fs::remove_file(&destination);
            }
        }
        if !rollback_errors.is_empty() {
            return Err(format!(
                "{}; откат не удался: {}",
                error,
                rollback_errors.join("; ")
            ));
        }
    }
    result
}

fn decode_sha256_hex(text: &str) -> Result<[u8; 32], String> {
    if text.len() != 64 || !text.is_ascii() {
        return Err("манифест установщика содержит неверный SHA-256".to_string());
    }
    let mut hash = [0u8; 32];
    for (index, pair) in text.as_bytes().chunks_exact(2).enumerate() {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "манифест установщика содержит неверный SHA-256".to_string())?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "манифест установщика содержит неверный SHA-256".to_string())?;
        hash[index] = ((high << 4) | low) as u8;
    }
    Ok(hash)
}

fn copy_exact(reader: &mut File, writer: &mut File, remaining: u64) -> std::io::Result<()> {
    copy_exact_inner(reader, writer, remaining, None).map(|_| ())
}

fn copy_exact_hashed(
    reader: &mut File,
    writer: &mut File,
    remaining: u64,
) -> std::io::Result<[u8; 32]> {
    copy_exact_inner(reader, writer, remaining, Some(Sha256::new()))
}

fn copy_exact_inner(
    reader: &mut File,
    writer: &mut File,
    mut remaining: u64,
    mut hasher: Option<Sha256>,
) -> std::io::Result<[u8; 32]> {
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        let read = reader.read(&mut buffer[..take])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "файл кончился раньше размера из манифеста",
            ));
        }
        writer.write_all(&buffer[..read])?;
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&buffer[..read]);
        }
        remaining -= read as u64;
    }
    Ok(hasher
        .map(|hasher| hasher.finalize().into())
        .unwrap_or([0; 32]))
}

fn copy_uninstaller(exe: &Path, prefix_len: u64, dest: &Path) -> Result<(), String> {
    let temp = dest.with_extension("exe.new");
    let mut source = File::open(exe).map_err(|e| format!("не удалось открыть установщик: {e}"))?;
    let mut output =
        File::create(&temp).map_err(|e| format!("не удалось создать {}: {e}", temp.display()))?;
    copy_exact(&mut source, &mut output, prefix_len)
        .map_err(|e| format!("не удалось записать удаление: {e}"))?;
    output
        .sync_all()
        .map_err(|e| format!("не удалось записать удаление: {e}"))?;
    drop(output);
    if dest.exists() {
        fs::remove_file(dest)
            .map_err(|e| format!("не удалось заменить {}: {e}", dest.display()))?;
    }
    fs::rename(&temp, dest).map_err(|e| format!("не удалось установить {}: {e}", dest.display()))
}

fn start_menu_dir(scope: Scope) -> Result<PathBuf, String> {
    if scope == Scope::Machine {
        let program_data = std::env::var_os("ProgramData").ok_or("не удалось найти ProgramData")?;
        Ok(PathBuf::from(program_data)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs"))
    } else {
        let base = BaseDirs::new().ok_or("не удалось определить папки пользователя")?;
        Ok(base
            .data_dir()
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs"))
    }
}

fn desktop_dir(scope: Scope) -> Result<Option<PathBuf>, String> {
    if scope == Scope::Machine {
        let public = std::env::var_os("PUBLIC").ok_or("не удалось найти общий рабочий стол")?;
        Ok(Some(PathBuf::from(public).join("Desktop")))
    } else {
        Ok(UserDirs::new().and_then(|dirs| dirs.desktop_dir().map(Path::to_path_buf)))
    }
}

fn create_shortcuts(
    target: &Path,
    scope: Scope,
    desktop: bool,
    start_menu: bool,
) -> Result<(), String> {
    let ui = target.join("kv-ui.exe");
    let uninstall = target.join("uninstall.exe");
    let description = "Kvant — драйверы, запись экрана и оверлей";

    let programs = start_menu_dir(scope)?;
    let kvant_folder = programs.join("Kvant");

    // Старые версии клали ярлыки прямо в «Программы». Убираем их, чтобы
    // после обновления в Пуске не было двух одинаковых Kvant.
    for stale in [
        programs.join("Kvant.lnk"),
        programs.join("Удалить Kvant.lnk"),
    ] {
        let _ = fs::remove_file(stale);
    }

    if start_menu {
        fs::create_dir_all(&kvant_folder)
            .map_err(|e| format!("не удалось создать папку Kvant в меню «Пуск»: {e}"))?;
        create_shortcut(
            &kvant_folder.join("Kvant.lnk"),
            &ui,
            target,
            &ui,
            description,
            None,
        )?;
        create_shortcut(
            &kvant_folder.join("Удалить Kvant.lnk"),
            &uninstall,
            target,
            &uninstall,
            "Удалить Kvant",
            Some("--uninstall"),
        )?;
    } else {
        let _ = fs::remove_file(kvant_folder.join("Kvant.lnk"));
        let _ = fs::remove_file(kvant_folder.join("Удалить Kvant.lnk"));
        let _ = fs::remove_dir(&kvant_folder);
    }

    let desktop_lnk = desktop_dir(scope)?.map(|dir| dir.join("Kvant.lnk"));
    match (desktop, desktop_lnk) {
        (true, Some(link)) => {
            if let Some(parent) = link.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("не удалось создать ярлык на рабочем столе: {e}"))?;
            }
            create_shortcut(&link, &ui, target, &ui, description, None)?;
        }
        (false, Some(link)) => {
            let _ = fs::remove_file(link);
        }
        _ => {}
    }
    Ok(())
}

fn create_shortcut(
    link_path: &Path,
    target: &Path,
    workdir: &Path,
    icon: &Path,
    description: &str,
    arguments: Option<&str>,
) -> Result<(), String> {
    let link_path_w = wide(link_path);
    let target_w = wide(target);
    let workdir_w = wide(workdir);
    let icon_w = wide(icon);
    let description_w = wide(description);
    let arguments_w = arguments.map(wide);

    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let result = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("не удалось создать ярлык: {e}"))?;
            link.SetPath(PCWSTR(target_w.as_ptr()))
                .map_err(|e| format!("не удалось настроить ярлык: {e}"))?;
            link.SetWorkingDirectory(PCWSTR(workdir_w.as_ptr()))
                .map_err(|e| format!("не удалось настроить ярлык: {e}"))?;
            link.SetIconLocation(PCWSTR(icon_w.as_ptr()), 0)
                .map_err(|e| format!("не удалось настроить ярлык: {e}"))?;
            link.SetDescription(PCWSTR(description_w.as_ptr()))
                .map_err(|e| format!("не удалось настроить ярлык: {e}"))?;
            if let Some(arguments) = &arguments_w {
                link.SetArguments(PCWSTR(arguments.as_ptr()))
                    .map_err(|e| format!("не удалось настроить ярлык: {e}"))?;
            }
            let file: IPersistFile = link
                .cast()
                .map_err(|e| format!("не удалось сохранить ярлык: {e}"))?;
            file.Save(PCWSTR(link_path_w.as_ptr()), true)
                .map_err(|e| format!("не удалось сохранить ярлык: {e}"))?;
            Ok(())
        })();
        if initialized {
            CoUninitialize();
        }
        result
    }
}

fn register_uninstall(target: &Path, scope: Scope) -> Result<(), String> {
    let root = uninstall_root(scope);
    let (key, _) = root
        .create_subkey(UNINSTALL_KEY)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;

    let ui = target.join("kv-ui.exe");
    let uninstall = target.join("uninstall.exe");
    let size_kb = (directory_size(target) / 1024).max(1) as u32;
    let install_location = target.to_string_lossy().to_string();
    let uninstall_command = format!("\"{}\" --uninstall", uninstall.display());
    let display_icon = format!("{},0", ui.display());

    key.set_value("DisplayName", &"Kvant")
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("DisplayVersion", &VERSION)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("Publisher", &"Kvant")
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("InstallLocation", &install_location)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("DisplayIcon", &display_icon)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("UninstallString", &uninstall_command)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("EstimatedSize", &size_kb)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("NoModify", &1u32)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    key.set_value("NoRepair", &1u32)
        .map_err(|e| format!("не удалось записать запись удаления: {e}"))?;
    Ok(())
}

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                directory_size(&path)
            } else {
                entry.metadata().map(|meta| meta.len()).unwrap_or(0)
            }
        })
        .sum()
}

#[tauri::command]
async fn uninstall(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let scope = installed_info()
            .map(|item| item.scope)
            .or_else(|| {
                current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(scope_of_path))
            })
            .unwrap_or(Scope::User);
        let wait_pid = std::process::id();
        if scope == Scope::Machine && !is_elevated() {
            uninstall_elevated(scope, wait_pid, &|event| emit_progress(&app, event))
        } else {
            uninstall_core(scope, wait_pid, &|event| emit_progress(&app, event))
        }
    })
    .await
    .map_err(|e| format!("удаление прервано: {e}"))?
}

fn uninstall_core(scope: Scope, wait_pid: u32, emit: &dyn Fn(ProgressEvent)) -> Result<(), String> {
    if kvant_running() {
        return Err(
            "Kvant сейчас запущен. Закройте окно программы и повторите удаление.".to_string(),
        );
    }

    let exe = current_exe()?;
    let install_dir = exe
        .parent()
        .ok_or("у удаления нет папки установки")?
        .to_path_buf();
    validate_install_ownership(&install_dir)?;

    report(emit, 20, "prepare", None);

    let programs = start_menu_dir(scope)?;
    let kvant_folder = programs.join("Kvant");
    let _ = fs::remove_file(kvant_folder.join("Kvant.lnk"));
    let _ = fs::remove_file(kvant_folder.join("Удалить Kvant.lnk"));
    let _ = fs::remove_dir(&kvant_folder);
    // Следы старых версий, которые клали ярлыки прямо в «Программы».
    let _ = fs::remove_file(programs.join("Kvant.lnk"));
    let _ = fs::remove_file(programs.join("Удалить Kvant.lnk"));
    if let Ok(Some(desktop)) = desktop_dir(scope) {
        let _ = fs::remove_file(desktop.join("Kvant.lnk"));
    }

    let root = uninstall_root(scope);
    let _ = root.delete_subkey_all(UNINSTALL_KEY);
    if let Ok(hkcu) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_WRITE) {
        let _ = hkcu.delete_value("Kvant");
        let _ = hkcu.delete_value("KVIDIA");
    }

    report(emit, 70, "registry", None);
    schedule_self_delete(&install_dir, wait_pid)?;
    report(emit, 100, "finish", None);
    Ok(())
}

fn validate_install_dir_for_deletion(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("укажите полный путь к папке установки".to_string());
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err("путь не должен содержать «..» или «.»".to_string());
    }
    if path
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count()
        == 0
    {
        return Err("нельзя удалить корень диска".to_string());
    }
    validate_install_ownership(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!("{} не является папкой", path.display()));
        }
        Ok(_) => {}
        Err(error) => {
            return Err(format!(
                "не удалось проверить папку {}: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn parse_install_manifest(text: &str) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            return Err("список установленных файлов повреждён".to_string());
        }
        let relative = PathBuf::from(line);
        validate_relative_install_path(&relative)?;
        let name = relative.to_string_lossy();
        if [INSTALL_MARKER, INSTALL_MANIFEST, "uninstall.exe"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            return Err("список установленных файлов содержит служебный путь".to_string());
        }
        if paths.contains(&relative) {
            return Err("список установленных файлов содержит повторяющийся путь".to_string());
        }
        paths.push(relative);
    }
    if paths.is_empty() {
        return Err("список установленных файлов пуст".to_string());
    }
    Ok(paths)
}

fn read_install_manifest(install_dir: &Path) -> Result<Option<Vec<PathBuf>>, String> {
    let path = install_dir.join(INSTALL_MANIFEST);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "не удалось проверить список установленных файлов: {error}"
            ));
        }
    };
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err("список установленных файлов является ссылкой или папкой".to_string());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .map_err(|e| format!("не удалось прочитать список установленных файлов: {e}"))?;
    let mut text = String::new();
    let mut file = file;
    file.read_to_string(&mut text)
        .map_err(|e| format!("не удалось прочитать список установленных файлов: {e}"))?;
    parse_install_manifest(&text).map(Some)
}

fn legacy_install_paths() -> Vec<PathBuf> {
    [
        "kv-agent.exe",
        "kv-ui.exe",
        "kv-hook.dll",
        "cru/CRU.exe",
        "cru/reset-all.exe",
        "cru/restart64.exe",
        "cru/Info.txt",
        "LICENSE",
        "THIRD_PARTY_NOTICES.txt",
        "NOTICE-NVIDIA-Profile-Inspector.txt",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

fn remove_file_no_follow(path: &Path) -> Result<bool, String> {
    validate_no_reparse_points(path)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "не удалось проверить файл {}: {error}",
                path.display()
            ));
        }
    };
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(format!(
            "путь {} содержит символическую ссылку или junction",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Ok(false);
    }
    fs::remove_file(path)
        .map_err(|e| format!("не удалось удалить файл {}: {e}", path.display()))?;
    Ok(true)
}

fn remove_empty_parent_directories(install_dir: &Path, files: &[PathBuf]) -> Result<(), String> {
    let mut parents = Vec::new();
    for relative in files {
        let mut parent = install_dir.join(relative).parent().map(Path::to_path_buf);
        while let Some(directory) = parent {
            if directory == install_dir {
                break;
            }
            if !parents.contains(&directory) {
                parents.push(directory.clone());
            }
            parent = directory.parent().map(Path::to_path_buf);
        }
    }
    parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for parent in parents {
        validate_no_reparse_points(&parent)?;
        let metadata = match fs::symlink_metadata(&parent) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "не удалось проверить папку {}: {error}",
                    parent.display()
                ));
            }
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "путь {} содержит символическую ссылку или junction",
                parent.display()
            ));
        }
        if !metadata.is_dir() {
            continue;
        }
        match fs::remove_dir(&parent) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => {
                return Err(format!(
                    "не удалось удалить папку {}: {error}",
                    parent.display()
                ));
            }
        }
    }
    Ok(())
}

fn delete_install_dir_blocking(install_dir: &Path) -> Result<(), String> {
    validate_install_dir_for_deletion(install_dir)?;
    let files = match read_install_manifest(install_dir) {
        Ok(Some(paths)) => paths,
        Ok(None) => legacy_install_paths(),
        Err(error) => {
            let manifest = install_dir.join(INSTALL_MANIFEST);
            let broken = install_dir.join(format!("{INSTALL_MANIFEST}.broken"));
            let preserved = match fs::rename(&manifest, &broken) {
                Ok(()) => format!("; копия сохранена в {}", broken.display()),
                Err(rename) => format!("; не удалось сохранить копию: {rename}"),
            };
            return Err(format!("{error}{preserved}"));
        }
    };
    for relative in &files {
        remove_file_no_follow(&install_dir.join(relative))?;
    }
    remove_empty_parent_directories(install_dir, &files)?;
    for relative in ["uninstall.exe", INSTALL_MANIFEST, INSTALL_MARKER] {
        remove_file_no_follow(&install_dir.join(relative))?;
    }

    validate_no_reparse_points(install_dir)?;
    match fs::remove_dir(install_dir) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!(
            "не удалось удалить пустую папку установки {}: {error}",
            install_dir.display()
        )),
    }
}

fn encode_install_path_hex(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::new();
    for unit in path.as_os_str().encode_wide() {
        for byte in unit.to_le_bytes() {
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn decode_install_path_hex(encoded: &str) -> Result<PathBuf, String> {
    if encoded.is_empty() || encoded.len() % 4 != 0 || !encoded.is_ascii() {
        return Err("неверный закодированный путь установки".to_string());
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "неверный закодированный путь установки".to_string())?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "неверный закодированный путь установки".to_string())?;
        bytes.push(((high << 4) | low) as u8);
    }
    let units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    if units.contains(&0) {
        return Err("путь установки содержит нулевой символ".to_string());
    }
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

fn encode_text_hex(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::new();
    for unit in text.encode_utf16() {
        for byte in unit.to_le_bytes() {
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn decode_text_hex(encoded: &str) -> Result<String, String> {
    let path = decode_install_path_hex(encoded)?;
    path.into_os_string()
        .into_string()
        .map_err(|_| "параметры установщика не являются UTF-16".to_string())
}

fn deferred_delete_args(install_path_hex: &str, wait_pid: u32) -> [String; 3] {
    [
        DELETE_INSTALL_DIR.to_string(),
        install_path_hex.to_string(),
        wait_pid.to_string(),
    ]
}

#[cfg(windows)]
fn create_locked_helper(path: &Path) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .map_err(|e| format!("не удалось создать временный помощник: {e}"))
}

fn schedule_self_delete(install_dir: &Path, wait_pid: u32) -> Result<(), String> {
    validate_install_dir_for_deletion(install_dir)?;
    let temp_dir = std::env::temp_dir();
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stem = format!("kvant-uninstall-{}-{timestamp}-{nonce}", std::process::id());
    let helper = temp_dir.join(format!("{stem}.exe"));
    let install_path_hex = encode_install_path_hex(install_dir);

    let result = (|| -> Result<(), String> {
        let mut source = File::open(current_exe()?)
            .map_err(|e| format!("не удалось открыть копию удаления: {e}"))?;
        let mut output = create_locked_helper(&helper)?;
        std::io::copy(&mut source, &mut output)
            .map_err(|e| format!("не удалось скопировать временный помощник: {e}"))?;
        output
            .sync_all()
            .map_err(|e| format!("не удалось записать временный помощник: {e}"))?;
        // `output` остаётся открытым до spawn: файл нельзя заменить или перезаписать.
        // Helper запускается напрямую: временный `.cmd` давал бы возможность
        // подменить команды между UAC и удалением.
        Command::new(&helper)
            .args(deferred_delete_args(&install_path_hex, wait_pid))
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|e| format!("не удалось завершить удаление: {e}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&helper);
    }
    result
}

#[tauri::command]
fn launch_installed() -> Result<(), String> {
    let installed = installed_info().ok_or("Kvant не установлен")?;
    let ui = installed.path.join("kv-ui.exe");
    let operation = HSTRING::from("open");
    let file = HSTRING::from(ui.to_string_lossy().as_ref());
    let directory = HSTRING::from(installed.path.to_string_lossy().as_ref());

    let result = unsafe { ShellExecuteW(None, &operation, &file, None, &directory, SW_SHOWNORMAL) };
    if result.0 as isize <= 32 {
        return Err(format!("не удалось запустить {}", ui.display()));
    }
    Ok(())
}

fn shell_elevated(parameters: &str) -> Result<(), String> {
    let exe = current_exe()?;
    let operation = HSTRING::from("runas");
    let file = HSTRING::from(exe.to_string_lossy().as_ref());
    let params = HSTRING::from(parameters);
    let result = unsafe { ShellExecuteW(None, &operation, &file, &params, None, SW_HIDE) };
    if result.0 as isize <= 32 {
        return Err(
            "нужны права администратора. Подтвердите запрос Windows и повторите.".to_string(),
        );
    }
    Ok(())
}

struct WorkerFiles {
    dir: PathBuf,
    status: PathBuf,
}

impl WorkerFiles {
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("kvant-setup-{}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| format!("не удалось подготовить временную папку: {e}"))?;
        Ok(Self {
            status: dir.join("status.json"),
            dir,
        })
    }
}

impl Drop for WorkerFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn write_status(path: &Path, status: &WorkerStatus) {
    let Ok(text) = serde_json::to_vec(status) else {
        return;
    };
    let _ = atomic_write_no_follow(path, &text);
}

fn wait_worker(status: &Path, emit: &dyn Fn(ProgressEvent)) -> Result<(), String> {
    let started = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(status) {
            if let Ok(worker) = serde_json::from_str::<WorkerStatus>(&text) {
                if let Some(progress) = worker.progress {
                    emit(progress);
                }
                if worker.done {
                    return if worker.ok {
                        Ok(())
                    } else {
                        Err(worker
                            .error
                            .unwrap_or_else(|| "не удалось выполнить операцию".to_string()))
                    };
                }
            }
        }
        if started.elapsed() >= WORKER_TIMEOUT {
            return Err("операция не завершилась: закройте установщик и повторите".to_string());
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn install_elevated(options: &InstallOptions, emit: &dyn Fn(ProgressEvent)) -> Result<(), String> {
    let files = WorkerFiles::new()?;
    let json = serde_json::to_vec(options)
        .map_err(|e| format!("не удалось подготовить установку: {e}"))?;
    let json =
        String::from_utf8(json).map_err(|e| format!("не удалось подготовить установку: {e}"))?;
    let encoded = encode_text_hex(&json);

    report(emit, 0, "prepare", None);
    let parameters = format!(
        "{ELEVATED_INSTALL} {} \"{}\"",
        encoded,
        files.status.display()
    );
    shell_elevated(&parameters)?;
    wait_worker(&files.status, emit)
}

fn uninstall_elevated(
    scope: Scope,
    wait_pid: u32,
    emit: &dyn Fn(ProgressEvent),
) -> Result<(), String> {
    let files = WorkerFiles::new()?;
    report(emit, 0, "prepare", None);
    let parameters = format!(
        "{ELEVATED_UNINSTALL} \"{}\" {} {}",
        files.status.display(),
        wait_pid,
        scope.as_str()
    );
    shell_elevated(&parameters)?;
    wait_worker(&files.status, emit)
}

fn run_worker_install(encoded_options: &str, status_path: &str) -> i32 {
    let status_path = PathBuf::from(status_path);
    let options = decode_text_hex(encoded_options)
        .ok()
        .and_then(|text| serde_json::from_str::<InstallOptions>(&text).ok());
    let Some(options) = options else {
        write_status(
            &status_path,
            &WorkerStatus {
                done: true,
                ok: false,
                error: Some("не удалось прочитать параметры установки".to_string()),
                progress: None,
            },
        );
        return 1;
    };

    write_status(
        &status_path,
        &WorkerStatus {
            progress: Some(ProgressEvent {
                percent: 1,
                stage: "prepare".to_string(),
                file: None,
            }),
            ..Default::default()
        },
    );

    let result = install_core(&options, &|event| {
        write_status(
            &status_path,
            &WorkerStatus {
                progress: Some(event),
                ..Default::default()
            },
        );
    });

    let (ok, error) = match &result {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.clone())),
    };
    write_status(
        &status_path,
        &WorkerStatus {
            done: true,
            ok,
            error,
            progress: None,
        },
    );
    if ok {
        0
    } else {
        1
    }
}

fn run_worker_uninstall(status_path: &str, wait_pid: u32, scope: &str) -> i32 {
    let status_path = PathBuf::from(status_path);
    let scope = Scope::parse(scope);
    let result = uninstall_core(scope, wait_pid, &|event| {
        write_status(
            &status_path,
            &WorkerStatus {
                progress: Some(event),
                ..Default::default()
            },
        );
    });
    let (ok, error) = match &result {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.clone())),
    };
    write_status(
        &status_path,
        &WorkerStatus {
            done: true,
            ok,
            error,
            progress: None,
        },
    );
    if ok {
        0
    } else {
        1
    }
}

#[tauri::command]
fn window_minimize(window: WebviewWindow) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_close(window: WebviewWindow) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_set_title(window: WebviewWindow, title: String) -> Result<(), String> {
    window.set_title(&title).map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == DELETE_INSTALL_DIR) {
        let wait_pid = args
            .get(index + 2)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        if wait_pid != 0 {
            while pid_running(wait_pid) {
                thread::sleep(Duration::from_millis(250));
            }
        }
        let code = match args.get(index + 1) {
            Some(encoded) => match decode_install_path_hex(encoded)
                .and_then(|path| delete_install_dir_blocking(&path))
            {
                Ok(()) => 0,
                Err(_) => 1,
            },
            None => 1,
        };
        if code == 0 && wait_pid != 0 {
            if let Ok(path) = current_exe() {
                let _ = fs::remove_file(path);
            }
        }
        std::process::exit(code);
    }
    if let Some(index) = args.iter().position(|arg| arg == ELEVATED_INSTALL) {
        let code = match (args.get(index + 1), args.get(index + 2)) {
            (Some(options), Some(status)) => run_worker_install(options, status),
            _ => 1,
        };
        std::process::exit(code);
    }
    if let Some(index) = args.iter().position(|arg| arg == ELEVATED_UNINSTALL) {
        let code = match (
            args.get(index + 1),
            args.get(index + 2)
                .and_then(|value| value.parse::<u32>().ok()),
            args.get(index + 3),
        ) {
            (Some(status), Some(wait_pid), Some(scope)) => {
                run_worker_uninstall(status, wait_pid, scope)
            }
            _ => 1,
        };
        std::process::exit(code);
    }

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            setup_info,
            install,
            uninstall,
            launch_installed,
            window_minimize,
            window_close,
            window_set_title
        ])
        .run(tauri::generate_context!())
        .expect("не удалось запустить установщик");
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::windows::fs::MetadataExt;
    use tempfile::tempdir;

    fn create_junction(target: &Path, link: &Path) {
        let output = Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("не удалось создать junction для теста");
        assert!(
            output.status.success(),
            "mklink /J завершился ошибкой: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn existing_empty_directory_is_accepted() {
        let temp = tempdir().unwrap();

        assert_eq!(
            validate_install_path(temp.path().to_str().unwrap()).unwrap(),
            temp.path()
        );
    }

    #[test]
    fn foreign_non_empty_directory_is_rejected() {
        let temp = tempdir().unwrap();
        let foreign = temp.path().join("document.txt");
        fs::write(&foreign, b"foreign data").unwrap();

        assert!(validate_install_path(temp.path().to_str().unwrap()).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign data");
    }

    #[test]
    fn marker_identifies_kvant_install_for_update() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join(".kvant-install"), b"Kvant").unwrap();

        assert!(is_kvant_install_dir(temp.path()));
        assert!(validate_install_path(temp.path().to_str().unwrap()).is_ok());
        assert!(validate_install_ownership(temp.path()).is_ok());
    }

    #[test]
    fn legacy_executable_pair_is_accepted_for_update() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("kv-agent.exe"), b"agent").unwrap();
        fs::write(temp.path().join("kv-ui.exe"), b"ui").unwrap();

        assert!(is_kvant_install_dir(temp.path()));
        assert!(validate_install_path(temp.path().to_str().unwrap()).is_ok());
        assert!(validate_install_ownership(temp.path()).is_ok());
    }

    #[test]
    fn write_install_marker_creates_ownership_marker() {
        let temp = tempdir().unwrap();

        write_install_marker(temp.path()).unwrap();

        assert!(temp.path().join(".kvant-install").is_file());
        assert!(is_kvant_install_dir(temp.path()));
    }

    #[test]
    fn reparse_point_target_is_rejected() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("real");
        let junction = temp.path().join("junction");
        fs::create_dir(&target).unwrap();
        create_junction(&target, &junction);
        assert_ne!(
            fs::symlink_metadata(&junction).unwrap().file_attributes() & 0x0000_0400,
            0
        );

        assert!(validate_install_path(junction.to_str().unwrap()).is_err());
        assert!(validate_install_ownership(&junction).is_err());
    }

    #[test]
    fn reparse_point_ancestor_is_rejected() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("real");
        let junction = temp.path().join("junction");
        fs::create_dir(&target).unwrap();
        create_junction(&target, &junction);

        assert!(validate_install_path(junction.join("Kvant").to_str().unwrap()).is_err());
    }

    #[test]
    fn uninstall_ownership_rejects_foreign_directory() {
        let temp = tempdir().unwrap();
        let foreign = temp.path().join("document.txt");
        fs::write(&foreign, b"foreign data").unwrap();
        fs::write(temp.path().join("kv-ui.exe"), b"foreign ui").unwrap();

        assert!(validate_install_ownership(temp.path()).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign data");
    }

    #[test]
    fn installer_safety_manifest_is_written_after_payload_extraction() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("install");
        fs::create_dir(&target).unwrap();
        let entries = [
            ("kv-agent.exe", b"agent".as_slice()),
            ("cru/Info.txt", b"info".as_slice()),
            ("kv-ui.exe", b"ui".as_slice()),
        ];
        let manifest = entries
            .iter()
            .map(|(name, bytes)| {
                let hash = Sha256::digest(bytes);
                let hex = hash
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                format!("{name}|{}|{hex}", bytes.len())
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut payload = Vec::new();
        payload.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        payload.extend_from_slice(manifest.as_bytes());
        for (_, bytes) in entries {
            payload.extend_from_slice(bytes);
        }
        let exe = temp.path().join("setup.exe");
        fs::write(&exe, &payload).unwrap();

        extract_payload(
            &exe,
            Payload {
                start: 0,
                len: payload.len() as u64,
            },
            &target,
            &|_| {},
        )
        .unwrap();

        assert_eq!(fs::read(target.join("kv-agent.exe")).unwrap(), b"agent");
        assert_eq!(fs::read(target.join("cru/Info.txt")).unwrap(), b"info");
        assert_eq!(fs::read(target.join("kv-ui.exe")).unwrap(), b"ui");
        assert_eq!(
            fs::read_to_string(target.join(".kvant-install-files.txt")).unwrap(),
            "kv-agent.exe\ncru/Info.txt\nkv-ui.exe\n"
        );
    }

    #[test]
    fn installer_payload_rejects_hash_mismatch_and_removes_partial_file() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("install");
        fs::create_dir(&target).unwrap();
        let agent = b"agent";
        let ui = b"ui";
        let agent_hash = Sha256::digest(agent);
        let ui_hash = Sha256::digest(ui);
        let hex = |hash: &[u8]| {
            hash.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let manifest = format!(
            "kv-agent.exe|{}|{}\nkv-ui.exe|{}|{}",
            agent.len(),
            hex(&agent_hash),
            ui.len(),
            hex(&ui_hash)
        );
        let mut payload = Vec::new();
        payload.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        payload.extend_from_slice(manifest.as_bytes());
        payload.extend_from_slice(b"evil!"); // same length, different content
        payload.extend_from_slice(ui);
        let exe = temp.path().join("setup.exe");
        fs::write(&exe, &payload).unwrap();

        let error = extract_payload(
            &exe,
            Payload {
                start: 0,
                len: payload.len() as u64,
            },
            &target,
            &|_| {},
        )
        .unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(!target.join("kv-agent.exe").exists());
    }

    #[test]
    fn installer_payload_failure_preserves_previous_installation() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("install");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("kv-agent.exe"), b"old agent").unwrap();
        let agent = b"new agent";
        let ui = b"ui";
        let agent_hash = Sha256::digest(agent);
        let ui_hash = Sha256::digest(b"different");
        let hex = |hash: &[u8]| {
            hash.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let manifest = format!(
            "kv-agent.exe|{}|{}\nkv-ui.exe|{}|{}",
            agent.len(),
            hex(&agent_hash),
            ui.len(),
            hex(&ui_hash)
        );
        let mut payload = Vec::new();
        payload.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        payload.extend_from_slice(manifest.as_bytes());
        payload.extend_from_slice(agent);
        payload.extend_from_slice(ui);
        let exe = temp.path().join("setup.exe");
        fs::write(&exe, &payload).unwrap();

        let error = extract_payload(
            &exe,
            Payload {
                start: 0,
                len: payload.len() as u64,
            },
            &target,
            &|_| {},
        )
        .unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert_eq!(fs::read(target.join("kv-agent.exe")).unwrap(), b"old agent");
        assert!(!target.join("kv-ui.exe").exists());
    }

    #[test]
    fn installer_safety_deletion_validation_rejects_cmd_expansion_characters() {
        for name in ["Kvant%", "Kvant!"] {
            let temp = tempdir().unwrap();
            let install_dir = temp.path().join(name);
            fs::create_dir(&install_dir).unwrap();
            fs::write(install_dir.join(".kvant-install"), b"Kvant").unwrap();

            assert!(validate_install_ownership(&install_dir).is_err());
            assert!(delete_install_dir_blocking(&install_dir).is_err());
            assert!(install_dir.join(".kvant-install").is_file());
        }
    }

    #[test]
    fn installer_safety_reparse_marker_is_rejected_with_legacy_fallback() {
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("install");
        let marker_target = temp.path().join("marker-target");
        fs::create_dir(&install_dir).unwrap();
        fs::create_dir(&marker_target).unwrap();
        fs::write(install_dir.join("kv-agent.exe"), b"agent").unwrap();
        fs::write(install_dir.join("kv-ui.exe"), b"ui").unwrap();
        create_junction(&marker_target, &install_dir.join(".kvant-install"));

        assert!(validate_install_ownership(&install_dir).is_err());
        assert!(validate_install_path(install_dir.to_str().unwrap()).is_err());
    }

    #[test]
    fn installer_safety_manifest_deletion_preserves_foreign_files() {
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("Kvant App");
        fs::create_dir_all(install_dir.join("nested")).unwrap();
        fs::write(install_dir.join(INSTALL_MARKER), b"Kvant").unwrap();
        fs::write(
            install_dir.join(INSTALL_MANIFEST),
            b"kv-agent.exe\nnested/kv-ui.exe\n",
        )
        .unwrap();
        fs::write(install_dir.join("kv-agent.exe"), b"agent").unwrap();
        fs::write(install_dir.join("nested/kv-ui.exe"), b"ui").unwrap();
        fs::write(install_dir.join("uninstall.exe"), b"uninstaller").unwrap();
        fs::write(install_dir.join("foreign.txt"), b"keep root").unwrap();
        fs::write(install_dir.join("nested/foreign.txt"), b"keep nested").unwrap();

        delete_install_dir_blocking(&install_dir).unwrap();

        assert!(!install_dir.join("kv-agent.exe").exists());
        assert!(!install_dir.join("nested/kv-ui.exe").exists());
        assert!(!install_dir.join(INSTALL_MARKER).exists());
        assert!(!install_dir.join(INSTALL_MANIFEST).exists());
        assert!(!install_dir.join("uninstall.exe").exists());
        assert_eq!(
            fs::read(install_dir.join("foreign.txt")).unwrap(),
            b"keep root"
        );
        assert_eq!(
            fs::read(install_dir.join("nested/foreign.txt")).unwrap(),
            b"keep nested"
        );
    }

    #[test]
    fn installer_safety_missing_manifest_uses_only_legacy_allowlist() {
        let legacy = [
            "kv-agent.exe",
            "kv-ui.exe",
            "kv-hook.dll",
            "cru/CRU.exe",
            "cru/reset-all.exe",
            "cru/restart64.exe",
            "cru/Info.txt",
        ];
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("install");
        fs::create_dir_all(install_dir.join("cru")).unwrap();
        fs::write(install_dir.join(INSTALL_MARKER), b"Kvant").unwrap();
        fs::write(install_dir.join("uninstall.exe"), b"uninstaller").unwrap();
        for relative in legacy {
            fs::write(install_dir.join(relative), b"installed").unwrap();
        }
        fs::write(install_dir.join("foreign.txt"), b"keep root").unwrap();
        fs::write(install_dir.join("unlisted.txt"), b"keep unlisted").unwrap();
        fs::write(install_dir.join("cru/foreign.txt"), b"keep cru").unwrap();

        delete_install_dir_blocking(&install_dir).unwrap();

        for relative in legacy {
            assert!(!install_dir.join(relative).exists(), "{relative} remains");
        }
        assert!(!install_dir.join(INSTALL_MARKER).exists());
        assert!(!install_dir.join("uninstall.exe").exists());
        assert_eq!(
            fs::read(install_dir.join("foreign.txt")).unwrap(),
            b"keep root"
        );
        assert_eq!(
            fs::read(install_dir.join("unlisted.txt")).unwrap(),
            b"keep unlisted"
        );
        assert_eq!(
            fs::read(install_dir.join("cru/foreign.txt")).unwrap(),
            b"keep cru"
        );
    }

    #[test]
    fn installer_safety_invalid_manifest_is_preserved_and_blocks_deletion() {
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("install");
        fs::create_dir(&install_dir).unwrap();
        fs::write(install_dir.join(INSTALL_MARKER), b"Kvant").unwrap();
        fs::write(install_dir.join("kv-agent.exe"), b"agent").unwrap();
        fs::write(install_dir.join("unlisted.txt"), b"keep").unwrap();
        let invalid = b"../foreign.txt\nunlisted.txt\n";
        fs::write(install_dir.join(INSTALL_MANIFEST), invalid).unwrap();

        assert!(delete_install_dir_blocking(&install_dir).is_err());
        assert_eq!(
            fs::read(install_dir.join("kv-agent.exe")).unwrap(),
            b"agent"
        );
        assert_eq!(fs::read(install_dir.join("unlisted.txt")).unwrap(), b"keep");
        assert_eq!(
            fs::read(install_dir.join(format!("{INSTALL_MANIFEST}.broken"))).unwrap(),
            invalid
        );
        assert!(!install_dir.join(INSTALL_MANIFEST).exists());
    }

    #[test]
    fn installer_safety_empty_install_directory_is_removed() {
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("install");
        fs::create_dir_all(install_dir.join("cru/nested")).unwrap();
        fs::write(install_dir.join(INSTALL_MARKER), b"Kvant").unwrap();
        fs::write(
            install_dir.join(INSTALL_MANIFEST),
            b"kv-agent.exe\ncru/nested/Info.txt\n",
        )
        .unwrap();
        fs::write(install_dir.join("kv-agent.exe"), b"agent").unwrap();
        fs::write(install_dir.join("cru/nested/Info.txt"), b"info").unwrap();
        fs::write(install_dir.join("uninstall.exe"), b"uninstaller").unwrap();

        delete_install_dir_blocking(&install_dir).unwrap();

        assert!(!install_dir.exists());
    }

    #[test]
    fn installer_safety_listed_reparse_point_is_not_followed() {
        let temp = tempdir().unwrap();
        let install_dir = temp.path().join("install");
        let outside = temp.path().join("outside");
        fs::create_dir(&install_dir).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("foreign.txt"), b"keep outside").unwrap();
        fs::write(install_dir.join(INSTALL_MARKER), b"Kvant").unwrap();
        fs::write(install_dir.join(INSTALL_MANIFEST), b"linked\n").unwrap();
        create_junction(&outside, &install_dir.join("linked"));

        assert!(delete_install_dir_blocking(&install_dir).is_err());

        assert_eq!(
            fs::read(outside.join("foreign.txt")).unwrap(),
            b"keep outside"
        );
        assert!(
            fs::symlink_metadata(install_dir.join("linked"))
                .unwrap()
                .file_attributes()
                & FILE_ATTRIBUTE_REPARSE_POINT
                != 0
        );
    }

    #[test]
    fn installer_safety_path_hex_roundtrips_cyrillic_and_spaces() {
        let path = Path::new(r"C:\Users\Тест\Kvant App");
        let encoded = encode_install_path_hex(path);

        assert_eq!(decode_install_path_hex(&encoded).unwrap(), path);
        assert_eq!(encode_install_path_hex(Path::new("A ")), "41002000");
        assert!(decode_install_path_hex("4100200").is_err());
        assert!(decode_install_path_hex("zz00").is_err());
        assert!(decode_install_path_hex("0000").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn installer_safety_deferred_helper_is_locked_after_creation() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let temp = tempdir().unwrap();
        let helper = temp.path().join("helper.exe");
        let lock = create_locked_helper(&helper).unwrap();
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&helper)
            .is_err());
        drop(lock);
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .open(&helper)
            .is_ok());
    }

    #[test]
    fn installer_safety_worker_status_does_not_follow_temp_link() {
        let temp = tempdir().unwrap();
        let outside = temp.path().join("outside.bin");
        let status = temp.path().join("status.json");
        fs::write(&outside, b"keep").unwrap();
        fs::hard_link(&outside, status.with_extension("json.tmp")).unwrap();

        write_status(
            &status,
            &WorkerStatus {
                done: true,
                ok: true,
                ..Default::default()
            },
        );

        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert!(fs::read_to_string(&status).unwrap().contains("\"ok\":true"));
    }

    #[test]
    fn installer_safety_worker_dir_rejects_existing_path() {
        let dir = std::env::temp_dir().join(format!("kvant-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let marker = dir.join("keep.txt");
        fs::write(&marker, b"keep").unwrap();

        assert!(WorkerFiles::new().is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_safety_worker_options_hex_roundtrips() {
        let json = r#"{"path":"C:\\Users\\Тест\\Kvant App","scope":"machine"}"#;
        let encoded = encode_text_hex(json);
        assert_eq!(decode_text_hex(&encoded).unwrap(), json);
        assert!(decode_text_hex("zz00").is_err());
    }

    #[test]
    fn installer_safety_deferred_helper_uses_direct_arguments() {
        let install_dir = Path::new(r"C:\Users\Тест\Kvant App");
        let encoded = encode_install_path_hex(install_dir);
        let args = deferred_delete_args(&encoded, 4321);

        assert_eq!(args[0], DELETE_INSTALL_DIR);
        assert_eq!(args[1], encoded);
        assert_eq!(args[2], "4321");
        assert!(!args.join(" ").contains(install_dir.to_str().unwrap()));
    }
}
