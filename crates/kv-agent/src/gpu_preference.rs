use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use kv_core::ipc::GpuPreference;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

use crate::registry_read;

const KEY: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";

pub fn get(path: &Path) -> anyhow::Result<GpuPreference> {
    let path = validated_exe_path(path)?;
    let name = path.display().to_string();
    let value = crate::registry_read::try_read_string(HKEY_CURRENT_USER, KEY, &name)
        .context("не удалось прочитать настройку GPU")?
        .unwrap_or_default();
    Ok(preference_from_directives(&value))
}

pub fn set(path: &Path, preference: GpuPreference) -> anyhow::Result<()> {
    let path = validated_exe_path(path)?;
    let name = path.display().to_string();
    let previous = registry_read::try_read_string(HKEY_CURRENT_USER, KEY, &name)
        .context("не удалось прочитать настройку GPU")?;
    let next = with_gpu_preference(previous.as_deref(), preference);

    let key = wide(KEY);
    let value_name = wide(&name);
    let mut handle = HKEY::default();
    // SAFETY: имена — живые строки с нулём, дескриптор закрывается ниже.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut handle,
            None,
        )
    };
    if created != ERROR_SUCCESS {
        return Err(win32(created)).context("не удалось открыть настройки GPU Windows");
    }

    let result = (|| -> anyhow::Result<()> {
        if let Err(problem) = write_raw(handle, &value_name, next.as_deref()) {
            if let Err(rollback) = write_raw(handle, &value_name, previous.as_deref()) {
                bail!("{problem:#}; откат не удался: {rollback:#}");
            }
            return Err(problem);
        }
        Ok(())
    })();

    // SAFETY: ключ успешно открыт этой функцией.
    unsafe {
        let _ = RegCloseKey(handle);
    }
    result
}

fn validated_exe_path(path: &Path) -> anyhow::Result<PathBuf> {
    if !path.is_absolute() {
        bail!("путь к игре должен быть абсолютным");
    }
    if !path.is_file() {
        bail!("файл игры не найден");
    }
    let is_exe = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("exe"))
        .unwrap_or(false);
    if !is_exe {
        bail!("выбор GPU доступен только для .exe");
    }
    let name = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("путь содержит недопустимые символы"))?;
    if name.contains('\0') || name.encode_utf16().count() > 16_383 {
        bail!("путь к игре слишком длинный");
    }
    Ok(path.to_path_buf())
}

fn preference_from_directives(value: &str) -> GpuPreference {
    for directive in value.split_inclusive(';') {
        let Some((name, setting)) = directive.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("GpuPreference") {
            return match setting.trim().trim_end_matches(';').trim() {
                "1" => GpuPreference::PowerSaving,
                "2" => GpuPreference::HighPerformance,
                _ => GpuPreference::Auto,
            };
        }
    }
    GpuPreference::Auto
}

fn with_gpu_preference(current: Option<&str>, preference: GpuPreference) -> Option<String> {
    let current = current.unwrap_or("");
    let has_gpu = current.split_inclusive(';').any(|directive| {
        directive
            .split_once('=')
            .map(|(name, _)| name.trim().eq_ignore_ascii_case("GpuPreference"))
            .unwrap_or(false)
    });
    let code = match preference {
        GpuPreference::Auto => return remove_gpu_directive(current),
        GpuPreference::PowerSaving => "GpuPreference=1;",
        GpuPreference::HighPerformance => "GpuPreference=2;",
    };
    if !has_gpu {
        return Some(format!("{code}{current}"));
    }

    let mut output = String::new();
    let mut written = false;
    for directive in current.split_inclusive(';') {
        let is_gpu = directive
            .split_once('=')
            .map(|(name, _)| name.trim().eq_ignore_ascii_case("GpuPreference"))
            .unwrap_or(false);
        if is_gpu {
            if !written {
                output.push_str(code);
                written = true;
            }
        } else {
            output.push_str(directive);
        }
    }
    Some(output)
}

fn remove_gpu_directive(current: &str) -> Option<String> {
    let output: String = current
        .split_inclusive(';')
        .filter(|directive| {
            !directive
                .split_once('=')
                .map(|(name, _)| name.trim().eq_ignore_ascii_case("GpuPreference"))
                .unwrap_or(false)
        })
        .collect();
    (!output.trim().is_empty()).then_some(output)
}

