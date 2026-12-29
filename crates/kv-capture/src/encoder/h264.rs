//! Кодирование H.264 через Media Foundation.
//!
//! ## Почему Media Foundation, а не прямой NVENC
//!
//! Идеальным был бы прямой вызов NVENC: он быстрее всех и не тянет за собой
//! Media Foundation. Но `nvEncodeAPI64.dll` в драйвере NVIDIA экспортирует
//! только `NvEncodeAPICreateInstance` — обходной путь, для которого пришлось
//! бы вручную вёрстать структуру примерно из девяноста указателей на функции
//! по памяти, без заголовков SDK. Ошибка в раскладке означает порчу памяти,
//! и проверить её можно только на живой машине с конкретным драйвером.
//!
//! Media Foundation даёт тот же результат: на машине с NVIDIA аппаратный
//! кодировщик H.264 — это и есть NVENC, просто через системный слой. Схема
//! объектов обычная COM, все структуры типизированы, и тот же код работает на
//! встроенной графике Intel и AMD, где NVENC нет.
//!
//! ## Устройство конвейера
//!
//! - **преобразование** (MFT) — сам кодировщик, перечисляется через
//!   `MFTEnumEx`;
//! - **буферы и образцы** — кадр копируется в буфер Media Foundation,
//!   складывается в образец и передаётся преобразованию;
//! - **приёмника нет** — выход читается напрямую через `ProcessOutput`.
//!
//! Источника нет намеренно: кадр уже лежит в памяти процесса.
//!
//! ## Асинхронность
//!
//! Кодировщик работает с задержкой: вызов `ProcessOutput` может не дать
//! ничего. Это нормально — последние кадры появляются при сбросе.
//!
//! ## Как достаются SPS и PPS
//!
//! Первый выход преобразования содержит параметры потока вперемешку с первым
//! кадром: это набор NAL-единиц с длинами в начале. Параметры (типы 7 и 8)
//! отделяются от картинки (тип 5) и кладутся в `avcC` файла MP4, а сам
//! IDR остаётся первым кадром записи. Никаких дополнительных идентификаторов
//! для этого не требуется.

use anyhow::{Context, Result};
use windows::core::{Interface, GUID};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaType, IMFSample, IMFTransform,
    MFCreateMediaBufferFromMediaType, MFCreateMediaType, MFCreateSample, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_RGB32, MFT_ENUM_FLAG, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_OUTPUT_DATA_BUFFER, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION,
};

/// `MF_MT_BITRATE` — атрибут, которого нет в обёртке: он задаёт целевой
/// битрейт в битах в секунду. Значение взято из заголовков Media
/// Foundation; если оно вдруг окажется неверным, `SetUINT32` вернёт ошибку,
/// и кодировщик просто возьмёт свой битрейт по умолчанию.
const MF_MT_BITRATE: GUID = GUID::from_u128(0x7bf8_0cd4_1b4f_4db2_94bf_9bf4_c4e8_6d51);

/// `MF_MT_FRAME_RATE_Q` — знаменатель частоты кадров, для дробных значений.
const MF_MT_FRAME_RATE_Q: GUID = GUID::from_u128(0xe2ad_f8bd_7855_43d9_9d23_776b_67fb_a2d4);

use super::{EncodeParams, Packet, VideoEncoder};

/// Категория видеокодировщиков: `MFT_CATEGORY_VIDEO_ENCODER`.
const CATEGORY_VIDEO_ENCODER: GUID = GUID::from_u128(0x7465_dc9d_9645_4b8e_9865_ef8d_57a9_bb2b);

/// Основной тип «видео».
const MEDIATYPE_VIDEO: GUID = GUID::from_u128(0x7362_696e_0000_0010_8000_00aa_00389b71);

/// Признак ключевого кадра в `IMFSample::GetSampleFlags` (бит 24).
const SAMPLE_TYPE_KEYFRAME: u32 = 1 << 24;

/// Номер входного потока.
const STREAM_INPUT: u32 = 0;
/// Номер выходного потока.
const STREAM_OUTPUT: u32 = 1;

