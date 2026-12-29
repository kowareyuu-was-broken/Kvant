//! Перечисление мониторов.
//!
//! Берётся системный API `EnumDisplayMonitors`, а не DXGI: список мониторов
//! нужен один раз при старте и при смене настроек, а DXGI тянет за собой
//! создание устройства, лишние зависимости и лишний код.
//!
//! ## Почему приходится искать дескриптор заново
//!
//! `GraphicsCaptureItemInterop::CreateForMonitor` требует `HMONITOR`. Этот
//! дескриптор действителен только внутри сеанса `EnumDisplayMonitors`, и
//! сохранить его нельзя. Поэтому наружу отдаётся имя устройства, а перед
//! созданием источника захвата дескриптор ищется заново — см. [`handle`].

use std::fmt;
use std::sync::Once;

use anyhow::{Context, Result};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsExW, GetMonitorInfoW, DEVMODEW,
    DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

/// Описание одного монитора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    /// Порядковый номер в системе: 0 — первый найденный.
    pub index: usize,
    /// Имя устройства, например `\\.\DISPLAY1`.
    pub device_name: String,
    /// Человекочитаемое имя, если система его знает.
    pub friendly_name: Option<String>,
    /// Ширина в пикселях.
    pub width: u32,
    /// Высота в пикселях.
    pub height: u32,
    /// Частота обновления, Гц.
    pub refresh_hz: u32,
    /// Является ли основным.
    pub is_primary: bool,
    /// Границы в виртуальном экранном пространстве: `(left, top, right, bottom)`.
    pub bounds: (i32, i32, i32, i32),
    /// Рабочая область без панели задач.
    ///
    /// Панель оверлея должна стоять над задачей, а не поверх неё. В полноэкранной
    /// игре задача скрыта, и область совпадает с монитором.
    pub work_bounds: (i32, i32, i32, i32),
}

impl Monitor {
    /// Имя без префикса \\.\ — в таком виде его принимают часть вызовов.
    pub fn device_path(&self) -> &str {
        self.device_name
            .strip_prefix(r"\\.\")
            .unwrap_or(&self.device_name)
    }
}

impl fmt::Display for Monitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}×{} @ {} Гц{})",
            self.friendly_name.as_deref().unwrap_or(&self.device_name),
            self.width,
            self.height,
            self.refresh_hz,
            if self.is_primary {
                ", основной"
            } else {
                ""
            }
        )
    }
}

/// Признак основного монитора в `MONITORINFO::dwFlags`.
const MONITORINFOF_PRIMARY: u32 = 1;

/// Расширенная структура сведений о мониторе.
///
/// Нужна ради поля `szDevice`: обычный `MONITORINFO` даёт только границы, а
/// без имени устройства нельзя ни найти монитор снова, ни открыть его для
/// захвата.
#[repr(C)]
#[allow(non_snake_case)]
struct MONITORINFOEXW {
    monitorInfo: MONITORINFO,
    /// Имя устройства, например `\\.\DISPLAY1`.
    szDevice: [u16; 32],
}

impl Default for MONITORINFOEXW {
    fn default() -> Self {
        Self {
            monitorInfo: MONITORINFO::default(),
            szDevice: [0; 32],
        }
    }
}

/// Список мониторов системы.
///
/// Гарантирует непустой результат: без монитора записывать нечего, и об этом
/// лучше узнать сразу, чем при нажатии горячей клавиши.
pub fn enumerate() -> Result<Vec<Monitor>> {
    be_dpi_aware();
    let mut found: Vec<Monitor> = Vec::new();

    // SAFETY: колбэк вызывается системой только пока перечисление идёт.
    // Указатель на `found` живёт всё это время, потому что
    // `EnumDisplayMonitors` синхронен.
    unsafe {
        let ok = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut found as *mut Vec<Monitor> as isize),
        );
        if !ok.as_bool() {
            return Err(std::io::Error::last_os_error()).context("не удалось перечислить мониторы");
        }
    }

    // Порядок мониторов в системе случаен; сортировка делает нумерацию
    // устойчивой между перезапусками, иначе индекс 0 «прыгал» бы.
    found.sort_by_key(|m| (m.bounds.1, m.bounds.0));
    for (i, m) in found.iter_mut().enumerate() {
        m.index = i;
    }

    if found.is_empty() {
        anyhow::bail!("система не сообщила ни об одном мониторе");
    }
    Ok(found)
}

