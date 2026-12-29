//! Захват звука и кодирование в AAC.
//!
//! ## Что пишется
//!
//! - Системный звук: то, что игра отправляет в колонки. Захватывается через
//!   WASAPI в режиме «петли»: звук не прослушивается заново, а копируется
//!   из микшера Windows.
//! - Микрофон: отдельный поток с того же микшера, но с устройства записи.
//!
//! Дорожки не смешиваются: в файле их две, и в плеере любую можно убрать
//! или приглушить отдельно.
//!
//! ## Почему AAC через Media Foundation
//!
//! Кодировщик AAC встроен в Windows (`mfAACEnc.dll`), работает без сторонних
//! библиотек и лицензий, а формат понимает любой плеер. На вход он принимает
//! только PCM 16 бит, поэтому звук с микшера (обычно float 32) переводится
//! заранее.
//!
//! ## Почему свой поток
//!
//! WASAPI отдаёт данные порциями по несколько миллисекунд. Ждать их в потоке
//! записи нельзя: там каждый кадр на счету. Поток звука живёт отдельно и
//! складывает готовые AAC-пакеты в очередь, а поток записи забирает их и
//! пишет в файл.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use windows::core::GUID;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceCollection,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFStartup,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_ALL, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

/// Сколько сэмплов в одном AAC-пакете.
const AAC_FRAME: u64 = 1_024;

/// Формат звука на входе кодировщика: PCM со знаком.
const SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa00389b71);

/// Формат звука на входе кодировщика: числа с плавающей точкой.
const SUBTYPE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa00389b71);

/// Откуда брать звук.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Системный звук: то, что играет в колонках.
    System,
    /// Микрофон.
    Microphone,
}

impl Source {
    /// Человеческое название для сообщений.
    pub fn title(self) -> &'static str {
        match self {
            Source::System => "системный звук",
            Source::Microphone => "микрофон",
        }
    }
}

/// Настройки захвата одного источника.
#[derive(Debug, Clone)]
pub struct Options {
    /// Идентификатор устройства WASAPI. Пусто — устройство по умолчанию.
    pub device: String,
    /// Усиление: 1.0 — без изменений. Применяется только к микрофону.
    pub gain: f32,
    /// Писать микрофон только пока зажата клавиша push-to-talk.
    pub push_to_talk: bool,
    /// Виртуальный код клавиши push-to-talk; 0 — не назначена.
    pub ptt_key: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            device: String::new(),
            gain: 1.0,
            push_to_talk: false,
            ptt_key: 0,
        }
    }
}

pub use kv_core::ipc::AudioLevels;

#[derive(Default)]
pub struct AudioMeters {
    system: AtomicU32,
    microphone: AtomicU32,
    ptt_pressed: AtomicBool,
}

impl AudioMeters {
    pub fn set_level(&self, track: usize, level: f32) {
        let bits = level.clamp(0.0, 1.0).to_bits();
        match track {
            0 => self.system.store(bits, Ordering::Relaxed),
            1 => self.microphone.store(bits, Ordering::Relaxed),
            _ => {}
        }
    }

    pub fn set_ptt(&self, pressed: bool) {
        self.ptt_pressed.store(pressed, Ordering::Relaxed);
    }

    pub fn levels(&self) -> AudioLevels {
        AudioLevels {
            system: f32::from_bits(self.system.load(Ordering::Relaxed)),
            microphone: f32::from_bits(self.microphone.load(Ordering::Relaxed)),
            ptt_pressed: self.ptt_pressed.load(Ordering::Relaxed),
        }
    }

    pub fn reset(&self) {
        self.system.store(0, Ordering::Relaxed);
        self.microphone.store(0, Ordering::Relaxed);
        self.ptt_pressed.store(false, Ordering::Relaxed);
    }
}

fn rms_level(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let energy: f32 = samples
        .iter()
        .map(|sample| {
            let normalized = f32::from(*sample) / 32_768.0;
            normalized * normalized
        })
        .sum();
    (energy / samples.len() as f32).sqrt().min(1.0)
}

/// Событие потока звука.
#[derive(Debug)]
pub enum Event {
    /// Дорожка настроена: можно заводить её в файле и в кольце.
    Ready {
        rate: u32,
        channels: u16,
        asc: Vec<u8>,
        bitrate: u32,
    },
    /// Готовый AAC-пакет.
    Packet {
        data: Vec<u8>,
        /// Время начала пакета в сотых долях микросекунды.
        pts_100ns: u64,
    },
    /// Звук не пишется: причина для журнала.
    Failed(String),
}

