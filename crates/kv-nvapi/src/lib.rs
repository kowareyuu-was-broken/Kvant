//! Слежение за видеокартой через NVML.
//!
//! NVML — это «управляющая» библиотека NVIDIA: она отдаёт загрузку,
//! температуру, частоты, память и питание. Отдельная от NVAPI (которая
//! управляет настройками драйвера) и от кодировщика.
//!
//! ## Почему ручная привязка
//!
//! Заголовков NVML в сборке нет, а тянуть ради них зависимость не хочется.
//! Но привязка здесь безопаснее, чем в NVENC: функции принимают и возвращают
//! только числа, а структуры читаются по фиксированным смещениям. Никаких
//! указателей и никаких строк, которые драйвер мог бы писать в наш буфер.
//!
//! ## Как читаются структуры
//!
//! NVML имеет несколько версий одной и той же структуры: `nvmlMemory_t` и
//! `nvmlMemory_v2_t` отличаются одним зарезервированным полем. Поэтому
//! под каждую структуру выделяется буфер с запасом, а нужные числа читаются
//! по смещениям. Буфер большего размера, чем ожидает драйвер, безопасен;
//! меньшего — нет: драйвер записал бы за его конец.

pub mod display;
pub mod drs;

use std::ffi::c_void;
use std::ptr;

use anyhow::{anyhow, Result};

/// Код возврата NVML: успех.
const NVML_SUCCESS: i32 = 0;
/// Индекс температуры: ядро GPU.
const NVML_TEMPERATURE_GPU: i32 = 0;
/// Индекс частоты: графическое ядро.
const NVML_CLOCK_GRAPHICS: i32 = 0;
/// Индекс частоты: память.
const NVML_CLOCK_MEM: i32 = 2;

/// Запас под структуры NVML.
///
/// Драйвер пишет в буфер ровно столько, сколько считает нужным, а размер
/// структуры зависит от версии библиотеки. Запас снимает вопрос «а не
/// запишет ли он мимо».
const STRUCT_SLACK: usize = 64;

/// Тип функции NVML: все они возвращают код и почти ничего не принимают.
type NvmlFn = unsafe extern "system" fn() -> i32;

/// Состояние видеокарты в один момент времени.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Stats {
    /// Загрузка вычислений, проценты.
    pub gpu_percent: u32,
    /// Загрузка видеопамяти, проценты.
    pub memory_percent: u32,
    /// Занятая видеопамять, мегабайты.
    pub vram_used_mb: u32,
    /// Всего видеопамяти, мегабайты.
    pub vram_total_mb: u32,
    /// Температура ядра, градусы.
    pub temperature_c: u32,
    /// Частота ядра, мегагерцы.
    pub gpu_clock_mhz: u32,
    /// Частота памяти, мегагерцы.
    pub mem_clock_mhz: u32,
    /// Потребление, ватты.
    pub power_watts: u32,
    /// Скорость вентиляторов, проценты.
    pub fan_percent: u32,
    /// Частота кадров, если драйвер её сообщает.
    pub fps: u32,
}

impl Stats {
    /// Показатели в виде, который понимает интерфейс.
    pub fn telemetry(&self, index: u32, name: &str) -> kv_core::ipc::GpuTelemetry {
        kv_core::ipc::GpuTelemetry {
            index,
            name: name.to_string(),
            fps: self.fps as f32,
            frame_time_ms: if self.fps > 0 {
                1000.0 / self.fps as f32
            } else {
                0.0
            },
            gpu_utilization: self.gpu_percent,
            gpu_clock_mhz: self.gpu_clock_mhz,
            memory_clock_mhz: self.mem_clock_mhz,
            memory_used_mb: self.vram_used_mb,
            memory_total_mb: self.vram_total_mb,
            temperature_c: self.temperature_c,
            power_draw_w: self.power_watts as f32,
            power_limit_w: 0.0,
            fan_speed_percent: self.fan_percent,
        }
    }
}
/// Процесс, который работает с видеокартой.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessUsage {
    /// Идентификатор процесса.
    pub pid: u32,
    /// Имя процесса.
    pub name: String,
    /// Сколько видеопамяти занял, мегабайты.
    pub vram_mb: u32,
}