/// Объявляет процесс знающим про масштаб экрана.
///
/// Без этого Windows отдаёт границы мониторов в масштабированных пикселях,
/// а разрешение — в физических. При масштабе 125% это разные числа, и
/// запись шла бы не того размера, что монитор.
///
/// Настройка действует на процесс целиком и задаётся один раз. Ошибка
/// означает, что режим уже задан (манифестом или раньше нас): переспорить
/// его нельзя, и это не повод отказываться от работы.
pub fn be_dpi_aware() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: функция только меняет режим процесса и ничего не читает
        // из переданных данных.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    });
}

/// Основной монитор — тот, где Windows рисует панель задач.
pub fn primary() -> Result<Monitor> {
    enumerate()?
        .into_iter()
        .find(|m| m.is_primary)
        .context("основной монитор не найден")
}

/// Монитор по индексу из [`enumerate`].
pub fn by_index(index: usize) -> Result<Monitor> {
    enumerate()?
        .into_iter()
        .find(|m| m.index == index)
        .with_context(|| format!("монитор с номером {index} не найден"))
}

/// Монитор по имени устройства, например `\\.\DISPLAY1`.
///
/// Нужен для повторного открытия захвата: `HMONITOR` нельзя сохранить, а
/// `CreateForMonitor` требует именно его.
pub fn by_device_name(name: &str) -> Result<Monitor> {
    enumerate()?
        .into_iter()
        .find(|m| m.device_name.eq_ignore_ascii_case(name))
        .with_context(|| format!("монитор {name} не найден"))
}

/// Находит `HMONITOR` по имени устройства.
///
/// Системные вызовы захвата требуют именно этого дескриптора, и он
/// действителен только внутри сеанса перечисления, поэтому искать прихо­
/// дится заново при каждом открытии.
pub fn handle(device_name: &str) -> Result<HMONITOR> {
    // Часть API принимает имя с префиксом `\\.\`, часть — без. Запрос
    // приводится к виду из `MONITORINFOEXW`, а сравнение в колбэке
    // нечувствительно к префиксу.
    let target = wide(device_name);
    let mut found: Option<HMONITOR> = None;

    // SAFETY: указатели на `target` и `found` живут до конца вызова; колбэк
    // не сохраняет их за пределами перечисления.
    unsafe {
        // Возвращаемое значение игнорируется намеренно: когда колбэк
        // останавливает обход найденным монитором, система сообщает об
        // ошибке, хотя всё в порядке.
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(find_one),
            LPARAM((&mut (&target, &mut found)) as *mut _ as isize),
        );
    }

    found.with_context(|| format!("монитор {device_name} не найден"))
}

/// Колбэк `EnumDisplayMonitors`: собирает список.
///
/// # Безопасность
///
/// Вызывается системой. `data` — указатель на `Vec<Monitor>`, переданный
/// самим собой в [`enumerate`], и он действителен всё время перечисления.
unsafe extern "system" fn collect(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let out = &mut *(data.0 as *mut Vec<Monitor>);

    let Some(name) = monitor_name(monitor) else {
        return BOOL(1);
    };

    let settings = read_settings(name.as_ptr());
    let (width, height, refresh) = match &settings {
        Some(s) => (s.dmPelsWidth, s.dmPelsHeight, s.dmDisplayFrequency),
        None => (0, 0, 0),
    };

    let info = monitor_info(monitor);
    out.push(Monitor {
        index: 0,
        friendly_name: read_friendly_name(name.as_slice()),
        device_name: wide_to_string(&name),
        width,
        height,
        refresh_hz: refresh,
        is_primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        bounds: (
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ),
        work_bounds: (
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
        ),
    });

    BOOL(1)
}

