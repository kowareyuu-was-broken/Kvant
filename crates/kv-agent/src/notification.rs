//! Всплывающая карточка уведомления в углу экрана.
//!
//! Системные уведомления Windows можно выключить целиком, и тогда ни одно
//! приложение их не покажет. Поэтому карточка рисуется сама: тёмная панель
//! в стиле Kvant, поверх окон, без перехвата фокуса и с автоматическим
//! скрытием. Если нужна история уведомлений, её даёт журнал агента.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

const WIDTH: i32 = 382;
const HEIGHT: i32 = 112;
const MARGIN: i32 = 18;
const GAP: i32 = 8;
const LIFETIME_MS: u32 = 6000;
const MAX_STACK: usize = 4;

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();
static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();

struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Card {
    title: Vec<u16>,
    text: Vec<u16>,
}

/// Показывает карточку. Не блокирует вызывающий поток.
pub fn show(title: &str, text: &str) {
    let slot = ACTIVE.fetch_add(1, Ordering::SeqCst).min(MAX_STACK - 1);
    let title = title.to_string();
    let text = text.to_string();

    let _ = std::thread::Builder::new()
        .name("kv-notify".to_string())
        .spawn(move || {
            let _guard = ActiveGuard;
            if let Err(error) = show_window(&title, &text, slot) {
                tracing::warn!(%error, "не удалось показать уведомление");
            }
        });
}

#[cfg(windows)]
fn show_window(title: &str, text: &str, slot: usize) -> anyhow::Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateRoundRectRgn, EndPaint, SetWindowRgn, UpdateWindow, PAINTSTRUCT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, KillTimer, PostQuitMessage, RegisterClassW, SetTimer, ShowWindow,
        SystemParametersInfoW, TranslateMessage, CS_DROPSHADOW, GWLP_USERDATA, MSG, SM_CXSCREEN,
        SM_CYSCREEN, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_PAINT,
        WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => unsafe {
                let pointer =
                    windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA)
                        as *const Card;
                if pointer.is_null() {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
                let card = &*pointer;
                let mut paint = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut paint);
                draw(hdc, card);
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            },
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER => unsafe {
                let _ = KillTimer(Some(hwnd), 1);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            },
            WM_LBUTTONDOWN => unsafe {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            },
            _ => unsafe {
                if msg == windows::Win32::UI::WindowsAndMessaging::WM_DESTROY {
                    PostQuitMessage(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            },
        }
    }

    let class_name = CLASS_NAME.get_or_init(|| wide("KvantNotificationCard"));
    CLASS_REGISTERED.get_or_init(|| {
        let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        let class = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(proc),
            hInstance: windows::Win32::Foundation::HINSTANCE(instance.0),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&class);
        }
    });

    let title_w = wide(title);
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();

    let mut work = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut _ as *mut core::ffi::c_void),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    if work.right <= work.left || work.bottom <= work.top {
        work.right = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        work.bottom = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    }

    let x = work.right - WIDTH - MARGIN;
    let y = (work.bottom - HEIGHT - MARGIN - slot as i32 * (HEIGHT + GAP)).max(work.top + MARGIN);

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP | windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE,
            x,
            y,
            WIDTH,
            HEIGHT,
            None,
            None,
            Some(windows::Win32::Foundation::HINSTANCE(instance.0)),
            None,
        )
    }
    .map_err(|e| anyhow::anyhow!("не удалось создать окно уведомления: {e}"))?;
    let card = Box::new(Card {
        title: wide(title),
        text: wide(text),
    });
    let pointer = Box::into_raw(card);
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            pointer as isize,
        );
        let region = CreateRoundRectRgn(0, 0, WIDTH + 1, HEIGHT + 1, 18, 18);
        if !region.0.is_null() {
            let _ = SetWindowRgn(hwnd, Some(region), true);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            x,
            y,
            WIDTH,
            HEIGHT,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                | windows::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW,
        );
        let _ = UpdateWindow(hwnd);
        SetTimer(Some(hwnd), 1, LIFETIME_MS, None);
    }

    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(pointer));
    }
    Ok(())
}

#[cfg(windows)]
fn draw(hdc: windows::Win32::Graphics::Gdi::HDC, card: &Card) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, SelectObject, SetBkMode,
        SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
        DT_END_ELLIPSIS, DT_NOPREFIX, DT_WORDBREAK, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD,
        OUT_DEFAULT_PRECIS, TRANSPARENT,
    };

    let width = WIDTH;
    let height = HEIGHT;

    unsafe {
        let background = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x001e1a18));
        let panel = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        FillRect(hdc, &panel, background);
        let _ = DeleteObject(background.into());

        let accent = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0000b976));
        let stripe = RECT {
            left: 0,
            top: 0,
            right: 4,
            bottom: height,
        };
        FillRect(hdc, &stripe, accent);
        let _ = DeleteObject(accent.into());

        let _ = SetBkMode(hdc, TRANSPARENT);

        let title_font = CreateFontW(
            -16,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(wide("Segoe UI").as_ptr()),
        );
        let body_font = CreateFontW(
            -14,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(wide("Segoe UI").as_ptr()),
        );

        let old_font = SelectObject(hdc, title_font.into());
        SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x0000b976));
        let mut title_rect = RECT {
            left: 18,
            top: 12,
            right: width - 16,
            bottom: 34,
        };
        let mut title = card.title.clone();
        let _ = DrawTextW(
            hdc,
            &mut title,
            &mut title_rect,
            DT_NOPREFIX | windows::Win32::Graphics::Gdi::DT_SINGLELINE,
        );

        SelectObject(hdc, body_font.into());
        SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00eae8e6));
        let mut body_rect = RECT {
            left: 18,
            top: 38,
            right: width - 16,
            bottom: height - 12,
        };
        let mut body = card.text.clone();
        let _ = DrawTextW(
            hdc,
            &mut body,
            &mut body_rect,
            DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );

        SelectObject(hdc, old_font);
        let _ = DeleteObject(title_font.into());
        let _ = DeleteObject(body_font.into());
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
