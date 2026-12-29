//! Захват кадров из процесса игры через `kv-hook.dll`.
//!
//! ## Когда это нужно
//!
//! В эксклюзивном полном экране Windows Graphics Capture получает чёрный
//! кадр: игра владеет дисплеем напрямую. DLL внутри игры перехватывает
//! `Present` и отдаёт задний буфер общей текстурой Direct3D. Агент только
//! забирает готовый кадр — кодирование и звук остаются прежними.
//!
//! ## Почему инжектор здесь, а не в агенте
//!
//! Агенту нужен не сам факт загрузки DLL, а поток кадров из неё. Держать
//! загрузку и чтение в одном месте проще: одна ошибка, один путь отказа
//! и понятное сообщение пользователю.
//!
//! ## Загрузка без выгрузки
//!
//! DLL остаётся в процессе игры до её закрытия. Выгружать её опасно:
//! перехват может выполниться в момент выгрузки. Поэтому остановка записи
//! только выключает копирование кадров, а сама DLL ждёт следующей записи.

use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kv_hook_proto as proto;
use kv_hook_proto::Control;
use windows::core::{Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, DXGI_SHARED_RESOURCE_READ};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualAllocEx, VirtualFreeEx,
    FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_READWRITE,
};
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_UNKNOWN;
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, IsWow64Process2, OpenProcess, WaitForSingleObject,
    INFINITE, PROCESS_CREATE_THREAD, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION,
    PROCESS_VM_WRITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowLongW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    GWL_STYLE, WINDOWPLACEMENT, WS_CAPTION, WS_THICKFRAME,
};

use crate::wgc::{Frame, FrameTexture};

/// Открытый блок управления в процессе игры.
struct ControlView {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    control: *mut Control,
}

impl ControlView {
    fn open(pid: u32, timeout: Duration) -> Result<Self> {
        let name = proto::control_name(pid);
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let deadline = Instant::now() + timeout;

        loop {
            // SAFETY: имя живёт до конца вызова; отображение только на чтение
            // и запись, размер задан создателем блока.
            let mapping =
                unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(wide.as_ptr())) };
            if let Ok(mapping) = mapping {
                // SAFETY: дескриптор получен выше, размер блока известен.
                let view =
                    unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, proto::MAP_BYTES) };
                if view.Value.is_null() {
                    // SAFETY: дескриптор больше не нужен.
                    unsafe {
                        let _ = CloseHandle(mapping);
                    }
                } else {
                    let control = view.Value.cast::<Control>();
                    // SAFETY: память отображена; поля читаются атомарно.
                    let (magic, protocol) = unsafe {
                        (
                            Control::magic_at(control).load(std::sync::atomic::Ordering::Acquire),
                            Control::protocol_at(control)
                                .load(std::sync::atomic::Ordering::Acquire),
                        )
                    };
                    if magic == proto::MAGIC && protocol == proto::PROTOCOL_VERSION {
                        return Ok(Self {
                            mapping,
                            view,
                            control,
                        });
                    }
                    // SAFETY: ресурсы принадлежат этой попытке и не возвращаются вызывающему.
                    unsafe {
                        let _ = UnmapViewOfFile(view);
                        let _ = CloseHandle(mapping);
                    }
                    if magic == proto::MAGIC {
                        bail!(
                            "kv-hook.dll в игре собрана для другой версии Kvant (протокол {protocol}, нужен {})",
                            proto::PROTOCOL_VERSION
                        );
                    }
                }
            }

            if Instant::now() >= deadline {
                bail!("DLL не запустилась в игре: блок управления не появился");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn control(&self) -> *mut Control {
        self.control
    }
}

