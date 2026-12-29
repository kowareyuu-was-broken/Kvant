//! Запись экрана и «моменты».
//!
//! ## Как это устроено
//!
//! 1. Отдельный поток открывает захват и держит его открытым.
//! 2. Каждый кадр берётся из видеопамяти и кодируется на видеокарте.
//! 3. Закодированные кадры складываются в кольцо: там лежит последняя
//!    половина минуты записи.
//! 4. По нажатию горячей клавиши кольцо вырезается в отдельный файл.
//! 5. Обычная запись пишет в файл сразу, минуя кольцо.
//!
//! ## Почему поток отдельный
//!
//! Захват Windows Graphics Capture живёт в своём потоке: пока кадр не
//! забран, новые не приходят. Если ждать кадра в общем потоке агента, весь
//! агент встанет на время ожидания — а он ещё отвечает на запросы окна
//! настроек.

use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::audio::{self, Event, Source};
use crate::encoder::nv::NvEncoder;
use crate::encoder::{EncodeParams, VideoEncoder};
use crate::mp4::Mp4Writer;
use crate::ring::Ring;
use crate::shader::{adjust_pixels, Adjust};
use crate::stretch::Scaler;
use crate::wgc::{Capture, FrameTexture};

/// Что значит «источник» для записи.
#[derive(Debug, Clone)]
pub enum Target {
    /// Весь экран целиком.
    Desktop,
    /// Конкретный монитор по имени устройства.
    Monitor(String),
    /// Окно по заголовку: подбирается первое подходящее.
    Window(String),
    /// Процесс игры: кадры приходят из kv-hook.dll.
    ///
    /// В эксклюзивном полном экране у обычного захвата нет картинки.
    /// Если DLL не удалось загрузить, запись откатывается к окну игры
    /// или ко всему экрану.
    Game { pid: u32, title: String },
}

/// Что записать.
#[derive(Debug, Clone)]
pub enum Request {
    /// Начать обычную запись в файл.
    Record {
        target: Target,
        params: EncodeParams,
        /// Папка для записи. `None` — папка программы.
        folder: Option<PathBuf>,
        /// Шаблон имени файла. Пусто — имя по умолчанию.
        template: String,
    },
    /// Начать постоянное кольцо для «моментов».
    Moments {
        target: Target,
        params: EncodeParams,
        /// Папка для записи. `None` — папка программы.
        folder: Option<PathBuf>,
        /// Сколько секунд истории держать в кольце.
        buffer_seconds: u32,
        /// Сколько секунд сохранять по нажатию.
        save_seconds: u32,
        /// Предел памяти под кольцо, МБ. `0` — без предела.
        memory_mb: u32,
        /// Держать кольцо в памяти, а не в файле.
        memory_only: bool,
    },
    /// Остановить запись.
    Stop,
    /// Приостановить запись или продолжить её.
    ///
    /// Пауза не закрывает файл: кадры и звук перестают в него попадать,
    /// а общая шкала времени не включает паузу.
    Pause { paused: bool },
    /// Сохранить содержимое кольца в файл.
    SaveMoment {
        /// Переопределяет длительность по умолчанию для этого сеанса.
        seconds: Option<u32>,
        /// Имя файла и уведомление для highlights.
        highlight: bool,
    },
    /// Отдать последний кадр для снимка экрана.
    ///
    /// Захват не открывается заново: кадр уже лежит в сеансе записи.
    /// Пиксели приходят в ответе, кодированием занимается агент.
    Screenshot,
    /// Изменить правки цвета на ходу.
    Adjust(crate::shader::Adjust),
    /// Завершить работу потока.
    Quit,
}

/// Ответ на команду: что получилось.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Текст для показа пользователю.
    pub message: String,
    /// Путь к сохранённому файлу, если он есть.
    pub file: Option<PathBuf>,
    /// Команда выполнена. `false` — отказ: состояние записи менять нельзя.
    pub ok: bool,
    /// Кадр в пикселях BGRA: заполняется только ответом на [`Request::Screenshot`].
    pub frame: Option<crate::wgc::Frame>,
}

impl Outcome {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file: None,
            ok: true,
            frame: None,
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file: None,
            ok: false,
            frame: None,
        }
    }
}

struct RecorderCommand {
    id: u64,
    request: Request,
}

struct RecorderReply {
    id: u64,
    outcome: Outcome,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RecorderTransportError(#[source] anyhow::Error);

/// Счётчики, которые интересно видеть в оверлее.
#[derive(Debug, Default)]
pub struct Counters {
    /// Всего закодировано кадров.
    pub frames: AtomicU64,
    /// Сколько кадров потеряно: захват отдаёт кадры с частотой экрана, и
    /// если мы не успеваем, они просто не приходят.
    pub dropped: AtomicU64,
}

/// Общее время записи без отрезков на паузе.
///
/// Видео и звук обязаны считаться от одной шкалы: счётчик кадров не видит
/// ни задержек кодировщика, ни времени, проведённого на паузе.
struct RecordingTimeline {
    start: Instant,
    paused: Duration,
    paused_at: Option<Instant>,
}

impl RecordingTimeline {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            paused: Duration::ZERO,
            paused_at: None,
        }
    }

    fn now_100ns(&self) -> u64 {
        let elapsed = match self.paused_at {
            Some(paused_at) => paused_at.duration_since(self.start),
            None => self.start.elapsed(),
        }
        .saturating_sub(self.paused);
        (elapsed.as_nanos() / 100).min(u64::MAX as u128) as u64
    }

    fn pause(&mut self) {
        if self.paused_at.is_none() {
            self.paused_at = Some(Instant::now());
        }
    }

    fn resume(&mut self) {
        if let Some(paused_at) = self.paused_at.take() {
            self.paused = self.paused.saturating_add(paused_at.elapsed());
        }
    }
}

/// Приводит часы отдельного звукового работника к общей шкале записи.
#[derive(Debug, Clone, Copy)]
struct AudioRebase {
    offset: i128,
    needs_rebase: bool,
}

impl Default for AudioRebase {
    fn default() -> Self {
        Self {
            offset: 0,
            needs_rebase: true,
        }
    }
}

impl AudioRebase {
    /// Выравнивает первый пакет по общей шкале, далее сохраняет его шаги.
    fn rebase(&mut self, worker_pts: u64, timeline_pts: u64) -> Result<u64> {
        let offset = if self.needs_rebase {
            i128::from(timeline_pts) - i128::from(worker_pts)
        } else {
            self.offset
        };
        let pts = u64::try_from(i128::from(worker_pts) + offset)
            .context("смещённая метка звука не помещается в u64")?;
        if self.needs_rebase {
            self.offset = offset;
            self.needs_rebase = false;
        }
        Ok(pts)
    }

    fn reset(&mut self) {
        self.needs_rebase = true;
    }
}

