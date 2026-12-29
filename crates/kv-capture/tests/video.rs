//! Проверка кодировщика NVENC на настоящей видеокарте.
//!
//! Тест создаёт сеанс на устройстве Direct3D 11, кодирует несколько кадров и
//! проверяет, что на выходе получились осмысленные данные: SPS и PPS от
//! кодек��, ключевой кадр и ненулевые пакеты.
//!
//! Требуется видеокарта NVIDIA, поэтому помечен `ignore`: на машинах без неё
//! запись и невозможна.
//!
//! Если задан `KVIDIA_VIDEO_OUT`, закодированные пакеты сохраняются в файл
//! вместе с SPS и PPS — получившийся файл можно открыть в плеере.

use std::time::Duration;

use kv_capture::encoder::nv::NvEncoder;
use kv_capture::encoder::{EncodeParams, VideoEncoder};
use kv_capture::wgc;

/// Устройство Direct3D 11, переданное NVENC.
///
/// Держит интерфейс живым всё время, пока им пользуются: если отпустить
/// ссылку раньше, кодировщик получит указатель на освобождённый объект.
struct Device {
    inner: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    _context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
}

impl Device {
    fn create() -> Option<Self> {
        let adapter = wgc::nvidia_adapter()?;
        let (inner, _context) = wgc::create_device_on(&adapter).ok()?;
        Some(Self { inner, _context })
    }

    /// Указатель на объект, как его ждёт NVENC.
    fn as_raw(&self) -> *mut std::ffi::c_void {
        use windows::core::Interface;
        self.inner.as_raw()
    }
}

#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn кодировщик_кодирует_кадры() {
    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 2000,
        keyframe_seconds: 1,
        ..Default::default()
    };

    let Some(device) = Device::create() else {
        return;
    };
    let mut encoder =
        NvEncoder::new(params.clone(), device.as_raw()).expect("NVENC создаёт кодировщик");

    // Кадры с разным содержимым: на одноцветном кодировщик может закодировать
    // кадр почти в ноль байт, и результат ничего бы не доказывал.
    let mut packets = Vec::new();
    for step in 0..24u64 {
        let frame = moving_gradient(params.width as usize, params.height as usize, step as u32);
        packets.extend(
            encoder
                .encode(&frame, step * 333_333)
                .unwrap_or_else(|e| panic!("кадр {step} не принят: {e:#}")),
        );
    }
    eprintln!("пакетов до сброса: {}", packets.len());
    packets.extend(encoder.flush().expect("сброс отрабатывает"));

    // Параметры потока обязаны быть: без них файл не откроется.
    let headers = encoder.headers();
    assert!(!headers.is_empty(), "NVENC должен вернуть SPS и PPS");
    assert!(
        headers.len() >= 8,
        "параметры потока подозрительно короткие: {} байт",
        headers.len()
    );

    assert!(!packets.is_empty(), "кодировщик не выдал ни одного пакета");
    assert!(
        packets.iter().any(|p| p.keyframe),
        "должен быть хотя бы один ключевой кадр"
    );

    let total: usize = packets.iter().map(|p| p.data.len()).sum();
    assert!(
        total > 1000,
        "суммарно закодировано слишком мало: {total} байт"
    );

    // Данные идут NAL-единицами с длиной впереди: четыре байта длины,
    // затем тип единицы в её младших битах.
    //
    // 7 — параметры кодирования (SPS), 8 — параметры кадра (PPS),
    // 1 — кадр с предсказанием, 5 — ключевой кадр.
    let mut types = Vec::new();
    let mut offset = 0usize;
    while offset + 4 <= packets[0].data.len() {
        let length = u32::from_be_bytes(
            packets[0].data[offset..offset + 4]
                .try_into()
                .expect("четыре байта"),
        ) as usize;
        if length == 0 || offset + 4 + length > packets[0].data.len() {
            break;
        }
        types.push(packets[0].data[offset + 4] & 0x1f);
        offset += 4 + length;
    }

    assert!(
        types.contains(&7) || types.contains(&8),
        "в первом пакете нет параметров кодирования: {types:?}"
    );
    assert!(
        types.iter().any(|t| *t == 1 || *t == 5),
        "в первом пакете нет ни одного кадра: {types:?}"
    );

    eprintln!(
        "пакетов: {}, всего байт: {}, параметров потока: {}, типы в первом: {types:?}",
        packets.len(),
        total,
        headers.len()
    );

    // Артефакт для ручной проверки в плеере.
    if let Ok(path) = std::env::var("KVIDIA_VIDEO_OUT") {
        let mut raw = headers.clone();
        for packet in &packets {
            raw.extend_from_slice(&packet.data);
        }
        std::fs::write(&path, &raw).expect("файл записывается");
        eprintln!("поток: {path} ({} байт)", raw.len());
    }
}