impl Drop for ControlView {
    fn drop(&mut self) {
        // SAFETY: отображение и дескриптор созданы в open и закрываются один раз.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

/// Общая текстура, открытая в процессе агента.
struct OpenFrame {
    shared: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    private: ID3D11Texture2D,
    width: u32,
    height: u32,
    generation: u32,
    format: u32,
}

struct State {
    opened: Option<OpenFrame>,
    last_seq: Option<u64>,
    fallback: (u32, u32),
    staging: Option<ID3D11Texture2D>,
    staging_size: (u32, u32),
}

/// Источник кадров из DLL.
pub struct HookCapture {
    _view: ControlView,
    control: *mut Control,
    device: ID3D11Device,
    device1: ID3D11Device1,
    context: ID3D11DeviceContext,
    state: Mutex<State>,
}

impl HookCapture {
    /// Открывает захват процесса игры.
    ///
    /// `fallback` — размер кадра, если игра ещё не отдала ни одного кадра
    /// (например, свёрнута). Кодировщик нельзя создать без размера, а
    /// ждать кадра можно сколько угодно: пользователь уже нажал «запись».
    pub fn open(pid: u32, target_fps: u32, fallback: (u32, u32)) -> Result<Self> {
        let dll = locate_dll().context("не найден kv-hook.dll рядом с Kvant")?;

        let view = match ControlView::open(pid, Duration::ZERO) {
            Ok(view) => view,
            Err(_) => {
                inject(pid, &dll)?;
                ControlView::open(pid, Duration::from_secs(6))
                    .context("DLL не ответила после загрузки в игру")?
            }
        };
        let control = view.control();

        let (device, context) = match crate::wgc::nvidia_adapter() {
            Some(adapter) => crate::wgc::create_device_on(&adapter)
                .context("не удалось создать устройство на NVIDIA")?,
            None => {
                crate::wgc::create_device().context("не удалось создать устройство Direct3D")?
            }
        };
        let device1: ID3D11Device1 = device
            .cast()
            .context("устройство не поддерживает общие текстуры")?;

        // SAFETY: блок управления отображён и живёт до уничтожения view.
        unsafe {
            Control::error_at(control)
                .store(proto::ERROR_NONE, std::sync::atomic::Ordering::SeqCst);
            Control::target_fps_at(control).store(
                target_fps.clamp(1, 240),
                std::sync::atomic::Ordering::SeqCst,
            );
            Control::state_at(control)
                .store(proto::STATE_ACTIVE, std::sync::atomic::Ordering::SeqCst);
        }

        let capture = Self {
            _view: view,
            control,
            device,
            device1,
            context,
            state: Mutex::new(State {
                opened: None,
                last_seq: None,
                fallback,
                staging: None,
                staging_size: (0, 0),
            }),
        };

        // Ждём размер кадра, но недолго: игра может быть свёрнута.
        // Заодно ловим отказ формата и чужую видеокарту, пока запись ещё
        // можно не начинать.
        let deadline = Instant::now() + Duration::from_millis(1200);
        loop {
            let error = capture.error();
            if error != proto::ERROR_NONE {
                bail!("{}", error_text(error));
            }
            let (width, height) = capture.published_size();
            if width > 0 && height > 0 {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Текстура уже создана, если игра успела отдать кадр. Проверяем,
        // что её вообще можно открыть: на ноутбуке игра может работать на
        // встроенной видеокарте, и тогда общая текстура не откроется.
        let (width, height) = capture.published_size();
        let generation = capture.read_u32(Control::generation_at);
        let format = capture.source_format();
        if width >= 2 && height >= 2 && generation > 0 {
            let mut state = capture
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("состояние захвата повреждено"))?;
            capture.ensure_frame(&mut state, width, height, generation, format)?;
        }

        Ok(capture)
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// Размер кадра, который отдаёт игра.
    pub fn size(&self) -> (u32, u32) {
        let published = self.published_size();
        if published.0 >= 2 && published.1 >= 2 {
            published
        } else {
            let fallback = self
                .state
                .lock()
                .map(|state| state.fallback)
                .unwrap_or((1920, 1080));
            if fallback.0 >= 2 && fallback.1 >= 2 {
                fallback
            } else {
                (1920, 1080)
            }
        }
    }

    fn frame_is_fresh(seq: u64, last_seq: Option<u64>) -> bool {
        seq > 0 && last_seq != Some(seq)
    }

    pub fn next_frame_texture(&self, timeout: Duration) -> Result<FrameTexture> {
        let deadline = Instant::now() + timeout;
        loop {
            let error = self.error();
            if error != proto::ERROR_NONE {
                bail!("{}", error_text(error));
            }

            let seq = self.read_u64(Control::seq_at);
            let generation = self.read_u32(Control::generation_at);
            let width = self.read_u32(Control::width_at);
            let height = self.read_u32(Control::height_at);
            let format = self.source_format();

            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("состояние захвата повреждено"))?;
            let fresh = Self::frame_is_fresh(seq, state.last_seq) && width >= 2 && height >= 2;

            if fresh {
                let texture = self.copy_frame(&mut state, width, height, generation, format)?;
                state.last_seq = Some(seq);
                return Ok(FrameTexture::from_texture(texture));
            }

            if Instant::now() >= deadline {
                bail!("кадр из игры не пришёл");
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Кадр в память процесса — запасной путь для правки цвета на процессоре.
    pub fn next_frame(&self, timeout: Duration) -> Result<Frame> {
        let frame = self.next_frame_texture(timeout)?;
        let texture = frame.texture();
        let (width, height) = texture_size(texture);

        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("состояние захвата повреждено"))?;
        let format = frame_format(texture);
        if state.staging.is_none() || state.staging_size != (width, height) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT(format as i32),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            // SAFETY: описание заполнено, указатель — на живую переменную.
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
                .context("не удалось создать staging-текстуру")?;
            state.staging = staging;
            state.staging_size = (width, height);
        }
        let staging = state.staging.as_ref().context("staging-текстура пропала")?;

        // SAFETY: обе текстуры одного устройства и формата.
        unsafe { self.context.CopyResource(staging, texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging создана с доступом на чтение; отображение
        // снимается ниже при любом исходе.
        if unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .is_err()
        {
            bail!("не удалось прочитать кадр из видеопамяти");
        }

        let row = (width * 4) as usize;
        let mut pixels = vec![0u8; row * height as usize];
        // SAFETY: mapped.pData указывает на width*height пикселей;
        // RowPitch может быть больше строки, поэтому копируем построчно.
        unsafe {
            for y in 0..height as usize {
                let source = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(source, pixels.as_mut_ptr().add(y * row), row);
            }
            self.context.Unmap(staging, 0);
        }

        // Дальше кадр живёт как BGRA: правки цвета и запасной путь
        // процессора ожидают именно такой порядок каналов.
        if format == DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32 {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }

        Ok(Frame {
            width,
            height,
            pixels,
        })
    }

    fn read_u32(
        &self,
        field: unsafe fn(*mut Control) -> &'static std::sync::atomic::AtomicU32,
    ) -> u32 {
        // SAFETY: блок управления живёт, пока жив view.
        unsafe { field(self.control).load(std::sync::atomic::Ordering::SeqCst) }
    }

    fn read_u64(
        &self,
        field: unsafe fn(*mut Control) -> &'static std::sync::atomic::AtomicU64,
    ) -> u64 {
        // SAFETY: блок управления живёт, пока жив view.
        unsafe { field(self.control).load(std::sync::atomic::Ordering::SeqCst) }
    }

    fn error(&self) -> u32 {
        self.read_u32(Control::error_at)
    }

    fn published_size(&self) -> (u32, u32) {
        (
            self.read_u32(Control::width_at),
            self.read_u32(Control::height_at),
        )
    }

    /// Формат кадра игры.
    ///
    /// BGRA8 отдаётся кодировщику напрямую; RGBA8 перед кодированием
    /// переставляется на видеокарте.
    pub fn source_format(&self) -> u32 {
        let format = self.read_u32(Control::format_at);
        if format == 0 {
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32
        } else {
            format
        }
    }

    /// Нужна ли перестановка каналов перед кодированием.
    pub fn needs_color_conversion(&self) -> bool {
        self.source_format() == DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32
    }

    fn ensure_frame(
        &self,
        state: &mut State,
        width: u32,
        height: u32,
        generation: u32,
        format: u32,
    ) -> Result<()> {
        let needs_open = state.opened.as_ref().is_none_or(|frame| {
            frame.generation != generation
                || frame.width != width
                || frame.height != height
                || frame.format != format
        });
        if !needs_open {
            return Ok(());
        }

        let name = proto::frame_name(
            // Имя построено по процессу игры, а не агента.
            self.view_pid(),
            generation,
        );
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: имя живёт до конца вызова; ресурс создан DLL и
        // открывается на чтение.
        let shared: ID3D11Texture2D = unsafe {
            self.device1.OpenSharedResourceByName(
                PCWSTR(wide.as_ptr()),
                DXGI_SHARED_RESOURCE_READ.0,
            )
        }
        .with_context(|| {
            format!(
                "не удалось открыть общую текстуру поколения {generation}: игра и Kvant должны работать на одной видеокарте NVIDIA"
            )
        })?;
        let mutex: IDXGIKeyedMutex = shared
            .cast()
            .context("общая текстура не поддерживает синхронизацию")?;
        let private = create_private_texture(&self.device, width, height, format)?;
        state.opened = Some(OpenFrame {
            shared,
            mutex,
            private,
            width,
            height,
            generation,
            format,
        });
        Ok(())
    }

    fn copy_frame(
        &self,
        state: &mut State,
        width: u32,
        height: u32,
        generation: u32,
        format: u32,
    ) -> Result<ID3D11Texture2D> {
        self.ensure_frame(state, width, height, generation, format)?;
        let frame = state.opened.as_ref().context("общая текстура не открыта")?;

        // SAFETY: текстуры одного устройства и формата; мьютекс защищает
        // от чтения наполовину записанного кадра. Нулевое ожидание: если
        // DLL сейчас пишет, лучше пропустить кадр, чем ждать её в потоке
        // записи.
        let acquired = unsafe { frame.mutex.AcquireSync(0, 0) }.is_ok();
        if !acquired {
            bail!("кадр занят игрой");
        }
        unsafe {
            self.context.CopyResource(&frame.private, &frame.shared);
            let _ = frame.mutex.ReleaseSync(0);
        }

        Ok(frame.private.clone())
    }

    fn view_pid(&self) -> u32 {
        self.read_u32(Control::pid_at)
    }
}

impl Drop for HookCapture {
    fn drop(&mut self) {
        // SAFETY: блок управления живёт, пока жив view. Останавливаем
        // копирование до закрытия отображения.
        unsafe {
            Control::state_at(self.control)
                .store(proto::STATE_IDLE, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn create_private_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: описание заполнено, указатель — на живую переменную.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("не удалось создать текстуру кадра")?;
    texture.context("устройство не вернуло текстуру кадра")
}

fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

fn frame_format(texture: &ID3D11Texture2D) -> u32 {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Format.0 as u32
}

fn error_text(code: u32) -> &'static str {
    match code {
        proto::ERROR_FORMAT => {
            "игра отдаёт кадр не в BGRA8 — DLL-режим для неё не подходит, запись пойдёт обычным способом"
        }
        proto::ERROR_MULTISAMPLE => {
            "у кадра игры включено сглаживание MSAA — DLL-режим для неё не подходит"
        }
        proto::ERROR_TEXTURE => "не удалось создать общую текстуру кадра",
        proto::ERROR_BUFFER => "игра не отдала задний буфер",
        proto::ERROR_HOOK => "не удалось перехватить Present в игре",
        _ => "неизвестная ошибка DLL-захвата",
    }
}

/// Ищет kv-hook.dll рядом с агентом.
pub fn locate_dll() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KVANT_HOOK_DLL") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    // Cargo называет библиотеку kv_hook.dll; в установщике она лежит
    // как kv-hook.dll. Поддерживаются оба имени.
    for name in ["kv-hook.dll", "kv_hook.dll"] {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn wide(path: &OsStr) -> Vec<u16> {
    path.encode_wide().chain(std::iter::once(0)).collect()
}

fn remote_thread_completed(wait: u32) -> bool {
    wait == WAIT_OBJECT_0.0
}

/// Освобождает удалённую память только после подтверждённого завершения
/// потока, а затем закрывает оба дескриптора.
fn cleanup_remote_thread(
    wait: u32,
    free: impl FnOnce(),
    close_thread: impl FnOnce(),
    close_process: impl FnOnce(),
) {
    if remote_thread_completed(wait) {
        free();
    }
    close_thread();
    close_process();
}

/// Загружает DLL в процесс игры.
fn inject(pid: u32, dll: &std::path::Path) -> Result<()> {
    // SAFETY: права нужны только на запись своей DLL и запуск потока;
    // процесс чужой, поэтому любой отказ возвращается ошибкой.
    unsafe {
        let process = OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_LIMITED_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE,
            false,
            pid,
        )
        .with_context(|| {
            format!("нет доступа к процессу игры {pid}: возможно, она запущена от администратора")
        })?;

        let mut process_machine = IMAGE_FILE_MACHINE_UNKNOWN;
        let mut native_machine = IMAGE_FILE_MACHINE_UNKNOWN;
        if IsWow64Process2(process, &mut process_machine, Some(&mut native_machine)).is_ok()
            && process_machine != IMAGE_FILE_MACHINE_UNKNOWN
        {
            let _ = CloseHandle(process);
            bail!("игра 32-битная, а DLL-захват пока работает только с 64-битными играми");
        }

        let path = wide(dll.as_os_str());
        let bytes = path.len() * 2;
        let remote = VirtualAllocEx(
            process,
            None,
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            let _ = CloseHandle(process);
            bail!("не удалось выделить память в процессе игры");
        }

        let mut written = 0usize;
        let written_ok = WriteProcessMemory(
            process,
            remote,
            path.as_ptr().cast::<c_void>(),
            bytes,
            Some(&mut written),
        )
        .is_ok();
        if !written_ok || written != bytes {
            let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(process);
            bail!("не удалось записать путь DLL в процесс игры");
        }

        let kernel = GetModuleHandleW(windows::core::w!("kernel32.dll"))
            .context("не найден kernel32.dll")?;
        let Some(load_library) = GetProcAddress(kernel, windows::core::s!("LoadLibraryW")) else {
            let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(process);
            bail!("не найден LoadLibraryW");
        };

        let thread = CreateRemoteThread(
            process,
            None,
            0,
            Some(std::mem::transmute(load_library)),
            Some(remote),
            0,
            None,
        )
        .context("не удалось запустить загрузку DLL в игре")?;

        let wait = WaitForSingleObject(thread, 5000);
        if !remote_thread_completed(wait.0) {
            let process_address = process.0 as usize;
            let thread_address = thread.0 as usize;
            let remote_address = remote as usize;
            if let Err(_) = std::thread::Builder::new().spawn(move || {
                let process = HANDLE(process_address as *mut c_void);
                let thread = HANDLE(thread_address as *mut c_void);
                let remote = remote_address as *mut c_void;

                // SAFETY: поток очистки единолично владеет обоими дескрипторами
                // и удалённой аллокацией. Освобождать путь можно только после
                // завершения LoadLibraryW; при ошибке ожидания лучше утечка.
                let wait = WaitForSingleObject(thread, INFINITE).0;
                cleanup_remote_thread(
                    wait,
                    || {
                        let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
                    },
                    || {
                        let _ = CloseHandle(thread);
                    },
                    || {
                        let _ = CloseHandle(process);
                    },
                );
            }) {
                // SAFETY: дескрипторы остались здесь, потому что поток получил
                // только их адреса. Удалённую память намеренно не освобождаем:
                // завершение LoadLibraryW не подтверждено.
                let _ = CloseHandle(thread);
                let _ = CloseHandle(process);
            }
            bail!("загрузка DLL в игре не завершилась за 5 секунд");
        }

        let mut exit = 0u32;
        let _ = GetExitCodeThread(thread, &mut exit);
        let _ = CloseHandle(thread);
        let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(process);

        if exit == 0 {
            // Нулевой результат LoadLibraryW на 64-битной Windows означает,
            // что DLL не загрузилась: старшие 32 бита дескриптора не влезают
            // в код выхода, но настоящий ноль встречается только при отказе.
            bail!("Windows не загрузила kv-hook.dll в игру");
        }
    }
    Ok(())
}

/// Запущенный процесс игры по названию окна или имени exe.
pub fn find_game_pid(target: &str) -> Option<u32> {
    let needle = target.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    if needle.ends_with(".exe") {
        if let Some(pid) = find_process_by_exe(&needle) {
            return Some(pid);
        }
    }
    find_window_pid(&needle)
}

fn find_process_by_exe(needle: &str) -> Option<u32> {
    // SAFETY: снимок процессов закрывается ниже.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    let mut found = None;
    while next {
        if entry.th32ProcessID != 0 && entry.th32ProcessID != std::process::id() {
            let name = String::from_utf16_lossy(
                &entry.szExeFile[..entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len())],
            )
            .to_lowercase();
            if name == needle {
                found = Some(entry.th32ProcessID);
                break;
            }
        }
        next = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    // SAFETY: снимок больше не нужен.
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    found
}

struct WindowSearch {
    needle: String,
    pid: Option<u32>,
    best_area: i64,
}

fn find_window_pid(needle: &str) -> Option<u32> {
    let mut search = WindowSearch {
        needle: needle.to_string(),
        pid: None,
        best_area: 0,
    };
    // SAFETY: структура живёт до конца вызова; колбэк не сохраняет ссылок.
    unsafe {
        let _ = EnumWindows(
            Some(window_search_callback),
            LPARAM((&mut search as *mut WindowSearch) as isize),
        );
    }
    search.pid
}

unsafe extern "system" fn window_search_callback(window: HWND, parameter: LPARAM) -> BOOL {
    let search = unsafe { &mut *(parameter.0 as *mut WindowSearch) };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return BOOL(1);
    }
    let length = unsafe { GetWindowTextLengthW(window) };
    if length <= 0 {
        return BOOL(1);
    }
    let mut buffer = vec![0u16; length as usize + 1];
    let written = unsafe { GetWindowTextW(window, &mut buffer) };
    if written <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&buffer[..written as usize]).to_lowercase();
    if !title.contains(&search.needle) {
        return BOOL(1);
    }

    let mut rect = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut rect) };
    let area = (rect.right - rect.left) as i64 * (rect.bottom - rect.top) as i64;
    if area > search.best_area {
        search.best_area = area;
        search.pid = Some(pid);
    }
    BOOL(1)
}

/// Размер окна игры: нужен, если игра ещё не отдала кадр.
pub fn game_size(pid: u32) -> Option<(u32, u32)> {
    struct SizeSearch {
        pid: u32,
        best: (u32, u32),
        best_area: i64,
    }
    unsafe extern "system" fn callback(window: HWND, parameter: LPARAM) -> BOOL {
        let search = unsafe { &mut *(parameter.0 as *mut SizeSearch) };
        let mut window_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut window_pid));
        }
        if window_pid != search.pid {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        let _ = unsafe { GetClientRect(window, &mut rect) };
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        let area = width as i64 * height as i64;
        if width >= 2 && height >= 2 && area > search.best_area {
            search.best_area = area;
            search.best = (width, height);
        }
        BOOL(1)
    }

    let mut search = SizeSearch {
        pid,
        best: (0, 0),
        best_area: 0,
    };
    // SAFETY: структура живёт до конца вызова.
    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM((&mut search as *mut SizeSearch) as isize),
        );
    }
    (search.best.0 > 0).then_some(search.best)
}

