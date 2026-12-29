//! Команды Tauri: мост между интерфейсом и фоновым агентом.
//!
//! Протокол не дублируется: строка запроса уходит в `kv_core::client` как есть,
//! а ответ возвращается в интерфейс без разбора. Благодаря этому окно не нужно
//! пересобирать, когда в агенте появляются новые запросы.

use std::time::Duration;

use kv_core::ipc::{Request, Response};

/// Отвечает ли агент.
#[tauri::command]
pub async fn agent_ping() -> Result<bool, String> {
    Ok(kv_core::client::is_running_fast().await)
}

/// Запускает фонового агента, если он не отвечает.
///
/// Без этого пользователю приходилось искать `kv-agent.exe` в папке сборки или
/// лезть в диспетчер задач. Обе дороги — лишние: агент лежит рядом с окном.
#[tauri::command]
pub async fn agent_start() -> Result<bool, String> {
    if kv_core::client::is_running_fast().await {
        return Ok(true);
    }

    let exe = agent_executable().ok_or_else(|| {
        "файл фонового агента не найден рядом с окном настроек".to_string()
    })?;

    // Окно настроек само себя не закроет: пользователь может вернуться к нему.
    std::process::Command::new(&exe)
        .arg("--minimized")
        .spawn()
        .map_err(|e| format!("не удалось запустить агент: {e}"))?;

    // Агенту нужно время на поднятие сокета. Без ожидания окно сразу
    // сочтёт его мёртвым и покажет то же самое сообщение снова.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if kv_core::client::is_running_fast().await {
            return Ok(true);
        }
    }
    Err("агент запущен, но не отвечает — подробности в журнале".to_string())
}

/// Ищет файл агента рядом с окном настроек.
fn agent_executable() -> Option<std::path::PathBuf> {
    let current = std::env::current_exe().ok()?;
    let dir = current.parent()?;

    for name in ["kv-agent.exe", "Kvant-agent.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Выбирает исполняемый файл игры в системном проводнике.
///
/// Пользователю не нужно помнить имя exe: драйвер ищет профиль по файлу,
/// а не по названию игры. Возвращается полный путь; имя файла берёт окно.
#[tauri::command]
pub fn pick_executable(window: tauri::WebviewWindow) -> Result<Option<String>, String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OPENFILENAMEW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST,
    };

    let mut buffer = [0u16; 32768];
    let filter: Vec<u16> = "Исполняемые файлы (*.exe)\0*.exe\0Все файлы (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "Файл игры\0".encode_utf16().collect();
    let mut info = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window.hwnd().unwrap_or_default(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    // SAFETY: структура заполнена, буфер и строки живут до конца вызова.
    let opened = unsafe { GetOpenFileNameW(&mut info) };
    if !opened.as_bool() {
        return Ok(None);
    }
    let len = buffer.iter().position(|value| *value == 0).unwrap_or(0);
    if len == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf16_lossy(&buffer[..len])))
}

/// Сохраняет JSON резервной копии DRS через системный диалог.
#[tauri::command]
pub fn save_drs_backup(window: tauri::WebviewWindow, json: String) -> Result<Option<String>, String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_NOREADONLYRETURN,
        OFN_OVERWRITEPROMPT, OPENFILENAMEW,
    };

    if json.len() > kv_nvapi_drs_max_json_bytes() {
        return Err("резервная копия DRS слишком большая".into());
    }
    serde_json::from_str::<serde_json::Value>(&json)
        .map_err(|e| format!("резервная копия DRS не является JSON: {e}"))?;
    let mut buffer = [0u16; 32768];
    let default = "Kvant-DRS.json\0".encode_utf16().collect::<Vec<_>>();
    buffer[..default.len()].copy_from_slice(&default);
    let filter = "Резервная копия DRS (*.json)\0*.json\0Все файлы (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect::<Vec<_>>();
    let title = "Сохранить резервную копию DRS\0".encode_utf16().collect::<Vec<_>>();
    let mut info = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window.hwnd().unwrap_or_default(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_NOREADONLYRETURN | OFN_OVERWRITEPROMPT,
        ..Default::default()
    };
    // SAFETY: структура, буфер и строки живут до конца вызова.
    if !unsafe { GetSaveFileNameW(&mut info) }.as_bool() {
        return Ok(None);
    }
    let len = buffer.iter().position(|value| *value == 0).unwrap_or(0);
    if len == 0 {
        return Ok(None);
    }
    let path = String::from_utf16_lossy(&buffer[..len]);
    std::fs::write(&path, json).map_err(|e| format!("не удалось сохранить резервную копию DRS: {e}"))?;
    Ok(Some(path))
}

