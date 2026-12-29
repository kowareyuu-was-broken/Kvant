//! Кольцо закодированных кадров для «моментов».
//!
//! ## Зачем
//!
//! «Момент» — это последние N секунд того, что было на экране. Значит,
//! кодировать их заново нельзя: это и медленно, и портит качество. Значит,
//! нужно постоянно держать готовые кадры в памяти и уметь вырезать из него
//! отрезок.
//!
//! ## Почему резать надо по ключевым кадрам
//!
//! Кадр без опорных данных декодировать нельзя: он ссылается на предыдущие.
//! Сохранённый отрезок обязан начинаться с ключевого кадра, иначе файл
//! откроется с мусором или вообще не откроется.
//!
//! ## Сколько это стоит
//!
//! Столько, сколько в секунду видео на выбранном битрейте. При 12 Мбит/с это
//! примерно 1,5 МБ на секунду, то есть 45 МБ на полминуты. Для кольца это
//! многовато, поэтому время и объём ограничиваются отдельно: временем — тем,
//! сколько секунд пользователь хочет, а объёмом — тем, сколько программа
//! готова держать в памяти.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::encoder::Packet;
use crate::mp4::Mp4Writer;

/// Где лежат данные кадра.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Storage {
    /// Кадр целиком в памяти.
    Memory(Vec<u8>),
    /// Кусок файла кольца: смещение и длина.
    Disk { offset: u64, len: usize },
}

impl Storage {
    fn len(&self) -> usize {
        match self {
            Storage::Memory(data) => data.len(),
            Storage::Disk { len, .. } => *len,
        }
    }
}

/// Кадр в кольце.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    storage: Storage,
    /// Ключевой ли кадр: с него начинается сохраняемый отрезок.
    pub key: bool,
    /// Момент времени кадра в сотых долях микросекунды.
    pub pts_100ns: u64,
}

impl Chunk {
    fn len(&self) -> usize {
        self.storage.len()
    }
}

/// Звуковой пакет в кольце.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    /// Сжатые данные AAC.
    pub data: Vec<u8>,
    /// Момент времени пакета в сотых долях микросекунды.
    pub pts_100ns: u64,
}

/// Звуковая дорожка в кольце.
#[derive(Debug)]
struct AudioTrack {
    /// Номер источника: 0 — система, 1 — микрофон.
    key: usize,
    rate: u32,
    channels: u16,
    /// AudioSpecificConfig: без него дорожка не декодируется.
    asc: Vec<u8>,
    bitrate: u32,
    chunks: VecDeque<AudioChunk>,
}

/// Файл, в который пишется кольцо вместо памяти.
#[derive(Debug)]
struct Disk {
    file: File,
    path: PathBuf,
    /// Куда писать следующий кадр.
    end: u64,
}

impl Disk {
    fn write(&mut self, data: &[u8]) -> std::io::Result<Storage> {
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(data)?;
        let storage = Storage::Disk {
            offset: self.end,
            len: data.len(),
        };
        self.end += data.len() as u64;
        Ok(storage)
    }
}

/// Кольцо готовых кадров.
#[derive(Debug)]
pub struct Ring {
    chunks: VecDeque<Chunk>,
    /// Звук лежит рядом с видео и режется по тем же границам времени.
    audio: Vec<AudioTrack>,
    /// Параметры кодирования: без них файл не откроется.
    headers: Vec<u8>,
    /// Кодек видео: по нему выбирается запись формата в файле.
    codec: crate::encoder::Codec,
    /// Сохранять ли параметры потока как 10-битные.
    ten_bit: bool,
    /// Сколько секунд истории держать.
    window: Duration,
    /// Больше этого объёма в памяти держать нельзя.
    limit_bytes: usize,
    /// Текущий объём в памяти.
    bytes: usize,
    /// Файл кольца: `None` — кадры лежат в памяти.
    disk: Option<Disk>,
}