/// Занимает ли окно игры весь экран.
///
/// Это подсказка для автоматического режима: полноэкранное окно без рамки
/// почти всегда означает, что обычный захват не увидит картинку. Окно
/// может быть свёрнуто — тогда берётся его восстановленный прямоугольник.
pub fn window_looks_fullscreen(pid: u32) -> bool {
    struct Search {
        pid: u32,
        best_area: i64,
        best: Option<(HWND, RECT, bool)>,
    }
    unsafe extern "system" fn callback(window: HWND, parameter: LPARAM) -> BOOL {
        let search = unsafe { &mut *(parameter.0 as *mut Search) };
        let mut window_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut window_pid));
        }
        if window_pid != search.pid || !unsafe { IsWindowVisible(window) }.as_bool() {
            return BOOL(1);
        }

        let style = unsafe { GetWindowLongW(window, GWL_STYLE) } as u32;
        let decorated = style & (WS_CAPTION.0 as u32 | WS_THICKFRAME.0 as u32) != 0;

        let mut rect = RECT::default();
        if unsafe { IsIconic(window) }.as_bool() {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if unsafe { GetWindowPlacement(window, &mut placement) }.is_err() {
                return BOOL(1);
            }
            rect = placement.rcNormalPosition;
        } else if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
            return BOOL(1);
        }

        let width = (rect.right - rect.left).max(0);
        let height = (rect.bottom - rect.top).max(0);
        let area = width as i64 * height as i64;
        if area > search.best_area {
            search.best_area = area;
            search.best = Some((window, rect, decorated));
        }
        BOOL(1)
    }

    let mut search = Search {
        pid,
        best_area: 0,
        best: None,
    };
    // SAFETY: структура живёт до конца вызова.
    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM((&mut search as *mut Search) as isize),
        );
    }
    let Some((window, rect, decorated)) = search.best else {
        return false;
    };
    if decorated {
        return false;
    }

    // Сравниваем с монитором, на котором расположено само окно, а не с любым
    // экраном системы. Допуск 5% покрывает рамки и небольшие смещения DWM.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    rect_covers_monitor(&rect, &info.rcMonitor)
}

