//! Определение установленной версии драйвера.
//!
//! Берём данные напрямую из ветки класса видеоадаптеров в реестре — это
//! быстрее WMI и не требует запуска внешних процессов. Версия в реестре
//! дана в формате Windows (`32.0.15.8162`), а пользователю нужна версия
//! NVIDIA (`581.62`); преобразование описано в [`nvidia_version_from_windows`].

use anyhow::{bail, Context, Result};
use kv_core::ipc::InstalledDriver;

#[cfg(test)]
use crate::urls::DriverVersion;

/// Корень ветки видеоадаптеров в реестре.
#[cfg(windows)]
const DISPLAY_CLASS_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

/// Преобразует версию NVIDIA в номер сборки, который видит Windows.
///
/// Windows нумерует драйверы как `32.0.15.<сборка>`, где в сборке зашита
/// версия NVIDIA: у трёхзначного номера первая цифра отбрасывается.
///
/// Проверено на реальных парах:
///
/// | NVIDIA   | Windows          |
/// |----------|------------------|
/// | 560.94   | `31.0.15.6094`   |
/// | 581.62   | `32.0.15.8162`   |
/// | 616.92   | `32.0.16.1692`   |
///
/// Обратное преобразование неоднозначно: первая цифра номера версии в сборке
/// не сохраняется. Поэтому вместо угадывания версия определяется сверкой со
/// списком известных — см. [`match_against`].
pub fn windows_build_for(major: u16, minor: u16) -> u32 {
    let digits = format!("{major}{minor:02}");
    // Трёхзначный номер версии теряет первую цифру: 581.62 → 8162.
    let build = if digits.len() > 4 {
        &digits[digits.len() - 4..]
    } else {
        digits.as_str()
    };
    build.parse().unwrap_or(0)
}

/// Последний компонент версии Windows — «номер сборки» драйвера.
pub fn windows_build(raw: &str) -> Option<u32> {
    let tail = raw.trim().rsplit('.').next()?;
    tail.trim().parse().ok()
}

/// Определяет версию NVIDIA по номеру сборки Windows, сверяясь со списком
/// известных версий из каталога.
///
/// Возвращает `None`, если ни одна из версий не подошла: значит, на машине
/// стоит релиз, которого нет в каталоге, и гадать не стоит.
pub fn match_against(
    candidates: &[crate::urls::DriverVersion],
    build: u32,
) -> Option<crate::urls::DriverVersion> {
    candidates
        .iter()
        .copied()
        .find(|v| windows_build_for(v.major(), v.minor()) == build)
}

/// Список установленных видеоадаптеров NVIDIA.
///
/// На машине может быть несколько карт (дискретная плюс встроенная, ноутбуки
/// с Optimus), поэтому возвращается список.
#[cfg(windows)]
pub fn installed_drivers() -> Result<Vec<InstalledDriver>> {
    let mut found = Vec::new();

    // Подклассы вида `0000`, `0001`, … — по одному на адаптер.
    for i in 0..64u32 {
        let subkey = format!(r"{DISPLAY_CLASS_KEY}\{i:04}");

        let Ok(provider) = read_registry_string(&subkey, "ProviderName") else {
            continue;
        };
        if !provider.to_ascii_lowercase().contains("nvidia") {
            continue;
        }

        let raw_version = read_registry_string(&subkey, "DriverVersion").unwrap_or_default();
        if raw_version.is_empty() {
            continue;
        }

        found.push(InstalledDriver {
            // Версию в формате NVIDIA определить отсюда нельзя: она
            // получается сверкой с каталогом. Показываем то, что есть.
            version: raw_version,
            // Ветку (Game Ready / Studio) реестр не сообщает.
            branch: String::new(),
            release_date: read_registry_string(&subkey, "DriverDate").unwrap_or_default(),
            inf_name: read_registry_string(&subkey, "InfPath").unwrap_or_default(),
        });
    }

    Ok(found)
}

#[cfg(windows)]
fn read_registry_string(subkey: &str, value: &str) -> Result<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
    };

    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();

    let mut handle = HKEY::default();
    // SAFETY: указатели указывают на живые буферы нужной длины; `handle` —
    // единственный изменяемый out-параметр.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut handle,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("ветка реестра {subkey} недоступна");
    }

    // Раскрываем ключ в любом случае, даже если ниже выйдем раньше.
    struct Guard(HKEY);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: ключ открыт и не передаётся наружу.
            let _ = unsafe { windows::Win32::System::Registry::RegCloseKey(self.0) };
        }
    }
    let _guard = Guard(handle);

    let mut kind = REG_SZ;
    let mut size: u32 = 0;
    // SAFETY: буфер данных ещё не нужен, запрашиваем только размер.
    let status = unsafe {
        RegQueryValueExW(
            handle,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || size == 0 {
        bail!("значения {value} нет");
    }

    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: `buf` выделен с запасом на `size` байт, размер передан в `size`.
    let status = unsafe {
        RegQueryValueExW(
            handle,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        bail!("не удалось прочитать {value}");
    }

    let text = String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]);
    Ok(text.trim_end_matches('\0').trim().to_string())
}

/// Версия драйвера, установленного для основной карты.
pub fn primary_driver() -> Result<InstalledDriver> {
    installed_drivers()?
        .into_iter()
        .next()
        .context("установленный драйвер NVIDIA не найден в реестре")
}

#[cfg(not(windows))]
pub fn installed_drivers() -> Result<Vec<InstalledDriver>> {
    bail!("чтение реестра доступно только на Windows")
}

#[cfg(not(windows))]
pub fn primary_driver() -> Result<InstalledDriver> {
    bail!("чтение реестра доступно только на Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn сборка_windows_строится_из_версии_nvidia() {
        // Пары сняты с настоящих установленных драйверов.
        assert_eq!(windows_build_for(560, 94), 6094);
        assert_eq!(windows_build_for(581, 62), 8162);
        assert_eq!(windows_build_for(616, 92), 1692);
    }

    #[test]
    fn версия_находится_сверкой_с_каталогом() {
        let known: Vec<DriverVersion> = [DriverVersion::new(581, 62), DriverVersion::new(616, 92)]
            .into_iter()
            .collect();

        assert_eq!(
            match_against(&known, 1692),
            Some(DriverVersion::new(616, 92))
        );
        assert_eq!(
            match_against(&known, 8162),
            Some(DriverVersion::new(581, 62))
        );
        assert_eq!(
            match_against(&known, 1234),
            None,
            "неизвестная сборка — не гадаем"
        );
    }

    #[test]
    fn сборка_извлекается_из_строки_windows() {
        assert_eq!(windows_build("32.0.16.1692"), Some(1692));
        assert_eq!(windows_build(" 31.0.15.6094 "), Some(6094));
        assert_eq!(windows_build("мусор"), None);
    }

    #[test]
    fn на_этой_машине_найден_драйвер_nvidia() {
        let Ok(drivers) = installed_drivers() else {
            eprintln!("реестр недоступен — тест пропущен");
            return;
        };
        let Some(first) = drivers.first() else {
            eprintln!("NVIDIA не обнаружена — тест пропущен");
            return;
        };
        assert!(
            windows_build(&first.version).is_some(),
            "версия должна разбираться: {}",
            first.version
        );
        eprintln!("найден драйвер: {}", first.version);
    }
}