/// Кадр, содержимое которого меняется от шага к шагу.
fn moving_gradient(width: usize, height: usize, step: u32) -> Vec<u8> {
    let mut frame = vec![0u8; width * height * 4];
    for (y, row) in frame.chunks_exact_mut(width * 4).enumerate() {
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            pixel[0] = ((x + step as usize * 8) % 256) as u8;
            pixel[1] = ((y + step as usize * 8) % 256) as u8;
            pixel[2] = ((x + y + step as usize * 4) % 256) as u8;
            pixel[3] = 255;
        }
    }
    frame
}

/// Кодирование должно идти быстрее реального времени.
///
/// При 640×360 и 30 кадрах в секунду запас большой; если проверка не
/// проходит, значит кодирование ушло на процессор — то есть NVENC не
/// задействован.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn кодирование_успевает_за_кадр() {
    let params = EncodeParams {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 8000,
        keyframe_seconds: 2,
        ..Default::default()
    };

    let Some(device) = Device::create() else {
        return;
    };
    let mut encoder =
        NvEncoder::new(params.clone(), device.as_raw()).expect("NVENC создаёт кодировщик");

    let frame = moving_gradient(params.width as usize, params.height as usize, 0);
    let start = std::time::Instant::now();
    for step in 0..60u64 {
        encoder
            .encode(&frame, step * 166_667)
            .unwrap_or_else(|e| panic!("кадр {step} не принят: {e:#}"));
    }
    let elapsed = start.elapsed();

    // Бюджет зависит от сборки: в отладочной основное время уходит на
    // преобразование кадра в YUV, а оно без оптимизаций в разы медленнее.
    // В обычной сборке кодировщик укладывается в реальное время с запасом.
    let budget = if cfg!(debug_assertions) {
        Duration::from_secs(4)
    } else {
        Duration::from_secs(1)
    };
    assert!(
        elapsed < budget,
        "60 кадров 720p кодировались за {elapsed:?} — медленнее реального времени"
    );

    eprintln!("60 кадров 720p за {elapsed:?}");
}

/// Перечисляет графические адаптеры.
///
/// NVENC работает только на дискретной карте NVIDIA. Устройство D3D, созданное
/// без указания адаптера, берётся по умолчанию — а это на ноутбуке обычно
/// встроенная графика, с которой кодировщик не работает.
#[test]
fn адаптеры_перечисляются() {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(value) => value,
        Err(error) => {
            eprintln!("не удалось получить фабрику DXGI: {error:?}");
            return;
        }
    };

    for index in 0..8u32 {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(value) => value,
            Err(_) => break,
        };
        let desc = unsafe { adapter.GetDesc1() }.ok();
        let name = desc
            .as_ref()
            .map(|d| String::from_utf16_lossy(&d.Description[..]))
            .unwrap_or_default();
        // Флаг программного адаптера: WARP, на нём кодировщик не работает.
        let software = desc.as_ref().is_some_and(|d| d.Flags & 2 != 0);
        eprintln!("адаптеры[{index}]: {name} (программный: {software})");
    }
}