fn rect_covers_monitor(window: &RECT, monitor: &RECT) -> bool {
    let monitor_width = (monitor.right - monitor.left).max(0) as i64;
    let monitor_height = (monitor.bottom - monitor.top).max(0) as i64;
    if monitor_width == 0 || monitor_height == 0 {
        return false;
    }
    let left = window.left.max(monitor.left);
    let top = window.top.max(monitor.top);
    let right = window.right.min(monitor.right);
    let bottom = window.bottom.min(monitor.bottom);
    let overlap = (right - left).max(0) as i64 * (bottom - top).max(0) as i64;
    overlap * 100 >= monitor_width * monitor_height * 95
}

/// Запрос агента на внутриигровой оверлей.
///
/// Отдельный от записи: оверлей можно показывать, ничего не записывая.
/// DLL остаётся в игре до её закрытия, а этот объект только включает и
/// выключает рисование.
pub struct HookHud {
    _view: ControlView,
    control: *mut Control,
    pid: u32,
    enabled: AtomicBool,
    /// Строки пишутся неатомарно; мьютекс не даёт двум обновлениям
    /// перемешаться.
    writer: Mutex<()>,
}

// Указатель на общий блок живёт, пока жив ControlView; доступ к строкам
// защищён writer, поля меняются атомарно.
unsafe impl Send for HookHud {}
unsafe impl Sync for HookHud {}

