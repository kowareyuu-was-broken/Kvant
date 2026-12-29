//! Глобальные горячие клавиши.
//!
//! ## Зачем отдельный поток
//!
//! Регистрация сочетания — это запрос к системе, а получение нажатия —
//! сообщение в очередь потока. Значит, нужен поток, который читает эту
//! очередь и больше ничего не делает: как только он начнёт заниматься
//! чем-то ещё, нажатия перестанут приходить.
//!
//! ## Что делать, если сочетание занято
//!
//! Windows не сообщает, чем именно занято сочетание. Можно только сказать
//! «не удалось занять» — и продолжать работать с остальными: одна
//! недоступная комбинация не должна отключать все.
//!
//! ## Почему нажатия приходят в агента, а не в окно
//!
//! Окно настроек может быть закрыто, а хоткей должен работать всегда:
//! запись и моменты включаются как раз тогда, когда окна нет.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use kv_core::config::HotkeysConfig;
use kv_core::hotkey::{Combination, HotkeyState, HotkeyStatus};
use tokio::sync::mpsc::UnboundedSender;

/// Что делает хоткей.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Начать или остановить запись.
    ToggleRecording,
    /// Приостановить запись или продолжить её.
    TogglePause,
    /// Сохранить последние секунды в файл.
    SaveMoment,
    /// Сделать снимок экрана.
    Screenshot,
    /// Показать или скрыть оверлей.
    ToggleOverlay,
    /// Открыть окно настроек.
    OpenUi,
    /// Показать или спрятать панель фильтров.
    ToggleFilters,
    /// Показать или спрятать большой оверлей.
    OpenOverlay,
    /// Показать или спрятать показатели производительности.
    ToggleMetrics,
}

/// Зарегистрированные горячие клавиши.
///
/// Пока эта структура жива, сочетания заняты. Её удаление снимает
/// регистрацию: иначе сочетания остались бы занятыми до конца процесса и
/// другое приложение не смогло бы их использовать.
pub struct Hotkeys {
    /// Поток чтения нажатий.
    thread: Option<std::thread::JoinHandle<()>>,
    /// Идентификатор потока: по нему отправляется команда «выход».
    thread_id: Arc<std::sync::atomic::AtomicU32>,
}