fn write_raw(handle: HKEY, name: &[u16], value: Option<&str>) -> anyhow::Result<()> {
    let Some(value) = value else {
        // SAFETY: ключ открыт вызывающей функцией, имя живёт до вызова.
        let status = unsafe { RegDeleteValueW(handle, PCWSTR(name.as_ptr())) };
        return if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(win32(status)).context("не удалось убрать настройку GPU")
        };
    };

    let value: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: ключ и оба буфера живут до вызова, длина задана в байтах.
    let status = unsafe {
        RegSetValueExW(
            handle,
            PCWSTR(name.as_ptr()),
            None,
            REG_SZ,
            Some(std::slice::from_raw_parts(
                value.as_ptr().cast(),
                value.len() * 2,
            )),
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32(status)).context("не удалось записать настройку GPU")
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win32(status: windows::Win32::Foundation::WIN32_ERROR) -> std::io::Error {
    std::io::Error::from_raw_os_error(status.0 as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn директива_добавляется_не_затрагивая_остальные() {
        assert_eq!(
            with_gpu_preference(Some("VRROptimizeEnable=0;"), GpuPreference::HighPerformance)
                .as_deref(),
            Some("GpuPreference=2;VRROptimizeEnable=0;")
        );
    }

    #[test]
    fn директива_заменяется_без_дубликатов() {
        assert_eq!(
            with_gpu_preference(
                Some("VRROptimizeEnable=0;GpuPreference=1;gPUpReFeReNcE=1;"),
                GpuPreference::PowerSaving,
            )
            .as_deref(),
            Some("VRROptimizeEnable=0;GpuPreference=1;")
        );
    }

    #[test]
    fn авто_удаляет_только_gpu_директиву() {
        assert_eq!(
            with_gpu_preference(
                Some("GpuPreference=2;VRROptimizeEnable=0;"),
                GpuPreference::Auto
            )
            .as_deref(),
            Some("VRROptimizeEnable=0;")
        );
        assert_eq!(
            with_gpu_preference(Some("GpuPreference=2;"), GpuPreference::Auto),
            None
        );
    }

    #[test]
    fn существующее_значение_читается_регистронезависимо() {
        assert_eq!(
            preference_from_directives("VRROptimizeEnable=0;gpupreference=1;"),
            GpuPreference::PowerSaving
        );
        assert_eq!(
            preference_from_directives("GpuPreference=2;"),
            GpuPreference::HighPerformance
        );
        assert_eq!(
            preference_from_directives("GpuPreference=7;"),
            GpuPreference::Auto
        );
        assert_eq!(preference_from_directives(""), GpuPreference::Auto);
    }

    #[test]
    fn принимается_только_существующий_абсолютный_exe() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("game.exe");
        std::fs::write(&exe, b"test").unwrap();
        assert_eq!(validated_exe_path(&exe).unwrap(), exe);

        assert!(validated_exe_path(Path::new("game.exe")).is_err());
        assert!(validated_exe_path(&Path::new(&exe).with_extension("txt")).is_err());
        assert!(validated_exe_path(&root.path().join("missing.exe")).is_err());
        assert!(validated_exe_path(root.path()).is_err());
    }

    #[test]
    fn ошибка_чтения_не_затирает_значение_другого_типа() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("gpu-preference-wrong-type.exe");
        std::fs::write(&exe, b"test").unwrap();
        let value_name = exe.display().to_string();
        write_test_registry_dword(&value_name, 2);

        assert!(registry_read::try_read_string(HKEY_CURRENT_USER, KEY, &value_name).is_err());
        assert!(set(&exe, GpuPreference::HighPerformance).is_err());
        assert!(registry_read::try_read_string(HKEY_CURRENT_USER, KEY, &value_name).is_err());
        cleanup_registry_value(&value_name);
    }

    #[test]
    fn запись_авто_удаляет_созданное_значение() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("gpu-preference-test.exe");
        std::fs::write(&exe, b"test").unwrap();
        let value_name = exe.display().to_string();
        cleanup_registry_value(&value_name);

        set(&exe, GpuPreference::HighPerformance).unwrap();
        assert_eq!(get(&exe).unwrap(), GpuPreference::HighPerformance);
        assert_eq!(
            registry_read::read_string(HKEY_CURRENT_USER, KEY, &value_name).as_deref(),
            Some("GpuPreference=2;")
        );

        set(&exe, GpuPreference::Auto).unwrap();
        assert!(registry_read::read_string(HKEY_CURRENT_USER, KEY, &value_name).is_none());
        cleanup_registry_value(&value_name);
    }

    #[test]
    fn запись_сохраняет_чужие_директивы() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("gpu-preference-preserve-test.exe");
        std::fs::write(&exe, b"test").unwrap();
        let value_name = exe.display().to_string();
        write_test_registry_value(&value_name, "VRROptimizeEnable=0;");

        set(&exe, GpuPreference::PowerSaving).unwrap();
        assert_eq!(
            registry_read::read_string(HKEY_CURRENT_USER, KEY, &value_name).as_deref(),
            Some("GpuPreference=1;VRROptimizeEnable=0;")
        );
        cleanup_registry_value(&value_name);
    }

    fn cleanup_registry_value(name: &str) {
        let key = wide(KEY);
        let name = wide(name);
        let mut handle = HKEY::default();
        // SAFETY: строки живут до вызова, дескриптор принадлежит этой функции.
        let opened = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut handle,
                None,
            )
        };
        if opened == ERROR_SUCCESS {
            // SAFETY: ключ открыт выше.
            unsafe {
                let _ = RegDeleteValueW(handle, PCWSTR(name.as_ptr()));
                let _ = RegCloseKey(handle);
            }
        }
    }

    fn write_test_registry_dword(name: &str, value: u32) {
        use windows::Win32::System::Registry::{
            RegCreateKeyExW, RegSetValueExW, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
        };
        let key = wide(KEY);
        let name = wide(name);
        let mut handle = HKEY::default();
        // SAFETY: строки живут до вызовов, дескриптор закрывается ниже.
        let created = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut handle,
                None,
            )
        };
        assert_eq!(created, ERROR_SUCCESS);
        let written = unsafe {
            RegSetValueExW(
                handle,
                PCWSTR(name.as_ptr()),
                None,
                REG_DWORD,
                Some(&value.to_le_bytes()),
            )
        };
        assert_eq!(written, ERROR_SUCCESS);
        // SAFETY: ключ открыт выше.
        unsafe {
            let _ = RegCloseKey(handle);
        }
    }

    fn write_test_registry_value(name: &str, value: &str) {
        let key = wide(KEY);
        let name = wide(name);
        let value: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let mut handle = HKEY::default();
        // SAFETY: строки и буфер живут до вызовов, дескриптор закрывается ниже.
        let created = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut handle,
                None,
            )
        };
        assert_eq!(created, ERROR_SUCCESS);
        let written = unsafe {
            RegSetValueExW(
                handle,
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
            let _ = RegCloseKey(handle);
        }
    }
}