/// Открывает JSON резервной копии DRS через системный диалог.
#[tauri::command]
pub fn open_drs_backup(window: tauri::WebviewWindow) -> Result<Option<String>, String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let mut buffer = [0u16; 32768];
    let filter = "Резервная копия DRS (*.json)\0*.json\0Все файлы (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect::<Vec<_>>();
    let title = "Открыть резервную копию DRS\0".encode_utf16().collect::<Vec<_>>();
    let mut info = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window.hwnd().unwrap_or_default(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: структура, буфер и строки живут до конца вызова.
    if !unsafe { GetOpenFileNameW(&mut info) }.as_bool() {
        return Ok(None);
    }
    let len = buffer.iter().position(|value| *value == 0).unwrap_or(0);
    if len == 0 {
        return Ok(None);
    }
    let path = String::from_utf16_lossy(&buffer[..len]);
    let metadata = std::fs::metadata(&path)
        .map_err(|e| format!("не удалось прочитать резервную копию DRS: {e}"))?;
    if metadata.len() > kv_nvapi_drs_max_json_bytes() as u64 {
        return Err("резервная копия DRS слишком большая".into());
    }
    let json = std::fs::read_to_string(&path)
        .map_err(|e| format!("не удалось прочитать резервную копию DRS: {e}"))?;
    serde_json::from_str::<serde_json::Value>(&json)
        .map_err(|e| format!("резервная копия DRS не является JSON: {e}"))?;
    Ok(Some(json))
}

fn kv_nvapi_drs_max_json_bytes() -> usize {
    8 * 1024 * 1024
}

/// Размер панели оверлея в логических пикселях.
///
/// Совпадает со стилями `.ov-panel`: по этому прямоугольнику окно решает,
/// пропускать щелчок в игру или принять его себе.
const PANEL_WIDTH: f64 = 520.0;
const PANEL_HEIGHT: f64 = 720.0;

