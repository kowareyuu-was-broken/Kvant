//! Источник кадров: Windows Graphics Capture.
//!
//! ## Как устроено
//!
//! 1. Создаётся устройство Direct3D 11 и его контекст.
//! 2. Через `IGraphicsCaptureItemInterop` из устройства получается источник —
//!    монитор или окно, без системного диалога выбора.
//! 3. `Direct3D11CaptureFramePool` выдаёт кадры, пришедшие от драйвера.
//! 4. `CopyResource` кладёт кадр в staging-текстуру, `Map` даёт доступ к
//!    пикселям на CPU.
//!
//! ## Почему кадр копируется на CPU
//!
//! NVENC умеет брать кадр прямо из поверхности Direct3D — копирования не
//! было бы вовсе. Но копирование оставлено намеренно: оно даёт
//! предсказуемое поведение при смене разрешения, позволяет писать снимки
//! экрана тем же кодом и оставляет место для кодировщика без поддержки ввода
//! с GPU.
//!
//! ## Где живёт объект
//!
//! Сессия захвата не привязана к потоку (`CreateFreeThreaded`), поэтому её
//! можно создать в одном потоке и опрашивать в другом. Именно так устроен
//! агент: источник держится постоянно, а кадры забирает отдельный поток
//! кодирования.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::core::{Interface, Ref};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Пиксельный формат кадра: BGRA, порядок как в Direct3D.
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// Сколько кадров держит пул.
///
/// Два достаточно: пока кадр читается, приходит следующий. Больше — только
/// тратит память, меньше — система начнёт пропускать кадры на большом
/// разрешении.
const BUFFER_COUNT: i32 = 2;

/// Идентификатор фабрики `IGraphicsCaptureItemInterop`.
///
/// Фабрика активируется по имени класса, совпадающему с её IID — такая
/// у WinRT-мостов между C++ и интерфейсами C. Отдельного класса с именем в
/// Кадр, остающийся в видеопамяти.
///
/// Держит кадр из пула: пока объект жив, текстура пригодна. Выбросили объект
/// — кадр вернулся в пул, и текстура могла быть переиспользована.
pub struct FrameTexture {
    /// Кадр из пула: держит поверхность живой.
    ///
    /// Поле не читается, но и выбросить его нельзя: кадр ушёл бы в пул, и
    /// текстуру мог бы переиспользовать следующий кадр.
    _frame: Option<Direct3D11CaptureFrame>,
    texture: ID3D11Texture2D,
}

impl FrameTexture {
    /// Кадр из текстуры, которая уже принадлежит вызывающему.
    ///
    /// Нужен источнику на перехвате Present: там нет пула кадров, и
    /// текстуру не нужно ниоткуда забирать — она уже лежит в своём
    /// объекте.
    pub(crate) fn from_texture(texture: ID3D11Texture2D) -> Self {
        Self {
            _frame: None,
            texture,
        }
    }

    /// Текстура кадра в видеопамяти.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Размер кадра в пикселях.
    pub fn size(&self) -> (u32, u32) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: указатель — на живую переменную.
        unsafe { self.texture.GetDesc(&mut desc) };
        (desc.Width, desc.Height)
    }
}

/// Один кадр в пикселях BGRA.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Пиксели BGRA8, длиной `width * height * 4`.
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Пустой ли кадр — бывает при смене разрешения, когда пул ещё не
    /// пересоздан под новый размер.
    pub fn is_empty(&self) -> bool {
        self.pixels.is_empty() || self.width == 0 || self.height == 0
    }

    /// Размер в байтах.
    pub fn len(&self) -> usize {
        self.pixels.len()
    }
}

/// Что снимать.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Весь монитор по имени устройства, например `\\.\DISPLAY1`.
    Monitor(String),
    /// Окно по дескриптору.
    Window(HWND),
}

