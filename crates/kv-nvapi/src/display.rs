//! Цветовые параметры вывода NVIDIA: глубина, формат и диапазон.
//!
//! Windows отдаёт разрешение и частоту, но не глубину цвета и не формат
//! вывода. Это хранит драйвер NVIDIA, а меняет через `NvAPI_Disp_ColorControl`.
//! Функция принимает не имя монитора, а внутренний `displayId`, поэтому имя
//! `\\.\DISPLAY1` сначала переводится в идентификатор.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_void, CString, OsString};
use std::os::windows::ffi::OsStringExt;

const NVAPI_OK: i32 = 0;

mod id {
    pub const INITIALIZE: u32 = 0x0150_e828;
    pub const GET_DISPLAY_ID_BY_NAME: u32 = 0xae45_7190;
    pub const COLOR_CONTROL: u32 = 0x92f9_d80d;
}

/// Команды `NV_COLOR_CMD`.
mod cmd {
    pub const GET: u8 = 1;
    pub const SET: u8 = 2;
}

/// Форматы вывода `NV_COLOR_FORMAT`.
pub mod format {
    pub const RGB: u32 = 0;
    pub const YUV422: u32 = 1;
    pub const YUV444: u32 = 2;
    pub const YUV420: u32 = 3;
}

/// Диапазон `NV_DYNAMIC_RANGE`.
pub mod range {
    /// Полный диапазон.
    pub const FULL: u32 = 0;
    /// Ограниченный диапазон.
    pub const LIMITED: u32 = 1;
}

type QueryInterface = unsafe extern "system" fn(u32) -> *mut c_void;
type Initialize = unsafe extern "system" fn() -> i32;
type GetDisplayId = unsafe extern "system" fn(*const i8, *mut u32) -> i32;
type ColorControlFn = unsafe extern "system" fn(u32, *mut ColorData) -> i32;

/// Внутренние данные `NV_COLOR_DATA_V5`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ColorDataInner {
    color_format: u8,
    colorimetry: u8,
    dynamic_range: u8,
    bpc: u32,
    selection_policy: u32,
    depth: u32,
}

/// `NV_COLOR_DATA_V5`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ColorData {
    version: u32,
    size: u16,
    cmd: u8,
    data: ColorDataInner,
}

const COLOR_VERSION: u32 = (std::mem::size_of::<ColorData>() as u32) | (5 << 16);

/// Текущие параметры цвета выбранного монитора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorState {
    /// Глубина в битах на канал.
    pub bpc: u32,
    /// `format` из [`format`].
    pub format: u32,
    /// `range` из [`range`].
    pub range: u32,
}

struct Library {
    initialize: Initialize,
    get_display_id: GetDisplayId,
    color_control: ColorControlFn,
    _module: windows::Win32::Foundation::HMODULE,
}

impl Library {
    fn load() -> Result<Self> {
        use windows::core::HSTRING;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // SAFETY: имя библиотеки фиксировано, пользовательский ввод сюда не
        // попадает.
        let module = unsafe { LoadLibraryW(&HSTRING::from("nvapi64.dll")) }
            .map_err(|e| anyhow!("NVAPI недоступна: {e}"))?;
        // SAFETY: имя функции — константа из SDK.
        let query = unsafe { GetProcAddress(module, windows::core::s!("nvapi_QueryInterface")) }
            .ok_or_else(|| anyhow!("в NVAPI нет точки входа"))?;
        // SAFETY: сигнатура объявлена самой NVAPI.
        let query: QueryInterface = unsafe { std::mem::transmute(query) };
        let resolve = |id: u32| -> Result<*mut c_void> {
            let pointer = unsafe { query(id) };
            if pointer.is_null() {
                bail!("NVAPI не отдала функцию 0x{id:08x}");
            }
            Ok(pointer)
        };

        // SAFETY: указатели получены от NVAPI и имеют объявленные сигнатуры.
        unsafe {
            let library = Self {
                initialize: std::mem::transmute(resolve(id::INITIALIZE)?),
                get_display_id: std::mem::transmute(resolve(id::GET_DISPLAY_ID_BY_NAME)?),
                color_control: std::mem::transmute(resolve(id::COLOR_CONTROL)?),
                _module: module,
            };
            // Повторная инициализация NVAPI безвредна.
            let _ = (library.initialize)();
            Ok(library)
        }
    }