/// Показывает или прячет оверлей — большое окно поверх игры.
///
/// Окно прозрачное и на весь экран: сквозь него видно игру, а панель с
/// функциями лежит посередине. В запись экран оверлей не попадает: у окна
/// выставлен флаг «не показывать в захвате».
///
/// Щелчки мимо панели проходят в игру: полноэкранное прозрачное окно иначе
/// перехватывало бы мышь целиком, и играть стало бы невозможно.
#[tauri::command]
pub async fn show_overlay(app: tauri::AppHandle, visible: bool) -> Result<(), String> {
    use tauri::Manager;

    if !visible {
        if let Some(window) = app.get_webview_window("overlay") {
            window.close().map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    if let Some(window) = app.get_webview_window("overlay") {
        window.show().map_err(|e| e.to_string())?;
        return Ok(());
    }

    // Размер экрана: оверлей занимает его целиком.
    let (width, height) = primary_screen_size();

    let window = tauri::WebviewWindowBuilder::new(
        &app,
        "overlay",
        tauri::WebviewUrl::App("index.html?window=overlay".into()),
    )
    .title("Оверлей Kvant")
    // Размер настоящими пикселями выставляется ниже: логические на экране
    // с масштабом 125 % вышли бы за границы.
    .inner_size(1.0, 1.0)
    .position(0.0, 0.0)
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .focused(false)
    .shadow(false)
    .visible(false)
    .build()
    .map_err(|e| e.to_string())?;

    window
        .set_size(tauri::PhysicalSize::new(width, height))
        .map_err(|e| e.to_string())?;
    window
        .set_position(tauri::PhysicalPosition::new(0, 0))
        .map_err(|e| e.to_string())?;

    set_capture_affinity(&window, true)?;
    // До первого движения мыши окно пропускает щелчки: панель занимает
    // небольшую часть экрана, остальное — игра.
    let _ = window.set_ignore_cursor_events(true);

    window.show().map_err(|e| e.to_string())?;
    watch_pointer(window);

    Ok(())
}

/// Включает или выключает показ оверлея в записи экрана.
///
/// Оверлей — отдельное окно, и Windows умеет не включать его в захват.
/// Настройка живёт в конфиге, поэтому окно применяет её само, когда
/// получает свежее состояние.
#[tauri::command]
pub async fn set_overlay_capture(app: tauri::AppHandle, exclude: bool) -> Result<(), String> {
    use tauri::Manager;

    if let Some(window) = app.get_webview_window("overlay") {
        set_capture_affinity(&window, exclude)?;
    }
    Ok(())
}

/// Закрывает оверлей и, если окно настроек было спрятано, выходит.
///
/// Оверлей живёт в процессе окна настроек. Когда он запущен только ради
/// панели, после её закрытия процессу незачем оставаться в памяти.
#[tauri::command]
pub async fn close_overlay_session(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;

    if let Some(window) = app.get_webview_window("overlay") {
        let _ = window.close();
    }

    if let Some(main) = app.get_webview_window("main") {
        // Ошибку чтения считаем «окно видно»: закрывать программу
        // наугад нельзя.
        if !main.is_visible().unwrap_or(true) {
            app.exit(0);
        }
    }

    Ok(())
}

/// Следит за курсором и пропускает щелчки мимо панели в игру.
///
/// Прозрачное окно на весь экран иначе принимает мышь целиком. Панель
/// стоит по центру, и её прямоугольник известен: пока курсор вне него,
/// окно прозрачно для щелчков.
fn watch_pointer(window: tauri::WebviewWindow) {
    std::thread::Builder::new()
        .name("kv-overlay-pointer".to_string())
        .spawn(move || {
            use tauri::Manager;
            use windows::Win32::Foundation::POINT;
            use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

            let app = window.app_handle().clone();
            let mut ignoring = true;

            loop {
                if app.get_webview_window("overlay").is_none() {
                    break;
                }

                if !window.is_visible().unwrap_or(false) {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }

                let scale = window.scale_factor().unwrap_or(1.0);
                let (width, height) = primary_screen_size();
                // Те же ограничения, что и в стилях панели:
                // 520 × min(720, 92 % высоты экрана).
                let panel_width = (PANEL_WIDTH * scale).min(width as f64);
                let panel_height = (PANEL_HEIGHT * scale).min(height as f64 * 0.92);
                let left = (width as f64 - panel_width) / 2.0;
                let top = (height as f64 - panel_height) / 2.0;

                let mut point = POINT::default();
                // SAFETY: запрос позиции курсора ничего не меняет.
                let inside = unsafe { GetCursorPos(&mut point) }.is_ok()
                    && point.x as f64 >= left
                    && point.x as f64 <= left + panel_width
                    && point.y as f64 >= top
                    && point.y as f64 <= top + panel_height;

                if inside == ignoring {
                    ignoring = !inside;
                    let _ = window.set_ignore_cursor_events(ignoring);
                }

                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        })
        .ok();
}

/// Размер основного экрана в пикселях.
fn primary_screen_size() -> (u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };

    // SAFETY: запрос метрик окна ничего не меняет.
    unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(1) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(1) as u32,
        )
    }
}