impl Ring {
    /// Создаёт кольцо.
    ///
    /// `window` — сколько секунд истории держать, `limit_bytes` — предел
    /// памяти. Предел важнее окна: окно в минутах при большом битрейте съедает
    /// память, а пользователь об этом не знает.
    pub fn new(window: Duration, limit_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            audio: Vec::new(),
            headers: Vec::new(),
            codec: crate::encoder::Codec::H264,
            ten_bit: false,
            window,
            limit_bytes: limit_bytes.max(1024 * 1024),
            bytes: 0,
            disk: None,
        }
    }

    /// Создаёт кольцо, которое держит кадры в файле, а не в памяти.
    ///
    /// В памяти остаются только смещения: «моменты» могут хранить долгую
    /// историю, не занимая гигабайты RAM.
    pub fn on_disk(window: Duration) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let path = std::env::temp_dir().join(format!(
            "kvant-replay-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("не удалось создать {}", path.display()))?;

        Ok(Self {
            chunks: VecDeque::new(),
            audio: Vec::new(),
            headers: Vec::new(),
            codec: crate::encoder::Codec::H264,
            ten_bit: false,
            window,
            // Данные лежат в файле, поэтому память не ограничивает длину.
            limit_bytes: usize::MAX,
            bytes: 0,
            disk: Some(Disk { file, path, end: 0 }),
        })
    }

    /// Запоминает параметры кодирования и кодек.
    pub fn set_headers(&mut self, headers: Vec<u8>, codec: crate::encoder::Codec) {
        self.headers = headers;
        self.codec = codec;
    }

    pub fn set_ten_bit(&mut self, ten_bit: bool) {
        self.ten_bit = ten_bit;
    }

    /// Добавляет кадр и подрезает кольцо.
    pub fn push(&mut self, packet: Packet) {
        let storage = match self.disk.as_mut() {
            Some(disk) => match disk.write(&packet.data) {
                Ok(storage) => storage,
                Err(e) => {
                    // Диск мог кончиться или файл — закрыться. Терять
                    // запись из-за этого нельзя: кольцо продолжит работу в
                    // памяти.
                    tracing::warn!(error = %e, "кадр не попал в файл кольца — дальше кольцо в памяти");
                    self.disk = None;
                    Storage::Memory(packet.data)
                }
            },
            None => Storage::Memory(packet.data),
        };
        let chunk = Chunk {
            storage,
            key: packet.keyframe,
            pts_100ns: packet.pts_100ns,
        };
        self.bytes += chunk.len();
        self.chunks.push_back(chunk);
        self.trim();
        self.compact_if_needed();
    }

    /// Описывает звуковую дорожку.
    ///
    /// Параметры приходят из потока звука, когда тот открыл устройство.
    pub fn configure_audio(
        &mut self,
        key: usize,
        rate: u32,
        channels: u16,
        asc: Vec<u8>,
        bitrate: u32,
    ) {
        if let Some(track) = self.audio.iter_mut().find(|track| track.key == key) {
            track.rate = rate;
            track.channels = channels;
            track.asc = asc;
            track.bitrate = bitrate;
            return;
        }
        self.audio.push(AudioTrack {
            key,
            rate,
            channels,
            asc,
            bitrate,
            chunks: VecDeque::new(),
        });
        self.audio.sort_by_key(|track| track.key);
    }

    /// Добавляет звуковой пакет и подрезает кольцо.
    pub fn push_audio(&mut self, key: usize, data: Vec<u8>, pts_100ns: u64) {
        let Some(track) = self.audio.iter_mut().find(|track| track.key == key) else {
            return;
        };
        self.bytes += data.len();
        track.chunks.push_back(AudioChunk { data, pts_100ns });
        self.trim();
    }

    /// Сколько секунд истории сейчас в кольце.
    pub fn seconds(&self) -> f64 {
        let Some(first) = self.chunks.front() else {
            return 0.0;
        };
        let Some(last) = self.chunks.back() else {
            return 0.0;
        };
        (last.pts_100ns.saturating_sub(first.pts_100ns)) as f64 / 10_000_000.0
    }

    /// Сколько байт сейчас в кольце.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Сколько кадров в кольце.
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Пусто ли кольцо.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Отрезает лишнее: и по времени, и по объёму.
    ///
    /// Отрезка видео всегда идёт по границе ключевых кадров: то, что останется,
    /// должно начинаться с кадра, который можно декодировать с начала.
    /// Звук режется по тому же времени, иначе он разъедется с картинкой.
    fn trim(&mut self) {
        // Самое свежее время среди всех дорожек: по нему считается окно.
        let newest = self
            .chunks
            .back()
            .map(|chunk| chunk.pts_100ns)
            .into_iter()
            .chain(
                self.audio
                    .iter()
                    .filter_map(|track| track.chunks.back().map(|chunk| chunk.pts_100ns)),
            )
            .max();

        if let Some(newest) = newest {
            let window = self.window.as_nanos() as u64 / 100;
            let oldest_allowed = newest.saturating_sub(window);

            // Сначала по времени: старые кадры в окно не попадают. Последний
            // ключ не выбрасываем, даже если его время уже вне окна: пока
            // следующего ключа нет, декодировать оставшиеся P-кадры не с чего.
            let keep_from = self
                .chunks
                .iter()
                .rposition(|chunk| chunk.key)
                .unwrap_or(self.chunks.len());
            let expired = self
                .chunks
                .iter()
                .take(keep_from)
                .take_while(|chunk| chunk.pts_100ns < oldest_allowed)
                .count();
            for chunk in self.chunks.drain(..expired) {
                self.bytes -= chunk.len();
            }
            // Видео могло начаться раньше окна: последний ключ сохраняется,
            // пока следующий ключ не пришёл. Звук обрезается по тому же PTS,
            // поэтому сохранённые дорожки остаются синхронными.
            let video_start_pts = self
                .chunks
                .front()
                .map(|chunk| chunk.pts_100ns)
                .unwrap_or(oldest_allowed);
            for track in &mut self.audio {
                while let Some(front) = track.chunks.front() {
                    if front.pts_100ns >= video_start_pts {
                        break;
                    }
                    self.bytes -= front.data.len();
                    track.chunks.pop_front();
                }
            }
        }

        // Затем по объёму. Резать приходится по той же границе.
        while self.bytes > self.limit_bytes {
            // Убираем кадры до ближайшего ключевого.
            let mut removed = false;
            while let Some(front) = self.chunks.front() {
                if front.key {
                    break;
                }
                self.bytes -= front.len();
                self.chunks.pop_front();
                removed = true;
            }

            // Фронт — ключевой кадр. Он тоже уходит: началом следующего
            // отрезка станет следующий ключевой.
            //
            // Но только если он есть: иначе кольцо опустеет и сохранять
            // будет нечего.
            let has_another_key = self.chunks.iter().skip(1).any(|chunk| chunk.key);
            if let Some(front) = self.chunks.front() {
                if front.key && has_another_key {
                    self.bytes -= front.len();
                    self.chunks.pop_front();
                    removed = true;

                    // Заодно убираем P-кадры выброшенного GOP. Иначе после
                    // удаления одного ключа объём может стать ниже лимита,
                    // а фронт всё равно останется неключевым.
                    while self.chunks.front().is_some_and(|chunk| !chunk.key) {
                        let front = self.chunks.pop_front().expect("фронт только что проверен");
                        self.bytes -= front.len();
                        removed = true;
                    }
                }
            }

            if !removed {
                // Резать больше нечего: оставшийся кадр больше лимита, но
                // он единственный, и выбрасывать его нельзя.
                break;
            }
        }
    }

    /// С какого кадра начинать сохраняемый отрезок.
    ///
    /// Нужен ключевой кадр не позже отсечки: сохранение начинается с него,
    /// иначе первые кадры не с чем декодировать. Если ключевого кадра до
    /// отсечки нет, берётся самый поздний из имеющихся — пусть отрезок
    /// выйдет короче, зато целым.
    fn start_index(&self, last: Option<Duration>) -> usize {
        let Some(last) = last else {
            return self.chunks.iter().position(|chunk| chunk.key).unwrap_or(0);
        };
        let newest = self.chunks.back().map(|chunk| chunk.pts_100ns).unwrap_or(0);
        let cutoff = newest.saturating_sub(last.as_nanos() as u64 / 100);

        let mut start = None;
        let mut latest_key = None;
        for (index, chunk) in self.chunks.iter().enumerate() {
            if chunk.key {
                latest_key = Some(index);
                if chunk.pts_100ns <= cutoff {
                    start = Some(index);
                }
            }
        }
        start.or(latest_key).unwrap_or(0)
    }

    /// Сохраняет содержимое кольца в файл.
    ///
    /// Возвращает `None`, если сохранять нечего: пустой файл пользователю
    /// показывать незачем.
    pub fn save(
        &self,
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Option<std::path::PathBuf>> {
        self.save_last(path, width, height, fps, None)
    }

    /// Сохраняет последние `last` секунд кольца.
    ///
    /// `None` — сохранить всё кольцо. Начало всё равно выбирается по
    /// ключевому кадру: иначе отрезок не декодируется, а обрезка ровно по
    /// времени дала бы файл с мусором в начале.
    pub fn save_last(
        &self,
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: u32,
        last: Option<Duration>,
    ) -> Result<Option<std::path::PathBuf>> {
        if self.chunks.is_empty() || self.headers.is_empty() {
            return Ok(None);
        }

        let start = self.start_index(last);
        let start_pts = self
            .chunks
            .get(start)
            .map(|chunk| chunk.pts_100ns)
            .unwrap_or(0);

        let mut writer = if self.ten_bit {
            Mp4Writer::create_10bit(path, width, height, fps, &self.headers, self.codec)
        } else {
            Mp4Writer::create(path, width, height, fps, &self.headers, self.codec)
        }
        .with_context(|| format!("не удалось создать {}", path.display()))?;
        for chunk in self.chunks.iter().skip(start) {
            let data = self.chunk_bytes(chunk)?;
            writer.write_sample(&data, chunk.key, chunk.pts_100ns)?;
        }

        // Звук начинается не раньше картинки: иначе в начале файла повиснет
        // звук от кадров, которых уже нет. Пакет, идущий впритык к
        // ключевому кадру, остаётся — иначе пропадёт начало фразы.
        for track in &self.audio {
            let first = track
                .chunks
                .iter()
                .position(|chunk| chunk.pts_100ns >= start_pts);
            let Some(first) = first else { continue };
            writer.add_audio_track(
                track.key,
                track.rate,
                track.channels,
                &track.asc,
                track.bitrate,
            )?;
            for chunk in track.chunks.iter().skip(first) {
                writer.write_audio_sample(track.key, &chunk.data, chunk.pts_100ns)?;
            }
        }

        writer.finish().context("не удалось закрыть файл")?;

        Ok(Some(path.to_path_buf()))
    }

    /// Данные кадра: из памяти или из файла кольца.
    fn chunk_bytes<'a>(&'a self, chunk: &'a Chunk) -> Result<Cow<'a, [u8]>> {
        match &chunk.storage {
            Storage::Memory(data) => Ok(Cow::Borrowed(data)),
            Storage::Disk { offset, len } => {
                let disk = self.disk.as_ref().context("файл кольца уже закрыт")?;
                Ok(Cow::Owned(read_at(&disk.file, *offset, *len)?))
            }
        }
    }

    /// Переписывает файл кольца, когда в нём накопился мусор.
    ///
    /// Файл только растёт: выброшенные кадры остаются в нём до перезаписи.
    /// Когда мусора становится больше полезных данных, остаток переносится
    /// в новый файл — иначе «моменты» на диске занимали бы всё больше места.
    fn compact_if_needed(&mut self) {
        let Some(disk) = self.disk.as_ref() else {
            return;
        };
        let useful = self.bytes as u64;
        if disk.end <= useful * 2 + 32 * 1024 * 1024 {
            return;
        }

        if let Err(e) = self.compact() {
            tracing::warn!(error = %e, "файл кольца не переписался — продолжаю с текущим");
        }
    }

    fn compact(&mut self) -> Result<()> {
        let Some(old) = self.disk.as_ref() else {
            return Ok(());
        };
        let compact_path = old.path.with_extension("compact.tmp");

        // Сначала данные переносятся целиком: если что-то сорвётся, старое
        // кольцо останется нетронутым и запись не потеряется.
        let result = (|| -> Result<Vec<(u64, usize)>> {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&compact_path)
                .with_context(|| format!("не удалось создать {}", compact_path.display()))?;

            let mut offsets = Vec::with_capacity(self.chunks.len());
            let mut end = 0u64;
            for chunk in &self.chunks {
                let data: Cow<'_, [u8]> = match &chunk.storage {
                    Storage::Memory(data) => Cow::Borrowed(data.as_slice()),
                    Storage::Disk { offset, len } => Cow::Owned(read_at(&old.file, *offset, *len)?),
                };
                file.write_all(&data)?;
                offsets.push((end, data.len()));
                end += data.len() as u64;
            }
            file.flush()?;
            Ok(offsets)
        })();

        let offsets = match result {
            Ok(offsets) => offsets,
            Err(e) => {
                let _ = std::fs::remove_file(&compact_path);
                return Err(e);
            }
        };

        // Новый файл готов: старый заменяется, смещения переносятся.
        let old_path = old.path.clone();
        let _ = std::fs::remove_file(&old_path);
        std::fs::rename(&compact_path, &old_path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&old_path)
            .with_context(|| format!("не удалось открыть {}", old_path.display()))?;

        let mut end = 0u64;
        for (chunk, (offset, len)) in self.chunks.iter_mut().zip(offsets) {
            chunk.storage = Storage::Disk { offset, len };
            end = end.max(offset + len as u64);
        }
        self.disk = Some(Disk {
            file,
            path: old_path,
            end,
        });
        Ok(())
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        let Some(disk) = self.disk.take() else {
            return;
        };
        drop(disk.file);
        let _ = std::fs::remove_file(&disk.path);
        let _ = std::fs::remove_file(disk.path.with_extension("compact.tmp"));
    }
}