/// Свойства кодировщика и поддерживаемые форматы.
///
/// Показывает, что сеанс считает о себе: сколько у него кодирующих
/// устройств, какие форматы кадра он принимает и какие разрешения допускает.
/// Если кодирующих устройств ноль, запись невозможна в принципе, и никакие
/// настройки не помогут.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn свойства_кодировщика() {
    use kv_capture::encoder::nvenc::{Api, CODEC_H264};

    let Some(device) = Device::create() else {
        return;
    };
    let api = Api::load().expect("драйвер загружается");
    let (session, status) = api.open_session(device.as_raw());
    assert!(!session.is_null(), "сеанс не открылся: {status}");

    // Индексы — позиции в перечислении `NV_ENC_CAPS` заголовка SDK.
    let caps: [(u32, &str); 14] = [
        (49, "кодирующих устройств"),
        (16, "макс. ширина"),
        (17, "макс. высота"),
        (0, "макс. B-кадров"),
        (1, "режимы потока (битовая маска)"),
        (2, "полевая кодировка"),
        (7, "CABAC"),
        (33, "кодирование 4:4:4 (полная цветность)"),
        (34, "кодирование без потерь"),
        (37, "опережение"),
        (30, "асинхронное кодирование"),
        (42, "динамический запрос мощности"),
        (23, "чтение по подкадрам"),
        (24, "кодировка с ограничениями"),
    ];

    for (index, name) in caps {
        // SAFETY: сессия открыта, CODEC_H264 — корректный GUID кодека.
        match unsafe { api.encode_cap(session, CODEC_H264.as_ptr(), index) } {
            Ok(value) => eprintln!("ВОЗМОЖНОСТЬ {index} {name} = {value}"),
            Err(error) => eprintln!("ВОЗМОЖНОСТЬ {index} {name} — ошибка: {error}"),
        }
    }

    // SAFETY: сессия открыта, ресурсы для неё не создавались.
    unsafe { api.close_session(session) };
}

/// Форматы, которые сеанс принимает в буфер кадра.
///
/// Буфер можно создать только после инициализации кодировщика: до неё
/// сеанс ещё не готов принимать кадры.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn форматы_входа() {
    use kv_capture::encoder::nv::NvEncoder;
    use kv_capture::encoder::{EncodeParams, VideoEncoder};

    let Some(device) = Device::create() else {
        return;
    };
    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 2000,
        keyframe_seconds: 1,
        ..Default::default()
    };

    // Создание кодировщика само по себе проверяет формат: он запрашивается
    // у драйвера и при несовместимости пишется предупреждение.
    let mut encoder = match NvEncoder::new(params.clone(), device.as_raw()) {
        Ok(encoder) => encoder,
        Err(problem) => {
            eprintln!("кодировщик не создался: {problem:#}");
            return;
        }
    };

    let frame = moving_gradient(params.width as usize, params.height as usize, 0);
    match encoder.encode(&frame, 0) {
        Ok(packets) => eprintln!("пакетов: {}", packets.len()),
        Err(problem) => eprintln!("кадр не принят: {problem:#}"),
    }
}