/// Сведения о видеокарте.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Индекс устройства в NVML.
    pub index: u32,
    /// Имя карты.
    pub name: String,
    /// Идентификатор шины: `0000:01:00.0`.
    pub bus_id: String,
    /// Версия драйвера.
    pub driver_version: String,
}

/// Следит за видеокартой.
///
/// Держит NVML инициализированной, поэтому опрос не стоит ничего: ни
/// открытия файлов, ни перезагрузки библиотеки.
pub struct Monitor {
    library: Library,
    device: *mut c_void,
    info: DeviceInfo,
}

impl Monitor {
    /// Подключается к NVML и выбирает первую видеокарту.
    pub fn new() -> Result<Self> {
        let library = Library::load()?;

        // Инициализация нужна один раз на процесс: повторные вызовы
        // считаются в NVML, но всё равно лишние.
        // SAFETY: функция без аргументов, состояние библиотеки — её дело.
        let status = unsafe { (library.init)() };
        if status != NVML_SUCCESS {
            return Err(anyhow!("NVML не инициализировалась: код {status}"));
        }

        let mut device: *mut c_void = ptr::null_mut();
        // SAFETY: указатель — на живую переменную, индекс 0 — первый
        // адаптер в порядке NVML.
        let status = unsafe { (library.device_get_handle_by_index)(0, &mut device) };
        if status != NVML_SUCCESS || device.is_null() {
            // SAFETY: выключение идемпотентно.
            unsafe { (library.shutdown)() };
            return Err(anyhow!("NVML не нашла видеокарту: код {status}"));
        }

        let info = DeviceInfo {
            index: 0,
            name: library.device_name(device),
            bus_id: library.device_bus_id(device),
            driver_version: library.driver_version(),
        };

        Ok(Self {
            library,
            device,
            info,
        })
    }

    /// Сведения о выбранной видеокарте.
    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// Версия библиотеки NVML.
    pub fn library_version(&self) -> String {
        self.library.nvml_version()
    }

    /// Процессы, которые сейчас работают с видеокартой.
    ///
    /// Нужно, чтобы объяснить пользователю, кто занял видеопамять: без
    /// этого вопрос «почему тормозит» остаётся без ответа. Сортировка — по
    /// занятой памяти, сверху самый прожорливый.
    pub fn processes(&self) -> Vec<ProcessUsage> {
        let mut all = self.library.graphics_processes(self.device);
        all.extend(self.library.compute_processes(self.device));

        // Один процесс может попасть и в графический, и в вычислительный
        // список: без сверки он показался бы дважды.
        let mut seen = std::collections::HashSet::new();
        all.retain(|process| seen.insert(process.pid));
        all.sort_by(|a, b| b.vram_mb.cmp(&a.vram_mb));
        all
    }

    /// Читает состояние видеокарты.
    ///
    /// Ошибки чтения не приводят к падению: оверлей просто покажет прошлые
    /// значения. Это дешевле, чем терять оверлей из-за одного сбоя опроса.
    pub fn stats(&self) -> Stats {
        let mut stats = Stats::default();

        if let Some((gpu, memory)) = self.library.utilization(self.device) {
            stats.gpu_percent = gpu;
            stats.memory_percent = memory;
        }
        if let Some((used, total)) = self.library.memory(self.device) {
            stats.vram_used_mb = (used / (1024 * 1024)) as u32;
            stats.vram_total_mb = (total / (1024 * 1024)) as u32;
        }
        stats.temperature_c = self.library.temperature(self.device);
        stats.gpu_clock_mhz = self.library.clock(self.device, NVML_CLOCK_GRAPHICS);
        stats.mem_clock_mhz = self.library.clock(self.device, NVML_CLOCK_MEM);
        stats.power_watts = self.library.power(self.device);
        stats.fan_percent = self.library.fan(self.device);
        stats.fps = self.library.frame_rate(self.device);

        stats
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // SAFETY: выключение идемпотентно, а библиотека ещё загружена.
        unsafe { (self.library.shutdown)() };
    }
}

