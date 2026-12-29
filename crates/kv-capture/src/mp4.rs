//! Сборка контейнера MP4.
//!
//! Файл состоит из трёх частей:
//!
//! - `ftyp` — тип файла и список совместимых марок;
//! - `mdat` — сами данные: кадры H.264 и пакеты AAC, каждый со своей длиной;
//! - `moov` — описание: размеры, частоты, таблицы дорожек и параметры
//!   кодирования.
//!
//! ## Почему `moov` в конце
//!
//! Чтобы `moov` стоял в начале, нужно заранее знать размер каждого пакета и
//! смещение каждого куска — то есть знать содержимое всего файла до записи.
//! Для записи это невозможно, а для «моментов» файл и так короткий. Поэтому
//! `moov` пишется в конец: это обычный, полностью поддерживаемый вариант.
//!
//! ## Сколько дорожек
//!
//! Первая дорожка — видео. Каждый источник звука (система, микрофон) — своя
//! дорожка: пользователь может убрать или приглушить любой из них в плеере,
//! не переписывая файл. Данные обеих дорожек лежат в общем `mdat` вперемешку,
//! а смещения записываются при записи каждого пакета. Поэтому порядок
//! поступления пакетов не важен: плеер всё равно ищет их по таблице.
//!
//! Один «кусок» (chunk) — один пакет. Для записи это удобно: смещения
//! считаются тривиально, а при перемотке плеер всё равно ищет по таблице
//! ключевых кадров.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

mod trim;
pub use trim::{trim_file, TrimSummary};

/// Шкала времени видео. Общепринятая: 90 000 тактов в секунду.
const TIMESCALE: u32 = 90_000;

/// Шкала времени всего файла: миллисекунды.
const MOVIE_TIMESCALE: u32 = 1_000;

/// Сколько сэмплов во одном пакете AAC.
const AAC_FRAME_SAMPLES: u32 = 1_024;

/// Расширенный заголовок `mdat`: size=1, type и largesize.
const MDAT_HEADER_SIZE: u64 = 16;

/// Единица матрицы преобразования: единичная матрица.
const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// Сведения об одном пакете в файле.
#[derive(Debug, Clone, Copy)]
struct Sample {
    /// Размер пакета в байтах.
    size: u32,
    /// Ключевой ли кадр: по нему плеер ищет точку перемотки.
    key: bool,
    /// Смещение начала данных относительно начала файла.
    offset: u64,
    /// Настоящая отметка пакета в сотых долях микросекунды.
    pts_100ns: u64,
}

/// Видеодорожка.
struct VideoTrack {
    width: u16,
    height: u16,
    /// Длительность одного кадра в единицах шкалы времени.
    sample_delta: u32,
    /// Кодек: от него зависят марка образца и запись параметров.
    codec: crate::encoder::Codec,
    /// Готовая запись параметров кодирования (`avcC`, `hvcC` или `av1C`).
    config: Vec<u8>,
    samples: Vec<Sample>,
}

/// Звуковая дорожка.
struct AudioTrack {
    /// Номер источника: 0 — система, 1 — микрофон.
    ///
    /// Нужен, чтобы порядок дорожек в файле не зависел от того, какой поток
    /// успел начаться первым.
    key: usize,
    /// Частота дискретизации.
    rate: u32,
    /// Число каналов.
    channels: u16,
    /// AudioSpecificConfig из `avcC`-аналога для звука.
    asc: Vec<u8>,
    /// Средний битрейт в битах в секунду.
    bitrate: u32,
    samples: Vec<Sample>,
}

/// Время дорожки после приведения к её шкале.
#[derive(Debug, Default, PartialEq, Eq)]
struct TrackTiming {
    /// Начало первого образца относительно общей отметки фильма.
    offset: u64,
    /// Длительность медиа: сумма шагов `stts`, включая последний образец.
    duration: u64,
    /// Повторяющиеся пары «число образцов, шаг».
    runs: Vec<(u32, u32)>,
}

/// Приводит отсчёт от общей отметки к шкале дорожки с округлением.
fn media_pts(pts_100ns: u64, origin_100ns: u64, timescale: u32) -> Result<u64> {
    if timescale == 0 {
        bail!("нулевая шкала времени");
    }
    let relative = pts_100ns
        .checked_sub(origin_100ns)
        .context("метка пакета раньше общей отметки фильма")?;
    let scaled = (u128::from(relative) * u128::from(timescale) + 5_000_000) / 10_000_000;
    u64::try_from(scaled).context("метка пакета не помещается в шкалу дорожки")
}

/// Пересчитывает длительность из одной шкалы времени в другую.
fn rescale_time(value: u64, from: u32, to: u32) -> Result<u64> {
    if from == 0 || to == 0 {
        bail!("нулевая шкала времени");
    }
    let scaled = (u128::from(value) * u128::from(to) + u128::from(from) / 2) / u128::from(from);
    u64::try_from(scaled).context("длительность не помещается в шкалу фильма")
}

/// Собирает RLE-таблицу `stts` из уже нормализованных меток.
fn delta_runs(pts: &[u64], nominal_delta: u32) -> Result<Vec<(u32, u32)>> {
    if nominal_delta == 0 {
        bail!("последний шаг образца должен быть не меньше одного");
    }
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for pair in pts.windows(2) {
        let delta = pair[1]
            .checked_sub(pair[0])
            .context("метки образцов должны строго возрастать")?;
        if delta == 0 {
            bail!("метки образцов должны строго возрастать");
        }
        let delta = u32::try_from(delta).context("шаг образцов не помещается в u32")?;
        if let Some((count, previous)) = runs.last_mut() {
            if *previous == delta {
                *count = count
                    .checked_add(1)
                    .context("слишком много образцов в записи stts")?;
                continue;
            }
        }
        runs.push((1, delta));
    }
    if !pts.is_empty() {
        if let Some((count, previous)) = runs.last_mut() {
            if *previous == nominal_delta {
                *count = count
                    .checked_add(1)
                    .context("слишком много образцов в записи stts")?;
                return Ok(runs);
            }
        }
        runs.push((1, nominal_delta));
    }
    Ok(runs)
}

/// Считает шаги `stts` по настоящим PTS пакетов.
fn sample_delta_runs(
    pts_100ns: &[u64],
    origin_100ns: u64,
    timescale: u32,
    nominal_delta: u32,
) -> Result<Vec<(u32, u32)>> {
    let pts = pts_100ns
        .iter()
        .map(|&pts| media_pts(pts, origin_100ns, timescale))
        .collect::<Result<Vec<_>>>()?;
    delta_runs(&pts, nominal_delta)
}

/// Время дорожки: начальное смещение, медиадлительность и таблица шагов.
fn track_timing(
    samples: &[Sample],
    origin_100ns: u64,
    timescale: u32,
    nominal_delta: u32,
) -> Result<TrackTiming> {
    if samples.is_empty() {
        return Ok(TrackTiming::default());
    }
    let raw_pts = samples
        .iter()
        .map(|sample| sample.pts_100ns)
        .collect::<Vec<_>>();
    let runs = sample_delta_runs(&raw_pts, origin_100ns, timescale, nominal_delta)?;
    let duration = runs.iter().try_fold(0u64, |total, &(count, delta)| {
        total
            .checked_add(u64::from(count) * u64::from(delta))
            .context("длительность дорожки переполнена")
    })?;
    Ok(TrackTiming {
        offset: media_pts(samples[0].pts_100ns, origin_100ns, timescale)?,
        duration,
        runs,
    })
}

/// Пишет видеофайл MP4.
pub struct Mp4Writer {
    file: BufWriter<File>,
    path: PathBuf,
    video: VideoTrack,
    /// Звуковые дорожки в порядке номеров источников.
    audio: Vec<AudioTrack>,
    /// Смещение начала данных относительно начала файла.
    data_start: u64,
    /// Сколько байт данных уже записано: смещение следующего пакета.
    written: u64,
    /// Общая отметка фильма: минимальный PTS среди пакетов всех дорожек.
    origin_100ns: Option<u64>,
    /// Файл закрыт ли: после этого описание дописывать нельзя.
    finished: bool,
}

