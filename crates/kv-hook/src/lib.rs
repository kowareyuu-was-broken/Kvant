//! Перехват кадров внутри игры.
//!
//! ## Зачем DLL
//!
//! В эксклюзивном полном экране игра забирает дисплей целиком: отдельное
//! окно поверх неё не сканируется на монитор, а Windows Graphics Capture
//! получает чёрный кадр. Единственный способ увидеть такую картинку —
//! оказаться внутри процесса игры на пути отрисовки.
//!
//! DLL перехватывает `IDXGISwapChain::Present` и отдаёт последний задний
//! буфер агенту общей текстурой Direct3D. Копирование остаётся на
//! видеокарте, поэтому перехват не останавливает игру на процессоре.
//!
//! ## Чего здесь нет
//!
//! Здесь нет ни записи, ни кодирования, ни звука: DLL только отдаёт кадры.
//! Всё остальное делает агент, как и при обычном захвате. Если запись
//! выключена, перехват ничего не копирует и почти ничего не стоит.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kv_hook_proto as proto;
use kv_hook_proto::Control;
use minhook::MinHook;

mod filter;
mod hud;
use windows::core::{w, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDeviceAndSwapChain, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_FLAG,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC,
    DXGI_MODE_SCALING_UNSPECIFIED, DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIKeyedMutex, IDXGIResource1, IDXGISwapChain, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{CreateThread, THREAD_CREATION_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW,
};

/// Версия сборки DLL. Агент отказывается работать со старой DLL, которая
/// уже загружена в игру: выгрузить её безопасно нельзя, а протокол мог
/// измениться.
const DLL_BUILD: u32 = 1;

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;

static ORIGINAL_PRESENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static CONTROL: AtomicPtr<Control> = AtomicPtr::new(std::ptr::null_mut());
static MAPPING: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static INIT_STARTED: AtomicBool = AtomicBool::new(false);

/// Общая текстура текущего размера.
///
/// Поколение меняется при смене разрешения или формата: агент открывает
/// текстуру по имени, и старое имя больше не должно совпадать с новым.
static ACTIVE_TEXTURE: Mutex<Option<SharedTexture>> = Mutex::new(None);
static LAST_COPY: Mutex<Option<Instant>> = Mutex::new(None);
/// Главная цепочка процесса: какую из цепочек считать кадром игры.
///
/// Под мьютексом, потому что Present разных цепочек может идти из разных
/// потоков, и выбор не должен разъезжаться.
struct Selection {
    swapchain: usize,
    window: usize,
    area: u32,
}

static SELECTION: Mutex<Selection> = Mutex::new(Selection {
    swapchain: 0,
    window: 0,
    area: 0,
});
static LAST_ERROR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct SharedTexture {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    /// Дескриптор имени общей текстуры. Должен жить, пока агент открывает
    /// текстуру по имени; закрывается вместе с поколением.
    handle: HANDLE,
    width: u32,
    height: u32,
    format: u32,
}

// HANDLE — обычное значение для передачи между потоками; сама текстура
// живёт в этом процессе и защищена мьютексом.
unsafe impl Send for SharedTexture {}
unsafe impl Sync for SharedTexture {}

impl SharedTexture {
    fn matches(&self, width: u32, height: u32, format: u32) -> bool {
        self.width == width && self.height == height && self.format == format
    }
}

impl Drop for SharedTexture {
    fn drop(&mut self) {
        // SAFETY: дескриптор создан CreateSharedHandle и закрывается один раз.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn log(line: &str) {
    /// Предел размера журнала: дальше держим только один прошлый файл.
    const MAX_BYTES: u64 = 1 << 20;
    let Some(dir) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let path = std::path::PathBuf::from(dir)
        .join("Kvant")
        .join("logs")
        .join("hook.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let old = path.with_extension("log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
    }
}

fn set_error(code: u32, extra: u32) {
    let previous = LAST_ERROR.swap(code, Ordering::SeqCst);
    if previous != code {
        log(&format!("ошибка перехвата: code={code} extra={extra}"));
    }
    let Some(control) = control() else {
        return;
    };
    // SAFETY: блок управления отображён и живёт до выгрузки DLL.
    unsafe {
        Control::error_at(control).store(code, Ordering::SeqCst);
        Control::error_extra_at(control).store(extra, Ordering::SeqCst);
    }
}

fn clear_error() {
    if LAST_ERROR.swap(proto::ERROR_NONE, Ordering::SeqCst) == proto::ERROR_NONE {
        return;
    }
    let Some(control) = control() else {
        return;
    };
    // SAFETY: блок управления отображён и живёт до выгрузки DLL.
    unsafe {
        Control::error_at(control).store(proto::ERROR_NONE, Ordering::SeqCst);
        Control::error_extra_at(control).store(0, Ordering::SeqCst);
    }
}

fn control() -> Option<*mut Control> {
    let pointer = CONTROL.load(Ordering::Acquire);
    (!pointer.is_null()).then_some(pointer)
}

/// Создаёт или открывает блок управления.
///
/// Блок создаёт DLL, а не агент: DLL живёт в игре до её закрытия и держит
/// отображение, даже когда запись остановлена. Иначе после остановки у
/// перехвата остался бы указатель на освобождённую память.
unsafe fn ensure_control(pid: u32) -> bool {
    if !CONTROL.load(Ordering::Acquire).is_null() {
        return true;
    }

    let name = proto::control_name(pid);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: имя живёт до конца вызова, размер блока — константа.
    let mapping = match unsafe {
        CreateFileMappingW(
            HANDLE::default(),
            None,
            PAGE_READWRITE,
            0,
            proto::MAP_BYTES as u32,
            PCWSTR(wide.as_ptr()),
        )
    } {
        Ok(handle) => handle,
        Err(error) => {
            log(&format!("не удалось создать блок управления: {error}"));
            return false;
        }
    };

    // SAFETY: дескриптор только что создан, размер совпадает с созданным.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, proto::MAP_BYTES) };
    if view.Value.is_null() {
        // SAFETY: дескриптор получен выше и больше не нужен.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        log("не удалось отобразить блок управления");
        return false;
    }

    let control = view.Value.cast::<Control>();
    // SAFETY: память отображена и принадлежит этому процессу; читаем и
    // пишем её атомарно. Нулевая память означает новый блок.
    unsafe {
        let magic = Control::magic_at(control).load(Ordering::Acquire);
        if magic != proto::MAGIC {
            Control::pid_at(control).store(pid, Ordering::Relaxed);
            Control::protocol_at(control).store(proto::PROTOCOL_VERSION, Ordering::Relaxed);
            Control::dll_version_at(control).store(DLL_BUILD, Ordering::Relaxed);
            Control::state_at(control).store(proto::STATE_IDLE, Ordering::Relaxed);
            Control::target_fps_at(control).store(30, Ordering::Relaxed);
            Control::error_at(control).store(proto::ERROR_NONE, Ordering::Relaxed);
            Control::magic_at(control).store(proto::MAGIC, Ordering::Release);
        }
    }

    CONTROL.store(control, Ordering::Release);
    MAPPING.store(mapping.0, Ordering::Release);
    true
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: обычная оконная процедура; окно служебное и не показывается.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Создаёт крошечное окно и обменную цепочку, чтобы узнать адрес Present.
///
/// Адрес `IDXGISwapChain::Present` один для всего процесса: он лежит в
/// таблице методов dxgi.dll, а не в конкретной цепочке. Поэтому достаточно
/// создать любую цепочку, прочитать её таблицу и сразу её уничтожить.
unsafe fn install_present_hook() -> Result<(), ()> {
    // SAFETY: все объекты создаются и освобождаются внутри функции.
    unsafe {
        let instance: HMODULE = match GetModuleHandleW(None) {
            Ok(handle) => handle,
            Err(error) => {
                log(&format!("GetModuleHandleW: {error}"));
                return Err(());
            }
        };
        let class = w!("KvHookDummyWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: HINSTANCE(instance.0),
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(
            Default::default(),
            class,
            w!("KvantHook"),
            Default::default(),
            0,
            0,
            16,
            16,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                log(&format!("CreateWindowExW: {error}"));
                return Err(());
            }
        };

        let desc = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: 16,
                Height: 16,
                RefreshRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ScanlineOrdering: DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED,
                Scaling: DXGI_MODE_SCALING_UNSPECIFIED,
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            OutputWindow: hwnd,
            Windowed: BOOL(1),
            SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
            Flags: 0,
        };

        let mut swapchain: Option<IDXGISwapChain> = None;
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let created = D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&desc),
            Some(&mut swapchain),
            Some(&mut device),
            None,
            Some(&mut context),
        );

        let result = match (created, swapchain.as_ref()) {
            (Ok(()), Some(swapchain)) => {
                let raw = swapchain.as_raw();
                // SAFETY: `raw` — настоящий COM-указатель на живую цепочку.
                let vtable = *(raw as *const *const usize);
                let present = *vtable.add(8);
                if present == 0 {
                    log("адрес Present пуст");
                    Err(())
                } else {
                    match MinHook::create_hook(
                        present as *mut c_void,
                        present_detour as *mut c_void,
                    ) {
                        Ok(original) => {
                            ORIGINAL_PRESENT.store(original, Ordering::Release);
                            match MinHook::enable_all_hooks() {
                                Ok(()) => {
                                    log(&format!("перехват включён, Present=0x{present:X}"));
                                    Ok(())
                                }
                                Err(error) => {
                                    log(&format!("enable_all_hooks: {error:?}"));
                                    Err(())
                                }
                            }
                        }
                        Err(error) => {
                            log(&format!("create_hook: {error:?}"));
                            Err(())
                        }
                    }
                }
            }
            (Err(error), _) => {
                log(&format!("D3D11CreateDeviceAndSwapChain: {error}"));
                Err(())
            }
            (Ok(()), None) => {
                log("Direct3D не вернул обменную цепочку");
                Err(())
            }
        };

        drop(swapchain);
        drop(device);
        drop(context);
        let _ = DestroyWindow(hwnd);
        result
    }
}

