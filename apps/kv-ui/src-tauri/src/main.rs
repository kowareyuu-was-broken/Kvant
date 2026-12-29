//! Окно настроек KVIDIA.
//!
//! Тонкая обёртка: вся логика живёт в фоновом агенте, окно только спрашивает и
//! показывает. Поэтому здесь нет ни состояния, ни бизнес-логики — две команды
//! Tauri и всё.

// В релизной сборке окно не должно мелькать чёрным прямоугольником.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod single;

use tauri::Manager;

/// Убирает данные окна от прежнего названия программы.
///
/// Идентификатор приложения изменился вместе с названием, и веб-вид
/// завёл себе новую папку. Старая осталась бы навсегда: это кэш движка, а
/// не настройки, и переносить в нём нечего.
fn remove_old_data() {
    let Some(local) = directories::BaseDirs::new().map(|b| b.data_local_dir().to_path_buf()) else {
        return;
    };

    let old = local.join("dev.kvidia.app");
    if !old.is_dir() {
        return;
    }
    match std::fs::remove_dir_all(&old) {
        Ok(()) => eprintln!("удалены данные прежнего названия: {}", old.display()),
        Err(e) => eprintln!("не удалось удалить {}: {e}", old.display()),
    }
}

fn main() {
    remove_old_data();

    // Запуск с `--overlay` приходит от агента по горячей клавише: нужно
    // показать только панель поверх игры, без окна настроек.
    let overlay_only = std::env::args().any(|arg| arg == "--overlay");

    // Окно должно быть одно: второе нажатие на значок в трее выводит
    // вперёд уже открытое, а не открывает ещё одно.
    let instance = match single::SingleInstance::claim(overlay_only) {
        Ok(instance) => instance,
        Err(()) => {
            // Окно уже открыто: прежнему сказано показаться.
            return;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("не удалось создать исполнитель: {e}");
            std::process::exit(1);
        }
    };

    // Запросы к агенту идут из асинхронных обработчиков Tauri, поэтому
    // исполнитель должен существовать до запуска приложения.
    runtime.block_on(async {
        tauri::Builder::default()
            .invoke_handler(tauri::generate_handler![
                commands::agent_ping,
                commands::agent_start,
                commands::agent_ensure,
                commands::agent_watch,
                commands::agent_request,
                commands::open_url,
                commands::pick_executable,
                commands::save_drs_backup,
                commands::open_drs_backup,
                commands::show_overlay,
                commands::set_overlay_capture,
                commands::close_overlay_session
            ])
            .setup(move |app| {
                // Окно создаётся скрытым. Обычный запуск показывает его
                // сразу, а запуск ради одной панели — не показывает вовсе:
                // иначе настройки мелькали бы перед игрой.
                if let Some(window) = app.get_webview_window("main") {
                    if overlay_only {
                        let _ = window.hide();
                    } else {
                        let _ = window.show();
                    }
                }

                // Агент должен быть живым: без него окно бесполезно, а
                // разбираться с этим вручную не должен пользователь.
                let handle = app.handle().clone();
                let mut instance = instance;
                tauri::async_runtime::spawn(async move {
                    if let Err(problem) = commands::agent_ensure().await {
                        eprintln!("агент не запустился: {problem}");
                    }

                    // Панель поверх игры. Окно настроек уже спрятано;
                    // вернётся оно по сигналу от второго экземпляра.
                    if overlay_only {
                        let _ = commands::show_overlay(handle.clone(), true).await;
                    }

                    // Просьба показать окно приходит из служебного окна:
                    // её шлёт второй экземпляр программы.
                    while let Some(signal) = instance.wait().await {
                        match signal {
                            single::Signal::ShowMain => {
                                if let Some(window) = handle.get_webview_window("main") {
                                    let _ = window.show();
                                    let _ = window.unminimize();
                                    let _ = window.set_focus();
                                }
                            }
                            single::Signal::ShowOverlay => {
                                let _ = commands::show_overlay(handle.clone(), true).await;
                            }
                        }
                    }
                });
                Ok(())
            })
            .run(tauri::generate_context!())
            .expect("не удалось запустить окно настроек");
    });
}