impl Mp4Writer {
    /// Создаёт файл и записывает его начало.
    ///
    /// `headers` — параметры потока: для H.264/HEVC это NAL-единицы с
    /// длинами впереди, для AV1 — заголовок последовательности OBU.
    /// `fps` — частота кадров: по ней считается длительность кадра.
    pub fn create(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        headers: &[u8],
        codec: crate::encoder::Codec,
    ) -> Result<Self> {
        Self::create_inner(path, width, height, fps, headers, codec, false)
    }

    /// Создаёт MP4 с 10-битным HEVC/AV1-потоком.
    pub fn create_10bit(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        headers: &[u8],
        codec: crate::encoder::Codec,
    ) -> Result<Self> {
        Self::create_inner(path, width, height, fps, headers, codec, true)
    }

    fn create_inner(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        headers: &[u8],
        codec: crate::encoder::Codec,
        ten_bit: bool,
    ) -> Result<Self> {
        use crate::encoder::Codec;
        if width == 0 || height == 0 {
            bail!("размер кадра не задан");
        }
        if headers.is_empty() {
            bail!("нет параметров кодирования — файл не откроется");
        }

        let config = match codec {
            Codec::H264 => avc_config(headers)?,
            Codec::Hevc => hevc_config(headers, ten_bit)?,
            Codec::Av1 => av1_config(headers, ten_bit)?,
        };
        let fps = fps.clamp(1, 240);

        let file = File::create(path)
            .with_context(|| format!("не удалось создать файл {}", path.display()))?;
        let mut file = BufWriter::new(file);

        file.write_all(&ftyp_box(codec))?;
        // Расширенный заголовок сразу: настоящий размер известен только в
        // конце, а смена заголовка сдвинула бы все уже записанные смещения.
        file.write_all(&extended_mdat_header(0))?;
        let data_start = file.stream_position()?;

        Ok(Self {
            file,
            path: path.to_path_buf(),
            video: VideoTrack {
                width: width.min(u16::MAX as u32) as u16,
                height: height.min(u16::MAX as u32) as u16,
                sample_delta: (TIMESCALE / fps).max(1),
                codec,
                config,
                samples: Vec::new(),
            },
            audio: Vec::new(),
            data_start,
            written: data_start,
            origin_100ns: None,
            finished: false,
        })
    }

