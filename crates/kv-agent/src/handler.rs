//! Обработка запросов от окна настроек.
//!
//! Здесь сходится всё, что агент умеет: состояние, конфиг, работа с
//! драйверами. Долгие операции (скачивание, установка) не блокируют
//! обработчик — они уходят в отдельную задачу и отчитываются через
//! `Progress`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kv_core::config::{CaptureSource, Config, RegistryTweak};
use kv_core::ipc::{
    CaptureEntry, CaptureKind, ComponentCatalog, DriverEntry, DriverRef, NvidiaProfileEntry,
    NvidiaView, Request, Response, SavedKind, State,
};
use kv_nvapi::drs::{self, Drs, DrsSnapshot, Profile as DrsProfile};

use crate::state::AppState;
use crate::tray::{TrayKey, TrayMessage};

/// Показывает уведомление, если пользователь их не выключил.
fn notify_user(state: &Arc<AppState>, message: TrayMessage) {
    let language = crate::tray::resolve_language(state.config.read().general.language);
    let text = crate::tray::translate(language, &message);
    tracing::info!(%text, "уведомление");
    if state.config.read().general.notifications {
        crate::tray::set_last_action(message);
        crate::tray::show_notification("Kvant", &text);
    }
}

/// Собирает правку цвета из настроек: фильтр-заготовка плюс ползунки.
pub fn color_adjust(color: &kv_core::config::ColorConfig) -> kv_capture::shader::Adjust {
    let (brightness, contrast, saturation, tint) = kv_core::config::filter_preset(&color.filter);
    kv_capture::shader::Adjust {
        brightness: (color.brightness + brightness).clamp(-1.0, 1.0),
        contrast: (color.contrast * contrast).clamp(0.0, 3.0),
        saturation: (color.saturation * saturation).clamp(0.0, 3.0),
        gamma: color.gamma.clamp(0.5, 2.5),
        temperature: color.temperature.clamp(-1.0, 1.0),
        tint,
    }
}

/// Короткое имя файла для уведомления: полный путь в него не влезает.
fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// Начинает запись: обычную или кольцо для моментов.
///
/// `moments` — режим кольца: кадры копятся в памяти, а в файл попадают
/// только по команде сохранения.
async fn start_recording(
    state: &Arc<AppState>,
    moments: bool,
    silent: bool,
    allow_hook: bool,
) -> Response {
    let config = state.config.read().clone();
    let capture = &config.capture;

    // DLL-режим — только когда пользователь его включил и цель нашлась.
    // В игре с античитом без явного подтверждения из окна Kvant он не
    // используется: подтверждение нельзя показать поверх полного экрана.
    let hook = hook_game(capture, allow_hook);

    // Источник записи выбирается настройкой, а не только окном.
    let target = match hook {
        Some((pid, title)) => kv_capture::recorder::Target::Game { pid, title },
        None => match recording_target(capture) {
            Ok(target) => target,
            Err(message) => return Response::Error { message },
        },
    };

    // «Моменты» кодируются по своим настройкам: у них своя частота и
    // битрейт, иначе буфер при 60 кадрах съедал бы память по цене записи.
    let replay = &config.replay;
    let (fps, bitrate_kbps) = if moments {
        (replay.fps.max(1), replay.bitrate_kbps.max(500))
    } else {
        (capture.fps.max(1), capture.bitrate_kbps.max(500))
    };

    let params = kv_capture::encoder::EncodeParams {
        width: capture.target_width,
        height: capture.target_height,
        fps,
        bitrate_kbps,
        keyframe_seconds: capture.keyframe_seconds.max(1),
        adjust: {
            // Фильтр — заготовка правок, а ползунки добавляются к ней.
            let color = &config.color;
            if !color.enabled {
                kv_capture::shader::Adjust::default()
            } else {
                color_adjust(color)
            }
        },
        full_color: capture.full_color,
        codec: match capture.codec {
            kv_core::config::VideoCodec::H264 => kv_capture::encoder::Codec::H264,
            kv_core::config::VideoCodec::Hevc => kv_capture::encoder::Codec::Hevc,
            kv_core::config::VideoCodec::Av1 => kv_capture::encoder::Codec::Av1,
        },
        ten_bit: capture.ten_bit,
        stretch: match (&target, capture.stretch_window, capture.stretch_screen) {
            // Окно игры растягивается по настройке окна, весь экран — по
            // своей: пользователь выбирает, что именно ему нужно.
            (
                kv_capture::recorder::Target::Window(_) | kv_capture::recorder::Target::Game { .. },
                window,
                _,
            ) => window,
            (_, _, screen) => screen,
        },
        buffer_format: kv_capture::encoder::nv::BUFFER_FORMAT_IYUV,
        rate_control: match capture.bitrate_mode {
            kv_core::config::BitrateMode::Quality => 1,
            kv_core::config::BitrateMode::Size => 2,
        },
        audio_system: capture.record_audio,
        audio_microphone: capture.record_microphone,
        audio_system_device: capture.audio_system_device.clone(),
        audio_microphone_device: capture.audio_microphone_device.clone(),
        mic_gain: capture.mic_gain,
        push_to_talk: capture.push_to_talk,
        ptt_key: kv_core::hotkey::parse_ptt_key(&capture.ptt_key.binding).unwrap_or(0),
        capture_cursor: capture.cursor,
    };

    let dll = matches!(target, kv_capture::recorder::Target::Game { .. });

    let request = if moments {
        kv_capture::recorder::Request::Moments {
            target,
            params,
            folder: capture_folder(&config),
            buffer_seconds: replay.buffer_seconds.max(1),
            save_seconds: replay
                .save_last_seconds
                .clamp(1, replay.buffer_seconds.max(1)),
            memory_mb: replay.max_memory_mb,
            memory_only: replay.memory_only,
        }
    } else {
        kv_capture::recorder::Request::Record {
            target,
            params,
            folder: capture_folder(&config),
            template: capture.name_template.clone(),
        }
    };

    let commit_state = state.clone();
    match state.clone()
        .recorder_request(request, move |outcome| {
            // Коммит выполняется под той же блокировкой, что и команда
            // конвейера: другой start/stop не может вклиниться между ними.
            if outcome.ok {
                *commit_state.recording.write() = !moments;
                *commit_state.replay.write() = moments;
                commit_state.begin_recording_clock();
                if moments {
                    commit_state.persist_replay_enabled(true);
                }
            } else {
                clear_recording_state(&commit_state);
            }
        })
        .await
    {
        Ok(outcome) if outcome.ok => {
            tracing::info!(сообщение = %outcome.message, dll, "запись");
            if !silent {
                if moments {
                    notify_user(
                        state,
                        TrayMessage::text(TrayKey::MomentsEnabledNotification),
                    );
                } else {
                    notify_user(state, TrayMessage::text(TrayKey::RecordingStarted));
                }
            }
            Response::Ok
        }
        // Отказ захвата или кодировщика: сказать об этом надо сразу, иначе
        // пользователь будет ждать файла, которого не будет.
        Ok(outcome) => Response::Error {
            message: outcome.message,
        },
        Err(e) => Response::Error {
            message: format!("запись не началась: {e:#}"),
        },
    }
}

/// Источник записи по выбранной настройке.
fn recording_target(
    capture: &kv_core::config::CaptureConfig,
) -> std::result::Result<kv_capture::recorder::Target, String> {
    use kv_capture::recorder::Target;

    match capture.source {
        CaptureSource::Desktop => Ok(Target::Desktop),
        CaptureSource::Monitor => {
            let monitor = kv_capture::monitor::by_index(capture.monitor_index as usize)
                .map_err(|error| format!("монитор не найден: {error:#}"))?;
            Ok(Target::Monitor(monitor.device_name))
        }
        CaptureSource::Window => {
            let title = capture.window_target.trim();
            if title.is_empty() {
                Err("Укажите название окна игры в настройках записи.".to_string())
            } else {
                Ok(Target::Window(title.to_string()))
            }
        }
        CaptureSource::Region => {
            Err("Захват области пока не поддерживается. Выберите монитор или окно.".to_string())
        }
    }
}

/// Игра, в которую стоит загрузить kv-hook.dll.
///
/// `allow_hook` — пользователь подтвердил DLL-режим в окне Kvant. В игре
/// с античитом без подтверждения DLL не загружается: предупреждение
/// должно быть показано до запуска, а не после.
fn hook_game(capture: &kv_core::config::CaptureConfig, allow_hook: bool) -> Option<(u32, String)> {
    use kv_core::config::HookMode;

    if capture.hook == HookMode::Off {
        return None;
    }

    // Список игр — это и есть разрешение на DLL. Пустой список означает
    // «никуда не внедряться»: так ошибка в настройках не загрузит DLL
    // в случайную игру.
    let entries = hook_entries(&capture.hook_target);
    if entries.is_empty() {
        tracing::info!("DLL-режим включён, но список разрешённых игр пуст");
        return None;
    }

    let Some((pid, title)) = entries
        .iter()
        .find_map(|entry| kv_capture::hook::find_game_pid(entry).map(|pid| (pid, entry.clone())))
    else {
        return None;
    };

    // Автоматический режим нужен именно для эксклюзивного полного экрана.
    if capture.hook == HookMode::Auto && !crate::fullscreen_for_process(pid) {
        return None;
    }

    if !allow_hook {
        match crate::anticheat::for_process(pid) {
            Ok(Some(name)) => {
                tracing::info!(%name, "DLL-режим не включён без подтверждения в окне Kvant");
                return None;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "античит не удалось проверить — DLL-режим запрещён");
                return None;
            }
        }
    }

    Some((pid, title))
}