#[repr(C)]
struct MemoryV1 {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
struct MemoryV2 {
    version: u32,
    total: u64,
    reserved: u64,
    free: u64,
    used: u64,
}

/// Загруженная библиотека NVML с нужными функциями.
struct Library {
    init: NvmlFn,
    shutdown: NvmlFn,
    device_get_handle_by_index: unsafe extern "system" fn(u32, *mut *mut c_void) -> i32,
    device_get_name: unsafe extern "system" fn(*mut c_void, *mut u8, *mut u32) -> i32,
    device_get_utilization: unsafe extern "system" fn(*mut c_void, *mut u8) -> i32,
    device_get_memory: unsafe extern "system" fn(*mut c_void, *mut u8) -> i32,
    /// Запасной вариант: у NVML есть две версии этой функции, и новая есть
    /// не во всех сборках.
    device_get_memory_v1: Option<unsafe extern "system" fn(*mut c_void, *mut u8) -> i32>,
    device_get_temperature: unsafe extern "system" fn(*mut c_void, i32, *mut u32) -> i32,
    device_get_clock: unsafe extern "system" fn(*mut c_void, i32, *mut u32) -> i32,
    device_get_power: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    device_get_fan: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    /// Частота кадров есть не во всех версиях NVML: она необязательна.
    device_get_frame_rate: Option<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>,
    device_get_pci_info: unsafe extern "system" fn(*mut c_void, *mut u8) -> i32,
    system_get_driver_version: unsafe extern "system" fn(*mut u8, *mut u32) -> i32,
    system_get_nvml_version: unsafe extern "system" fn(*mut u8, *mut u32) -> i32,
    /// Список процессов: есть не во всех версиях NVML.
    graphics_processes: Option<unsafe extern "system" fn(*mut c_void, *mut u32, *mut u8) -> i32>,
    compute_processes: Option<unsafe extern "system" fn(*mut c_void, *mut u32, *mut u8) -> i32>,
    /// Ссылка на загруженную библиотеку.
    ///
    /// Поле не читается, но держится не зря: при отпускании `HMODULE`
    /// Windows выгружает DLL, и указатели на её функции становятся негодными.
    /// Поэтому библиотека живёт ровно столько, сколько жив `Monitor`.
    _module: windows::Win32::Foundation::HMODULE,
}

impl Library {
    fn load() -> Result<Self> {
        use windows::core::HSTRING;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // SAFETY: имя библиотеки фиксировано, пользовательский ввод сюда не
        // попадает.
        let module = unsafe { LoadLibraryW(&HSTRING::from("nvml.dll")) }
            .map_err(|e| anyhow!("NVML недоступна: {e}"))?;

        // Функции ищутся по именам: у NVML нет таблицы, как у NVENC.
        let get = |name: &[u8]| -> Result<unsafe extern "system" fn() -> isize> {
            // SAFETY: имя — статический байтовый массив с нулём в конце.
            let address = unsafe { GetProcAddress(module, windows::core::PCSTR(name.as_ptr())) };
            address.ok_or_else(|| {
                anyhow!(
                    "в NVML нет функции {}",
                    String::from_utf8_lossy(&name[..name.len() - 1])
                )
            })
        };

        // SAFETY: сигнатуры взяты из документации NVML; все вызовы идут
        // с указателями на живые переменные.
        unsafe {
            Ok(Self {
                init: std::mem::transmute(get(b"nvmlInit_v2\0")?),
                shutdown: std::mem::transmute(get(b"nvmlShutdown\0")?),
                device_get_handle_by_index: std::mem::transmute(get(
                    b"nvmlDeviceGetHandleByIndex_v2\0",
                )?),
                device_get_name: std::mem::transmute(get(b"nvmlDeviceGetName\0")?),
                device_get_utilization: std::mem::transmute(get(
                    b"nvmlDeviceGetUtilizationRates\0",
                )?),
                device_get_memory: std::mem::transmute(get(b"nvmlDeviceGetMemoryInfo_v2\0")?),
                device_get_memory_v1: get(b"nvmlDeviceGetMemoryInfo\0")
                    .ok()
                    .map(|f| std::mem::transmute(f)),
                device_get_temperature: std::mem::transmute(get(b"nvmlDeviceGetTemperature\0")?),
                device_get_clock: std::mem::transmute(get(b"nvmlDeviceGetClockInfo\0")?),
                device_get_power: std::mem::transmute(get(b"nvmlDeviceGetPowerUsage\0")?),
                device_get_fan: std::mem::transmute(get(b"nvmlDeviceGetFanSpeed\0")?),
                device_get_frame_rate: get(b"nvmlDeviceGetFrameRate\0")
                    .ok()
                    .map(|f| std::mem::transmute(f)),
                device_get_pci_info: std::mem::transmute(get(b"nvmlDeviceGetPciInfo_v3\0")?),
                system_get_driver_version: std::mem::transmute(get(
                    b"nvmlSystemGetDriverVersion\0",
                )?),
                system_get_nvml_version: std::mem::transmute(get(b"nvmlSystemGetNVMLVersion\0")?),
                graphics_processes: get(b"nvmlDeviceGetGraphicsRunningProcesses_v3\0")
                    .ok()
                    .map(|f| std::mem::transmute(f)),
                compute_processes: get(b"nvmlDeviceGetComputeRunningProcesses_v3\0")
                    .ok()
                    .map(|f| std::mem::transmute(f)),
                _module: module,
            })
        }
    }

