//! Применение правок реестра к установленному драйверу.
//!
//! Правки описаны в [`kv_driver::customization`]: там же лежит уровень
//! опасности и то, что именно меняется. Здесь — только запись в реестр.
//!
//! ## Почему пути относительные
//!
//! В каталоге путь записан как `SYSTEM\CurrentControlSet\Services\…`, без
//! префикса `HKEY_LOCAL_MACHINE`. Все такие правки живут в `HKLM` — это
//! позволяет агенту проверять список и отсекать то, что писать нельзя.

use anyhow::{bail, Context, Result};

/// Включает прерывания MSI для видеокарты.
///
/// Значения взяты из самого драйвера: в `nv_dispi.inf` есть секция
/// `nv_msiSupport_addreg`, которая пишет то же самое в ветку адаптера при
/// установке. Мы пишем их после установки — так подпись драйвера не
/// затрагивается и переподпись не нужна.
#[cfg(windows)]
fn enable_msi() -> Result<bool> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE,
        REG_BINARY, REG_DWORD, REG_OPTION_NON_VOLATILE,
    };

    /// Класс видеоадаптеров: в нём лежат ветки всех установленных карт.
    const CLASS_KEY: &str =
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

    /// Ветка адаптера, в которой пишутся настройки прерываний.
    const MSI_KEY: &str = "Interrupt Management\\MessageSignaledInterruptProperties";

    /// Пустые 16 байт: так выглядит «структура прерываний» без данных.
    fn empty_block() -> Vec<u8> {
        vec![0u8; 16]
    }

    // Открываем ветку класса и перебираем установленные адаптеры.
    let class_w = wide(CLASS_KEY);
    let mut class = HKEY::default();
    // SAFETY: указатели настоящие, ключ закрывается в конце функции.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(class_w.as_ptr()),
            None,
            KEY_READ,
            &mut class,
        )
    };
    if opened != ERROR_SUCCESS {
        anyhow::bail!("не удалось открыть ветку видеоадаптеров");
    }

    let mut done = false;
    for index in 0..32u32 {
        let subkey = format!("{index:04}");
        let subkey_w = wide(&subkey);

        let mut adapter = HKEY::default();
        // SAFETY: указатели настоящие.
        let opened = unsafe {
            RegOpenKeyExW(
                class,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_READ | KEY_WRITE,
                &mut adapter,
            )
        };
        if opened != ERROR_SUCCESS {
            continue;
        }

        // Только видеокарты NVIDIA: у встроенной графики другой набор
        // значений и другой смысл.
        let mut size = 0u32;
        // SAFETY: указатели настоящие, размер запрашивается первым.
        let queried = unsafe {
            windows::Win32::System::Registry::RegQueryValueExW(
                adapter,
                PCWSTR(wide("ProviderName").as_ptr()),
                None,
                None,
                None,
                Some(&mut size),
            )
        };
        let mut is_nvidia = false;
        if queried == ERROR_SUCCESS && size > 0 {
            let mut buffer = vec![0u8; size as usize];
            // SAFETY: буфер выделен под нужный размер.
            let read = unsafe {
                windows::Win32::System::Registry::RegQueryValueExW(
                    adapter,
                    PCWSTR(wide("ProviderName").as_ptr()),
                    None,
                    None,
                    Some(buffer.as_mut_ptr()),
                    Some(&mut size),
                )
            };
            if read == ERROR_SUCCESS {
                let text = String::from_utf16_lossy(
                    &buffer[..size as usize]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect::<Vec<u16>>(),
                );
                is_nvidia = text.to_lowercase().contains("nvidia");
            }
        }

        if is_nvidia {
            // Создаём ветку настроек прерываний и пишем значения.
            let msi_w = wide(MSI_KEY);
            let mut msi = HKEY::default();
            // SAFETY: указатели настоящие.
            let created = unsafe {
                RegCreateKeyExW(
                    adapter,
                    PCWSTR(msi_w.as_ptr()),
                    None,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    None,
                    &mut msi,
                    None,
                )
            };
            if created == ERROR_SUCCESS {
                let mut ok = true;
                let parent_w = wide("Interrupt Management");
                let mut parent = HKEY::default();
                // SAFETY: указатели настоящие.
                let created = unsafe {
                    RegCreateKeyExW(
                        adapter,
                        PCWSTR(parent_w.as_ptr()),
                        None,
                        None,
                        REG_OPTION_NON_VOLATILE,
                        KEY_WRITE,
                        None,
                        &mut parent,
                        None,
                    )
                };
                if created == ERROR_SUCCESS {
                    let block = empty_block();
                    let empty = wide("");
                    // SAFETY: ключи открыты на запись, буферы живут до вызова.
                    for (handle, label) in [(parent, "Interrupt Management"), (msi, "MSI")] {
                        if let Err(error) =
                            unsafe { set_handle_value(handle, &empty, REG_BINARY, &block) }
                        {
                            ok = false;
                            tracing::warn!(branch = label, error = %error, "MSI: запись не удалась");
                        }
                    }
                    // SAFETY: ключ открыт здесь же.
                    unsafe {
                        let _ = RegCloseKey(parent);
                    }
                } else {
                    ok = false;
                }

                for (name, value) in [("MSISupported", 1u32), ("MessageNumberLimit", 1u32)] {
                    let name_w = wide(name);
                    // SAFETY: ключ открыт на запись, значение — четыре байта.
                    if let Err(error) =
                        unsafe { set_handle_value(msi, &name_w, REG_DWORD, &value.to_ne_bytes()) }
                    {
                        ok = false;
                        tracing::warn!(name, error = %error, "MSI: запись не удалась");
                    }
                }
                // SAFETY: ключ открыт здесь же.
                unsafe {
                    let _ = RegCloseKey(msi);
                }
                done = ok;
            }
        }

        // SAFETY: ключ открыт здесь же.
        unsafe {
            let _ = RegCloseKey(adapter);
        }
    }

    // SAFETY: ключ открыт здесь же.
    unsafe {
        let _ = RegCloseKey(class);
    }
    Ok(done)
}