/// Игры, в которые разрешено загружать DLL.
///
/// Названия окон или exe через точку с запятой или перевод строки.
fn hook_entries(value: &str) -> Vec<String> {
    value
        .split([';', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// Папка для записей: своя, если пользователь её выбрал.
///
/// `None` — обычная папка программы: тогда записи хранятся рядом с
/// настройками, и пользователю не нужно ни о чём думать.
fn capture_folder(config: &Config) -> Option<std::path::PathBuf> {
    let trimmed = config.capture.folder.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(trimmed))
    }
}

fn clear_recording_state(state: &Arc<AppState>) {
    *state.recording.write() = false;
    *state.replay.write() = false;
    state.end_recording_clock();
}

/// Останавливает запись.
async fn stop_recording(state: &Arc<AppState>, moments: bool, silent: bool) -> Response {
    let transaction_state = state.clone();
    let result = state.clone()
        .recorder_transaction(move |recorder| {
            // Режимы делят один конвейер. Остановка несовместимого режима —
            // no-op, и решение принимается под той же блокировкой, что и Stop.
            let blocked = if moments {
                *transaction_state.recording.read()
            } else {
                *transaction_state.replay.read()
            };
            if blocked {
                return Ok(None);
            }
            let Some(recorder) = recorder else {
                if moments {
                    *transaction_state.replay.write() = false;
                } else {
                    *transaction_state.recording.write() = false;
                }
                transaction_state.end_recording_clock();
                return Ok(None);
            };
            let outcome = recorder.request(kv_capture::recorder::Request::Stop)?;
            if moments {
                *transaction_state.replay.write() = false;
            } else {
                *transaction_state.recording.write() = false;
            }
            transaction_state.end_recording_clock();
            if moments {
                transaction_state.persist_replay_enabled(false);
            }
            Ok(Some(outcome))
        })
        .await;

    match result {
        Ok(None) => Response::Ok,
        Ok(Some(outcome)) if outcome.ok => {
            tracing::info!(сообщение = %outcome.message, "запись остановлена");
            if !moments {
                cleanup_capture_folder(state);
            }
            if !silent {
                if moments {
                    notify_user(state, TrayMessage::text(TrayKey::MomentsDisabled));
                } else if let Some(path) = outcome.file {
                    notify_user(
                        state,
                        TrayMessage::argument(TrayKey::RecordingSaved, file_label(&path)),
                    );
                }
            }
            Response::Ok
        }
        Ok(Some(outcome)) => Response::Error {
            message: outcome.message,
        },
        Err(e) => Response::Error {
            message: format!("запись не остановилась: {e:#}"),
        },
    }
}

/// Ставит запись на паузу или продолжает её.
async fn pause_recording(state: &Arc<AppState>, paused: bool) -> Response {
    if !*state.recording.read() {
        return Response::Error {
            message: "запись не идёт".to_string(),
        };
    }
    let commit_state = state.clone();
    match state.clone()
        .recorder_request(
            kv_capture::recorder::Request::Pause { paused },
            move |outcome| {
                if outcome.ok {
                    commit_state.set_recording_paused(paused);
                }
            },
        )
        .await
    {
        Ok(outcome) if outcome.ok => {
            tracing::info!(сообщение = %outcome.message, "пауза записи");
            Response::Ok
        }
        Ok(outcome) => Response::Error {
            message: outcome.message,
        },
        Err(e) => Response::Error {
            message: format!("пауза не переключилась: {e:#}"),
        },
    }
}

/// Сохраняет содержимое кольца в файл.
async fn save_moment(state: &Arc<AppState>, seconds: Option<u32>, highlight: bool) -> Response {
    match state.clone()
        .recorder_request(
            kv_capture::recorder::Request::SaveMoment {
                seconds,
                highlight,
            },
            |_| {},
        )
        .await
    {
        Ok(outcome) => match outcome.file {
            Some(path) => {
                tracing::info!(файл = %path.display(), "момент сохранён");
                let key = if highlight {
                    TrayKey::HighlightSavedFile
                } else {
                    TrayKey::MomentSavedFile
                };
                notify_user(state, TrayMessage::argument(key, file_label(&path)));
                cleanup_capture_folder(state);
                Response::Saved {
                    path: path.display().to_string(),
                    kind: kv_core::ipc::SavedKind::Moment,
                }
            }
            None => Response::Error {
                message: outcome.message,
            },
        },
        Err(e) => Response::Error {
            message: format!("момент не сохранён: {e:#}"),
        },
    }
}

/// Делает снимок экрана и сохраняет его в папку записей.
///
/// Пока идёт запись или моменты, кадр берётся из уже открытого захвата:
/// второй захват того же источника не нужен и может помешать. Без записи
/// открывается временный захват Windows Graphics Capture на один кадр.
async fn screenshot(state: &Arc<AppState>) -> Response {
    let config = state.config.read().clone();
    let dir = match kv_core::paths::captures_dir_in(&config.capture.folder) {
        Ok(dir) => dir,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Response::Error {
            message: format!("не удалось создать папку записей: {e}"),
        };
    }

    let transaction_state = state.clone();
    let frame = state.clone()
        .recorder_transaction(move |recorder| {
            // Live-режим и источник кадра выбираются под одной блокировкой:
            // start/stop не могут вклиниться между проверкой и захватом.
            let live = *transaction_state.recording.read() || *transaction_state.replay.read();
            if live {
                let recorder = recorder.context("запись активна, но конвейер не создан")?;
                let outcome = recorder.request(kv_capture::recorder::Request::Screenshot)?;
                if !outcome.ok {
                    anyhow::bail!("{}", outcome.message);
                }
                outcome.frame.context("не удалось получить кадр из записи")
            } else {
                capture_once(&config)
            }
        })
        .await;

    let frame = match frame {
        Ok(frame) => frame,
        Err(e) => {
            return Response::Error {
                message: format!("снимок не удался: {e:#}"),
            }
        }
    };

    let write_dir = dir.clone();
    let write = tokio::task::spawn_blocking(move || -> anyhow::Result<PathBuf> {
        let png = encode_png(&frame)?;
        write_screenshot_new(&write_dir, &png)
    })
    .await;
    let path = match write {
        Ok(result) => match result {
            Ok(path) => path,
            Err(e) => {
                return Response::Error {
                    message: format!("{e:#}"),
                }
            }
        },
        Err(e) => {
            return Response::Error {
                message: format!("задача сохранения снимка не завершилась: {e:#}"),
            };
        }
    };

    tracing::info!(файл = %path.display(), "снимок сохранён");
    cleanup_capture_folder(state);
    notify_user(
        state,
        TrayMessage::argument(TrayKey::ScreenshotSaved, file_label(&path)),
    );
    Response::Saved {
        path: path.display().to_string(),
        kind: SavedKind::Screenshot,
    }
}

async fn recording_preview(state: &Arc<AppState>) -> Response {
    let config = state.config.read().clone();
    let transaction_state = state.clone();
    let frame = state.clone()
        .recorder_transaction(move |recorder| {
            let live = *transaction_state.recording.read() || *transaction_state.replay.read();
            if live {
                let recorder = recorder.context("запись активна, но конвейер не создан")?;
                let outcome = recorder.request(kv_capture::recorder::Request::Screenshot)?;
                if !outcome.ok {
                    anyhow::bail!("{}", outcome.message);
                }
                outcome.frame.context("не удалось получить кадр из записи")
            } else {
                capture_once(&config)
            }
        })
        .await;
    let frame = match frame {
        Ok(frame) => frame,
        Err(problem) => {
            return Response::Error {
                message: format!("предпросмотр недоступен: {problem:#}"),
            }
        }
    };
    let encoded = tokio::task::spawn_blocking(move || {
        let frame = preview_frame(frame, 960);
        let width = frame.width;
        let height = frame.height;
        let png = encode_png(&frame)?;
        Ok::<_, anyhow::Error>((width, height, base64_encode(&png)))
    })
    .await;
    match encoded {
        Ok(Ok((width, height, png_base64))) => Response::RecordingPreview {
            png_base64,
            width,
            height,
        },
        Ok(Err(problem)) => Response::Error {
            message: format!("предпросмотр не закодирован: {problem:#}"),
        },
        Err(problem) => Response::Error {
            message: format!("задача предпросмотра не завершилась: {problem:#}"),
        },
    }
}

fn preview_frame(
    frame: kv_capture::wgc::Frame,
    max_width: u32,
) -> kv_capture::wgc::Frame {
    if frame.is_empty() || frame.width <= max_width {
        return frame;
    }
    let width = max_width.max(1);
    let height = ((u64::from(frame.height) * u64::from(width) / u64::from(frame.width)) as u32)
        .max(1);
    let mut pixels = Vec::with_capacity(usize::try_from(width).unwrap_or(0)
        * usize::try_from(height).unwrap_or(0)
        * 4);
    for y in 0..height {
        let source_y = u64::from(y) * u64::from(frame.height) / u64::from(height);
        for x in 0..width {
            let source_x = u64::from(x) * u64::from(frame.width) / u64::from(width);
            let source = ((source_y * u64::from(frame.width) + source_x) * 4) as usize;
            let end = source + 4;
            if let Some(pixel) = frame.pixels.get(source..end) {
                pixels.extend_from_slice(pixel);
            } else {
                pixels.extend_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    kv_capture::wgc::Frame {
        width,
        height,
        pixels,
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        output.push(TABLE[usize::from(a >> 2)] as char);
        output.push(TABLE[usize::from((a & 0x03) << 4 | b >> 4)] as char);
        if chunk.len() > 1 {
            output.push(TABLE[usize::from((b & 0x0f) << 2 | c >> 6)] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[usize::from(c & 0x3f)] as char);
        } else {
            output.push('=');
        }
    }
    output
}

/// Один кадр через временный захват Windows Graphics Capture.
///
/// Захват живёт в отдельном потоке со своей очередью сообщений: события
/// Windows Graphics Capture приходят через неё, и без разбора кадры не
/// появляются.
///
/// DLL-захват здесь не открывается: он нужен только внутри игры на
/// эксклюзивном полном экране, и снимок там возможен лишь во время записи.
fn capture_once(config: &Config) -> Result<kv_capture::wgc::Frame> {
    let settings = config.capture.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("kv-screenshot".to_string())
        .spawn(move || {
            let _ = sender.send(capture_frame(&settings));
        })
        .context("поток снимка не запустился")?;

    match receiver.recv_timeout(Duration::from_secs(4)) {
        Ok(result) => result,
        Err(_) => bail!("захват не ответил за отведённое время"),
    }
}

/// Открывает захват и ждёт один кадр, разбирая сообщения потока.
fn capture_frame(settings: &kv_core::config::CaptureConfig) -> Result<kv_capture::wgc::Frame> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    // SAFETY: COM инициализируется для этого потока; парный вызов ниже.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com.is_ok();
    let result = capture_frame_inner(settings);
    if com_initialized {
        // SAFETY: COM инициализирован этим вызовом.
        unsafe { CoUninitialize() };
    }
    result
}

fn capture_frame_inner(
    settings: &kv_core::config::CaptureConfig,
) -> Result<kv_capture::wgc::Frame> {
    use kv_capture::recorder::Target;
    use kv_capture::wgc::{Capture, Source};
    use std::time::Instant;

    let target = recording_target(settings).map_err(|message| anyhow::anyhow!(message))?;
    let capture = match target {
        Target::Desktop => {
            // Весь рабочий стол снимается как первый монитор: Windows не
            // отдаёт виртуальный экран через обычный путь.
            let monitor = kv_capture::monitor::primary()?;
            Capture::monitor_with(&monitor.device_name, settings.cursor)?
        }
        Target::Monitor(name) => Capture::monitor_with(&name, settings.cursor)?,
        Target::Window(title) => {
            let window = kv_capture::monitor::find_window(&title)?;
            Capture::open_with(Source::Window(window), settings.cursor)?
        }
        Target::Game { .. } => {
            bail!("снимок эксклюзивного полного экрана доступен только во время записи")
        }
    };

    // Первый кадр приходит не сразу после открытия захвата.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut problem = String::from("источник молчит");
    while Instant::now() < deadline {
        kv_core::messages::pump();
        match capture.next_frame(Duration::from_millis(20)) {
            Ok(frame) if !frame.is_empty() => return Ok(frame),
            Ok(_) => problem = "кадр пуст".to_string(),
            Err(e) => problem = format!("{e:#}"),
        }
    }
    bail!("кадр не получен: {problem}")
}

/// Кодирует кадр BGRA8 в PNG.
fn encode_png(frame: &kv_capture::wgc::Frame) -> Result<Vec<u8>> {
    let expected = (frame.width as usize) * (frame.height as usize) * 4;
    if frame.width == 0 || frame.height == 0 || frame.pixels.len() < expected {
        bail!("кадр пуст");
    }

    // PNG хранит RGBA: каналы переставляются, альфа делается непрозрачной.
    let mut rgba = vec![0u8; expected];
    for (dst, src) in rgba
        .chunks_exact_mut(4)
        .zip(frame.pixels[..expected].chunks_exact(4))
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().context("заголовок PNG не записан")?;
        writer
            .write_image_data(&rgba)
            .context("кадр не записан в PNG")?;
    }
    Ok(out)
}

/// Создаёт снимок эксклюзивно: одновременные запросы не перезаписывают друг друга.
fn write_screenshot_new(dir: &Path, png: &[u8]) -> Result<PathBuf> {
    let (year, month, day, hour, minute, second) = local_time();
    let base =
        format!("Kvant-screenshot-{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}");

    let mut index = 1u32;
    loop {
        let suffix = if index == 1 {
            String::new()
        } else {
            format!(" ({index})")
        };
        let path = dir.join(format!("{base}{suffix}.png"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(png)
                    .with_context(|| format!("не удалось сохранить снимок {}", path.display()))?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                index = index.saturating_add(1);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("не удалось создать снимок в {}", dir.display()));
            }
        }
    }
}

/// Локальное время: год, месяц, день, час, минута, секунда.
fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    // SAFETY: вызов только читает системные часы и возвращает структуру.
    let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (
        time.wYear,
        time.wMonth,
        time.wDay,
        time.wHour,
        time.wMinute,
        time.wSecond,
    )
}

/// Список файлов в папке записей, новые сверху.
pub(crate) fn cleanup_capture_folder(state: &Arc<AppState>) {
    let config = state.config.read().clone();
    if config.capture.max_folder_size_mb == 0 {
        return;
    }
    if let Err(problem) = enforce_capture_folder_limit(state) {
        tracing::warn!(error = %problem, "не удалось применить лимит папки записей");
    }
}

fn enforce_capture_folder_limit(state: &Arc<AppState>) -> Result<Vec<String>> {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    let config = state.config.read().clone();
    let dir = kv_core::paths::captures_dir_in(&config.capture.folder)?;
    let writing = state
        .recorder
        .read()
        .as_ref()
        .and_then(|recorder| recorder.active_file())
        .and_then(|path| path.file_name().map(|name| name.to_string_lossy().to_string()));
    enforce_capture_folder_limit_in(&dir, config.capture.max_folder_size_mb, writing.as_deref())
}

fn enforce_capture_folder_limit_in(
    dir: &Path,
    limit_mb: u32,
    writing: Option<&str>,
) -> Result<Vec<String>> {
    if limit_mb == 0 {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("не удалось прочитать папку записей"),
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if capture_kind(&name).is_none() || !is_managed_capture_name(&name) {
            continue;
        }
        files.push((
            name,
            entry.path(),
            metadata.len(),
            metadata.modified().unwrap_or(UNIX_EPOCH),
        ));
    }
    files.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.0.cmp(&b.0)));
    let limit = u64::from(limit_mb) * 1024 * 1024;
    let mut total = files.iter().fold(0u64, |total, file| total.saturating_add(file.2));
    let mut deleted = Vec::new();
    for (name, path, size, _) in files {
        if total <= limit {
            break;
        }
        if writing
            .map(|writing| same_capture_name(writing, &name))
            .unwrap_or(false)
        {
            continue;
        }
        delete_capture_file(&path, &path)?;
        total = total.saturating_sub(size);
        deleted.push(name);
    }
    Ok(deleted)
}

fn list_captures(state: &Arc<AppState>) -> Response {
    let folder = state.config.read().capture.folder.clone();
    let dir = match kv_core::paths::captures_dir_in(&folder) {
        Ok(dir) => dir,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };

    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        // Папку ещё не создавали: это пустая галерея, а не ошибка.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Response::Captures {
                captures: Vec::new(),
            };
        }
        Err(e) => {
            return Response::Error {
                message: format!("не удалось прочитать папку записей: {e}"),
            };
        }
    };

    let mut captures: Vec<CaptureEntry> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let name = entry.file_name().to_str()?.to_string();
            let kind = capture_kind(&name)?;
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            Some(CaptureEntry {
                name,
                kind,
                size: meta.len(),
                modified,
            })
        })
        .collect();

    // Новые сверху: пользователь ищет только что сохранённое.
    captures.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.name.cmp(&a.name))
    });
    Response::Captures { captures }
}

/// Открывает файл записи в программе по умолчанию.
fn open_capture(state: &Arc<AppState>, name: &str) -> Response {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    let result = (|| -> Result<()> {
        let path = capture_path(state, name)?;
        ensure_capture_not_writing(state, name)?;
        open_file(&path)
    })();
    display_result(result)
}

/// Удаляет файл записи.
fn delete_capture(state: &Arc<AppState>, name: &str) -> Response {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    let (candidate, path) = match capture_paths(state, name) {
        Ok(paths) => paths,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            };
        }
    };

    // Файл, в который идёт запись, удалять нельзя: писатель потеряет поток.
    if let Err(error) = ensure_capture_not_writing(state, name) {
        return Response::Error {
            message: format!("{error:#}"),
        };
    }

    match delete_capture_file(&candidate, &path) {
        Ok(()) => {
            tracing::info!(файл = %path.display(), "файл записи удалён");
            Response::Ok
        }
        Err(e) => Response::Error {
            message: format!("не удалось удалить файл: {e:#}"),
        },
    }
}

fn rename_capture(state: &Arc<AppState>, name: String, new_name: String) -> Response {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    let result = (|| -> Result<()> {
        let (_, path) = capture_paths(state, &name)?;
        ensure_capture_not_writing(state, &name)?;
        let new_name = capture_file_name(&new_name)?;
        let old_extension = path.extension().and_then(|part| part.to_str());
        let new_extension = Path::new(new_name).extension().and_then(|part| part.to_str());
        if old_extension
            .map(|extension| extension.eq_ignore_ascii_case(new_extension.unwrap_or_default()))
            != Some(true)
        {
            bail!("при переименовании нужно сохранить расширение файла");
        }
        let parent = path.parent().context("у файла записи нет папки")?;
        let destination = parent.join(new_name);
        if destination.exists() {
            bail!("файл с таким именем уже существует");
        }
        if let Some(active) = active_capture_file_name(state) {
            if destination
                .file_name()
                .and_then(|part| part.to_str())
                .map(|name| same_capture_name(name, &active))
                .unwrap_or(false)
            {
                bail!("это имя занято текущей записью");
            }
        }
        rename_capture_file(&path, &destination)
            .context("не удалось переименовать файл записи")?;
        Ok(())
    })();
    display_result(result)
}

