//! Один экземпляр окна настроек.
//!
//! ## Зачем это нужно
//!
//! Нажатие на значок в трее открывает окно настроек. Если окно уже
//! открыто, открывать второе нельзя: пользователь получит две копии
//! одного окна и не поймёт, в какой вносить настройки.
//!
//! ## Как это устроено
//!
//! У окна есть имя (mutex): кто первый его занял — тот и главный. Второй
//! экземпляр находит служебное окно первого через зарегистрированный
//! класс и говорит ему: «покажись». После этого второй закрывается.
//!
//! Служебное окно нужно для двух вещей: по нему находят главный экземпляр
//! и через него приходит сигнал «покажись».

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GetMessageW, PostMessageW,
    RegisterClassW, TranslateMessage, MSG, WM_APP, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_POPUP,
};

/// Класс служебного окна: по нему находят главный экземпляр.
const CLASS_NAME: PCWSTR = w!("KvantSettingsServiceWindow");

/// Сообщение «покажи окно».
const SHOW_MESSAGE: u32 = WM_APP + 1;

/// Сообщение «покажи панель оверлея».
///
/// Отдельное сообщение, а не ещё один аргумент: служебное окно живёт в
/// другом процессе, и передать ему флаг можно только числом.
const SHOW_OVERLAY_MESSAGE: u32 = WM_APP + 2;

/// Что просит показать второй экземпляр.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Окно настроек.
    ShowMain,
    /// Панель поверх игры.
    ShowOverlay,
}

/// Куда отправлять сигнал «покажи окно».
static SHOW: Mutex<Option<Sender<Signal>>> = Mutex::new(None);

/// Главный экземпляр окна.
///
/// Служебное окно живёт в отдельном потоке: сообщения Windows читаются
/// только в своём потоке.
pub struct SingleInstance {
    /// Канал с сигналами «покажи окно».
    show: Receiver<Signal>,
    /// Поток служебного окна.
    #[allow(dead_code)]
    thread: std::thread::JoinHandle<()>,
}

impl SingleInstance {
    /// Пытается стать единственным экземпляром окна.
    ///
    /// `want_overlay` — второй экземпляр запущен ради панели поверх игры,
    /// и главному нужно показать именно её.
    ///
    /// `Ok` — это окно единственное, и оно должно работать.
    /// `Err` — окно уже было открыто: прежнему отправлено сообщение
    /// показаться, а этому процессу пора завершиться.
    pub fn claim(want_overlay: bool) -> Result<Self, ()> {
        // Признак главного экземпляра — служебное окно: если оно уже есть,
        // окно настроек уже открыто, и его нужно просто вывести вперёд.
        //
        // Признаком служит именно окно, а не mutex: окно ищется по классу
        // и заодно служит точкой, куда приходит сигнал «покажись».
        // SAFETY: имя класса настоящее.
        if let Ok(existing) = unsafe { FindWindowW(CLASS_NAME, None) } {
            let message = if want_overlay {
                SHOW_OVERLAY_MESSAGE
            } else {
                SHOW_MESSAGE
            };
            // SAFETY: дескриптор окна настоящий.
            unsafe {
                let _ = PostMessageW(Some(existing), message, WPARAM(0), LPARAM(0));
            }
            return Err(());
        }

        let (sender, receiver) = channel();
        *SHOW.lock().expect("канал показа не заблокирован") = Some(sender);

        let thread = std::thread::Builder::new()
            .name("kv-ui-service".to_string())
            .spawn(service_loop)
            .map_err(|_| ())?;

        Ok(Self {
            show: receiver,
            thread,
        })
    }

    /// Ждёт сигнала «покажи окно».
    ///
    /// Возвращает `None`, если служебный поток завершился.
    pub async fn wait(&mut self) -> Option<Signal> {
        let receiver = std::mem::replace(&mut self.show, channel().1);

        // Ожидание блокирующее, поэтому оно выполняется в отдельном
        // потоке: иначе приложение перестаёт отвечать, пока ждёт.
        match tokio::task::spawn_blocking(move || receiver.recv().ok()).await {
            Ok(signal) => signal,
            Err(_) => None,
        }
    }
}

/// Запись в журнал: окно настроек работает без консоли, а разобраться
/// в поломке нужно.
fn note(text: &str) {
    let path = std::env::temp_dir().join("kvant-ui.log");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = writeln!(file, "{text}");
    }
}

/// Служебный поток: читает сообщения и ждёт сигнала показать окно.
fn service_loop() {
    note("служебный поток начал работу");
    // SAFETY: без аргументов, всегда возвращает дескриптор модуля.
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();

    let class = WNDCLASSW {
        lpfnWndProc: Some(service_proc),
        hInstance: windows::Win32::Foundation::HINSTANCE(instance.0),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: класс описывает служебное окно без ресурсов.
    unsafe {
        RegisterClassW(&class);
    }

    // Служебное окно не показывается: оно только для сообщений.
    //
    // Оно обычное, а не «только для сообщений»: такие окна находят не
    // все способы, а нам нужно находить это — по нему второй экземпляр
    // понимает, что окно уже открыто.
    // SAFETY: класс зарегистрирован выше.
    let created = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS_NAME,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(windows::Win32::Foundation::HINSTANCE(instance.0)),
            None,
        )
    };

    note(&format!("служебное окно: {:?}", created.as_ref().map(|h| h.0)));
    if let Err(problem) = created {
        // Окно не создалось: второй экземпляр решит, что его нет, и откроет
        // ещё одно окно. Лучше честно сказать, что не вышло.
        let path = std::env::temp_dir().join("kvant-ui.log");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = writeln!(file, "служебное окно не создалось: {problem}");
        }
        return;
    }

    let mut message = MSG::default();
    loop {
        // SAFETY: сообщение читается в живую переменную.
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        // SAFETY: сообщение разобрано системой.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Обработчик служебного окна.
unsafe extern "system" fn service_proc(
    handle: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == SHOW_MESSAGE || message == SHOW_OVERLAY_MESSAGE {
        // Сигнал о показе окна: он пойдёт в главное окно приложения.
        let signal = if message == SHOW_OVERLAY_MESSAGE {
            Signal::ShowOverlay
        } else {
            Signal::ShowMain
        };
        if let Ok(guard) = SHOW.lock() {
            if let Some(sender) = guard.as_ref() {
                let _ = sender.send(signal);
            }
        }
        return LRESULT(0);
    }

    // SAFETY: дескриптор и параметры настоящие.
    unsafe { DefWindowProcW(handle, message, wparam, lparam) }
}
