//! Мониторы, режимы, цвет и HDR.
//!
//! Разрешение и частота меняются через Win32, цвет — через NVAPI (если
//! монитор подключён к NVIDIA), HDR — через DisplayConfig Windows. CRU
//! запускается как отдельная проверенная утилита.

use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kv_core::ipc::{DisplayColorInfo, DisplayInfo, DisplayModeInfo};
use windows::core::{w, PCWSTR};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
    QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SCALING, DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS, SDC_APPLY, SDC_SAVE_TO_DATABASE,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, CreateDCW, DeleteDC, EnumDisplayDevicesW, EnumDisplaySettingsExW,
    CDS_TEST, CDS_UPDATEREGISTRY, DEVMODEW, DEVMODE_DISPLAY_ORIENTATION, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE, DISP_CHANGE_SUCCESSFUL,
    DM_DISPLAYFREQUENCY, DM_DISPLAYORIENTATION, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(value: &[u16]) -> String {
    let length = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..length])
}

const DISPLAY_WATCHDOG_SECONDS: u64 = 15;

#[derive(Clone)]
pub struct DisplaySnapshot {
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
    pub orientation: u32,
    pub color: Option<DisplayColorInfo>,
    pub hdr: Option<bool>,
    pub scaling: Option<u32>,
    pub gamma: Option<[u16; 768]>,
}

pub struct DisplayWatchdog {
    pub snapshot: DisplaySnapshot,
    pub deadline: Instant,
}

impl DisplayWatchdog {
    pub fn new(snapshot: DisplaySnapshot) -> Self {
        Self {
            snapshot,
            deadline: Instant::now() + Duration::from_secs(DISPLAY_WATCHDOG_SECONDS),
        }
    }

    pub fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }
}

pub fn snapshot(device: &str) -> Result<DisplaySnapshot> {
    let mode = current_mode(device)?;
    let color = kv_nvapi::display::ColorControl::open()
        .ok()
        .and_then(|control| control.query(device).ok())
        .map(|state| DisplayColorInfo {
            depth: state.bpc,
            format: state.format,
            range: state.range,
        });
    let scaling = display_scaling(device);
    Ok(DisplaySnapshot {
        device: device.to_string(),
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        refresh: mode.dmDisplayFrequency,
        orientation: orientation(&mode),
        color,
        hdr: hdr_state(device).map(|(_, enabled)| enabled),
        scaling: (scaling != 0).then_some(scaling),
        gamma: current_gamma_ramp(device),
    })
}