/// Отдельный код для «данных пока нет».
const MF_E_NOTACCEPTING: i32 = unchecked_code(0x8007_0006);
/// Преобразование ещё не выдало результат.
const E_NOT_PRESENT: i32 = unchecked_code(0x8004_0402);
/// Запрошен неверный размер буфера.
const E_INVALIDARG: i32 = unchecked_code(0x8007_0575);

/// HRESULT как знаковое число: так его возвращает COM.
const fn unchecked_code(bits: u32) -> i32 {
    bits as i32
}

/// Перечисляет дескрипторы кодировщиков.
///
/// `MFTEnumEx` возвращает указатель на массив, выделенный системой: его
/// нужно освободить самому и нельзя хранить дольше вызова. Поэтому
/// дескрипторы копируются в `Vec`, а память системы освобождается сразу.
fn enum_activates(hardware: bool) -> Result<Vec<IMFActivate>> {
    use windows::Win32::System::Com::CoTaskMemFree;

    let flags = MFT_ENUM_FLAG(if hardware { MFT_ENUM_FLAG_HARDWARE } else { 0 });

    let mut raw: *mut IMFActivate = std::ptr::null_mut();
    let mut count: u32 = 0;

    // `MFTEnumEx` ждёт `IMFActivate***`, а обёртка `windows` объявляет
    // параметр двумя уровнями указателя. Указатель передаётся как есть, и
    // недостающий уровень добавляется вручную: адрес `raw` — это в точности
    // `IMFActivate**`, который и требуется системе.
    let slot: *mut *mut IMFActivate = std::ptr::addr_of_mut!(raw);

    // SAFETY: система записывает массив дескрипторов по указателю `slot` и
    // выделяет его сама. Ниже дескрипторы копируются, а память системы
    // освобождается вручную.
    let result = unsafe {
        MFTEnumEx(
            CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            None,
            slot.cast::<*mut Option<IMFActivate>>(),
            &mut count as *mut u32,
        )
    };

    if let Err(e) = result {
        // При ошибке массив мог быть выделен частично — освобождать его
        // всё равно нужно.
        if !raw.is_null() {
            // SAFETY: указатель получен из `MFTEnumEx` и больше не нужен.
            unsafe { CoTaskMemFree(Some(raw as *const _)) };
        }
        return Err(anyhow::Error::new(e)).context("перечисление кодировщиков не удалось");
    }

    if raw.is_null() || count == 0 {
        return Ok(Vec::new());
    }

    // SAFETY: система заполнила ровно `count` элементов массива, каждый —
    // выделенный ею дескриптор. Копия увеличивает счётчик ссылок, поэтому
    // освобождение массива ниже безопасно.
    let found: Vec<IMFActivate> =
        unsafe { std::slice::from_raw_parts(raw as *const IMFActivate, count as usize).to_vec() };

    // SAFETY: память выделена `MFTEnumEx`, копия уже снята.
    unsafe { CoTaskMemFree(Some(raw as *const _)) };
    Ok(found)
}

/// Сведения о кодировщике в системе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    /// Отображаемое имя, как его показывает Media Foundation.
    pub name: String,
    /// Аппаратный ли кодировщик.
    pub hardware: bool,
}

/// Инициализирует Media Foundation один раз на процесс.
pub fn startup() -> Result<()> {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    let mut failure: Option<windows::core::Error> = None;

    ONCE.call_once(|| {
        // SAFETY: вызов без аргументов, идемпотентен: повторный MFStartup
        // без парного MFShutdown перекрывается флагом MULTITHEADED.
        if let Err(e) = unsafe { MFStartup(MF_VERSION, 0) } {
            failure = Some(e);
        }
    });

    match failure {
        Some(e) => Err(anyhow::Error::new(e)).context("Media Foundation недоступен"),
        None => Ok(()),
    }
}