    /// Добавляет видеокадр.
    ///
    /// `data` — NAL-единицы с длинами впереди, как их отдаёт кодировщик.
    /// `pts_100ns` — настоящая отметка пакета, а не синтетический вход кодера.
    pub fn write_sample(&mut self, data: &[u8], key: bool, pts_100ns: u64) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let size = u32::try_from(data.len()).context("размер видеокадра не помещается в stsz")?;
        let origin = self.origin_100ns.unwrap_or(pts_100ns).min(pts_100ns);
        let normalized = media_pts(pts_100ns, origin, TIMESCALE)?;
        if let Some(last) = self.video.samples.last() {
            let previous = media_pts(last.pts_100ns, origin, TIMESCALE)?;
            if normalized <= previous {
                bail!("метки видеокадров должны строго возрастать");
            }
        }
        let next = self
            .written
            .checked_add(data.len() as u64)
            .context("смещение данных MP4 переполнено")?;
        self.file
            .write_all(data)
            .with_context(|| format!("не удалось записать кадр в {}", self.path.display()))?;
        let offset = self.written;
        self.written = next;
        self.video.samples.push(Sample {
            size,
            key,
            offset,
            pts_100ns,
        });
        self.origin_100ns = Some(origin);
        Ok(())
    }

    /// Добавляет звуковую дорожку.
    ///
    /// `key` — номер источника. Повторный вызов с тем же номером ничего не
    /// меняет: дорожка уже описана.
    pub fn add_audio_track(
        &mut self,
        key: usize,
        rate: u32,
        channels: u16,
        asc: &[u8],
        bitrate: u32,
    ) -> Result<()> {
        if rate == 0 || channels == 0 {
            bail!("звуковая дорожка без частоты или каналов");
        }
        if asc.is_empty() {
            bail!("нет AudioSpecificConfig — звук не декодируется");
        }
        if self.audio.iter().any(|track| track.key == key) {
            return Ok(());
        }
        self.audio.push(AudioTrack {
            key,
            rate,
            channels,
            asc: asc.to_vec(),
            bitrate: bitrate.max(16_000),
            samples: Vec::new(),
        });
        self.audio.sort_by_key(|track| track.key);
        Ok(())
    }

    /// Добавляет пакет звука в дорожку с номером `key`.
    pub fn write_audio_sample(&mut self, key: usize, data: &[u8], pts_100ns: u64) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let size =
            u32::try_from(data.len()).context("размер звукового пакета не помещается в stsz")?;
        let origin = self.origin_100ns.unwrap_or(pts_100ns).min(pts_100ns);
        let Some(track) = self.audio.iter_mut().find(|track| track.key == key) else {
            bail!("звуковая дорожка {key} не описана");
        };
        let normalized = media_pts(pts_100ns, origin, track.rate)?;
        if let Some(last) = track.samples.last() {
            let previous = media_pts(last.pts_100ns, origin, track.rate)?;
            if normalized <= previous {
                bail!("метки звуковых пакетов должны строго возрастать");
            }
        }
        let next = self
            .written
            .checked_add(data.len() as u64)
            .context("смещение данных MP4 переполнено")?;
        self.file
            .write_all(data)
            .with_context(|| format!("не удалось записать звук в {}", self.path.display()))?;
        let offset = self.written;
        self.written = next;
        track.samples.push(Sample {
            size,
            key: true,
            offset,
            pts_100ns,
        });
        self.origin_100ns = Some(origin);
        Ok(())
    }

    /// Закрывает файл: дописывает описание и проставляет размер `mdat`.
    pub fn finish(mut self) -> Result<()> {
        if self.video.samples.is_empty() {
            bail!("в файле нет ни одного кадра");
        }
        self.write_trailer()
    }

    /// Дописывает описание файла и проставляет размер `mdat`.
    fn write_trailer(&mut self) -> Result<()> {
        self.file.flush().ok();

        // Описание собирается до того, как файл будет разобран: после
        // перемещения полей структуры к ним уже нельзя обратиться.
        let data_start = self.data_start;
        let moov = self.moov_box()?;
        let file = self.file.get_mut();

        let data_end = file.stream_position()?;
        let mdat_start = data_start
            .checked_sub(MDAT_HEADER_SIZE)
            .context("неверное начало данных MP4")?;
        let mdat_size = data_end
            .checked_sub(mdat_start)
            .context("размер mdat переполнен")?;
        file.seek(SeekFrom::Start(mdat_start))?;
        file.write_all(&extended_mdat_header(mdat_size))?;
        file.seek(SeekFrom::Start(data_end))?;

        file.write_all(&moov)
            .context("не удалось записать описание файла")?;
        file.flush().context("не удалось сохранить файл")?;
        self.finished = true;
        Ok(())
    }

    /// Длительность дорожки на шкале фильма, включая начальное смещение.
    fn presentation_duration_ms(timing: &TrackTiming, timescale: u32) -> Result<u64> {
        let end = timing
            .offset
            .checked_add(timing.duration)
            .context("конец дорожки переполнен")?;
        rescale_time(end, timescale, MOVIE_TIMESCALE)
    }

    /// Собирает бокс `moov` со всеми таблицами.
    fn moov_box(&self) -> Result<Vec<u8>> {
        let origin = self.origin_100ns.unwrap_or(0);
        let video_timing = track_timing(
            &self.video.samples,
            origin,
            TIMESCALE,
            self.video.sample_delta,
        )?;
        let audio_timings = self
            .audio
            .iter()
            .map(|track| track_timing(&track.samples, origin, track.rate, AAC_FRAME_SAMPLES))
            .collect::<Result<Vec<_>>>()?;
        let mut duration = Self::presentation_duration_ms(&video_timing, TIMESCALE)?;
        for (track, timing) in self.audio.iter().zip(&audio_timings) {
            duration = duration.max(Self::presentation_duration_ms(timing, track.rate)?);
        }
        let duration =
            u32::try_from(duration).context("длительность фильма не помещается в mvhd")?;

        let mut body = Vec::new();
        // Время создания и изменения: одинаковое, момент не важен.
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        // Скорость: единица — «за секунду».
        body.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        // Громкость: у видео она всегда нулевая.
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&[0u8; 8]);
        for value in UNITY_MATRIX {
            body.extend_from_slice(&value.to_be_bytes());
        }
        // Зарезервированное место и номер следующей дорожки.
        body.extend_from_slice(&[0u8; 24]);
        body.extend_from_slice(&((self.audio.len() as u32) + 2).to_be_bytes());

        let mut moov = full_box(b"mvhd", 0, 0, &body);
        moov.extend_from_slice(&self.video_trak(1, &video_timing)?);
        for (index, (track, timing)) in self.audio.iter().zip(&audio_timings).enumerate() {
            moov.extend_from_slice(&self.audio_trak(track, (index + 2) as u32, timing)?);
        }

        Ok(wrap(b"moov", &moov))
    }

    /// Собирает бокс `tkhd` — общий для всех дорожек.
    fn tkhd_box(
        &self,
        track_id: u32,
        duration: u64,
        volume: u16,
        width: u16,
        height: u16,
    ) -> Result<Vec<u8>> {
        let duration =
            u32::try_from(duration).context("длительность дорожки не помещается в tkhd")?;
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&track_id.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        body.extend_from_slice(&[0u8; 8]);
        // Слой, группа, громкость.
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&volume.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        for value in UNITY_MATRIX {
            body.extend_from_slice(&value.to_be_bytes());
        }
        // Размер кадра: 16.16 — дробная часть в пикселях.
        body.extend_from_slice(&((width as u32) << 16).to_be_bytes());
        body.extend_from_slice(&((height as u32) << 16).to_be_bytes());

        Ok(full_box(b"tkhd", 0, 0x0000_07, &body))
    }

    /// Собирает бокс `mdhd` — общий для всех дорожек.
    fn mdhd_box(timescale: u32, duration: u64) -> Result<Vec<u8>> {
        if timescale == 0 {
            bail!("нулевая шкала времени дорожки");
        }
        let duration =
            u32::try_from(duration).context("длительность дорожки не помещается в mdhd")?;
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        // Язык: «незаполнено», как требует стандарт.
        body.extend_from_slice(&0x55C4u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        Ok(full_box(b"mdhd", 0, 0, &body))
    }

    /// Собирает бокс `hdlr` с типом дорожки.
    fn hdlr_box(handler: &[u8; 4], name: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(handler);
        body.extend_from_slice(&[0u8; 12]);
        body.extend_from_slice(name);
        body.push(0);
        full_box(b"hdlr", 0, 0, &body)
    }

    /// Собирает бокс `dinf`: данные лежат в самом файле.
    fn dinf_box() -> Vec<u8> {
        let mut dref_body = Vec::new();
        dref_body.extend_from_slice(&1u32.to_be_bytes());
        dref_body.extend_from_slice(&full_box(b"url ", 0, 1, &[]));
        let dref = full_box(b"dref", 0, 0, &dref_body);
        full_box(b"dinf", 0, 0, &dref)
    }

    /// Собирает бокс `trak` с описанием видеодорожки.
    fn video_trak(&self, track_id: u32, timing: &TrackTiming) -> Result<Vec<u8>> {
        let duration = Self::presentation_duration_ms(timing, TIMESCALE)?;
        let mut trak = self.tkhd_box(track_id, duration, 0, self.video.width, self.video.height)?;
        let edts = edts_box(timing.offset, timing.duration, TIMESCALE)?;
        if !edts.is_empty() {
            trak.extend_from_slice(&edts);
        }

        let mdhd = Self::mdhd_box(TIMESCALE, timing.duration)?;
        let hdlr = Self::hdlr_box(b"vide", b"Kvant");

        // Заголовок видеомедиа.
        let mut vmhd_body = Vec::new();
        vmhd_body.extend_from_slice(&0u16.to_be_bytes());
        vmhd_body.extend_from_slice(&[0u8; 6]);
        let vmhd = full_box(b"vmhd", 0, 1, &vmhd_body);

        let stbl = self.video_stbl(timing)?;

        let mut minf = vmhd;
        minf.extend_from_slice(&Self::dinf_box());
        minf.extend_from_slice(&stbl);
        let minf = wrap(b"minf", &minf);

        let mut mdia = mdhd;
        mdia.extend_from_slice(&hdlr);
        mdia.extend_from_slice(&minf);

        trak.extend_from_slice(&wrap(b"mdia", &mdia));
        Ok(wrap(b"trak", &trak))
    }

    /// Собирает бокс `trak` с описанием звуковой дорожки.
    fn audio_trak(
        &self,
        track: &AudioTrack,
        track_id: u32,
        timing: &TrackTiming,
    ) -> Result<Vec<u8>> {
        let duration = Self::presentation_duration_ms(timing, track.rate)?;
        let mut trak = self.tkhd_box(track_id, duration, 0x0100, 0, 0)?;
        let edts = edts_box(timing.offset, timing.duration, track.rate)?;
        if !edts.is_empty() {
            trak.extend_from_slice(&edts);
        }

        let mdhd = Self::mdhd_box(track.rate, timing.duration)?;
        let hdlr = Self::hdlr_box(b"soun", b"Kvant Sound");

        // Заголовок звукомедиа: баланс нулевой.
        let mut smhd_body = Vec::new();
        smhd_body.extend_from_slice(&0u16.to_be_bytes());
        smhd_body.extend_from_slice(&0u16.to_be_bytes());
        let smhd = full_box(b"smhd", 0, 0, &smhd_body);

        let stbl = self.audio_stbl(track, timing)?;

        let mut minf = smhd;
        minf.extend_from_slice(&Self::dinf_box());
        minf.extend_from_slice(&stbl);
        let minf = wrap(b"minf", &minf);

        let mut mdia = mdhd;
        mdia.extend_from_slice(&hdlr);
        mdia.extend_from_slice(&minf);

        trak.extend_from_slice(&wrap(b"mdia", &mdia));
        Ok(wrap(b"trak", &trak))
    }

    /// Собирает таблицы видеодорожки.
    fn video_stbl(&self, timing: &TrackTiming) -> Result<Vec<u8>> {
        // Описание формата: одна запись образца видео (avc1/hvc1/av01).
        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&self.video_sample_entry());
        let stsd = full_box(b"stsd", 0, 0, &stsd_body);

        Self::stbl_common(stsd, &self.video.samples, timing, true)
    }

    /// Собирает таблицы звуковой дорожки.
    fn audio_stbl(&self, track: &AudioTrack, timing: &TrackTiming) -> Result<Vec<u8>> {
        // Описание формата: одна запись `mp4a` с `esds`.
        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&self.mp4a_box(track, track.key as u32));
        let stsd = full_box(b"stsd", 0, 0, &stsd_body);

        Self::stbl_common(stsd, &track.samples, timing, false)
    }

    /// Собирает общие таблицы: время, размеры, смещения.
    fn stbl_common(
        stsd: Vec<u8>,
        samples: &[Sample],
        timing: &TrackTiming,
        sync: bool,
    ) -> Result<Vec<u8>> {
        let sample_count =
            u32::try_from(samples.len()).context("слишком много образцов в дорожке")?;

        // Время до следующего пакета берётся из соседних PTS, а не из fps.
        let mut stts_body = Vec::new();
        stts_body.extend_from_slice(&u32::try_from(timing.runs.len())?.to_be_bytes());
        for &(count, delta) in &timing.runs {
            stts_body.extend_from_slice(&count.to_be_bytes());
            stts_body.extend_from_slice(&delta.to_be_bytes());
        }
        let stts = full_box(b"stts", 0, 0, &stts_body);

        // Описание образца: первый кусок, по одному пакету в куске.
        let mut stsc_body = Vec::new();
        if samples.is_empty() {
            stsc_body.extend_from_slice(&0u32.to_be_bytes());
        } else {
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
        }
        let stsc = full_box(b"stsc", 0, 0, &stsc_body);

        // Размеры пакетов.
        let mut stsz_body = Vec::new();
        stsz_body.extend_from_slice(&0u32.to_be_bytes());
        stsz_body.extend_from_slice(&sample_count.to_be_bytes());
        for sample in samples {
            stsz_body.extend_from_slice(&sample.size.to_be_bytes());
        }
        let stsz = full_box(b"stsz", 0, 0, &stsz_body);

        // Смещения кусков всегда 64-битные: файл может быть больше 4 ГиБ.
        let offsets = samples
            .iter()
            .map(|sample| sample.offset)
            .collect::<Vec<_>>();
        let co64 = co64_box(&offsets)?;

        // Ключевые кадры: по ним плеер ищет точку перемотки. Для звука
        // таблица не нужна: каждый пакет самостоятелен.
        let keys = samples.iter().filter(|sample| sample.key).count();
        let stss = if sync && keys > 0 {
            let mut stss_body = Vec::new();
            stss_body.extend_from_slice(&u32::try_from(keys)?.to_be_bytes());
            for (index, sample) in samples.iter().enumerate() {
                if sample.key {
                    stss_body.extend_from_slice(&u32::try_from(index + 1)?.to_be_bytes());
                }
            }
            full_box(b"stss", 0, 0, &stss_body)
        } else {
            Vec::new()
        };

        let mut stbl = stsd;
        stbl.extend_from_slice(&stts);
        stbl.extend_from_slice(&stsc);
        stbl.extend_from_slice(&stsz);
        stbl.extend_from_slice(&co64);
        stbl.extend_from_slice(&stss);
        Ok(wrap(b"stbl", &stbl))
    }

    /// Собирает описание формата видео: `avc1`, `hvc1` или `av01`.
    ///
    /// Тело образца у всех трёх кодеков одинаковое (VisualSampleEntry);
    /// различаются только марка и запись параметров кодирования.
    fn video_sample_entry(&self) -> Vec<u8> {
        use crate::encoder::Codec;
        let (sample_kind, config_kind): (&[u8; 4], &[u8; 4]) = match self.video.codec {
            Codec::H264 => (b"avc1", b"avcC"),
            Codec::Hevc => (b"hvc1", b"hvcC"),
            Codec::Av1 => (b"av01", b"av1C"),
        };
        let mut body = Vec::new();
        // Зарезервированное и индекс описания данных.
        body.extend_from_slice(&[0u8; 6]);
        body.extend_from_slice(&1u16.to_be_bytes());
        // Зарезервированное и предопределённое.
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&[0u8; 12]);
        // Размеры кадра.
        body.extend_from_slice(&self.video.width.to_be_bytes());
        body.extend_from_slice(&self.video.height.to_be_bytes());
        // Разрешение: 72 точки на дюйм.
        body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        // Число кадров в образце: всегда один.
        body.extend_from_slice(&1u16.to_be_bytes());
        // Имя кодировщика: 32 байта, первый — длина.
        let mut name = [0u8; 32];
        name[0] = 6;
        name[1..6].copy_from_slice(b"KVIA\0");
        body.extend_from_slice(&name);
        // Глубина цвета: 24 бита.
        body.extend_from_slice(&0x0018u16.to_be_bytes());
        // Предопределённое: минус один.
        body.extend_from_slice(&0xFFFFu16.to_be_bytes());
        body.extend_from_slice(&wrap(config_kind, &self.video.config));

        wrap(sample_kind, &body)
    }

    /// Собирает описание формата `mp4a` с записью `esds`.
    fn mp4a_box(&self, track: &AudioTrack, track_id: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0u8; 6]);
        body.extend_from_slice(&1u16.to_be_bytes());
        // Версия, ревизия и производитель: нули.
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&track.channels.to_be_bytes());
        // Глубина одного сэмпла на входе кодировщика.
        body.extend_from_slice(&16u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        // Частота: 16.16, старшие 16 бит — целая часть.
        body.extend_from_slice(&(track.rate.min(65_535) << 16).to_be_bytes());
        body.extend_from_slice(&self.esds_box(track, track_id));

        wrap(b"mp4a", &body)
    }

    /// Собирает запись `esds`: параметры AAC для плеера.
    fn esds_box(&self, track: &AudioTrack, track_id: u32) -> Vec<u8> {
        let mut decoder = Vec::new();
        // AAC (MPEG-4 Audio).
        decoder.push(0x40);
        // Аудиопоток.
        decoder.push(0x15);
        // Размер буфера декодера: с запасом.
        decoder.extend_from_slice(&[0x00, 0x18, 0x00]);
        decoder.extend_from_slice(&(track.bitrate.saturating_mul(2)).to_be_bytes());
        decoder.extend_from_slice(&track.bitrate.to_be_bytes());
        decoder.extend_from_slice(&descriptor(0x05, &track.asc));
        let decoder = descriptor(0x04, &decoder);

        let mut elementary = Vec::new();
        elementary.extend_from_slice(&(track_id as u16).to_be_bytes());
        elementary.push(0);
        elementary.extend_from_slice(&decoder);
        // SLConfig: предопределённый профиль MP4.
        elementary.extend_from_slice(&descriptor(0x06, &[0x02]));
        let elementary = descriptor(0x03, &elementary);

        full_box(b"esds", 0, 0, &elementary)
    }
}