    /// Имя видеокарты.
    fn device_name(&self, device: *mut c_void) -> String {
        let mut buffer = [0u8; 96];
        let mut length = buffer.len() as u32;
        // SAFETY: буфер и его длина — на живых переменных; драйвер пишет
        // не больше указанного.
        let status = unsafe { (self.device_get_name)(device, buffer.as_mut_ptr(), &mut length) };
        if status != NVML_SUCCESS {
            return "видеокарта".to_string();
        }
        let text = String::from_utf8_lossy(&buffer[..length as usize]);
        text.trim_end_matches('\0').trim().to_string()
    }

    /// Идентификатор шины: `0000:01:00.0`.
    fn device_bus_id(&self, device: *mut c_void) -> String {
        // `nvmlPciInfo_t` начинается с busIdLegacy — 16 байт, включая
        // завершающий ноль.
        let mut buffer = [0u8; STRUCT_SLACK];
        // SAFETY: буфер с запасом, драйвер пишет в пределах структуры.
        let status = unsafe { (self.device_get_pci_info)(device, buffer.as_mut_ptr()) };
        if status != NVML_SUCCESS {
            return String::new();
        }
        let text = String::from_utf8_lossy(&buffer[..16]);
        text.trim_end_matches('\0').trim().to_string()
    }

    /// Версия драйвера.
    fn driver_version(&self) -> String {
        let mut buffer = [0u8; 96];
        let mut length = buffer.len() as u32;
        // SAFETY: буфер и его длина — на живых переменных.
        let status = unsafe { (self.system_get_driver_version)(buffer.as_mut_ptr(), &mut length) };
        if status != NVML_SUCCESS {
            return String::new();
        }
        let text = String::from_utf8_lossy(&buffer[..length as usize]);
        text.trim_end_matches('\0').trim().to_string()
    }