/// Кодировщик на каждом адаптере по отдельности.
///
/// Устройство Direct3D, созданное без указания адаптера, достаётся тому, кто
/// подключён к экрану, — а это не обязательно карта с кодировщиком. Сеанс при
/// этом может открыться, а кадры не кодироваться. Поэтому перебираем адаптеры
/// и смотрим, на каком запись идёт.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn кодирование_на_каждом_адаптере() {
    use kv_capture::encoder::nv::NvEncoder;
    use kv_capture::encoder::{EncodeParams, VideoEncoder};
    use windows::core::Interface;

    let adapters = kv_capture::wgc::hardware_adapters();
    assert!(!adapters.is_empty(), "не найдено ни одного адаптера");

    // Формат задаётся переменной окружения: так один и тот же тест
    // перебирает все форматы, которые кодировщик вообще способен принять.
    let formats: [(&str, i32); 2] = [
        ("IYUV (плоский YUV 4:2:0)", 0x0000_0100),
        ("NV12 (полу-плоский YUV 4:2:0)", 0x0000_0001),
    ];

    for adapter in &adapters {
        let name = kv_capture::wgc::adapter_name(adapter);
        let (device, _context) = match kv_capture::wgc::create_device_on(adapter) {
            Ok(pair) => pair,
            Err(problem) => {
                eprintln!("АДАПТЕР {name}: устройство не создалось — {problem}");
                continue;
            }
        };
        let raw = device.as_raw();

        for (label, format) in formats {
            let params = EncodeParams {
                width: 640,
                height: 360,
                fps: 30,
                bitrate_kbps: 2000,
                keyframe_seconds: 1,
                buffer_format: format,
                ..Default::default()
            };

            let mut encoder = match NvEncoder::new(params.clone(), raw) {
                Ok(encoder) => encoder,
                Err(problem) => {
                    eprintln!("ФОРМАТ {label}: кодировщик не создался — {problem:#}");
                    continue;
                }
            };

            let frame = moving_gradient(params.width as usize, params.height as usize, 0);
            match encoder.encode(&frame, 0) {
                Ok(packets) => {
                    let total: usize = packets.iter().map(|p| p.data.len()).sum();
                    eprintln!("ФОРМАТ {label}: пакетов {}, байт {}", packets.len(), total);
                }
                Err(problem) => eprintln!("ФОРМАТ {label}: кадр не принят — {problem:#}"),
            }
        }
    }
}

/// Версия API, которую понимает установленный драйвер.
///
/// Заголовки взяты из SDK 13.1, а драйвер на машине может быть новее. Если
/// так, раскладка структур может отличаться, и искать ошибку нужно не в коде,
/// а в версиях.
#[test]
fn версия_драйвера_известна() {
    use kv_capture::encoder::nvenc::Api;

    let version = Api::max_supported_version().expect("драйвер отвечает");
    let major = version & 0xff;
    let minor = (version >> 24) & 0xff;
    eprintln!("ДРАЙВЕР поддерживает API {major}.{minor} (сырое {version:#x})");
    assert!(major >= 13, "драйвер должен быть не старше SDK 13");
}

/// Режим распределения бит должен влиять на результат.
///
/// При постоянном битрейте файл получается предсказуемым, при переменном —
/// тем же размером, но качество выше. Проверяем, что оба режима дают
/// разный результат: иначе переключатель в настройках ничего не делает.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn режимы_потока_различаются() {
    let Some(device) = Device::create() else {
        return;
    };
    let mut sizes = Vec::new();

    for (label, mode) in [("качество", 1), ("размер", 2)] {
        let params = EncodeParams {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_seconds: 1,
            rate_control: mode,
            ..Default::default()
        };

        let mut encoder =
            NvEncoder::new(params.clone(), device.as_raw()).expect("NVENC создаёт кодировщик");

        // Кадры меняются: так видно разницу в том, как биты тратятся.
        let mut total = 0usize;
        for step in 0..30u64 {
            let frame = moving_gradient(params.width as usize, params.height as usize, step as u32);
            total += encoder
                .encode(&frame, step * 333_333)
                .expect("кадр принят")
                .iter()
                .map(|p| p.data.len())
                .sum::<usize>();
        }
        eprintln!("РЕЖИМ {label}: всего {total} байт");
        sizes.push(total);
    }

    assert_ne!(
        sizes[0], sizes[1],
        "режимы потока дали одинаковый результат — переключатель не работает"
    );
    // При постоянном битрейте кодировщик обязан уложиться в бюджет, и
    // результат получается меньше: иначе бюджет просто не соблюдался бы.
    assert!(
        sizes[1] < sizes[0],
        "режим «размер» должен укладываться в бюджет: {} против {}",
        sizes[1],
        sizes[0]
    );
}