pub fn restore(snapshot: &DisplaySnapshot) -> Result<()> {
    let mut errors = Vec::new();
    if let Err(problem) = apply_mode(
        &snapshot.device,
        snapshot.width,
        snapshot.height,
        snapshot.refresh,
        snapshot.orientation,
    ) {
        errors.push(format!("режим: {problem:#}"));
    }
    if let Some(scaling) = snapshot.scaling {
        if let Err(problem) = set_scaling(&snapshot.device, scaling) {
            errors.push(format!("масштаб: {problem:#}"));
        }
    }
    if let Some(color) = &snapshot.color {
        if let Err(problem) = set_color(&snapshot.device, color.depth, color.format, color.range) {
            errors.push(format!("цвет: {problem:#}"));
        }
    }
    if let Some(hdr) = snapshot.hdr {
        if let Err(problem) = set_hdr(&snapshot.device, hdr) {
            errors.push(format!("HDR: {problem:#}"));
        }
    }
    if let Some(ramp) = snapshot.gamma {
        if let Err(problem) = restore_gamma_ramp(&snapshot.device, &ramp) {
            errors.push(format!("гамма: {problem:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("откат дисплея неполный: {}", errors.join("; "))
    }
}

fn current_gamma_ramp(device: &str) -> Option<[u16; 768]> {
    let name = wide(device);
    // SAFETY: драйвер дисплея фиксированный, имя устройства корректно.
    let dc = unsafe {
        CreateDCW(
            w!("DISPLAY"),
            PCWSTR::from_raw(name.as_ptr()),
            PCWSTR::null(),
            None,
        )
    };
    if dc.is_invalid() {
        return None;
    }
    let mut ramp = [0u16; 768];
    // SAFETY: контекст создан нами, буфер содержит 768 значений u16.
    let read = unsafe { GetDeviceGammaRamp(dc, ramp.as_mut_ptr().cast()) };
    // SAFETY: контекст создан этой функцией.
    unsafe {
        let _ = DeleteDC(dc);
    }
    read.as_bool().then_some(ramp)
}

fn restore_gamma_ramp(device: &str, ramp: &[u16; 768]) -> Result<()> {
    let name = wide(device);
    // SAFETY: драйвер дисплея фиксированный, имя устройства корректно.
    let dc = unsafe {
        CreateDCW(
            w!("DISPLAY"),
            PCWSTR::from_raw(name.as_ptr()),
            PCWSTR::null(),
            None,
        )
    };
    if dc.is_invalid() {
        bail!("не удалось открыть контекст монитора {device}");
    }
    // SAFETY: контекст создан нами, рампа — массив из 768 значений.
    let result = unsafe { SetDeviceGammaRamp(dc, ramp.as_ptr().cast()) };
    // SAFETY: контекст создан этой функцией.
    unsafe {
        let _ = DeleteDC(dc);
    }
    if !result.as_bool() {
        bail!("гамма-рампа не восстановилась");
    }
    Ok(())
}

fn current_mode(device: &str) -> Result<DEVMODEW> {
    let name = wide(device);
    let mut mode = DEVMODEW::default();
    mode.dmSize = size_of::<DEVMODEW>() as u16;
    // SAFETY: имя устройства живёт до конца вызова, структура своя.
    if !unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::from_raw(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .as_bool()
    {
        bail!("не удалось прочитать текущий режим {device}");
    }
    Ok(mode)
}

/// Уникальные режимы монитора: разрешение, частота и глубина пикселя.
fn modes(device: &str, current: &DEVMODEW) -> Vec<DisplayModeInfo> {
    let name = wide(device);
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    let mut index = 0u32;
    loop {
        let mut mode = DEVMODEW::default();
        mode.dmSize = size_of::<DEVMODEW>() as u16;
        // SAFETY: имя устройства и структура живут до конца вызова.
        let exists = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR::from_raw(name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool();
        if !exists || index > 4096 {
            break;
        }
        index += 1;
        if mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 || mode.dmBitsPerPel < 32 {
            continue;
        }
        let refresh = if mode.dmDisplayFrequency <= 1 {
            current.dmDisplayFrequency
        } else {
            mode.dmDisplayFrequency
        };
        if seen.insert((mode.dmPelsWidth, mode.dmPelsHeight, refresh)) {
            result.push(DisplayModeInfo {
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
                refresh,
                bits: mode.dmBitsPerPel,
            });
        }
    }

    if seen.insert((
        current.dmPelsWidth,
        current.dmPelsHeight,
        current.dmDisplayFrequency,
    )) {
        result.push(DisplayModeInfo {
            width: current.dmPelsWidth,
            height: current.dmPelsHeight,
            refresh: current.dmDisplayFrequency,
            bits: current.dmBitsPerPel,
        });
    }

    result.sort_by(|a, b| {
        (b.width * b.height)
            .cmp(&(a.width * a.height))
            .then(b.width.cmp(&a.width))
            .then(b.refresh.cmp(&a.refresh))
    });
    result
}

/// Ориентация `DEVMODE` → число для интерфейса.
fn orientation(mode: &DEVMODEW) -> u32 {
    // SAFETY: поле ориентации — часть DEVMODE, заполненной Windows.
    unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation.0 }
}

fn find_target(device: &str) -> Option<(windows::Win32::Foundation::LUID, u32)> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: выходные счётчики свои.
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut info = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: массивы соответствуют запрошенным размерам.
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            info.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return None;
    }

    for path in paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        // SAFETY: заголовок заполнен, структура своя.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        if from_wide(&source.viewGdiDeviceName).eq_ignore_ascii_case(device) {
            return Some((path.targetInfo.adapterId, path.targetInfo.id));
        }
    }
    None
}

/// Какое масштабирование сейчас задано для монитора.
fn display_scaling(device: &str) -> u32 {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: выходные счётчики свои.
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
    {
        return 0;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut info = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: массивы соответствуют запрошенным размерам.
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            info.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return 0;
    }

    for path in &paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        // SAFETY: заголовок заполнен, структура своя.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        if from_wide(&source.viewGdiDeviceName).eq_ignore_ascii_case(device) {
            return path.targetInfo.scaling.0 as u32;
        }
    }
    0
}