/// Обновляет общую текстуру под текущий задний буфер.
///
/// Старая текстура освобождается только после публикации новой: агент мог
/// ещё дочитывать кадр, и его собственная ссылка на ресурс не даёт
/// видеопамяти пропасть.
fn ensure_shared_texture(
    control: *mut Control,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> bool {
    let mut slot = ACTIVE_TEXTURE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if slot
        .as_ref()
        .is_some_and(|texture| texture.matches(width, height, format.0 as u32))
    {
        return true;
    }

    // SAFETY: блок управления отображён; счётчик поколений ведёт только DLL.
    let generation = unsafe {
        Control::generation_at(control)
            .load(Ordering::SeqCst)
            .wrapping_add(1)
            .max(1)
    };
    let name = proto::frame_name(std::process::id(), generation);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0)
            as u32,
    };

    let mut texture = None;
    // SAFETY: описание заполнено, указатель — на живую переменную.
    if let Err(error) = unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
        set_error(proto::ERROR_TEXTURE, error.code().0 as u32);
        return false;
    }
    let Some(texture) = texture else {
        set_error(proto::ERROR_TEXTURE, 0);
        return false;
    };

    let resource: IDXGIResource1 = match texture.cast() {
        Ok(resource) => resource,
        Err(error) => {
            set_error(proto::ERROR_TEXTURE, error.code().0 as u32);
            return false;
        }
    };
    let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
    // SAFETY: атрибуты не нужны, имя живёт до конца вызова, дескриптор
    // сохраняется в SharedTexture и закрывается вместе с ним.
    let handle = match unsafe { resource.CreateSharedHandle(None, access, PCWSTR(wide.as_ptr())) } {
        Ok(handle) => handle,
        Err(error) => {
            set_error(proto::ERROR_TEXTURE, error.code().0 as u32);
            return false;
        }
    };
    let mutex: IDXGIKeyedMutex = match texture.cast() {
        Ok(mutex) => mutex,
        Err(error) => {
            // SAFETY: дескриптор создан выше и больше не нужен.
            unsafe {
                let _ = CloseHandle(handle);
            }
            set_error(proto::ERROR_TEXTURE, error.code().0 as u32);
            return false;
        }
    };

    // Публикуем размеры и поколение до первого кадра: агент сначала
    // открывает текстуру по имени, и имя уже должно существовать.
    // SAFETY: блок управления отображён.
    unsafe {
        Control::width_at(control).store(width, Ordering::SeqCst);
        Control::height_at(control).store(height, Ordering::SeqCst);
        Control::format_at(control).store(format.0 as u32, Ordering::SeqCst);
        Control::generation_at(control).store(generation, Ordering::SeqCst);
    }

    *slot = Some(SharedTexture {
        texture,
        mutex,
        handle,
        width,
        height,
        format: format.0 as u32,
    });
    log(&format!(
        "общая текстура {width}x{height} формат {}, поколение {generation}",
        format.0
    ));
    true
}