/// Колбэк `EnumDisplayMonitors`: ищет один монитор по имени.
///
/// # Безопасность
///
/// `data` указывает на пару ссылок, созданную в [`handle`], и она жива до
/// конца перечисления.
unsafe extern "system" fn find_one(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let (target, found) = &mut *(data.0 as *mut (&Vec<u16>, &mut Option<HMONITOR>));
    let wanted = normalize_device_name(&wide_to_string(target));

    if let Some(name) = monitor_name(monitor) {
        if normalize_device_name(&wide_to_string(&name)) == wanted {
            **found = Some(monitor);
            return BOOL(0); // нашли — прекращаем обход
        }
    }
    BOOL(1)
}

/// Имя устройства монитора, например `\\.\DISPLAY1`.
fn monitor_name(monitor: HMONITOR) -> Option<[u16; 32]> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    // SAFETY: `monitor` получен от самой системы, `info` — живой буфер
    // достаточного размера.
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) };
    ok.as_bool().then(|| info.szDevice)
}

/// Границы и флаги монитора.
fn monitor_info(monitor: HMONITOR) -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: см. `monitor_name`.
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut info);
    }
    info
}

/// Читает параметры текущего разрешения монитора.
fn read_settings(device: *const u16) -> Option<DEVMODEW> {
    let mut settings = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };

    // SAFETY: `device` — строка из `MONITORINFOEXW`, живёт до конца вызова;
    // `settings` — буфер достаточного размера, система пишет не больше
    // `dmSize` байт.
    unsafe {
        let ok = EnumDisplaySettingsExW(
            PCWSTR(device),
            ENUM_CURRENT_SETTINGS,
            &mut settings,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        );
        ok.as_bool().then_some(settings)
    }
}

/// Ищет понятное имя монитора среди подключённых к нему устройств.
///
/// Windows хранит его в `DISPLAY_DEVICEW::DeviceString`, но уточнение нужно не
/// для всех устройств: у видеокарты с несколькими выходами их список длинный.
/// Поэтому берётся первое устройство, чьё имя осмысленно.
fn read_friendly_name(device: &[u16]) -> Option<String> {
    let mut display = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };

    // SAFETY: `device` живёт до конца вызова, `display` — буфер нужного
    // размера; система заполняет ровно `cb` байт.
    unsafe {
        if !EnumDisplayDevicesW(PCWSTR(device.as_ptr()), 0, &mut display, 0).as_bool() {
            return None;
        }
        // Устройство должно быть реально подключено: иначе система вернёт
        // запись о том же устройстве, но не в сети.
        if !display
            .StateFlags
            .contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
        {
            return None;
        }
    }

    let name = wide_to_string(&display.DeviceString);
    let name = name.trim();
    (!name.is_empty() && !name.eq_ignore_ascii_case("Generic PnP Monitor"))
        .then(|| name.to_string())
}