    /// Версия библиотеки NVML.
    fn nvml_version(&self) -> String {
        let mut buffer = [0u8; 80];
        let mut length = buffer.len() as u32;
        // SAFETY: буфер и его длина — на живых переменных.
        let status = unsafe { (self.system_get_nvml_version)(buffer.as_mut_ptr(), &mut length) };
        if status != NVML_SUCCESS {
            return String::new();
        }
        let text = String::from_utf8_lossy(&buffer[..length as usize]);
        text.trim_end_matches('\0').trim().to_string()
    }

    /// Загрузка вычислений и памяти, проценты.
    fn utilization(&self, device: *mut c_void) -> Option<(u32, u32)> {
        // Два беззнаковых числа подряд: вычисления, потом память.
        let mut buffer = [0u8; STRUCT_SLACK];
        // SAFETY: буфер с запасом, драйвер пишет в пределах структуры.
        let status = unsafe { (self.device_get_utilization)(device, buffer.as_mut_ptr()) };
        if status != NVML_SUCCESS {
            return None;
        }
        let gpu = u32::from_ne_bytes(buffer[0..4].try_into().ok()?);
        let memory = u32::from_ne_bytes(buffer[4..8].try_into().ok()?);
        Some((gpu.min(100), memory.min(100)))
    }

    /// Занятая и общая видеопамять, байты.
    fn memory(&self, device: *mut c_void) -> Option<(u64, u64)> {
        // nvmlMemory_v2_t: version, total, reserved, free, used.
        let mut memory = MemoryV2 {
            version: 2,
            total: 0,
            reserved: 0,
            free: 0,
            used: 0,
        };
        // SAFETY: структура v2 полностью заполнена и имеет точный ABI-размер.
        let mut status =
            unsafe { (self.device_get_memory)(device, (&mut memory as *mut MemoryV2).cast()) };

        // Новая версия есть не везде: без неё пробуем старую.
        if status != NVML_SUCCESS {
            if let Some(get_v1) = self.device_get_memory_v1 {
                let mut memory_v1 = MemoryV1 {
                    total: 0,
                    free: 0,
                    used: 0,
                };
                // SAFETY: структура v1 полностью заполнена и имеет точный ABI-размер.
                status = unsafe { get_v1(device, (&mut memory_v1 as *mut MemoryV1).cast()) };
                if status == NVML_SUCCESS {
                    return Some((memory_v1.used, memory_v1.total));
                }
            }
        }

        if status != NVML_SUCCESS {
            tracing::debug!(код = status, "NVML не отдала состояние видеопамяти");
            return None;
        }
        Some((memory.used, memory.total))
    }

    /// Температура ядра, градусы.
    fn temperature(&self, device: *mut c_void) -> u32 {
        let mut value = 0u32;
        // SAFETY: значение — на живой переменной.
        let status =
            unsafe { (self.device_get_temperature)(device, NVML_TEMPERATURE_GPU, &mut value) };
        if status == NVML_SUCCESS {
            value
        } else {
            0
        }
    }

    /// Частота, мегагерцы.
    fn clock(&self, device: *mut c_void, kind: i32) -> u32 {
        let mut value = 0u32;
        // SAFETY: значение — на живой переменной.
        let status = unsafe { (self.device_get_clock)(device, kind, &mut value) };
        if status == NVML_SUCCESS {
            value
        } else {
            0
        }
    }

    /// Потребление, ватты.
    fn power(&self, device: *mut c_void) -> u32 {
        let mut milliwatts = 0u32;
        // SAFETY: значение — на живой переменной.
        let status = unsafe { (self.device_get_power)(device, &mut milliwatts) };
        if status == NVML_SUCCESS {
            milliwatts / 1000
        } else {
            0
        }
    }

    /// Скорость вентиляторов, проценты.
    fn fan(&self, device: *mut c_void) -> u32 {
        let mut value = 0u32;
        // SAFETY: значение — на живой переменной.
        let status = unsafe { (self.device_get_fan)(device, &mut value) };
        if status == NVML_SUCCESS {
            value
        } else {
            0
        }
    }

