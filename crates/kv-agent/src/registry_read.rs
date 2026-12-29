//! Чтение реестра для списков установленного.
//!
//! Запись правок живёт в `registry.rs`; здесь только чтение: какие приложения
//! NVIDIA установлены и где лежат игры.

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, KEY_READ, REG_ROUTINE_FLAGS,
    RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Строковое значение ветки. `None` — ключа или значения нет.
pub fn read_string(root: HKEY, path: &str, value: &str) -> Option<String> {
    try_read_string(root, path, value).ok().flatten()
}

/// Читает строку, различая отсутствие значения и ошибку доступа/типа.
pub fn try_read_string(root: HKEY, path: &str, value: &str) -> std::io::Result<Option<String>> {
    let path = wide(path);
    let value = wide(value);
    let flags = REG_ROUTINE_FLAGS(RRF_RT_REG_SZ.0 | RRF_RT_REG_EXPAND_SZ.0);

    let mut size = 0u32;
    // SAFETY: имена — живые строки с нулём; размер сначала запрашивается.
    let queried = unsafe {
        RegGetValueW(
            root,
            PCWSTR(path.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            None,
            Some(&mut size),
        )
    };
    if queried == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if queried != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(queried.0 as i32));
    }
    if size == 0 {
        return Ok(None);
    }

    let mut buffer = vec![0u8; size as usize];
    // SAFETY: буфер выделен под размер, который вернула система.
    let read = unsafe {
        RegGetValueW(
            root,
            PCWSTR(path.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if read == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if read != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(read.0 as i32));
    }

    let units: Vec<u16> = buffer[..size as usize]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&units)))
}

/// Имена подразделов. Пустой список — ветки нет.
pub fn subkeys(root: HKEY, path: &str) -> Vec<String> {
    let path = wide(path);
    let mut key = HKEY::default();
    // SAFETY: имя ветки — живая строка с нулём.
    let opened = unsafe { RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, KEY_READ, &mut key) };
    if opened != ERROR_SUCCESS {
        return Vec::new();
    }

    let mut names = Vec::new();
    for index in 0.. {
        let mut buffer = [0u16; 256];
        let mut length = buffer.len() as u32;
        // SAFETY: буфер на стеке, длина соответствует буферу.
        let status = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(buffer.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }

    // SAFETY: ключ открыт этой же функцией.
    unsafe {
        let _ = RegCloseKey(key);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    #[test]
    fn отсутствующее_значение_не_ломает_чтение() {
        assert!(read_string(HKEY_CURRENT_USER, r"Software\Kvant-Test-None", "нет").is_none());
        assert!(subkeys(HKEY_CURRENT_USER, r"Software\Kvant-Test-None").is_empty());
    }

    #[test]
    fn чтение_своего_значения() {
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, KEY_READ, KEY_WRITE,
            REG_OPTION_NON_VOLATILE, REG_SZ,
        };

        let path = wide(r"Software\Kvant-Test-Read");
        let mut key = HKEY::default();
        // SAFETY: ветка создаётся в тестовой ветке пользователя.
        let created = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
        };
        assert_eq!(created, ERROR_SUCCESS);

        let name = wide("Проверка");
        let value: Vec<u16> = "значение"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: ключ и данные живые.
        let written = unsafe {
            RegSetValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                REG_SZ,
                Some(std::slice::from_raw_parts(
                    value.as_ptr().cast(),
                    value.len() * 2,
                )),
            )
        };
        assert_eq!(written, ERROR_SUCCESS);
        // SAFETY: ключ открыт выше.
        unsafe {
            let _ = RegCloseKey(key);
        }

        assert_eq!(
            read_string(HKEY_CURRENT_USER, r"Software\Kvant-Test-Read", "Проверка").as_deref(),
            Some("значение")
        );
        assert_eq!(
            subkeys(HKEY_CURRENT_USER, r"Software")
                .iter()
                .any(|n| n == "Kvant-Test-Read"),
            true
        );

        // Убираем тестовую ветку.
        let _ = std::process::Command::new("reg")
            .args(["delete", r"HKCU\Software\Kvant-Test-Read", "/f"])
            .output();
    }
}