/// Выбирает главную цепочку процесса.
///
/// Крупнейшая цепочка — почти всегда главное окно игры. Мелкие цепочки
/// (видео, интерфейс лаунчера) не должны перебивать кадр. Цепочка в том
/// же окне может стать меньше после смены разрешения — её тоже нужно
/// принять.
pub(crate) fn select_main(swapchain: &IDXGISwapChain, desc: &DXGI_SWAP_CHAIN_DESC) -> bool {
    let area = desc.BufferDesc.Width.saturating_mul(desc.BufferDesc.Height);
    let current = swapchain.as_raw() as usize;
    let window = desc.OutputWindow.0 as usize;
    let mut selected = SELECTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let same_window = window != 0 && window == selected.window;
    if selected.swapchain != current {
        if area > selected.area || same_window {
            selected.swapchain = current;
            selected.area = area;
            selected.window = window;
        } else {
            return false;
        }
    }
    true
}

/// Копирует задний буфер в общую текстуру.
fn capture(control: *mut Control, swapchain: &IDXGISwapChain) {
    // SAFETY: цепочка жива на момент вызова Present; описание читается
    // без побочных эффектов.
    let desc = match unsafe { swapchain.GetDesc() } {
        Ok(desc) => desc,
        Err(_) => return,
    };
    let width = desc.BufferDesc.Width;
    let height = desc.BufferDesc.Height;
    if width == 0 || height == 0 {
        return;
    }

    if !select_main(swapchain, &desc) {
        return;
    }

    // Формат проверяется только у выбранной цепочки: у вспомогательных
    // окон игры он бывает другим, и это не повод отказываться от записи.
    // Unity и часть других движков отдают RGBA8 вместо BGRA8 — агент
    // умеет переставить каналы на видеокарте.
    if desc.BufferDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        && desc.BufferDesc.Format != DXGI_FORMAT_R8G8B8A8_UNORM
    {
        set_error(proto::ERROR_FORMAT, desc.BufferDesc.Format.0 as u32);
        return;
    }
    if desc.SampleDesc.Count != 1 {
        set_error(proto::ERROR_MULTISAMPLE, desc.SampleDesc.Count);
        return;
    }

    let target_fps =
        unsafe { Control::target_fps_at(control).load(Ordering::Relaxed) }.clamp(1, 240);
    let step = Duration::from_micros(1_000_000 / u64::from(target_fps));

    let mut last = LAST_COPY
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let now = Instant::now();
    if last.is_some_and(|previous| now.duration_since(previous) < step) {
        return;
    }

    // SAFETY: устройство и контекст принадлежат живой цепочке.
    let device: ID3D11Device = match unsafe { swapchain.GetDevice() } {
        Ok(device) => device,
        Err(_) => return,
    };
    let context: ID3D11DeviceContext = match unsafe { device.GetImmediateContext() } {
        Ok(context) => context,
        Err(_) => return,
    };
    if !ensure_shared_texture(control, &device, width, height, desc.BufferDesc.Format) {
        return;
    }

    // SAFETY: задний буфер существует, пока цепочка не изменила размеры;
    // Present вызывается до их смены.
    let backbuffer: ID3D11Texture2D = match unsafe { swapchain.GetBuffer(0) } {
        Ok(buffer) => buffer,
        Err(error) => {
            set_error(proto::ERROR_BUFFER, error.code().0 as u32);
            return;
        }
    };

    let mut slot = ACTIVE_TEXTURE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(shared) = slot.as_mut() else {
        return;
    };

    // SAFETY: текстуры одного устройства и одного формата. Мьютекс не даёт
    // агенту прочитать наполовину записанный кадр.
    unsafe {
        // Ждать освобождения дольше пары миллисекунд нельзя: это кадр
        // игры. Пропущенный кадр агент переживёт, зависший — нет.
        if shared.mutex.AcquireSync(0, 2).is_err() {
            return;
        }
        context.CopyResource(&shared.texture, &backbuffer);
        let _ = shared.mutex.ReleaseSync(0);
    }
    drop(slot);

    *last = Some(now);
    clear_error();
    // SAFETY: блок управления отображён.
    unsafe {
        let sequence = Control::seq_at(control).fetch_add(1, Ordering::Release) + 1;
        Control::frames_at(control).store(sequence, Ordering::Relaxed);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis() as u64)
            .unwrap_or(0);
        Control::last_frame_qpc_at(control).store(now_ms, Ordering::Relaxed);
    }
}

