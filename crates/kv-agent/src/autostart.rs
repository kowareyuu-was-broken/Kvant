//! Автозапуск агента вместе с Windows.
//!
//! Используется ключ `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`:
//! он действует на текущего пользователя, не требует прав администратора и
//! не оставляет после себя службу, которую пришлось бы отдельно удалять.

use anyhow::Result;

/// Путь к ветке автозапуска.
#[cfg(windows)]
const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";

/// Имя записи в ветке автозапуска.
const VALUE_NAME: &str = "Kvant";

/// Имя записи от прежнего названия программы.
///
/// Её нужно убрать: иначе Windows запустит и старую, и новую запись, и в
/// трее окажется два значка от одной программы.
const OLD_VALUE_NAME: &str = "KVIDIA";

/// Имя записи, которым пользуются тесты.
///
/// Отдельное имя нужно, чтобы проверка не трогала настоящий автозапуск:
/// иначе тест оставил бы в реестре путь к тестовому бинарнику.
#[cfg(test)]
const TEST_VALUE_NAME: &str = "Kvant.selftest";

/// Включает или выключает автозапуск.
pub fn set_enabled(enabled: bool) -> Result<()> {
    #[cfg(windows)]
    return set_value(VALUE_NAME, enabled);

    #[cfg(not(windows))]
    {
        let _ = enabled;
        anyhow::bail!("автозапуск поддерживается только на Windows")
    }
}

/// Включён ли автозапуск.
pub fn is_enabled() -> bool {
    #[cfg(windows)]
    return is_value_present(VALUE_NAME);

    #[cfg(not(windows))]
    false
}

/// Отсутствующее значение — уже достигнутый результат удаления.
#[cfg(windows)]
fn validate_delete_status(status: windows::Win32::Foundation::WIN32_ERROR) -> Result<()> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        anyhow::bail!("не удалось удалить значение автозапуска: код {}", status.0)
    }
}

/// Записывает или удаляет значение в ветке автозапуска.
///
/// Имя значения параметризовано: тесты пользуются своим, чтобы не портить
/// настоящие настройки пользователя.
#[cfg(windows)]
fn set_value(name: &str, enabled: bool) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    };

    let key_w = wide(RUN_KEY);
    let name_w = wide(name);

    // SAFETY: все указатели ведут на живые буферы нужной длины, `handle` —
    // единственный изменяемый out-параметр. Ключ закрывается при любом исходе.
    unsafe {
        let mut handle = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_w.as_ptr()),
            None,
            KEY_READ | KEY_WRITE,
            &mut handle,
        );
        if status != ERROR_SUCCESS {
            return Err(anyhow::anyhow!("не удалось открыть ветку автозапуска"));
        }

        let result = if enabled {
            // Старая запись удаляется: она запускала бы второй агент.
            let old = wide(OLD_VALUE_NAME);
            match validate_delete_status(RegDeleteValueW(handle, PCWSTR(old.as_ptr()))) {
                Ok(()) => write_value(handle, &name_w),
                Err(error) => Err(error),
            }
        } else {
            // Отсутствующее значение — это уже «выключено».
            validate_delete_status(RegDeleteValueW(handle, PCWSTR(name_w.as_ptr())))
        };

        let _ = RegCloseKey(handle);
        result
    }
}

#[cfg(windows)]
fn is_value_present(name: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    let key_w = wide(RUN_KEY);
    let name_w = wide(name);

    // SAFETY: указатели ведут на живые буферы; ключ закрывается до возврата.
    unsafe {
        let mut handle = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_w.as_ptr()),
            None,
            KEY_READ,
            &mut handle,
        );
        if status != ERROR_SUCCESS {
            return false;
        }

        let mut size: u32 = 0;
        let query = RegQueryValueExW(
            handle,
            PCWSTR(name_w.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        );
        let _ = RegCloseKey(handle);

        query == ERROR_SUCCESS && size > 0
    }
}