impl Hotkeys {
    /// Снимает регистрацию и останавливает поток.
    pub fn stop(&mut self) {
        // Поток читает очередь сообщений: без команды «выход» он будет
        // ждать нажатия вечно.
        let thread_id = self.thread_id.swap(0, Ordering::SeqCst);
        if thread_id != 0 {
            // SAFETY: сообщение отправляется в очередь нашего потока.
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    thread_id,
                    windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Итог регистрации: живые сочетания и отчёт по каждому.
pub struct Registration {
    /// `None` — ни одно сочетание не удалось занять.
    pub hotkeys: Option<Hotkeys>,
    /// Что получилось с каждым полем настроек.
    pub status: Vec<HotkeyStatus>,
}

/// Поле настройки, его сочетание и действие.
type Entry<'a> = (&'static str, &'a kv_core::config::Hotkey, Action);

/// `MOD_NOREPEAT` — удержание клавиши не должно выдавать повторные WM_HOTKEY.
const MOD_NOREPEAT: u32 = 0x4000;

fn registered_modifiers(combination: Combination) -> u32 {
    combination.modifiers | MOD_NOREPEAT
}

/// Все работающие поля хоткеев в одном порядке.
fn entries(config: &HotkeysConfig) -> [Entry<'_>; 9] {
    [
        (
            "toggle_recording",
            &config.toggle_recording,
            Action::ToggleRecording,
        ),
        ("toggle_pause", &config.toggle_pause, Action::TogglePause),
        ("save_moment", &config.save_moment, Action::SaveMoment),
        ("screenshot", &config.screenshot, Action::Screenshot),
        (
            "toggle_overlay",
            &config.toggle_overlay,
            Action::ToggleOverlay,
        ),
        ("open_ui", &config.open_ui, Action::OpenUi),
        (
            "toggle_filters",
            &config.toggle_filters,
            Action::ToggleFilters,
        ),
        ("open_overlay", &config.open_overlay, Action::OpenOverlay),
        (
            "toggle_metrics",
            &config.toggle_metrics,
            Action::ToggleMetrics,
        ),
    ]
}

/// Разбирает сочетания и решает, что можно занимать.
///
/// Совпадающие сочетания не занимаются вовсе: иначе срабатывало бы одно из
/// двух действий, и какое именно — зависело бы от порядка регистрации.
/// Пользователь должен видеть оба предупреждения и поправить одно из полей.
fn prepare(entries: &[Entry<'_>]) -> (Vec<HotkeyStatus>, Vec<(Combination, Action, usize)>) {
    let parsed: Vec<Result<Option<Combination>, String>> = entries
        .iter()
        .map(|(_, hotkey, _)| hotkey.parse())
        .collect();

    // Сколько раз встречается каждое сочетание: по этому видны совпадения.
    let mut counts: HashMap<Combination, Vec<&'static str>> = HashMap::new();
    for ((field, _, _), combination) in entries.iter().zip(parsed.iter()) {
        if let Ok(Some(combination)) = combination {
            counts.entry(*combination).or_default().push(field);
        }
    }

    let mut status = Vec::with_capacity(entries.len());
    let mut wanted = Vec::new();

    for (index, ((field, hotkey, action), combination)) in
        entries.iter().zip(parsed.iter()).enumerate()
    {
        let entry = HotkeyStatus {
            field: (*field).to_string(),
            binding: kv_core::hotkey::describe(&hotkey.binding),
            state: HotkeyState::Off,
            conflicts: Vec::new(),
            detail: None,
        };

        match combination {
            Ok(None) => status.push(entry),
            Err(problem) => status.push(HotkeyStatus {
                state: HotkeyState::Invalid,
                detail: Some(problem.clone()),
                ..entry
            }),
            Ok(Some(combination)) => {
                if !combination.has_modifier() {
                    status.push(HotkeyStatus {
                        state: HotkeyState::Invalid,
                        detail: Some(
                            "для глобального хоткея нужен модификатор Ctrl, Alt, Shift или Win"
                                .into(),
                        ),
                        ..entry
                    });
                    continue;
                }
                let same = &counts[combination];
                if same.len() > 1 {
                    let conflicts = same
                        .iter()
                        .filter(|other| **other != *field)
                        .map(|other| (*other).to_string())
                        .collect();
                    status.push(HotkeyStatus {
                        state: HotkeyState::Duplicate,
                        conflicts,
                        ..entry
                    });
                    continue;
                }

                wanted.push((*combination, *action, index));
                // Поток регистрации заменит это на «занято» или
                // «работает» сразу же.
                status.push(HotkeyStatus {
                    state: HotkeyState::Occupied,
                    ..entry
                });
            }
        }
    }

    (status, wanted)
}

/// Регистрирует сочетания из настроек.
///
/// Даже если ни одно сочетание не удалось занять, отчёт всё равно
/// возвращается: по нему видно, что именно занято и что не разобралось.
pub fn register(config: &HotkeysConfig, outbox: UnboundedSender<Action>) -> Registration {
    let entries = entries(config);
    let (status, wanted) = prepare(&entries);

    if wanted.is_empty() {
        tracing::info!("горячие клавиши не назначены");
        return Registration {
            hotkeys: None,
            status,
        };
    }

    let thread_id = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let thread_thread_id = thread_id.clone();
    // Регистрация идёт в своём потоке, но результат нужен здесь же:
    // окно настроек не должно ждать следующего опроса.
    let (status_tx, status_rx) = std::sync::mpsc::channel();
    let fallback = status.clone();

    let spawned = std::thread::Builder::new()
        .name("kv-hotkeys".to_string())
        .spawn(move || {
            // Идентификатор потока нужен, чтобы потом сказать ему «выход».
            let id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
            thread_thread_id.store(id, Ordering::SeqCst);

            run(wanted, outbox, status, status_tx);
        });

    match spawned {
        Ok(thread) => {
            // Зарегистрировать десяток сочетаний — доли миллисекунды.
            let status = status_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or(fallback);
            Registration {
                hotkeys: Some(Hotkeys {
                    thread: Some(thread),
                    thread_id,
                }),
                status,
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "поток горячих клавиш не запустился");
            Registration {
                hotkeys: None,
                status: fallback,
            }
        }
    }
}

/// Тело потока: регистрация и чтение нажатий.
fn run(
    wanted: Vec<(Combination, Action, usize)>,
    outbox: UnboundedSender<Action>,
    mut status: Vec<HotkeyStatus>,
    status_tx: std::sync::mpsc::Sender<Vec<HotkeyStatus>>,
) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
    };

    let mut registered: Vec<(i32, Action)> = Vec::new();

    for (index, (combination, action, status_index)) in wanted.iter().enumerate() {
        // Идентификатор должен быть уникален в пределах процесса.
        let id = 0x5100 + index as i32;

        // SAFETY: дескриптор окна не нужен: сочетание работает во всей
        // системе, а не только в нашем окне.
        let result = unsafe {
            RegisterHotKey(
                None,
                id,
                HOT_KEY_MODIFIERS(registered_modifiers(*combination)),
                combination.virtual_key,
            )
        };

        if result.is_ok() {
            tracing::info!(код = id, "сочетание занято");
            registered.push((id, *action));
            status[*status_index].state = HotkeyState::Registered;
        } else {
            tracing::warn!(код = id, "не удалось занять сочетание");
            status[*status_index].state = HotkeyState::Occupied;
        }
    }

    // Отчёт уходит до цикла: даже если занять не удалось ничего, окно
    // должно получить причину.
    let _ = status_tx.send(status);

    if registered.is_empty() {
        return;
    }

    loop {
        let mut message = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        // SAFETY: сообщение читается в живую переменную; окно не нужно.
        let result = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut message, None, 0, 0)
        };

        // Ноль — ошибка, минус один — сообщение WM_QUIT.
        if result.0 <= 0 {
            break;
        }

        if message.message == windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY {
            let id = message.wParam.0 as i32;
            if let Some((_, action)) = registered.iter().find(|(key, _)| *key == id) {
                tracing::info!(действие = ?action, "хоткей нажат");
                if outbox.send(*action).is_err() {
                    break;
                }
            }
        }

        // SAFETY: сообщение разобрано системой.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&message);
            let _ = windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&message);
        }
    }

    for (id, _) in registered {
        // SAFETY: сочетание было занято нами же.
        unsafe {
            let _ = UnregisterHotKey(None, id);
        }
    }
    tracing::info!("горячие клавиши сняты");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// В настройках по умолчанию все сочетания разбираются.
    #[test]
    fn настройки_по_умолчанию_разбираются() {
        let config = HotkeysConfig::default();
        assert!(config.toggle_recording.parse().unwrap().is_some());
        assert!(config.save_moment.parse().unwrap().is_some());
        assert!(config.toggle_overlay.parse().unwrap().is_some());
        assert!(config.open_ui.parse().unwrap().is_some());
    }

    /// Пустые сочетания — это «не назначено», а не поломка.
    #[test]
    fn пустые_сочетания_не_ошибка() {
        let empty = kv_core::config::Hotkey::default();
        assert!(empty.parse().unwrap().is_none());
    }

    /// Одинаковые сочетания не занимаются и видны как конфликт.
    #[test]
    fn одинаковые_сочетания_видны_как_конфликт() {
        let config = HotkeysConfig {
            toggle_recording: kv_core::config::Hotkey {
                binding: "Ctrl+Alt+R".into(),
            },
            save_moment: kv_core::config::Hotkey {
                binding: "alt+ctrl+r".into(),
            },
            ..Default::default()
        };
        let entries = entries(&config);
        let (status, wanted) = prepare(&entries);

        let recording = status
            .iter()
            .find(|s| s.field == "toggle_recording")
            .unwrap();
        let moment = status.iter().find(|s| s.field == "save_moment").unwrap();
        assert_eq!(recording.state, HotkeyState::Duplicate);
        assert_eq!(moment.state, HotkeyState::Duplicate);
        assert_eq!(recording.conflicts, vec!["save_moment".to_string()]);
        assert_eq!(moment.conflicts, vec!["toggle_recording".to_string()]);
        assert!(
            wanted.iter().all(|(_, _, index)| {
                status[*index].field != "toggle_recording" && status[*index].field != "save_moment"
            }),
            "совпадающие сочетания не должны заниматься"
        );
    }

    /// Ошибка в записи сочетания видна в отчёте.
    #[test]
    fn ошибка_в_сочетании_видна() {
        let config = HotkeysConfig {
            toggle_pause: kv_core::config::Hotkey {
                binding: "Ctrl+Нет".into(),
            },
            ..Default::default()
        };
        let (status, _) = prepare(&entries(&config));
        let pause = status.iter().find(|s| s.field == "toggle_pause").unwrap();
        assert_eq!(pause.state, HotkeyState::Invalid);
        assert!(
            pause.detail.as_deref().unwrap_or("").contains("не понятна"),
            "получено: {:?}",
            pause.detail
        );
    }

    /// Снимок экрана — рабочее действие: сочетание занимается и попадает
    /// в отчёт, как и остальные.
    #[test]
    fn снимок_занимает_сочетание() {
        let (status, wanted) = prepare(&entries(&HotkeysConfig::default()));
        let screenshot = status.iter().find(|s| s.field == "screenshot").unwrap();
        assert_ne!(screenshot.state, HotkeyState::Off);
        assert!(
            wanted
                .iter()
                .any(|(_, action, _)| *action == Action::Screenshot),
            "снимок должен попадать в список регистрации"
        );
    }

    /// Одиночная клавиша не должна перехватывать обычный ввод.
    #[test]
    fn одиночная_клавиша_не_регистрируется() {
        let config = HotkeysConfig {
            toggle_recording: kv_core::config::Hotkey {
                binding: "R".into(),
            },
            ..Default::default()
        };
        let (status, wanted) = prepare(&entries(&config));
        let recording = status
            .iter()
            .find(|s| s.field == "toggle_recording")
            .unwrap();
        assert_eq!(recording.state, HotkeyState::Invalid);
        assert!(
            recording
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("модификатор"),
            "получено: {:?}",
            recording.detail
        );
        assert!(wanted
            .iter()
            .all(|(_, action, _)| *action != Action::ToggleRecording));
    }

    /// Регистрация не должна повторно срабатывать при удержании клавиши.
    #[test]
    fn регистрация_отключает_повтор() {
        let combination = Combination {
            modifiers: kv_core::hotkey::MOD_CONTROL | kv_core::hotkey::MOD_ALT,
            virtual_key: 0x52,
        };
        assert_eq!(registered_modifiers(combination), 0x4003);
    }

    /// Совпадение снимка с записью видно как конфликт: срабатывать должно
    /// одно действие, а не два сразу.
    #[test]
    fn совпадение_снимка_с_записью_видно_как_конфликт() {
        let config = HotkeysConfig {
            toggle_recording: kv_core::config::Hotkey {
                binding: "Ctrl+Alt+R".into(),
            },
            screenshot: kv_core::config::Hotkey {
                binding: "ctrl+alt+r".into(),
            },
            ..Default::default()
        };
        let (status, _) = prepare(&entries(&config));
        let screenshot = status.iter().find(|s| s.field == "screenshot").unwrap();
        assert_eq!(screenshot.state, HotkeyState::Duplicate);
        assert_eq!(screenshot.conflicts, vec!["toggle_recording".to_string()]);
    }

    /// Сочетание занимается и освобождается.
    ///
    /// Проверяется на редкой комбинации: если её вдруг займёт кто-то ещё,
    /// тест скажет об этом — и это будет правда, а не поломка программы.
    #[test]
    fn сочетание_занимается_и_освобождается() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        };

        // SAFETY: проверка идёт без окна: сочетание действует в системе.
        let taken = unsafe {
            RegisterHotKey(
                None,
                0x7777,
                HOT_KEY_MODIFIERS(
                    kv_core::hotkey::MOD_CONTROL
                        | kv_core::hotkey::MOD_ALT
                        | kv_core::hotkey::MOD_SHIFT,
                ),
                0x7B, // F12
            )
        };
        assert!(taken.is_ok(), "сочетание должно занятьсь");

        // Пока занято, повторная регистрация не пройдёт.
        let again = unsafe {
            RegisterHotKey(
                None,
                0x7778,
                HOT_KEY_MODIFIERS(
                    kv_core::hotkey::MOD_CONTROL
                        | kv_core::hotkey::MOD_ALT
                        | kv_core::hotkey::MOD_SHIFT,
                ),
                0x7B,
            )
        };
        assert!(again.is_err(), "занятое сочетание не должно заняться снова");

        // SAFETY: сочетание занято нами же.
        unsafe {
            let _ = UnregisterHotKey(None, 0x7777);
        }

        // После освобождения его можно занять снова.
        let free = unsafe {
            RegisterHotKey(
                None,
                0x7779,
                HOT_KEY_MODIFIERS(
                    kv_core::hotkey::MOD_CONTROL
                        | kv_core::hotkey::MOD_ALT
                        | kv_core::hotkey::MOD_SHIFT,
                ),
                0x7B,
            )
        };
        assert!(free.is_ok(), "освобождённое сочетание должно занятьсь");
        unsafe {
            let _ = UnregisterHotKey(None, 0x7779);
        }
    }
}