/// Наблюдение за кадром: оверлей и копирование текстуры.
///
/// Вынесено отдельной функцией, чтобы паника в отрисовке или копировании
/// не пересекла границу детура и не обрушила игру: вызов обёрнут в
/// `catch_unwind`.
fn observe(swapchain: *mut c_void) {
    if swapchain.is_null() {
        return;
    }
    // SAFETY: цепочка жива на время вызова Present.
    let Some(chain) = (unsafe { IDXGISwapChain::from_raw_borrowed(&swapchain) }) else {
        return;
    };
    let Some(control) = control() else {
        return;
    };
    // SAFETY: блок управления отображён.
    let state = unsafe { Control::state_at(control).load(Ordering::Acquire) };
    let hud_active = unsafe { Control::hud_active_at(control).load(Ordering::Acquire) != 0 };
    let hud_record = unsafe { Control::hud_record_at(control).load(Ordering::Relaxed) != 0 };
    // Живой фильтр правит сам кадр до оверлея и копирования: и игрок, и
    // запись видят исправленную картинку, а панель оверлея рисуется поверх
    // уже без правок.
    filter::apply(control, chain);
    // Оверлей по умолчанию рисуется после кадра, чтобы не попасть в
    // запись. Если пользователь попросил обратное, он ложится до копирования.
    if hud_active && hud_record {
        hud::draw(control, chain);
    }
    if state == proto::STATE_ACTIVE {
        capture(control, chain);
    }
    if hud_active && !hud_record {
        hud::draw(control, chain);
    }
}

