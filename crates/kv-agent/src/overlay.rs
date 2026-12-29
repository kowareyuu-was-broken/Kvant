//! Оверлей: отдельное окно поверх игр.
//!
//! ## Два режима
//!
//! * Панель записи: показывает, идёт ли запись, сколько она идёт и в какой
//!   файл пишется. Внизу — кнопки: начать или остановить запись, сохранить
//!   момент, открыть папку с записями, показать показатели, открыть
//!   фильтры. Окно в этом режиме забирает щелчки мыши, но не забирает фокус:
//!   игра должна продолжать считать, что она в фокусе.
//! * Показатели: FPS, frametime, температура видеокарты и видеопамять.
//!   Окно прозрачно для мыши — нажатия проходят в игру. Этот режим
//!   включается отдельно: кнопкой в панели или горячей клавишей.
//!
//! ## Почему без захвата экрана
//!
//! Показатели берутся из драйвера (NVML), а не с экрана. Захват экрана для
//! счётчика кадров стоил бы слишком дорого: это целый конвейер ради цифры
//! в углу.
//!
//! ## Как оверлей не попадает в запись
//!
//! Windows умеет исключать окно из записи: `SetWindowDisplayAffinity` с
//! флагом «не показывать в захвате». Окно остаётся видимым на экране, но
//! в записи его нет. Это ровно то, что нужно, когда пользователь выбрал
//! «не записывать оверлей».
//!
//! ## Что здесь сделано непривычным
//!
//! Фон рисует сама система: кисть окна закреплена за классом. Рисование в
//! обработчике ограничено текстом и кнопками. Так меньше вызовов графики —
//! а значит, меньше шансов уронить программу прямо посреди игры.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use kv_core::config::{
    Corner, CrosshairStyle, MetricsLayout, MetricsPlace, OverlayConfig, OverlayDock,
};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    GetStockObject, SelectObject, SetBkMode, SetTextAlign, SetTextColor, DEFAULT_CHARSET,
    DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, HBITMAP, HFONT, HGDIOBJ, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TA_LEFT, TA_TOP, TRANSPARENT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetWindowRect, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
    HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, LWA_COLORKEY, PM_REMOVE, SWP_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT, WM_QUIT,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

/// Класс окна: один на весь процесс.
const CLASS_NAME: windows::core::PCWSTR = w!("KvantOverlayWindow");

/// Как часто окно перерисовывается, миллисекунды.
const TIMER_MS: u32 = 500;

/// Ширина панели в пикселях при масштабе 1.
const PANEL_WIDTH: i32 = 300;

/// Отступ от края монитора.
const EDGE_MARGIN: i32 = 24;

/// Ширина окна показателей столбиком и в строчку.
const METRICS_WIDTH: i32 = 280;
const METRICS_ROW_WIDTH: i32 = 470;

/// Пользовательское сообщение: настройки изменились, окно пересчитывает
/// размер и положение.
const WM_OVERLAY_CONFIG: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
/// Пользовательское сообщение: изменились только данные, окно перерисовывается
/// без пересчёта геометрии. Так окно не мигает на каждом обновлении.
const WM_OVERLAY_CONTENT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;

/// Что можно сделать с оверлеем.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Включить фильтр по имени.
    Filter(String),
    /// Изменить правку цвета.
    Adjust(AdjustKind, f32),
    /// Начать или остановить запись.
    ToggleRecording,
    /// Приостановить запись или продолжить её.
    TogglePause,
    /// Сохранить клип заданной в настройках оверлея длительности.
    SaveOverlayClip,
    /// Открыть папку с записями.
    OpenFolder,
    /// Переключить режим: панель записи или показатели.
    ToggleMetrics,
    /// Показать или спрятать фильтры.
    ToggleFilters,
}

/// Какая правка цвета меняется.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjustKind {
    /// Яркость.
    Brightness,
    /// Контраст.
    Contrast,
    /// Насыщенность.
    Saturation,
    /// Гамма.
    Gamma,
    /// Теплота.
    Temperature,
}

/// Одна строка показателей: подпись и значение.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricLine {
    pub label: String,
    pub value: String,
}

/// Куда отправлять действия панели.
static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Action>>> = Mutex::new(None);

/// Задаёт канал для действий панели.
pub fn set_actions(sender: tokio::sync::mpsc::UnboundedSender<Action>) {
    *ACTIONS.lock().expect("канал действий не заблокирован") = Some(sender);
}

/// Отправляет действие панели.
fn send(action: Action) {
    if let Ok(guard) = ACTIONS.lock() {
        if let Some(sender) = guard.as_ref() {
            let _ = sender.send(action);
        }
    }
}

/// Короткие названия фильтров для кнопок панели.
///
/// Полные названия не помещаются в треть панели, а обрезанное слово
/// ничего не говорит.
const SHORT_FILTERS: [&str; 10] = [
    "нет",
    "яркий",
    "кино",
    "тёплый",
    "холодный",
    "ч/б",
    "винтаж",
    "нуар",
    "мягкий",
    "сочный",
];

/// Состояние записи для панели.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    /// Идёт ли запись.
    pub active: bool,
    /// Запись идёт, но стоит на паузе.
    pub paused: bool,
    /// Сколько секунд идёт запись.
    pub elapsed: u64,
    /// Имя текущего файла.
    pub file: String,
    /// Включён ли буфер моментов.
    pub replay: bool,
}

/// Что показывать оверлею.
#[derive(Debug, Clone, Default)]
pub struct Content {
    /// Показатели: подпись и значение.
    pub metrics: Vec<MetricLine>,
    /// Состояние записи.
    pub recording: Recording,
    /// Показан ли блок фильтров.
    pub filters_open: bool,
    /// Фильтры: имя и название.
    pub filters: Vec<(String, String)>,
    /// Яркость, контраст, насыщенность, гамма, теплота.
    pub adjust: (f32, f32, f32, f32, f32),
    /// Выбранный фильтр.
    pub filter: String,
}

/// Состояние окна: то, чем окно рисует.
#[derive(Default)]
struct Shared {
    /// Что показывать.
    content: Mutex<Content>,
    /// Настройки: положение, размер, прозрачность.
    config: Mutex<OverlayConfig>,
}

/// Общее состояние: окно одно на процесс, поэтому состояние одно.
fn shared() -> &'static Mutex<Option<Arc<Shared>>> {
    static SHARED: OnceLock<Mutex<Option<Arc<Shared>>>> = OnceLock::new();
    SHARED.get_or_init(|| Mutex::new(None))
}

/// Виды открытых окон оверлея.
///
/// Обработчик окна получает только дескриптор, а рисовать нужно по-разному:
/// панель, счётчики и индикатор выглядят неодинаково. Поэтому вид
/// запоминается здесь.
static WINDOW_KINDS: Mutex<Vec<(usize, WindowKind)>> = Mutex::new(Vec::new());

/// Запоминает вид окна.
fn remember_kind(handle: HWND, kind: WindowKind) {
    if let Ok(mut kinds) = WINDOW_KINDS.lock() {
        kinds.retain(|(raw, _)| *raw != handle.0 as usize);
        kinds.push((handle.0 as usize, kind));
    }
}

/// Вид окна по дескриптору.
fn kind_of(handle: HWND) -> WindowKind {
    WINDOW_KINDS
        .lock()
        .ok()
        .and_then(|kinds| {
            kinds
                .iter()
                .find(|(raw, _)| *raw == handle.0 as usize)
                .map(|(_, kind)| *kind)
        })
        .unwrap_or(WindowKind::Panel)
}

/// Положение панели, которое пользователь выбрал мышью.
///
/// Запоминается в потоке окна, а сохраняет его агент: конфиг живёт не здесь.
static PANEL_DRAGGED: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// Забирает положение панели, если её перетаскивали с прошлого раза.
pub fn take_panel_position() -> Option<(i32, i32)> {
    PANEL_DRAGGED.lock().ok().and_then(|mut slot| slot.take())
}

/// Положение окна показателей после перетаскивания с Alt.
static METRICS_DRAGGED: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// Забирает новое положение показателей.
pub fn take_metrics_position() -> Option<(i32, i32)> {
    METRICS_DRAGGED.lock().ok().and_then(|mut slot| slot.take())
}

/// Текущее перетаскивание окна.
struct DragState {
    handle: usize,
    /// Смещение курсора от левого верхнего угла окна.
    offset: (i32, i32),
    kind: WindowKind,
    moved: bool,
}

static DRAG: Mutex<Option<DragState>> = Mutex::new(None);

/// Нажат ли Alt: с ним перетаскиваются окна, прозрачные для мыши.
fn alt_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU};
    // SAFETY: запрос состояния клавиши ничего не меняет.
    unsafe { GetAsyncKeyState(VK_MENU.0 as i32) < 0 }
}

/// Высота полосы заголовка показателей, за которую их можно тащить.
fn metrics_header_height() -> i32 {
    let config = config().unwrap_or_default();
    let scale = config.metrics_scale.clamp(0.5, 3.0);
    let base = if config.metrics_title.trim().is_empty() {
        14.0
    } else {
        30.0
    };
    (base * scale) as i32
}

/// Курсор над заголовком окна показателей.
fn metrics_header_at(handle: HWND) -> bool {
    let mut cursor = POINT::default();
    let mut rect = RECT::default();
    // SAFETY: структуры свои, дескриптор окна настоящий.
    unsafe {
        if GetCursorPos(&mut cursor).is_err() || GetWindowRect(handle, &mut rect).is_err() {
            return false;
        }
    }
    cursor.y >= rect.top && cursor.y < rect.top + metrics_header_height()
}