impl HookHud {
    /// Открывает оверлей в процессе игры, загружая DLL при необходимости.
    pub fn open(pid: u32) -> Result<Self> {
        let dll = locate_dll().context("не найден kv-hook.dll рядом с Kvant")?;
        let view = match ControlView::open(pid, Duration::ZERO) {
            Ok(view) => view,
            Err(_) => {
                inject(pid, &dll)?;
                ControlView::open(pid, Duration::from_secs(6))
                    .context("DLL не ответила после загрузки в игру")?
            }
        };
        let control = view.control();
        // SAFETY: блок управления отображён и живёт до уничтожения view.
        unsafe {
            Control::hud_active_at(control).store(0, Ordering::SeqCst);
            Control::filter_active_at(control).store(0, Ordering::SeqCst);
        }
        Ok(Self {
            _view: view,
            control,
            pid,
            enabled: AtomicBool::new(false),
            writer: Mutex::new(()),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Разрешает рисование. Данные придут со следующим обновлением.
    pub fn activate(&self) {
        self.enabled.store(true, Ordering::SeqCst);
        // SAFETY: блок управления отображён.
        unsafe {
            Control::hud_active_at(self.control).store(1, Ordering::SeqCst);
        }
    }

    pub fn deactivate(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        // SAFETY: блок управления отображён.
        unsafe {
            Control::hud_active_at(self.control).store(0, Ordering::SeqCst);
            Control::filter_active_at(self.control).store(0, Ordering::SeqCst);
        }
    }

    /// Обновляет содержимое оверлея.
    ///
    /// Строки записываются под счётчиком: DLL либо увидит старый полный
    /// набор, либо новый, но не половину каждого.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        title: &str,
        lines: &[(String, String)],
        scale: f32,
        opacity: f32,
        position: u32,
        recording: HudRecording,
        record_in_capture: bool,
        crosshair: HudCrosshair,
    ) {
        if !self.enabled.load(Ordering::SeqCst) {
            return;
        }
        let _guard = self
            .writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        // SAFETY: блок управления отображён; строки защищены счётчиком.
        unsafe {
            let sequence = Control::hud_seq_at(self.control);
            sequence.fetch_add(1, Ordering::AcqRel);

            let flags = if title.is_empty() { 0 } else { 1 };
            Control::hud_flags_at(self.control).store(flags, Ordering::Relaxed);
            Control::hud_position_at(self.control).store(position, Ordering::Relaxed);
            Control::hud_scale_bits_at(self.control)
                .store(scale.clamp(0.5, 3.0).to_bits(), Ordering::Relaxed);
            Control::hud_opacity_bits_at(self.control)
                .store(opacity.clamp(0.1, 1.0).to_bits(), Ordering::Relaxed);
            Control::hud_record_at(self.control)
                .store(u32::from(record_in_capture), Ordering::Relaxed);
            Control::hud_recording_at(self.control)
                .store(u32::from(recording.active), Ordering::Relaxed);
            Control::hud_paused_at(self.control)
                .store(u32::from(recording.paused), Ordering::Relaxed);
            Control::hud_replay_at(self.control)
                .store(u32::from(recording.replay), Ordering::Relaxed);
            Control::hud_seconds_at(self.control)
                .store(recording.elapsed as u32, Ordering::Relaxed);
            Control::hud_crosshair_at(self.control)
                .store(u32::from(crosshair.enabled), Ordering::Relaxed);
            Control::hud_crosshair_style_at(self.control)
                .store(crosshair.style.min(3), Ordering::Relaxed);
            Control::hud_crosshair_size_at(self.control)
                .store(crosshair.size.clamp(2, 64), Ordering::Relaxed);
            Control::hud_crosshair_thickness_at(self.control)
                .store(crosshair.thickness.clamp(1, 16), Ordering::Relaxed);
            Control::hud_crosshair_gap_at(self.control)
                .store(crosshair.gap.min(64), Ordering::Relaxed);
            Control::hud_crosshair_color_at(self.control)
                .store(crosshair.color & 0x00FF_FFFF, Ordering::Relaxed);
            Control::hud_crosshair_outline_at(self.control)
                .store(u32::from(crosshair.outline), Ordering::Relaxed);
            Control::hud_crosshair_opacity_bits_at(self.control).store(
                crosshair.opacity.clamp(0.1, 1.0).to_bits(),
                Ordering::Relaxed,
            );

            write_units(
                (*self.control).hud_title.as_mut_ptr(),
                proto::HUD_TITLE_UNITS,
                title,
            );

            let count = lines.len().min(proto::HUD_LINES);
            Control::hud_line_count_at(self.control).store(count as u32, Ordering::Relaxed);
            for index in 0..proto::HUD_LINES {
                let line = &mut (*self.control).hud_lines[index];
                if index < count {
                    let (label, value) = &lines[index];
                    write_units(line.label.as_mut_ptr(), proto::HUD_LABEL_UNITS, label);
                    write_units(line.value.as_mut_ptr(), proto::HUD_VALUE_UNITS, value);
                } else {
                    write_units(line.label.as_mut_ptr(), proto::HUD_LABEL_UNITS, "");
                    write_units(line.value.as_mut_ptr(), proto::HUD_VALUE_UNITS, "");
                }
            }

            sequence.fetch_add(1, Ordering::Release);
            Control::hud_active_at(self.control).store(1, Ordering::Release);
        }
    }

    /// Передаёт параметры живого цветового фильтра в блок управления.
    ///
    /// Фильтр не зависит от панели оверлея: он правит сам кадр игры и
    /// работает, даже когда показатели скрыты.
    pub fn set_filter(&self, filter: HudFilter) {
        let _guard = self
            .writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: блок управления отображён; поля меняются атомарно.
        unsafe {
            Control::filter_active_at(self.control)
                .store(u32::from(filter.enabled), Ordering::Relaxed);
            Control::filter_brightness_bits_at(self.control).store(
                filter.brightness.clamp(-1.0, 1.0).to_bits(),
                Ordering::Relaxed,
            );
            Control::filter_contrast_bits_at(self.control)
                .store(filter.contrast.clamp(0.0, 3.0).to_bits(), Ordering::Relaxed);
            Control::filter_saturation_bits_at(self.control).store(
                filter.saturation.clamp(0.0, 3.0).to_bits(),
                Ordering::Relaxed,
            );
            Control::filter_gamma_bits_at(self.control)
                .store(filter.gamma.clamp(0.5, 2.5).to_bits(), Ordering::Relaxed);
            Control::filter_temperature_bits_at(self.control).store(
                filter.temperature.clamp(-1.0, 1.0).to_bits(),
                Ordering::Relaxed,
            );
        }
    }
}

impl Drop for HookHud {
    fn drop(&mut self) {
        self.deactivate();
    }
}

/// Настройки прицела для внутриигрового оверлея.
#[derive(Debug, Clone, Copy)]
pub struct HudCrosshair {
    pub enabled: bool,
    /// 0 — крест, 1 — точка, 2 — круг, 3 — крест с точкой.
    pub style: u32,
    pub size: u32,
    pub thickness: u32,
    pub gap: u32,
    /// Цвет 0x00RRGGBB.
    pub color: u32,
    pub outline: bool,
    pub opacity: f32,
}

impl Default for HudCrosshair {
    fn default() -> Self {
        Self {
            enabled: false,
            style: 0,
            size: 10,
            thickness: 2,
            gap: 4,
            color: 0x76B900,
            outline: true,
            opacity: 0.9,
        }
    }
}

/// Состояние записи для оверлея.
#[derive(Debug, Clone, Copy, Default)]
pub struct HudRecording {
    pub active: bool,
    pub paused: bool,
    pub replay: bool,
    pub elapsed: u64,
}

/// Параметры живого цветового фильтра игры.
#[derive(Debug, Clone, Copy)]
pub struct HudFilter {
    pub enabled: bool,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub temperature: f32,
}

impl Default for HudFilter {
    fn default() -> Self {
        Self {
            enabled: false,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            temperature: 0.0,
        }
    }
}

/// Копирует UTF-16 в фиксированный массив, обнуляя хвост.
unsafe fn write_units(pointer: *mut u16, units: usize, text: &str) {
    // SAFETY: указатель смотрит в массив нужной длины внутри блока.
    let target = unsafe { std::slice::from_raw_parts_mut(pointer, units) };
    target.fill(0);
    for (slot, value) in target.iter_mut().zip(text.encode_utf16()) {
        *slot = value;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use std::time::Duration;

    use super::{
        cleanup_remote_thread, rect_covers_monitor, remote_thread_completed,
        window_looks_fullscreen, ControlView, HookCapture,
    };
    use windows::Win32::Foundation::{
        CloseHandle, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn process_handles() -> u32 {
        let mut count = 0;
        // SAFETY: pseudo-handle текущего процесса, счётчик — живая переменная.
        unsafe {
            GetProcessHandleCount(GetCurrentProcess(), &mut count).expect("счётчик дескрипторов")
        };
        count
    }

    #[test]
    fn неудачное_открытие_control_не_течёт_дескрипторами() {
        const CHILD: &str = "KVANT_HOOK_LEAK_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook::tests::неудачное_открытие_control_не_течёт_дескрипторами",
                ])
                .env(CHILD, "1")
                .status()
                .expect("дочерний тест запущен");
            assert!(status.success(), "дочерний тест утечки завершился ошибкой");
            return;
        }

        let pid = std::process::id().saturating_add(1_000_000);
        let name = kv_hook_proto::control_name(pid);
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: имя живо до конца вызова, файл не нужен для pagefile mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                kv_hook_proto::MAP_BYTES as u32,
                windows::core::PCWSTR(wide.as_ptr()),
            )
            .expect("mapping создан")
        };
        // SAFETY: дескриптор получен выше, размер совпадает с созданным.
        let view =
            unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, kv_hook_proto::MAP_BYTES) };
        assert!(!view.Value.is_null());

        let before = process_handles();
        for _ in 0..8 {
            assert!(ControlView::open(pid, Duration::ZERO).is_err());
        }
        let after = process_handles();

        // SAFETY: представление и дескриптор принадлежат тесту.
        unsafe {
            let _ = UnmapViewOfFile(view);
            let _ = CloseHandle(mapping);
        }
        assert!(
            after <= before + 1,
            "дескрипторов до {before}, после {after}"
        );
    }

    #[test]
    fn смена_generation_без_нового_seq_не_делает_кадр_свежим() {
        assert!(!HookCapture::frame_is_fresh(7, Some(7)));
        assert!(HookCapture::frame_is_fresh(8, Some(7)));
        assert!(!HookCapture::frame_is_fresh(0, None));
    }

    #[test]
    fn скрытое_окно_не_считается_fullscreen() {
        use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, RegisterClassW,
            SM_CXSCREEN, SM_CYSCREEN, WNDCLASSW, WS_POPUP,
        };

        unsafe extern "system" fn proc(
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            DefWindowProcW(window, message, wparam, lparam)
        }

        let name = format!("KvantFullscreenTest{}", std::process::id());
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).expect("module").into() };
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: windows::core::PCWSTR(wide.as_ptr()),
            ..Default::default()
        };
        assert_ne!(unsafe { RegisterClassW(&class) }, 0);
        // SAFETY: класс зарегистрирован, окно создаётся скрытым без WS_VISIBLE.
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                windows::core::PCWSTR(wide.as_ptr()),
                windows::core::PCWSTR(wide.as_ptr()),
                WS_POPUP,
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
                None,
                None,
                Some(instance),
                None,
            )
            .expect("hidden window")
        };

        let fullscreen = window_looks_fullscreen(std::process::id());
        // SAFETY: окно принадлежит тесту.
        unsafe { DestroyWindow(window).expect("window destroyed") };
        assert!(!fullscreen, "скрытое окно не должно включать DLL-режим");
    }

    #[test]
    fn прямоугольник_покрывает_монитор_только_почти_целиком() {
        use windows::Win32::Foundation::RECT;
        let monitor = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(rect_covers_monitor(
            &RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080
            },
            &monitor
        ));
        assert!(rect_covers_monitor(
            &RECT {
                left: -2,
                top: -2,
                right: 1922,
                bottom: 1082
            },
            &monitor
        ));
        assert!(!rect_covers_monitor(
            &RECT {
                left: 0,
                top: 0,
                right: 1440,
                bottom: 810
            },
            &monitor
        ));
    }

    #[test]
    fn remote_thread_completed_accepts_wait_object_0() {
        assert!(remote_thread_completed(WAIT_OBJECT_0.0));
    }

    #[test]
    fn remote_thread_completed_rejects_wait_timeout() {
        assert!(!remote_thread_completed(WAIT_TIMEOUT.0));
    }

    #[test]
    fn remote_thread_completed_rejects_wait_failed() {
        assert!(!remote_thread_completed(WAIT_FAILED.0));
    }

    #[test]
    fn remote_thread_cleanup_frees_before_closing_handles_after_completion() {
        let events = RefCell::new(Vec::new());

        cleanup_remote_thread(
            WAIT_OBJECT_0.0,
            || events.borrow_mut().push("free"),
            || events.borrow_mut().push("close_thread"),
            || events.borrow_mut().push("close_process"),
        );

        assert_eq!(
            events.into_inner(),
            ["free", "close_thread", "close_process"]
        );
    }

    #[test]
    fn remote_thread_cleanup_never_frees_without_confirmed_completion() {
        for wait in [WAIT_TIMEOUT.0, WAIT_FAILED.0] {
            let events = RefCell::new(Vec::new());

            cleanup_remote_thread(
                wait,
                || events.borrow_mut().push("free"),
                || events.borrow_mut().push("close_thread"),
                || events.borrow_mut().push("close_process"),
            );

            assert_eq!(events.into_inner(), ["close_thread", "close_process"]);
        }
    }
}