pub fn encode_registry_config(config: &kv_core::config::Config) -> Result<String> {
    let json = serde_json::to_vec(config).context("не удалось подготовить правки реестра")?;
    let mut encoded = String::with_capacity(json.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in json {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(encoded)
}

pub fn decode_registry_config(encoded: &str) -> Result<kv_core::config::Config> {
    if encoded.len() % 2 != 0 || !encoded.is_ascii() {
        bail!("некорректные параметры правок реестра");
    }
    let mut json = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("некорректные параметры правок реестра"))?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("некорректные параметры правок реестра"))?;
        json.push(((high << 4) | low) as u8);
    }
    serde_json::from_slice(&json).context("не удалось прочитать параметры правок реестра")
}

/// Применяет включённые правки.
///
/// Выключенные пропускаются молча: пользователь снял галочку, и это не
/// ошибка. Ошибка — только тогда, когда ветка есть, а запись в неё не
/// удалась.
#[cfg(windows)]
pub fn apply(config: &kv_core::config::Config) -> Result<Applied> {
    // Правки берём из каталога: включённость определяется конфигом, а новые
    // правки работают сразу, даже если их ещё нет в конфиге.
    let tweaks: Vec<kv_driver::customization::Customization> =
        kv_driver::customization::enabled_tweaks(config)
            .into_iter()
            .filter(|t| t.target == kv_core::ipc::Target::Registry)
            .collect();

    let mut applied = Applied::default();

    // MSI — особый случай: значения пишутся в ветку каждой видеокарты, а не
    // по фиксированному пути, поэтому общий обход их не годится.
    if tweaks.iter().any(|t| t.id == "enable-msi") {
        match enable_msi() {
            Ok(true) => applied.succeeded.push("enable-msi".to_string()),
            Ok(false) => tracing::warn!("видеокарта NVIDIA не найдена — MSI не включён"),
            Err(e) => {
                tracing::warn!(error = %e, "MSI не включён");
                applied.failed.push("enable-msi".to_string());
            }
        }
    }

    for tweak in tweaks {
        if tweak.id == "enable-msi" {
            continue;
        }
        let Some(name) = &tweak.value_name else {
            tracing::warn!(id = %tweak.id, "у правки нет имени значения — пропускаем");
            continue;
        };
        let Some(kind) = &tweak.value_type else {
            continue;
        };
        let Some(data) = &tweak.value_data else {
            continue;
        };

        // Путь должен быть относительным внутри HKLM. Иначе правку из
        // конфига можно было бы использовать, чтобы писать куда угодно.
        if !is_safe_path(&tweak.subject) {
            tracing::warn!(id = %tweak.id, path = %tweak.subject, "путь вне HKLM — пропускаем");
            continue;
        }

        let (value_type, bytes) = encode_value(kind, data);
        let snapshot = match read_registry_value(&tweak.subject, name) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(id = %tweak.id, error = %error, "не удалось сохранить прежнее значение");
                applied.failed.push(tweak.id.clone());
                continue;
            }
        };
        match write_registry_value(&tweak.subject, name, value_type, &bytes) {
            Ok(()) => applied.succeeded.push(tweak.id.clone()),
            Err(error) => {
                tracing::warn!(id = %tweak.id, error = %error, "правка не записалась");
                if let Err(rollback) = restore_registry_value(&tweak.subject, name, snapshot) {
                    tracing::error!(id = %tweak.id, error = %rollback, "не удалось откатить значение");
                }
                applied.failed.push(tweak.id.clone());
            }
        }
    }

    Ok(applied)
}