/// Поток захвата одного источника.
pub struct Worker {
    /// Номер источника: 0 — система, 1 — микрофон.
    pub track: usize,
    stopped: Arc<AtomicBool>,
    /// События потока: описание дорожки и пакеты.
    pub events: Receiver<Event>,
    /// Сколько пакетов не поместилось в ограниченную очередь.
    dropped: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    /// Запускает захват источника.
    ///
    /// Ошибка запуска не роняет запись: видео важнее, и без звука файл
    /// всё равно получится.
    pub fn start(track: usize, source: Source, options: Options, meters: Arc<AudioMeters>) -> Self {
        let (sender, events) = bounded(512);
        let stopped = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let flag = stopped.clone();
        let dropped_counter = dropped.clone();
        let thread_meters = meters.clone();
        let handle = std::thread::Builder::new()
            .name(format!("kv-audio-{track}"))
            .spawn(move || {
                if let Err(e) = run(
                    track,
                    source,
                    options,
                    &sender,
                    &flag,
                    &dropped_counter,
                    &thread_meters,
                ) {
                    tracing::warn!(
                        source = source.title(),
                        error = %e,
                        "звук не пишется"
                    );
                    let _ = sender.try_send(Event::Failed(format!("{e:#}")));
                }
            })
            .ok();

        Self {
            track,
            stopped,
            events,
            dropped,
            handle,
        }
    }

    /// Сколько AAC-пакетов отброшено из-за переполнения очереди.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Останавливает поток и дожидается, пока он допишет последние пакеты.
    pub fn stop_and_join(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Запускает COM и Media Foundation на время жизни потока.
fn run(
    track: usize,
    source: Source,
    options: Options,
    sender: &Sender<Event>,
    stopped: &AtomicBool,
    dropped: &AtomicU64,
    meters: &AudioMeters,
) -> Result<()> {
    // Отсчёт идёт с момента запуска, а не с конца настройки: COM и
    // Media Foundation собираются около полусекунды, и без этого звук
    // в файле начинался бы позже картинки на всё время настройки.
    let started = Instant::now();
    // SAFETY: COM инициализируется для этого потока; парный вызов ниже.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com.is_ok();
    unsafe { MFStartup(MF_VERSION, 0) }.context("Media Foundation не запустилась")?;

    let result = capture(
        track,
        source,
        options,
        sender,
        stopped,
        dropped,
        started,
        meters,
    );

    unsafe {
        let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
        if com_initialized {
            CoUninitialize();
        }
    }
    result
}

/// Настраивает захват и гонит пакеты, пока запись идёт.
fn capture(
    track: usize,
    source: Source,
    options: Options,
    sender: &Sender<Event>,
    stopped: &AtomicBool,
    dropped: &AtomicU64,
    started: Instant,
    meters: &AudioMeters,
) -> Result<()> {
    let device = endpoint(source, &options.device)?;
    // Усиление и push-to-talk касаются только микрофона: системный звук
    // пишется как есть, без правок.
    let gain = if source == Source::Microphone {
        options.gain.max(0.0)
    } else {
        1.0
    };
    let ptt = source == Source::Microphone && options.push_to_talk && options.ptt_key != 0;
    let ptt_key = options.ptt_key;
    // SAFETY: клиент создаётся на этом потоке и живёт до конца функции.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .context("не удалось открыть звуковое устройство")?;

    // SAFETY: указатель на формат принадлежит COM; освобождается после
    // инициализации клиента.
    let format_ptr = unsafe { client.GetMixFormat() }.context("не удалось узнать формат звука")?;
    let format = unsafe { MixFormat::read(format_ptr) };

    let format = format.context("звуковое устройство отдало неизвестный формат")?;
    let channels = format.channels.clamp(1, 2);
    let bitrate = if channels > 1 { 160_000 } else { 96_000 };

    // Петля захватывает системный звук, не включая микрофон. Для микрофона
    // флагов нет: это обычная запись с устройства.
    let flags = match source {
        Source::System => AUDCLNT_STREAMFLAGS_LOOPBACK,
        Source::Microphone => 0,
    };
    // SAFETY: формат жив до конца вызова, буфер — 200 мс.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            2_000_000,
            0,
            format_ptr,
            None,
        )
    }
    .context("не удалось запустить захват звука")?;