/// Меняет масштабирование монитора средствами Windows.
pub fn set_scaling(device: &str, scaling: u32) -> Result<()> {
    if scaling == 0 {
        bail!("не указан режим масштабирования");
    }
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: выходные счётчики свои.
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
    {
        bail!("не удалось прочитать конфигурацию дисплеев");
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut info = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: массивы соответствуют запрошенным размерам.
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            info.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        bail!("не удалось прочитать конфигурацию дисплеев");
    }

    let mut found = false;
    for path in &mut paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        // SAFETY: заголовок заполнен, структура своя.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        if from_wide(&source.viewGdiDeviceName).eq_ignore_ascii_case(device) {
            path.targetInfo.scaling = DISPLAYCONFIG_SCALING(scaling as i32);
            found = true;
            break;
        }
    }
    if !found {
        bail!("выход монитора {device} не найден");
    }

    // Конфигурацию передаём как есть: изменилось только масштабирование.
    // Без этого флага Windows пытается пересобрать пути и отвечает
    // «неверный параметр» на некоторых драйверах.
    let flags = SDC_APPLY | SDC_SAVE_TO_DATABASE | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
    // SAFETY: пути и режимы получены из системы и изменены только в scaling.
    let status = unsafe { SetDisplayConfig(Some(&paths), Some(&info), flags) };
    if status != ERROR_SUCCESS.0 as i32 {
        bail!("масштабирование не применилось (код {status})");
    }
    Ok(())
}

/// Поддерживает ли монитор HDR и включён ли он сейчас.
fn hdr_state(device: &str) -> Option<(bool, bool)> {
    let (adapter, id) = find_target(device)?;
    let mut info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
    info.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
    info.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
    info.header.adapterId = adapter;
    info.header.id = id;
    // SAFETY: заголовок и структура заполнены по SDK.
    if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 {
        return None;
    }
    // SAFETY: поле-объединение заполнил DisplayConfig.
    let value = unsafe { info.Anonymous.value };
    Some((value & 1 != 0, value & 2 != 0))
}

/// Включает или выключает HDR.
pub fn set_hdr(device: &str, enabled: bool) -> Result<()> {
    let (adapter, id) =
        find_target(device).with_context(|| format!("не удалось найти выход HDR для {device}"))?;
    let mut state = DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE::default();
    state.header.r#type = DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE;
    state.header.size = size_of::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>() as u32;
    state.header.adapterId = adapter;
    state.header.id = id;
    // Младший бит — enableAdvancedColor.
    state.Anonymous.value = u32::from(enabled);
    // SAFETY: структура заполнена по SDK.
    let status = unsafe { DisplayConfigSetDeviceInfo(&state.header) };
    if status != 0 {
        bail!("HDR не переключился: код {status}");
    }
    Ok(())
}

/// Меняет разрешение, частоту и ориентацию.
pub fn apply_mode(
    device: &str,
    width: u32,
    height: u32,
    refresh: u32,
    orientation_value: u32,
) -> Result<()> {
    if width < 320 || height < 200 || refresh == 0 {
        bail!("недопустимый режим");
    }
    let mut mode = current_mode(device)?;
    mode.dmPelsWidth = width;
    mode.dmPelsHeight = height;
    mode.dmDisplayFrequency = refresh;
    mode.dmFields =
        mode.dmFields | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_DISPLAYORIENTATION;
    // SAFETY: объединение заполнено Windows; меняем только ориентацию.
    unsafe {
        let mut position = mode.Anonymous1.Anonymous2;
        position.dmDisplayOrientation = DEVMODE_DISPLAY_ORIENTATION(orientation_value.min(3));
        mode.Anonymous1.Anonymous2 = position;
    }

    let name = wide(device);
    let name_ptr = PCWSTR::from_raw(name.as_ptr());
    // SAFETY: структура и имя живут до конца вызова.
    let test = unsafe { ChangeDisplaySettingsExW(name_ptr, Some(&mode), None, CDS_TEST, None) };
    if test != DISP_CHANGE_SUCCESSFUL {
        bail!(
            "режим {width}×{height} {refresh} Гц не поддерживается (код {})",
            test.0
        );
    }
    // SAFETY: та же проверенная структура, запись в реестр дисплея.
    let result =
        unsafe { ChangeDisplaySettingsExW(name_ptr, Some(&mode), None, CDS_UPDATEREGISTRY, None) };
    if result != DISP_CHANGE_SUCCESSFUL {
        bail!("режим не применился (код {})", result.0);
    }
    Ok(())
}