/// Готовый файл: кодировщик плюс контейнер.
///
/// Проверяется то, что важно пользователю: файл записался, в нём есть
/// кадры, и параметры кодирования на месте.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn получается_настоящий_файл() {
    use kv_capture::encoder::nv::NvEncoder;
    use kv_capture::encoder::{EncodeParams, VideoEncoder};
    use kv_capture::mp4::Mp4Writer;

    let dir = std::env::temp_dir().join("kv-video-test");
    let _ = std::fs::create_dir_all(&dir);
    // Имя латиницей: медиа-стек Windows не любит не-ASCII в путях и
    // отвечает отказом, а это ничего не говорит о самом файле.
    let path = dir.join("probe.mp4");
    let _ = std::fs::remove_file(&path);

    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 4000,
        keyframe_seconds: 1,
        ..Default::default()
    };

    // На ноутбуке устройство по умолчанию может быть встроенной графикой
    // без NVENC. Для проверки контейнера явно выбираем NVIDIA.
    let adapter = kv_capture::wgc::nvidia_adapter().expect("адаптер NVIDIA найден");
    let (inner, _context) = kv_capture::wgc::create_device_on(&adapter)
        .expect("устройство Direct3D на NVIDIA создаётся");
    let device = Device { inner, _context };
    let mut encoder =
        NvEncoder::new(params.clone(), device.as_raw()).expect("NVENC создаёт кодировщик");

    let mut writer = Mp4Writer::create(
        &path,
        params.width,
        params.height,
        params.fps,
        &encoder.headers(),
        params.codec,
    )
    .expect("файл создан");

    let mut frames = 0usize;
    for step in 0..90u64 {
        let frame = moving_gradient(params.width as usize, params.height as usize, step as u32);
        for packet in encoder.encode(&frame, step * 333_333).expect("кадр принят") {
            writer
                .write_sample(&packet.data, packet.keyframe, packet.pts_100ns)
                .expect("кадр записан");
            frames += 1;
        }
    }
    for packet in encoder.flush().expect("сброс отработал") {
        writer
            .write_sample(&packet.data, packet.keyframe, packet.pts_100ns)
            .expect("кадр записан");
        frames += 1;
    }
    writer.finish().expect("файл закрыт");

    eprintln!("ФАЙЛ: {} ({} кадров)", path.display(), frames);
    let size = std::fs::metadata(&path).expect("файл на месте").len();
    eprintln!("РАЗМЕР: {size} байт");
    assert!(size > 1000, "файл подозрительно мал: {size} байт");
    assert!(frames > 10, "кадров слишком мало: {frames}");

    // Сама Windows должна понимать файл: читаем его медиа-стеком.
    let read = read_by_media_foundation(&path);
    eprintln!("РАЗБОР СИСТЕМЫ: {read:?}");
    let (sample_bytes, _) = read.map_err(|e| e).unwrap_or_default();
    assert!(sample_bytes > 0, "медиа-стек Windows не понял наш файл");

    let _ = std::fs::remove_file(&path);
}

/// Читает файл средствами Media Foundation — тем же разборщиком, которым
/// пользуется сам Windows.
///
/// Так проверяется не наш собственный разбор, а то, понимает ли файл
/// система: если понимает, его поймёт и любой плеер.
fn read_by_media_foundation(path: &std::path::Path) -> Result<(u32, u32), String> {
    use windows::Win32::Media::MediaFoundation::*;

    // Запуск медиа-стека: он считает, сколько раз запускался.
    // SAFETY: вызов безопасен в любом потоке.
    unsafe {
        let _ = MFStartup(MF_VERSION, 0);
    }

    let wide = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();

    // SAFETY: путь передан в виде UTF-16 с нулём в конце, указатели — на
    // живые переменные.
    unsafe {
        let reader = match MFCreateSourceReaderFromURL(windows::core::PCWSTR(wide.as_ptr()), None) {
            Ok(reader) => reader,
            Err(problem) => return Err(format!("разборщик не открыл файл: {problem:?}")),
        };

        // Родной тип видеопотока: он должен существовать, иначе файл для
        // системы просто не видео.
        let media_type =
            match reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0) {
                Ok(media_type) => media_type,
                Err(problem) => return Err(format!("нет видеопотока: {problem:?}")),
            };

        // А главное — кадр должен читаться. Если разборщик отдал кадр с
        // данными, значит контейнер и поток разобраны верно: система поняла
        // файл так, как его понял бы любой плеер.
        let mut sample: Option<IMFSample> = None;
        let mut timestamp = 0i64;
        let mut flags = 0u32;
        let read = reader.ReadSample(
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
            0,
            None,
            Some(&mut flags),
            Some(&mut timestamp),
            Some(&mut sample),
        );
        if let Err(problem) = read {
            return Err(format!("кадр не прочитан: {problem:?}"));
        }
        let sample = match sample {
            Some(sample) => sample,
            None => return Err("разборщик не отдал ни одного кадра".to_string()),
        };
        let length = sample
            .GetTotalLength()
            .map_err(|e| format!("у кадра нет данных: {e:?}"))?;
        if length == 0 {
            return Err("кадр пустой".to_string());
        }

        let _ = media_type;
        Ok((length, timestamp.unsigned_abs() as u32))
    }
}