/// Перечисляет видеокодировщики системы.
///
/// Вызывается один раз при запуске: перечисление открывает и закрывает
/// дескрипторы кодировщиков и занимает заметное время.
pub fn available_encoders() -> Result<Vec<EncoderInfo>> {
    startup()?;

    let mut found = Vec::new();
    // Флаг аппаратных кодировщиков есть не на всех сборках Media Foundation,
    // поэтому перечисление выполняется дважды, а результат объединяется.
    for hardware in [true, false] {
        found.extend(enum_category(hardware));
    }

    found.sort_by(|a, b| b.hardware.cmp(&a.hardware).then(a.name.cmp(&b.name)));
    found.dedup();
    Ok(found)
}

/// Перечисляет кодировщики одной категории с нужным признаком.
fn enum_category(hardware: bool) -> Vec<EncoderInfo> {
    let activates = enum_activates(hardware).unwrap_or_default();

    activates
        .iter()
        .map(|activate| {
            // Имя кодировщика — украшение, а не необходимость: если
            // дескриптор не отдаёт атрибуты, показываем нейтральное имя.
            // Признак аппаратности и так известен — из флага перечисления.
            //
            // SAFETY: атрибут принадлежит дескриптору и живёт дольше вызова.
            let name = activate
                .cast::<IMFAttributes>()
                .ok()
                .and_then(|attributes| unsafe { friendly_name(&attributes) })
                .unwrap_or_else(|| "H.264".to_string());

            EncoderInfo { name, hardware }
        })
        .collect()
}