/// Включает или выключает окно в записи экрана.
///
/// `exclude` — окно видно на экране, но его нет в файле записи.
fn set_capture_affinity(window: &tauri::WebviewWindow, exclude: bool) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };

    let Ok(hwnd) = window.hwnd() else {
        return Err("не удалось получить дескриптор окна".to_string());
    };

    let affinity = if exclude {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };

    // SAFETY: дескриптор настоящий, флаг поддерживается начиная с
    // Windows 10 2004; на более старых вызов просто ничего не делает.
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, affinity);
    }
    Ok(())
}

/// Обеспечивает живой агент и возвращает его состояние.
///
/// Вызывается при открытии окна настроек: открытое окно без агента
/// бесполезно, а искать, чем его запустить, пользователю незачем.
#[tauri::command]
pub async fn agent_ensure() -> Result<bool, String> {
    if kv_core::client::is_running_fast().await {
        return Ok(true);
    }
    agent_start().await
}

/// Открывает внешнюю ссылку в браузере по умолчанию.
///
/// В шапке окна есть переходы в Telegram и на донат. Разрешены только
/// http/https: окно не должно уметь запускать произвольные команды.
#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("ссылка должна начинаться с http:// или https://".to_string());
    }

    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let operation = HSTRING::from("open");
        let target = HSTRING::from(trimmed);
        // SAFETY: строки живут до вызова; окно-владелец не нужно.
        let result = unsafe { ShellExecuteW(None, &operation, &target, None, None, SW_SHOWNORMAL) };
        if result.0 as isize <= 32 {
            return Err(format!("не удалось открыть ссылку {trimmed}"));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Err("открытие ссылок поддерживается только на Windows".to_string())
    }
}

/// Подписывает окно на события агента.
///
/// Агент шлёт сюда ход долгих операций: сколько скачано, что
/// установлено. Без этого окно может только ждать и гадать.
#[tauri::command]
pub async fn agent_watch(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Emitter;

    let mut events = kv_core::client::watch()
        .await
        .map_err(|e| format!("не удалось подключиться к агенту: {e:#}"))?;

    tauri::async_runtime::spawn(async move {
        while let Some(response) = events.recv().await {
            match response {
                kv_core::ipc::Response::Progress(progress) => {
                    let _ = app.emit("kv-progress", *progress);
                }
                // Агент просит показать или спрятать большой оверлей.
                kv_core::ipc::Response::Overlay { visible } => {
                    let _ = app.emit("kv-overlay", visible);
                }
                _ => {}
            }
        }
    });

    Ok(())
}

/// Отправляет запрос агенту и возвращает ответ как есть.
///
/// `json` — строка запроса в формате `kv-core::ipc::Request`.
#[tauri::command]
pub async fn agent_request(json: String) -> Result<String, String> {
    let request: Request =
        serde_json::from_str(json.trim()).map_err(|e| format!("не удалось разобрать запрос: {e}"))?;

    // Скачивание и установка драйвера идут минутами — таймаут должен быть
    // заведомо больше, иначе окно оторвётся от агента на середине операции.
    //
    // А вот проверка живости — наоборот: павший агент обнаруживается по
    // отсутствию ответа, и ждать полминуты ради этого нельзя.
    let timeout = match request {
        Request::DownloadDriver { .. }
        | Request::InstallDriver { .. }
        | Request::OptimizeDriver { .. }
        | Request::DownloadAppUpdate
        | Request::InstallAppUpdate => Duration::from_secs(3600),
        Request::GetState => Duration::from_secs(4),
        _ => Duration::from_secs(30),
    };

    let response: Response = kv_core::client::send_with_timeout(&request, timeout)
        .await
        .map_err(|e| format!("{e:#}"))?;

    serde_json::to_string(&response).map_err(|e| format!("не удалось подготовить ответ: {e}"))
}