/// Положение панели у выбранной стороны экрана.
fn panel_position(config: &OverlayConfig, width: i32, height: i32) -> (i32, i32) {
    let (left, top, right, bottom) = monitor_work_bounds(config.monitor);
    let (x, y) = match config.dock {
        OverlayDock::Left => (
            left + EDGE_MARGIN,
            top + ((bottom - top - height) / 2).max(EDGE_MARGIN),
        ),
        OverlayDock::Right => (
            right - width - EDGE_MARGIN,
            top + ((bottom - top - height) / 2).max(EDGE_MARGIN),
        ),
        OverlayDock::Top => (
            left + ((right - left - width) / 2).max(EDGE_MARGIN),
            top + EDGE_MARGIN,
        ),
        OverlayDock::Bottom => (
            left + ((right - left - width) / 2).max(EDGE_MARGIN),
            bottom - height - EDGE_MARGIN,
        ),
        OverlayDock::Manual => {
            // Игра могла сменить разрешение: старое место может выйти за
            // экран. Прижимаем его к новым границам, а не сбрасываем в
            // левый верхний угол — иначе панель наезжала бы на счётчики.
            match config.panel_position {
                Some((x, y)) => (
                    x.clamp(left, (right - width).max(left)),
                    y.clamp(top, (bottom - height).max(top)),
                ),
                None => (left + EDGE_MARGIN, top + EDGE_MARGIN),
            }
        }
    };
    (
        x.clamp(left, (right - width).max(left)),
        y.clamp(top, (bottom - height).max(top)),
    )
}

/// Положение окна показателей.
fn metrics_position(config: &OverlayConfig, width: i32, height: i32) -> (i32, i32) {
    let (left, top, right, bottom) = monitor_work_bounds(config.monitor);
    if config.metrics_place == MetricsPlace::Manual {
        if let Some((x, y)) = config.metrics_position {
            // Как и панель, счётчики прижимаются к новым границам экрана
            // после смены разрешения.
            return (
                x.clamp(left, (right - width).max(left)),
                y.clamp(top, (bottom - height).max(top)),
            );
        }
    }
    let (x, y) = match config.metrics_place {
        MetricsPlace::TopRight => (right - width - EDGE_MARGIN, top + EDGE_MARGIN),
        MetricsPlace::BottomLeft => (left + EDGE_MARGIN, bottom - height - EDGE_MARGIN),
        MetricsPlace::BottomRight => (right - width - EDGE_MARGIN, bottom - height - EDGE_MARGIN),
        MetricsPlace::Manual | MetricsPlace::TopLeft => (left + EDGE_MARGIN, top + EDGE_MARGIN),
    };
    (
        x.clamp(left, (right - width).max(left)),
        y.clamp(top, (bottom - height).max(top)),
    )
}

/// Размер окна показателей.
fn metrics_size(config: &OverlayConfig, content: &Content) -> (i32, i32) {
    let scale = config.metrics_scale.clamp(0.5, 3.0);
    let columns = if config.metrics_layout == MetricsLayout::Row {
        2
    } else {
        1
    };
    let width = if columns == 2 {
        METRICS_ROW_WIDTH
    } else {
        METRICS_WIDTH
    };
    let title = usize::from(!config.metrics_title.trim().is_empty());
    let rows = content.metrics.len().div_ceil(columns);
    let height = 10 + (title * 20) + rows * 19 + 10;
    (
        (width as f32 * scale) as i32,
        ((height as f32 * scale) as i32).max((40.0 * scale) as i32),
    )
}

/// Размер окна прицела: лучи, зазор и небольшой запас.
fn crosshair_window_size(config: &OverlayConfig) -> i32 {
    let cross = &config.crosshair;
    let reach = cross.size.max(2) + cross.gap + cross.thickness.max(1) + 10;
    (reach * 2).clamp(80, 320) as i32
}

/// Центр прицела на выбранном мониторе.
fn crosshair_position(config: &OverlayConfig, size: i32) -> (i32, i32) {
    let (left, top, right, bottom) = monitor_bounds(config.monitor);
    (
        left + (right - left - size) / 2,
        top + (bottom - top - size) / 2,
    )
}

/// Цвет из `#RRGGBB`.
fn parse_color(value: &str) -> COLORREF {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            // COLORREF хранит BGR, а не RGB.
            return COLORREF(u32::from(b) << 16 | u32::from(g) << 8 | u32::from(r));
        }
    }
    COLORREF(0x0000B976)
}

/// Размер окна индикатора: точка и время записи.
fn indicator_size(scale: f32) -> (i32, i32) {
    let scale = scale.clamp(0.5, 3.0);
    ((120.0 * scale) as i32, (26.0 * scale) as i32)
}

/// Положение индикатора в выбранном углу.
///
/// Отступ от края небольшой: индикатор не должен мешать игре, но должен
/// быть виден.
fn indicator_position(
    corner: kv_core::config::Corner,
    width: i32,
    height: i32,
    monitor: u32,
) -> (i32, i32) {
    const MARGIN: i32 = 24;

    // Экран берём по рабочей области: счётчики задатчиков не нужны.
    let (left, top, right, bottom) = monitor_work_bounds(monitor);

    match corner {
        kv_core::config::Corner::TopLeft => (left + MARGIN, top + MARGIN),
        kv_core::config::Corner::TopRight => (right - width - MARGIN, top + MARGIN),
        kv_core::config::Corner::BottomLeft => (left + MARGIN, bottom - height - MARGIN),
        kv_core::config::Corner::BottomRight => (right - width - MARGIN, bottom - height - MARGIN),
    }
}

/// Границы монитора в координатах рабочего стола.
///
/// Номер монитора тот же, что в списке для записи: он не зависит от того,
/// какой монитор основной. Если монитор отключили, берётся основной.
fn monitor_bounds(index: u32) -> (i32, i32, i32, i32) {
    let primary = || {
        let (width, height) = screen_size();
        (0, 0, width, height)
    };

    let Ok(monitors) = kv_capture::monitor::enumerate() else {
        return primary();
    };
    let Some(monitor) = monitors
        .iter()
        .find(|monitor| monitor.index == index as usize)
        .or_else(|| monitors.iter().find(|monitor| monitor.is_primary))
    else {
        return primary();
    };
    monitor.bounds
}

/// Рабочая область монитора: без панели задач.
fn monitor_work_bounds(index: u32) -> (i32, i32, i32, i32) {
    let fallback = || {
        let (width, height) = screen_size();
        (0, 0, width, height)
    };

    let Ok(monitors) = kv_capture::monitor::enumerate() else {
        return fallback();
    };
    let Some(monitor) = monitors
        .iter()
        .find(|monitor| monitor.index == index as usize)
        .or_else(|| monitors.iter().find(|monitor| monitor.is_primary))
    else {
        return fallback();
    };
    monitor.work_bounds
}

/// Разрешение экрана в пикселях.
fn screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    // SAFETY: запрос метрик окна ничего не меняет и не требует буферов.
    unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(1),
            GetSystemMetrics(SM_CYSCREEN).max(1),
        )
    }
}

/// Какое это окно оверлея.
///
/// Оверлей — это три отдельных окна, а не одно: панель может перекрывать
/// игру, счётчики производительности не должны перекрываться ничего, а
/// индикатор записи живёт в своём углу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// Панель управления записью.
    Panel,
    /// Счётчики производительности.
    Metrics,
    /// Индикатор записи: зелёная точка и время.
    Indicator,
    /// Прицел по центру экрана.
    Crosshair,
}

/// Оверлей.
pub struct Overlay {
    /// Потоки окон.
    threads: Vec<std::thread::JoinHandle<()>>,
    /// Дескрипторы окон: панель, счётчики, индикатор, прицел.
    windows: [Arc<std::sync::atomic::AtomicU32>; 4],
    /// Показывается ли панель.
    visible: Arc<AtomicBool>,
    /// Показываются ли счётчики.
    metrics_visible: Arc<AtomicBool>,
}

impl Overlay {
    /// Создаёт окна оверлея.
    ///
    /// Окна создаются скрытыми: показывать их нужно только по требованию.
    pub fn start(config: OverlayConfig) -> Option<Self> {
        let state = Arc::new(Shared {
            content: Mutex::new(Content::default()),
            config: Mutex::new(config),
        });
        *shared().lock().expect("состояние оверлея не заблокировано") = Some(state.clone());

        let visible = Arc::new(AtomicBool::new(false));
        let metrics_visible = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let windows = [
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ];

        for (index, kind) in [
            WindowKind::Panel,
            WindowKind::Metrics,
            WindowKind::Indicator,
            WindowKind::Crosshair,
        ]
        .into_iter()
        .enumerate()
        {
            let thread_state = state.clone();
            let thread_window = windows[index].clone();
            let thread_visible = visible.clone();

            let thread = std::thread::Builder::new()
                .name(format!("kv-overlay-{}", kind_name(kind)))
                .spawn(move || {
                    run(thread_state, thread_window, thread_visible, kind);
                })
                .ok()?;

            threads.push(thread);
        }

        Some(Overlay {
            threads,
            windows,
            visible,
            metrics_visible,
        })
    }

    /// Обновляет содержимое.
    ///
    /// Режим при этом сохраняется: его меняет пользователь кнопкой, и
    /// обновление показателей не должно его затирать.
    pub fn set_content(&self, content: Content) {
        if let Some(state) = shared().lock().ok().and_then(|s| s.clone()) {
            if let Ok(mut current) = state.content.lock() {
                *current = content;
            }
        }

        for handle in self.handles() {
            // Данные лежат в общем состоянии. Геометрию здесь не трогаем:
            // она меняется только вместе с настройками, а не на каждом
            // обновлении цифр — иначе окно мигало бы дважды в секунду.
            // SAFETY: дескриптор жив: окно создано в этом же процессе.
            unsafe {
                let _ = PostMessageW(Some(handle), WM_OVERLAY_CONTENT, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Дескрипторы окон.
    fn handles(&self) -> Vec<HWND> {
        self.windows
            .iter()
            .filter_map(|slot| {
                let raw = slot.load(Ordering::SeqCst);
                if raw == 0 {
                    None
                } else {
                    Some(HWND(raw as *mut std::ffi::c_void))
                }
            })
            .collect()
    }

    /// Показывает или прячет панель управления записью.
    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::SeqCst);
        self.set_window_visible(WindowKind::Panel, visible);
    }

    /// Показывается ли панель.
    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::SeqCst)
    }