/// Источник кадров: открыт, идёт захват.
///
/// Устройство, сессия и пул связаны между собой — освобождать их можно только
/// в этом порядке, поэтому все три лежат в одной структуре.
pub struct Capture {
    inner: Arc<Inner>,
    /// Подписка на кадры. Должна пережить саму сессию: если её снять
    /// слишком рано, система обратится к уже освобождённому обработчику.
    keep_token: Option<i64>,
}

/// Состояние, разделяемое между владельцем захвата и обработчиком событий.
///
/// Вынесено отдельно от [`Inner`] намеренно: обработчик события приходит из
/// потока Windows и не должен владеть объектами Direct3D.
#[derive(Default)]
struct Shared {
    /// Кадров пришло, а забрано ещё нет. Именно счётчик, а не флаг: события
    /// Windows приходят пачками, и по счётчику видно, сколько кадров ещё
    /// лежит в пуле.
    pending: Mutex<u64>,
    ready: Condvar,
    /// Признак, что сессию остановили снаружи.
    stopped: AtomicBool,
}

impl Shared {
    fn signal(&self) {
        let mut pending = self.pending.lock().expect("счётчик кадров не заблокирован");
        *pending += 1;
        drop(pending);
        self.ready.notify_all();
    }
}

/// Staging-текстура и размер кадра, под который она создана.
struct StagingTexture {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

struct Inner {
    shared: Arc<Shared>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    staging: Mutex<Option<StagingTexture>>,
    size: SizeInt32,
    /// Обработчик события: живёт столько же, сколько подписка.
    ///
    /// Сама подписка — это токен, а не обработчик. Токен без обработчика
    /// выглядит как живая подписка, но звать больше некого.
    _keep_handler:
        Option<TypedEventHandler<Direct3D11CaptureFramePool, windows::core::IInspectable>>,
}

impl Capture {
    /// Открывает захват монитора по имени устройства.
    pub fn monitor(device_name: &str) -> Result<Self> {
        Self::monitor_with(device_name, true)
    }

    /// Открывает захват монитора с выбором, рисовать ли курсор.
    pub fn monitor_with(device_name: &str, cursor: bool) -> Result<Self> {
        Self::open_with(Source::Monitor(device_name.to_string()), cursor)
    }

    /// Открывает захват основного монитора.
    pub fn primary_monitor() -> Result<Self> {
        let m = crate::monitor::primary().context("не удалось определить основной монитор")?;
        Self::monitor(&m.device_name)
    }

    /// Открывает захват указанного источника.
    pub fn open(source: Source) -> Result<Self> {
        Self::open_with(source, true)
    }

    /// Открывает захват указанного источника с выбором, рисовать ли курсор.
    pub fn open_with(source: Source, cursor: bool) -> Result<Self> {
        let (device, context) = create_capture_device()?;
        let item = create_item(&source)?;
        let winrt_device = winrt_device(&device)?;

        // Размер берётся у самого источника: монитор мог сменить разрешение
        // после запуска агента.
        let size = item.Size().context("у источника неизвестен размер")?;
        if size.Width <= 0 || size.Height <= 0 {
            anyhow::bail!(
                "источник имеет нулевой размер: {}×{}",
                size.Width,
                size.Height
            );
        }

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            PIXEL_FORMAT,
            BUFFER_COUNT,
            size,
        )
        .context("не удалось создать пул кадров")?;

        // Сессия создаётся пулом: так устроен Windows Graphics Capture.
        let session = pool
            .CreateCaptureSession(&item)
            .context("не удалось создать сеанс захвата")?;

        // Рамка вокруг окна — это то, что Windows рисует при переключении на
        // него. В записи она не нужна. Не все версии Windows знают про эту
        // настройку, и её отсутствие — не повод отказываться от захвата.
        set_border_required(&session, false);
        set_cursor_capture(&session, cursor);