/// Строит гамма-рампу по яркости, контрасту и гамме.
fn gamma_ramp(brightness: i32, contrast: i32, gamma: f32) -> [u16; 768] {
    let brightness = (brightness.clamp(-100, 100) as f32) / 100.0;
    let contrast = (contrast.clamp(-100, 100) as f32) / 100.0;
    let gamma = gamma.clamp(0.5, 2.5);
    let mut ramp = [0u16; 768];
    for i in 0..256 {
        let x = i as f32 / 255.0;
        let mut value = x.powf(1.0 / gamma);
        value = (value - 0.5) * (1.0 + contrast) + 0.5;
        value += brightness * 0.5;
        let value = (value.clamp(0.0, 1.0) * 65535.0).round() as u16;
        ramp[i] = value;
        ramp[256 + i] = value;
        ramp[512 + i] = value;
    }
    ramp
}

/// Применяет яркость, контраст и гамму к монитору.
pub fn apply_gamma(device: &str, brightness: i32, contrast: i32, gamma: f32) -> Result<()> {
    let ramp = gamma_ramp(brightness, contrast, gamma);
    let name = wide(device);
    // SAFETY: драйвер дисплея фиксированный, имя устройства корректно.
    let dc = unsafe {
        CreateDCW(
            w!("DISPLAY"),
            PCWSTR::from_raw(name.as_ptr()),
            PCWSTR::null(),
            None,
        )
    };
    if dc.is_invalid() {
        bail!("не удалось открыть контекст монитора {device}");
    }
    // SAFETY: контекст создан нами, рампа — массив из 768 значений.
    let result = unsafe { SetDeviceGammaRamp(dc, ramp.as_ptr() as *const c_void) };
    // SAFETY: контекст создан нами и больше не нужен.
    unsafe {
        let _ = DeleteDC(dc);
    }
    if !result.as_bool() {
        bail!("гамма не применилась");
    }
    Ok(())
}

/// Все активные мониторы.
pub fn list() -> Result<Vec<DisplayInfo>> {
    let color = kv_nvapi::display::ColorControl::open().ok();
    let mut displays = Vec::new();
    let mut adapter_index = 0u32;
    loop {
        let mut adapter = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: структура своя, индекс перебирается по порядку.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), adapter_index, &mut adapter, 0) }.as_bool()
        {
            break;
        }
        adapter_index += 1;
        if adapter.StateFlags.0 & DISPLAY_DEVICE_ACTIVE.0 == 0 {
            continue;
        }

        let device = from_wide(&adapter.DeviceName);
        let adapter_name = from_wide(&adapter.DeviceString);
        let primary = adapter.StateFlags.0 & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0;
        let current = match current_mode(&device) {
            Ok(mode) => mode,
            Err(_) => continue,
        };

        let mut monitor = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: имя адаптера живёт до конца вызова.
        let monitor_name = if unsafe {
            EnumDisplayDevicesW(
                PCWSTR::from_raw(adapter.DeviceName.as_ptr()),
                0,
                &mut monitor,
                0,
            )
        }
        .as_bool()
        {
            from_wide(&monitor.DeviceString)
        } else {
            String::new()
        };

        let color_info = color.as_ref().and_then(|control| {
            control.query(&device).ok().map(|state| DisplayColorInfo {
                depth: state.bpc,
                format: state.format,
                range: state.range,
            })
        });
        let (hdr_supported, hdr_enabled) = hdr_state(&device).unwrap_or((false, false));

        displays.push(DisplayInfo {
            device: device.clone(),
            adapter: adapter_name,
            monitor: monitor_name,
            primary,
            width: current.dmPelsWidth,
            height: current.dmPelsHeight,
            refresh: current.dmDisplayFrequency,
            bits: current.dmBitsPerPel,
            orientation: orientation(&current),
            color: color_info,
            hdr_supported,
            hdr_enabled,
            scaling: display_scaling(&device),
            modes: modes(&device, &current),
        });
    }

    displays.sort_by(|a, b| b.primary.cmp(&a.primary).then(a.adapter.cmp(&b.adapter)));
    Ok(displays)
}