/// Записывающий конвейер.
pub struct Recorder {
    commands: Sender<RecorderCommand>,
    outcomes: Receiver<RecorderReply>,
    next_request_id: AtomicU64,
    counters: Arc<Counters>,
    stopped: Arc<AtomicBool>,
    /// Файл, куда идёт запись прямо сейчас.
    ///
    /// Нужен оверлею: он показывает, в какой файл пишется. Знание живёт
    /// здесь, потому что путь известен только внутри потока записи.
    current_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    /// Запланированный файл: защищает галерею до создания MP4.
    pending_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    audio_meters: Arc<audio::AudioMeters>,
    /// Сериализует создание/завершение файла и операции галереи.
    lifecycle: Arc<parking_lot::Mutex<()>>,
    handle: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Recorder {
    /// Создаёт записывающий конвейер и запускает его поток.
    pub fn start() -> Self {
        let (commands, inbox) = bounded(8);
        let (outbox, outcomes) = unbounded();
        let next_request_id = AtomicU64::new(1);
        let counters = Arc::new(Counters::default());
        let stopped = Arc::new(AtomicBool::new(false));
        let current_file = Arc::new(std::sync::RwLock::new(None));
        let pending_file = Arc::new(std::sync::RwLock::new(None));
        let audio_meters = Arc::new(audio::AudioMeters::default());
        let lifecycle = Arc::new(parking_lot::Mutex::new(()));

        let thread_counters = counters.clone();
        let thread_stopped = stopped.clone();
        let thread_file = current_file.clone();
        let thread_pending = pending_file.clone();
        let thread_meters = audio_meters.clone();
        let handle = std::thread::Builder::new()
            .name("kv-recorder".to_string())
            .spawn(move || {
                if let Err(e) = run(
                    inbox,
                    outbox,
                    thread_counters,
                    thread_stopped,
                    thread_file,
                    thread_pending,
                    thread_meters,
                ) {
                    tracing::error!(error = %e, "записывающий поток остановился");
                }
            })
            .expect("поток записи создаётся");

        Self {
            commands,
            outcomes,
            next_request_id,
            counters,
            stopped,
            current_file,
            pending_file,
            audio_meters,
            lifecycle,
            handle: parking_lot::Mutex::new(Some(handle)),
        }
    }

    /// Отправляет команду и ждёт ответа.
    ///
    /// Ответ нужен пользователю: «сохранено» или «не получилось» — иначе
    /// нажатие выглядит как ничего не сделавшее.
    pub fn request(&self, request: Request) -> Result<Outcome> {
        let _lifecycle = self.lifecycle.lock();
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        self.commands
            .send(RecorderCommand { id, request })
            .map_err(|error| RecorderTransportError(anyhow::Error::new(error).context("поток записи не отвечает")))?;
        Ok(receive_reply(&self.outcomes, id).map_err(RecorderTransportError)?)
    }

    /// Сериализует команды записи и операции галереи.
    pub fn lifecycle(&self) -> Arc<parking_lot::Mutex<()>> {
        self.lifecycle.clone()
    }

    /// Счётчики для оверлея.
    pub fn counters(&self) -> Arc<Counters> {
        self.counters.clone()
    }

    /// Файл, куда идёт запись прямо сейчас.
    pub fn current_file(&self) -> Option<PathBuf> {
        self.current_file.read().ok().and_then(|file| file.clone())
    }

    /// Файл, который нельзя трогать в галерее, включая ещё не созданный MP4.
    pub fn active_file(&self) -> Option<PathBuf> {
        let pending = self.pending_file.read().ok().and_then(|file| file.clone());
        let current = self.current_file.read().ok().and_then(|file| file.clone());
        active_file_path(current, pending)
    }

    pub fn audio_levels(&self) -> audio::AudioLevels {
        self.audio_meters.levels()
    }

    /// Завершает сеанс, дожидается финализации MP4 и останавливает поток.
    pub fn shutdown(self: Arc<Self>) -> Result<()> {
        let outcome = self.request(Request::Quit);
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().take() {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("поток записи завершился с паникой"))?;
        }
        let outcome = outcome?;
        if !outcome.ok {
            anyhow::bail!("{}", outcome.message);
        }
        Ok(())
    }