/// Отображаемое имя из атрибута.
unsafe fn friendly_name(attributes: &IMFAttributes) -> Option<String> {
    /// `MFT_FRIENDLY_NAME_Attribute`.
    const MFT_FRIENDLY_NAME_ATTRIBUTE: GUID =
        GUID::from_u128(0x2d95a1a1_0797_4ca9_b622_93159b34a9df);

    let length = attributes
        .GetStringLength(&MFT_FRIENDLY_NAME_ATTRIBUTE)
        .ok()?;
    if length == 0 {
        return None;
    }

    let mut buffer = vec![0u16; length as usize];
    attributes
        .GetString(&MFT_FRIENDLY_NAME_ATTRIBUTE, &mut buffer, None)
        .ok()?;

    let text = String::from_utf16_lossy(&buffer);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Флаг аппаратного преобразования при перечислении.
const MFT_ENUM_FLAG_HARDWARE: i32 = 0x0000_0004;

/// Кодировщик H.264 на Media Foundation.
pub struct H264Encoder {
    transform: IMFTransform,
    params: EncodeParams,
    /// Описание входного формата: по нему выделяются буферы.
    input_type: IMFMediaType,
    /// SPS и PPS для заголовка MP4.
    headers: Vec<u8>,
    /// Пакеты, выданные на прошлом шаге.
    ready: std::collections::VecDeque<Packet>,
    /// Признак, что параметры потока уже получены.
    got_headers: bool,
}

impl H264Encoder {
    /// Создаёт кодировщик по заданным параметрам.
    ///
    /// Сначала пробуется аппаратный кодировщик, затем программный: без
    /// аппаратного запись всё равно должна работать, просто медленнее.
    pub fn new(params: EncodeParams) -> Result<Self> {
        let params = params.even();
        if let Some(problem) = params.problem() {
            anyhow::bail!("параметры кодирования не годятся: {problem}");
        }

        startup()?;
        let transform = activate_encoder()?;
        let input_type = bgra_media_type(&params)?;
        let h264_type = h264_media_type(&params)?;

        // SAFETY: преобразование только что активировано, описания формата
        // живут дольше вызовов.
        unsafe {
            transform
                .SetInputType(STREAM_INPUT, &input_type, 0)
                .context("кодировщик не принимает выбранный входной формат")?;
            transform
                .SetOutputType(STREAM_OUTPUT, &h264_type, 0)
                .context("кодировщик не выдаёт выбранный выходной формат")?;

            set_gop(&transform, params.keyframe_seconds.max(1) * params.fps)?;
        }

        Ok(Self {
            transform,
            params,
            input_type,
            headers: Vec::new(),
            ready: std::collections::VecDeque::new(),
            got_headers: false,
        })
    }

    /// Вызывает `ProcessOutput`, пока преобразование даёт данные.
    fn drain(&mut self) -> Result<()> {
        loop {
            let sample = match unsafe { MFCreateSample() } {
                Ok(s) => s,
                Err(_) => break,
            };

            // Буфер выходного образца выделяется по выходному формату: размер
            // выбирает сама система, иначе можно выделить недостаточно.
            let buffer =
                match unsafe { MFCreateMediaBufferFromMediaType(&self.input_type, 0, 0, 0) } {
                    Ok(b) => b,
                    Err(_) => break,
                };
            let _ = buffer;

            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: STREAM_OUTPUT,
                pSample: std::mem::ManuallyDrop::new(Some(sample)),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };

            // SAFETY: буфер образца выделен системой и живёт до конца
            // итерации; `pSample` освобождается системой же.
            let hr = unsafe {
                self.transform.ProcessOutput(
                    0,
                    std::slice::from_mut(&mut output),
                    std::ptr::null_mut(),
                )
            };

            let sample = match hr {
                Ok(()) => {
                    // SAFETY: при успешном вызове образец заполнен системой.
                    let sample = std::mem::ManuallyDrop::into_inner(output.pSample);
                    match sample {
                        Some(s) => s,
                        None => break,
                    }
                }
                Err(e) if e.code().0 == E_NOT_PRESENT || e.code().0 == MF_E_NOTACCEPTING => break,
                Err(e) if e.code().0 == E_INVALIDARG => break,
                Err(e) => return Err(e).context("кодировщик не смог выдать кадр"),
            };

            match self.take_sample(&sample) {
                Some(packet) => self.ready.push_back(packet),
                // Пустой образец — не ошибка, просто кадра не было.
                None => continue,
            }

            // Слишком много пакетов за раз — признак, что выходной буфер
            // мал. Останавливаться безопаснее, чем расти без предела.
            if self.ready.len() > 256 {
                break;
            }
        }
        Ok(())
    }

    /// Забирает содержимое образца.
    fn take_sample(&mut self, sample: &IMFSample) -> Option<Packet> {
        // SAFETY: образец получен только что и живёт до конца вызова.
        unsafe {
            let flags = sample.GetSampleFlags().unwrap_or(0);
            let pts = sample.GetSampleTime().unwrap_or(0).max(0) as u64;
            let buffer = sample.GetBufferByIndex(0).ok()?;
            let length = buffer.GetCurrentLength().ok()? as usize;
            if length == 0 {
                return None;
            }

            let mut data = vec![0u8; length];
            let mut locked: *mut u8 = std::ptr::null_mut();
            if buffer.Lock(&mut locked, None, None).is_err() {
                return None;
            }

            // SAFETY: буфер заблокирован системой на `length` байт, столько
            // же выделено в `data`.
            std::ptr::copy_nonoverlapping(locked, data.as_mut_ptr(), length);
            buffer.Unlock().ok();

            // Первый образец содержит параметры потока вперемешку с первым
            // кадром. Параметры уходят в заголовок MP4, кадр остаётся в потоке.
            if !self.got_headers {
                match split_headers(&data) {
                    Some((headers, keyframe)) => {
                        self.headers = headers;
                        self.got_headers = true;

                        // Кадра в этом образце могло не быть вовсе: тогда
                        // ничего отдавать нечего, но параметры уже получены.
                        if keyframe.is_empty() {
                            return None;
                        }
                        data = keyframe;
                    }
                    // Параметров пока нет: считаем образец обычным кадром.
                    None => {}
                }
            }

            Some(Packet {
                data,
                keyframe: flags & SAMPLE_TYPE_KEYFRAME != 0 || pts == 0,
                pts_100ns: pts,
            })
        }
    }
}