/// Меняет параметры цвета NVIDIA.
pub fn set_color(device: &str, depth: u32, format: u32, range: u32) -> Result<()> {
    let control = kv_nvapi::display::ColorControl::open()?;
    control
        .set(device, depth, format, range)
        .with_context(|| format!("цвет не применился для {device}"))
}

/// Папка с CRU: рядом с программой или в корне проекта при разработке.
fn cru_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("не удалось определить путь программы")?;
    let mut candidates = Vec::new();
    if let Some(dir) = exe.parent() {
        candidates.push(dir.join("cru"));
        candidates.push(dir.join("cru-1.5.3"));
    }
    for ancestor in exe.ancestors().skip(1).take(4) {
        candidates.push(ancestor.join("cru-1.5.3"));
    }
    for dir in candidates {
        if dir.join("CRU.exe").is_file() {
            return Ok(dir);
        }
    }
    bail!("CRU не найден рядом с программой")
}

/// Запускает CRU или его служебную утилиту от имени администратора.
pub fn open_tool(tool: &str) -> Result<()> {
    if tool == "nvidia" {
        return open_nvidia_control_panel();
    }
    let file = match tool {
        "cru" => "CRU.exe",
        "reset" => "reset-all.exe",
        "restart" => "restart64.exe",
        _ => bail!("неизвестная утилита"),
    };
    let path = cru_dir()?.join(file);
    if !path.is_file() {
        bail!("файл {file} не найден");
    }
    crate::nvapps::launch_elevated(&path.to_string_lossy(), "")
}

fn nvidia_panel_path(root: &Path) -> PathBuf {
    root.join("NVIDIA Corporation")
        .join("Control Panel Client")
        .join("nvcplui.exe")
}

fn open_nvidia_control_panel() -> Result<()> {
    let mut candidates = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(root) = std::env::var_os(variable) {
            candidates.push(nvidia_panel_path(Path::new(&root)));
        }
    }
    if let Some(root) = std::env::var_os("SystemRoot") {
        candidates.push(Path::new(&root).join("System32").join("nvcplui.exe"));
    }
    let path = candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| anyhow::anyhow!("NVIDIA Control Panel не найдена"))?;
    std::process::Command::new(&path)
        .spawn()
        .with_context(|| format!("не удалось открыть NVIDIA Control Panel: {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn гамма_рампа_нейтральна_по_умолчанию() {
        let ramp = gamma_ramp(0, 0, 1.0);
        assert_eq!(ramp[0], 0);
        assert_eq!(ramp[255], 65535);
        assert!(ramp[128] > 32000 && ramp[128] < 33500);
        assert_eq!(ramp[128], ramp[384]);
    }

    #[test]
    fn watchdog_срабатывает_ровно_после_дедлайна() {
        let snapshot = DisplaySnapshot {
            device: r"\\.\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            refresh: 60,
            orientation: 0,
            color: None,
            hdr: None,
            scaling: None,
            gamma: None,
        };
        let watchdog = DisplayWatchdog::new(snapshot);
        assert!(!watchdog.expired(watchdog.deadline - std::time::Duration::from_nanos(1)));
        assert!(watchdog.expired(watchdog.deadline));
    }

    #[test]
    fn путь_панели_nvidia_проверяется_в_известном_каталоге() {
        assert_eq!(
            nvidia_panel_path(PathBuf::from(r"C:\Program Files").as_path()),
            PathBuf::from(r"C:\Program Files\NVIDIA Corporation\Control Panel Client\nvcplui.exe")
        );
    }

    #[test]
    fn cru_находится_рядом_с_проектом() {
        let dir = cru_dir().expect("CRU должен лежать в cru-1.5.3");
        assert!(dir.join("CRU.exe").is_file());
        assert!(dir.join("reset-all.exe").is_file());
    }

    #[test]
    fn яркость_поднимает_чёрный() {
        let ramp = gamma_ramp(50, 0, 1.0);
        assert!(ramp[0] > 0);
    }
}