fn share_capture(state: &Arc<AppState>, name: String) -> Response {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    let result = (|| -> Result<()> {
        let path = capture_path(state, &name)?;
        ensure_capture_not_writing(state, &name)?;
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .context("не удалось открыть файл в Проводнике")?;
        Ok(())
    })();
    display_result(result)
}

async fn trim_capture(
    state: &Arc<AppState>,
    name: String,
    start_seconds: f64,
    end_seconds: f64,
) -> Response {
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        trim_capture_inner(&worker_state, name, start_seconds, end_seconds)
    })
    .await
    .context("задача обрезки не завершилась")
    .and_then(|result| result);
    match result {
        Ok((path, summary)) => {
            cleanup_capture_folder(state);
            Response::CaptureTrimmed {
                path: path.display().to_string(),
                actual_start_seconds: summary.actual_start_seconds,
                actual_end_seconds: summary.actual_end_seconds,
            }
        }
        Err(problem) => Response::Error {
            message: format!("обрезка не удалась: {problem:#}"),
        },
    }
}

fn trim_capture_inner(
    state: &Arc<AppState>,
    name: String,
    start_seconds: f64,
    end_seconds: f64,
) -> Result<(PathBuf, kv_capture::mp4::TrimSummary)> {
    let lifecycle = state.recorder.read().as_ref().map(|recorder| recorder.lifecycle());
    let _guard = lifecycle.as_ref().map(|lock| lock.lock());
    if capture_kind(&name) != Some(CaptureKind::Video) {
        bail!("обрезка поддерживается только для MP4");
    }
    let path = capture_path(state, &name)?;
    ensure_capture_not_writing(state, &name)?;
    let parent = path.parent().context("у файла записи нет папки")?.to_path_buf();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().chars().take(100).collect::<String>())
        .unwrap_or_else(|| "Kvant".to_string());
    let nonce = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut suffix = 0u64;
    let output = loop {
        let suffix_part = if suffix == 0 {
            String::new()
        } else {
            format!("-{suffix}")
        };
        let candidate = parent.join(format!(
            "{stem}-trim-{}-{nonce}{suffix_part}.mp4",
            std::process::id()
        ));
        if !candidate.exists() {
            break candidate;
        }
        suffix += 1;
    };
    let summary = kv_capture::mp4::trim_file(&path, &output, start_seconds, end_seconds)?;
    Ok((output, summary))
}

fn active_capture_file_name(state: &Arc<AppState>) -> Option<String> {
    state
        .recorder
        .read()
        .as_ref()
        .and_then(|recorder| recorder.active_file())?
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
}

fn ensure_capture_not_writing(state: &Arc<AppState>, raw_name: &str) -> Result<()> {
    let name = capture_file_name(raw_name)?;
    if active_capture_file_name(state)
        .as_deref()
        .map(|active| same_capture_name(active, name))
        .unwrap_or(false)
    {
        bail!("этот файл сейчас записывается — сначала остановите запись");
    }
    Ok(())
}

fn same_capture_name(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

/// Что это за файл — по расширению.
fn capture_kind(name: &str) -> Option<CaptureKind> {
    let extension = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" => Some(CaptureKind::Image),
        "mp4" => Some(CaptureKind::Video),
        _ => None,
    }
}

/// Автоочистка не трогает личные файлы из пользовательской папки.
fn is_managed_capture_name(name: &str) -> bool {
    name.starts_with("Kvant-screenshot-")
        || name.starts_with("Kvant-момент-")
        || name.starts_with("Kvant-highlight-")
        || name.starts_with("Kvant ")
}

/// Проверяет имя файла из запроса окна.
///
/// Окно присылает имя, а не путь: иначе запросом можно было бы открыть или
/// удалить любой файл на диске.
fn capture_file_name(raw: &str) -> Result<&str> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 200 {
        bail!("некорректное имя файла");
    }
    if name.contains("..") || name.contains(['/', '\\', ':', '\0']) {
        bail!("имя файла не должно содержать путь");
    }
    let path = Path::new(name);
    if path.components().count() != 1
        || path.file_name().and_then(|part| part.to_str()) != Some(name)
    {
        bail!("некорректное имя файла");
    }
    if capture_kind(name).is_none() {
        bail!("неподдерживаемый тип файла");
    }
    Ok(name)
}

/// Путь к файлу записи: только внутри папки записей.
fn capture_paths(state: &Arc<AppState>, raw: &str) -> Result<(PathBuf, PathBuf)> {
    let name = capture_file_name(raw)?;
    let folder = state.config.read().capture.folder.clone();
    let dir = kv_core::paths::captures_dir_in(&folder)?;
    let candidate = dir.join(name);

    // Символическая ссылка внутри папки не должна вывести за её пределы.
    let dir = std::fs::canonicalize(&dir).context("папка записей не найдена")?;
    let canonical =
        std::fs::canonicalize(&candidate).with_context(|| format!("файл «{name}» не найден"))?;
    if !canonical.starts_with(&dir) {
        bail!("файл лежит вне папки записей");
    }
    Ok((candidate, canonical))
}

fn capture_path(state: &Arc<AppState>, raw: &str) -> Result<PathBuf> {
    capture_paths(state, raw).map(|(_, canonical)| canonical)
}

#[cfg(windows)]
fn rename_capture_file(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    use windows::core::PCWSTR;

    let source: Vec<u16> = source.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: пути живут до вызова; флаг 0 запрещает замену существующего файла.
    unsafe { MoveFileExW(PCWSTR(source.as_ptr()), PCWSTR(destination.as_ptr()), MOVE_FILE_FLAGS(0)) }
        .context("MoveFileExW отказал в переименовании без замены")
}

#[cfg(windows)]
fn delete_capture_file(candidate: &Path, expected: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileDispositionInfo, GetFinalPathNameByHandleW, SetFileInformationByHandle,
        DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GETFINALPATHNAMEBYHANDLE_FLAGS,
        OPEN_EXISTING,
    };

    let expected = std::fs::canonicalize(expected).context("файл галереи не найден")?;
    let wide: Vec<u16> = candidate
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: путь живёт до конца вызова, режим совместного доступа разрешает
    // чтение и удаление, но не подмену самого открытого файла.
    let handle = unsafe {
        CreateFileW(
            windows::core::PCWSTR(wide.as_ptr()),
            DELETE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .context("не удалось открыть файл галереи для удаления")?;

    let mut final_path = vec![0u16; 32_768];
    // SAFETY: дескриптор открыт, буфер и его длина действительны.
    let length = unsafe {
        GetFinalPathNameByHandleW(handle, &mut final_path, GETFINALPATHNAMEBYHANDLE_FLAGS(0))
    };
    if length == 0 || length as usize >= final_path.len() {
        unsafe {
            let _ = CloseHandle(handle);
        }
        bail!("не удалось проверить окончательный путь файла галереи");
    }
    let actual = String::from_utf16_lossy(&final_path[..length as usize]);
    if !actual.eq_ignore_ascii_case(&expected.to_string_lossy()) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        bail!("файл галереи был заменён между проверкой и удалением");
    }

    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: дескриптор открыт на удаление, структура и размер соответствуют API.
    let result = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    result.context("не удалось удалить файл галереи")
}

/// Открывает файл программой, назначенной в Windows по умолчанию.
fn open_file(path: &Path) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation = HSTRING::from("open");
    let target = HSTRING::from(path.as_os_str().to_string_lossy().as_ref());
    // SAFETY: строки живут до конца вызова, окно-владелец не нужно.
    let result = unsafe { ShellExecuteW(None, &operation, &target, None, None, SW_SHOWNORMAL) };
    if result.0 as isize <= 32 {
        bail!("не удалось открыть файл {}", path.display());
    }
    Ok(())
}

/// Профиль драйвера по имени; `None` — общие настройки системы.
fn nvidia_target(drs: &Drs, name: Option<&str>) -> Result<DrsProfile> {
    match name {
        None => drs.base(),
        Some(name) => drs
            .find(name)?
            .ok_or_else(|| anyhow::anyhow!("профиль «{name}» не найден в драйвере")),
    }
}

/// Настройки драйвера для выбранного профиля.
fn nvidia_settings(profile: Option<String>) -> Response {
    // Панель драйвера — чужая библиотека: ошибка в разборе её данных не
    // должна ронять агент. Ловим панику и отдаём обычную ошибку окну.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (|| -> Result<Response> {
            let drs = Drs::open()?;
            let target = nvidia_target(&drs, profile.as_deref())?;
            // У общих настроек списка приложений нет: он принадлежит профилю.
            let apps = if profile.is_some() {
                drs.apps(target)
            } else {
                Vec::new()
            };
            Ok(Response::Nvidia(Box::new(NvidiaView {
                profile,
                apps,
                settings: drs.panel(target),
            })))
        })()
    }));

    match result {
        Ok(Ok(response)) => response,
        Ok(Err(problem)) => Response::Error {
            message: format!("{problem:#}"),
        },
        Err(_) => Response::Error {
            message: "панель NVIDIA неожиданно завершилась — откройте вкладку ещё раз".to_string(),
        },
    }
}