impl Drop for Mp4Writer {
    fn drop(&mut self) {
        // Описание дописывается даже если `finish` не вызвали: без него файл
        // не открывается, и потерять его из-за забытого вызова нельзя.
        if self.finished || self.video.samples.is_empty() {
            return;
        }
        if let Err(e) = self.write_trailer() {
            tracing::warn!(error = %e, "не удалось дописать описание файла");
        }
    }
}

/// Собирает запись `avcC` по параметрам потока.
///
/// Внутри — профиль, уровень и сами SPS и PPS. Плеер читает их оттуда и
/// понимает, как декодировать поток.
pub fn avc_config(headers: &[u8]) -> Result<Vec<u8>> {
    let (sps, pps) = split_parameters(headers)?;

    let mut out = Vec::new();
    // Версия записи.
    out.push(1);
    // Профиль, совместимость и уровень берутся из заголовка SPS.
    out.push(sps[1]);
    out.push(sps[2]);
    out.push(sps[3]);
    // Длина NAL-единиц: четыре байта — верхние биты зарезервированы.
    out.push(0xFF);
    // Число наборов параметров кодирования: один.
    out.push(0xE1);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(&sps);
    // Число наборов параметров кадра: один.
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(&pps);

    Ok(out)
}

/// Достаёт SPS и PPS из потока с длинами впереди.
fn split_parameters(headers: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    let mut offset = 0usize;

    while offset + 4 <= headers.len() {
        let length = u32::from_be_bytes(
            headers[offset..offset + 4]
                .try_into()
                .context("длина NAL-единицы не читается")?,
        ) as usize;
        offset += 4;
        if length == 0 || offset + length > headers.len() {
            break;
        }
        let nal = &headers[offset..offset + length];
        offset += length;

        match nal[0] & 0x1f {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            _ => {}
        }
    }

    let sps = sps.context("в параметрах потока нет SPS")?;
    let pps = pps.context("в параметрах потока нет PPS")?;
    if sps.len() < 4 {
        bail!("SPS слишком короткий: {} байт", sps.len());
    }
    Ok((sps, pps))
}