/// Читает кусок файла целиком.
fn read_at(file: &File, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut data = vec![0u8; len];
    let mut done = 0;
    while done < len {
        let read = file
            .seek_read(&mut data[done..], offset + done as u64)
            .context("не удалось прочитать кадр из файла кольца")?;
        if read == 0 {
            anyhow::bail!("файл кольца короче ожидаемого");
        }
        done += read;
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Кадр в виде NAL-единицы с длиной впереди — как их отдаёт кодировщик.
    fn sample(nal_type: u8) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.push(nal_type);
        data.push(0x11);
        data
    }

    /// Крупный кадр в том же формате: нужен, чтобы кольцо переполнилось.
    fn big_sample(nal_type: u8) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&2044u32.to_be_bytes());
        data.push(nal_type);
        data.extend_from_slice(&[0x11; 2043]);
        data
    }

    /// Тип первой NAL-единицы в данных файла.
    ///
    /// Данные лежат в боксе `mdat`: сначала заголовок, потом первый кадр, а в
    /// кадре — четыре байта длины и сама единица.
    fn first_nal_type(data: &[u8]) -> u8 {
        let mdat = data
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("бокс mdat найден");
        let unit = mdat + 12;
        // Четыре байта длины, затем первый байт единицы.
        data[unit + 4] & 0x1f
    }

    #[test]
    fn пустое_кольцо_пустое() {
        let ring = Ring::new(Duration::from_secs(30), 1024 * 1024);
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.seconds(), 0.0);
    }

    /// Отрезок должен начинаться с ключевого кадра: иначе файл не откроется.
    #[test]
    fn отрезок_начинается_с_ключевого_кадра() {
        let mut ring = Ring::new(Duration::from_secs(30), 1024 * 1024);
        ring.push(Packet {
            data: sample(1),
            keyframe: false,
            pts_100ns: 0,
        });
        ring.push(Packet {
            data: sample(5),
            keyframe: true,
            pts_100ns: 100,
        });
        ring.push(Packet {
            data: sample(1),
            keyframe: false,
            pts_100ns: 200,
        });

        // Проверяем через сохранение: пишем в файл и смотрим, что первым
        // идёт ключевой кадр.
        let path = std::env::temp_dir().join("kv-ring-test.mp4");
        let mut ring = ring;
        ring.set_headers(
            vec![0, 0, 0, 4, 0x67, 0x64, 0x00, 0x1e, 0, 0, 0, 2, 0x68, 0xce],
            crate::encoder::Codec::H264,
        );
        let saved = ring
            .save(&path, 640, 360, 30)
            .expect("сохранение не сорвалось");
        assert!(saved.is_some(), "файл должен сохраниться");

        let data = std::fs::read(&path).expect("файл читается");
        // Первый кадр в файле — ключевой: его тип 5.
        assert_eq!(first_nal_type(&data), 5, "первым должен идти ключевой кадр");

        let _ = std::fs::remove_file(&path);
    }

    /// Отрезок «последние секунды» начинается с ключевого кадра до отсечки.
    #[test]
    fn последние_секунды_начинаются_с_ключа() {
        let mut ring = Ring::new(Duration::from_secs(30), 64 * 1024 * 1024);
        // Кадр каждые 100 мс, ключевой — раз в секунду.
        for step in 0..100u64 {
            ring.push(Packet {
                data: vec![0u8; 10],
                keyframe: step % 10 == 0,
                pts_100ns: step * 1_000_000,
            });
        }

        // Новейший кадр — 9,9 с. Последние три секунды начинаются с 6,9 с,
        // а ключевой кадр до этой отсечки — на 6,0 с, шаг 60.
        assert_eq!(ring.start_index(Some(Duration::from_secs(3))), 60);
        assert_eq!(ring.start_index(None), 0, "без ограничения — с начала");
    }

    #[test]
    fn всё_кольцо_начинается_с_первого_ключа_при_ненулевом_pts() {
        let mut ring = Ring::new(Duration::from_secs(30), 1024 * 1024);
        for (pts, key) in [(5_000_000, true), (6_000_000, false), (7_000_000, true)] {
            ring.push(Packet {
                data: sample(if key { 5 } else { 1 }),
                keyframe: key,
                pts_100ns: pts,
            });
        }

        assert_eq!(
            ring.start_index(None),
            0,
            "без отсечки сохраняется всё кольцо"
        );
    }

    /// Старые кадры уходят из кольца, как только окно прошло.
    #[test]
    fn старые_кадры_уходят_из_кольца() {
        let mut ring = Ring::new(Duration::from_secs(2), 1024 * 1024);
        // Кадры с шагом 100 мс: за две секунды их будет двадцать.
        for step in 0..40u64 {
            ring.push(Packet {
                data: vec![0u8; 100],
                keyframe: step % 10 == 0,
                pts_100ns: step * 1_000_000,
            });
        }

        assert!(
            ring.seconds() <= 2.5,
            "в кольце должно быть не больше двух с половиной секунд: {}",
            ring.seconds()
        );
        assert!(ring.len() < 40, "старые кадры должны были уйти");
    }

    /// Временная обрезка не должна выбрасывать последний ключевой кадр.
    ///
    /// Следующий GOP ещё не пришёл, а начало окна уже ушло вперёд. Старый
    /// ключ приходится оставить: иначе фронт кольца станет P-кадром.
    #[test]
    fn временная_обрезка_сохраняет_последний_ключ() {
        let mut ring = Ring::new(Duration::from_secs(1), 1024 * 1024);
        for (step, key) in [(0, true), (2, false), (4, false), (6, false)] {
            ring.push(Packet {
                data: sample(if key { 5 } else { 1 }),
                keyframe: key,
                pts_100ns: step * 1_000_000,
            });
        }

        // Кадр на 1,2 с выходит за окно [0,2; 1,2], но нового ключа ещё нет.
        ring.push(Packet {
            data: sample(1),
            keyframe: false,
            pts_100ns: 12_000_000,
        });

        let front = ring.chunks.front().expect("кольцо не должно опустеть");
        assert!(front.key, "фронт после временной обрезки: {front:?}");
        assert_eq!(front.pts_100ns, 0, "должен остаться последний ключ");
    }

    /// Звук должен начинаться с того же кадра, что и оставшееся видео.
    ///
    /// Новый ключ на 3 с остаётся, хотя окно [4; 5] с его уже не включает.
    /// Обрезка звука по 4 с отбросила бы пакет на 3 с и сдвинула дорожки.
    #[test]
    fn звук_режется_по_началу_оставшегося_видео() {
        let mut ring = Ring::new(Duration::from_secs(1), 1024 * 1024);
        ring.configure_audio(0, 48_000, 2, vec![0x12, 0x10], 128_000);
        for (pts, key) in [
            (0, true),
            (1, false),
            (2, false),
            (3, true),
            (4, false),
            (5, false),
        ] {
            ring.push(Packet {
                data: sample(if key { 5 } else { 1 }),
                keyframe: key,
                pts_100ns: pts * 10_000_000,
            });
        }
        assert_eq!(
            ring.chunks.front().expect("видео осталось").pts_100ns,
            30_000_000,
            "первый GOP истекает, но следующий ключ старше начала окна"
        );

        for pts in [0u64, 2, 3, 4, 5] {
            ring.push_audio(0, vec![pts as u8], pts * 10_000_000);
        }

        let audio_pts: Vec<_> = ring.audio[0]
            .chunks
            .iter()
            .map(|chunk| chunk.pts_100ns)
            .collect();
        assert_eq!(
            audio_pts,
            vec![30_000_000, 40_000_000, 50_000_000],
            "звук до сохранённого видео удаляется, начиная с него — остаётся"
        );
        let start_pts = ring
            .chunks
            .get(ring.start_index(None))
            .expect("начало видео выбрано")
            .pts_100ns;
        assert_eq!(
            audio_pts.first(),
            Some(&start_pts),
            "начало дорожек совпадает"
        );
    }

    /// Обрезка по объёму тоже должна остановиться на ключевом кадре.
    #[test]
    fn обрезка_по_объёму_останавливается_на_ключе() {
        let mut ring = Ring::new(Duration::from_secs(600), 1024 * 1024);
        ring.push(Packet {
            data: vec![0; 600_000],
            keyframe: true,
            pts_100ns: 0,
        });
        ring.push(Packet {
            data: vec![0; 600_000],
            keyframe: false,
            pts_100ns: 1_000_000,
        });
        // Этот ключ разрешает выбросить первый GOP. После удаления одного
        // только ключа объём уже ниже лимита, но P-кадр перед ним остаётся.
        ring.push(Packet {
            data: sample(5),
            keyframe: true,
            pts_100ns: 2_000_000,
        });

        let front = ring.chunks.front().expect("кольцо не должно опустеть");
        assert!(
            front.key,
            "фронт после обрезки по объёму: pts={}, key={}",
            front.pts_100ns, front.key
        );
        assert_eq!(front.pts_100ns, 2_000_000, "следующий ключ на фронте");
    }

    /// Объём в памяти ограничен: иначе кольцо съест всю память.
    #[test]
    fn объём_ограничен() {
        let mut ring = Ring::new(Duration::from_secs(600), 2 * 1024 * 1024);
        for step in 0..2000u64 {
            ring.push(Packet {
                data: vec![0u8; 4096],
                keyframe: step % 30 == 0,
                pts_100ns: step * 100_000,
            });
        }

        assert!(
            ring.bytes() <= 4 * 1024 * 1024,
            "кольцо разрослось: {} байт",
            ring.bytes()
        );
        assert!(!ring.is_empty(), "кольцо не должно было опустеть");
    }

    /// Обрезка по объёму не должна оставлять начало с неключевого кадра.
    #[test]
    fn после_обрезки_начало_ключевое() {
        let mut ring = Ring::new(Duration::from_secs(600), 1024 * 1024);
        // Много кадров, ключевые — редко: так обрезка по объёму работает
        // по-настоящему.
        for step in 0..2000u64 {
            ring.push(Packet {
                data: big_sample(if step % 100 == 0 { 5 } else { 1 }),
                keyframe: step % 100 == 0,
                pts_100ns: step * 100_000,
            });
        }

        let mut ring = ring;
        ring.set_headers(
            vec![0, 0, 0, 4, 0x67, 0x64, 0x00, 0x1e, 0, 0, 0, 2, 0x68, 0xce],
            crate::encoder::Codec::H264,
        );
        let path = std::env::temp_dir().join("kv-ring-trim.mp4");
        ring.save(&path, 640, 360, 30).expect("сохранение");
        let data = std::fs::read(&path).expect("файл читается");
        assert_eq!(
            first_nal_type(&data),
            5,
            "после обрезки файл должен начинаться с ключевого кадра"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn десять_битное_кольцо_сохраняет_av1c() {
        let mut ring = Ring::new(Duration::from_secs(30), 64 * 1024 * 1024);
        ring.set_headers(
            vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x10],
            crate::encoder::Codec::Av1,
        );
        ring.set_ten_bit(true);
        ring.push(Packet {
            data: vec![0x32, 0x01, 0x00],
            keyframe: true,
            pts_100ns: 0,
        });
        let path = std::env::temp_dir().join("kv-ring-10bit-av1.mp4");
        ring.save(&path, 640, 360, 30).expect("save 10-bit AV1");
        let data = std::fs::read(&path).unwrap();
        let position = data.windows(4).position(|window| window == b"av1C").unwrap();
        assert_eq!(data[position + 4 + 2] & 0x2C, 0x2C);
        let _ = std::fs::remove_file(path);
    }

    /// Кольцо на диске хранит кадры в файле и отдаёт их при сохранении.
    #[test]
    fn кольцо_на_диске_сохраняет_кадры() {
        let mut ring = Ring::on_disk(Duration::from_secs(30)).expect("файл кольца создаётся");
        for step in 0..20u64 {
            ring.push(Packet {
                data: sample(if step == 0 { 5 } else { 1 }),
                keyframe: step == 0,
                pts_100ns: step * 1_000_000,
            });
        }
        assert!(!ring.is_empty(), "кадры должны попасть в кольцо");
        assert_eq!(ring.bytes(), 20 * 6, "в памяти считаются длины кадров");

        ring.set_headers(
            vec![0, 0, 0, 4, 0x67, 0x64, 0x00, 0x1e, 0, 0, 0, 2, 0x68, 0xce],
            crate::encoder::Codec::H264,
        );
        let path = std::env::temp_dir().join("kv-ring-disk.mp4");
        ring.save(&path, 640, 360, 30).expect("сохранение с диска");
        let data = std::fs::read(&path).expect("файл читается");
        assert_eq!(first_nal_type(&data), 5, "первым идёт ключевой кадр");

        let _ = std::fs::remove_file(&path);
    }
}