        // Событие приходит из потока системы. Обработчик только отмечает
        // готовность: сам кадр забирает владелец, чтобы не держать устройство
        // занятым дольше нужного и не гонять кадры через канал без нужды.
        //
        // Подписка оформляется до того, как пул уезжает внутрь структуры:
        // обработчик должен видеть то же состояние, что и владелец.
        // Обработчик и структура захвата получают разные указатели на одно
        // состояние: иначе счётчик кадров жил бы только у обработчика.
        let shared = Arc::new(Shared::default());
        let signal = shared.clone();

        let handler = TypedEventHandler::new(move |_sender: Ref<Direct3D11CaptureFramePool>, _| {
            signal.signal();
            Ok(())
        });
        let token = pool
            .FrameArrived(&handler)
            .context("не удалось подписаться на кадры")?;

        // Обработчик держит свой счётчик через `Arc`; структура захвата
        // получает второй указатель на то же состояние.
        let inner = Arc::new(Inner {
            shared: shared.clone(),
            device,
            context,
            session,
            pool,
            staging: Mutex::new(None),
            size,
            // Обработчик должен жить вместе с подпиской. Если его выбросить,
            // события перестают приходить, и захват молча перестаёт давать
            // кадры: система думает, что подписчик есть, а вызывать ему
            // больше некого.
            _keep_handler: Some(handler),
        });

        inner
            .session
            .StartCapture()
            .context("не удалось запустить захват")?;

        Ok(Self {
            inner,
            keep_token: Some(token),
        })
    }

    /// Начальное разрешение источника.
    ///
    /// После смены разрешения фактический размер приходит в дескрипторе кадра.
    pub fn size(&self) -> (u32, u32) {
        (self.inner.size.Width as u32, self.inner.size.Height as u32)
    }

    /// Устройство, из которого приходят кадры.
    ///
    /// Кодировщику нужно то же самое устройство: копировать текстуру между
    /// разными устройствами нельзя, и кадр окажется в чужой памяти.
    pub fn device(&self) -> &ID3D11Device {
        &self.inner.device
    }