/// Собирает запись `hvcC` по параметрам потока HEVC (VPS, SPS, PPS).
///
/// Профиль и уровень берутся из SPS: плеер читает их оттуда, а сами
/// наборы параметров кладутся в запись целиком.
pub fn hevc_config(headers: &[u8], ten_bit: bool) -> Result<Vec<u8>> {
    let (vps, sps, pps) = split_hevc_parameters(headers)?;
    if sps.len() < 15 {
        bail!("SPS HEVC слишком короткий: {} байт", sps.len());
    }

    let mut out = Vec::new();
    // Версия записи.
    out.push(1);
    // profile_tier_level из SPS: два байта NAL-заголовка, затем 12 байт.
    out.push(sps[2]);
    out.extend_from_slice(&sps[3..7]);
    out.extend_from_slice(&sps[7..13]);
    out.push(sps[13]);
    // Минимальная сегментация, параллелизм, цветность и глубина: 4:2:0.
    out.extend_from_slice(&0xF000u16.to_be_bytes());
    out.push(0xFC);
    out.push(0xFC | 1);
    let bit_depth_minus_8 = if ten_bit { 2 } else { 0 };
    out.push(0xF8 | bit_depth_minus_8);
    out.push(0xF8 | bit_depth_minus_8);
    // Средняя частота кадров: неизвестна (ноль).
    out.extend_from_slice(&0u16.to_be_bytes());
    // constantFrameRate=0, numTemporalLayers=1, nested=1, lengthSizeMinusOne=3.
    out.push(0x0F);
    // Три массива: VPS, SPS, PPS.
    out.push(3);
    for (nal_type, nal) in [(32u8, &vps), (33u8, &sps), (34u8, &pps)] {
        // array_completeness = 1, тип NAL.
        out.push(0x80 | nal_type);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// Достаёт VPS, SPS и PPS из потока HEVC с длинами впереди.
fn split_hevc_parameters(headers: &[u8]) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let mut offset = 0usize;

    while offset + 4 <= headers.len() {
        let length = u32::from_be_bytes(
            headers[offset..offset + 4]
                .try_into()
                .context("длина NAL-единицы не читается")?,
        ) as usize;
        offset += 4;
        if length == 0 || offset + length > headers.len() {
            break;
        }
        let nal = &headers[offset..offset + length];
        offset += length;
        if nal.is_empty() {
            continue;
        }
        // Тип NAL HEVC — биты 1–6 первого байта.
        match (nal[0] >> 1) & 0x3f {
            32 => vps = Some(nal.to_vec()),
            33 => sps = Some(nal.to_vec()),
            34 => pps = Some(nal.to_vec()),
            _ => {}
        }
    }

    let vps = vps.context("в параметрах HEVC нет VPS")?;
    let sps = sps.context("в параметрах HEVC нет SPS")?;
    let pps = pps.context("в параметрах HEVC нет PPS")?;
    Ok((vps, sps, pps))
}

/// Собирает запись `av1C` по заголовку последовательности AV1.
///
/// Заголовок последовательности (OBU) кладётся в запись целиком: декодер
/// берёт из него все параметры. Поля профиля и уровня дублируются в
/// начале записи для плеера.
pub fn av1_config(headers: &[u8], ten_bit: bool) -> Result<Vec<u8>> {
    let sequence = av1_sequence_header(headers)?;
    let (profile, level, tier) = av1_sequence_info(sequence)
        .context("не удалось прочитать заголовок последовательности AV1")?;

    let mut out = Vec::new();
    // marker = 1, version = 1.
    out.push(0x81);
    // seq_profile и seq_level_idx_0.
    out.push((profile << 5) | (level & 0x1f));
    // 4:2:0; high_bitdepth повторяет режим кодировщика.
    out.push((tier << 7) | if ten_bit { 0x2C } else { 0x0C });
    // initial_presentation_delay_present = 0.
    out.push(0x00);
    // configOBUs: только заголовок последовательности.
    out.extend_from_slice(sequence);
    Ok(out)
}

fn av1_sequence_header(data: &[u8]) -> Result<&[u8]> {
    let mut offset = 0usize;
    while offset < data.len() {
        let start = offset;
        let header = data[offset];
        offset += 1;
        if header & 0x81 != 0 {
            bail!("некорректный заголовок OBU AV1");
        }
        let obu_type = (header >> 3) & 0x0f;
        if header & 0x04 != 0 {
            offset = offset
                .checked_add(1)
                .filter(|end| *end <= data.len())
                .context("OBU AV1 обрывается на расширении")?;
        }
        if header & 0x02 == 0 {
            bail!("OBU AV1 не содержит длину");
        }
        let mut size = 0usize;
        let mut shift = 0usize;
        loop {
            let byte = *data.get(offset).context("OBU AV1 не содержит длину")?;
            offset += 1;
            size |= ((byte & 0x7f) as usize)
                .checked_shl(shift as u32)
                .context("длина OBU AV1 слишком велика")?;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 56 {
                bail!("длина OBU AV1 слишком велика");
            }
        }
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .context("OBU AV1 выходит за пределы пакета")?;
        if obu_type == 1 {
            return Ok(&data[start..end]);
        }
        offset = end;
    }
    bail!("в пакете AV1 нет заголовка последовательности")
}

/// Читает профиль и уровень из заголовка последовательности AV1.
fn av1_sequence_info(obu: &[u8]) -> Option<(u8, u8, u8)> {
    if obu.is_empty() || (obu[0] >> 3) & 0x0f != 1 {
        return None;
    }
    let mut pos = 1usize;
    let extension = (obu[0] >> 2) & 1;
    let has_size = (obu[0] >> 1) & 1;
    if extension == 1 {
        pos += 1;
    }
    if has_size == 1 {
        // Длина OBU в формате LEB128.
        let mut shift = 0;
        loop {
            let byte = *obu.get(pos)?;
            pos += 1;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 56 {
                return None;
            }
        }
    }
    let mut bits = BitReader::new(obu.get(pos..)?);
    let profile = bits.read(3)? as u8;
    let _still_picture = bits.read(1)?;
    let reduced = bits.read(1)?;
    let (level, tier) = if reduced == 1 {
        (bits.read(5)? as u8, 0u8)
    } else {
        let _timing_info = bits.read(1)?;
        let _decoder_model = bits.read(1)?;
        let _initial_delay = bits.read(1)?;
        let _operating_points = bits.read(5)?;
        let _operating_point_idc = bits.read(12)?;
        let level = bits.read(5)? as u8;
        let tier = if level > 7 { bits.read(1)? as u8 } else { 0 };
        (level, tier)
    };
    Some((profile, level, tier))
}

/// Побитовое чтение заголовка AV1.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = self.data.get(self.bit / 8)?;
            let bit = (byte >> (7 - (self.bit % 8))) & 1;
            value = (value << 1) | u32::from(bit);
            self.bit += 1;
        }
        Some(value)
    }
}

/// Собирает дескриптор MPEG-4 с длиной переменной длины.
///
/// Длина кодируется по семь бит на байт: старший бит — продолжение. Писать
/// её одним байтом нельзя: у больших описаний она не помещается.
fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(tag);

    let mut length = payload.len();
    let mut parts = [0u8; 4];
    let mut count = 0usize;
    loop {
        parts[count] = (length & 0x7f) as u8;
        length >>= 7;
        count += 1;
        if length == 0 || count == parts.len() {
            break;
        }
    }
    for index in (0..count).rev() {
        let mut byte = parts[index];
        if index != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
    out.extend_from_slice(payload);
    out
}