/// Путь через видеокарту: кадр не покидает VRAM.
///
/// Это главный путь для записи: ни копирования в процессор, ни преобразования
/// на процессоре. Проверяется, что кадр из захвата кодируется прямо из
/// текстуры и что поток получается настоящим.
/// Диагностика захвата: что именно сейчас удаётся снять.
///
/// Проверяются оба источника — монитор и окно. Разница между ними многое
/// говорит: если окно снимается, а монитор нет, дело в драйвере и DWM, а
/// не в коде.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn что_захватывается() {
    use kv_capture::wgc::{Capture, Source};
    use std::time::Duration;

    // Сначала монитор.
    match kv_capture::monitor::primary() {
        Ok(primary) => {
            eprintln!("МОНИТОР: {}", primary.device_name);
            match Capture::monitor(&primary.device_name) {
                Ok(capture) => {
                    let (w, h) = capture.size();
                    eprintln!("  размер: {w}×{h}");
                    match capture.next_frame_texture(Duration::from_secs(4)) {
                        Ok(_) => eprintln!("  КАДР ЕСТЬ"),
                        Err(e) => eprintln!("  КАДРА НЕТ: {e:#}"),
                    }
                }
                Err(e) => eprintln!("  ЗАХВАТ НЕ ОТКРЫЛСЯ: {e:#}"),
            }
        }
        Err(e) => eprintln!("МОНИТОР: не найден: {e:#}"),
    }

    // Теперь окно: то, что сейчас на экране.
    let foreground = unsafe {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        GetForegroundWindow()
    };
    eprintln!("ОКНО: {foreground:?}");
    match Capture::open(Source::Window(foreground)) {
        Ok(capture) => {
            let (w, h) = capture.size();
            eprintln!("  размер: {w}×{h}");
            match capture.next_frame_texture(Duration::from_secs(4)) {
                Ok(_) => eprintln!("  КАДР ЕСТЬ"),
                Err(e) => eprintln!("  КАДРА НЕТ: {e:#}"),
            }
        }
        Err(e) => eprintln!("  ЗАХВАТ НЕ ОТКРЫЛСЯ: {e:#}"),
    }
}