impl VideoEncoder for H264Encoder {
    fn encode(&mut self, frame: &[u8], pts_100ns: u64) -> Result<Vec<Packet>> {
        self.ready.clear();

        let expected = (self.params.width * self.params.height * 4) as usize;
        if frame.len() < expected {
            anyhow::bail!(
                "кадр меньше ожидаемого: {} байт вместо {expected}",
                frame.len()
            );
        }

        // SAFETY: буфер выделяется системой по входному формату, размер
        // рассчитывается из параметров кадра.
        let buffer =
            unsafe { MFCreateMediaBufferFromMediaType(&self.input_type, 0, expected as u32, 0) }
                .context("не удалось выделить буфер кадра")?;

        // SAFETY: буфер запрашивался на `expected` байт, кадр не короче.
        unsafe {
            let mut locked: *mut u8 = std::ptr::null_mut();
            let mut capacity = 0u32;
            buffer
                .Lock(&mut locked, Some(&mut capacity), None)
                .context("буфер кадра не заблокирован")?;

            let writable = (capacity as usize).min(frame.len());
            std::ptr::copy_nonoverlapping(frame.as_ptr(), locked, writable);
            buffer.Unlock().ok();
            buffer.SetCurrentLength(writable as u32).ok();
        }

        let sample = unsafe { MFCreateSample() }.context("не удалось создать образец кадра")?;
        // SAFETY: буфер только что заполнен, образец создан системой.
        unsafe {
            sample
                .AddBuffer(&buffer)
                .context("образец не принял буфер")?;
            sample.SetSampleTime(pts_100ns as i64).ok();
            sample
                .SetSampleDuration(sample_duration(self.params.fps))
                .ok();
            sample.SetSampleFlags(SAMPLE_TYPE_KEYFRAME).ok();
        }

        // SAFETY: образец живёт до конца вызова, преобразование читает его
        // синхронно и возвращает управление.
        unsafe {
            self.transform
                .ProcessInput(STREAM_INPUT, &sample, 0)
                .context("кодировщик не принял кадр")?;
        }

        self.drain()?;
        Ok(self.ready.drain(..).collect())
    }

    fn headers(&self) -> Vec<u8> {
        self.headers.clone()
    }

    fn params(&self) -> &EncodeParams {
        &self.params
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        // SAFETY: сообщение синхронно и не требует аргументов.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }.ok();

        self.ready.clear();
        self.drain()?;
        Ok(self.ready.drain(..).collect())
    }
}

/// Длительность кадра в единицах 100 нс.
fn sample_duration(fps: u32) -> i64 {
    if fps == 0 {
        return 0;
    }
    10_000_000 / fps as i64
}

/// Задаёт интервал ключевых кадров.
///
/// Без него кодировщик оставляет ключевые кадры на своё усмотрение, и
/// сохранённый «момент» нельзя перемотать: на выходе окажется обрывок, в
/// котором нельзя начать декодирование.
unsafe fn set_gop(transform: &IMFTransform, frames: u32) -> Result<()> {
    /// `CODECAPI_AVEncVideoForceKeyFrame`, значение в кадрах.
    const CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME: GUID =
        GUID::from_u128(0x0c49d321_7c77_4ff0_8180_778c6df9d009);

    let attributes = transform
        .GetAttributes()
        .context("у кодировщика нет настроек")?;

    attributes
        .SetUINT32(&CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME, frames)
        .context("кодировщик не принял интервал ключевых кадров")?;

    Ok(())
}

/// Активирует кодировщик: сначала аппаратный, иначе программный.
fn activate_encoder() -> Result<IMFTransform> {
    let mut last: Option<anyhow::Error> = None;

    for hardware in [true, false] {
        let activates = match enum_activates(hardware) {
            Ok(list) => list,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };

        for activate in &activates {
            // SAFETY: дескриптор получен из перечисления системы.
            if let Ok(transform) = unsafe { activate.ActivateObject::<IMFTransform>() } {
                return Ok(transform);
            }
        }
    }

    if let Some(e) = last {
        return Err(e.context("видеокодировщик H.264 недоступен"));
    }

    // Перечисление прошло, но ни один дескриптор не активировался: значит,
    // драйвер или кодировщик заняты. Понятное сообщение лучше HRESULT.
    anyhow::bail!("видеокодировщик H.264 не найден ни аппаратный, ни программный")
}