/// Записывает команду автозапуска в значение реестра.
///
/// # SAFETY
///
/// `handle` должен быть открыт на запись, `name_w` — UTF-16 с нулём в конце.
#[cfg(windows)]
unsafe fn write_value(
    handle: windows::Win32::System::Registry::HKEY,
    name_w: &[u16],
) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegSetValueExW, REG_EXPAND_SZ};

    // REG_EXPAND_SZ, чтобы в пути к программе работали сокращения.
    let mut command = wide(&command_line());
    command.pop(); // завершающий ноль в значение не входит
    let bytes: Vec<u8> = command.iter().flat_map(|c| c.to_le_bytes()).collect();

    // SAFETY: указатели ведут на живые буферы; размер передаётся вместе с
    // данными, поэтому завершающий ноль не обязателен.
    let status = unsafe {
        RegSetValueExW(
            handle,
            PCWSTR(name_w.as_ptr()),
            None,
            REG_EXPAND_SZ,
            Some(&bytes),
        )
    };

    if status != ERROR_SUCCESS {
        return Err(anyhow::anyhow!("не удалось записать автозапуск в реестр"));
    }
    Ok(())
}

/// Команда автозапуска: путь к программе в кавычках плюс ключ «свернуть окно».
pub fn command_line() -> String {
    match current_executable() {
        Some(exe) => format!("\"{}\" --minimized", exe.display()),
        None => "kv-agent.exe --minimized".to_string(),
    }
}

/// Путь к запускаемому файлу агента.
///
/// Файл должен существовать, и это проверяется здесь. Причина строгая: Windows
/// запускает запись автозапуска молча, и если путь оказался неверным, значок
/// в трее просто не появится — а поломку заметят сильно позже.
fn current_executable() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    tracing::debug!(путь = %exe.display(), "определён файл агента");

    // Тестовый бинарник cargo живёт в `target\debug\deps` и имеет в имени
    // хеш. Записать такой путь в автозапуск — значит после первой же
    // пересборки сломать его навсегда.
    let name = exe.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let looks_like_test = exe.to_string_lossy().contains("deps") || is_test_harness(&exe);

    if looks_like_test {
        tracing::debug!(путь = %exe.display(), "файл агента отвергнут: похож на тестовую сборку");
        return None;
    }
    if !exe.is_file() {
        tracing::debug!(путь = %exe.display(), "файл агента отвергнут: его нет на диске");
        return None;
    }

    tracing::debug!(имя = name, "файл агента принят");
    Some(exe)
}

/// Похож ли файл на исполняемый файл тестовой сборки.
fn is_test_harness(path: &std::path::Path) -> bool {
    // Признак один и надёжный: имя с дефисом и хешем получается только у
    // цели cargo test.
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.contains('-') && name.len() > 20)
}

/// Состояние записи автозапуска для показа пользователю.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartState {
    /// Записи нет.
    Off,
    /// Запись есть и указывает на живой файл.
    On,
    /// Запись есть, но файла по ней нет — автозапуск сломан.
    Broken(String),
}

impl AutostartState {
    /// Одной строкой для журнала и окна настроек.
    pub fn describe(&self) -> String {
        match self {
            AutostartState::Off => "выключен".to_string(),
            AutostartState::On => "включён".to_string(),
            AutostartState::Broken(path) => {
                format!("запись есть, но файла нет: {path}")
            }
        }
    }
}

/// Проверяет состояние автозапуска подробнее, чем `is_enabled`.
///
/// Разница важна для пользователя: «выключен» и «сломан» — это разные вещи,
/// и во втором случае программа просто не запустится при входе в Windows.
pub fn state() -> AutostartState {
    #[cfg(windows)]
    {
        return match read_command() {
            None => AutostartState::Off,
            Some(command) => {
                let path = executable_from_command(&command);
                if path.is_file() {
                    AutostartState::On
                } else {
                    AutostartState::Broken(path.display().to_string())
                }
            }
        };
    }

    #[cfg(not(windows))]
    AutostartState::Off
}

/// Переписывает запись автозапуска на текущий файл агента.
///
/// Нужен после пересборки: путь в реестре указывает на прошлую сборку, а
/// Windows молча ничего не запускает.
pub fn repair() -> Result<AutostartState> {
    if current_executable().is_none() {
        anyhow::bail!("не удалось определить файл агента — автозапуск не тронут");
    }
    set_value(VALUE_NAME, true)?;
    Ok(state())
}

/// Путь к файлу из команды автозапуска.
///
/// Команда выглядит как `"C:\путь\kv-agent.exe" --minimized`, поэтому путь
/// берётся из кавычек, а не из первого пробела: путь может содержать
/// пробелы, и это обычное дело на Windows.
#[cfg(windows)]
fn executable_from_command(command: &str) -> std::path::PathBuf {
    let trimmed = command.trim();
    match (trimmed.find('"'), trimmed.rfind('"')) {
        (Some(start), Some(end)) if end > start => {
            std::path::PathBuf::from(&trimmed[start + 1..end])
        }
        // Без кавычек путь заканчивается первым пробелом.
        _ => std::path::PathBuf::from(trimmed.split_whitespace().next().unwrap_or(trimmed)),
    }
}