/// Профиль драйвера по имени исполняемого файла игры.
///
/// Это точный поиск, а не перебор названий: драйвер сам знает, к какому
/// профилю привязан `game.exe`.
fn find_nvidia_profile(exe: &str) -> Response {
    let result = (|| -> Result<Response> {
        let exe = exe.trim();
        if exe.is_empty() {
            bail!("не указан исполняемый файл игры");
        }
        let drs = Drs::open()?;
        let Some(profile) = drs.find_app(exe)? else {
            return Ok(Response::NvidiaProfiles {
                profiles: Vec::new(),
            });
        };
        let (name, apps) = drs
            .info(profile)
            .ok_or_else(|| anyhow::anyhow!("не удалось прочитать профиль «{exe}»"))?;
        Ok(Response::NvidiaProfiles {
            profiles: vec![NvidiaProfileEntry { name, apps }],
        })
    })();

    match result {
        Ok(response) => response,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

fn nvidia_apps() -> Response {
    Response::NvidiaApps {
        apps: crate::nvapps::list(),
    }
}

fn remove_nvidia_app(id: &str) -> Response {
    match crate::nvapps::remove(id) {
        Ok(message) => {
            tracing::info!(%message, "удаление приложения NVIDIA");
            Response::Ok
        }
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

/// Подключённые мониторы и режимы.
fn displays() -> Response {
    match crate::display::list() {
        Ok(displays) => Response::Displays { displays },
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

/// Звуковые устройства для выбора в настройках записи.
///
/// Отказ перечисления не ошибка: устройство по умолчанию остаётся, а
/// список просто пуст. Причина уходит в журнал.
fn audio_devices() -> Response {
    use kv_capture::audio::{self, Source};
    let list = |source: Source| -> Vec<kv_core::ipc::AudioDevice> {
        match audio::devices(source) {
            Ok(devices) => devices
                .into_iter()
                .map(|d| kv_core::ipc::AudioDevice {
                    id: d.id,
                    name: d.name,
                })
                .collect(),
            Err(e) => {
                tracing::warn!(
                    source = source.title(),
                    error = %e,
                    "не удалось перечислить звуковые устройства"
                );
                Vec::new()
            }
        }
    };
    Response::AudioDevices {
        system: list(Source::System),
        microphone: list(Source::Microphone),
    }
}

fn audio_levels(state: &Arc<AppState>) -> Response {
    Response::AudioLevels {
        levels: state
            .recorder
            .read()
            .as_ref()
            .map(|recorder| recorder.audio_levels())
            .unwrap_or_default(),
    }
}

/// Смена разрешения, частоты и ориентации.
fn apply_display_mode(
    state: &Arc<AppState>,
    device: String,
    width: u32,
    height: u32,
    refresh: u32,
    orientation: u32,
) -> Response {
    display_change(state, &device, || {
        crate::display::apply_mode(&device, width, height, refresh, orientation)
    })
}

/// Глубина, формат и диапазон цвета NVIDIA.
fn set_display_color(state: &Arc<AppState>, device: String, depth: u32, format: u32, range: u32) -> Response {
    display_change(state, &device, || {
        crate::display::set_color(&device, depth, format, range)
    })
}

/// Яркость, контраст и гамма.
fn set_display_gamma(
    state: &Arc<AppState>,
    device: String,
    brightness: i32,
    contrast: i32,
    gamma: f32,
) -> Response {
    display_change(state, &device, || {
        crate::display::apply_gamma(&device, brightness, contrast, gamma)
    })
}

/// HDR монитора.
fn set_display_hdr(state: &Arc<AppState>, device: String, enabled: bool) -> Response {
    display_change(state, &device, || crate::display::set_hdr(&device, enabled))
}

fn set_display_scaling(state: &Arc<AppState>, device: String, scaling: u32) -> Response {
    display_change(state, &device, || crate::display::set_scaling(&device, scaling))
}

fn display_change(
    state: &Arc<AppState>,
    device: &str,
    action: impl FnOnce() -> Result<()>,
) -> Response {
    let mut watchdog = state.display_watchdog.lock();
    if watchdog.is_some() {
        return Response::Error {
            message: "предыдущее изменение дисплея ещё не подтверждено".into(),
        };
    }
    let snapshot = match crate::display::snapshot(device) {
        Ok(snapshot) => snapshot,
        Err(problem) => {
            return Response::Error {
                message: format!("не удалось сделать снимок дисплея: {problem:#}"),
            }
        }
    };
    *watchdog = Some(crate::display::DisplayWatchdog::new(snapshot));

    let result = action();
    if let Err(problem) = &result {
        if let Err(rollback) = restore_pending_display(&mut watchdog) {
            return Response::Error {
                message: format!("{problem:#}; {rollback:#}"),
            };
        }
    }
    display_result(result)
}

pub(crate) fn restore_pending_display(
    watchdog: &mut Option<crate::display::DisplayWatchdog>,
) -> Result<()> {
    let Some(current) = watchdog.take() else {
        return Ok(());
    };
    if let Err(problem) = crate::display::restore(&current.snapshot) {
        *watchdog = Some(crate::display::DisplayWatchdog {
            snapshot: current.snapshot,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(1),
        });
        return Err(problem);
    }
    Ok(())
}

fn keep_display_changes(state: &Arc<AppState>) -> Response {
    state.display_watchdog.lock().take();
    Response::DisplayConfirmation { pending: false }
}

fn revert_display_changes(state: &Arc<AppState>) -> Response {
    let mut watchdog = state.display_watchdog.lock();
    match restore_pending_display(&mut watchdog) {
        Ok(()) => Response::DisplayConfirmation { pending: false },
        Err(problem) => display_result(Err(problem)),
    }
}

/// Запуск CRU и его служебных утилит.
fn open_display_tool(tool: String) -> Response {
    display_result(crate::display::open_tool(&tool))
}

fn display_result(result: Result<()>) -> Response {
    match result {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

/// Названия игр для выбора, в каких включать моменты.
///
/// Список собирается без поиска exe: в него входят игры из лаунчеров,
/// профили записи и уже выключенные игры — последние нужны, чтобы
/// исключение можно было снять.
fn replay_games(state: &Arc<AppState>) -> Response {
    let mut titles = crate::games::installed_titles();
    {
        let config = state.config.read();
        titles.extend(config.games.iter().map(|game| game.title.clone()));
        titles.extend(config.replay.excluded_games.iter().cloned());
    }

    let mut seen = std::collections::HashSet::new();
    let mut games: Vec<String> = titles
        .into_iter()
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
        .filter(|title| seen.insert(title.to_lowercase()))
        .collect();
    games.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));

    Response::ReplayGames { games }
}

fn installed_games() -> Response {
    let mut games = crate::games::installed();

    for game in &mut games {
        game.gpu_preference = crate::gpu_preference::get(Path::new(&game.executable_path))
            .unwrap_or_default();
    }

    // Профиль ищется сразу: иначе пользователь открывает игру, чтобы узнать,
    // есть ли он, и возвращается назад. Если NVAPI недоступен, список игр
    // всё равно отдаётся, просто без отметок.
    if let Ok(drs) = Drs::open() {
        for game in &mut games {
            if let Ok(profile) = drs.find_app(&game.exe) {
                game.profile = profile.and_then(|p| drs.info(p)).map(|(name, _)| name);
                game.profile_known = true;
            }
        }
    }

    Response::InstalledGames { games }
}

fn set_game_gpu_preference(path: String, preference: kv_core::ipc::GpuPreference) -> Response {
    match crate::gpu_preference::set(Path::new(&path), preference) {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("не удалось выбрать GPU для игры: {problem:#}"),
        },
    }
}

/// Поиск профилей по части имени.
///
/// Профилей в базе драйвера тысячи, и отдавать их все окну незачем: оно
/// показывает только то, что пользователь ищет.
fn search_nvidia_profiles(query: &str, limit: u32) -> Response {
    let result = (|| -> Result<Response> {
        let drs = Drs::open()?;
        let needle = query.trim().to_lowercase();
        let limit = limit.clamp(1, 200) as usize;

        let mut profiles = Vec::new();
        for (name, apps) in drs.profiles() {
            if profiles.len() >= limit {
                break;
            }
            if needle.is_empty() || name.to_lowercase().contains(&needle) {
                profiles.push(NvidiaProfileEntry { name, apps });
            }
        }
        Ok(Response::NvidiaProfiles { profiles })
    })();

    match result {
        Ok(response) => response,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

static DRS_WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Меняет настройку драйвера.
fn set_nvidia_setting(profile: Option<String>, key: String, value: Option<u32>) -> Response {
    let result = (|| -> Result<()> {
        let _write = DRS_WRITE_LOCK.lock();
        let drs = Drs::open()?;
        let (id, value) = match drs::catalog().iter().find(|spec| spec.key == key) {
            Some(spec) => {
                let value = match value {
                    // `None` — сброс: профиль снова берёт значение драйвера.
                    None => None,
                    Some(value) if spec.options.is_empty() => Some(value.clamp(spec.min, spec.max)),
                    Some(value) => {
                        if !spec.options.iter().any(|option| option.value == value) {
                            bail!("недопустимое значение для настройки «{key}»: {value}");
                        }
                        Some(value)
                    }
                };
                (spec.id, value)
            }
            // Настройка из «Прочего»: драйвер сам сообщил её идентификатор,
            // допустимых значений у нас нет, поэтому принимаем любое число.
            None => match drs::extra_setting_id(&key) {
                Some(id) => {
                    if !drs.is_dword_setting(id)? {
                        bail!("настройка 0x{id:08x} недоступна или не является DWORD");
                    }
                    (id, value)
                }
                None => bail!("неизвестная настройка «{key}»"),
            },
        };

        let target = nvidia_target(&drs, profile.as_deref())?;
        match value {
            Some(value) => drs.set_u32(target, id, value)?,
            None => drs.reset_u32(target, id)?,
        }
        drs.save()?;
        Ok(())
    })();

    match result {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

fn apply_nvidia_preset(
    profile: Option<String>,
    preset: kv_core::ipc::NvidiaPreset,
) -> Response {
    let result = (|| -> Result<()> {
        let _write = DRS_WRITE_LOCK.lock();
        let drs = Drs::open()?;
        let target = nvidia_target(&drs, profile.as_deref())?;
        drs.apply_preset(target, preset)
    })();
    match result {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("пресет не применён: {problem:#}"),
        },
    }
}

/// Создаёт профиль драйвера для игры.
fn create_nvidia_profile(name: String, exe: String) -> Response {
    let result = (|| -> Result<()> {
        let _write = DRS_WRITE_LOCK.lock();
        let name = name.trim();
        let exe = exe.trim();
        if name.is_empty() {
            bail!("не указано имя профиля");
        }
        if exe.is_empty() {
            bail!("не указан исполняемый файл игры");
        }
        if exe.contains(['\\', '/', ':']) {
            bail!("нужно имя файла без пути, например game.exe");
        }

        let drs = Drs::open()?;
        if drs.find(name)?.is_some() {
            bail!("профиль «{name}» уже существует");
        }
        if let Some(existing) = drs.find_app(exe)? {
            let owner = drs.info(existing).map(|info| info.0).unwrap_or_default();
            bail!("«{exe}» уже привязан к профилю «{owner}»");
        }

        drs.create(name, exe)?;
        drs.save()?;
        Ok(())
    })();

    match result {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

/// Удаляет профиль драйвера.
fn delete_nvidia_profile(name: &str) -> Response {
    let result = (|| -> Result<()> {
        let _write = DRS_WRITE_LOCK.lock();
        let drs = Drs::open()?;
        let profile = drs
            .find(name)?
            .ok_or_else(|| anyhow::anyhow!("профиль «{name}» не найден"))?;
        drs.delete(profile)?;
        drs.save()?;
        Ok(())
    })();

    match result {
        Ok(()) => Response::Ok,
        Err(problem) => Response::Error {
            message: format!("{problem:#}"),
        },
    }
}

/// Выгружает управляемые профили DRS в JSON.
fn export_drs_snapshot() -> Response {
    let result = (|| -> Result<String> {
        let _write = DRS_WRITE_LOCK.lock();
        let drs = Drs::open()?;
        drs.export_snapshot()?.to_json()
    })();
    match result {
        Ok(json) => Response::DrsSnapshot { json },
        Err(problem) => Response::Error {
            message: format!("не удалось сохранить резервную копию DRS: {problem:#}"),
        },
    }
}

/// Восстанавливает DRS из проверенного JSON-снимка.
fn restore_drs_snapshot(json: String) -> Response {
    let result = (|| -> Result<kv_nvapi::drs::RestoreSummary> {
        let snapshot = DrsSnapshot::from_json(json.as_bytes())?;
        let _write = DRS_WRITE_LOCK.lock();
        let drs = Drs::open()?;
        drs.restore_snapshot(&snapshot)
    })();
    match result {
        Ok(summary) => Response::DrsRestored {
            profiles: summary.profiles,
            settings: summary.settings,
            created_profiles: summary.created_profiles,
            deleted_profiles: summary.deleted_profiles,
        },
        Err(problem) => Response::Error {
            message: format!("не удалось восстановить резервную копию DRS: {problem:#}"),
        },
    }
}

/// Маршрутизирует запрос в обработчик.
pub async fn dispatch(state: &Arc<AppState>, request: Request) -> Response {
    match request {
        Request::GetState => snapshot(state),
        Request::GetConfig => Response::Config(Box::new(state.config.read().clone())),
        Request::Diagnostics => Response::Diagnostics {
            report: crate::diagnostics::report(state),
        },

        Request::SetConfig { config } => set_config(state, config).await,
        Request::PatchConfig { patch } => patch_config(state, *patch).await,

        Request::RefreshDrivers => refresh_drivers(state).await,
        Request::DownloadDriver { version } => crate::service::download(state, version).await,
        Request::InstallDriver { version, profile } => {
            crate::service::install(state, version, profile).await
        }
        Request::Components { version } => components(state, version),
        Request::GetCustomizations => customizations(state),
        Request::CancelDriverOp => {
            if state.cancel_operation() {
                Response::Ok
            } else {
                Response::Error {
                    message: "нечего отменять".into(),
                }
            }
        }
        Request::ClearDriverCache => crate::service::clear_cache(state).await,
        Request::GetProgress => match state.progress.read().clone() {
            Some(progress) => Response::Progress(Box::new(progress)),
            None => Response::Ok,
        },
        Request::DeleteDownload { version } => {
            if state.operation.read().is_some() {
                Response::Error {
                    message: "нельзя удалять установщик во время операции".into(),
                }
            } else {
                crate::service::delete_download(&version)
            }
        }
        Request::OptimizeDriver { version } => {
            let reference = DriverRef {
                version,
                catalog_id: None,
                channel: kv_core::config::DriverChannel::GameReady,
            };
            crate::service::optimize(state, reference).await
        }

        Request::GetNvidia { profile } => nvidia_settings(profile),
        Request::FindNvidiaProfile { exe } => find_nvidia_profile(&exe),
        Request::SearchNvidiaProfiles { query, limit } => search_nvidia_profiles(&query, limit),
        Request::GetNvidiaApps => nvidia_apps(),
        Request::RemoveNvidiaApp { id } => remove_nvidia_app(&id),
        Request::GetInstalledGames => installed_games(),
        Request::SetGameGpuPreference { path, preference } => {
            set_game_gpu_preference(path, preference)
        }
        Request::GetReplayGames => replay_games(state),
        Request::ListAudioDevices => audio_devices(),
        Request::GetAudioLevels => audio_levels(state),
        Request::SetNvidiaSetting {
            profile,
            key,
            value,
        } => set_nvidia_setting(profile, key, value),
        Request::ApplyNvidiaPreset { profile, preset } => {
            apply_nvidia_preset(profile, preset)
        }
        Request::CreateNvidiaProfile { name, exe } => create_nvidia_profile(name, exe),
        Request::DeleteNvidiaProfile { name } => delete_nvidia_profile(&name),
        Request::ExportDrsSnapshot => export_drs_snapshot(),
        Request::RestoreDrsSnapshot { json } => restore_drs_snapshot(json),

        Request::GetDisplays => displays(),
        Request::ApplyDisplayMode {
            device,
            width,
            height,
            refresh,
            orientation,
        } => apply_display_mode(state, device, width, height, refresh, orientation),
        Request::SetDisplayScaling { device, scaling } => {
            set_display_scaling(state, device, scaling)
        }
        Request::SetDisplayColor {
            device,
            depth,
            format,
            range,
        } => set_display_color(state, device, depth, format, range),
        Request::SetDisplayGamma {
            device,
            brightness,
            contrast,
            gamma,
        } => set_display_gamma(state, device, brightness, contrast, gamma),
        Request::SetDisplayHdr { device, enabled } => set_display_hdr(state, device, enabled),
        Request::OpenDisplayTool { tool } => open_display_tool(tool),
        Request::KeepDisplayChanges => keep_display_changes(state),
        Request::RevertDisplayChanges => revert_display_changes(state),

        Request::SetRecording { active, hook } => {
            if active {
                start_recording(state, false, false, hook.unwrap_or(false)).await
            } else {
                stop_recording(state, false, false).await
            }
        }
        Request::SetRecordingPaused { paused } => pause_recording(state, paused).await,
        Request::SetReplay {
            active,
            silent,
            hook,
        } => {
            let response = if active {
                start_recording(state, true, silent, hook.unwrap_or(false)).await
            } else {
                stop_recording(state, true, silent).await
            };
            response
        }
        Request::SaveMoment { seconds } => save_moment(state, seconds, false).await,
        Request::SaveHighlight { seconds } => {
            save_moment(state, Some(seconds.clamp(1, 3600)), true).await
        }
        Request::Screenshot => screenshot(state).await,
        Request::RecordingPreview => recording_preview(state).await,
        Request::TestPushToTalk => {
            let config = state.config.read();
            let key = kv_core::hotkey::parse_ptt_key(&config.capture.ptt_key.binding).unwrap_or(0);
            Response::PttTest {
                binding: config.capture.ptt_key.binding.clone(),
                configured: key != 0,
                pressed: key != 0 && kv_capture::audio::ptt_key_down(key),
            }
        }
        Request::ListCaptures => list_captures(state),
        Request::OpenCapture { name } => open_capture(state, &name),
        Request::DeleteCapture { name } => delete_capture(state, &name),
        Request::RenameCapture { name, new_name } => rename_capture(state, name, new_name),
        Request::ShareCapture { name } => share_capture(state, name),
        Request::TrimCapture {
            name,
            start_seconds,
            end_seconds,
        } => trim_capture(state, name, start_seconds, end_seconds).await,
        Request::OpenCapturesFolder => {
            let folder = state.config.read().capture.folder.clone();
            let dir = match kv_core::paths::captures_dir_in(&folder) {
                Ok(d) => d,
                Err(e) => {
                    return Response::Error {
                        message: format!("{e:#}"),
                    }
                }
            };
            if std::fs::create_dir_all(&dir).is_err() {
                return Response::Error {
                    message: "не удалось создать папку для записей".into(),
                };
            }
            crate::service::open_folder(&dir)
        }
        Request::OpenLogFolder => match kv_core::paths::log_file() {
            Ok(file) => match file.parent() {
                Some(dir) => crate::service::open_folder(dir),
                None => Response::Error {
                    message: "у журнала нет папки".into(),
                },
            },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },

        Request::SetBigOverlay { visible } => {
            *state.big_overlay.write() = visible;
            Response::Ok
        }
        Request::SetOverlay { visible } => {
            *state.overlay_visible.write() = visible;

            // Окно оверлея одно на агента: его показывают и прячут, а не
            // создают заново.
            if let Some(window) = state.overlay.read().clone() {
                window.set_visible(visible);
            }

            Response::Ok
        }
        Request::RegisterHotkeys => {
            // Хоткеи перерегистрируются на ходу: перебитое сочетание должно
            // заработать сразу, а не после перезапуска агента.
            let config = state.config.read().hotkeys.clone();
            let _ = state.hotkey_config.send(config);
            Response::Ok
        }

        Request::RestartAgent => {
            let _ = state.save_config();
            Response::Ok
        }
        Request::CheckAppUpdate => crate::update::check(state).await,
        Request::DownloadAppUpdate => crate::update::download(state).await,
        Request::InstallAppUpdate => crate::update::install(state).await,
        Request::Quit => {
            let _ = state.save_config();
            // Выход закрывает программу целиком: окно без агента
            // бесполезно.
            crate::close_ui();
            crate::shutdown_requested();
            Response::Ok
        }
    }
}

/// Полная картина состояния.
fn snapshot(state: &Arc<AppState>) -> Response {
    let recording = *state.recording.read();
    let recording_paused = recording && state.recording_is_paused();
    let recording_seconds = if recording {
        state.recording_elapsed()
    } else {
        0
    };
    let recording_file = state
        .recorder
        .read()
        .as_ref()
        .and_then(|recorder| recorder.current_file())
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .unwrap_or_default();

    // Список «готов к установке» строится только поверх реально скачанных
    // установщиков: рабочий каталог мог остаться от прошлой установки.
    let downloaded = crate::service::downloaded_versions(state);
    let optimized = optimized_versions(state, &downloaded);

    Response::State(Box::new(State {
        version: env!("CARGO_PKG_VERSION").to_string(),
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        config: state.config.read().clone(),
        gpu: state.gpu.read().clone(),
        installed_driver: state.installed.read().clone(),
        recording,
        recording_paused,
        recording_seconds,
        recording_file,
        replay_enabled: *state.replay.read(),
        replay_seconds_available: 0.0,
        overlay_visible: *state.overlay_visible.read(),
        big_overlay: *state.big_overlay.read(),
        telemetry: state.telemetry.read().clone(),
        frame_stats: state.frame_stats.read().clone(),
        audio_levels: state
            .recorder
            .read()
            .as_ref()
            .map(|recorder| recorder.audio_levels())
            .unwrap_or_default(),
        foreground_title: crate::foreground_title(),
        downloaded,
        optimized,
        progress: state.progress.read().clone(),
        advice: recording_advice(state),
        captures_dir: captures_folder(state),
        monitors: crate::overlay::monitors(),
        hotkeys: state.hotkeys_status.read().clone(),
        app_update: state.app_update.read().clone(),
        anticheat: crate::running_game()
            .and_then(|(pid, _)| match crate::anticheat::for_process(pid) {
                Ok(name) => name,
                Err(_) => crate::anticheat::running(),
            })
            .or_else(crate::anticheat::running),
        hook_ready: kv_capture::hook::locate_dll().is_some(),
        exclusive_fullscreen: crate::fullscreen_app(),
    }))
}

/// Папка, куда агент складывает записи.
fn captures_folder(state: &Arc<AppState>) -> String {
    let folder = state.config.read().capture.folder.clone();
    kv_core::paths::captures_dir_in(&folder)
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// Версии, чей установщик уже распакован и очищен от лишнего.
///
/// Проверяется по отметке в рабочем каталоге: там записано, каким профилем
/// обработан пакет. Если профиль поменялся, пакет надо готовить заново.
fn optimized_versions(state: &Arc<AppState>, downloaded: &[String]) -> Vec<String> {
    let Ok(workdir) = kv_core::paths::driver_workdir() else {
        return Vec::new();
    };

    let config = state.config.read().clone();
    let preset = crate::service::preset_for(&config);
    let extra = crate::service::extra_removals(&config, &None);
    let tweaks = crate::service::enabled_tweaks(&config);
    let key =
        kv_driver::install::profile_key(preset, &extra, &tweaks, &config.driver.keep_components);

    let Ok(entries) = std::fs::read_dir(&workdir) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter(|entry| kv_driver::install::is_ready(&entry.path(), &key))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        // Без скачанного установщика пакет нельзя установить: показывать
        // его готовым значит обещать действие, которого не будет.
        .filter(|version| downloaded.iter().any(|found| found == version))
        .collect()
}

/// Рекомендации по записи под эту систему.
///
/// Считаются по видеокарте, числу ядер и разрешению: у мощной машины и
/// значения должны быть другими.
fn recording_advice(state: &Arc<AppState>) -> Option<kv_core::advice::Advice> {
    let gpu = {
        let cards = state.gpu.read();
        cards
            .iter()
            .find(|card| !card.is_integrated)
            .or_else(|| cards.first())
            .map(|card| card.name.clone())
    };

    let threads = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(0);

    let capture = state.config.read().capture.clone();
    let (width, height) = if capture.target_width > 0 && capture.target_height > 0 {
        (capture.target_width, capture.target_height)
    } else {
        let (w, h) = screen_size();
        if w == 0 || h == 0 {
            (1920, 1080)
        } else {
            (w, h)
        }
    };

    Some(kv_core::advice::recommend(
        gpu.as_deref(),
        threads,
        width,
        height,
    ))
}

/// Разрешение экрана.
///
/// Запись по умолчанию идёт в родном разрешении источника, и для
/// рекомендации по битрейту нужно знать, какое оно.
fn screen_size() -> (u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    // SAFETY: запрос метрик окна ничего не меняет и не требует буферов.
    unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN).max(0) as u32,
            GetSystemMetrics(SM_CYSCREEN).max(0) as u32,
        )
    }
}

/// Полная замена конфига.
async fn set_config(state: &Arc<AppState>, config: Box<Config>) -> Response {
    let _transaction = state.config_transaction.lock();
    let previous = state.config.read().clone();
    let next = *config;
    let autostart_changed = previous.general.autostart != next.general.autostart;

    if autostart_changed {
        if let Err(e) = crate::autostart::set_enabled(next.general.autostart) {
            return Response::Error {
                message: format!("настройка автозапуска не применилась: {e:#}"),
            };
        }
    }

    *state.config.write() = next.clone();
    if let Err(e) = state.save_config() {
        if autostart_changed {
            if let Err(rollback) = crate::autostart::set_enabled(previous.general.autostart) {
                tracing::error!(error = %rollback, "не удалось откатить автозапуск");
            }
        }
        *state.config.write() = previous;
        return Response::Error {
            message: format!("не удалось сохранить настройки: {e:#}"),
        };
    }

    // Хоткеи перерегистрируются сразу: перебитое сочетание должно
    // заработать без перезапуска агента.
    {
        let config = state.config.read().hotkeys.clone();
        let _ = state.hotkey_config.send(config);
    }
    let _ = state
        .update_schedule
        .send(next.general.update_check_interval_hours);

    Response::Config(Box::new(next))
}

/// Точечное изменение конфига.
async fn patch_config(state: &Arc<AppState>, patch: kv_core::ipc::ConfigPatch) -> Response {
    let _transaction = state.config_transaction.lock();
    // Заранее запоминаем, менялись ли хоткеи: дальше правка разбирается по
    // частям, и сам факт уже не проверить.
    let hotkeys_changed = patch.hotkeys.is_some();
    let previous = state.config.read().clone();

    // Текущее состояние буфера читается до захвата конфига: обратный порядок
    // блокировок в другом потоке дал бы взаимную блокировку.
    let replay_live = *state.replay.read();
    {
        let mut config = state.config.write();

        if let Some(g) = patch.general {
            let t = &mut config.general;
            if let Some(v) = g.language {
                t.language = v;
            }
            if let Some(v) = g.autostart {
                t.autostart = v;
            }
            if let Some(v) = g.start_minimized {
                t.start_minimized = v;
            }
            if let Some(v) = g.close_to_tray {
                t.close_to_tray = v;
            }
            if let Some(v) = g.update_check_interval_hours {
                t.update_check_interval_hours = v;
            }
            if let Some(v) = g.notifications {
                t.notifications = v;
            }
            if let Some(v) = g.show_tray_icon {
                t.show_tray_icon = v;
            }
            if let Some(v) = g.open_ui_on_start {
                t.open_ui_on_start = v;
            }
        }

        if let Some(d) = patch.driver {
            let t = &mut config.driver;
            if let Some(v) = d.channel {
                t.channel = v;
            }
            if let Some(v) = d.policy {
                t.policy = v;
            }
            if let Some(v) = d.clean_install {
                t.clean_install = v;
            }
            if let Some(v) = d.suppress_reboot {
                t.suppress_reboot = v;
            }
            if let Some(v) = d.keep_downloads {
                t.keep_downloads = v;
            }
            if let Some(v) = d.cleanup_after_install {
                t.cleanup_after_install = v;
            }
            if let Some(v) = d.remove_components {
                t.remove_components = v;
            }
            if let Some(v) = d.keep_components {
                t.keep_components = v;
            }
            if let Some(v) = d.remove_files {
                t.remove_files = v;
            }
            if let Some(v) = d.registry_tweaks {
                // Правки хранятся по идентификатору: путь и значение берутся
                // из каталога, а не из конфига. Иначе правкой из конфига можно
                // было бы записать в произвольную ветку реестра.
                t.registry_tweaks = v
                    .into_iter()
                    .filter(|x| crate::tweaks::exists(&x.id))
                    .map(|x| RegistryTweak {
                        id: x.id,
                        enabled: x.enabled,
                    })
                    .collect();
            }
            if let Some(v) = d.apply_safe_preset {
                t.apply_safe_preset = v;
            }
            if let Some(v) = d.optimize_after_download {
                t.optimize_after_download = v;
            }
        }

        if let Some(u) = patch.update {
            let t = &mut config.update;
            if let Some(v) = u.enabled {
                t.enabled = v;
            }
            if let Some(v) = u.repo {
                // Пустой адрес или ссылка вместо `владелец/имя` сделали бы
                // проверку обновлений всегда неудачной.
                let trimmed = v.trim().trim_end_matches('/');
                if trimmed.split_once('/').is_some() && !trimmed.contains("://") {
                    t.repo = trimmed.to_string();
                }
            }
            if let Some(v) = u.include_prerelease {
                t.include_prerelease = v;
            }
        }

        if let Some(r) = patch.replay {
            let t = &mut config.replay;
            if let Some(v) = r.enabled {
                t.enabled = v;
            }
            if let Some(v) = r.mode {
                // В ручной режим приходят из автоматического: буфер остаётся
                // в том состоянии, в котором его застали, а не гаснет молча.
                if v == kv_core::config::ReplayMode::Manual
                    && t.mode != kv_core::config::ReplayMode::Manual
                {
                    t.enabled = replay_live;
                }
                t.mode = v;
            }
            if let Some(v) = r.buffer_seconds {
                t.buffer_seconds = v.clamp(10, 1800);
            }
            if let Some(v) = r.save_last_seconds {
                t.save_last_seconds = v.clamp(1, t.buffer_seconds);
            }
            if let Some(v) = r.overlay_clip_seconds {
                t.overlay_clip_seconds = v.clamp(1, t.buffer_seconds);
            }
            if let Some(v) = r.fps {
                t.fps = v.clamp(1, 240);
            }
            if let Some(v) = r.bitrate_kbps {
                t.bitrate_kbps = v.clamp(500, 200_000);
            }
            if let Some(v) = r.memory_only {
                t.memory_only = v;
            }
            if let Some(v) = r.max_memory_mb {
                t.max_memory_mb = v;
            }
            if let Some(v) = r.excluded_games {
                // Названия сравниваются без учёта регистра: повтор одного и
                // того же исключения ничего не добавляет.
                let mut seen = std::collections::HashSet::new();
                t.excluded_games = v
                    .into_iter()
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty() && name.chars().count() <= 200)
                    .filter(|name| seen.insert(name.to_lowercase()))
                    .take(500)
                    .collect();
            }
        }

        if let Some(c) = patch.capture {
            let t = &mut config.capture;
            if let Some(v) = c.source {
                t.source = v;
            }
            if let Some(v) = c.monitor_index {
                t.monitor_index = v;
            }
            if let Some(v) = c.window_target {
                t.window_target = v;
            }
            if let Some(v) = c.region {
                t.region = v;
            }
            if let Some(v) = c.fps {
                t.fps = v.clamp(1, 240);
            }
            if let Some(v) = c.target_width {
                t.target_width = v;
            }
            if let Some(v) = c.target_height {
                t.target_height = v;
            }
            if let Some(v) = c.bitrate_kbps {
                t.bitrate_kbps = v.clamp(500, 200_000);
            }
            if let Some(v) = c.bitrate_mode {
                t.bitrate_mode = v;
            }
            if let Some(v) = c.codec {
                t.codec = v;
            }
            if let Some(v) = c.ten_bit {
                t.ten_bit = v;
            }
            if let Some(v) = c.full_color {
                t.full_color = v;
            }
            if let Some(v) = c.stretch_window {
                t.stretch_window = v;
            }
            if let Some(v) = c.stretch_screen {
                t.stretch_screen = v;
            }
            if let Some(v) = c.keyframe_seconds {
                t.keyframe_seconds = v.clamp(1, 30);
            }
            if let Some(v) = c.cursor {
                t.cursor = v;
            }
            if let Some(v) = c.record_audio {
                t.record_audio = v;
            }
            if let Some(v) = c.record_microphone {
                t.record_microphone = v;
            }
            if let Some(v) = c.audio_system_device {
                t.audio_system_device = v.trim().to_string();
            }
            if let Some(v) = c.audio_microphone_device {
                t.audio_microphone_device = v.trim().to_string();
            }
            if let Some(v) = c.mic_gain {
                t.mic_gain = v.clamp(0.0, 4.0);
            }
            if let Some(v) = c.push_to_talk {
                t.push_to_talk = v;
            }
            if let Some(v) = c.ptt_key {
                t.ptt_key = v;
            }
            if let Some(v) = c.idle_fps {
                t.idle_fps = v.clamp(1, 240);
            }
            if let Some(v) = c.folder {
                // Путь режется от лишних пробелов: иначе в папке появятся
                // файлы с невидимыми символами в начале имени.
                t.folder = v.trim().to_string();
            }
            if let Some(v) = c.max_folder_size_mb {
                t.max_folder_size_mb = v.min(1024 * 1024);
            }
            if let Some(v) = c.name_template {
                // Шаблон — это имя файла, а не путь: разделители папок и
                // недопустимые символы в записи имени смысла не имеют.
                t.name_template = v.trim().chars().take(120).collect();
            }
            if let Some(v) = c.hook {
                t.hook = v;
            }
            if let Some(v) = c.hook_target {
                t.hook_target = v.trim().chars().take(500).collect();
            }
        }

        if let Some(games) = patch.games {
            config.games = games
                .into_iter()
                .take(100)
                .filter_map(|game| {
                    let mut game = game.0;
                    game.sanitize();
                    (!game.title.is_empty()).then_some(game)
                })
                .collect();
        }

        if let Some(c) = patch.color {
            let t = &mut config.color;
            if let Some(v) = c.enabled {
                t.enabled = v;
            }
            if let Some(v) = c.brightness {
                t.brightness = v.clamp(-1.0, 1.0);
            }
            if let Some(v) = c.contrast {
                t.contrast = v.clamp(0.0, 3.0);
            }
            if let Some(v) = c.saturation {
                t.saturation = v.clamp(0.0, 3.0);
            }
            if let Some(v) = c.gamma {
                t.gamma = v.clamp(0.5, 2.5);
            }
            if let Some(v) = c.temperature {
                t.temperature = v.clamp(-1.0, 1.0);
            }
            if let Some(v) = c.filter {
                t.filter = v;
            }
            if let Some(v) = c.profiles {
                t.profiles = v
                    .into_iter()
                    .filter(|profile| !profile.name.trim().is_empty())
                    .take(30)
                    .map(|mut profile| {
                        profile.name = profile.name.trim().chars().take(60).collect();
                        profile.brightness = profile.brightness.clamp(-1.0, 1.0);
                        profile.contrast = profile.contrast.clamp(0.0, 3.0);
                        profile.saturation = profile.saturation.clamp(0.0, 3.0);
                        profile.gamma = profile.gamma.clamp(0.5, 2.5);
                        profile.temperature = profile.temperature.clamp(-1.0, 1.0);
                        profile.0
                    })
                    .collect();
            }
        }

        if let Some(k) = patch.hotkeys {
            let t = &mut config.hotkeys;
            if let Some(v) = k.toggle_recording {
                t.toggle_recording = v;
            }
            if let Some(v) = k.toggle_pause {
                t.toggle_pause = v;
            }
            if let Some(v) = k.save_moment {
                t.save_moment = v;
            }
            if let Some(v) = k.screenshot {
                t.screenshot = v;
            }
            if let Some(v) = k.toggle_overlay {
                t.toggle_overlay = v;
            }
            if let Some(v) = k.open_ui {
                t.open_ui = v;
            }
            if let Some(v) = k.toggle_filters {
                t.toggle_filters = v;
            }
            if let Some(v) = k.toggle_metrics {
                t.toggle_metrics = v;
            }
            if let Some(v) = k.open_overlay {
                t.open_overlay = v;
            }
        }

        if let Some(o) = patch.overlay {
            let t = &mut config.overlay;
            if let Some(v) = o.enabled {
                t.enabled = v;
            }
            if let Some(v) = o.show_fps {
                t.show_fps = v;
            }
            if let Some(v) = o.show_frametime {
                t.show_frametime = v;
            }
            if let Some(v) = o.show_low {
                t.show_low = v;
            }
            if let Some(v) = o.show_gpu_temp {
                t.show_gpu_temp = v;
            }
            if let Some(v) = o.show_vram {
                t.show_vram = v;
            }
            if let Some(v) = o.show_gpu_clock {
                t.show_gpu_clock = v;
            }
            if let Some(v) = o.show_mem_clock {
                t.show_mem_clock = v;
            }
            if let Some(v) = o.position {
                t.position = v;
            }
            if let Some(v) = o.monitor {
                t.monitor = v;
            }
            if let Some(v) = o.scale {
                t.scale = v.clamp(0.5, 3.0);
            }
            if let Some(v) = o.opacity {
                t.opacity = v.clamp(0.1, 1.0);
            }
            if let Some(v) = o.record_in_capture {
                t.record_in_capture = v;
            }
            if let Some(v) = o.metrics {
                t.metrics = v;
            }
            if let Some(v) = o.hook_hud {
                t.hook_hud = v;
            }
            if let Some(v) = o.hook_filter {
                t.hook_filter = v;
            }
            if let Some(v) = o.dock {
                t.dock = v;
            }
            if let Some(v) = o.panel_recording {
                t.panel_recording = v;
            }
            if let Some(v) = o.panel_moments {
                t.panel_moments = v;
            }
            if let Some(v) = o.metrics_place {
                t.metrics_place = v;
            }
            if let Some(v) = o.metrics_background {
                t.metrics_background = v;
            }
            if let Some(v) = o.metrics_layout {
                t.metrics_layout = v;
            }
            if let Some(v) = o.metrics_title {
                t.metrics_title = v.trim().chars().take(60).collect();
            }
            if let Some(v) = o.metrics_opacity {
                t.metrics_opacity = v.clamp(0.1, 1.0);
            }
            if let Some(v) = o.metrics_scale {
                t.metrics_scale = v.clamp(0.5, 3.0);
            }
            if let Some(v) = o.show_gpu_usage {
                t.show_gpu_usage = v;
            }
            if let Some(v) = o.show_gpu_power {
                t.show_gpu_power = v;
            }
            if let Some(v) = o.show_gpu_fan {
                t.show_gpu_fan = v;
            }
            if let Some(v) = o.show_cpu_usage {
                t.show_cpu_usage = v;
            }
            if let Some(v) = o.show_cpu_temp {
                t.show_cpu_temp = v;
            }
            if let Some(v) = o.show_cpu_clock {
                t.show_cpu_clock = v;
            }
            if let Some(v) = o.show_ram {
                t.show_ram = v;
            }
            if let Some(v) = o.crosshair {
                if let Some(value) = v.enabled {
                    t.crosshair.enabled = value;
                }
                if let Some(value) = v.style {
                    t.crosshair.style = value;
                }
                if let Some(value) = v.size {
                    t.crosshair.size = value.clamp(2, 80);
                }
                if let Some(value) = v.thickness {
                    t.crosshair.thickness = value.clamp(1, 12);
                }
                if let Some(value) = v.gap {
                    t.crosshair.gap = value.clamp(0, 60);
                }
                if let Some(value) = v.opacity {
                    t.crosshair.opacity = value.clamp(0.1, 1.0);
                }
                if let Some(value) = v.outline {
                    t.crosshair.outline = value;
                }
                if let Some(value) = v.color {
                    t.crosshair.color = if value.len() == 7
                        && value.starts_with('#')
                        && value[1..].chars().all(|ch| ch.is_ascii_hexdigit())
                    {
                        value
                    } else {
                        "#76b900".to_string()
                    };
                }
            }
            if let Some(v) = o.indicator {
                t.indicator = v;
            }
            if let Some(v) = o.indicator_corner {
                t.indicator_corner = v;
            }
        }
    }

    let autostart = state.config.read().general.autostart;
    let autostart_changed = previous.general.autostart != autostart;
    if autostart_changed {
        if let Err(e) = crate::autostart::set_enabled(autostart) {
            *state.config.write() = previous;
            return Response::Error {
                message: format!("настройка автозапуска не применилась: {e:#}"),
            };
        }
    }

    if let Err(e) = state.save_config() {
        if autostart_changed {
            if let Err(rollback) = crate::autostart::set_enabled(previous.general.autostart) {
                tracing::error!(error = %rollback, "не удалось откатить автозапуск");
            }
        }
        *state.config.write() = previous;
        return Response::Error {
            message: format!("не удалось сохранить настройки: {e:#}"),
        };
    }
    let _ = state
        .update_schedule
        .send(state.config.read().general.update_check_interval_hours);

    // Хоткеи перерегистрируются сразу: перебитое сочетание должно
    // заработать без перезапуска агента.
    // Настройка «записывать оверлей» действует сразу: окно должно
    // перестать попадать в запись или начать попадать.
    if let Some(window) = state.overlay.read().clone() {
        let record = state.config.read().overlay.record_in_capture;
        window.set_excluded_from_capture(!record);
    }

    // Прочие настройки оверлея тоже применяются на лету: пересоздавать
    // окно из-за смены шрифта или прозрачности незачем.
    crate::overlay::set_config(state.config.read().overlay.clone());

    if hotkeys_changed {
        let config = state.config.read().hotkeys.clone();
        let _ = state.hotkey_config.send(config);
    }

    Response::Config(Box::new(state.config.read().clone()))
}

/// Обновляет список доступных драйверов.
async fn refresh_drivers(state: &Arc<AppState>) -> Response {
    // Перечитываем установленный драйвер: после установки Windows или
    // самого драйвера агент мог помнить старую картину. Это же убирает
    // ложное «установлен» на свежей машине.
    let installed = kv_driver::installed::primary_driver().ok();
    *state.installed.write() = installed.clone();

    // Кнопка проверки должна искать релизы в сети, а не только перечитывать
    // уже известный индекс. Иначе новые драйверы не появлялись бы до
    // фонового расписания.
    let entries = match crate::service::catalog(state).await {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(error = %error, "каталог драйверов не обновился — показываю известный");
            let versions = state.index.read().sorted_desc(kv_driver::Target::Desktop);
            to_entries(&versions, installed.as_ref())
        }
    };
    *state.catalog.write() = Some(entries.clone());

    Response::Drivers { drivers: entries }
}

/// Состав компонентов пакета указанной версии.
///
/// Требует распакованного пакета, поэтому работает по уже скачанной копии:
/// интерфейс показывает пользователю, что именно исчезнет при установке.
/// Размеры берутся с диска, а не из манифеста — так цифры соответствуют
/// тому, что лежит в распакованном каталоге.
fn components(state: &Arc<AppState>, version: Option<String>) -> Response {
    let Some(package) = crate::service::package_dir(version.as_deref()) else {
        return Response::Error {
            message: "версия ещё не скачана — состав станет известен после загрузки".into(),
        };
    };

    // Состав берём из исходного манифеста, если он сохранился: рабочий
    // setup.cfg после оптимизации уже не содержит вырезанных компонентов,
    // и список выглядел бы короче, чем в настоящем пакете.
    let pristine = kv_driver::install::original_config(&package);
    let config = match &pristine {
        Some(config) => config.clone(),
        None => {
            let xml = match std::fs::read_to_string(package.join("setup.cfg")) {
                Ok(x) => x,
                Err(e) => {
                    return Response::Error {
                        message: format!("не удалось прочитать setup.cfg: {e}"),
                    };
                }
            };
            match kv_driver::SetupConfig::parse(&xml) {
                Ok(c) => c,
                Err(e) => {
                    return Response::Error {
                        message: format!("не удалось разобрать пакет: {e:#}"),
                    };
                }
            }
        }
    };

    // Что осталось в пакете прямо сейчас: по этому видно уже вырезанное.
    let present: std::collections::HashSet<String> =
        match std::fs::read_to_string(package.join("setup.cfg"))
            .ok()
            .and_then(|xml| kv_driver::SetupConfig::parse(&xml).ok())
        {
            Some(current) => current.components.into_iter().map(|c| c.name).collect(),
            None => config.components.iter().map(|c| c.name.clone()).collect(),
        };
    let has_pristine = pristine.is_some();

    // Что именно вырезать: явные галочки пользователя, иначе безопасный набор.
    let chosen = chosen_components(state, &config);

    // Размеры, замеренные до вырезания: после оптимизации каталогов уже нет.
    let stats = kv_driver::install::package_stats(&package).unwrap_or_default();
    let before = if stats.original_size > 0 {
        stats.original_size
    } else {
        kv_core::paths::dir_size(&package)
    };

    let mut freed = 0u64;
    let mut counted: std::collections::HashSet<&'static str> = std::collections::HashSet::new();

    let components = config
        .components
        .iter()
        .map(|c| {
            let already_removed = has_pristine && !present.contains(&c.name);
            let dir = kv_driver::manifest::component_directory(&c.name);
            let live = dir
                .filter(|d| package.join(d).exists())
                .map(|d| kv_core::paths::dir_size(&package.join(d)));

            // У вырезанного компонента каталог мог остаться частично (EULA
            // NVIDIA App): размер берём из замеров до удаления.
            let size = if already_removed {
                stats
                    .component_sizes
                    .get(&c.name)
                    .copied()
                    .or(live)
                    .unwrap_or(0)
            } else {
                live.or_else(|| stats.component_sizes.get(&c.name).copied())
                    .unwrap_or(0)
            };

            // Каталог мог быть удалён вместе с другим компонентом: считаем
            // каждый каталог один раз, иначе оценка «сколько освободится»
            // завышается в разы.
            if chosen.contains(&c.name) {
                if let Some(d) = dir {
                    if counted.insert(d) {
                        freed += size;
                    }
                }
            }

            kv_core::ipc::ComponentInfo {
                id: c.name.clone(),
                display_name: c.name.clone(),
                description: describe(c),
                size,
                required: !danger(&c.name).is_optional(),
                removed_by_safe_preset: kv_driver::customization::component_default_off(&c.name),
                removed: chosen.contains(&c.name),
                already_removed,
                group: group_of(&c.name).to_string(),
                danger: danger(&c.name),
            }
        })
        .collect();

    Response::Components(Box::new(ComponentCatalog {
        package_version: config.version.clone(),
        components,
        size_before: before,
        size_after_estimate: before.saturating_sub(freed),
    }))
}

/// Каталог настроек модификации: реестр и режим установки.
///
/// Компоненты сюда не входят — они зависят от версии драйвера и приходят
/// отдельным запросом.
fn customizations(state: &Arc<AppState>) -> Response {
    use kv_core::ipc::TweakInfo;

    let config = state.config.read();

    // Пользовательский выбор главнее значения по умолчанию: он и есть
    // источник истины. Если записи нет — значит настройка ещё не трогалась,
    // и показываем рекомендованное значение из каталога.
    let selected = |tweak: &kv_driver::customization::Customization| {
        config
            .driver
            .registry_tweaks
            .iter()
            .find(|t| t.id == tweak.id)
            .map(|t| t.enabled)
            .unwrap_or(tweak.default_on)
    };

    let tweaks = kv_driver::customization::catalog()
        .into_iter()
        .map(|c| TweakInfo {
            enabled: match c.target {
                kv_core::ipc::Target::Registry => selected(&c),
                // Режимы установки читаются напрямую из конфига.
                kv_core::ipc::Target::InstallMode => install_mode_enabled(&config, &c.id),
                // Правки манифеста хранятся там же, где и реестровые.
                kv_core::ipc::Target::Manifest => selected(&c),
                kv_core::ipc::Target::Component => false,
            },
            id: c.id,
            target: c.target,
            danger: c.danger,
            default_on: c.default_on,
            subject: c.subject,
            value_name: c.value_name,
            value_type: c.value_type,
            value_data: c.value_data,
        })
        .collect();

    Response::Customizations { tweaks }
}

/// Текущее значение режима установки.
fn install_mode_enabled(config: &Config, id: &str) -> bool {
    let driver = &config.driver;
    match id {
        "clean-install" => driver.clean_install,
        "suppress-reboot" => driver.suppress_reboot,
        "keep-downloads" => driver.keep_downloads,
        "cleanup-after-install" => driver.cleanup_after_install,
        _ => false,
    }
}

/// Множество компонентов, которые будут вырезаны при установке.
fn chosen_components(
    state: &Arc<AppState>,
    cfg: &kv_driver::SetupConfig,
) -> std::collections::HashSet<String> {
    let config = state.config.read();
    let preset = if config.driver.apply_safe_preset {
        kv_driver::Preset::NvApp
    } else {
        kv_driver::Preset::KeepAll
    };

    let mut chosen = kv_driver::preset::components_for(preset, cfg);
    for name in &config.driver.remove_components {
        if cfg.component(name).is_some() {
            chosen.insert(name.clone());
        }
    }
    chosen
}

/// Уровень опасности компонента.
fn danger(component: &str) -> kv_core::ipc::Danger {
    kv_driver::customization::component_danger(component).unwrap_or(kv_core::ipc::Danger::Safe)
}

/// Человекочитаемое описание компонента.
fn describe(component: &kv_driver::manifest::Component) -> String {
    match (component.is_nv_app, component.hidden.as_deref()) {
        (true, _) => "Компонент NVIDIA App".to_string(),
        (false, Some("true")) => "Скрыт от пользователя: ставится всегда".to_string(),
        (false, Some("UI")) => "Скрыт из интерфейса установщика".to_string(),
        (false, _) => String::new(),
    }
}
/// Группа компонента — для группировки в интерфейсе.
fn group_of(name: &str) -> &'static str {
    match name {
        n if n.starts_with("NvContainer") => "nvidia-app",
        "NvTelemetry" => "telemetry",
        "ShadowPlay" => "overlay",
        "VirtualAudio.Driver" => "audio",
        "FrameViewSdk" => "overlay",
        "Display.PhysX" => "physx",
        "Display.NVWMI" => "system",
        n if n.starts_with("Display.NvApp") => "nvidia-app",
        _ => "driver",
    }
}

/// Превращает записи индекса в то, что видит пользователь.
pub fn to_entries(
    versions: &[kv_driver::discover::KnownVersion],
    installed: Option<&kv_core::ipc::InstalledDriver>,
) -> Vec<DriverEntry> {
    let installed_build = installed.and_then(|d| kv_driver::installed::windows_build(&d.version));

    // Номер сборки Windows хранит только четыре последние цифры версии
    // NVIDIA, поэтому сравнивать сборки напрямую нельзя: 596.49 даёт 9649,
    // а более свежая 617.42 — 1742. Версии уже отсортированы от новых к
    // старым, поэтому «новее установленной» — всё, что стоит выше неё.
    let installed_index = installed_build.and_then(|build| {
        versions.iter().position(|k| {
            kv_driver::installed::windows_build_for(k.version.major(), k.version.minor()) == build
        })
    });

    versions
        .iter()
        .enumerate()
        .map(|(index, k)| DriverEntry {
            version: k.version.to_string(),
            release_date: String::new(),
            download_url: kv_driver::Installer::new(k.version, kv_driver::Target::Desktop).url(),
            size_mb: k.size_bytes as f32 / (1024.0 * 1024.0),
            channel: kv_core::config::DriverChannel::GameReady,
            is_beta: false,
            is_whql: true,
            is_installed: installed_index == Some(index),
            is_newer: installed_index.map_or(false, |position| index < position),
            release_notes_url: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kv_core::ipc::ConfigPatch;

    fn state() -> Arc<AppState> {
        Arc::new(AppState::ephemeral(
            Config::default(),
            kv_driver::discover::VersionIndex::seed(),
        ))
    }

    #[test]
    fn старые_версии_не_считаются_новее_установленной() {
        use kv_driver::discover::KnownVersion;
        use kv_driver::urls::DriverVersion;

        let known = |major: u16, minor: u16| KnownVersion {
            version: DriverVersion::new(major, minor),
            size_bytes: 0,
            desktop: true,
            notebook: false,
        };
        // 596.49 даёт сборку 9649, а 617.42 — 1742: напрямую сборки
        // сравнивать нельзя, иначе старая версия выглядит новее.
        let versions = vec![known(617, 42), known(596, 49), known(581, 62)];
        let installed = kv_core::ipc::InstalledDriver {
            version: "32.0.16.1742".to_string(),
            branch: String::new(),
            release_date: String::new(),
            inf_name: String::new(),
        };

        let entries = to_entries(&versions, Some(&installed));
        assert!(entries[0].is_installed);
        assert!(!entries[0].is_newer);
        assert!(!entries[1].is_newer, "596.49 старше 617.42");
        assert!(!entries[2].is_newer);
    }

    #[tokio::test]
    async fn display_watchdog_блокирует_второе_изменение_до_подтверждения() {
        let s = state();
        let Ok(displays) = crate::display::list() else {
            return;
        };
        let Some(display) = displays.first() else {
            return;
        };
        let device = display.device.clone();
        assert!(matches!(
            display_change(&s, &device, || Ok(())),
            Response::Ok
        ));
        assert!(s.display_watchdog.lock().is_some());
        assert!(matches!(
            display_change(&s, &device, || Ok(())),
            Response::Error { .. }
        ));
        assert!(matches!(
            keep_display_changes(&s),
            Response::DisplayConfirmation { pending: false }
        ));
        assert!(s.display_watchdog.lock().is_none());
    }

    #[tokio::test]
    async fn ошибка_снимка_дисплея_не_оставляет_watchdog() {
        let s = state();
        assert!(matches!(
            display_change(&s, r"\\.\DISPLAY-NO-SUCH", || Ok(())),
            Response::Error { .. }
        ));
        assert!(s.display_watchdog.lock().is_none());
        assert!(matches!(
            revert_display_changes(&s),
            Response::DisplayConfirmation { pending: false }
        ));
    }

    #[tokio::test]
    async fn подтверждение_дисплея_явно_сообщает_об_отсутствии_ожидания() {
        let s = state();
        assert!(matches!(
            keep_display_changes(&s),
            Response::DisplayConfirmation { pending: false }
        ));
        assert!(matches!(
            revert_display_changes(&s),
            Response::DisplayConfirmation { pending: false }
        ));
    }

    #[tokio::test]
    async fn nvidia_пресет_отклоняет_отсутствующий_профиль() {
        let s = state();
        let response = dispatch(
            &s,
            Request::ApplyNvidiaPreset {
                profile: Some("Kvant missing preset profile".to_string()),
                preset: kv_core::ipc::NvidiaPreset::GsyncOn,
            },
        )
        .await;
        assert!(matches!(response, Response::Error { .. }), "ответ: {response:?}");
    }

    #[tokio::test]
    async fn сбой_финализации_снимает_состояние_записи() {
        let s = state();
        *s.recording.write() = true;
        *s.replay.write() = false;
        s.begin_recording_clock();

        clear_recording_state(&s);

        assert!(!*s.recording.read());
        assert!(!*s.replay.read());
        assert!(s.recording_started.read().is_none());
    }

    #[tokio::test]
    async fn выбор_gpu_отклоняет_несуществующий_exe() {
        let s = state();
        let response = dispatch(
            &s,
            Request::SetGameGpuPreference {
                path: r"C:\Kvant-no-such-game.exe".to_string(),
                preference: kv_core::ipc::GpuPreference::HighPerformance,
            },
        )
        .await;
        assert!(matches!(response, Response::Error { .. }), "ответ: {response:?}");
    }

    #[tokio::test]
    async fn состояние_собирается() {
        let s = state();
        let Response::State(state) = dispatch(&s, Request::GetState).await else {
            panic!("ожидалось состояние");
        };
        assert_eq!(state.version, env!("CARGO_PKG_VERSION"));
        assert!(!state.config.driver.remove_components.is_empty() || state.gpu.is_empty());
    }

    #[tokio::test]
    async fn ошибка_старта_снимает_несуществующую_запись() {
        let s = state();
        *s.recording.write() = true;
        {
            let mut config = s.config.write();
            config.capture.source = CaptureSource::Monitor;
            config.capture.monitor_index = 0;
            config.capture.codec = kv_core::config::VideoCodec::H264;
            config.capture.ten_bit = true;
            config.capture.hook = kv_core::config::HookMode::Off;
        }

        let response = dispatch(
            &s,
            Request::SetRecording {
                active: true,
                hook: None,
            },
        )
        .await;

        assert!(
            matches!(response, Response::Error { .. }),
            "ответ: {response:?}"
        );
        assert!(!*s.recording.read(), "отказ старта должен снять несуществующую запись");
        assert!(!*s.replay.read());
        assert!(s.recording_started.read().is_none());
    }

    #[tokio::test]
    async fn ошибка_старта_моментов_сохраняет_предыдущее_состояние() {
        let s = state();
        *s.replay.write() = true;
        {
            let mut config = s.config.write();
            config.capture.source = CaptureSource::Monitor;
            config.capture.monitor_index = u32::MAX;
            config.capture.hook = kv_core::config::HookMode::Off;
        }

        let response = dispatch(
            &s,
            Request::SetReplay {
                active: true,
                silent: true,
                hook: None,
            },
        )
        .await;

        assert!(
            matches!(response, Response::Error { .. }),
            "ответ: {response:?}"
        );
        assert!(!*s.recording.read(), "моменты не должны включать запись");
        assert!(*s.replay.read(), "отказ старта не должен снимать моменты");
    }

    #[tokio::test]
    async fn остановка_записи_не_трогает_активные_моменты() {
        let s = state();
        *s.replay.write() = true;
        s.begin_recording_clock();
        s.set_recording_paused(true);
        let started = *s.recording_started.read();
        let paused_since = *s.recording_paused_since.read();

        let response = dispatch(
            &s,
            Request::SetRecording {
                active: false,
                hook: None,
            },
        )
        .await;

        assert!(matches!(response, Response::Ok), "ответ: {response:?}");
        assert!(
            *s.replay.read(),
            "остановка записи не должна выключать моменты"
        );
        assert_eq!(
            *s.recording_started.read(),
            started,
            "часы активных моментов должны сохраниться"
        );
        assert_eq!(
            *s.recording_paused_since.read(),
            paused_since,
            "пауза активных моментов должна сохраниться"
        );
        assert!(
            s.recorder.read().is_none(),
            "несовместимая остановка не должна обращаться к конвейеру"
        );
    }

    #[tokio::test]
    async fn остановка_без_конвейера_снимает_оставшееся_состояние() {
        let s = state();
        *s.recording.write() = true;
        s.begin_recording_clock();

        let response = dispatch(
            &s,
            Request::SetRecording {
                active: false,
                hook: None,
            },
        )
        .await;

        assert!(matches!(response, Response::Ok), "ответ: {response:?}");
        assert!(!*s.recording.read());
        assert!(s.recording_started.read().is_none());
    }

    #[tokio::test]
    async fn транспортная_ошибка_остановки_снимает_состояние() {
        let s = state();
        *s.recording.write() = true;
        s.begin_recording_clock();
        let recorder = Arc::new(kv_capture::recorder::Recorder::start());
        let retained = recorder.clone();
        recorder.shutdown().unwrap();
        *s.recorder.write() = Some(retained);

        let response = dispatch(
            &s,
            Request::SetRecording {
                active: false,
                hook: None,
            },
        )
        .await;

        assert!(matches!(response, Response::Error { .. }), "ответ: {response:?}");
        assert!(!*s.recording.read());
        assert!(s.recording_started.read().is_none());
        assert!(s.recorder.read().is_none());
    }

    #[tokio::test]
    async fn патч_меняет_конфиг_и_ограничивает_значения() {
        let s = state();

        let patch: ConfigPatch = serde_json::from_str(
            r#"{"replay":{"buffer_seconds":99999,"fps":1000},"overlay":{"scale":99.0}}"#,
        )
        .unwrap();

        let Response::Config(saved) = dispatch(
            &s,
            Request::PatchConfig {
                patch: Box::new(patch),
            },
        )
        .await
        else {
            panic!("ожидался конфиг");
        };

        // Значения зажаты в разумные пределы, иначе буфер съел бы всю память.
        assert_eq!(saved.replay.buffer_seconds, 1800);
        // Предел 240 кадров в секунду: кодировщик столько и умеет.
        assert_eq!(saved.replay.fps, 240);
        assert_eq!(saved.overlay.scale, 3.0);
    }

    #[tokio::test]
    async fn патч_применяет_настройки_трея_и_запуска() {
        let s = state();
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"general":{"show_tray_icon":false,"open_ui_on_start":true}}"#)
                .unwrap();

        let Response::Config(saved) = dispatch(
            &s,
            Request::PatchConfig {
                patch: Box::new(patch),
            },
        )
        .await
        else {
            panic!("ожидался конфиг");
        };

        assert!(
            !saved.general.show_tray_icon,
            "значок трея должен выключаться"
        );
        assert!(
            saved.general.open_ui_on_start,
            "окно должно открываться при запуске"
        );
        let current = s.config.read();
        assert!(
            !current.general.show_tray_icon,
            "состояние агента должно сохранить настройку трея"
        );
        assert!(
            current.general.open_ui_on_start,
            "состояние агента должно сохранить настройку запуска"
        );
    }

    #[tokio::test]
    async fn save_last_не_превышает_буфер() {
        let s = state();
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"replay":{"buffer_seconds":30,"save_last_seconds":600}}"#)
                .unwrap();

        let Response::Config(saved) = dispatch(
            &s,
            Request::PatchConfig {
                patch: Box::new(patch),
            },
        )
        .await
        else {
            panic!("ожидался конфиг");
        };
        assert!(saved.replay.save_last_seconds <= saved.replay.buffer_seconds);
    }

    #[tokio::test]
    async fn неизвестный_и_битый_запрос_не_ломают_десериализацию() {
        let _ = state();
        // Диспетчер не должен падать ни при каком входе — UI присылает
        // запросы по сети, доверять им нельзя.
        let bad: Result<Request, _> = serde_json::from_str(r#"{"t":"нет_такого"}"#);
        assert!(bad.is_err(), "сердеализация отсекает неизвестные типы");
    }

    #[test]
    fn компоненты_группируются() {
        assert_eq!(group_of("NvTelemetry"), "telemetry");
        assert_eq!(group_of("NvContainer.User"), "nvidia-app");
        assert_eq!(group_of("Display.Driver"), "driver");
        assert_eq!(group_of("ShadowPlay"), "overlay");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn patch_config_ждёт_транзакцию() {
        let s = state();
        let transaction = s.config_transaction.lock();
        let worker = s.clone();
        let patch = serde_json::from_str(r#"{"capture":{"fps":61}}"#).unwrap();
        let task = tokio::spawn(async move { patch_config(&worker, patch).await });
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "patch должен ждать общую транзакцию");
        drop(transaction);
        assert!(matches!(task.await.unwrap(), Response::Config(_)));
    }

    #[tokio::test]
    async fn patch_игровых_профилей_очищает_значения() {
        let s = state();
        let patch: ConfigPatch = serde_json::from_str(
            r#"{"games":[{"title":"  Test Game  ","fps":999,"bitrate_kbps":1,"filter":"unknown","stretch":"off","capture":{"mic_gain":9.0},"overlay":{"scale":99.0}}]}"#,
        )
        .unwrap();
        let Response::Config(config) = patch_config(&s, patch).await else {
            panic!("ожидался конфиг");
        };
        assert_eq!(config.games.len(), 1);
        assert_eq!(config.games[0].title, "Test Game");
        assert_eq!(config.games[0].fps, 240);
        assert_eq!(config.games[0].bitrate_kbps, 500);
        assert_eq!(config.games[0].filter, "none");
        assert_eq!(config.games[0].capture.mic_gain, Some(4.0));
        assert_eq!(config.games[0].overlay.scale, Some(2.0));
    }

    #[tokio::test]
    async fn patch_full_color_применяется() {
        let s = state();
        let patch = serde_json::from_str(r#"{"capture":{"full_color":true}}"#).unwrap();
        let Response::Config(config) = patch_config(&s, patch).await else {
            panic!("ожидался конфиг");
        };
        assert!(config.capture.full_color);
    }

    #[tokio::test]
    async fn частичный_crosshair_не_сбрасывает_остальные_поля() {
        let mut config = Config::default();
        config.overlay.crosshair.size = 42;
        config.overlay.crosshair.thickness = 7;
        config.overlay.crosshair.color = "#123456".into();
        let s = Arc::new(AppState::ephemeral(
            config,
            kv_driver::discover::VersionIndex::seed(),
        ));
        let patch = serde_json::from_str(r#"{"overlay":{"crosshair":{"size":20}}}"#).unwrap();

        let Response::Config(config) = patch_config(&s, patch).await else {
            panic!("ожидался конфиг");
        };
        assert_eq!(config.overlay.crosshair.size, 20);
        assert_eq!(config.overlay.crosshair.thickness, 7);
        assert_eq!(config.overlay.crosshair.color, "#123456");
    }

    #[tokio::test]
    async fn restore_drs_отклоняет_битый_json_до_nvapi() {
        let response = dispatch(
            &state(),
            Request::RestoreDrsSnapshot {
                json: "{not json".to_string(),
            },
        )
        .await;
        assert!(matches!(response, Response::Error { .. }));
    }

    #[tokio::test]
    async fn галерея_переименовывает_только_внутри_своей_папки() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.png"), b"png").unwrap();
        let mut config = Config::default();
        config.capture.folder = dir.path().display().to_string();
        let s = Arc::new(AppState::ephemeral(config, kv_driver::discover::VersionIndex::seed()));

        assert!(matches!(
            dispatch(
                &s,
                Request::RenameCapture {
                    name: "old.png".into(),
                    new_name: "new.png".into(),
                },
            )
            .await,
            Response::Ok
        ));
        assert!(!dir.path().join("old.png").exists());
        assert!(dir.path().join("new.png").exists());
        assert!(matches!(
            dispatch(
                &s,
                Request::RenameCapture {
                    name: "new.png".into(),
                    new_name: "../escape.png".into(),
                },
            )
            .await,
            Response::Error { .. }
        ));
        assert!(matches!(
            dispatch(
                &s,
                Request::RenameCapture {
                    name: "new.png".into(),
                    new_name: "new.mp4".into(),
                },
            )
            .await,
            Response::Error { .. }
        ));
    }

    #[tokio::test]
    async fn галерея_обрезает_mp4_в_своей_папке() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.mp4");
        let sps = [0x67u8, 0x64, 0x00, 0x1e, 0x11, 0x22];
        let pps = [0x68u8, 0xeb, 0x3c, 0x80];
        let mut headers = Vec::new();
        headers.extend_from_slice(&(sps.len() as u32).to_be_bytes());
        headers.extend_from_slice(&sps);
        headers.extend_from_slice(&(pps.len() as u32).to_be_bytes());
        headers.extend_from_slice(&pps);
        let mut writer = kv_capture::mp4::Mp4Writer::create(
            &input,
            640,
            360,
            1,
            &headers,
            kv_capture::encoder::Codec::H264,
        )
        .unwrap();
        for index in 0..5 {
            let nal = [0x65u8, 0x11, 0x22, 0x33, index];
            let mut frame = Vec::new();
            frame.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            frame.extend_from_slice(&nal);
            writer
                .write_sample(&frame, true, index as u64 * 10_000_000)
                .unwrap();
        }
        writer.finish().unwrap();
        let mut config = Config::default();
        config.capture.folder = dir.path().display().to_string();
        let s = Arc::new(AppState::ephemeral(config, kv_driver::discover::VersionIndex::seed()));

        let Response::CaptureTrimmed { path, .. } = dispatch(
            &s,
            Request::TrimCapture {
                name: "source.mp4".into(),
                start_seconds: 0.2,
                end_seconds: 2.2,
            },
        )
        .await
        else {
            panic!("ожидался обрезанный файл");
        };
        assert!(std::path::Path::new(&path).is_file());
        assert!(input.is_file());
    }

    #[test]
    fn имена_файлов_сравниваются_без_регистра_и_крайних_пробелов() {
        assert!(same_capture_name(" Kvant-момент-current.mp4 ", "kvant-МОМЕНТ-current.MP4"));
        assert!(!same_capture_name("Kvant-one.mp4", "Kvant-two.mp4"));
    }

    #[test]
    fn лимит_папки_удаляет_старые_только_поддерживаемые_файлы() {
        let dir = tempfile::tempdir().unwrap();
        for (index, name) in [
            "Kvant-момент-1.mp4",
            "Kvant-screenshot-2.png",
            "Kvant-момент-3.mp4",
            "Kvant-момент-current.mp4",
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![0u8; 600 * 1024]).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_times(
                std::fs::FileTimes::new().set_modified(
                    UNIX_EPOCH + std::time::Duration::from_secs(index as u64 + 1),
                ),
            )
            .unwrap();
        }
        std::fs::write(dir.path().join("notes.txt"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(dir.path().join("personal.mp4"), vec![0u8; 2 * 1024 * 1024]).unwrap();

        let deleted = enforce_capture_folder_limit_in(dir.path(), 1, Some("kvant-момент-current.mp4")).unwrap();
        assert_eq!(deleted, vec!["Kvant-момент-1.mp4", "Kvant-screenshot-2.png", "Kvant-момент-3.mp4"]);
        assert!(!dir.path().join("Kvant-момент-3.mp4").exists());
        assert!(dir.path().join("Kvant-момент-current.mp4").exists());
        assert!(dir.path().join("notes.txt").exists());
        assert!(dir.path().join("personal.mp4").exists());
        assert_eq!(
            enforce_capture_folder_limit_in(dir.path(), 0, None).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn предпросмотр_уменьшает_кадр_без_смешивания() {
        let mut pixels = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                pixels.extend_from_slice(&[x as u8, y as u8, 0, 255]);
            }
        }
        let frame = kv_capture::wgc::Frame {
            width: 4,
            height: 4,
            pixels,
        };
        let preview = preview_frame(frame, 2);
        assert_eq!((preview.width, preview.height), (2, 2));
        assert_eq!(
            preview.pixels,
            vec![
                0, 0, 0, 255, 2, 0, 0, 255, 0, 2, 0, 255, 2, 2, 0, 255,
            ]
        );
    }

    #[tokio::test]
    #[ignore = "captures the real desktop into a temporary in-memory preview"]
    async fn real_recording_preview_returns_png() {
        let s = state();
        let Response::RecordingPreview {
            png_base64,
            width,
            height,
        } = recording_preview(&s).await
        else {
            panic!("ожидался PNG предпросмотра");
        };
        assert!(width > 0 && height > 0);
        assert!(width <= 960);
        assert!(png_base64.starts_with("iVBORw0KGgo"));
    }

    #[test]
    fn base64_совпадает_с_известными_векторами() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(&[0, 1, 2]), "AAEC");
    }

    #[test]
    fn галерея_знает_только_свои_типы_файлов() {
        assert_eq!(capture_kind("Kvant-момент-1.mp4"), Some(CaptureKind::Video));
        assert_eq!(capture_kind("Снимок.PNG"), Some(CaptureKind::Image));
        assert_eq!(capture_kind("photo.jpeg"), Some(CaptureKind::Image));
        assert_eq!(capture_kind("config.toml"), None);
        assert_eq!(capture_kind("no-extension"), None);
    }

    #[test]
    fn имя_файла_галереи_не_может_быть_путём() {
        assert!(capture_file_name("Kvant 2026-11-05 21-12-00.mp4").is_ok());
        for bad in [
            "",
            "..",
            "../секрет.png",
            "sub/файл.png",
            r"C:\Windows\win.ini",
            "файл.mp4:поток",
            "заметка.txt",
        ] {
            assert!(
                capture_file_name(bad).is_err(),
                "принято плохое имя: {bad:?}"
            );
        }
    }

    #[test]
    fn галерея_читает_только_свои_файлы_и_не_выходит_из_папки() {
        let dir = std::env::temp_dir().join(format!("kvant-gallery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("Kvant 2026-11-05 21-12-00.mp4");
        std::fs::write(&video, b"data").unwrap();
        std::fs::write(dir.join("shot.PNG"), b"data").unwrap();
        std::fs::write(dir.join("note.txt"), b"x").unwrap();

        let s = state();
        s.config.write().capture.folder = dir.display().to_string();

        let Response::Captures { captures } = list_captures(&s) else {
            panic!("ожидался список файлов");
        };
        assert_eq!(captures.len(), 2, "посторонний файл в список не попадает");
        assert!(captures.iter().any(|entry| entry.name == "shot.PNG"));

        // Даже существующий файл вне папки открыть или удалить нельзя.
        assert!(capture_path(&s, "../Kvant.mp4").is_err());
        assert!(capture_path(&s, "note.txt").is_err());

        assert!(matches!(
            delete_capture(&s, "Kvant 2026-11-05 21-12-00.mp4"),
            Response::Ok
        ));
        assert!(!video.exists(), "файл должен быть удалён");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn скриншот_не_перезаписывает_существующий_файл() {
        let dir = std::env::temp_dir().join(format!("kvant-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (year, month, day, hour, minute, second) = local_time();
        let stem = format!(
            "Kvant-screenshot-{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}"
        );
        let existing = dir.join(format!("{stem}.png"));
        std::fs::write(&existing, b"original").unwrap();

        let created = write_screenshot_new(&dir, b"new").expect("скриншот создан");
        assert_eq!(created, dir.join(format!("{stem} (2).png")));
        assert_eq!(std::fs::read(&existing).unwrap(), b"original");
        assert_eq!(std::fs::read(&created).unwrap(), b"new");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn удаление_галереи_отвергает_подмену_пути() {
        let dir = tempfile::tempdir().unwrap();
        let expected = dir.path().join("expected.png");
        let replacement = dir.path().join("replacement.png");
        std::fs::write(&expected, b"expected").unwrap();
        std::fs::write(&replacement, b"replacement").unwrap();

        assert!(delete_capture_file(&expected, &replacement).is_err());
        assert_eq!(std::fs::read(&expected).unwrap(), b"expected");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"replacement");
    }

    #[test]
    fn кадр_кодируется_в_png() {
        let frame = kv_capture::wgc::Frame {
            width: 2,
            height: 2,
            pixels: vec![
                0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255,
            ],
        };
        let png = encode_png(&frame).expect("кадр кодируется");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']), "это не PNG");
    }
}