    /// Показывает или прячет счётчики производительности.
    ///
    /// Счётчики живут отдельно от панели: панель может перекрывать игру
    /// целиком, а цифры должны читаться всегда.
    pub fn set_metrics_visible(&self, visible: bool) {
        self.metrics_visible.store(visible, Ordering::SeqCst);
        self.set_window_visible(WindowKind::Metrics, visible);
    }

    /// Показываются ли счётчики.
    pub fn metrics_visible(&self) -> bool {
        self.metrics_visible.load(Ordering::SeqCst)
    }

    /// Показывает или прячет индикатор записи.
    pub fn set_indicator_visible(&self, visible: bool) {
        self.set_window_visible(WindowKind::Indicator, visible);
    }

    /// Переносит индикатор записи в другой угол экрана.
    pub fn place_indicator(&self, corner: Corner, monitor: u32) {
        if let Some(state) = shared().lock().ok().and_then(|state| state.clone()) {
            if let Ok(mut config) = state.config.lock() {
                config.indicator_corner = corner;
                config.monitor = monitor;
            }
        }
        let raw = self.windows[2].load(Ordering::SeqCst);
        if raw != 0 {
            let _ = apply_geometry(HWND(raw as *mut std::ffi::c_void), WindowKind::Indicator);
        }
    }

    /// Переставляет окна оверлея на другой монитор.
    ///
    /// Возвращает новое положение панели: его нужно сохранить в настройках,
    /// иначе после перезапуска панель снова оказалась бы на старом месте.
    pub fn set_monitor(&self, index: u32, corner: Corner) -> (i32, i32) {
        if let Some(state) = shared().lock().ok().and_then(|state| state.clone()) {
            if let Ok(mut config) = state.config.lock() {
                config.monitor = index;
                config.indicator_corner = corner;
            }
        }
        self.apply_all()
    }

    /// Пересчитывает геометрию всех окон. Возвращает положение панели.
    fn apply_all(&self) -> (i32, i32) {
        let mut panel = (0, 0);
        for (index, kind) in [
            WindowKind::Panel,
            WindowKind::Metrics,
            WindowKind::Indicator,
            WindowKind::Crosshair,
        ]
        .into_iter()
        .enumerate()
        {
            let raw = self.windows[index].load(Ordering::SeqCst);
            if raw == 0 {
                continue;
            }
            let position = apply_geometry(HWND(raw as *mut std::ffi::c_void), kind);
            if kind == WindowKind::Panel {
                panel = position;
            }
        }
        panel
    }