/// Отдаёт ли захват кадры, когда на экране ничего не меняется.
///
/// Если кадры идут только после изменения картинки, запись должна
/// повторять последний кадр: иначе на неподвижном экране видео встанет.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn кадры_зависят_от_изменения_экрана() {
    use kv_capture::wgc::Capture;
    use std::time::{Duration, Instant};

    let primary = kv_capture::monitor::primary().expect("монитор есть");
    let capture = Capture::monitor(&primary.device_name).expect("захват открывается");

    let started = Instant::now();
    capture
        .next_frame_texture(Duration::from_secs(5))
        .expect("первый кадр");
    eprintln!("ПЕРВЫЙ КАДР через {:?}", started.elapsed());

    // Экран не трогаем: ждать второй кадр.
    let started = Instant::now();
    let quiet = capture.next_frame_texture(Duration::from_secs(5));
    eprintln!(
        "В ПОКОЕ: {:?} ({:?})",
        started.elapsed(),
        quiet.as_ref().err().map(|e| e.to_string())
    );

    // Теперь двигаем курсор: экран меняется.
    let started = Instant::now();
    let jiggle = || {
        for step in 0..20 {
            let x = 100 + step * 7;
            let y = 100 + (step % 3) * 5;
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
                let _ = SetCursorPos(x, y);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    let mover = std::thread::spawn(jiggle);
    let moved = capture.next_frame_texture(Duration::from_secs(5));
    mover.join().ok();
    eprintln!(
        "ПОСЛЕ ДВИЖЕНИЯ: {:?} ({:?})",
        started.elapsed(),
        moved.as_ref().err().map(|e| e.to_string())
    );
}

/// Запись идёт и файл получается настоящим.
///
/// Проверяется весь путь: захват, кодирование, контейнер и запись на диск.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn запись_даёт_файл() {
    use kv_capture::encoder::EncodeParams;
    use kv_capture::recorder::{Recorder, Request};

    let recorder = Recorder::start();
    // Журнал нужен: без него сбой в конвейере не виден.
    kv_core::init_logging(kv_core::LogLevel::Info).ok();
    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 4000,
        keyframe_seconds: 1,
        ..Default::default()
    };

    let outcome = recorder
        .request(Request::Record {
            target: kv_capture::recorder::Target::Desktop,
            params,
            folder: None,
            template: String::new(),
        })
        .expect("запись началась");
    eprintln!("СТАРТ: {}", outcome.message);

    // Первый кадр от захвата приходит не сразу: Windows настраивает
    // дублирование экрана. Ждём по счётчику, а не фиксированное время.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let frames = recorder
            .counters()
            .frames
            .load(std::sync::atomic::Ordering::Relaxed);
        if frames > 0 || std::time::Instant::now() > deadline {
            eprintln!("ЗАКОДИРОВАНО КАДРОВ: {frames}");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // Ещё пара секунд: в файле должно быть несколько кадров, а не один.
    std::thread::sleep(std::time::Duration::from_secs(2));
    let frames = recorder
        .counters()
        .frames
        .load(std::sync::atomic::Ordering::Relaxed);
    eprintln!("ВСЕГО КАДРОВ: {frames}");
    assert!(frames >= 10, "кадров слишком мало: {frames}");

    let outcome = recorder
        .request(Request::Stop)
        .expect("запись остановилась");
    eprintln!("СТОП: {}", outcome.message);

    let file = outcome.file.expect("файл должен быть");
    let size = std::fs::metadata(&file).expect("файл на месте").len();
    eprintln!("ФАЙЛ: {} ({} байт)", file.display(), size);
    assert!(size > 10_000, "файл подозрительно мал: {size} байт");

    // Файл должен открываться: проверяем тем же разборщиком, что и система.
    let read = read_by_media_foundation(&file);
    eprintln!("РАЗБОР СИСТЕМЫ: {read:?}");
    assert!(read.is_ok(), "медиа-стек Windows не понял наш файл");

    let _ = std::fs::remove_file(&file);
}

/// Растягивание: кадр 4:3 должен стать широким.
///
/// Проверяется на настоящей видеокарте: растягивает сама система, и
/// проверить это можно только с ней.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn растягивание_делает_широкий_кадр() {
    use kv_capture::stretch::{Mode, Scaler};
    use kv_capture::wgc::Capture;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    let primary = kv_capture::monitor::primary().expect("монитор есть");
    let capture = Capture::monitor(&primary.device_name).expect("захват открывается");

    // Кадр 4:3, как у старых игр.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1024,
        Height: 768,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut source: Option<ID3D11Texture2D> = None;
    unsafe {
        capture
            .device()
            .CreateTexture2D(&desc, None, Some(&mut source))
            .expect("текстура создаётся");
    }
    let source = source.expect("текстура есть");

    // Широкий размер считается по пропорциям 16:9.
    let target = kv_capture::stretch::wide_size((1024, 768));
    assert_eq!(target, (1366, 768), "ширина должна быть 1366");

    let mut scaler = Scaler::new(Mode::Wide, target, kv_capture::shader::Adjust::default());
    let stretched = scaler
        .apply(capture.device(), capture.context(), &source)
        .expect("кадр растягивается");

    let mut stretched_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { stretched.GetDesc(&mut stretched_desc) };
    assert_eq!(stretched_desc.Width, 1366);
    assert_eq!(stretched_desc.Height, 768);
}