    /// Внутренний идентификатор монитора по имени Windows.
    fn display_id(&self, device: &str) -> Result<u32> {
        let trimmed = device.strip_prefix(r"\\.\").unwrap_or(device);
        let candidates = [
            device.to_string(),
            format!(r"\\{}", trimmed),
            format!(r"\{}", trimmed),
            trimmed.to_string(),
        ];
        for name in candidates {
            let name =
                CString::new(name).map_err(|_| anyhow!("в имени монитора есть нулевой символ"))?;
            let mut display_id = 0u32;
            // SAFETY: строка живёт до конца вызова, указатель на выходной
            // идентификатор корректен.
            let status = unsafe { (self.get_display_id)(name.as_ptr(), &mut display_id) };
            if status == NVAPI_OK && display_id != 0 {
                return Ok(display_id);
            }
        }
        bail!("NVIDIA не сообщила идентификатор монитора {device}")
    }

    fn current(&self, device: &str) -> Result<ColorData> {
        let display_id = self.display_id(device)?;
        let mut data = ColorData {
            version: COLOR_VERSION,
            size: std::mem::size_of::<ColorData>() as u16,
            cmd: cmd::GET,
            data: ColorDataInner::default(),
        };
        // SAFETY: структура заполнена по заголовку NVIDIA.
        let status = unsafe { (self.color_control)(display_id, &mut data) };
        if status != NVAPI_OK {
            bail!("параметры цвета не прочитались: код {status}");
        }
        Ok(data)
    }
}

/// Глубина `NV_BPC` → биты на канал.
fn bpc_number(bpc: u32) -> u32 {
    match bpc {
        1 => 6,
        2 => 8,
        3 => 10,
        4 => 12,
        5 => 16,
        _ => 8,
    }
}

fn bpc_enum(bpc: u32) -> u32 {
    match bpc {
        6 => 1,
        8 => 2,
        10 => 3,
        12 => 4,
        16 => 5,
        _ => 0,
    }
}

/// Открытая сессия управления цветом NVAPI.
pub struct ColorControl {
    library: Library,
}

impl ColorControl {
    pub fn open() -> Result<Self> {
        Ok(Self {
            library: Library::load()?,
        })
    }

    /// Читает глубину, формат и диапазон монитора.
    pub fn query(&self, device: &str) -> Result<ColorState> {
        let data = self.library.current(device)?;
        Ok(ColorState {
            bpc: bpc_number(data.data.bpc),
            format: data.data.color_format as u32,
            range: data.data.dynamic_range as u32,
        })
    }

    /// Меняет глубину, формат и диапазон вывода.
    pub fn set(&self, device: &str, bpc: u32, color_format: u32, dynamic_range: u32) -> Result<()> {
        let mut data = self.library.current(device)?;
        data.cmd = cmd::SET;
        data.data.bpc = bpc_enum(bpc);
        data.data.color_format = color_format as u8;
        data.data.dynamic_range = dynamic_range as u8;
        // Пользователь выбрал значения сам; политика BEST_QUALITY перезаписала
        // бы их решением драйвера.
        data.data.selection_policy = 0;

        // SAFETY: структура заполнена по заголовку NVIDIA.
        let status =
            unsafe { (self.library.color_control)(self.library.display_id(device)?, &mut data) };
        if status != NVAPI_OK {
            bail!("параметры цвета не применились: код {status}");
        }
        Ok(())
    }
}

/// Имя монитора из UTF-16-поля Windows.
pub fn wide_to_string(value: &[u16]) -> String {
    let length = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(value.len());
    OsString::from_wide(&value[..length])
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn раскладка_цветовых_данных_совпадает() {
        assert_eq!(std::mem::size_of::<ColorData>(), 24);
        assert_eq!(COLOR_VERSION, 0x0005_0018);
        assert_eq!(bpc_number(2), 8);
        assert_eq!(bpc_number(3), 10);
        assert_eq!(bpc_enum(12), 4);
    }
}