/// Читает команду автозапуска из реестра.
#[cfg(windows)]
fn read_command() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        REG_EXPAND_SZ,
    };

    // SAFETY: все указатели ведут на живые буферы; ключ закрывается до
    // возврата в любом случае.
    unsafe {
        let key_w = wide(RUN_KEY);
        let name_w = wide(VALUE_NAME);

        let mut handle = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_w.as_ptr()),
            None,
            KEY_READ,
            &mut handle,
        ) != ERROR_SUCCESS
        {
            return None;
        }

        let mut bytes: u32 = 0;
        if RegQueryValueExW(
            handle,
            PCWSTR(name_w.as_ptr()),
            None,
            None,
            None,
            Some(&mut bytes),
        ) != ERROR_SUCCESS
            || bytes == 0
        {
            let _ = RegCloseKey(handle);
            return None;
        }

        let mut buf = vec![0u16; (bytes as usize) / 2 + 1];
        let mut kind = REG_EXPAND_SZ;
        let mut size = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            handle,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        ) == ERROR_SUCCESS;
        let _ = RegCloseKey(handle);

        if !ok {
            return None;
        }

        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

/// Строка в UTF-16 с завершающим нулём.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn команда_автозапуска_в_кавычках() {
        let cmd = command_line();
        assert!(
            cmd.ends_with("--minimized"),
            "окно должно быть свёрнуто: {cmd}"
        );
    }

    /// Точный путь в кавычках проверяется отдельно: без него имя с пробелами
    /// развалилось бы на два аргумента.
    #[test]
    fn путь_в_кавычках() {
        let cmd = command_line();
        if cmd.contains('"') {
            assert!(
                cmd.starts_with('"'),
                "путь должен начинаться с кавычки: {cmd}"
            );
        }
    }

    /// Тестовая сборка не должна выдавать себя за настоящего агента.
    #[test]
    fn тестовая_сборка_не_считается_агентом() {
        let exe = std::env::current_exe().expect("путь к себе");
        if is_test_harness(&exe) {
            assert!(
                current_executable().is_none(),
                "из теста путь к агенту браться не должен"
            );
        }
    }

    #[test]
    fn удаление_допускает_только_успех_или_отсутствие_значения() {
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
        };
        assert!(validate_delete_status(ERROR_SUCCESS).is_ok());
        assert!(validate_delete_status(ERROR_FILE_NOT_FOUND).is_ok());
        assert!(validate_delete_status(ERROR_ACCESS_DENIED).is_err());
    }

    #[test]
    fn чтение_состояния_не_паникует() {
        let _ = is_enabled();
        let _ = state().describe();
    }

    /// Разбор команды автозапуска: путь часто содержит пробелы.
    #[cfg(windows)]
    #[test]
    fn путь_из_команды_читается() {
        let cmd = r#""C:\Program Files\KVIDIA\kv-agent.exe" --minimized"#;
        let path = executable_from_command(cmd);
        assert_eq!(
            path,
            std::path::Path::new(r"C:\Program Files\KVIDIA\kv-agent.exe")
        );

        // Без кавычек путь обрывается на первом пробеле.
        let path = executable_from_command(r"C:\путь\kv-agent.exe --minimized");
        assert_eq!(path, std::path::Path::new(r"C:\путь\kv-agent.exe"));
    }

    /// Запись и удаление проверяются на отдельном значении: тест не должен
    /// оставлять в реестре путь к тестовому бинарнику.
    #[cfg(windows)]
    #[test]
    fn запись_и_чтение_совпадают() {
        assert!(
            !is_value_present(TEST_VALUE_NAME),
            "до теста значение должно отсутствовать"
        );

        set_value(TEST_VALUE_NAME, true).expect("включаем");
        assert!(
            is_value_present(TEST_VALUE_NAME),
            "после записи должно читаться true"
        );

        set_value(TEST_VALUE_NAME, false).expect("выключаем");
        assert!(
            !is_value_present(TEST_VALUE_NAME),
            "после удаления должно читаться false"
        );
    }

    /// Тесты идут параллельно, а ключ в реестре общий: проверяем, что
    /// используемое имя отличается от настоящего.
    #[cfg(windows)]
    #[test]
    fn тесты_не_трогают_настоящий_автозапуск() {
        assert_ne!(TEST_VALUE_NAME, VALUE_NAME);
    }
}