    // SAFETY: формат больше не нужен после инициализации.
    unsafe { CoTaskMemFree(Some(format_ptr.cast())) };

    let buffer_frames =
        unsafe { client.GetBufferSize() }.context("не удалось узнать размер буфера")?;
    // SAFETY: служба захвата есть у любого инициализированного клиента.
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.context("устройство не отдаёт данные для захвата")?;

    let mut encoder = AacEncoder::new(format.rate, channels, bitrate)
        .context("не удалось создать кодировщик AAC")?;

    let _ = sender.try_send(Event::Ready {
        rate: format.rate,
        channels,
        asc: encoder.asc.clone(),
        bitrate,
    });

    unsafe { client.Start() }.context("не удалось начать захват звука")?;
    tracing::info!(
        source = source.title(),
        rate = format.rate,
        channels,
        "звук пишется"
    );

    let mut samples = Vec::new();
    let mut failures = 0u32;
    // Сколько кадров уже отдано кодировщику. Нужно, чтобы сверять звук с
    // часами: loopback молчит, пока в системе ничего не звучит, и пауза
    // иначе выпадает из потока — весь следующий звук уехал бы вперёд
    // относительно картинки ровно на длину паузы.
    let mut fed = 0u64;
    // Отставание больше этого и заполняется тишиной. Меньшее — обычная
    // задержка буфера, её трогать нельзя.
    let lag_limit = u64::from(format.rate) / 10;
    let silence_frames = (format.rate / 10).max(1) as usize;

    while !stopped.load(Ordering::Relaxed) {
        let ptt_pressed = ptt_key != 0 && ptt_key_down(ptt_key);
        meters.set_ptt(ptt_pressed);
        // SAFETY: клиент жив; возвращённые указатели действительны до
        // ReleaseBuffer.
        let reading = unsafe {
            let padding = client.GetCurrentPadding().unwrap_or(0);
            let available = buffer_frames.saturating_sub(padding);
            if available == 0 {
                None
            } else {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                match capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) {
                    Ok(()) if frames > 0 => Some((data, frames, flags)),
                    Ok(()) => {
                        let _ = capture.ReleaseBuffer(0);
                        None
                    }
                    Err(_) => None,
                }
            }
        };

        if let Some((data, frames, flags)) = reading {
            samples.clear();
            samples.resize(frames as usize * usize::from(channels), 0);
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let converted = if silent || data.is_null() {
                Ok(())
            } else {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        data,
                        usize::from(format.block_align) * frames as usize,
                    )
                };
                format.convert(bytes, frames as usize, &mut samples)
            };
            // SAFETY: буфер прочитан целиком, теперь его можно вернуть.
            unsafe {
                let _ = capture.ReleaseBuffer(frames);
            }

            match converted {
                Ok(()) => {
                    // Усиление микрофона: множим сэмплы и не даём выйти за
                    // пределы 16 бит, иначе вместо громкости получится треск.
                    if gain != 1.0 {
                        for sample in samples.iter_mut() {
                            *sample = (f32::from(*sample) * gain)
                                .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                                as i16;
                        }
                    }
                    // Push-to-talk: пока клавиша не зажата, микрофон молчит.
                    // Тишина всё равно уходит в кодировщик, чтобы дорожка не
                    // выпадала из потока и не уезжала относительно картинки.
                    if ptt && !ptt_pressed {
                        samples.fill(0);
                    }
                    meters.set_level(track, rms_level(&samples));
                    match encoder.feed(&samples, frames as usize) {
                        Ok(packets) => {
                            fed += u64::from(frames);
                            send_packets(sender, packets, track, source, dropped);
                        }
                        Err(e) => {
                            failures += 1;
                            if failures == 1 {
                                tracing::warn!(error = %e, "кодировщик AAC отказал");
                            }
                        }
                    }
                }
                Err(e) => {
                    meters.set_level(track, 0.0);
                    failures += 1;
                    if failures == 1 {
                        tracing::warn!(error = %e, "звук в неизвестном формате — пропускаю");
                    }
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }

        // Звук отстал от часов — значит, была пауза без данных. Заполняем
        // её тишиной порциями: длинная пауза добирается следующими
        // проходами, и на неё не выделяется память целиком.
        let expected = (started.elapsed().as_secs_f64() * f64::from(format.rate)) as u64;
        if expected > fed + lag_limit {
            let chunk = (expected - fed).min(silence_frames as u64) as usize;
            samples.clear();
            samples.resize(chunk * usize::from(channels), 0);
            meters.set_level(track, 0.0);
            match encoder.feed(&samples, chunk) {
                Ok(packets) => {
                    fed += chunk as u64;
                    send_packets(sender, packets, track, source, dropped);
                }
                Err(_) => failures += 1,
            }
        }
    }

    // SAFETY: клиент жив; остановка освобождает буферы.
    unsafe {
        let _ = client.Stop();
    }
    if let Ok(packets) = encoder.drain() {
        send_packets(sender, packets, track, source, dropped);
    }
    Ok(())
}