/// Момент сохраняется в отдельный файл.
///
/// Кольцо живёт в памяти, а в файл попадает только по команде. Значит
/// проверять надо и то, что кольцо копит кадры, и то, что сохранённый файл
/// открывается системой.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn момент_сохраняется_в_файл() {
    use kv_capture::encoder::EncodeParams;
    use kv_capture::recorder::{Recorder, Request, Target};

    let recorder = Recorder::start();
    kv_core::init_logging(kv_core::LogLevel::Info).ok();

    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 4000,
        keyframe_seconds: 1,
        ..Default::default()
    };

    let outcome = recorder
        .request(Request::Moments {
            target: Target::Desktop,
            params,
            folder: None,
            buffer_seconds: 30,
            save_seconds: 5,
            memory_mb: 256,
            memory_only: true,
        })
        .expect("моменты включились");
    eprintln!("СТАРТ: {}", outcome.message);

    // Ждём, пока кольцо наберёт кадров.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let frames = recorder
            .counters()
            .frames
            .load(std::sync::atomic::Ordering::Relaxed);
        if frames >= 5 || std::time::Instant::now() > deadline {
            eprintln!("В КОЛЬЦЕ КАДРОВ: {frames}");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let outcome = recorder
        .request(Request::SaveMoment {
            seconds: None,
            highlight: false,
        })
        .expect("момент сохранён");
    eprintln!("СОХРАНЕНИЕ: {}", outcome.message);
    let file = outcome.file.expect("файл момента должен быть");

    let size = std::fs::metadata(&file).expect("файл на месте").len();
    eprintln!("ФАЙЛ: {} ({} байт)", file.display(), size);
    assert!(size > 10_000, "файл подозрительно мал: {size} байт");

    let read = read_by_media_foundation(&file);
    eprintln!("РАЗБОР СИСТЕМЫ: {read:?}");
    assert!(read.is_ok(), "медиа-стек Windows не понял файл момента");

    let _ = std::fs::remove_file(&file);
}

/// Открытие сеанса — самый первый шаг. Если он падает, остальное нет смысла
/// проверять: сначала выясняется, где именно.
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn сеанс_открывается() {
    use kv_capture::encoder::nvenc::Api;

    let Some(device) = Device::create() else {
        return;
    };
    let api = Api::load().expect("драйвер загружается");

    let (session, status) = api.open_session(device.as_raw());
    assert!(!session.is_null(), "сеанс не открылся: статус {status}");
    // SAFETY: сессия открыта, ресурсы для неё не создавались.
    unsafe { api.close_session(session) };
}

/// Разрешение захвата должно совпадать с разрешением кодировщика.
///
/// Иначе кадры откапливались бы по одной части, и картинка «поехала».
#[test]
#[ignore = "требуется видеокарта NVIDIA"]
fn разрешения_согласованы() {
    let Ok(primary) = kv_capture::monitor::primary() else {
        return;
    };
    let capture = wgc::Capture::monitor(&primary.device_name).expect("захват открывается");
    let (width, height) = capture.size();

    let params = EncodeParams {
        width,
        height,
        ..Default::default()
    };
    let Some(device) = Device::create() else {
        return;
    };
    let encoder =
        NvEncoder::new(params.clone(), device.as_raw()).expect("NVENC создаёт кодировщик");

    assert_eq!(encoder.params().width, width);
    assert_eq!(encoder.params().height, height);
    // Приведение к чётным: кодировщик округляет нечётный размер, и итоговое
    // разрешение перестало бы совпадать с захватом.
    assert_eq!(width % 2, 0, "разрешение монитора должно быть чётным");
    assert_eq!(height % 2, 0, "разрешение монитора должно быть чётным");
}