/// Строка в UTF-16 с завершающим нулём.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Имя монитора без префикса `\\.\`, в верхнем регистре.
///
/// Часть вызовов Windows принимает имя с префиксом, часть — без. Сравнение
/// всегда идёт по нормализованному виду, иначе поиск не находил бы монитор
/// сам у себя.
pub fn normalize_device_name(name: &str) -> String {
    name.trim()
        .trim_start_matches(r"\\.\")
        .trim_start_matches(r"\\?\")
        .to_ascii_uppercase()
}
/// UTF-16 обратно в строку; нуль в конце не нужен.
///
/// Срез, а не указатель: читать системную строку без проверки длины
/// опасно, а проверять её вручную в каждом месте — значит ошибаться в
/// каждом месте.
pub fn wide_to_string(units: &[u16]) -> String {
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// Окно, требуемое интерфейсом создания источника захвата.
///
/// `GraphicsCaptureItemInterop::CreateForMonitor` принимает `HWND`, и он
/// должен принадлежать текущему потоку и рабочему столу. Собственное окно
/// создавать не обязательно: дескриптор рабочего стола подходит не хуже, не
/// показывается и не требует ни класса, ни регистрации.
///
/// Именно так поступают библиотеки захвата: лишнее окно означало бы лишний
/// объект в цепочке сообщений и утечку при ошибке на середине сеанса.
pub fn capture_window() -> HWND {
    // SAFETY: вызов не имеет аргументов и всегда возвращает валидный
    // дескриптор рабочего стола текущего процесса.
    unsafe { GetDesktopWindow() }
}

/// Окно, в заголовке которого есть `needle`.
///
/// Ищется видимое окно с рамкой: заголовки служебных окон вроде «Program
/// Manager» пользователю не нужны, и запись такого окна бессмысленна.
pub fn find_window(needle: &str) -> Result<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
        GWL_STYLE, WS_CAPTION,
    };

    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        anyhow::bail!("не указан заголовок окна");
    }

    /// Данные поиска кладутся в структуру, а не в статику: поиск может
    /// идти из разных потоков.
    struct Search {
        needle: String,
        found: HWND,
    }

    // SAFETY: колбэк вызывается системой в том же потоке; указатель на
    // структуру переживает вызов.
    unsafe extern "system" fn callback(
        window: HWND,
        parameter: windows::Win32::Foundation::LPARAM,
    ) -> windows::core::BOOL {
        let search = &mut *(parameter.0 as *mut Search);

        if !IsWindowVisible(window).as_bool() {
            return windows::core::BOOL(1);
        }
        // Рамка нужна, чтобы не поймать служебное окно без заголовка.
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 as u32 == 0 {
            return windows::core::BOOL(1);
        }

        let length = GetWindowTextLengthW(window);
        if length <= 0 {
            return windows::core::BOOL(1);
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let written = GetWindowTextW(window, &mut buffer);
        if written <= 0 {
            return windows::core::BOOL(1);
        }

        let title = String::from_utf16_lossy(&buffer[..written as usize]).to_lowercase();
        if title.contains(&search.needle) {
            search.found = window;
            return windows::core::BOOL(0);
        }
        windows::core::BOOL(1)
    }

    let mut search = Search {
        needle: needle.clone(),
        found: HWND::default(),
    };
    // SAFETY: структура живёт до конца вызова, колбэк корректен.
    let result = unsafe {
        let parameter = (&mut search as *mut Search) as isize;
        EnumWindows(
            Some(callback),
            windows::Win32::Foundation::LPARAM(parameter),
        )
    };

    // Когда окно найдено, колбэк возвращает FALSE, чтобы остановить
    // перебор. Windows сообщает об этом как об ошибке с кодом 0 —
    // это не отказ, а штатное завершение.
    if search.found.0.is_null() {
        if let Err(error) = result {
            return Err(error).context("не удалось перебрать окна");
        }
        anyhow::bail!("окно с заголовком «{needle}» не найдено");
    }
    Ok(search.found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn система_видит_хотя_бы_один_монитор() {
        let monitors = enumerate().expect("перечисление мониторов");
        assert!(!monitors.is_empty(), "в системе есть монитор");
    }

    #[test]
    fn индексы_идут_подряд_с_нуля() {
        for (i, m) in enumerate().unwrap().iter().enumerate() {
            assert_eq!(m.index, i, "индексы должны совпадать с порядком");
        }
    }

    #[test]
    fn у_монитора_есть_разрешение_и_имя_устройства() {
        for m in enumerate().unwrap() {
            assert!(m.width > 0 && m.height > 0, "{m}: разрешение не получено");
            assert!(m.refresh_hz > 0, "{m}: частота обновления не получена");
            assert!(
                m.device_name.to_ascii_uppercase().contains("DISPLAY"),
                "{m}: подозрительное имя устройства `{}`",
                m.device_name
            );
        }
    }

    #[test]
    fn ровно_один_основной_монитор() {
        let monitors = enumerate().unwrap();
        assert_eq!(
            monitors.iter().filter(|m| m.is_primary).count(),
            1,
            "основной монитор должен быть один"
        );
    }

    #[test]
    fn границы_внутри_виртуального_экрана() {
        let monitors = enumerate().unwrap();
        let right = monitors.iter().map(|m| m.bounds.2).max().unwrap();
        let bottom = monitors.iter().map(|m| m.bounds.3).max().unwrap();
        let left = monitors.iter().map(|m| m.bounds.0).min().unwrap();
        let top = monitors.iter().map(|m| m.bounds.1).min().unwrap();

        assert!(
            right > 0 && bottom > 0,
            "виртуальный экран должен быть положительным"
        );
        assert!(left <= 0 && top <= 0, "левый верхний угол обычно в минусе");
    }

    #[test]
    fn ширина_и_высота_совпадают_с_границами() {
        for m in enumerate().unwrap() {
            assert_eq!(
                m.bounds.2 - m.bounds.0,
                m.width as i32,
                "{m}: ширина не совпадает с границами"
            );
            assert_eq!(
                m.bounds.3 - m.bounds.1,
                m.height as i32,
                "{m}: высота не совпадает с границами"
            );
        }
    }

    #[test]
    fn поиск_по_имени_возвращает_тот_же_монитор() {
        let monitors = enumerate().unwrap();
        let first = &monitors[0];

        let found = by_device_name(&first.device_name).expect("монитор ищется по имени");
        assert_eq!(found.device_name, first.device_name);

        let by_idx = by_index(first.index).unwrap();
        assert_eq!(by_idx.device_name, first.device_name);
    }

    #[test]
    fn дескриптор_находится_для_каждого_монитора() {
        for m in enumerate().unwrap() {
            handle(&m.device_name).unwrap_or_else(|e| panic!("{m}: дескриптор не найден: {e:#}"));
        }
    }

    #[test]
    fn дескриптор_ищется_и_без_префикса() {
        // Часть API принимает `DISPLAY1`, часть `\\.\DISPLAY1`; сравнение
        // обязано работать с обоими вариантами.
        let m = &enumerate().unwrap()[0];
        let bare = m.device_path();

        assert_eq!(handle(&m.device_name).unwrap(), handle(bare).unwrap());
    }

    #[test]
    fn дескриптор_для_чужого_имени_не_находится() {
        // Ошибка должна быть понятной, а не паникой или «первым монитором».
        let err = handle(r"\\.\DISPLAY99").unwrap_err();
        assert!(
            err.to_string().contains("не найден"),
            "неожиданное сообщение: {err}"
        );
    }

    #[test]
    fn основной_монитор_помечен() {
        assert!(primary().unwrap().is_primary);
    }

    #[test]
    fn окно_для_захвата_всегда_доступно() {
        // Дескриптор рабочего стола обязан быть валидным: без него нельзя
        // создать источник захвата, а создать собственное окно в фоновом
        // потоке агента не всегда возможно.
        assert!(
            !capture_window().0.is_null(),
            "рабочий стол должен существовать всегда"
        );
    }

    #[test]
    fn имя_монитора_нормализуется() {
        for name in [
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY1",
            r"\\.\display1",
            "DISPLAY1",
        ] {
            assert_eq!(normalize_device_name(name), "DISPLAY1", "{name}");
        }
    }
    #[test]
    fn строки_преобразуются_туда_и_обратно() {
        for original in [r"\\.\DISPLAY1", "Монитор №1", ""] {
            assert_eq!(wide_to_string(&wide(original)), original, "{original:?}");
        }
    }
}