    /// Прячет или показывает окно по его виду.
    fn set_window_visible(&self, kind: WindowKind, visible: bool) {
        let index = match kind {
            WindowKind::Panel => 0,
            WindowKind::Metrics => 1,
            WindowKind::Indicator => 2,
            WindowKind::Crosshair => 3,
        };
        let raw = self.windows[index].load(Ordering::SeqCst);
        if raw == 0 {
            return;
        }
        let handle = HWND(raw as *mut std::ffi::c_void);
        // SAFETY: дескриптор жив.
        unsafe {
            let _ = ShowWindow(handle, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }

    /// Показан ли блок фильтров.
    pub fn filters_open(&self) -> bool {
        shared()
            .lock()
            .ok()
            .and_then(|state| state.clone())
            .and_then(|state| {
                state
                    .content
                    .lock()
                    .ok()
                    .map(|content| content.filters_open)
            })
            .unwrap_or(false)
    }

    /// Показывает или прячет блок фильтров.
    pub fn set_filters_open(&self, open: bool) {
        if let Some(state) = shared().lock().ok().and_then(|s| s.clone()) {
            if let Ok(mut content) = state.content.lock() {
                content.filters_open = open;
            }
        }

        // Меняется только панель: она растёт от блока фильтров.
        let raw = self.windows[0].load(Ordering::SeqCst);
        if raw != 0 {
            let _ = apply_geometry(HWND(raw as *mut std::ffi::c_void), WindowKind::Panel);
        }
    }

    /// Исключать ли оверлей из записи экрана.
    pub fn set_excluded_from_capture(&self, excluded: bool) {
        for handle in self.handles() {
            // SAFETY: дескриптор жив, флаг поддерживается начиная с
            // Windows 10 2004; на более старых вызов просто ничего не делает.
            unsafe {
                let flag = if excluded {
                    WDA_EXCLUDEFROMCAPTURE
                } else {
                    WDA_NONE
                };
                let _ =
                    windows::Win32::UI::WindowsAndMessaging::SetWindowDisplayAffinity(handle, flag);
            }
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        for handle in self.handles() {
            // SAFETY: дескриптор жив: окно создано в этом же процессе.
            unsafe {
                let _ = PostMessageW(Some(handle), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Цвет-ключ прозрачности. Такого цвета нет ни в тексте, ни в графике,
/// поэтому окна без фона остаются полностью прозрачными вокруг элементов.
const TRANSPARENT_KEY: COLORREF = COLORREF(0x00FF00FF);

/// Пересчитывает размер, положение и прозрачность окна по настройкам.
///
/// Возвращает новое положение: агенту оно нужно, чтобы запомнить, куда
/// пользователь перетащил панель.
fn apply_geometry(handle: HWND, kind: WindowKind) -> (i32, i32) {
    // Пока окно тащат мышью, геометрию не трогаем: иначе оно будет
    // возвращаться на прежнее место посреди перетаскивания.
    if let Ok(drag) = DRAG.lock() {
        if drag
            .as_ref()
            .map(|state| state.handle == handle.0 as usize)
            .unwrap_or(false)
        {
            let mut rect = RECT::default();
            // SAFETY: дескриптор настоящий.
            if unsafe { GetWindowRect(handle, &mut rect) }.is_ok() {
                return (rect.left, rect.top);
            }
        }
    }

    let Some(state) = shared().lock().ok().and_then(|state| state.clone()) else {
        return (0, 0);
    };
    let config = state
        .config
        .lock()
        .map(|config| config.clone())
        .unwrap_or_default();
    let content = state
        .content
        .lock()
        .map(|content| content.clone())
        .unwrap_or_default();

    let (width, height, x, y, alpha, show) = match kind {
        WindowKind::Panel => {
            let layout = panel_layout(&content, &config);
            let width = (PANEL_WIDTH as f32 * config.scale.clamp(0.5, 3.0)) as i32;
            let (x, y) = panel_position(&config, width, layout.height);
            (
                width,
                layout.height,
                x,
                y,
                config.opacity.clamp(0.1, 1.0),
                None,
            )
        }
        WindowKind::Metrics => {
            let (width, height) = metrics_size(&config, &content);
            let (x, y) = metrics_position(&config, width, height);
            (
                width,
                height,
                x,
                y,
                config.metrics_opacity.clamp(0.1, 1.0),
                Some(config.metrics),
            )
        }
        WindowKind::Indicator => {
            let (width, height) = indicator_size(config.scale);
            let (x, y) = indicator_position(config.indicator_corner, width, height, config.monitor);
            (
                width,
                height,
                x,
                y,
                config.opacity.clamp(0.1, 1.0),
                Some(config.indicator && content.recording.active),
            )
        }
        WindowKind::Crosshair => {
            let size = crosshair_window_size(&config);
            let (x, y) = crosshair_position(&config, size);
            (
                size,
                size,
                x,
                y,
                config.crosshair.opacity.clamp(0.1, 1.0),
                Some(config.crosshair.enabled),
            )
        }
    };

    // SAFETY: дескриптор окна настоящий; размеры и координаты вычислены.
    unsafe {
        let _ = SetWindowPos(
            handle,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE,
        );
        let alpha = (alpha * 255.0) as u8;
        // Цвет-ключ нужен только окнам с прозрачным фоном. Тёмный фон
        // рисуется обычной альфой: так окно не зависит от совпадения цвета.
        let keyed_window = match kind {
            WindowKind::Panel => false,
            WindowKind::Metrics => !config.metrics_background,
            WindowKind::Indicator | WindowKind::Crosshair => true,
        };
        if keyed_window {
            let _ = SetLayeredWindowAttributes(
                handle,
                TRANSPARENT_KEY,
                alpha,
                LWA_ALPHA | LWA_COLORKEY,
            );
        } else {
            let _ = SetLayeredWindowAttributes(handle, COLORREF(0), alpha, LWA_ALPHA);
        }
        if let Some(show) = show {
            let _ = ShowWindow(handle, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(handle), None, false);
    }

    (x, y)
}

/// Имя потока окна: по нему видно в диспетчере задач, что за окно.
fn kind_name(kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::Panel => "panel",
        WindowKind::Metrics => "metrics",
        WindowKind::Indicator => "indicator",
        WindowKind::Crosshair => "crosshair",
    }
}

/// Тело потока окна.
fn run(
    _state: Arc<Shared>,
    window: Arc<std::sync::atomic::AtomicU32>,
    visible: Arc<AtomicBool>,
    kind: WindowKind,
) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    // SAFETY: без аргументов, всегда возвращает дескриптор модуля.
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();

    // Фон не закрепляем за классом: у панели он тёмный, у показателей и
    // прицела — прозрачный. Каждое окно закрашивает себя само.
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: класс описывает обычное окно без ресурсов.
    unsafe {
        RegisterClassW(&class);
    }

    let (width, height, x, y, click_through) = match kind {
        WindowKind::Panel => (300, 260, 0, 0, false),
        WindowKind::Metrics => (300, 120, 0, 0, false),
        WindowKind::Indicator => (120, 26, 0, 0, true),
        WindowKind::Crosshair => (80, 80, 0, 0, true),
    };

    // Окно всегда поверх всего и никогда не забирает фокус: иначе оно
    // мешало бы игре, ради которой и сделано. `WS_EX_NOACTIVATE` нужен и для
    // панели: нажали кнопку — игра осталась в фокусе.
    //
    // У показателей нет WS_EX_TRANSPARENT: окно само пропускает щелчки
    // через WM_NCHITTEST, а с Alt их принимает, чтобы его можно было
    // перетащить. Индикатор и прицел полностью прозрачны для мыши.
    //
    // SAFETY: класс зарегистрирован выше, дескрипторы — нулевые.
    let ex_style = if click_through {
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE
    } else {
        WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE
    };
    let handle = unsafe {
        CreateWindowExW(
            ex_style,
            CLASS_NAME,
            w!(""),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    };

    let Ok(handle) = handle else {
        tracing::warn!("окно оверлея не создалось");
        return;
    };

    window.store(handle.0 as u32, Ordering::SeqCst);

    // Видом окна в общем состоянии помечаем, какое это окно: обработчик
    // рисует по этой пометке.
    remember_kind(handle, kind);
    tracing::info!(kind = kind_name(kind), "окно оверлея создано");

    let _ = apply_geometry(handle, kind);
    if kind == WindowKind::Panel && visible.load(Ordering::SeqCst) {
        // SAFETY: окно создано.
        unsafe {
            let _ = ShowWindow(handle, SW_SHOWNOACTIVATE);
        }
    }

    // SAFETY: окно только что создано.
    unsafe {
        let _ = SetTimer(Some(handle), 1, TIMER_MS, None);
    }

    // Цикл сообщений: без него окно не рисует и не реагирует.
    //
    // Сообщения читаются без ожидания, как в трее: блокирующее ожидание
    // здесь не нужно, а оверлей всё равно обновляется раз в полсекунды.
    //
    // Сообщение лежит в буфере с запасом: структура сообщения в библиотеке
    // Windows неполна, и без запаса система переписывает стек.
    let mut message = kv_core::messages::Message::default();
    loop {
        // SAFETY: указатель — на живую переменную с запасом.
        unsafe {
            while PeekMessageW(&mut message.inner, None, 0, 0, PM_REMOVE).as_bool() {
                if message.inner.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&message.inner);
                DispatchMessageW(&message.inner);
            }
        }

        // Пауза небольшая: она ограничивает расход процессора в фоне, а
        // оверлей всё равно обновляется раз в полсекунды.
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

/// Обработчик окна.
unsafe extern "system" fn window_proc(
    handle: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            paint(handle);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_OVERLAY_CONTENT => {
            // Только перерисовка: размер и положение не трогаем.
            // SAFETY: дескриптор настоящий.
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(handle), None, false);
            }
            LRESULT(0)
        }
        WM_OVERLAY_CONFIG => {
            let _ = apply_geometry(handle, kind_of(handle));
            LRESULT(0)
        }
        WM_TIMER => {
            // Некоторые игры переставляют свои окна выше чужих. Оверлей
            // возвращается наверх. Перерисовку сюда не добавляем: данные
            // приходят отдельным сообщением, иначе окно мигает.
            // SAFETY: дескриптор настоящий.
            unsafe {
                let _ = SetWindowPos(
                    handle,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                        | SWP_NOACTIVATE,
                );
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            // Щелчок приходит в координатах клиентской области.
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let kind = kind_of(handle);
            if kind == WindowKind::Panel {
                // Щелчок мимо кнопок — это захват панели: иначе её нельзя
                // было бы перетащить, ведь фокус окно не забирает.
                if !handle_click(handle, x, y) {
                    begin_drag(handle, kind);
                }
            } else if kind == WindowKind::Metrics && (alt_down() || metrics_header_at(handle)) {
                begin_drag(handle, kind);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            drag_move(handle);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            end_drag(handle);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            // Показатели обычно не принимают мышь. Заголовок — исключение:
            // за него окно тащат обычным образом. С Alt окно принимает мышь
            // целиком.
            if kind_of(handle) == WindowKind::Metrics && !alt_down() && !metrics_header_at(handle) {
                return LRESULT(HTTRANSPARENT as isize);
            }
            // SAFETY: параметры настоящие.
            unsafe { DefWindowProcW(handle, message, wparam, lparam) }
        }
        WM_MOUSEWHEEL => {
            // Колесо: прокрутка меняет значение под курсором.
            let x = (wparam.0 & 0xFFFF) as i16 as i32;
            let y = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let delta = if (wparam.0 >> 16) & 0x8000 != 0 {
                -1.0
            } else {
                1.0
            };
            handle_wheel(handle, x, y, delta);
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: окно настоящее, уничтожается один раз.
            unsafe {
                let _ = DestroyWindow(handle);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: выход из цикла сообщений этого окна.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: дескриптор и параметры настоящие.
            unsafe { DefWindowProcW(handle, message, wparam, lparam) }
        }
    }
}

/// Кнопки панели.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    /// Начать или остановить запись.
    Record,
    /// Приостановить запись или продолжить её.
    Pause,
    /// Сохранить момент.
    Moment,
    /// Открыть папку с записями.
    Folder,
    /// Показать показатели.
    Metrics,
    /// Показать или спрятать фильтры.
    Filters,
}

/// Раскладка панели: где находятся кнопки и ползунки.
///
/// Раскладка считается один раз и используется дважды: при рисовании и
/// при проверке, куда попал щелчок. Если бы они считались по-разному,
/// кнопка нажималась бы не там, где нарисована.
/// Карточка панели.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardKind {
    Recording,
    Moments,
    Filters,
}

struct Layout {
    /// Кнопки: что нажимаем и где.
    buttons: Vec<(Button, RECT)>,
    /// Кнопки фильтров.
    filters: Vec<RECT>,
    /// Ползунки: яркость, контраст, насыщенность, гамма, теплота.
    sliders: Vec<RECT>,
    /// Карточки: фон и заголовки.
    cards: Vec<(CardKind, RECT)>,
    /// Высота окна под эту раскладку.
    height: i32,
}

/// Считает раскладку панели.
fn panel_layout(content: &Content, config: &OverlayConfig) -> Layout {
    let scale = config.scale.clamp(0.5, 3.0);
    let width = (PANEL_WIDTH as f32 * scale) as i32;
    let pad = (10.0 * scale) as i32;
    let button_height = (24.0 * scale) as i32;
    let button_gap = (4.0 * scale) as i32;

    let mut buttons = Vec::new();
    let mut cards = Vec::new();
    let mut y = (34.0 * scale) as i32;

    // Карточка записи.
    if config.panel_recording {
        let card = RECT {
            left: pad / 2,
            top: y,
            right: width - pad / 2,
            bottom: y + (94.0 * scale) as i32,
        };
        cards.push((CardKind::Recording, card));
        let top = card.top + (62.0 * scale) as i32;
        let inner_left = pad;
        let inner_right = width - pad;
        let inner_width = inner_right - inner_left;
        let columns: Vec<Button> = if content.recording.active {
            vec![Button::Record, Button::Pause, Button::Folder]
        } else {
            vec![Button::Record, Button::Folder]
        };
        let count = columns.len() as i32;
        for (index, button) in columns.iter().enumerate() {
            let index = index as i32;
            buttons.push((
                *button,
                RECT {
                    left: inner_left + inner_width * index / count,
                    top,
                    right: inner_left + inner_width * (index + 1) / count - button_gap / 2,
                    bottom: top + button_height,
                },
            ));
        }
        y = card.bottom + (6.0 * scale) as i32;
    }

    // Карточка моментов.
    if config.panel_moments {
        let card = RECT {
            left: pad / 2,
            top: y,
            right: width - pad / 2,
            bottom: y + (76.0 * scale) as i32,
        };
        cards.push((CardKind::Moments, card));
        let top = card.top + (44.0 * scale) as i32;
        buttons.push((
            Button::Moment,
            RECT {
                left: pad,
                top,
                right: width - pad,
                bottom: top + button_height,
            },
        ));
        y = card.bottom + (6.0 * scale) as i32;
    }

    // Нижний ряд: показатели и фильтры.
    let footer_top = y;
    let half = (width - pad * 2) / 2;
    buttons.push((
        Button::Metrics,
        RECT {
            left: pad,
            top: footer_top,
            right: pad + half - button_gap / 2,
            bottom: footer_top + button_height,
        },
    ));
    buttons.push((
        Button::Filters,
        RECT {
            left: pad + half + button_gap / 2,
            top: footer_top,
            right: width - pad,
            bottom: footer_top + button_height,
        },
    ));
    y = footer_top + button_height + (6.0 * scale) as i32;

    // Блок фильтров: по требованию, потому что он занимает много места.
    let mut filters = Vec::new();
    let mut sliders = Vec::new();
    if content.filters_open {
        let filter_height = (20.0 * scale) as i32;
        let filter_top = y + (24.0 * scale) as i32;
        let columns = 3;
        let chip_width = (width - pad * 2) / columns;
        for index in 0..content.filters.len() {
            let column = (index % columns as usize) as i32;
            let row = (index / columns as usize) as i32;
            filters.push(RECT {
                left: pad + column * chip_width,
                top: filter_top + row * filter_height,
                right: pad + (column + 1) * chip_width - button_gap,
                bottom: filter_top + (row + 1) * filter_height - button_gap,
            });
        }
        let rows = content.filters.len().div_ceil(columns as usize) as i32;
        let slider_top = filter_top + rows * filter_height + (4.0 * scale) as i32;
        let slider_height = (18.0 * scale) as i32;
        for index in 0..5 {
            sliders.push(RECT {
                left: pad,
                top: slider_top + index * slider_height,
                right: width - pad,
                bottom: slider_top + (index + 1) * slider_height,
            });
        }
        let card = RECT {
            left: pad / 2,
            top: y,
            right: width - pad / 2,
            bottom: slider_top + 5 * slider_height + (8.0 * scale) as i32,
        };
        cards.push((CardKind::Filters, card));
        y = card.bottom + (6.0 * scale) as i32;
    }

    Layout {
        buttons,
        filters,
        sliders,
        cards,
        height: y + (4.0 * scale) as i32,
    }
}

/// Куда попал щелчок.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// Кнопка панели.
    Button(Button),
    /// Кнопка фильтра с таким номером.
    Filter(usize),
    /// Ползунок: левая половина уменьшает, правая увеличивает.
    Slider(usize, bool),
}

/// Проверяет, попал ли щелчок в элемент панели.
fn hit_test(point: (i32, i32), layout: &Layout) -> Option<Hit> {
    let (x, y) = point;
    for (button, rect) in layout.buttons.iter() {
        if inside(rect, x, y) {
            return Some(Hit::Button(*button));
        }
    }
    for (index, rect) in layout.filters.iter().enumerate() {
        if inside(rect, x, y) {
            return Some(Hit::Filter(index));
        }
    }
    for (index, rect) in layout.sliders.iter().enumerate() {
        if inside(rect, x, y) {
            let middle = (rect.left + rect.right) / 2;
            return Some(Hit::Slider(index, x >= middle));
        }
    }
    None
}

/// Внутри ли прямоугольника точка.
fn inside(rect: &RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

/// Что нажали в панели.
///
/// Возвращает `false`, если щелчок не попал ни в один элемент: тогда его
/// можно использовать для перетаскивания панели.
fn handle_click(handle: HWND, x: i32, y: i32) -> bool {
    let Some(state) = shared().lock().ok().and_then(|state| state.clone()) else {
        return false;
    };

    let content = state
        .content
        .lock()
        .map(|content| content.clone())
        .unwrap_or_default();
    if kind_of(handle) != WindowKind::Panel {
        return false;
    }

    let config = state
        .config
        .lock()
        .map(|config| config.clone())
        .unwrap_or_default();

    let layout = panel_layout(&content, &config);

    let Some(hit) = hit_test((x, y), &layout) else {
        return false;
    };

    match hit {
        Hit::Button(button) => match button {
            Button::Record => send(Action::ToggleRecording),
            Button::Pause => send(Action::TogglePause),
            Button::Moment => send(Action::SaveOverlayClip),
            Button::Folder => send(Action::OpenFolder),
            Button::Metrics => send(Action::ToggleMetrics),
            Button::Filters => send(Action::ToggleFilters),
        },
        Hit::Filter(index) => {
            if let Some((name, _)) = content.filters.get(index) {
                send(Action::Filter(name.clone()));
            }
        }
        Hit::Slider(index, increase) => {
            let (kind, step) = match index {
                0 => (AdjustKind::Brightness, 0.05),
                1 => (AdjustKind::Contrast, 0.05),
                2 => (AdjustKind::Saturation, 0.05),
                3 => (AdjustKind::Gamma, 0.03),
                _ => (AdjustKind::Temperature, 0.05),
            };
            send(Action::Adjust(kind, if increase { step } else { -step }));
        }
    }

    // Окно нужно перерисовать: подсветка нажатой кнопки.
    // SAFETY: дескриптор окна настоящий.
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(handle), None, false);
    }
    true
}

/// Начинает перетаскивание окна вручную.
///
/// `WM_NCLBUTTONDOWN` здесь не работает: окно не забирает фокус и не
/// имеет заголовка. Поэтому позиция двигается по сообщениям мыши, а
/// `SetCapture` не даёт потерять курсор за пределами окна.
fn begin_drag(handle: HWND, kind: WindowKind) {
    let mut rect = RECT::default();
    let mut cursor = POINT::default();
    // SAFETY: структуры свои, дескриптор настоящий.
    unsafe {
        if GetWindowRect(handle, &mut rect).is_err() || GetCursorPos(&mut cursor).is_err() {
            return;
        }
        let _ = SetCapture(handle);
    }
    if let Ok(mut drag) = DRAG.lock() {
        *drag = Some(DragState {
            handle: handle.0 as usize,
            offset: (cursor.x - rect.left, cursor.y - rect.top),
            kind,
            moved: false,
        });
    }
}

/// Двигает окно, пока кнопка мыши нажата.
fn drag_move(handle: HWND) {
    let Ok(mut drag) = DRAG.lock() else {
        return;
    };
    let Some(state) = drag.as_mut() else {
        return;
    };
    if state.handle != handle.0 as usize {
        return;
    }

    let mut cursor = POINT::default();
    // SAFETY: структура своя.
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return;
    }
    let x = cursor.x - state.offset.0;
    let y = cursor.y - state.offset.1;
    state.moved = true;
    // SAFETY: дескриптор настоящий; размер не меняется.
    unsafe {
        let _ = SetWindowPos(
            handle,
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Заканчивает перетаскивание и запоминает новое место.
fn end_drag(handle: HWND) {
    let state = DRAG.lock().ok().and_then(|mut drag| drag.take());
    let Some(state) = state else {
        return;
    };
    if state.handle != handle.0 as usize || !state.moved {
        return;
    }

    // SAFETY: захват был установлен этим же потоком.
    unsafe {
        let _ = ReleaseCapture();
    }

    let mut rect = RECT::default();
    // SAFETY: дескриптор окна настоящий.
    if unsafe { GetWindowRect(handle, &mut rect) }.is_err() {
        return;
    }
    match state.kind {
        WindowKind::Panel => {
            if let Ok(mut pending) = PANEL_DRAGGED.lock() {
                *pending = Some((rect.left, rect.top));
            }
            // Сразу переводим панель в ручной режим: иначе следующая
            // перерисовка успела бы вернуть её к краю до сохранения агентом.
            if let Some(shared) = shared().lock().ok().and_then(|state| state.clone()) {
                if let Ok(mut config) = shared.config.lock() {
                    config.panel_position = Some((rect.left, rect.top));
                    config.dock = OverlayDock::Manual;
                }
            }
        }
        WindowKind::Metrics => {
            if let Ok(mut pending) = METRICS_DRAGGED.lock() {
                *pending = Some((rect.left, rect.top));
            }
            if let Some(shared) = shared().lock().ok().and_then(|state| state.clone()) {
                if let Ok(mut config) = shared.config.lock() {
                    config.metrics_position = Some((rect.left, rect.top));
                    config.metrics_place = MetricsPlace::Manual;
                }
            }
        }
        _ => {}
    }
}

/// Колесо мыши над панелью.
fn handle_wheel(handle: HWND, x: i32, y: i32, delta: f32) {
    let Some(state) = shared().lock().ok().and_then(|state| state.clone()) else {
        return;
    };

    let content = state
        .content
        .lock()
        .map(|content| content.clone())
        .unwrap_or_default();
    if kind_of(handle) != WindowKind::Panel {
        return;
    }

    let config = state
        .config
        .lock()
        .map(|config| config.clone())
        .unwrap_or_default();

    let layout = panel_layout(&content, &config);

    let Some(Hit::Slider(index, _)) = hit_test((x, y), &layout) else {
        return;
    };

    let (kind, step) = match index {
        0 => (AdjustKind::Brightness, 0.05),
        1 => (AdjustKind::Contrast, 0.05),
        2 => (AdjustKind::Saturation, 0.05),
        3 => (AdjustKind::Gamma, 0.03),
        _ => (AdjustKind::Temperature, 0.05),
    };
    send(Action::Adjust(kind, delta * step));

    // SAFETY: дескриптор окна настоящий.
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(handle), None, false);
    }
}

/// Подпись кнопки.
fn button_label(button: Button, content: &Content) -> &'static str {
    match button {
        Button::Record => {
            if content.recording.active {
                "Стоп"
            } else {
                "Запись"
            }
        }
        Button::Pause => {
            if content.recording.paused {
                "Продолжить"
            } else {
                "Пауза"
            }
        }
        Button::Moment => "Момент",
        Button::Folder => "Папка",
        Button::Metrics => "Счётчики",
        Button::Filters => "Фильтры",
    }
}

/// Рисует содержимое оверлея.
fn paint(handle: HWND) {
    let Some(state) = shared().lock().ok().and_then(|s| s.clone()) else {
        return;
    };

    let content = state
        .content
        .lock()
        .map(|content| content.clone())
        .unwrap_or_default();

    let config = state
        .config
        .lock()
        .map(|config| config.clone())
        .unwrap_or_default();

    let mut paint = PAINTSTRUCT::default();
    // SAFETY: структура живая до конца рисования.
    let target = unsafe { BeginPaint(handle, &mut paint) };

    // Без контекста рисования текст рисовать нечем: окно могло закрыться
    // между сообщением и рисованием.
    if target.0.is_null() {
        tracing::warn!(?handle, "окно оверлея не получило контекст рисования");
        return;
    }
    tracing::debug!(?handle, "окно оверлея перерисовано");

    let scale = config.metrics_scale.clamp(0.5, 3.0);
    let kind = kind_of(handle);

    // Панель всегда с тёмным фоном; показатели без фона, индикатор и
    // прицел — прозрачные. Цвет-ключ вырезается системой.
    let keyed = match kind {
        WindowKind::Metrics => !config.metrics_background,
        WindowKind::Indicator | WindowKind::Crosshair => true,
        WindowKind::Panel => false,
    };
    let background_color = if keyed {
        TRANSPARENT_KEY
    } else {
        COLORREF(0x00161210)
    };
    let width = (PANEL_WIDTH as f32 * scale) as i32;
    let metrics_width = if config.metrics_layout == MetricsLayout::Row {
        METRICS_ROW_WIDTH
    } else {
        METRICS_WIDTH
    };
    let _ = width;
    let _ = metrics_width;

    let mut client = RECT::default();
    // SAFETY: структура своя, дескриптор окна настоящий.
    unsafe {
        let _ = GetClientRect(handle, &mut client);
    }
    let client_width = (client.right - client.left).max(1);
    let client_height = (client.bottom - client.top).max(1);

    // Рисуем кадр в памяти и переносим его целиком. Прямая отрисовка в
    // layered-окно на долю кадра показывала пустой фон — это и было мигание.
    // SAFETY: контексты создаются из живого окна и освобождаются ниже.
    let memory = unsafe { CreateCompatibleDC(Some(target)) };
    let bitmap = if memory.0.is_null() {
        HBITMAP::default()
    } else {
        unsafe { CreateCompatibleBitmap(target, client_width, client_height) }
    };
    let buffered = !memory.0.is_null() && !bitmap.0.is_null();
    let canvas = if buffered { memory } else { target };
    let previous_bitmap = if buffered {
        unsafe { SelectObject(canvas, HGDIOBJ(bitmap.0)) }
    } else {
        HGDIOBJ::default()
    };

    // SAFETY: цвет настоящий.
    let background = unsafe { CreateSolidBrush(background_color) };
    // SAFETY: кисть и прямоугольник настоящие.
    unsafe {
        let _ = FillRect(canvas, &client, background);
        let _ = DeleteObject(HGDIOBJ(background.0));
    }

    let panel_scale = config.scale.clamp(0.5, 3.0);
    // SAFETY: шрифт создаётся и удаляется тут же.
    let font = unsafe {
        CreateFontW(
            -(15 * panel_scale as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Consolas"),
        )
    };

    // Мелкий шрифт — для подписей, имени файла и подсказок.
    // SAFETY: шрифт создаётся и удаляется тут же.
    let small_font = unsafe {
        CreateFontW(
            -(11 * panel_scale as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Consolas"),
        )
    };

    // Жирный шрифт — для заголовков карточек.
    // SAFETY: шрифт создаётся и удаляется тут же.
    let bold_font = unsafe {
        CreateFontW(
            -(14 * panel_scale as i32),
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        )
    };

    // Прежний шрифт запоминается: выбранный объект удалять нельзя, его
    // сначала нужно вернуть на место. Иначе GDI отвечает аварийей, и
    // найти её потом невозможно.
    // SAFETY: шрифт настоящий, дескриптор контекста живой.
    let previous = unsafe { SelectObject(canvas, HGDIOBJ(font.0)) };

    // SAFETY: шрифт выбран, дескриптор контекста живой.
    unsafe {
        SetBkMode(canvas, TRANSPARENT);
        SetTextAlign(canvas, TA_LEFT | TA_TOP);
    }

    match kind {
        WindowKind::Metrics => {
            paint_metrics(canvas, &content, &config, font, small_font, bold_font)
        }
        WindowKind::Indicator => paint_indicator(canvas, &content, panel_scale),
        WindowKind::Panel => paint_panel(canvas, &content, &config, font, small_font, bold_font),
        WindowKind::Crosshair => paint_crosshair(canvas, &config, panel_scale),
    }

    // SAFETY: прежний шрифт возвращается на место, и только потом удаляется
    // тот, что был выбран для рисования. Готовый кадр переносится в окно
    // одной операцией.
    unsafe {
        let _ = SelectObject(canvas, previous);
        let _ = DeleteObject(HGDIOBJ(font.0));
        for handle in [small_font, bold_font] {
            if !handle.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(handle.0));
            }
        }
        if buffered {
            let _ = BitBlt(
                target,
                0,
                0,
                client_width,
                client_height,
                Some(memory),
                0,
                0,
                SRCCOPY,
            );
            let _ = SelectObject(memory, previous_bitmap);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(memory);
        } else if !memory.0.is_null() {
            let _ = DeleteDC(memory);
        }
        let _ = EndPaint(handle, &paint);
    }
}

/// Рисует индикатор записи: зелёная точка и время.
///
/// Окно маленькое и висит в углу: оно должно читаться краем глаза и не
/// мешать игре. В запись экранa оно не попадает — этому занимается
/// `SetWindowDisplayAffinity`.
fn paint_indicator(target: windows::Win32::Graphics::Gdi::HDC, content: &Content, scale: f32) {
    // Точка горит, пока идёт запись, и становится оранжевой на паузе.
    // Когда записи нет, окно прячется, но на всякий случай рисуем серую
    // точку.
    let paused = content.recording.active && content.recording.paused;
    let color = if paused {
        COLORREF(0x0020A0E0)
    } else if content.recording.active {
        COLORREF(0x00C8E020)
    } else {
        COLORREF(0x00606060)
    };

    let radius = (7.0 * scale) as i32;
    let center_y = 13 * scale as i32;
    let dot = RECT {
        left: 10,
        top: center_y - radius,
        right: 10 + radius * 2,
        bottom: center_y + radius,
    };

    // SAFETY: цвет настоящий.
    let brush = unsafe { CreateSolidBrush(color) };
    // SAFETY: кисть и прямоугольник настоящие.
    unsafe {
        // Точка рисуется заливкой: кисть должна быть выбрана в контекст.
        let previous = SelectObject(target, HGDIOBJ(brush.0));
        let _ = Ellipse(target, dot.left, dot.top, dot.right, dot.bottom);
        let _ = SelectObject(target, previous);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = SetTextColor(
            target,
            if paused {
                COLORREF(0x0020A0E0)
            } else if content.recording.active {
                COLORREF(0x00C8E020)
            } else {
                COLORREF(0x00909090)
            },
        );
    }

    let text = if paused {
        format!("пауза · {}", format_duration(content.recording.elapsed))
    } else if content.recording.active {
        format_duration(content.recording.elapsed)
    } else {
        "нет записи".to_string()
    };

    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rect = RECT {
        left: 10 + radius * 2 + 6,
        top: 0,
        right: 400,
        bottom: 26 * scale as i32,
    };
    // SAFETY: прямоугольник и строка живые.
    unsafe {
        let _ = DrawTextW(
            target,
            &mut wide,
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

/// Цвета оверлея: те же, что в окне настроек.
const COLOR_CARD: COLORREF = COLORREF(0x001F1C19);
/// Приподнятая поверхность: второстепенные кнопки и дорожки ползунков.
const COLOR_BUTTON: COLORREF = COLORREF(0x0036302C);
const COLOR_TRACK: COLORREF = COLORREF(0x00110F0D);
const COLOR_GREEN: COLORREF = COLORREF(0x0000B976);
const COLOR_RED: COLORREF = COLORREF(0x004C57E0);
const COLOR_AMBER: COLORREF = COLORREF(0x0020A0E0);
const COLOR_TEXT: COLORREF = COLORREF(0x00EAE8E6);
const COLOR_MUTED: COLORREF = COLORREF(0x009B918B);
const COLOR_DARK_TEXT: COLORREF = COLORREF(0x00101010);

fn fill_rect(hdc: windows::Win32::Graphics::Gdi::HDC, area: &RECT, color: COLORREF) {
    // SAFETY: кисть и прямоугольник живут до конца заливки.
    unsafe {
        let brush = CreateSolidBrush(color);
        let _ = FillRect(hdc, area, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn fill_circle(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    radius: i32,
    color: COLORREF,
) {
    // SAFETY: кисть живёт до конца рисования.
    unsafe {
        let brush = CreateSolidBrush(color);
        let previous = SelectObject(hdc, HGDIOBJ(brush.0));
        let _ = Ellipse(hdc, cx - radius, cy - radius, cx + radius, cy + radius);
        let _ = SelectObject(hdc, previous);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn text_in(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    value: &str,
    mut area: RECT,
    flags: DRAW_TEXT_FORMAT,
    color: COLORREF,
    font: HFONT,
) {
    // SAFETY: шрифт создан здесь, дескриптор контекста живой.
    unsafe {
        let previous = SelectObject(hdc, HGDIOBJ(font.0));
        SetTextColor(hdc, color);
        let mut wide: Vec<u16> = value.encode_utf16().collect();
        let _ = DrawTextW(hdc, &mut wide, &mut area, flags);
        let _ = SelectObject(hdc, previous);
    }
}

/// Текст с чёрной тенью: без подложки цифры должны читаться на любом фоне.
fn text_shadowed(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    value: &str,
    area: RECT,
    flags: DRAW_TEXT_FORMAT,
    color: COLORREF,
    font: HFONT,
) {
    let shadow = RECT {
        left: area.left + 1,
        top: area.top + 1,
        right: area.right + 1,
        bottom: area.bottom + 1,
    };
    text_in(hdc, value, shadow, flags, COLORREF(0), font);
    text_in(hdc, value, area, flags, color, font);
}

fn draw_button(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    area: &RECT,
    label: &str,
    fill: COLORREF,
    text_color: COLORREF,
    font: HFONT,
) {
    fill_rect(hdc, area, fill);
    text_in(
        hdc,
        label,
        *area,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        text_color,
        font,
    );
}

fn draw_card(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    area: &RECT,
    title: &str,
    accent: COLORREF,
    scale: f32,
    bold_font: HFONT,
) {
    fill_rect(hdc, area, COLOR_CARD);
    let accent_width = (3.0 * scale).max(2.0) as i32;
    let bar = RECT {
        left: area.left,
        top: area.top,
        right: area.left + accent_width,
        bottom: area.bottom,
    };
    fill_rect(hdc, &bar, accent);
    let title_area = RECT {
        left: area.left + (12.0 * scale) as i32,
        top: area.top + (6.0 * scale) as i32,
        right: area.right - (8.0 * scale) as i32,
        bottom: area.top + (26.0 * scale) as i32,
    };
    text_in(
        hdc,
        title,
        title_area,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        accent,
        bold_font,
    );
}

/// Рисует режим показателей.
fn paint_metrics(
    target: windows::Win32::Graphics::Gdi::HDC,
    content: &Content,
    config: &OverlayConfig,
    font: HFONT,
    small_font: HFONT,
    bold_font: HFONT,
) {
    let scale = config.metrics_scale.clamp(0.5, 3.0);
    let (width, _) = metrics_size(config, content);
    let columns: usize = if config.metrics_layout == MetricsLayout::Row {
        2
    } else {
        1
    };
    let gutter = (16.0 * scale) as i32;
    let col_width =
        ((width - (16.0 * scale) as i32 - gutter * (columns as i32 - 1)) / columns as i32).max(1);
    let shadowed = !config.metrics_background;
    let mut y = (8.0 * scale) as i32;

    if !config.metrics_title.trim().is_empty() {
        let title_area = RECT {
            left: (10.0 * scale) as i32,
            top: y,
            right: width - (10.0 * scale) as i32,
            bottom: y + (20.0 * scale) as i32,
        };
        if shadowed {
            text_shadowed(
                target,
                &config.metrics_title,
                title_area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                COLOR_GREEN,
                bold_font,
            );
        } else {
            text_in(
                target,
                &config.metrics_title,
                title_area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                COLOR_GREEN,
                bold_font,
            );
        }
        y += (22.0 * scale) as i32;
    }

    let row_height = (19.0 * scale) as i32;
    for (index, line) in content.metrics.iter().enumerate() {
        let column = (index % columns) as i32;
        let row = (index / columns) as i32;
        let left = (8.0 * scale) as i32 + column * (col_width + gutter);
        let top = y + row * row_height;
        let label_area = RECT {
            left,
            top,
            right: left + col_width - (8.0 * scale) as i32,
            bottom: top + row_height,
        };
        let value_area = RECT {
            left: left + (70.0 * scale) as i32,
            top,
            right: left + col_width - (8.0 * scale) as i32,
            bottom: top + row_height,
        };
        if shadowed {
            text_shadowed(
                target,
                &line.label,
                label_area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                COLOR_MUTED,
                small_font,
            );
            text_shadowed(
                target,
                &line.value,
                value_area,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                COLOR_TEXT,
                font,
            );
        } else {
            text_in(
                target,
                &line.label,
                label_area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                COLOR_MUTED,
                small_font,
            );
            text_in(
                target,
                &line.value,
                value_area,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                COLOR_TEXT,
                font,
            );
        }
    }
}

/// Рисует панель управления записью.
fn paint_panel(
    target: windows::Win32::Graphics::Gdi::HDC,
    content: &Content,
    config: &OverlayConfig,
    _font: HFONT,
    small_font: HFONT,
    bold_font: HFONT,
) {
    let scale = config.scale.clamp(0.5, 3.0);
    let width = (PANEL_WIDTH as f32 * scale) as i32;
    let pad = (10.0 * scale) as i32;

    // Шапка: имя программы и состояние.
    let brand = RECT {
        left: pad,
        top: (4.0 * scale) as i32,
        right: width / 2,
        bottom: (28.0 * scale) as i32,
    };
    text_in(
        target,
        "KVANT",
        brand,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        COLOR_GREEN,
        bold_font,
    );

    let (status, status_color) = if content.recording.active {
        if content.recording.paused {
            (
                format!("пауза · {}", format_duration(content.recording.elapsed)),
                COLOR_AMBER,
            )
        } else {
            (
                format!("запись · {}", format_duration(content.recording.elapsed)),
                COLOR_RED,
            )
        }
    } else if content.recording.replay {
        ("моменты включены".to_string(), COLOR_GREEN)
    } else {
        ("готов".to_string(), COLOR_MUTED)
    };
    let status_dot_x = width - pad - (70.0 * scale) as i32;
    fill_circle(
        target,
        status_dot_x,
        (16.0 * scale) as i32,
        (3.0 * scale).max(2.0) as i32,
        status_color,
    );
    let status_area = RECT {
        left: status_dot_x + (8.0 * scale) as i32,
        top: (6.0 * scale) as i32,
        right: width - pad,
        bottom: (26.0 * scale) as i32,
    };
    text_in(
        target,
        &status,
        status_area,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        status_color,
        small_font,
    );

    let layout = panel_layout(content, config);

    // Карточки и их содержимое.
    for (kind, area) in layout.cards.iter() {
        let accent = match kind {
            CardKind::Recording => {
                if content.recording.paused {
                    COLOR_AMBER
                } else if content.recording.active {
                    COLOR_RED
                } else {
                    COLOR_GREEN
                }
            }
            CardKind::Moments => {
                if content.recording.replay {
                    COLOR_GREEN
                } else {
                    COLOR_MUTED
                }
            }
            CardKind::Filters => COLOR_GREEN,
        };
        let title = match kind {
            CardKind::Recording => "Запись",
            CardKind::Moments => "Моменты",
            CardKind::Filters => "Фильтры",
        };
        draw_card(target, area, title, accent, scale, bold_font);

        let inner_left = area.left + (12.0 * scale) as i32;
        let inner_right = area.right - (10.0 * scale) as i32;
        match kind {
            CardKind::Recording => {
                let (line, color) = if content.recording.active {
                    if content.recording.paused {
                        ("на паузе".to_string(), COLOR_AMBER)
                    } else {
                        (
                            format!("идёт · {}", format_duration(content.recording.elapsed)),
                            COLOR_RED,
                        )
                    }
                } else {
                    ("не идёт".to_string(), COLOR_MUTED)
                };
                fill_circle(
                    target,
                    inner_left + (4.0 * scale) as i32,
                    area.top + (34.0 * scale) as i32,
                    (2.5 * scale).max(1.5) as i32,
                    color,
                );
                let line_area = RECT {
                    left: inner_left + (12.0 * scale) as i32,
                    top: area.top + (27.0 * scale) as i32,
                    right: inner_right,
                    bottom: area.top + (42.0 * scale) as i32,
                };
                text_in(
                    target,
                    &line,
                    line_area,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                    color,
                    small_font,
                );
                let file = if content.recording.file.is_empty() {
                    "файл ещё не создан".to_string()
                } else {
                    content.recording.file.clone()
                };
                let file_area = RECT {
                    left: inner_left,
                    top: area.top + (44.0 * scale) as i32,
                    right: inner_right,
                    bottom: area.top + (58.0 * scale) as i32,
                };
                text_in(
                    target,
                    &file,
                    file_area,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                    COLOR_MUTED,
                    small_font,
                );
            }
            CardKind::Moments => {
                let text = if content.recording.replay {
                    "Буфер включён"
                } else {
                    "Буфер выключен"
                };
                let area_text = RECT {
                    left: inner_left,
                    top: area.top + (27.0 * scale) as i32,
                    right: inner_right,
                    bottom: area.top + (42.0 * scale) as i32,
                };
                text_in(
                    target,
                    text,
                    area_text,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                    if content.recording.replay {
                        COLOR_GREEN
                    } else {
                        COLOR_MUTED
                    },
                    small_font,
                );
            }
            CardKind::Filters => {}
        }
    }

    // Кнопки.
    for (button, area) in layout.buttons.iter() {
        let (fill, text_color) = match button {
            Button::Record if content.recording.active => (COLOR_RED, COLOR_TEXT),
            Button::Record => (COLOR_GREEN, COLOR_DARK_TEXT),
            Button::Pause if content.recording.paused => (COLOR_AMBER, COLOR_DARK_TEXT),
            Button::Pause => (COLOR_BUTTON, COLOR_TEXT),
            Button::Moment if content.recording.replay => (COLOR_GREEN, COLOR_DARK_TEXT),
            Button::Metrics if config.metrics => (COLOR_GREEN, COLOR_DARK_TEXT),
            Button::Filters if content.filters_open => (COLOR_GREEN, COLOR_DARK_TEXT),
            _ => (COLOR_BUTTON, COLOR_TEXT),
        };
        draw_button(
            target,
            area,
            button_label(*button, content),
            fill,
            text_color,
            small_font,
        );
    }

    // Блок фильтров и ползунки — если он открыт.
    if content.filters_open {
        for (index, area) in layout.filters.iter().enumerate() {
            let Some((name, title)) = content.filters.get(index) else {
                continue;
            };
            let selected = *name == content.filter;
            let fill = if selected { COLOR_GREEN } else { COLOR_BUTTON };
            let text_color = if selected {
                COLOR_DARK_TEXT
            } else {
                COLOR_TEXT
            };
            let short = SHORT_FILTERS.get(index).copied().unwrap_or(title.as_str());
            draw_button(target, area, short, fill, text_color, small_font);
        }

        let names = ["Яркость", "Контраст", "Насыщенность", "Гамма", "Теплота"];
        let values = [
            content.adjust.0,
            content.adjust.1,
            content.adjust.2,
            content.adjust.3,
            content.adjust.4,
        ];
        let ranges = [
            (-1.0f32, 1.0f32),
            (0.0, 3.0),
            (0.0, 3.0),
            (0.5, 2.5),
            (-1.0, 1.0),
        ];

        for (index, area) in layout.sliders.iter().enumerate() {
            let area = *area;
            let Some(name) = names.get(index) else {
                continue;
            };
            let Some(value) = values.get(index) else {
                continue;
            };
            let Some((min, max)) = ranges.get(index) else {
                continue;
            };

            let label = RECT {
                left: area.left,
                top: area.top,
                right: area.left + (86.0 * scale) as i32,
                bottom: area.bottom,
            };
            text_in(
                target,
                name,
                label,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                COLOR_MUTED,
                small_font,
            );

            let (min, max) = (*min, *max);
            let share = ((value - min) / (max - min)).clamp(0.0, 1.0);
            let bar_left = area.left + (90.0 * scale) as i32;
            let value_width = (46.0 * scale) as i32;
            let bar_right = area.right - value_width;
            let track_height = ((5.0 * scale) as i32).max(2);
            let middle = (area.top + area.bottom) / 2;
            let track = RECT {
                left: bar_left,
                top: middle - track_height / 2,
                right: bar_right,
                bottom: middle + (track_height + 1) / 2,
            };
            fill_rect(target, &track, COLOR_TRACK);
            let filled = RECT {
                right: bar_left + ((bar_right - bar_left) as f32 * share) as i32,
                ..track
            };
            fill_rect(target, &filled, COLOR_GREEN);

            let value_area = RECT {
                left: bar_right + (4.0 * scale) as i32,
                top: area.top,
                right: area.right,
                bottom: area.bottom,
            };
            text_in(
                target,
                &format!("{value:.2}"),
                value_area,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                COLOR_TEXT,
                small_font,
            );
        }
    }
}

/// Рисует прицел по центру окна.
fn paint_crosshair(
    target: windows::Win32::Graphics::Gdi::HDC,
    config: &OverlayConfig,
    _scale: f32,
) {
    let size = crosshair_window_size(config);
    let cx = size / 2;
    let cy = size / 2;
    let cross = &config.crosshair;
    let thickness = cross.thickness.max(1) as i32;
    let gap = cross.gap as i32;
    let reach = cross.size.max(2) as i32;
    let color = parse_color(&cross.color);

    let draw_cross = |color: COLORREF, width: i32| {
        let half = (width / 2).max(1);
        let rects = [
            RECT {
                left: cx - gap - reach,
                top: cy - half,
                right: cx - gap,
                bottom: cy + half,
            },
            RECT {
                left: cx + gap,
                top: cy - half,
                right: cx + gap + reach,
                bottom: cy + half,
            },
            RECT {
                left: cx - half,
                top: cy - gap - reach,
                right: cx + half,
                bottom: cy - gap,
            },
            RECT {
                left: cx - half,
                top: cy + gap,
                right: cx + half,
                bottom: cy + gap + reach,
            },
        ];
        for rect in rects {
            fill_rect(target, &rect, color);
        }
    };

    let draw_circle = |color: COLORREF, width: i32| {
        // SAFETY: перо и кисть живут до конца рисования.
        unsafe {
            let pen = CreatePen(PS_SOLID, width, color);
            let previous_pen = SelectObject(target, HGDIOBJ(pen.0));
            let previous_brush = SelectObject(target, GetStockObject(NULL_BRUSH));
            let _ = Ellipse(target, cx - reach, cy - reach, cx + reach, cy + reach);
            let _ = SelectObject(target, previous_brush);
            let _ = SelectObject(target, previous_pen);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    };

    let outline = cross.outline;
    match cross.style {
        CrosshairStyle::Cross => {
            if outline {
                draw_cross(COLORREF(0x00000000), thickness + 2);
            }
            draw_cross(color, thickness);
        }
        CrosshairStyle::Dot => {
            let radius = (thickness * 2).max(2) as i32;
            if outline {
                fill_circle(target, cx, cy, radius + 1, COLORREF(0x00000000));
            }
            fill_circle(target, cx, cy, radius, color);
        }
        CrosshairStyle::Circle => {
            if outline {
                draw_circle(COLORREF(0x00000000), thickness + 2);
            }
            draw_circle(color, thickness);
            fill_circle(target, cx, cy, (thickness / 2).max(1) as i32, color);
        }
        CrosshairStyle::CrossDot => {
            if outline {
                draw_cross(COLORREF(0x00000000), thickness + 2);
            }
            draw_cross(color, thickness);
            let radius = thickness.max(2) as i32;
            if outline {
                fill_circle(target, cx, cy, radius + 1, COLORREF(0x00000000));
            }
            fill_circle(target, cx, cy, radius, color);
        }
    }
}

/// Время в виде «часы:минуты:секунды».
fn format_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    format!("{hours:02}:{minutes:02}:{secs:02}")
}

/// Действующие настройки оверлея.
///
/// Читаются из общего состояния окна: настройки нужны и рисующему потоку,
/// и потоку показателей, а живут они в одном месте.
pub fn config() -> Option<OverlayConfig> {
    shared()
        .lock()
        .ok()
        .and_then(|state| state.clone())
        .and_then(|state| state.config.lock().ok().map(|config| config.clone()))
}

/// Мониторы системы для окна настроек.
///
/// Нумерация та же, что у записи экрана: пользователь выбирает монитор
/// один раз для обеих задач, и номера не должны расходиться.
pub fn monitors() -> Vec<kv_core::ipc::MonitorInfo> {
    let Ok(monitors) = kv_capture::monitor::enumerate() else {
        return Vec::new();
    };

    monitors
        .into_iter()
        .map(|monitor| kv_core::ipc::MonitorInfo {
            index: monitor.index as u32,
            name: monitor
                .friendly_name
                .clone()
                .unwrap_or_else(|| monitor.device_name.clone()),
            width: monitor.width as i32,
            height: monitor.height as i32,
            primary: monitor.is_primary,
        })
        .collect()
}

/// Обновляет настройки оверлея на лету.
pub fn set_config(config: OverlayConfig) {
    if let Some(state) = shared().lock().ok().and_then(|state| state.clone()) {
        if let Ok(mut current) = state.config.lock() {
            *current = config;
        }
    }

    let handles: Vec<usize> = WINDOW_KINDS
        .lock()
        .map(|kinds| kinds.iter().map(|(raw, _)| *raw).collect())
        .unwrap_or_default();
    for raw in handles {
        let handle = HWND(raw as *mut std::ffi::c_void);
        // SAFETY: дескриптор жив, пока поток окна не закрыл его.
        unsafe {
            let _ = PostMessageW(Some(handle), WM_OVERLAY_CONFIG, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_config() -> OverlayConfig {
        OverlayConfig {
            panel_recording: true,
            panel_moments: true,
            ..OverlayConfig::default()
        }
    }

    fn content_with_filters() -> Content {
        Content {
            filters: kv_core::config::FILTERS
                .iter()
                .map(|(name, title)| ((*name).to_string(), (*title).to_string()))
                .collect(),
            ..Content::default()
        }
    }

    #[test]
    fn в_панели_есть_все_кнопки() {
        let layout = panel_layout(&Content::default(), &panel_config());
        let buttons: Vec<Button> = layout.buttons.iter().map(|(button, _)| *button).collect();
        assert!(buttons.contains(&Button::Record));
        assert!(buttons.contains(&Button::Moment));
        assert!(buttons.contains(&Button::Folder));
        assert!(buttons.contains(&Button::Metrics));
        assert!(buttons.contains(&Button::Filters));
    }

    #[test]
    fn щелчок_попадает_в_кнопку() {
        let content = content_with_filters();
        let layout = panel_layout(&content, &panel_config());
        let (_, area) = layout
            .buttons
            .iter()
            .find(|(button, _)| *button == Button::Record)
            .expect("кнопка записи есть");

        let point = ((area.left + area.right) / 2, (area.top + area.bottom) / 2);
        assert_eq!(hit_test(point, &layout), Some(Hit::Button(Button::Record)));
    }

    #[test]
    fn щелчок_мимо_кнопок_ничего_не_делает() {
        let layout = panel_layout(&Content::default(), &panel_config());
        assert_eq!(hit_test((5, 5), &layout), None);
    }

    #[test]
    fn блок_фильтров_появляется_только_по_требованию() {
        let mut content = content_with_filters();
        let closed = panel_layout(&content, &panel_config());
        assert!(closed.filters.is_empty());

        content.filters_open = true;
        let open = panel_layout(&content, &panel_config());
        assert_eq!(open.filters.len(), content.filters.len());
        assert!(open.height > closed.height, "панель должна вырасти");
    }

    #[test]
    fn кнопка_записи_меняет_надпись() {
        let mut content = Content::default();
        assert_eq!(button_label(Button::Record, &content), "Запись");
        content.recording.active = true;
        assert_eq!(button_label(Button::Record, &content), "Стоп");
    }

    #[test]
    fn пауза_появляется_только_во_время_записи() {
        let idle = panel_layout(&Content::default(), &panel_config());
        assert!(
            !idle
                .buttons
                .iter()
                .any(|(button, _)| *button == Button::Pause),
            "без записи пауза не нужна"
        );

        let mut content = Content::default();
        content.recording.active = true;
        let live = panel_layout(&content, &panel_config());
        assert!(live
            .buttons
            .iter()
            .any(|(button, _)| *button == Button::Pause));

        // Кнопки первого ряда не должны наезжать друг на друга.
        for layout in [&idle, &live] {
            let top = layout
                .buttons
                .iter()
                .map(|(_, area)| area.top)
                .min()
                .unwrap_or(0);
            let mut row: Vec<RECT> = layout
                .buttons
                .iter()
                .filter(|(_, area)| area.top == top)
                .map(|(_, area)| *area)
                .collect();
            row.sort_by_key(|area| area.left);
            for pair in row.windows(2) {
                assert!(pair[0].right <= pair[1].left, "кнопки перекрываются");
            }
        }
    }

    #[test]
    fn кнопка_паузы_меняет_надпись() {
        let mut content = Content::default();
        content.recording.active = true;
        assert_eq!(button_label(Button::Pause, &content), "Пауза");
        content.recording.paused = true;
        assert_eq!(button_label(Button::Pause, &content), "Продолжить");
    }

    #[test]
    fn время_пишется_понятно() {
        assert_eq!(format_duration(0), "00:00:00");
        assert_eq!(format_duration(65), "00:01:05");
        assert_eq!(format_duration(3661), "01:01:01");
    }
}