    /// Останавливает поток записи.
    pub fn stop(&self) {
        self.audio_meters.reset();
        let _ = self.commands.send(RecorderCommand {
            id: 0,
            request: Request::Quit,
        });
        self.stopped.store(true, Ordering::SeqCst);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Состояние потока записи.
struct Session {
    /// Захват экрана: живёт, пока идёт запись.
    capture: Option<CaptureSource>,
    /// Кодировщик.
    encoder: Option<NvEncoder>,
    /// Кольцо для «моментов».
    ring: Ring,
    /// Обычная запись: пишет в файл сразу.
    writer: Option<Mp4Writer>,
    /// Куда пишется обычная запись.
    record_path: Option<PathBuf>,
    /// Папка для записи: своя, если пользователь её выбрал.
    folder: Option<PathBuf>,
    /// Параметры кодирования.
    params: EncodeParams,
    /// Это режим моментов: файла нет, есть только кольцо.
    moments_only: bool,
    /// Запись на паузе: кадры и звук не попадают в файл.
    paused: bool,
    /// Общее активное время видео и звука.
    timeline: RecordingTimeline,
    /// Последний вход кодера: только защита от одинаковых 100-нс тиков.
    last_encoder_pts: Option<u64>,
    /// Своё смещение часов для каждого звукового работника.
    audio_rebase: Vec<AudioRebase>,
    /// Сколько секунд сохранять по нажатию. `0` — всё кольцо.
    save_seconds: u32,
    /// Шейдерная обработка кадра: масштаб, растяжение, цвет и формат.
    ///
    /// None, когда источник уже совпадает с выходом и обработка не нужна.
    scaler: Option<Scaler>,
    /// Последний полученный кадр.
    ///
    /// Нужен, потому что система отдаёт кадры не каждый раз: на неподвижном
    /// экране новый кадр приходит раз в пару секунд. Запись без этого
    /// вставала бы колом, а видео шло бы рывками.
    last_frame: Option<FrameTexture>,
    /// Потоки звука: система и микрофон.
    ///
    /// Каждый пишет свою дорожку. Пусто, когда звук выключен.
    audio: Vec<audio::Worker>,
    /// Публикуется только после реального создания MP4.
    current_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    /// Запланированный файл защищает галерею до создания MP4.
    pending_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
}

impl Session {
    /// Длительность одного кадра: запись идёт с выбранной частотой.
    fn frame_step(&self) -> Duration {
        let fps = self.params.fps.max(1);
        Duration::from_nanos(1_000_000_000 / u64::from(fps))
    }

    /// Создаёт MP4 только после появления настоящих заголовков кодера.
    fn ensure_writer(&mut self) -> Result<()> {
        let Some(encoder) = self.encoder.as_ref() else {
            return Ok(());
        };
        let headers = encoder.headers();
        if headers.is_empty() {
            return Ok(());
        }
        let writer_headers = encoder.headers();
        self.ring.set_headers(headers, self.params.codec);
        self.ring.set_ten_bit(self.params.ten_bit);
        if self.moments_only || self.writer.is_some() {
            return Ok(());
        }
        let path = self
            .record_path
            .clone()
            .context("не выбрано имя файла записи")?;
        let writer = if self.params.ten_bit {
            Mp4Writer::create_10bit(
                &path,
                self.params.width,
                self.params.height,
                self.params.fps,
                &writer_headers,
                self.params.codec,
            )
        } else {
            Mp4Writer::create(
                &path,
                self.params.width,
                self.params.height,
                self.params.fps,
                &writer_headers,
                self.params.codec,
            )
        }
        .with_context(|| format!("не удалось создать {}", path.display()))?;
        self.writer = Some(writer);
        set_current_file(&self.current_file, Some(path));
        Ok(())
    }

    /// Забирает готовые звуковые пакеты и пишет их в файл и кольцо.
    ///
    /// `keep == false` — пауза: пакеты всё равно забираются, иначе очередь
    /// росла бы, но никуда не пишутся. Звук паузы в файл попадать не должен.
    fn drain_audio(&mut self, keep: bool) {
        for index in 0..self.audio.len() {
            let track = self.audio[index].track;
            loop {
                let event = match self.audio[index].events.try_recv() {
                    Ok(event) => event,
                    Err(_) => break,
                };
                match event {
                    Event::Ready {
                        rate,
                        channels,
                        asc,
                        bitrate,
                    } => {
                        // Дорожка заводится всегда: устройство может
                        // запуститься уже во время паузы, и после
                        // продолжения писать её было бы некуда.
                        self.ring
                            .configure_audio(track, rate, channels, asc.clone(), bitrate);
                        if let Some(writer) = self.writer.as_mut() {
                            if let Err(e) =
                                writer.add_audio_track(track, rate, channels, &asc, bitrate)
                            {
                                tracing::warn!(error = %e, "звуковая дорожка не заведена");
                            }
                        }
                    }
                    Event::Packet { data, pts_100ns } => {
                        if !keep {
                            continue;
                        }
                        let timeline_pts = self.timeline.now_100ns();
                        let pts_100ns =
                            match self.audio_rebase[index].rebase(pts_100ns, timeline_pts) {
                                Ok(pts) => pts,
                                Err(e) => {
                                    tracing::warn!(error = %e, "метка звука не сместилась");
                                    continue;
                                }
                            };
                        self.ring.push_audio(track, data.clone(), pts_100ns);
                        if let Some(writer) = self.writer.as_mut() {
                            if let Err(e) = writer.write_audio_sample(track, &data, pts_100ns) {
                                tracing::warn!(error = %e, "звук не записался");
                            }
                        }
                    }
                    Event::Failed(message) => {
                        tracing::warn!(error = %message, "источник звука не пишется");
                    }
                }
            }
        }
    }

    /// Останавливает звук и досохраняет последние пакеты.
    ///
    /// Кодировщик держит пару пакетов наперёд, и без остановки хвост звука
    /// пропал бы.
    fn shutdown_audio(&mut self) {
        for worker in &mut self.audio {
            worker.stop_and_join();
        }
        // На паузе хвост тоже выбрасывается: иначе в файл попало бы
        // несколько миллисекунд звука, которого в картинке нет.
        self.drain_audio(!self.paused);
    }

    /// Досылает кадры, которые кодировщик держит наперёд.
    ///
    /// Без этого файл получается короче записи на длину задержки
    /// кодировщика: последние кадры остаются внутри него.
    fn shutdown_video(&mut self) -> Result<()> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(());
        };
        let packets = encoder.flush()?;
        if !packets.is_empty() {
            self.ensure_writer()?;
        }
        for packet in packets {
            self.ring.push(packet.clone());
            if let Some(writer) = self.writer.as_mut() {
                writer.write_sample(&packet.data, packet.keyframe, packet.pts_100ns)?;
            }
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<()> {
        self.shutdown_audio();
        let video_result = self.shutdown_video();
        let writer_result = match self.writer.take() {
            Some(writer) => writer.finish().context("не удалось финализировать запись"),
            None => Ok(()),
        };
        video_result.and(writer_result)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        set_current_file(&self.current_file, None);
        set_pending_file(&self.pending_file, None);
    }
}

/// Главный цикл потока записи.
fn run(
    inbox: Receiver<RecorderCommand>,
    outbox: Sender<RecorderReply>,
    counters: Arc<Counters>,
    _stopped: Arc<AtomicBool>,
    current_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    // Запланированный файл защищает галерею до создания MP4.
    pending_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    audio_meters: Arc<audio::AudioMeters>,
) -> Result<()> {
    let mut session: Option<Session> = None;
    // Когда должен быть закодирован следующий кадр. Расписание идёт по
    // часам, а не по длительности итерации.
    let mut next_frame = Instant::now();

    loop {
        // Команды забираются без блокировки: ожидание с таймаутом на Windows
        // округляется до системного тика в 15,6 мс, и запись с частотой 30
        // кадров шла бы с частотой 20.
        match inbox.try_recv() {
            Ok(command) => {
                let quit = matches!(command.request, Request::Quit);
                let outcome = handle(
                    &mut session,
                    command.request,
                    &current_file,
                    &pending_file,
                    &audio_meters,
                );
                let _ = outbox.send(RecorderReply {
                    id: command.id,
                    outcome,
                });
                if quit {
                    break;
                }
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => break,
        }

        // Сообщения Windows: без них захват не выдаёт кадров —
        // событие приходит через очередь сообщений потока.
        kv_core::messages::pump();

        let Some(current) = session.as_mut() else {
            next_frame = Instant::now();
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };

        // До следующего кадра спим одним точным ожиданием: команда может
        // подождать кадр, это доли миллисекунды для пользователя.
        let remaining = next_frame.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
            continue;
        }

        let step = current.frame_step();
        if let Err(e) = pump(current, &counters) {
            // Цепочка причин целиком: верхняя ошибка обычно общая, а
            // настоящая причина лежит глубже.
            tracing::warn!("кадр не удалось обработать: {e:#}");
        }
        // Расписание считается от предыдущего кадра: так перебег ожидания
        // не накапливается. Отстали сильнее кадра — догонять пачкой значит
        // записать рывок, поэтому расписание сдвигается вперёд.
        next_frame += step;
        if next_frame < Instant::now() {
            next_frame = Instant::now() + step;
        }
    }

    tracing::info!("поток записи завершён");
    Ok(())
}

/// Обрабатывает команду.
fn handle(
    session: &mut Option<Session>,
    request: Request,
    current_file: &Arc<std::sync::RwLock<Option<PathBuf>>>,
    pending_file: &Arc<std::sync::RwLock<Option<PathBuf>>>,
    audio_meters: &Arc<audio::AudioMeters>,
) -> Outcome {
    match request {
        Request::Record {
            target,
            params,
            folder,
            template,
        } => {
            if let Err(error) = shutdown_current_session(session) {
                return Outcome::failed(format!("предыдущая запись не завершена: {error:#}"));
            }
            match open_session(
                target,
                params,
                false,
                folder,
                0,
                0,
                0,
                true,
                &template,
                audio_meters.clone(),
                current_file.clone(),
                pending_file.clone(),
            ) {
                Ok(current) => {
                    *session = Some(current);
                    Outcome::plain("Запись идёт")
                }
                Err(e) => Outcome::failed(format!("Запись не началась: {e:#}")),
            }
        }
        Request::Moments {
            target,
            params,
            folder,
            buffer_seconds,
            save_seconds,
            memory_mb,
            memory_only,
        } => {
            if let Err(error) = shutdown_current_session(session) {
                return Outcome::failed(format!("предыдущая запись не завершена: {error:#}"));
            }
            match open_session(
                target,
                params,
                true,
                folder,
                buffer_seconds,
                save_seconds,
                memory_mb,
                memory_only,
                "",
                audio_meters.clone(),
                current_file.clone(),
                pending_file.clone(),
            ) {
                Ok(current) => {
                    set_current_file(current_file, None);
                    *session = Some(current);
                    Outcome::plain("Моменты включены")
                }
                Err(e) => Outcome::failed(format!("Моменты не включились: {e:#}")),
            }
        }
        Request::Stop => finish_session(session, current_file, pending_file, audio_meters),
        Request::Pause { paused } => {
            let Some(current) = session.as_mut() else {
                return Outcome::failed("Запись не идёт");
            };
            if current.moments_only {
                return Outcome::failed("Моменты не приостанавливаются");
            }
            if current.paused == paused {
                return Outcome::plain(if paused {
                    "Запись уже на паузе"
                } else {
                    "Запись и так идёт"
                });
            }
            if paused {
                current.timeline.pause();
                current.paused = true;
                // Граница паузы: уже накопившиеся пакеты в файл не попадут.
                current.drain_audio(false);
            } else {
                // Всё, что пришло во время паузы, выбрасываем до возврата
                // дорожек к общей шкале.
                current.drain_audio(false);
                current.timeline.resume();
                current.paused = false;
                for rebase in &mut current.audio_rebase {
                    rebase.reset();
                }
            }
            Outcome::plain(if paused {
                "Запись приостановлена"
            } else {
                "Запись продолжена"
            })
        }
        Request::Adjust(adjust) => {
            // Правки применяются к текущей записи: пользователь видит
            // результат сразу, не перезаписывая файл.
            if let Some(current) = session.as_mut() {
                if let Some(scaler) = current.scaler.as_mut() {
                    scaler.set_adjust(adjust);
                }
            }
            Outcome::plain("Правки цвета применены")
        }
        Request::SaveMoment {
            seconds,
            highlight,
        } => {
            let Some(current) = session.as_ref() else {
                return Outcome::plain("Моменты не включены");
            };
            save_moment(current, seconds, highlight)
        }
        Request::Screenshot => {
            let Some(current) = session.as_ref() else {
                return Outcome::failed("Запись не идёт");
            };
            let Some(capture) = current.capture.as_ref() else {
                return Outcome::failed("Захват закрыт");
            };

            // Свежий кадр берём, только если он уже пришёл: на неподвижном
            // экране новый кадр приходит редко, и ждать его значит задерживать
            // нажатие. Если свежего нет — снимаем последний, который уже
            // показан в записи.
            let fresh = match capture.next_frame(Duration::ZERO) {
                Ok(frame) => Some(frame),
                Err(_) => capture.next_frame(Duration::from_millis(300)).ok(),
            };
            let frame = match fresh {
                Some(frame) => Some(frame),
                None => current
                    .last_frame
                    .as_ref()
                    .and_then(|last| capture.read_back(last).ok()),
            };

            match frame {
                Some(frame) if !frame.is_empty() => Outcome {
                    message: "Снимок экрана готов".to_string(),
                    file: None,
                    ok: true,
                    frame: Some(frame),
                },
                _ => Outcome::failed("Не удалось получить кадр для снимка"),
            }
        }
        Request::Quit => finish_session(session, current_file, pending_file, audio_meters),
    }
}

fn shutdown_current_session(session: &mut Option<Session>) -> Result<()> {
    let Some(mut current) = session.take() else {
        return Ok(());
    };
    current.shutdown()
}

fn finish_session(
    session: &mut Option<Session>,
    current_file: &Arc<std::sync::RwLock<Option<PathBuf>>>,
    pending_file: &Arc<std::sync::RwLock<Option<PathBuf>>>,
    audio_meters: &Arc<audio::AudioMeters>,
) -> Outcome {
    audio_meters.reset();
    let outcome = match session.take() {
        Some(mut current) => {
            let result = current.shutdown();
            let file = current.record_path.clone().filter(|path| path.is_file());
            match result {
                Ok(()) => {
                    let message = match &file {
                        Some(path) => format!("Запись остановлена: {}", path.display()),
                        None => "Запись остановлена".to_string(),
                    };
                    Outcome {
                        message,
                        file,
                        ok: true,
                        frame: None,
                    }
                }
                Err(error) => Outcome {
                    message: format!("Запись завершена с ошибкой финализации: {error:#}"),
                    file,
                    ok: false,
                    frame: None,
                },
            }
        }
        None => Outcome::plain("Запись и не шла"),
    };
    set_current_file(current_file, None);
    set_pending_file(pending_file, None);
    outcome
}

fn receive_reply(outcomes: &Receiver<RecorderReply>, id: u64) -> Result<Outcome> {
    loop {
        let reply = outcomes.recv().context("поток записи не ответил")?;
        if reply.id == id {
            return Ok(reply.outcome);
        }
    }
}

fn active_file_path(current: Option<PathBuf>, pending: Option<PathBuf>) -> Option<PathBuf> {
    pending.or(current)
}

/// Запоминает файл, куда идёт запись.
fn set_current_file(slot: &Arc<std::sync::RwLock<Option<PathBuf>>>, file: Option<PathBuf>) {
    if let Ok(mut current) = slot.write() {
        *current = file;
    }
}

fn set_pending_file(slot: &Arc<std::sync::RwLock<Option<PathBuf>>>, file: Option<PathBuf>) {
    if let Ok(mut pending) = slot.write() {
        *pending = file;
    }
}

/// Открывает захват и кодировщик.
fn open_session(
    target: Target,
    params: EncodeParams,
    moments_only: bool,
    folder: Option<PathBuf>,
    buffer_seconds: u32,
    save_seconds: u32,
    memory_mb: u32,
    memory_only: bool,
    template: &str,
    audio_meters: Arc<audio::AudioMeters>,
    current_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
    pending_file: Arc<std::sync::RwLock<Option<PathBuf>>>,
) -> Result<Session> {
    audio_meters.reset();
    let capture = open_capture(&target, params.capture_cursor, params.fps)
        .context("не удалось открыть захват")?;
    let size = capture.size();

    // Итоговый размер кадра. Пресет из настроек (1080p, 1440p, 4K) важнее
    // родного размера источника — иначе выбранное разрешение ничего бы не
    // меняло.
    let mut params = params;
    let preset = if params.width >= 2 && params.height >= 2 {
        Some((params.width & !1, params.height & !1))
    } else {
        None
    };
    params.width = size.0;
    params.height = size.1;

    let output = output_size(size, preset, params.stretch.is_on());
    let adjust = params.adjust;
    // Unity и некоторые другие движки отдают кадр в RGBA8. Кодировщик
    // ждёт BGRA8, поэтому такой кадр проходит через шейдер даже без
    // масштабирования: он же и переставляет каналы.
    let shader = capture.needs_shader();

    // Параметры всегда описывают именно тот чётный кадр, который уйдёт в
    // кодировщик. Даже без пресета нечётный источник нужно обрезать до
    // чётного размера, иначе NVENC округлит его независимо от MP4.
    params.width = output.0;
    params.height = output.1;

    // Шейдер масштабирует кадр до итогового размера, правит цвет и
    // переставляет каналы, если игра отдала RGBA8. Любое расхождение с
    // источником тоже требует шейдер, включая обычное округление нечётного
    // размера вниз.
    let scaler = if output != size
        || shader
        || params.stretch.is_on()
        || preset.is_some()
        || adjust != crate::shader::Adjust::default()
    {
        Some(Scaler::new(params.stretch, output, adjust).with_conversion(shader))
    } else {
        None
    };

    // Кодировщик создаётся под итоговый размер: кадр другого размера он
    // не примет.
    let encoder = NvEncoder::new_gpu(params.clone(), capture.device(), capture.context())
        .context("не удалось создать кодировщик")?;

    // Окно кольца — то, что выбрал пользователь. Запись кольцо не
    // показывает, но держит: так «момент» готов в любой момент.
    let window = if moments_only {
        Duration::from_secs(u64::from(buffer_seconds.max(1)))
    } else {
        Duration::from_secs(u64::from(params.keyframe_seconds.max(1)) * 30)
    };
    let limit = if moments_only {
        if memory_mb == 0 {
            usize::MAX
        } else {
            memory_mb as usize * 1024 * 1024
        }
    } else {
        256 * 1024 * 1024
    };
    let ring = if moments_only && !memory_only {
        match Ring::on_disk(window) {
            Ok(ring) => ring,
            Err(e) => {
                tracing::warn!(error = %e, "кольцо на диске не открылось — храню в памяти");
                Ring::new(window, limit)
            }
        }
    } else {
        Ring::new(window, limit)
    };
    let record_path = if moments_only {
        None
    } else {
        let game = match &target {
            Target::Window(title) => title.as_str(),
            Target::Game { title, .. } => title.as_str(),
            Target::Monitor(_) => "Экран",
            Target::Desktop => "Рабочий стол",
        };
        Some(record_file_name(&params, folder.as_deref(), template, game))
    };
    let writer = None;

    tracing::info!(width = size.0, height = size.1, "захват открыт");

    // Первый кадр ждётся до запуска звука: к возврату из сеанса уже есть
    // что кодировать, а общая шкала времени запускается вместе со звуком.
    let first_frame = capture.next_frame_texture(Duration::from_millis(500)).ok();

    // Звук запускается последним: если устройство занято или его нет,
    // запись видео всё равно начнётся.
    let mut audio = Vec::new();
    if params.audio_system {
        audio.push(audio::Worker::start(
            0,
            Source::System,
            audio::Options {
                device: params.audio_system_device.clone(),
                ..audio::Options::default()
            },
            audio_meters.clone(),
        ));
    }
    if params.audio_microphone {
        audio.push(audio::Worker::start(
            1,
            Source::Microphone,
            audio::Options {
                device: params.audio_microphone_device.clone(),
                gain: params.mic_gain,
                push_to_talk: params.push_to_talk,
                ptt_key: params.ptt_key,
            },
            audio_meters.clone(),
        ));
    }

    let timeline = RecordingTimeline::new();
    let audio_rebase = vec![AudioRebase::default(); audio.len()];
    let pending = if moments_only { None } else { record_path.clone() };
    set_pending_file(&pending_file, pending);

    Ok(Session {
        capture: Some(capture),
        encoder: Some(encoder),
        ring,
        writer,
        record_path,
        params,
        moments_only,
        paused: false,
        timeline,
        last_encoder_pts: None,
        audio_rebase,
        save_seconds,
        last_frame: first_frame,
        scaler,
        folder,
        audio,
        current_file,
        pending_file,
    })
}

/// Размер, в котором будет записан кадр: положительный и всегда чётный.
///
/// Пресет важнее родного размера: пользователь выбрал готовое разрешение.
/// Растягивание меняет пропорции, поэтому применяется только без пресета —
/// иначе оно спорило бы с выбранным размером.
fn output_size(source: (u32, u32), preset: Option<(u32, u32)>, stretch: bool) -> (u32, u32) {
    let (width, height) = match preset {
        Some(size) => size,
        None if stretch => crate::stretch::wide_size(source),
        None => source,
    };

    // H.264 и контейнер должны одинаково понимать размер кадра. Ноль и
    // единица приводятся к двум пикселям, остальные нечётные значения — к
    // ближайшему меньшему чётному.
    (width.max(2) & !1, height.max(2) & !1)
}

/// Источник кадров: обычный захват или DLL внутри игры.
///
/// Разница только в том, откуда берётся кадр. Кодировщик и запись
/// работают с обоими одинаково.
enum CaptureSource {
    Wgc(Capture),
    Hook(crate::hook::HookCapture),
}

impl CaptureSource {
    fn device(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11Device {
        match self {
            Self::Wgc(capture) => capture.device(),
            Self::Hook(capture) => capture.device(),
        }
    }

    fn context(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext {
        match self {
            Self::Wgc(capture) => capture.context(),
            Self::Hook(capture) => capture.context(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Wgc(capture) => capture.size(),
            Self::Hook(capture) => capture.size(),
        }
    }

    fn next_frame_texture(&self, timeout: Duration) -> Result<FrameTexture> {
        match self {
            Self::Wgc(capture) => capture.next_frame_texture(timeout),
            Self::Hook(capture) => capture.next_frame_texture(timeout),
        }
    }

    fn next_frame(&self, timeout: Duration) -> Result<crate::wgc::Frame> {
        match self {
            Self::Wgc(capture) => capture.next_frame(timeout),
            Self::Hook(capture) => capture.next_frame(timeout),
        }
    }

    fn needs_shader(&self) -> bool {
        match self {
            Self::Wgc(_) => false,
            // Формат игры становится известен только с первым кадром,
            // а кодировщик создаётся раньше. Шейдер обязателен всегда:
            // для BGRA он просто повторяет кадр, для RGBA переставляет
            // каналы. Заодно он приводит к нужному размеру, если игра
            // сменила разрешение.
            Self::Hook(_) => true,
        }
    }

    /// Копирует последний кадр сеанса в память процесса.
    ///
    /// Для снимка нужен именно последний показанный кадр: на неподвижном
    /// экране новый может не прийти минутами.
    fn read_back(&self, frame: &FrameTexture) -> Result<crate::wgc::Frame> {
        let mut frame = read_texture(self.device(), self.context(), frame.texture())?;
        // Игра могла отдать RGBA8: дальше кадр живёт как BGRA, как и у
        // обычного захвата.
        if let Self::Hook(capture) = self {
            if capture.needs_color_conversion() {
                for pixel in frame.pixels.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
            }
        }
        Ok(frame)
    }
}

/// Копирует текстуру кадра в память процесса.
fn read_texture(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
) -> Result<crate::wgc::Frame> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };

    let (width, height) = texture_size(texture);
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;

    let mut staging = None;
    // SAFETY: описание заполнено, указатель — на живую переменную.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .context("не удалось создать staging-текстуру")?;
    let staging = staging.context("staging-текстура не создалась")?;

    // SAFETY: текстуры созданы на этом устройстве и совпадают по формату.
    unsafe { context.CopyResource(&staging, texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging создана с доступом на чтение, отображение снимается
    // ниже при любом исходе.
    if unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
        anyhow::bail!("не удалось прочитать кадр из видеопамяти");
    }

    let row = (width * 4) as usize;
    let mut pixels = vec![0u8; row * height as usize];
    // SAFETY: mapped.pData указывает на кадр целиком; RowPitch может быть
    // больше строки, поэтому копируем построчно.
    unsafe {
        for y in 0..height as usize {
            let source = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
            std::ptr::copy_nonoverlapping(source, pixels.as_mut_ptr().add(y * row), row);
        }
        context.Unmap(&staging, 0);
    }

    Ok(crate::wgc::Frame {
        width,
        height,
        pixels,
    })
}

/// Открывает захват по описанию источника.
fn open_capture(target: &Target, cursor: bool, fps: u32) -> Result<CaptureSource> {
    match target {
        Target::Desktop => {
            // Весь рабочий стол снимается как первый монитор: Windows
            // не отдаёт виртуальный экран через обычный путь.
            let monitor = crate::monitor::primary()?;
            Capture::monitor_with(&monitor.device_name, cursor).map(CaptureSource::Wgc)
        }
        Target::Monitor(name) => Capture::monitor_with(name, cursor).map(CaptureSource::Wgc),
        Target::Window(title) => {
            let window = crate::monitor::find_window(title)?;
            Capture::open_with(crate::wgc::Source::Window(window), cursor).map(CaptureSource::Wgc)
        }
        Target::Game { pid, title } => {
            // Размер окна нужен, если игра свёрнута и ещё не отдала кадр.
            let fallback = crate::hook::game_size(*pid)
                .or_else(|| {
                    crate::monitor::primary()
                        .ok()
                        .map(|m| (m.width as u32, m.height as u32))
                })
                .unwrap_or((1920, 1080));
            match crate::hook::HookCapture::open(*pid, fps, fallback) {
                Ok(capture) => {
                    tracing::info!(pid, "захват через DLL открыт");
                    Ok(CaptureSource::Hook(capture))
                }
                Err(error) => {
                    // DLL-захват — средство для эксклюзивного полного экрана,
                    // а не единственный путь: без него запись всё равно
                    // должна начаться.
                    tracing::warn!(error = %format!("{error:#}"), pid, "DLL-захват не открылся — обычный захват");
                    if !title.trim().is_empty() {
                        if let Ok(window) = crate::monitor::find_window(title) {
                            if let Ok(capture) =
                                Capture::open_with(crate::wgc::Source::Window(window), cursor)
                            {
                                return Ok(CaptureSource::Wgc(capture));
                            }
                        }
                    }
                    let monitor = crate::monitor::primary()?;
                    Capture::monitor_with(&monitor.device_name, cursor).map(CaptureSource::Wgc)
                }
            }
        }
    }
}

/// Берёт кадр и кодирует его.
fn pump(session: &mut Session, counters: &Arc<Counters>) -> Result<()> {
    // Звук забирается всегда, даже если нового кадра нет: иначе очередь
    // звука росла бы, а в файле появлялись бы дыры. На паузе он только
    // выбрасывается.
    session.drain_audio(!session.paused);

    let Some(capture) = session.capture.as_ref() else {
        return Ok(());
    };

    // Новый кадр берём, если он уже пришёл: ждать его незачем, темп
    // задаётся расписанием, а не видеокартой.
    //
    // Система отдаёт кадры не каждый раз: на неподвижном экране новый
    // кадр приходит раз в пару секунд. Ждать его значит записать двадцать
    // одинаковых кадров подряд — или вовсе остановить запись.
    let timeout = if session.last_frame.is_some() {
        Duration::ZERO
    } else {
        // Первого кадра ещё нет — только его и стоит подождать.
        Duration::from_millis(200)
    };
    let fresh = capture.next_frame_texture(timeout).ok();
    if let Some(frame) = fresh {
        session.last_frame = Some(frame);
    }

    // Первого кадра ещё нет: записывать нечего.
    if session.last_frame.is_none() {
        return Ok(());
    }

    // Пауза: кадры забираются, чтобы захват не застрял на своём пуле, но
    // не кодируются. Метки времени тоже стоят — после продолжения запись
    // идёт встык, без дыры длиной в паузу.
    if session.paused {
        return Ok(());
    }

    let Some(frame) = session.last_frame.as_ref() else {
        return Ok(());
    };

    // Нативный сеанс не умеет менять размер кодировщика на ходу. Проверяем
    // фактический дескриптор кадра до отправки в NVENC, а не после потери
    // кадра. Фиксированный пресет и округление нечётного источника имеют
    // Scaler и могут принять любое новое разрешение.
    validate_source_frame_size(
        frame.size(),
        (session.params.width, session.params.height),
        session.scaler.is_some(),
    )?;

    // Кадр получает настоящее активное время сеанса. Счётчика кадров
    // здесь нет: даже при зависшем захвате картинка не обгоняет звук.
    let timeline_pts = session.timeline.now_100ns();
    let pts = match session.last_encoder_pts {
        Some(last) => timeline_pts.max(
            last.checked_add(1)
                .context("метка входа кодера переполнена")?,
        ),
        None => timeline_pts,
    };
    session.last_encoder_pts = Some(pts);

    // Растягиваем кадр, если выбран такой режим.
    //
    // Если видеокарта не справилась, остаётся запасной путь: кадр
    // забирается в память, цвет правится на процессоре, и кадр
    // возвращается в видеопамять.
    let adjust = session.params.adjust;
    let texture = match session.scaler.as_mut() {
        Some(scaler) => match scaler.apply(capture.device(), capture.context(), frame.texture()) {
            Ok(texture) => Some(texture),
            Err(problem) => {
                tracing::warn!(error = %problem, "шейдер не справился — правим на процессоре");
                None
            }
        },
        None => Some(frame.texture().clone()),
    };

    let Some(encoder) = session.encoder.as_mut() else {
        return Ok(());
    };
    let packets = match texture {
        Some(texture) => encode(encoder, &texture, pts)?,
        None => encode_on_cpu(encoder, capture, frame.texture(), adjust, pts)?,
    };
    if !packets.is_empty() {
        session.ensure_writer()?;
    }

    for packet in packets {
        counters.frames.fetch_add(1, Ordering::Relaxed);

        // В кольцо кладём всегда: «моменты» должны быть готовы в любой
        // момент, даже если обычная запись не идёт.
        session.ring.push(packet.clone());

        if let Some(writer) = session.writer.as_mut() {
            writer.write_sample(&packet.data, packet.keyframe, packet.pts_100ns)?;
        }
    }

    Ok(())
}

/// Запасной путь: правим цвет на процессоре и возвращаем кадр в видеопамять.
///
/// Кодировщик умеет брать кадр только из видеопамяти, поэтому исправленный
/// кадр загружается обратно. Это медленно, но работает всегда — а значит,
/// запись не пропадёт из-за того, что шейдеры не собрались или видеокарта
/// отказалась.
fn encode_on_cpu(
    encoder: &mut NvEncoder,
    capture: &CaptureSource,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    adjust: Adjust,
    pts: u64,
) -> Result<Vec<crate::encoder::Packet>> {
    let frame = capture.next_frame(Duration::from_millis(200))?;
    let mut pixels = frame.pixels;

    adjust_pixels(&mut pixels, adjust);

    // Кадр возвращается в ту же текстуру, из которой он взят: размеры
    // совпадают, если кадр не растягивался.
    upload(capture.context(), texture, &pixels)?;
    encode(encoder, &texture, pts)
}

/// Проверяет, что источник ещё подходит размеру кодировщика.
///
/// С масштабатором источник может менять разрешение: результат всегда имеет
/// фиксированный целевой размер. Без него менять конфигурацию NVENC посреди
/// потока нельзя, поэтому кадр отклоняется до отправки.
fn validate_source_frame_size(
    source: (u32, u32),
    target: (u32, u32),
    can_scale: bool,
) -> Result<()> {
    if !can_scale && source != target {
        anyhow::bail!(
            "размер захвата изменился во время записи: {}x{}, кодировщик ожидает {}x{}; \
             выберите фиксированный размер записи",
            source.0,
            source.1,
            target.0,
            target.1
        );
    }
    Ok(())
}

/// Проверяет, что буфер содержит полный кадр BGRA для текстуры.
fn validate_cpu_frame_size(width: u32, height: u32, pixel_bytes: usize) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .context("размер CPU-кадра слишком велик")?;
    if pixel_bytes != expected {
        anyhow::bail!(
            "неверный размер CPU-кадра: текстура {width}x{height}, ожидалось {expected} байт, получено {pixel_bytes}"
        );
    }
    Ok(())
}

/// Загружает пиксели в текстуру видеокарты.
fn upload(
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pixels: &[u8],
) -> Result<()> {
    use windows::Win32::Graphics::Direct3D11::D3D11_BOX;

    let (width, height) = texture_size(texture);
    validate_cpu_frame_size(width, height, pixels.len())
        .with_context(|| format!("не удалось загрузить CPU-кадр в текстуру {width}x{height}"))?;
    let stride = (width * 4) as u32;

    let region = D3D11_BOX {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
        back: 1,
        front: 0,
    };

    // SAFETY: проверка выше подтверждает размер буфера, данные живут до конца вызова.
    unsafe {
        context.UpdateSubresource(texture, 0, Some(&region), pixels.as_ptr().cast(), stride, 0);
    }

    Ok(())
}

/// Размер текстуры в пикселях.
fn texture_size(texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D) -> (u32, u32) {
    let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
    // SAFETY: указатель — на живую переменную.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}
/// Кодирует кадр из текстуры.
fn encode(
    encoder: &mut NvEncoder,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pts: u64,
) -> Result<Vec<crate::encoder::Packet>> {
    encoder
        .encode_texture(texture, pts)
        .context("кодировщик отказался кодировать кадр")
}

/// Имя файла записи по шаблону.
fn record_file_name(
    params: &EncodeParams,
    folder: Option<&std::path::Path>,
    template: &str,
    game: &str,
) -> PathBuf {
    let dir = match folder {
        Some(path) => path.to_path_buf(),
        None => kv_core::paths::captures_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let _ = std::fs::create_dir_all(&dir);

    let name = render_name(template, params, game, local_time());
    // Одно имя в одну секунду не должно затирать предыдущую запись.
    let mut path = dir.join(format!("{name}.mp4"));
    let mut index = 2;
    while path.exists() {
        path = dir.join(format!("{name} ({index}).mp4"));
        index += 1;
    }
    path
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

/// Подставляет значения в шаблон и приводит имя к виду, допустимому в Windows.
fn render_name(
    template: &str,
    params: &EncodeParams,
    game: &str,
    now: (u16, u16, u16, u16, u16, u16),
) -> String {
    let (year, month, day, hour, minute, second) = now;
    let template = if template.trim().is_empty() {
        kv_core::config::DEFAULT_NAME_TEMPLATE
    } else {
        template
    };

    let mut name = template.to_string();
    for (key, value) in [
        ("{date}", format!("{year:04}-{month:02}-{day:02}")),
        ("{time}", format!("{hour:02}-{minute:02}-{second:02}")),
        ("{width}", params.width.to_string()),
        ("{height}", params.height.to_string()),
        ("{fps}", params.fps.to_string()),
        ("{game}", sanitize_name(game)),
    ] {
        name = name.replace(key, &value);
    }

    let name = sanitize_name(&name);
    if name.is_empty() {
        "Kvant".to_string()
    } else {
        name
    }
}

/// Убирает символы, недопустимые в имени файла Windows.
fn sanitize_name(name: &str) -> String {
    let out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();

    // Windows не допускает точку или пробел в конце имени.
    let mut out = out;
    while out.ends_with(' ') || out.ends_with('.') {
        out.pop();
    }
    out.chars().take(120).collect::<String>().trim().to_string()
}

/// Сохраняет содержимое кольца в отдельный файл.
fn save_moment(session: &Session, seconds: Option<u32>, highlight: bool) -> Outcome {
    let dir = match session.folder.as_deref() {
        Some(path) => path.to_path_buf(),
        None => kv_core::paths::captures_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = moment_path(&dir, now_seconds(), highlight);

    let last = Some(Duration::from_secs(u64::from(moment_duration(
        session.save_seconds,
        seconds,
    ))));
    let label = if highlight { "Highlight" } else { "Момент" };
    match session.ring.save_last(
        &path,
        session.params.width,
        session.params.height,
        session.params.fps,
        last,
    ) {
        Ok(Some(file)) => Outcome {
            message: format!("{label} сохранён: {}", file.display()),
            file: Some(file),
            ok: true,
            frame: None,
        },
        Ok(None) => Outcome::failed("Момент сохранить нечего: кольцо пусто"),
        Err(e) => Outcome::failed(format!("Момент не сохранён: {e:#}")),
    }
}

fn moment_duration(configured: u32, requested: Option<u32>) -> u32 {
    requested.unwrap_or(configured).clamp(1, 3600)
}

fn moment_path(dir: &Path, seconds: u64, highlight: bool) -> PathBuf {
    let label = if highlight { "highlight" } else { "момент" };
    let first = dir.join(format!("Kvant-{label}-{seconds}.mp4"));
    if !first.exists() {
        return first;
    }
    let mut suffix = 1u64;
    loop {
        let candidate = dir.join(format!("Kvant-{label}-{seconds}-{suffix}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
        suffix += 1;
    }
}

/// Текущее время в секундах от начала эпохи.
fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn длительность_momента_ограничивается_разумными_пределами() {
        assert_eq!(moment_duration(30, None), 30);
        assert_eq!(moment_duration(30, Some(0)), 1);
        assert_eq!(moment_duration(30, Some(90)), 90);
        assert_eq!(moment_duration(30, Some(u32::MAX)), 3600);
    }

    #[test]
    fn повторное_сохранение_не_перезаписывает_файл() {
        let dir = tempfile::tempdir().unwrap();
        let first = moment_path(dir.path(), 123, false);
        std::fs::write(&first, b"first").unwrap();
        let second = moment_path(dir.path(), 123, false);
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
    }

    #[test]
    fn запланированный_файл_считается_активным_до_создания_mp4() {
        let planned = PathBuf::from("Kvant planned.mp4");
        let current = PathBuf::from("Kvant current.mp4");
        assert_eq!(
            active_file_path(Some(current.clone()), Some(planned.clone())),
            Some(planned)
        );
        assert_eq!(active_file_path(Some(current.clone()), None), Some(current));
        assert_eq!(active_file_path(None, None), None);
    }

    #[test]
    fn поздний_ответ_не_перепутывается_с_новой_командой() {
        let (sender, outcomes) = bounded(2);
        sender
            .send(RecorderReply {
                id: 1,
                outcome: Outcome::plain("поздний"),
            })
            .unwrap();
        sender
            .send(RecorderReply {
                id: 2,
                outcome: Outcome::plain("текущий"),
            })
            .unwrap();

        let outcome = receive_reply(&outcomes, 2).unwrap();

        assert_eq!(outcome.message, "текущий");
    }

    #[test]
    fn stop_ждёт_quit_даже_если_флаг_уже_установлен() {
        let (commands, inbox) = bounded(1);
        let (outbox, outcomes) = bounded(1);
        let stopped = Arc::new(AtomicBool::new(true));
        let current_file = Arc::new(std::sync::RwLock::new(None));
        let thread = std::thread::spawn(move || {
            run(
                inbox,
                outbox,
                Arc::new(Counters::default()),
                stopped,
                current_file,
                Arc::new(std::sync::RwLock::new(None)),
                Arc::new(audio::AudioMeters::default()),
            )
        });

        std::thread::sleep(Duration::from_millis(30));
        commands
            .send(RecorderCommand {
                id: 1,
                request: Request::Quit,
            })
            .unwrap();
        let outcome = outcomes.recv_timeout(Duration::from_secs(1)).unwrap();
        thread.join().unwrap().unwrap();

        assert!(outcome.outcome.ok);
    }

    #[test]
    fn shutdown_через_arc_завершает_поток() {
        let recorder = Arc::new(Recorder::start());
        let retained = recorder.clone();

        recorder.shutdown().unwrap();

        assert!(retained.stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn stop_не_пропускает_команду_завершения() {
        let (commands, inbox) = bounded(1);
        let (outbox, outcomes) = bounded(1);
        let stopped = Arc::new(AtomicBool::new(true));
        let current_file = Arc::new(std::sync::RwLock::new(None));
        stopped.store(true, Ordering::SeqCst);
        commands
            .send(RecorderCommand {
                id: 1,
                request: Request::Quit,
            })
            .unwrap();

        run(
            inbox,
            outbox,
            Arc::new(Counters::default()),
            stopped,
            current_file,
            Arc::new(std::sync::RwLock::new(None)),
            Arc::new(audio::AudioMeters::default()),
        )
        .unwrap();

        assert!(outcomes.try_recv().unwrap().outcome.ok);
    }

    #[test]
    fn quit_сообщает_об_ошибке_финализации() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unfinished.mp4");
        let headers = [
            0, 0, 0, 6, 0x67, 0x64, 0x00, 0x1e, 0x11, 0x22, 0, 0, 0, 4, 0x68, 0xeb, 0x3c,
            0x80,
        ];
        let writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &headers,
            crate::encoder::Codec::H264,
        )
        .unwrap();
        let current_file = Arc::new(std::sync::RwLock::new(Some(path.clone())));
        let mut session = Some(Session {
            capture: None,
            encoder: None,
            ring: Ring::new(Duration::from_secs(1), 1024 * 1024),
            writer: Some(writer),
            record_path: Some(path),
            folder: None,
            params: EncodeParams::default(),
            moments_only: false,
            paused: false,
            timeline: RecordingTimeline::new(),
            last_encoder_pts: None,
            audio_rebase: Vec::new(),
            save_seconds: 0,
            scaler: None,
            last_frame: None,
            audio: Vec::new(),
            current_file: current_file.clone(),
            pending_file: Arc::new(std::sync::RwLock::new(None)),
        });

        let outcome = handle(
            &mut session,
            Request::Quit,
            &current_file,
            &Arc::new(std::sync::RwLock::new(None)),
            &Arc::new(audio::AudioMeters::default()),
        );

        assert!(!outcome.ok, "{outcome:?}");
        assert!(outcome.message.contains("финализац"), "{outcome:?}");
        assert!(session.is_none());
        assert!(current_file.read().unwrap().is_none());
    }

    #[test]
    fn повторный_старт_не_глотает_ошибку_финализации() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unfinished.mp4");
        let headers = [
            0, 0, 0, 6, 0x67, 0x64, 0x00, 0x1e, 0x11, 0x22, 0, 0, 0, 4, 0x68, 0xeb, 0x3c,
            0x80,
        ];
        let writer = Mp4Writer::create(
            &path,
            640,
            360,
            30,
            &headers,
            crate::encoder::Codec::H264,
        )
        .unwrap();
        let current_file = Arc::new(std::sync::RwLock::new(Some(path.clone())));
        let mut session = Some(Session {
            capture: None,
            encoder: None,
            ring: Ring::new(Duration::from_secs(1), 1024 * 1024),
            writer: Some(writer),
            record_path: Some(path),
            folder: None,
            params: EncodeParams::default(),
            moments_only: false,
            paused: false,
            timeline: RecordingTimeline::new(),
            last_encoder_pts: None,
            audio_rebase: Vec::new(),
            save_seconds: 0,
            scaler: None,
            last_frame: None,
            audio: Vec::new(),
            current_file,
            pending_file: Arc::new(std::sync::RwLock::new(None)),
        });

        let error = shutdown_current_session(&mut session).unwrap_err();

        assert!(format!("{error:#}").contains("финализир"), "{error:#}");
        assert!(session.is_none());
    }

    #[test]
    fn audio_rebase_aligns_first_packet_and_preserves_worker_delta() {
        let mut rebase = AudioRebase::default();

        assert_eq!(rebase.rebase(2_000_000, 7_000_000).unwrap(), 7_000_000);
        assert_eq!(rebase.rebase(2_213_333, 8_000_000).unwrap(), 7_213_333);
    }

    #[test]
    fn audio_rebase_after_resume_realigns_first_packet() {
        let mut rebase = AudioRebase::default();

        assert_eq!(rebase.rebase(1_000_000, 5_000_000).unwrap(), 5_000_000);
        assert_eq!(rebase.rebase(1_200_000, 6_000_000).unwrap(), 5_200_000);

        rebase.reset();

        assert_eq!(rebase.rebase(9_000_000, 8_000_000).unwrap(), 8_000_000);
        assert_eq!(rebase.rebase(9_213_333, 8_500_000).unwrap(), 8_213_333);
    }

    #[test]
    fn timeline_pause_freezes_time_and_resume_advances() {
        let mut timeline = RecordingTimeline::new();
        std::thread::sleep(Duration::from_millis(20));
        timeline.pause();
        let paused = timeline.now_100ns();

        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(timeline.now_100ns(), paused, "пауза замораживает время");

        timeline.resume();
        let resumed = timeline.now_100ns();
        assert!(resumed > paused, "после паузы время идёт вперёд");

        std::thread::sleep(Duration::from_millis(20));
        assert!(
            timeline.now_100ns() > resumed,
            "после продолжения время идёт"
        );
    }

    #[test]
    fn размер_кодера_всегда_чётный() {
        assert_eq!(output_size((101, 103), None, false), (100, 102));
        assert_eq!(output_size((101, 103), Some((101, 103)), false), (100, 102));

        let stretched = output_size((101, 103), None, true);
        assert_eq!(stretched.0 % 2, 0, "ширина после растяжения: {stretched:?}");
        assert_eq!(stretched.1 % 2, 0, "высота после растяжения: {stretched:?}");
    }

    #[test]
    fn нулевой_размер_становится_минимальным() {
        assert_eq!(output_size((0, 0), None, false), (2, 2));
        assert_eq!(output_size((1, 1), None, false), (2, 2));
        assert_eq!(output_size((101, 103), Some((0, 1)), false), (2, 2));
    }

    #[test]
    fn пресет_задаёт_разрешение_записи() {
        assert_eq!(
            output_size((2560, 1440), Some((1920, 1080)), false),
            (1920, 1080),
            "пресет важнее родного размера"
        );
        assert_eq!(
            output_size((1024, 768), Some((1920, 1080)), true),
            (1920, 1080),
            "пресет важнее растягивания"
        );
        assert_eq!(
            output_size((1024, 768), None, true),
            crate::stretch::wide_size((1024, 768)),
            "без пресета работает растягивание"
        );
        assert_eq!(output_size((2560, 1440), None, false), (2560, 1440));
    }

    #[test]
    fn шаблон_имени_подставляет_значения() {
        let params = EncodeParams {
            width: 1920,
            height: 1080,
            fps: 60,
            ..Default::default()
        };
        let now = (2026, 10, 25, 19, 5, 7);

        assert_eq!(
            render_name(
                "Игра {game} {date} {time} {width}x{height} {fps}",
                &params,
                "Dota 2: Reborn",
                now
            ),
            "Игра Dota 2- Reborn 2026-10-25 19-05-07 1920x1080 60"
        );
    }

    #[test]
    fn пустой_шаблон_даёт_имя_по_умолчанию() {
        let params = EncodeParams::default();
        let now = (2026, 10, 25, 19, 5, 7);
        assert_eq!(
            render_name("", &params, "x", now),
            "Kvant 2026-10-25 19-05-07"
        );
    }

    #[test]
    fn имя_чистится_от_запрещённых_символов() {
        assert_eq!(
            sanitize_name("a/b\\c:d*e?f\"g<h>i|j"),
            "a-b-c-d-e-f-g-h-i-j"
        );
        assert_eq!(sanitize_name("имя...  "), "имя");
        assert_eq!(sanitize_name("   "), "");
    }

    #[test]
    fn смена_размера_без_масштабатора_отклоняется() {
        assert!(validate_source_frame_size((1920, 1080), (1920, 1080), false).is_ok());

        let error = validate_source_frame_size((1280, 720), (1920, 1080), false)
            .expect_err("нативный размер не может измениться без пересчёта");
        let message = error.to_string();
        assert!(message.contains("1280x720"), "{message}");
        assert!(message.contains("1920x1080"), "{message}");
        assert!(message.contains("фиксированный"), "{message}");
    }

    #[test]
    fn смена_размера_с_масштабатором_принимается() {
        assert!(validate_source_frame_size((1280, 720), (1920, 1080), true).is_ok());
        assert!(validate_source_frame_size((2560, 1440), (1920, 1080), true).is_ok());
    }

    #[test]
    fn cpu_frame_size_accepts_exact_bytes() {
        // 2 * 2 * 4 = 16
        assert!(validate_cpu_frame_size(2, 2, 16).is_ok());
    }

    #[test]
    fn cpu_frame_size_rejects_one_byte_short() {
        // 2 * 2 * 4 = 16
        let error = validate_cpu_frame_size(2, 2, 15).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("16"), "{message}");
        assert!(message.contains("15"), "{message}");
    }

    #[test]
    fn cpu_frame_size_rejects_smaller_source_for_larger_target() {
        // Цель 4 * 2 * 4 = 32, источник 2 * 2 * 4 = 16.
        let error = validate_cpu_frame_size(4, 2, 16).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("4x2"), "{message}");
        assert!(message.contains("32"), "{message}");
        assert!(message.contains("16"), "{message}");
    }

    #[test]
    fn cpu_frame_size_rejects_extra_bytes_for_smaller_target() {
        // Цель 2 * 2 * 4 = 16, источник содержит 17 байт.
        assert!(validate_cpu_frame_size(2, 2, 17).is_err());
    }
}