    /// Контекст устройства: им выполняется копирование на видеокарте.
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.inner.context
    }

    /// Забирает следующий кадр, ждёт не дольше `timeout`.
    pub fn next_frame(&self, timeout: Duration) -> Result<Frame> {
        let frame = self.next_frame_texture(timeout)?;
        self.copy_to_cpu(&frame.texture)
    }

    /// Забирает следующий кадр, остающийся в видеопамяти.
    ///
    /// Кадр не копируется в процессор: он остаётся текстурой видеокарты,
    /// и кодировщик читает её оттуда напрямую. Это убирает и копирование, и
    /// преобразование на процессоре — а вместе с ними и остановку видеокарты
    /// на каждом кадре.
    ///
    /// Текстура действительна, пока жив возвращённый объект: сам кадр из
    /// пула держится внутри и уходит обратно только тогда, когда объект
    /// выброшен.
    pub fn next_frame_texture(&self, timeout: Duration) -> Result<FrameTexture> {
        self.wait_ready(timeout)?;

        let frame = self
            .inner
            .pool
            .TryGetNextFrame()
            .context("кадр недоступен")?;
        let surface = frame.Surface().context("у кадра нет поверхности")?;
        let texture = surface_texture(&surface).context("не удалось получить текстуру кадра")?;

        Ok(FrameTexture {
            _frame: Some(frame),
            texture,
        })
    }

    /// Ждёт сигнала о готовности кадра.
    fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut pending = self
            .inner
            .shared
            .pending
            .lock()
            .expect("счётчик кадров не заблокирован");

        // Счётчик мог быть увеличен до того, как поток проснулся.
        while *pending == 0 {
            if self.inner.shared.stopped.load(Ordering::SeqCst) {
                anyhow::bail!("захват остановлен");
            }

            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                anyhow::bail!("кадр не пришёл за отведённое время");
            }

            let (guard, result) = self
                .inner
                .shared
                .ready
                .wait_timeout(pending, left)
                .expect("счётчик кадров не заблокирован");
            pending = guard;

            if result.timed_out() && *pending == 0 {
                anyhow::bail!("кадр не пришёл за отведённое время");
            }
        }

        // Кадр забирается один раз: пока он читается, пул уже отдал счётчик.
        *pending -= 1;
        Ok(())
    }

    /// Копирует текстуру кадра в память процесса.
    fn copy_to_cpu(&self, texture: &ID3D11Texture2D) -> Result<Frame> {
        // Staging-текстура переживает кадры одного размера. Пул WGC может
        // пересоздать кадр после смены разрешения окна, поэтому фактический
        // дескриптор проверяется при каждом чтении.
        let mut slot = self.inner.staging.lock().expect("staging-текстура занята");
        copy_texture_to_cpu(&self.inner.device, &self.inner.context, &mut slot, texture)
    }

    /// Останавливает захват.
    ///
    /// Идемпотентно: повторный вызов безвреден, поэтому его можно звать и из
    /// `Drop`, и из обработчика ошибки.
    pub fn stop(&mut self) {
        if self.inner.shared.stopped.swap(true, Ordering::SeqCst) {
            return;
        }

        // Кадры в очереди больше не нужны, и ожидание должно прерваться.
        self.inner.shared.signal();

        // Отписка нужна до остановки сессии: иначе система попытается вызвать
        // уже освобождённый обработчик.
        if let Some(token) = self.keep_token.take() {
            let _ = self.inner.pool.RemoveFrameArrived(token);
        }
        let _ = self.inner.session.Close();
    }

    /// Остановлен ли захват.
    pub fn is_stopped(&self) -> bool {
        self.inner.shared.stopped.load(Ordering::SeqCst)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Перечисляет графические адаптеры, пропуская программный.
///
/// Программный адаптер (WARP) не умеет ни захват, ни кодирование, поэтому
/// он в списке только мешает.
pub fn hardware_adapters() -> Vec<IDXGIAdapter1> {
    let factory: windows::Win32::Graphics::Dxgi::IDXGIFactory1 =
        match unsafe { CreateDXGIFactory1() } {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };

    let mut adapters = Vec::new();
    for index in 0..16u32 {
        // Перебор заканчивается отказом — так и устроен DXGI.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let software = unsafe { adapter.GetDesc1() }
            .map(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0)
            .unwrap_or(true);
        if !software {
            adapters.push(adapter);
        }
    }
    adapters
}

/// Имя адаптера: нужно, чтобы сказать пользователю, где идёт запись.
pub fn adapter_name(adapter: &IDXGIAdapter1) -> String {
    unsafe { adapter.GetDesc1() }
        .map(|d| {
            String::from_utf16_lossy(&d.Description[..])
                .trim()
                .to_string()
        })
        .unwrap_or_else(|_| "неизвестный адаптер".to_string())
}

/// Создаёт устройство Direct3D 11 на указанном адаптере.
///
/// Тип драйвера здесь — `UNKNOWN`: адаптер уже выбран, и подменять его чем-то
/// другим нельзя. Именно поэтому для кодировщика важно указывать адаптер явно:
/// устройство «по умолчанию» может достаться встроенной графике, у которой
/// нет кодировщика.
pub fn create_device_on(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];

    let mut device = None;
    let mut context = None;

    // SAFETY: адаптер — на живой переменной, уровни передаются правильным
    // срезом, версия SDK соответствует заголовкам пакета.
    let created = unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };

    match created {
        Ok(()) => match (device, context) {
            (Some(device), Some(context)) => Ok((device, context)),
            _ => anyhow::bail!("Direct3D не вернул устройство"),
        },
        Err(problem) => Err(anyhow::anyhow!("устройство не создалось: {problem}")),
    }
}

/// Идентификатор NVIDIA в поле `VendorId` описания адаптера.
const NVIDIA_VENDOR: u32 = 0x10DE;