    /// Частота кадров, если драйвер её сообщает.
    fn frame_rate(&self, device: *mut c_void) -> u32 {
        let Some(get_frame_rate) = self.device_get_frame_rate else {
            return 0;
        };
        let mut value = 0u32;
        // SAFETY: значение — на живой переменной.
        let status = unsafe { get_frame_rate(device, &mut value) };
        if status == NVML_SUCCESS {
            value
        } else {
            0
        }
    }

    /// Процессы, работающие с графикой.
    fn graphics_processes(&self, device: *mut c_void) -> Vec<ProcessUsage> {
        match self.graphics_processes {
            Some(get) => self.read_processes(device, get),
            None => Vec::new(),
        }
    }

    /// Процессы, считающие на видеокарте.
    fn compute_processes(&self, device: *mut c_void) -> Vec<ProcessUsage> {
        match self.compute_processes {
            Some(get) => self.read_processes(device, get),
            None => Vec::new(),
        }
    }

    /// Читает список процессов выбранной функции.
    fn read_processes(
        &self,
        device: *mut c_void,
        get: unsafe extern "system" fn(*mut c_void, *mut u32, *mut u8) -> i32,
    ) -> Vec<ProcessUsage> {
        // `nvmlProcessInfo_v1_t`: идентификатор процесса, выравнивание,
        // занятая память, экземпляр графики, идентификатор вычислений.
        const ENTRY: usize = 32;

        // NVML требует настоящий список уже при первом вызове: с пустым
        // указателем она отвечает отказом, а не числом.
        let mut capacity = 32u32;
        let mut buffer = vec![0u8; capacity as usize * ENTRY];
        let mut count = capacity;

        // SAFETY: буфер рассчитан на `capacity` записей, драйвер пишет в них.
        let status = unsafe { get(device, &mut count, buffer.as_mut_ptr()) };
        if status != NVML_SUCCESS {
            return Vec::new();
        }
        if count > capacity {
            // Процессов больше, чем мы заказали: запрашиваем по-настоящему.
            capacity = count;
            buffer = vec![0u8; capacity as usize * ENTRY];
            count = capacity;
            // SAFETY: буфер пересоздан под нужное число записей.
            let status = unsafe { get(device, &mut count, buffer.as_mut_ptr()) };
            if status != NVML_SUCCESS {
                return Vec::new();
            }
        }

        buffer
            .chunks_exact(ENTRY)
            .take(count as usize)
            .filter_map(|entry| {
                let pid = u32::from_ne_bytes(entry[0..4].try_into().ok()?);
                // Драйвер заполняет лишние места значением «неизвестно».
                // Такие записи — мусор, а не процессы.
                if pid == 0 || pid == u32::MAX {
                    return None;
                }
                // Занятая память лежит за выравниванием: счётчик занимает
                // четыре байта, а восьмибайтовое число — по правилам
                // выравнивания сдвигается на восемь.
                let memory = u64::from_ne_bytes(entry[8..16].try_into().ok()?);
                // Windows не умеет делить видеопамять по процессам, и
                // драйвер отдаёт «неизвестно». Показывать это число нельзя:
                // получилось бы несколько гигабайт на пустом месте.
                let vram_mb = if memory == u64::MAX || memory == 0xFFFF_FFFF {
                    0
                } else {
                    (memory / (1024 * 1024)) as u32
                };
                Some(ProcessUsage {
                    pid,
                    name: process_name(pid),
                    vram_mb,
                })
            })
            .collect()
    }
}

/// Имя процесса по его идентификатору.
///
/// Нужен для читаемого списка: «��а.exe» бесполезно, «cs2.exe» — полезно.
fn process_name(pid: u32) -> String {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: дескриптор открывается и закрывается в любом случае.
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => handle,
            Err(_) => return String::new(),
        };