/// Кладёт пакеты в очередь, не блокируя поток захвата.
///
/// Если очередь переполнена, звук отстал сильнее, чем на несколько секунд.
/// Ждать нельзя: WASAPI перестанет отдавать данные, и отставание вырастет
/// ещё больше. Поэтому лишние пакеты отбрасываются, а потеря считается и
/// отмечается в журнале один раз за вызов.
fn send_packets(
    sender: &Sender<Event>,
    packets: Vec<EncodedPacket>,
    track: usize,
    source: Source,
    dropped: &AtomicU64,
) {
    let mut dropped_count = 0u64;
    for packet in packets {
        match sender.try_send(Event::Packet {
            data: packet.data,
            pts_100ns: packet.pts_100ns,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                dropped_count += 1;
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
    if dropped_count != 0 {
        tracing::warn!(
            source = source.title(),
            track,
            dropped = dropped_count,
            total_dropped = dropped.load(Ordering::Relaxed),
            "звуковая очередь переполнена — пакеты отброшены"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::TryRecvError;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn rms_уровень_отличает_тишину_от_сигнала() {
        assert_eq!(rms_level(&[]), 0.0);
        assert_eq!(rms_level(&[0, 0, 0, 0]), 0.0);
        assert!((rms_level(&[16_384, -16_384]) - 0.5).abs() < 0.000_1);
        assert!((rms_level(&[i16::MAX, i16::MIN]) - 1.0).abs() < 0.0001);
    }

    #[test]
    fn метры_разделяют_дорожки_и_ptt() {
        let meters = AudioMeters::default();
        meters.set_level(0, 0.25);
        meters.set_level(1, 0.75);
        meters.set_ptt(true);
        let levels = meters.levels();
        assert_eq!(levels.system, 0.25);
        assert_eq!(levels.microphone, 0.75);
        assert!(levels.ptt_pressed);
        meters.reset();
        assert_eq!(meters.levels(), AudioLevels::default());
    }

    #[test]
    fn send_packets_counts_drops_when_queue_is_full() {
        let (sender, events) = bounded(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let packets = vec![
            EncodedPacket {
                data: vec![0x12, 0x34],
                pts_100ns: 100_000,
            },
            EncodedPacket {
                data: vec![0x56, 0x78, 0x9a],
                pts_100ns: 200_000,
            },
        ];

        send_packets(&sender, packets, 1, Source::Microphone, &dropped);

        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(sender.len(), 1);
        match events.try_recv().expect("первый пакет принят") {
            Event::Packet { data, pts_100ns } => {
                assert_eq!(data, vec![0x12, 0x34]);
                assert_eq!(pts_100ns, 100_000);
            }
            event => panic!("ожидался AAC-пакет, получено {event:?}"),
        }
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
    }
}

/// Активное звуковое устройство: идентификатор и понятное имя.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// Перечисляет активные устройства для системного звука или микрофона.
///
/// У системного звука это устройства воспроизведения (петля), у
/// микрофона — устройства записи. Список нужен настройкам, чтобы
/// пользователь мог выбрать не только устройство по умолчанию.
pub fn devices(source: Source) -> Result<Vec<AudioDevice>> {
    // SAFETY: COM инициализируется на время вызова; парный вызов ниже.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let initialized = com.is_ok();
    let result = devices_inner(source);
    if initialized {
        // SAFETY: COM инициализирован этим вызовом.
        unsafe { CoUninitialize() };
    }
    result
}

fn devices_inner(source: Source) -> Result<Vec<AudioDevice>> {
    // SAFETY: COM инициализирован вызывающим; перечислитель живёт до конца.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("не удалось открыть список звуковых устройств")?;
    let flow = match source {
        Source::System => eRender,
        Source::Microphone => eCapture,
    };
    // SAFETY: перечислитель жив, flow — из перечисления.
    let collection: IMMDeviceCollection =
        unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
            .context("не удалось перечислить звуковые устройства")?;
    let count = unsafe { collection.GetCount() }.context("не удалось узнать число устройств")?;
    let mut result = Vec::new();
    for index in 0..count {
        let Ok(device) = (unsafe { collection.Item(index) }) else {
            continue;
        };
        let Ok(id_pointer) = (unsafe { device.GetId() }) else {
            continue;
        };
        let id = unsafe { pwstr_to_string(id_pointer) };
        // SAFETY: строка выделена WASAPI через CoTaskMemAlloc.
        unsafe { CoTaskMemFree(Some(id_pointer.0.cast())) };
        if id.is_empty() {
            continue;
        }
        let name = friendly_name(&device).unwrap_or_else(|| id.clone());
        result.push(AudioDevice { id, name });
    }
    Ok(result)
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: устройство живо; хранилище и значение освобождаются ниже.
    let store: IPropertyStore = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    // SAFETY: значение принадлежит хранилищу; строка освобождается после чтения.
    let name = unsafe {
        match PropVariantToStringAlloc(&value) {
            Ok(pointer) => {
                let text = pwstr_to_string(pointer);
                CoTaskMemFree(Some(pointer.0.cast()));
                Some(text)
            }
            Err(_) => None,
        }
    };
    // SAFETY: значение получено из хранилища и принадлежит вызывающему.
    unsafe {
        let _ = PropVariantClear(&mut value);
    }
    name.filter(|text| !text.is_empty())
}

unsafe fn pwstr_to_string(pointer: PWSTR) -> String {
    if pointer.0.is_null() {
        return String::new();
    }
    let mut length = 0usize;
    // SAFETY: строка с завершающим нулём, выделенная WASAPI/Propsys.
    while unsafe { *pointer.0.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: длина посчитана по живой строке.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(pointer.0, length) })
}

/// Устройство для источника: выбранное по идентификатору или по умолчанию.
///
/// Если выбранное устройство пропало (вынули наушники), запись не падает:
/// звук берётся с устройства по умолчанию.
fn endpoint(source: Source, device_id: &str) -> Result<IMMDevice> {
    // SAFETY: COM уже инициализирован на этом потоке.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("не удалось открыть список звуковых устройств")?;
    if !device_id.is_empty() {
        // Идентификатор WASAPI — строка UTF-16 с завершающим нулём.
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: перечислитель жив, wide жив до конца вызова.
        match unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) } {
            Ok(device) => return Ok(device),
            Err(_) => tracing::warn!(
                device = device_id,
                "звуковое устройство не найдено — беру по умолчанию"
            ),
        }
    }
    let flow = match source {
        Source::System => eRender,
        Source::Microphone => eCapture,
    };
    // SAFETY: перечислитель жив, роль и поток данных — из перечисления.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .with_context(|| format!("нет устройства по умолчанию: {}", source.title()))
}

/// Зажата ли клавиша прямо сейчас.
///
/// Старший бит `GetAsyncKeyState` означает «клавиша нажата в этот момент»;
/// младший — «нажималась с прошлого вызова», он здесь не нужен.
pub fn ptt_key_down(virtual_key: u32) -> bool {
    // SAFETY: GetAsyncKeyState не требует инициализации и безопасен для
    // любого виртуального кода.
    let state = unsafe { GetAsyncKeyState(virtual_key as i32) };
    (state as u16 & 0x8000) != 0
}

/// Формат звука, который отдаёт микшер.
#[derive(Debug, Clone, Copy)]
struct MixFormat {
    rate: u32,
    channels: u16,
    bits: u16,
    block_align: u16,
    sub_format: GUID,
}

impl MixFormat {
    /// Читает формат из структуры WASAPI.
    ///
    /// # Safety
    ///
    /// `pointer` должен указывать на живой `WAVEFORMATEX`.
    unsafe fn read(pointer: *const WAVEFORMATEX) -> Option<Self> {
        let base = unsafe { std::ptr::read_unaligned(pointer) };
        if base.nChannels == 0 || base.nSamplesPerSec == 0 || base.nBlockAlign == 0 {
            return None;
        }
        let sub_format = if base.wFormatTag == 0xFFFE && base.cbSize >= 22 {
            let extended =
                unsafe { std::ptr::read_unaligned(pointer as *const WAVEFORMATEXTENSIBLE) };
            extended.SubFormat
        } else if base.wFormatTag == 3 {
            SUBTYPE_FLOAT
        } else {
            SUBTYPE_PCM
        };
        Some(Self {
            rate: base.nSamplesPerSec,
            channels: base.nChannels,
            bits: base.wBitsPerSample,
            block_align: base.nBlockAlign,
            sub_format,
        })
    }

    /// Переводит звук микшера в PCM 16 бит, оставляя первые два канала.
    ///
    /// Кодировщик AAC принимает только PCM 16 бит. Многоканальный звук
    /// сводится к стерео: фронтальные каналы — это то, что слышит игрок.
    fn convert(&self, data: &[u8], frames: usize, out: &mut [i16]) -> Result<()> {
        let source_channels = usize::from(self.channels);
        let target_channels = source_channels.clamp(1, 2);
        let bytes_per_sample = usize::from(self.bits).div_ceil(8);
        let frame_bytes = usize::from(self.block_align);
        if frame_bytes < bytes_per_sample * source_channels {
            bail!("формат звука противоречив");
        }
        if out.len() < frames * target_channels {
            bail!("буфер для звука мал");
        }

        for frame in 0..frames {
            let base = frame * frame_bytes;
            for channel in 0..target_channels {
                let at = base + channel * bytes_per_sample;
                if at + bytes_per_sample > data.len() {
                    break;
                }
                let value = if self.sub_format == SUBTYPE_FLOAT && self.bits == 32 {
                    let value = f32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                    (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
                } else if self.sub_format == SUBTYPE_PCM && self.bits == 16 {
                    i16::from_le_bytes(data[at..at + 2].try_into().unwrap())
                } else if self.sub_format == SUBTYPE_PCM && self.bits == 24 {
                    let raw = (i32::from(data[at]))
                        | (i32::from(data[at + 1]) << 8)
                        | (i32::from(data[at + 2]) << 16);
                    ((raw << 8) >> 16) as i16
                } else if self.sub_format == SUBTYPE_PCM && self.bits == 32 {
                    let raw = i32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                    (raw >> 16) as i16
                } else {
                    bail!("звук {} бит не поддерживается", self.bits);
                };
                out[frame * target_channels + channel] = value;
            }
        }
        Ok(())
    }
}

/// Готовый AAC-пакет.
struct EncodedPacket {
    data: Vec<u8>,
    pts_100ns: u64,
}

/// Кодировщик AAC из Media Foundation.
struct AacEncoder {
    transform: IMFTransform,
    rate: u32,
    /// AudioSpecificConfig: нужен плееру, чтобы понять поток.
    asc: Vec<u8>,
    /// Кодировщик сам выделяет буферы вывода.
    provides_samples: bool,
    output_size: u32,
    /// Сколько сэмплов уже отдано кодировщику.
    fed: u64,
    /// Сколько пакетов уже получено.
    produced: u64,
}

impl AacEncoder {
    /// Создаёт и настраивает кодировщик.
    fn new(rate: u32, channels: u16, bitrate: u32) -> Result<Self> {
        let transform = unsafe { create_encoder() }?;

        let input = unsafe { MFCreateMediaType() }?;
        // SAFETY: типы настраиваются до SetInputType; кодировщик их копирует.
        unsafe {
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(channels) * 2)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                rate * u32::from(channels) * 2,
            )?;
            transform.SetInputType(0, &input, 0)?;
        }

        let output = unsafe { find_aac_type(&transform) }?;
        // SAFETY: значения из перечисления типов; после настройки тип
        // фиксируется и его можно прочитать обратно.
        unsafe {
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            transform.SetOutputType(0, &output, 0)?;
        }

        let real: IMFMediaType = unsafe { transform.GetOutputCurrentType(0) }?;
        let asc = unsafe {
            let size = real.GetBlobSize(&MF_MT_USER_DATA)?;
            let mut raw = vec![0u8; size as usize];
            real.GetBlob(&MF_MT_USER_DATA, &mut raw, None)?;
            // Перед AudioSpecificConfig идут 12 байт HEAACWAVEINFO.
            if raw.len() > 12 {
                raw[12..].to_vec()
            } else {
                raw
            }
        };
        if asc.is_empty() {
            bail!("кодировщик AAC не отдал параметры потока");
        }

        let info: MFT_OUTPUT_STREAM_INFO = unsafe { transform.GetOutputStreamInfo(0)? };
        // SAFETY: сообщения включают поток; ошибки не критичны.
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            transform,
            rate,
            asc,
            provides_samples: info.dwFlags & 0x100 != 0,
            output_size: info.cbSize.max(4096),
            fed: 0,
            produced: 0,
        })
    }

    /// Отдаёт кодировщику порцию PCM и забирает готовые пакеты.
    fn feed(&mut self, samples: &[i16], frames: usize) -> Result<Vec<EncodedPacket>> {
        if frames == 0 || samples.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = samples.len() * 2;
        let sample = unsafe { MFCreateSample() }?;
        let buffer = unsafe { MFCreateMemoryBuffer(bytes as u32) }?;
        unsafe {
            let mut pointer = std::ptr::null_mut();
            buffer.Lock(&mut pointer, None, None)?;
            std::ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), pointer, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            sample.AddBuffer(&buffer)?;
            let per_second = 10_000_000u64;
            sample.SetSampleTime((self.fed * per_second / u64::from(self.rate)) as i64)?;
            sample.SetSampleDuration((frames as u64 * per_second / u64::from(self.rate)) as i64)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("кодировщик AAC не принял звук")?;
        }
        self.fed += frames as u64;
        self.packets()
    }

    /// Забирает всё, что кодировщик уже успел сжать.
    fn packets(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        loop {
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };

            if !self.provides_samples {
                let sample = unsafe { MFCreateSample() }?;
                let buffer = unsafe { MFCreateMemoryBuffer(self.output_size) }?;
                unsafe { sample.AddBuffer(&buffer)? };
                output.pSample = std::mem::ManuallyDrop::new(Some(sample));
            }

            let mut status = 0u32;
            match unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status)
            } {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(e.into()),
            }

            // SAFETY: каждый указатель забирается ровно один раз.
            let sample = unsafe { std::mem::ManuallyDrop::take(&mut output.pSample) };
            let events = unsafe { std::mem::ManuallyDrop::take(&mut output.pEvents) };
            drop(events);
            let Some(sample) = sample else {
                break;
            };

            let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
            let length = unsafe { buffer.GetCurrentLength() }? as usize;
            let mut data = vec![0u8; length];
            if length > 0 {
                unsafe {
                    let mut pointer = std::ptr::null_mut();
                    buffer.Lock(&mut pointer, None, None)?;
                    std::ptr::copy_nonoverlapping(pointer, data.as_mut_ptr(), length);
                    buffer.Unlock()?;
                }
            }

            let pts_100ns = self.produced * AAC_FRAME * 10_000_000 / u64::from(self.rate);
            self.produced += 1;
            packets.push(EncodedPacket { data, pts_100ns });
        }
        Ok(packets)
    }

    /// Дописывает хвост: кодировщик держит несколько пакетов наперёд.
    fn drain(&mut self) -> Result<Vec<EncodedPacket>> {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.packets()
    }
}

/// Создаёт AAC-кодировщик из установленных в Windows.
unsafe fn create_encoder() -> Result<IMFTransform> {
    let wanted = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        windows::Win32::Media::MediaFoundation::MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_ALL,
            None,
            Some(&wanted),
            &mut activate,
            &mut count,
        )?;
    }
    if count == 0 || activate.is_null() {
        bail!("в Windows нет кодировщика AAC");
    }
    let list = unsafe { std::slice::from_raw_parts(activate, count as usize) };
    let first = list.iter().flatten().next();
    let transform = first.map(|first| unsafe { first.ActivateObject::<IMFTransform>() });
    unsafe { CoTaskMemFree(Some(activate.cast())) };
    transform
        .context("кодировщик AAC не активировался")?
        .context("кодировщик AAC не создался")
}

/// Ищет среди выходных типов AAC.
unsafe fn find_aac_type(transform: &IMFTransform) -> Result<IMFMediaType> {
    for index in 0..16 {
        let Ok(kind) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
            break;
        };
        let subtype = unsafe { kind.GetGUID(&MF_MT_SUBTYPE) }?;
        if subtype == MFAudioFormat_AAC {
            return Ok(kind);
        }
    }
    bail!("кодировщик AAC не предлагает тип AAC")
}