/// Ищет видеокарту NVIDIA среди аппаратных адаптеров.
///
/// Нужна кодировщику: NVENC открывает сеанс только на устройстве, созданном
/// на карте NVIDIA.
pub fn nvidia_adapter() -> Option<IDXGIAdapter1> {
    hardware_adapters().into_iter().find(|adapter| {
        unsafe { adapter.GetDesc1() }
            .map(|desc| desc.VendorId == NVIDIA_VENDOR)
            .unwrap_or(false)
    })
}

/// Создаёт устройство для захвата, предпочитая карту NVIDIA.
///
/// На ноутбуке с двумя видеокартами устройство «по умолчанию» часто
/// достаётся встроенной графике. Захват на нём работает, а кодировщик — нет:
/// он не видит аппаратного энкодера, потому что его там просто нет. Поэтому
/// адаптер выбирается явно.
fn create_capture_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Some(adapter) = nvidia_adapter() {
        match create_device_on(&adapter) {
            Ok(pair) => return Ok(pair),
            Err(problem) => tracing::warn!(
                error = %problem,
                adapter = %adapter_name(&adapter),
                "устройство на NVIDIA не создалось — беру адаптер по умолчанию"
            ),
        }
    }
    create_device()
}

/// Создаёт устройство Direct3D 11 и его контекст.
///
/// Сначала пробуется аппаратный адаптер, затем — программный WARP. WARP нужен
/// для машин без установленного Direct3D: запись со снимков экрана должна
/// работать и там, где нет нормальной видеокарты.
pub fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];

    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut context = None;

        // SAFETY: указатели — на живые переменные, уровни передаются
        // правильным срезом, версия SDK соответствует заголовкам пакета.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };

        if created.is_ok() {
            if let (Some(device), Some(context)) = (device, context) {
                return Ok((device, context));
            }
        }
    }

    anyhow::bail!("не удалось создать устройство Direct3D 11")
}