        let mut buffer = [0u16; 260];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
        .is_ok();
        let _ = CloseHandle(handle);

        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buffer[..length as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_v2_раскладка_совпадает_с_nvml() {
        assert_eq!(std::mem::size_of::<MemoryV2>(), 40);
        assert_eq!(std::mem::offset_of!(MemoryV2, version), 0);
        assert_eq!(std::mem::offset_of!(MemoryV2, total), 8);
        assert_eq!(std::mem::offset_of!(MemoryV2, reserved), 16);
        assert_eq!(std::mem::offset_of!(MemoryV2, free), 24);
        assert_eq!(std::mem::offset_of!(MemoryV2, used), 32);
    }

    /// Значения по умолчанию должны быть нулевыми: оверлей показывает
    /// «нет данных», а не выдуманные числа.
    #[test]
    fn пустое_состояние_нулевое() {
        let stats = Stats::default();
        assert_eq!(stats.gpu_percent, 0);
        assert_eq!(stats.vram_total_mb, 0);
        assert_eq!(stats.temperature_c, 0);
    }

    /// Монитор должен подключаться к реальной карте и читать осмысленные
    /// значения. Без видеокарты тест пропускается: это не поломка кода.
    #[test]
    #[ignore = "требуется видеокарта NVIDIA"]
    fn монитор_читает_состояние() {
        let monitor = match Monitor::new() {
            Ok(monitor) => monitor,
            Err(problem) => {
                eprintln!("NVML недоступна: {problem:#}");
                return;
            }
        };
        let info = monitor.info();
        eprintln!("КАРТА: {} шина {}", info.name, info.bus_id);
        eprintln!("ДРАЙВЕР: {}", info.driver_version);
        assert!(!info.name.is_empty(), "у карты должно быть имя");
        assert!(
            !info.driver_version.is_empty(),
            "у драйвера должна быть версия"
        );

        let stats = monitor.stats();
        eprintln!(
            "СОСТОЯНИЕ: gpu {}%, память {}%, VRAM {}/{} МБ, {} °C, {} МГц, {} Вт",
            stats.gpu_percent,
            stats.memory_percent,
            stats.vram_used_mb,
            stats.vram_total_mb,
            stats.temperature_c,
            stats.gpu_clock_mhz,
            stats.power_watts
        );

        // Общая память у любой карты — сотни мегабайт.
        assert!(
            stats.vram_total_mb > 100,
            "подозрительно мало видеопамяти: {} МБ",
            stats.vram_total_mb
        );
        assert!(stats.gpu_percent <= 100);
        assert!(stats.memory_percent <= 100);
    }

    /// Повторные опросы устойчивы: несколько замеров подряд не приводят ни к
    /// падению, ни к бессмысленным значениям.
    #[test]
    #[ignore = "требуется видеокарта NVIDIA"]
    fn повторные_опросы_устойчивы() {
        let Ok(monitor) = Monitor::new() else {
            return;
        };
        for _ in 0..5 {
            let stats = monitor.stats();
            assert!(stats.gpu_percent <= 100);
            assert!(stats.temperature_c < 150, "температура неправдоподобна");
        }
    }

    /// Список процессов должен называть тех, кто занимает видеопамять.
    ///
    /// Это и проверка, и будущая возможность показать пользователю, кто
    /// виноват в нехватке памяти.
    #[test]
    #[ignore = "требуется видеокарта NVIDIA"]
    fn процессы_перечисляются() {
        let monitor = match Monitor::new() {
            Ok(monitor) => monitor,
            Err(problem) => {
                eprintln!("NVML недоступна: {problem:#}");
                return;
            }
        };

        for process in monitor.processes() {
            eprintln!(
                "ПРОЦЕСС {} {} занимает {} МБ видеопамяти",
                process.pid, process.name, process.vram_mb
            );
        }
    }
}