#[cfg(not(windows))]
pub fn apply(_config: &kv_core::config::Config) -> Result<Applied> {
    anyhow::bail!("правки реестра поддерживаются только на Windows")
}

/// Итог применения правок.
#[derive(Debug, Clone, Default)]
pub struct Applied {
    pub succeeded: Vec<String>,
    pub failed: Vec<String>,
}

impl Applied {
    /// Человекочитаемая сводка для интерфейса.
    pub fn summary(&self) -> String {
        if self.failed.is_empty() {
            format!("применено правок: {}", self.succeeded.len())
        } else {
            format!(
                "применено {}, не удалось {}",
                self.succeeded.len(),
                self.failed.len()
            )
        }
    }
}

pub async fn apply_elevated(config: &kv_core::config::Config) -> Result<Applied> {
    let config = config.clone();
    tokio::task::spawn_blocking(move || apply_elevated_blocking(&config))
        .await
        .context("задача правок реестра не завершилась")?
}

#[cfg(windows)]
fn apply_elevated_blocking(config: &kv_core::config::Config) -> Result<Applied> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{
        IsUserAnAdmin, ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let tweaks: Vec<_> = kv_driver::customization::enabled_tweaks(config)
        .into_iter()
        .filter(|tweak| tweak.target == kv_core::ipc::Target::Registry)
        .collect();
    if tweaks.is_empty() {
        return Ok(Applied::default());
    }
    if unsafe { IsUserAnAdmin() }.as_bool() {
        return apply(config);
    }

    let encoded = encode_registry_config(config)?;
    let executable = std::env::current_exe().context("не удалось определить путь к агенту")?;
    let file = HSTRING::from(executable.to_string_lossy().as_ref());
    let parameters = HSTRING::from(format!("apply-registry {encoded}"));
    let operation = HSTRING::from("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: windows::core::PCWSTR(operation.as_ptr()),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: windows::core::PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
        .context("не удалось запросить права администратора для правок реестра")?;
    let process = info.hProcess;
    if process.is_invalid() {
        bail!("Windows не вернула процесс правок реестра");
    }
    let wait = unsafe { WaitForSingleObject(process, INFINITE) };
    if wait != WAIT_OBJECT_0 {
        let error = std::io::Error::last_os_error();
        unsafe {
            let _ = CloseHandle(process);
        }
        bail!("не удалось дождаться правок реестра: {error}");
    }
    let mut exit_code = 0u32;
    let result = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    unsafe {
        let _ = CloseHandle(process);
    }
    result.context("не удалось получить результат правок реестра")?;
    if exit_code != 0 {
        bail!("правки реестра не применились (код {exit_code})");
    }
    Ok(Applied {
        succeeded: tweaks.into_iter().map(|tweak| tweak.id).collect(),
        failed: Vec::new(),
    })
}

#[cfg(not(windows))]
fn apply_elevated_blocking(config: &kv_core::config::Config) -> Result<Applied> {
    apply(config)
}

/// Путь внутри `HKLM` — единственное место, куда пишем.
#[cfg(windows)]
fn is_safe_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with(r"HKEY") || path.contains("..") {
        return false;
    }
    path.starts_with(r"SYSTEM\")
        || path.starts_with(r"SOFTWARE\")
        || path == "SYSTEM"
        || path == "SOFTWARE"
}

#[cfg(windows)]
unsafe fn set_handle_value(
    handle: windows::Win32::System::Registry::HKEY,
    name: &[u16],
    kind: windows::Win32::System::Registry::REG_VALUE_TYPE,
    data: &[u8],
) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::RegSetValueExW;

    // SAFETY: handle открыт на запись, name и data живут до конца вызова.
    let status = unsafe { RegSetValueExW(handle, PCWSTR(name.as_ptr()), None, kind, Some(data)) };
    if status != ERROR_SUCCESS {
        anyhow::bail!("RegSetValueExW вернул код {}", status.0);
    }
    Ok(())
}

#[cfg(windows)]
fn read_registry_value(
    subject: &str,
    name: &str,
) -> Result<Option<(windows::Win32::System::Registry::REG_VALUE_TYPE, Vec<u8>)>> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };

    let mut handle = HKEY::default();
    // SAFETY: строки живут до конца вызова, handle — единственный out-параметр.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide(subject).as_ptr()),
            None,
            KEY_READ,
            &mut handle,
        )
    };
    if opened == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if opened != ERROR_SUCCESS {
        anyhow::bail!("не удалось открыть ветку {subject}: код {}", opened.0);
    }

    let result = (|| -> Result<_> {
        let name_w = wide(name);
        let mut size = 0u32;
        // SAFETY: handle открыт, name_w жив; первый вызов запрашивает размер.
        let queried = unsafe {
            RegQueryValueExW(
                handle,
                PCWSTR(name_w.as_ptr()),
                None,
                None,
                None,
                Some(&mut size),
            )
        };
        if queried == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if queried != ERROR_SUCCESS {
            anyhow::bail!("не удалось прочитать {name}: код {}", queried.0);
        }
        let mut kind = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
        let mut data = vec![0u8; size as usize];
        // SAFETY: буфер имеет размер, возвращённый первым вызовом.
        let read = unsafe {
            RegQueryValueExW(
                handle,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if read != ERROR_SUCCESS {
            anyhow::bail!("не удалось прочитать {name}: код {}", read.0);
        }
        data.truncate(size as usize);
        Ok(Some((kind, data)))
    })();
    // SAFETY: ключ открыт этим вызовом.
    unsafe {
        let _ = RegCloseKey(handle);
    }
    result
}

#[cfg(windows)]
fn write_registry_value(
    subject: &str,
    name: &str,
    kind: windows::Win32::System::Registry::REG_VALUE_TYPE,
    data: &[u8],
) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE,
    };

    let mut handle = HKEY::default();
    // SAFETY: строки живут до конца вызова, handle — единственный out-параметр.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide(subject).as_ptr()),
            None,
            KEY_WRITE,
            &mut handle,
        )
    };
    if opened != ERROR_SUCCESS {
        anyhow::bail!(
            "не удалось открыть ветку {subject} для записи: код {}",
            opened.0
        );
    }
    let name_w = wide(name);
    // SAFETY: handle открыт на запись, name_w и data живут до конца вызова.
    let result = unsafe { set_handle_value(handle, &name_w, kind, data) };
    // SAFETY: ключ открыт этим вызовом.
    unsafe {
        let _ = RegCloseKey(handle);
    }
    result
}