unsafe extern "system" fn present_detour(
    swapchain: *mut c_void,
    sync_interval: u32,
    flags: u32,
) -> i32 {
    // SAFETY: паника в нашем коде не должна обрушить игру — ловим её на
    // границе детура; исходный Present вызывается в любом случае.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(swapchain)));

    let original = ORIGINAL_PRESENT.load(Ordering::Acquire);
    if original.is_null() {
        return 0;
    }
    // SAFETY: адрес получен из таблицы методов Present и имеет тот же вид.
    let original: PresentFn = unsafe { std::mem::transmute(original) };
    unsafe { original(swapchain, sync_interval, flags) }
}

unsafe extern "system" fn init_thread(_: *mut c_void) -> u32 {
    // SAFETY: паника при инициализации не должна обрушить игру.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let pid = std::process::id();
        // SAFETY: инициализация идёт в отдельном потоке процесса игры.
        unsafe {
            if !ensure_control(pid) {
                return;
            }
        }
        // SAFETY: создание служебной цепочки и перехват — внутри функции.
        if unsafe { install_present_hook() }.is_err() {
            set_error(proto::ERROR_HOOK, 0);
            log("перехват не установлен");
        }
    }));
    0
}

#[no_mangle]
pub extern "system" fn DllMain(instance: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        let _ = instance;
        if !INIT_STARTED.swap(true, Ordering::SeqCst) {
            // SAFETY: поток создаётся один раз на процесс; его работа
            // не блокирует загрузку DLL.
            unsafe {
                let _ = CreateThread(
                    None,
                    0,
                    Some(init_thread),
                    None,
                    THREAD_CREATION_FLAGS(0),
                    None,
                );
            }
        }
    }
    BOOL(1)
}