/// Заголовок типа файла.
fn ftyp_box(codec: crate::encoder::Codec) -> Vec<u8> {
    use crate::encoder::Codec;
    let mut body = Vec::new();
    // Основная марка и её версия.
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&512u32.to_be_bytes());
    // Совместимые марки: плеер выбирает по ним разборщик.
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    match codec {
        Codec::H264 => body.extend_from_slice(b"avc1"),
        Codec::Hevc => body.extend_from_slice(b"hvc1"),
        Codec::Av1 => body.extend_from_slice(b"av01"),
    }
    body.extend_from_slice(b"mp41");
    wrap(b"ftyp", &body)
}

/// Расширенный заголовок `mdat`: размер задаётся 64-битным largesize.
fn extended_mdat_header(size: u64) -> [u8; MDAT_HEADER_SIZE as usize] {
    let mut out = [0u8; MDAT_HEADER_SIZE as usize];
    out[..4].copy_from_slice(&1u32.to_be_bytes());
    out[4..8].copy_from_slice(b"mdat");
    out[8..].copy_from_slice(&size.to_be_bytes());
    out
}

/// Таблица 64-битных смещений кусков.
fn co64_box(offsets: &[u64]) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(4 + offsets.len() * 8);
    body.extend_from_slice(&u32::try_from(offsets.len())?.to_be_bytes());
    for &offset in offsets {
        body.extend_from_slice(&offset.to_be_bytes());
    }
    Ok(full_box(b"co64", 0, 0, &body))
}