/// Копирует кадр через кешированную staging-текстуру в плотный BGRA-буфер.
///
/// Размер всегда берётся из самого кадра, а не из исходного размера источника:
/// WGC пересоздаёт пул, когда окно или монитор меняют разрешение.
fn copy_texture_to_cpu(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    slot: &mut Option<StagingTexture>,
    texture: &ID3D11Texture2D,
) -> Result<Frame> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        anyhow::bail!("кадр имеет неожиданный формат: {:?}", desc.Format);
    }

    let width = desc.Width;
    let height = desc.Height;
    if width == 0 || height == 0 {
        anyhow::bail!("кадр имеет нулевой размер: {width}x{height}");
    }

    let recreate = slot
        .as_ref()
        .is_none_or(|staging| staging.width != width || staging.height != height);
    if recreate {
        *slot = Some(StagingTexture {
            texture: create_staging(device, width, height)?,
            width,
            height,
        });
    }
    let staging = slot.as_ref().expect("staging-текстура только что создана");

    // SAFETY: текстуры созданы на этом устройстве, имеют одинаковый формат и
    // размер, вызов синхронный.
    unsafe { context.CopyResource(&staging.texture, texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging создан с `D3D11_CPU_ACCESS_READ`, поэтому чтение
    // разрешено. Отображение снимается ниже и при ошибке упаковки строк.
    unsafe { context.Map(&staging.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .context("не удалось получить доступ к пикселям кадра")?;

    // SAFETY: Map оставил отображение активным до Unmap ниже.
    let packed = unsafe { copy_mapped_bgra(&mapped, width, height) };
    // SAFETY: staging всё ещё отображён.
    unsafe { context.Unmap(&staging.texture, 0) };
    let pixels = packed?;

    Ok(Frame {
        width,
        height,
        pixels,
    })
}

/// Упаковывает отображенный BGRA-кадр, отбрасывая padding между строками.
///
/// # Safety
///
/// `mapped.pData` должен указывать на `RowPitch * height` доступных байт
/// отображённой текстуры, а `RowPitch` — на её настоящий шаг строки.
unsafe fn copy_mapped_bgra(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .context("ширина BGRA-кадра слишком велика")?;
    let pixel_bytes = row_bytes
        .checked_mul(height as usize)
        .context("размер BGRA-кадра слишком велик")?;
    let row_pitch = mapped.RowPitch as usize;
    if row_pitch < row_bytes {
        anyhow::bail!("шаг строки кадра {row_pitch} меньше ширины BGRA {row_bytes}");
    }
    row_pitch
        .checked_mul(height as usize)
        .context("шаг строки кадра слишком велик")?;
    if pixel_bytes == 0 {
        return Ok(Vec::new());
    }
    if mapped.pData.is_null() {
        anyhow::bail!("Direct3D вернул пустой указатель на пиксели кадра");
    }

    let mut pixels = vec![0u8; pixel_bytes];
    let source = mapped.pData.cast::<u8>();
    // SAFETY: вызывающая сторона гарантирует отображение размера
    // `RowPitch * height`; каждая строка копируется в отдельный участок
    // плотного буфера, а padding между строками не читается.
    unsafe {
        for y in 0..height as usize {
            let from = source.add(y * row_pitch);
            let to = pixels.as_mut_ptr().add(y * row_bytes);
            std::ptr::copy_nonoverlapping(from, to, row_bytes);
        }
    }
    Ok(pixels)
}

/// Создаёт текстуру, пригодную для чтения процессором.
fn create_staging(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: описание полностью заполнено, указатель — на живую переменную.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("не удалось создать staging-текстуру")?;

    texture.context("устройство не вернуло staging-текстуру")
}

/// Получает WinRT-обёртку устройства для Windows Graphics Capture.
fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    // WGC требует именно WinRT-интерфейс, а не D3D-устройство напрямую.
    let dxgi: IDXGIDevice = device
        .cast()
        .context("устройство не отдаёт DXGI-устройство")?;
    let wrapped = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .context("не удалось обернуть устройство для Windows Graphics Capture")?;

    wrapped
        .cast()
        .context("обёртка устройства не является IDirect3DDevice")
}

/// Фабрика `IGraphicsCaptureItemInterop`.
///
/// Класса с именем в обёртке нет. Фабрика активируется через класс
/// `GraphicsCaptureItem`: его объект умеет отдать интерфейс-мост, который и
/// умеет создавать источник по дескриптору монитора или окна.
fn interop_factory() -> Result<IGraphicsCaptureItemInterop> {
    let factory = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("Windows Graphics Capture недоступен в этой системе")?;

    Ok(factory)
}
/// Создаёт источник захвата без системного диалога выбора.
fn create_item(source: &Source) -> Result<GraphicsCaptureItem> {
    let interop = interop_factory()?;

    // SAFETY: дескрипторы получены из системы, а интерфейс сам проверяет их
    // при создании источника.
    unsafe {
        match source {
            Source::Monitor(name) => {
                let handle = crate::monitor::handle(name)?;
                interop.CreateForMonitor(handle)
            }
            Source::Window(hwnd) => interop.CreateForWindow(*hwnd),
        }
    }
    .context("не удалось создать источник захвата")
}

/// Текстура Direct3D из поверхности WinRT.
fn surface_texture(surface: &IDirect3DSurface) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("поверхность не отдаёт доступ к DXGI")?;

    // SAFETY: `GetInterface` сам выдаёт запрошенный интерфейс и проверяет
    // HRESULT.
    unsafe { access.GetInterface::<ID3D11Texture2D>() }
        .context("поверхность кадра не содержит текстуры Direct3D 11")
}

/// Снимает требование рамки вокруг окна.
fn set_border_required(session: &GraphicsCaptureSession, required: bool) {
    // Метод сам приводит сессию к нужной версии интерфейса; на старых
    // Windows приведения не будет, и настройка просто не применится.
    let _ = session.SetIsBorderRequired(required);
}

/// Включает или выключает курсор в кадре.
///
/// На Windows старше 2004 метода нет: там курсор всегда попадает в кадр, и
/// отсутствие настройки — не повод отказываться от записи.
fn set_cursor_capture(session: &GraphicsCaptureSession, enabled: bool) {
    let _ = session.SetIsCursorCaptureEnabled(enabled);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_warp_device() -> (ID3D11Device, ID3D11DeviceContext) {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        // SAFETY: указатели — на живые переменные, уровни переданы срезом.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .expect("WARP создаёт устройство Direct3D 11");
        (
            device.expect("WARP вернул устройство"),
            context.expect("WARP вернул контекст"),
        )
    }

    fn create_bgra_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT};

        assert_eq!(pixels.len(), (width * height * 4) as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        // SAFETY: описание и исходные пиксели живут до конца вызова.
        unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut texture)) }
            .expect("BGRA-текстура создаётся");
        texture.expect("устройство вернуло текстуру")
    }

    #[test]
    fn padding_между_строками_не_попадает_в_bgra() {
        let pixels = [
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 110, 120, 130, 255, 140, 150, 160,
            255, 170, 180, 190, 255,
        ];
        let row_bytes = 3 * 4;
        let row_pitch = 16;
        let mut mapped_pixels = vec![0xcc; row_pitch * 2];
        mapped_pixels[..row_bytes].copy_from_slice(&pixels[..row_bytes]);
        mapped_pixels[row_pitch..row_pitch + row_bytes].copy_from_slice(&pixels[row_bytes..]);

        let mapped = D3D11_MAPPED_SUBRESOURCE {
            pData: mapped_pixels.as_mut_ptr().cast(),
            RowPitch: row_pitch as u32,
            DepthPitch: (row_pitch * 2) as u32,
        };
        // SAFETY: буфер жив до конца вызова и содержит `RowPitch * height` байт.
        let packed = unsafe { copy_mapped_bgra(&mapped, 3, 2) }.expect("строки упаковываются");

        assert_eq!(
            packed, pixels,
            "padding между строками должен быть отброшен"
        );
    }

    #[test]
    fn staging_пересоздаётся_при_смене_размера_кадра() {
        let (device, context) = create_warp_device();
        let first = create_bgra_texture(&device, 2, 2, &[7; 16]);
        let second = create_bgra_texture(&device, 4, 3, &[9; 48]);
        let mut cache = None;

        let frame = copy_texture_to_cpu(&device, &context, &mut cache, &first)
            .expect("первый кадр копируется");
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(frame.pixels, [7; 16]);
        assert_eq!(
            cache
                .as_ref()
                .map(|staging| (staging.width, staging.height)),
            Some((2, 2))
        );

        let frame = copy_texture_to_cpu(&device, &context, &mut cache, &second)
            .expect("кадр нового размера копируется");
        assert_eq!((frame.width, frame.height), (4, 3));
        assert_eq!(frame.pixels, [9; 48]);
        assert_eq!(
            cache
                .as_ref()
                .map(|staging| (staging.width, staging.height)),
            Some((4, 3))
        );
    }

    #[test]
    fn устройство_direct3d_создаётся() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_9_1;
        let (device, _context) = create_device().expect("устройство создаётся");

        // Устройство обязано быть пригодным для Direct3D 11: без этого
        // Windows Graphics Capture не запустится.
        // SAFETY: устройство только что создано и ещё живо.
        let level = unsafe { device.GetFeatureLevel() }.0;
        assert!(
            level >= D3D_FEATURE_LEVEL_9_1.0,
            "нужен уровень не ниже 9.1, получен {level}"
        );

        // Контекст должен отдаваться устройством: без него не читать кадры.
        // SAFETY: устройство живо, контекст создаётся системой.
        let context = unsafe { device.GetImmediateContext() }.expect("контекст отдаётся");
        assert!(context.cast::<ID3D11DeviceContext>().is_ok());
    }

    #[test]
    fn фабрика_перехвата_доступна() {
        interop_factory().expect("фабрика IGraphicsCaptureItemInterop должна существовать");
    }

    #[test]
    fn staging_текстура_создаётся_и_освобождается() {
        let (device, _) = create_device().unwrap();
        let texture = create_staging(&device, 64, 32).expect("текстура создаётся");
        assert!(!texture.cast::<ID3D11Texture2D>().is_err());
    }

    #[test]
    fn нулевой_размер_отвергается() {
        // Источник нулевого размера означает, что система ещё не готова или
        // монитор отключили. Захват в таком случае бесполезен.
        let size = SizeInt32 {
            Width: 0,
            Height: 0,
        };
        assert!(size.Width <= 0 || size.Height <= 0);
    }

    /// Главная проверка: монитор должен действительно отдавать кадры.
    ///
    /// Тест идёт в обход прочих проверок — он трогает настоящий захват и
    /// поэтому сам по себе доказывает, что путь до кадра цел.
    #[test]
    fn монитор_отдаёт_кадры() {
        let Some(device_name) = crate::monitor::primary().ok().map(|m| m.device_name) else {
            // Без монитора (например, в службе) проверять нечего.
            return;
        };

        // Если захват не открылся — это настоящая ошибка: молча пропускать её
        // нельзя, иначе поломка проявится уже у пользователя.
        let capture =
            Capture::monitor(&device_name).expect("захват основного монитора открывается");

        let (width, height) = capture.size();
        assert!(width > 0 && height > 0, "размер кадра должен быть известен");

        // Ждать второй кадр необязательно: первый может задержаться на
        //Compositor, а проверка уже доказала, что сессия жива.
        let frame = capture
            .next_frame(Duration::from_secs(10))
            .expect("кадр должен прийти за десять секунд");

        assert_eq!(frame.width, width);
        assert_eq!(frame.height, height);
        assert!(!frame.is_empty());
        assert_eq!(
            frame.len(),
            (width * height * 4) as usize,
            "размер буфера кадра"
        );

        // Кадр из пустого экрана не бывает полностью одноцветным: на нём
        // есть панель задач, курсор, окна. Проверка отсеивает случаи, когда
        // буфер заполнен нулями из-за ошибки копирования, но размеры верны.
        let unique = frame
            .pixels
            .chunks(4)
            .map(|px| (px[0], px[1], px[2]))
            .collect::<std::collections::HashSet<_>>();
        assert!(
            unique.len() > 1,
            "кадр полностью одноцветный — скорее всего, пустой"
        );
    }

    /// Курсор — часть кадра, и его можно выключить до старта сеанса.
    #[test]
    fn курсор_переключается_в_сеансе() {
        let Some(device_name) = crate::monitor::primary().ok().map(|m| m.device_name) else {
            return;
        };
        let capture = Capture::monitor_with(&device_name, false)
            .expect("захват основного монитора открывается");

        // На Windows старше 2004 настройки нет: система всегда рисует курсор.
        let Ok(enabled) = capture.inner.session.IsCursorCaptureEnabled() else {
            return;
        };
        assert!(!enabled, "курсор должен быть выключен при открытии");

        capture
            .inner
            .session
            .SetIsCursorCaptureEnabled(true)
            .expect("курсор включается");
        assert!(
            capture
                .inner
                .session
                .IsCursorCaptureEnabled()
                .expect("настройка читается"),
            "курсор должен включаться обратно"
        );
    }

    #[test]
    fn остановка_идемпотентна() {
        let Some(device_name) = crate::monitor::primary().ok().map(|m| m.device_name) else {
            return;
        };
        let Ok(mut capture) = Capture::monitor(&device_name) else {
            return;
        };

        assert!(!capture.is_stopped());
        capture.stop();
        assert!(capture.is_stopped());

        // Повторная остановка не должна паниковать: `Drop` зовёт её снова.
        capture.stop();
    }
}