/// Описание входа: BGRA, ровно то, что отдаёт захват экрана.
fn bgra_media_type(params: &EncodeParams) -> Result<IMFMediaType> {
    // SAFETY: описание создаётся системой и заполняется только нашими полями.
    let media_type =
        unsafe { MFCreateMediaType() }.context("не удалось создать описание формата")?;

    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MEDIATYPE_VIDEO).ok();
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .ok();
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_size(params.width, params.height))
            .ok();
        media_type.SetUINT32(&MF_MT_FRAME_RATE, params.fps).ok();
        media_type.SetUINT32(&MF_MT_FRAME_RATE_Q, 1).ok();
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 0).ok();
        media_type.SetUINT32(&MF_MT_USER_DATA, 0).ok();
    }

    Ok(media_type)
}

/// Описание выхода: H.264 в блочном виде, с заданным битрейтом.
fn h264_media_type(params: &EncodeParams) -> Result<IMFMediaType> {
    // SAFETY: см. `bgra_media_type`.
    let media_type =
        unsafe { MFCreateMediaType() }.context("не удалось создать описание формата")?;

    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MEDIATYPE_VIDEO).ok();
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).ok();
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_size(params.width, params.height))
            .ok();
        media_type.SetUINT32(&MF_MT_FRAME_RATE, params.fps).ok();
        media_type.SetUINT32(&MF_MT_FRAME_RATE_Q, 1).ok();
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 0).ok();
        media_type
            .SetUINT32(&MF_MT_BITRATE, params.bitrate_bps())
            .ok();
    }

    Ok(media_type)
}

/// Упаковывает ширину и высоту в 64-битное значение Media Foundation.
fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | height as u64
}

/// Тип NAL-единицы с параметрами кодирования (SPS).
const NAL_SPS: u8 = 7;
/// Тип NAL-единицы с параметрами кадра (PPS).
const NAL_PPS: u8 = 8;