/// Список монтажных отрезков для дорожки, начавшейся после общего времени.
///
/// Пустой отрезок удерживает начальную паузу, затем обычный отрезок начинает
/// медиа с нуля: `stts` уже описывает время от первого образца дорожки.
/// Ненулевой `media_time` пропустил бы начало дорожки и удвоил задержку.
fn edts_box(offset: u64, duration: u64, timescale: u32) -> Result<Vec<u8>> {
    if offset == 0 {
        return Ok(Vec::new());
    }
    let empty_duration = u32::try_from(rescale_time(offset, timescale, MOVIE_TIMESCALE)?)?;
    let end = offset
        .checked_add(duration)
        .context("конец дорожки переполнен")?;
    let track_duration = u32::try_from(rescale_time(end, timescale, MOVIE_TIMESCALE)?)?;
    let segment_duration = track_duration
        .checked_sub(empty_duration)
        .context("длительность отрезка elst переполнена")?;

    let mut body = Vec::with_capacity(4 + 2 * 12);
    body.extend_from_slice(&2u32.to_be_bytes());
    // Пустой отрезок: media_time = -1, скорость 1.0.
    body.extend_from_slice(&empty_duration.to_be_bytes());
    body.extend_from_slice(&u32::MAX.to_be_bytes());
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    // Нормальный отрезок: stts уже начинается с первого образца дорожки.
    body.extend_from_slice(&segment_duration.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    let elst = full_box(b"elst", 0, 0, &body);
    Ok(wrap(b"edts", &elst))
}

/// Оборачивает содержимое в бокс с заголовком.
fn wrap(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// Собирает бокс с версией и флагами.
///
/// Размер считается по содержимому. Считать его вручную — верный путь к
/// ошибке: одна лишняя запятая в поле, и все смещения после этого места
/// в файле поедут.
fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(body.len() + 4);
    payload.push(version);
    payload.extend_from_slice(&flags.to_be_bytes()[1..]);
    payload.extend_from_slice(body);
    wrap(kind, &payload)
}

/// Читает описание файла обратно: проверка для тестов.
#[cfg(test)]
fn read_boxes(data: &[u8], offset: usize, depth: usize, out: &mut Vec<(String, usize)>) {
    let mut position = offset;
    while position + 8 <= data.len() {
        let size32 = u32::from_be_bytes(data[position..position + 4].try_into().unwrap());
        let (size, header) = if size32 == 1 {
            if position + 16 > data.len() {
                break;
            }
            (
                u64::from_be_bytes(data[position + 8..position + 16].try_into().unwrap()) as usize,
                16,
            )
        } else {
            (size32 as usize, 8)
        };
        let kind = String::from_utf8_lossy(&data[position + 4..position + 8]).to_string();
        if size < header
            || position
                .checked_add(size)
                .is_none_or(|end| end > data.len())
        {
            break;
        }
        out.push((format!("{}{}", "  ".repeat(depth), kind), size));

        // Вложенные боксы есть у контейнеров: их содержимое начинается
        // сразу после заголовка.
        //
        // Исключение — `stsd`: это бокс с версией и флагами, за ними идёт
        // число записей, и только потом сами записи. Поэтому смещение
        // другое, и считать его на глаз нельзя.
        let children = match kind.as_str() {
            "moov" | "trak" | "edts" | "mdia" | "minf" | "stbl" | "dinf" => Some(position + header),
            "stsd" => Some(position + header + 8),
            // В визуальной записи сначала идут фиксированные поля образца,
            // а потом расширения — уже с параметрами кодирования.
            "avc1" | "hvc1" | "av01" => Some(position + header + 78),
            // В `mp4a` — 28 байт полей образца, затем `esds`.
            "mp4a" => Some(position + header + 28),
            _ => None,
        };
        if let Some(offset) = children {
            read_boxes(data, offset, depth + 1, out);
        }
        position += size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Готовит поток с длинами впереди: SPS, PPS и кадр.
    fn sample_stream() -> Vec<u8> {
        let mut out = Vec::new();
        // SPS: тип 7, профиль High, уровень 3.0.
        let sps = [0x67u8, 0x64, 0x00, 0x1e, 0x11, 0x22];
        out.extend_from_slice(&(sps.len() as u32).to_be_bytes());
        out.extend_from_slice(&sps);
        // PPS: тип 8.
        let pps = [0x68u8, 0xeb, 0x3c, 0x80];
        out.extend_from_slice(&(pps.len() as u32).to_be_bytes());
        out.extend_from_slice(&pps);
        out
    }

    fn frame(index: u32) -> Vec<u8> {
        let nal = [0x65u8, 0x11, 0x22, 0x33, index as u8];
        let mut out = Vec::new();
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(&nal);
        out
    }

    #[test]
    fn hvcc_имеет_точную_стандартную_раскладку() {
        let vps = [0x40u8, 0x01, 0x02];
        let sps = [
            0x42u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E,
        ];
        let pps = [0x44u8, 0x01];
        let mut headers = Vec::new();
        for nal in [&vps[..], &sps[..], &pps[..]] {
            headers.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            headers.extend_from_slice(nal);
        }

        let mut expected = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, // profile_tier_level + level
            0xF0, 0x00, // min_spatial_segmentation_idc
            0xFC, // parallelismType
            0xFD, // chromaFormat = 1
            0xFA, 0xFA, // bit depths
            0, 0, // avgFrameRate
            0x0F, 3, // flags and arrays
            0xA0, 0, 1, 0, 3, 0x40, 0x01, 0x02, 0xA1, 0, 1, 0, 15,
        ];
        expected.extend_from_slice(&sps);
        expected.extend_from_slice(&[0xA2, 0, 1, 0, 2, 0x44, 0x01]);

        assert_eq!(hevc_config(&headers, true).unwrap(), expected);
    }

    #[test]
    fn hvcc_main10_сообщает_заданную_глубину() {
        let vps = [0x40u8, 0x01, 0x02];
        let sps = [0x42u8, 0x01, 0x02, 0x02, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E];
        let pps = [0x44u8, 0x01];
        let mut headers = Vec::new();
        for nal in [&vps[..], &sps[..], &pps[..]] {
            headers.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            headers.extend_from_slice(nal);
        }
        let config = hevc_config(&headers, true).unwrap();
        assert_eq!(config[1], 2);
        assert_eq!(&config[17..19], &[0xFA, 0xFA]);
        assert_eq!(&hevc_config(&headers, false).unwrap()[17..19], &[0xF8, 0xF8]);
    }

    #[test]
    fn av1c_отмечает_десять_бит() {
        let packet = [0x0Au8, 0x04, 0x00, 0x00, 0x00, 0x10];
        let config = av1_config(&packet, true).unwrap();
        assert_eq!(config[2], 0x2C);
    }

    #[test]
    fn av1c_содержит_только_заголовок_последовательности() {
        let sequence = [0x0Au8, 0x04, 0x00, 0x00, 0x00, 0x10];
        let packet = [
            0x12, 0x00, // temporal delimiter
            0x0A, 0x04, 0x00, 0x00, 0x00, 0x10, // sequence header, level 4
            0x32, 0x01, 0x00, // frame
        ];

        let config = av1_config(&packet, false).expect("AV1 config");
        assert_eq!(
            config,
            [0x81, 0x04, 0x0C, 0x00]
                .into_iter()
                .chain(sequence)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn av1c_отвергает_пакет_без_корректного_заголовка() {
        assert!(av1_config(&[0x12, 0x00], false).is_err());
        assert!(av1_config(&[0x0A, 0x04, 0x00], false).is_err());
    }

    #[test]
    fn запись_даёт_файл_с_нужными_боксами() {
        let dir = std::env::temp_dir().join("kv-mp4-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("проба.mp4");

        let headers = sample_stream();
        let mut writer =
            Mp4Writer::create(&path, 640, 360, 30, &headers, crate::encoder::Codec::H264)
                .expect("файл создан");

        // Три кадра: первый ключевой.
        for index in 0..3u32 {
            writer
                .write_sample(&frame(index), index == 0, u64::from(index) * 333_333)
                .expect("кадр записан");
        }
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let mut boxes = Vec::new();
        read_boxes(&data, 0, 0, &mut boxes);
        let names: Vec<&str> = boxes.iter().map(|(name, _)| name.trim()).collect();
        for expected in [
            "ftyp", "moov", "trak", "mdia", "minf", "stbl", "avc1", "avcC", "co64",
        ] {
            assert!(names.contains(&expected), "нет бокса {expected}: {names:?}");
        }

        let _ = std::fs::remove_file(&path);
    }

    /// Звук должен лежать отдельными дорожками, а не быть подмешан к видео.
    #[test]
    fn звук_лежит_в_отдельных_дорожках() {
        let dir = std::env::temp_dir().join("kv-mp4-audio-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("звук.mp4");

        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .expect("файл создан");
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 160_000)
            .expect("системная дорожка");
        writer
            .add_audio_track(1, 48_000, 1, &[0x12, 0x08], 96_000)
            .expect("микрофон");

        for index in 0..5u32 {
            let video_pts = u64::from(index) * 333_333;
            let audio_pts = u64::from(index) * 213_333;
            writer
                .write_sample(&frame(index), index == 0, video_pts)
                .expect("кадр");
            writer
                .write_audio_sample(0, &[0xAA; 100], audio_pts)
                .expect("системный пакет");
            writer
                .write_audio_sample(1, &[0xBB; 50], audio_pts)
                .expect("пакет микрофона");
        }
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let count = |needle: &[u8]| data.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!(count(b"mp4a"), 2, "должно быть две звуковые записи mp4a");
        assert_eq!(count(b"esds"), 2, "у каждой дорожки свои параметры AAC");
        assert_eq!(count(b"soun"), 2, "должно быть два обработчика звука");
        assert_eq!(count(b"vide"), 1, "видео остаётся одной дорожкой");
        // Обе звуковые дорожки в общем потоке данных.
        assert!(data.windows(100).any(|w| w == [0xAA; 100]));
        assert!(data.windows(50).any(|w| w == [0xBB; 50]));

        let _ = std::fs::remove_file(&path);
    }

    /// Пакеты пишутся вперемешку, но смещения каждого должны быть верными.
    #[test]
    fn смещения_пакетов_верные() {
        let dir = std::env::temp_dir().join("kv-mp4-offset-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("смещения.mp4");

        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .expect("файл создан");
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 128_000)
            .expect("дорожка");

        let video_a = frame(1);
        let video_b = frame(2);
        let audio = [0xCDu8; 64];
        writer.write_sample(&video_a, true, 0).expect("кадр");
        writer.write_audio_sample(0, &audio, 100_000).expect("звук");
        writer.write_sample(&video_b, false, 333_333).expect("кадр");
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let mdat = data
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("mdat найден");
        // Сразу за расширенным заголовком mdat лежит первый кадр, за ним звук.
        let audio_at = mdat + 12 + video_a.len();
        assert_eq!(&data[audio_at..audio_at + audio.len()], &audio);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn stts_использует_разные_шаги_и_последний_номинальный() {
        // Общая отметка 5 с. Кадры: 5, 6, 7, 8,5, 9,5, 10,5 с.
        // При 90 000 тиках/с шаги: 90000, 90000, 135000, 90000, 90000;
        // у последнего кадра длительность номинальная — 3000.
        let runs = sample_delta_runs(
            &[
                50_000_000,
                60_000_000,
                70_000_000,
                85_000_000,
                95_000_000,
                105_000_000,
            ],
            50_000_000,
            TIMESCALE,
            3_000,
        )
        .expect("метки времени корректны");
        assert_eq!(
            runs,
            vec![(2, 90_000), (1, 135_000), (2, 90_000), (1, 3_000)]
        );
    }

    #[test]
    fn stts_звука_заканчивается_полным_кадром_aac() {
        // Звук идёт с шагом 1 с, но последний образец занимает 1024 сэмпла.
        let runs = sample_delta_runs(
            &[0, 10_000_000, 20_000_000, 30_000_000],
            0,
            48_000,
            AAC_FRAME_SAMPLES,
        )
        .expect("метки времени корректны");
        assert_eq!(runs, vec![(3, 48_000), (1, 1_024)]);
    }

    #[test]
    fn stts_отклоняет_нулевой_и_переполненный_шаг() {
        let duplicate = sample_delta_runs(&[0, 0], 0, TIMESCALE, 3_000).unwrap_err();
        assert!(duplicate.to_string().contains("возрастать"), "{duplicate}");

        let too_wide = sample_delta_runs(
            &[0, (u32::MAX as u64 + 1) * 10_000_000 / u64::from(TIMESCALE)],
            0,
            TIMESCALE,
            3_000,
        )
        .unwrap_err();
        assert!(too_wide.to_string().contains("шаг"), "{too_wide}");
    }

    #[test]
    fn co64_пишет_смещения_больше_u32() {
        let encoded = co64_box(&[32, u32::MAX as u64 + 1, u64::MAX]).expect("смещения корректны");
        assert_eq!(&encoded[4..8], b"co64");
        let body = &encoded[8..];
        assert_eq!(u32::from_be_bytes(body[4..8].try_into().unwrap()), 3);
        assert_eq!(u64::from_be_bytes(body[8..16].try_into().unwrap()), 32);
        assert_eq!(
            u64::from_be_bytes(body[16..24].try_into().unwrap()),
            u32::MAX as u64 + 1
        );
        assert_eq!(
            u64::from_be_bytes(body[24..32].try_into().unwrap()),
            u64::MAX
        );
    }

    #[test]
    fn mdat_всегда_имеет_расширенный_заголовок() {
        // Ровно 4 ГиБ: размер не помещается в 32-битное поле обычного бокса.
        assert_eq!(
            extended_mdat_header(4_294_967_296),
            [
                0, 0, 0, 1, b'm', b'd', b'a', b't', // size=1, type=mdat
                0, 0, 0, 1, 0, 0, 0, 0, // largesize=4 GiB
            ]
        );
    }

    #[test]
    fn edts_сохраняет_опоздание_дорожки() {
        // Дорожка начинает медиа на 90 000 тике и длится 180 000 тиков.
        // В шкале фильма это пустая секунда и обычный отрезок две секунды.
        let encoded = edts_box(90_000, 180_000, TIMESCALE).expect("смещение корректно");
        assert_eq!(&encoded[4..8], b"edts");
        let elst = test_box_payload(&encoded, b"elst");
        assert_eq!(u32::from_be_bytes(elst[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(elst[8..12].try_into().unwrap()), 1_000);
        assert_eq!(
            u32::from_be_bytes(elst[12..16].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(u16::from_be_bytes(elst[16..18].try_into().unwrap()), 1);
        assert_eq!(u16::from_be_bytes(elst[18..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(elst[20..24].try_into().unwrap()), 2_000);
        assert_eq!(u32::from_be_bytes(elst[24..28].try_into().unwrap()), 0);
        assert_eq!(u16::from_be_bytes(elst[28..30].try_into().unwrap()), 1);
        assert_eq!(u16::from_be_bytes(elst[30..32].try_into().unwrap()), 0);
        assert!(edts_box(0, 180_000, TIMESCALE)
            .expect("без смещения")
            .is_empty());
    }

    #[test]
    fn длительности_дорожек_считаются_по_меткам() {
        let samples = [
            Sample {
                size: 1,
                key: true,
                offset: 0,
                pts_100ns: 1_000_000,
            },
            Sample {
                size: 1,
                key: false,
                offset: 1,
                pts_100ns: 2_000_000,
            },
            Sample {
                size: 1,
                key: false,
                offset: 2,
                pts_100ns: 4_500_000,
            },
        ];
        let timing = track_timing(&samples, 0, TIMESCALE, 3_000).expect("время дорожки");
        assert_eq!(timing.offset, 9_000, "первый кадр на 100 мс позже начала");
        assert_eq!(timing.duration, 34_500, "9000 + 22500 + номинальные 3000");
        assert_eq!(timing.runs, vec![(1, 9_000), (1, 22_500), (1, 3_000)]);
    }

    #[test]
    fn rejected_out_of_order_video_does_not_poison_movie_origin() {
        let dir = tempfile::tempdir().expect("временная папка");
        let path = dir.path().join("rejected-origin.mp4");
        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .expect("файл создан");

        writer
            .write_sample(&frame(0), true, 1_000_000)
            .expect("кадр на 100 мс принят");
        let error = writer
            .write_sample(&frame(1), false, 500_000)
            .expect_err("кадр на 50 мс отклонён");
        assert!(error.to_string().contains("возрастать"), "{error}");
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let mut boxes = Vec::new();
        read_boxes(&data, 0, 0, &mut boxes);
        let names: Vec<&str> = boxes.iter().map(|(name, _)| name.trim()).collect();
        assert!(
            !names.contains(&"edts"),
            "отклонённый кадр не должен создавать edts: {names:?}"
        );
        assert!(
            !names.contains(&"elst"),
            "отклонённый кадр не должен создавать elst: {names:?}"
        );
    }

    #[test]
    fn общая_отметка_берёт_минимум_по_всем_дорожкам() {
        let dir = tempfile::tempdir().expect("временная папка");
        let path = dir.path().join("minimum-origin.mp4");
        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .expect("файл создан");
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 160_000)
            .expect("дорожка");

        // Звук приходит первым, но видео начинается на 100 мс раньше.
        writer
            .write_audio_sample(0, &[0xAA; 10], 1_000_000)
            .expect("звук");
        writer.write_sample(&frame(0), true, 0).expect("кадр");
        writer
            .write_sample(&frame(1), false, 333_333)
            .expect("кадр");
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let mut boxes = Vec::new();
        read_boxes(&data, 0, 0, &mut boxes);
        let names: Vec<&str> = boxes.iter().map(|(name, _)| name.trim()).collect();
        assert!(names.contains(&"edts"), "нет edts: {names:?}");
        assert!(names.contains(&"elst"), "нет elst: {names:?}");
        assert_eq!(
            data.windows(4).filter(|window| *window == b"edts").count(),
            1,
            "только опоздавший звук получает пустой отрезок"
        );
        let elst = test_box_payload(&data, b"elst");
        assert_eq!(u32::from_be_bytes(elst[8..12].try_into().unwrap()), 100);
        assert_eq!(u32::from_be_bytes(elst[20..24].try_into().unwrap()), 21);
        assert_eq!(u32::from_be_bytes(elst[24..28].try_into().unwrap()), 0);
    }

    #[test]
    fn файл_с_поздним_видео_хранит_смещение_и_реальные_длительности() {
        let path = std::env::temp_dir().join("kv-mp4-timing-test.mp4");
        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .expect("файл создан");
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 160_000)
            .expect("дорожка");

        // Первый пакет задаёт общую отметку. Видео приходит на 33 333 мкс позже.
        writer.write_audio_sample(0, &[0xAA; 10], 0).expect("звук");
        writer.write_sample(&frame(0), true, 333_333).expect("кадр");
        writer
            .write_sample(&frame(1), false, 666_666)
            .expect("кадр");
        writer
            .write_audio_sample(0, &[0xBB; 10], 1_000_000)
            .expect("звук");
        writer.finish().expect("файл закрыт");

        let data = std::fs::read(&path).expect("файл читается");
        let mut boxes = Vec::new();
        read_boxes(&data, 0, 0, &mut boxes);
        let names: Vec<&str> = boxes.iter().map(|(name, _)| name.trim()).collect();
        for expected in ["mdat", "moov", "co64", "edts", "elst"] {
            assert!(names.contains(&expected), "нет бокса {expected}: {names:?}");
        }
        assert!(!names.contains(&"stco"), "смещения должны быть 64-битными");
        assert_eq!(
            data.windows(4).filter(|window| *window == b"edts").count(),
            1,
            "только позднее видео получает пустой отрезок"
        );

        let mdat = data
            .windows(4)
            .position(|window| window == b"mdat")
            .unwrap();
        assert_eq!(
            u32::from_be_bytes(data[mdat - 4..mdat].try_into().unwrap()),
            1
        );
        let mdat_size = u64::from_be_bytes(data[mdat + 4..mdat + 12].try_into().unwrap());
        let ftyp_size = u32::from_be_bytes(data[..4].try_into().unwrap()) as u64;
        assert_eq!(mdat_size, 16 + 9 + 9 + 10 + 10);
        assert_eq!(
            mdat + 12,
            (ftyp_size + MDAT_HEADER_SIZE) as usize,
            "данные после largesize"
        );
        let moov_size = boxes
            .iter()
            .find(|(name, _)| name.trim() == "moov")
            .map(|(_, size)| *size)
            .expect("moov разобран") as u64;
        assert_eq!(
            data.len() as u64,
            ftyp_size + mdat_size + moov_size,
            "moov сразу за mdat"
        );

        let mvhd = test_box_payload(&data, b"mvhd");
        assert_eq!(u32::from_be_bytes(mvhd[16..20].try_into().unwrap()), 121);
        let video_mdhd = test_box_payload(&data, b"mdhd");
        assert_eq!(
            u32::from_be_bytes(video_mdhd[16..20].try_into().unwrap()),
            6_000
        );
        let video_tkhd = test_box_payload(&data, b"tkhd");
        assert_eq!(
            u32::from_be_bytes(video_tkhd[20..24].try_into().unwrap()),
            100
        );

        let elst = test_box_payload(&data, b"elst");
        assert_eq!(u32::from_be_bytes(elst[8..12].try_into().unwrap()), 33);
        assert_eq!(u32::from_be_bytes(elst[20..24].try_into().unwrap()), 67);
        assert_eq!(u32::from_be_bytes(elst[24..28].try_into().unwrap()), 0);

        let _ = std::fs::remove_file(&path);
    }

    /// Возвращает содержимое обычного бокса, проверяя его границы.
    fn test_box_payload<'a>(data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        let position = data
            .windows(4)
            .position(|window| window == kind)
            .unwrap_or_else(|| panic!("нет бокса {}", String::from_utf8_lossy(kind)));
        let start = position - 4;
        let size = u32::from_be_bytes(data[start..start + 4].try_into().unwrap()) as usize;
        assert!(
            size >= 8 && start + size <= data.len(),
            "неверный размер бокса"
        );
        &data[position + 4..start + size]
    }
}