#[cfg(windows)]
fn restore_registry_value(
    subject: &str,
    name: &str,
    snapshot: Option<(windows::Win32::System::Registry::REG_VALUE_TYPE, Vec<u8>)>,
) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE,
    };

    let mut handle = HKEY::default();
    // SAFETY: строки живут до конца вызова, handle — единственный out-параметр.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide(subject).as_ptr()),
            None,
            KEY_WRITE,
            &mut handle,
        )
    };
    if opened != ERROR_SUCCESS {
        anyhow::bail!(
            "не удалось открыть ветку {subject} для отката: код {}",
            opened.0
        );
    }
    let name_w = wide(name);
    let result = if let Some((kind, data)) = snapshot {
        // SAFETY: handle открыт на запись, name_w и data живут до конца вызова.
        unsafe { set_handle_value(handle, &name_w, kind, &data) }
    } else {
        // SAFETY: handle открыт на запись, name_w жив до конца вызова.
        let status = unsafe { RegDeleteValueW(handle, PCWSTR(name_w.as_ptr())) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            anyhow::bail!("не удалось удалить {name} при откате: код {}", status.0)
        }
    };
    // SAFETY: ключ открыт этим вызовом.
    unsafe {
        let _ = RegCloseKey(handle);
    }
    result
}