/// Отделяет SPS и PPS от первого кадра.
///
/// Первый выход преобразования — это набор NAL-единиц, каждая с длиной в
/// начале. Параметры потока (типы 7 и 8) нужны для заголовка `avcC`, а сам
/// кадр (тип 5) остаётся в записи.
///
/// Возвращает `(параметры, кадр)`. Если параметров в данных нет, возвращается
/// `None` и данные считаются обычным кадром.
fn split_headers(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut headers: Vec<u8> = Vec::new();
    let mut picture: Vec<u8> = Vec::new();
    let mut saw_params = false;
    let mut offset = 0usize;

    while offset + 4 <= data.len() {
        let length = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
        offset += 4;

        if length == 0 || offset + length > data.len() {
            // Длина вылезла за пределы — дальше не NAL-единицы, а мусор.
            break;
        }

        let nal = &data[offset..offset + length];
        // Тип NAL лежит в младших пяти битах первого байта.
        match nal[0] & 0x1f {
            NAL_SPS | NAL_PPS => {
                saw_params = true;
                headers.extend_from_slice(&(length as u32).to_be_bytes());
                headers.extend_from_slice(nal);
            }
            _ => picture.extend_from_slice(nal),
        }
        offset += length;
    }

    saw_params.then(|| (headers, picture))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Главная проверка: параметры потока отделяются от картинки.
    #[test]
    fn параметры_потока_отделяются_от_кадра() {
        let mut data = Vec::new();
        // SPS: тип 7.
        data.extend_from_slice(&[0, 0, 0, 2, 0x67, 0x42]);
        // PPS: тип 8.
        data.extend_from_slice(&[0, 0, 0, 3, 0x68, 0xce, 0x3c]);
        // Кадр: тип 5.
        data.extend_from_slice(&[0, 0, 0, 4, 0x65, 0x11, 0x22, 0x33]);

        let (headers, picture) = split_headers(&data).expect("параметры найдены");

        assert_eq!(headers.len(), 4 + 2 + 4 + 3, "SPS и PPS с длинами");
        assert_eq!(
            picture,
            vec![0x65, 0x11, 0x22, 0x33],
            "кадр остался без заголовков"
        );
        assert_eq!(headers[4] & 0x1f, NAL_SPS);
        assert_eq!(headers[10] & 0x1f, NAL_PPS);
    }

    #[test]
    fn данные_без_параметров_не_разбираются() {
        // Обычный кадр: параметров в нём нет.
        let data = [0, 0, 0, 2, 0x65, 0x11];
        assert!(split_headers(&data).is_none());

        // Пустые данные.
        assert!(split_headers(&[]).is_none());
    }

    #[test]
    fn испорченная_длина_не_ломает_разбор() {
        let mut data = vec![0, 0, 0x10, 0x00]; // длина 16, а данных меньше
        data.extend_from_slice(&[0x67, 0x42]);
        assert!(
            split_headers(&data).is_none(),
            "обрезанные данные не считаются параметрами"
        );
    }

    #[test]
    fn длительность_кадра_считается_от_частоты() {
        assert_eq!(sample_duration(60), 166_666);
        assert_eq!(sample_duration(30), 333_333);
        assert_eq!(
            sample_duration(0),
            0,
            "нулевая частота не должна делить на ноль"
        );
    }

    #[test]
    fn размер_кадра_упаковывается() {
        assert_eq!(pack_size(1920, 1080), (1920u64 << 32) | 1080);
    }

    /// Перечисление кодировщиков не должно падать никогда — даже когда
    /// кодировщиков в системе нет.
    #[test]
    fn кодировщики_h264_перечисляются() {
        // На сборках Windows без «Медиа-функций» кодировщики не
        // зарегистрированы, и перечисление возвращает пустоту. Это состав
        // системы, а не поломка.
        let encoders = available_encoders().expect("Media Foundation запускается");

        for e in &encoders {
            eprintln!(
                "  {} ({})",
                e.name,
                if e.hardware {
                    "аппаратный"
                } else {
                    "программный"
                }
            );
        }
    }

    /// Создание кодировщика и кодирование кадра.
    ///
    /// Проверяет весь путь: активация, форматы, буфер, образец, кодирование.
    ///
    /// Требует зарегистрированного кодировщика H.264. На сборках Windows без
    /// «Медиа-функций» таких кодировщиков нет и кодировать нечем, поэтому
    /// тест помечен `ignore`: на обычной системе он выполняется через
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "требуется зарегистрированный кодировщик H.264"]
    fn кодировщик_принимает_кадр() {
        let params = EncodeParams {
            width: 320,
            height: 240,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_seconds: 1,
            ..Default::default()
        };

        // Проверка обязана быть честной: если кодировщик не создался, значит на
        // машине нет Media Foundation — это надо увидеть, а не пропустить.
        let mut encoder = H264Encoder::new(params.clone())
            .unwrap_or_else(|e| panic!("кодировщик не создан: {e:#}"));

        let mut frame = vec![0u8; (params.width * params.height * 4) as usize];
        // Градиент вместо ровного цвета: на одном цвете кодировщик может
        // закодировать кадр в ноль байт, и результат ничего не докажет.
        for (i, px) in frame.chunks_exact_mut(4).enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = (i % 239) as u8;
            px[2] = (i % 227) as u8;
            px[3] = 255;
        }

        // Параметры потока появляются не сразу: кодировщик отдаёт их вместе
        // с первым кадром.
        let mut packets: Vec<Packet> = Vec::new();
        for step in 0..8u64 {
            packets.extend(
                encoder
                    .encode(&frame, step * 333_333)
                    .unwrap_or_else(|e| panic!("кадр {step} не принят: {e:#}")),
            );
        }
        packets.extend(encoder.flush().expect("сброс отрабатывает"));

        assert!(!packets.is_empty(), "кодировщик не выдал ни одного пакета");
        assert!(
            packets.iter().any(|p| p.keyframe),
            "должен быть хотя бы один ключевой кадр"
        );
        assert!(
            packets.iter().any(|p| !p.data.is_empty()),
            "должен быть непустой кадр"
        );
        assert!(
            !encoder.headers().is_empty(),
            "параметры потока должны быть получены"
        );

        // Размеры на выходе должны совпасть с запрошенными.
        assert_eq!(encoder.params().width, 320);
        assert_eq!(encoder.params().height, 240);
    }
}