/// Кодирует значение в байты по типу из каталога.
#[cfg(windows)]
fn encode_value(
    kind: &str,
    data: &str,
) -> (windows::Win32::System::Registry::REG_VALUE_TYPE, Vec<u8>) {
    use windows::Win32::System::Registry::{REG_DWORD, REG_QWORD, REG_SZ};

    match kind.to_ascii_lowercase().as_str() {
        "qword" => (
            REG_QWORD,
            data.parse::<u64>().unwrap_or(0).to_le_bytes().to_vec(),
        ),
        "string" => {
            let mut wide: Vec<u16> = data.encode_utf16().collect();
            wide.push(0);
            let bytes: Vec<u8> = wide.iter().flat_map(|c| c.to_le_bytes()).collect();
            (REG_SZ, bytes)
        }
        // `dword` — значение по умолчанию: все правки каталога числовые.
        _ => (
            REG_DWORD,
            data.parse::<u32>().unwrap_or(0).to_le_bytes().to_vec(),
        ),
    }
}

/// Строка в UTF-16 с завершающим нулём.
#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_config_hex_roundtrips() {
        let config = kv_core::config::Config::default();
        let encoded = encode_registry_config(&config).unwrap();
        assert_eq!(decode_registry_config(&encoded).unwrap(), config);
        assert!(decode_registry_config("zz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn путь_должен_быть_внутри_hklm() {
        // Каталог не должен позволять писать за пределы HKLM.
        assert!(is_safe_path(
            r"SYSTEM\CurrentControlSet\Services\NvTelemetryContainer"
        ));
        assert!(is_safe_path(
            r"SOFTWARE\NVIDIA Corporation\Global\Telemetry"
        ));

        assert!(
            !is_safe_path(r"HKCU\Software\NVIDIA"),
            "HKCU вне разрешённого"
        );
        assert!(!is_safe_path(""), "пустой путь");
    }

    #[cfg(windows)]
    #[test]
    fn значения_кодируются_по_типу() {
        let (kind, bytes) = encode_value("dword", "4");
        assert_eq!(bytes, vec![4, 0, 0, 0]);
        assert_eq!(kind, windows::Win32::System::Registry::REG_DWORD);

        let (_, bytes) = encode_value("qword", "1");
        assert_eq!(bytes.len(), 8);

        let (_, bytes) = encode_value("string", "да");
        assert_eq!(bytes.len(), 6, "два символа и завершающий ноль");
    }

    /// Правка, которой нет в каталоге, просто игнорируется.
    ///
    /// Проверяется без записи в реестр: конфиг мог достаться от более новой
    /// версии программы, и молча ломать установку из-за этого нельзя.
    #[test]
    fn неизвестная_правка_не_ломает_применение() {
        let mut config = kv_core::config::Config::default();
        config
            .driver
            .registry_tweaks
            .push(kv_core::config::RegistryTweak {
                id: "нет-такой".into(),
                enabled: true,
            });

        let enabled = kv_driver::customization::enabled_tweaks(&config);
        assert!(
            enabled.iter().all(|t| t.id != "нет-такой"),
            "неизвестная правка не должна попадать в применение"
        );
    }

    #[test]
    fn сводка_различает_успех_и_ошибку() {
        let ok = Applied {
            succeeded: vec!["a".into(), "b".into()],
            failed: vec![],
        };
        assert_eq!(ok.summary(), "применено правок: 2");

        let partly = Applied {
            succeeded: vec!["a".into()],
            failed: vec!["b".into()],
        };
        assert!(partly.summary().contains("не удалось 1"));
    }
}
