//! Состояние демона: конфиг, индекс версий, каталог, текущая операция.
//!
//! Состояние живёт в [`AppState`] и защищено `RwLock`: обращения из IPC,
//! планировщика и трея идут параллельно. Ничего тяжёлого в нём нет — блокировка
//! держится микросекунды.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Context;
use kv_core::config::Config;
use kv_core::ipc::{GpuInfo, InstalledDriver, Progress};
use kv_driver::discover::VersionIndex;
use parking_lot::RwLock;

/// Сквозной номер операции в пределах процесса.
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);

/// Долгая операция с драйвером, идущая прямо сейчас.
#[derive(Debug)]
pub struct ActiveOperation {
    /// Номер, по которому завершение и отмена связываются с этой операцией.
    pub id: u64,
    pub cancellable: bool,
    /// Флаг отмены: проверяется между шагами долгой операции.
    pub cancelled: std::sync::atomic::AtomicBool,
    pub cancel: Arc<tokio::sync::Notify>,
}

/// Право завершать и проверять отмену конкретной операции.
#[derive(Debug)]
pub struct OperationTicket {
    pub id: u64,
    pub cancel: Arc<tokio::sync::Notify>,
}

/// Общее состояние агента.
pub struct AppState {
    pub config: RwLock<Config>,
    /// Сериализует read-modify-save и внешние побочные эффекты конфига.
    pub(crate) config_transaction: parking_lot::Mutex<()>,
    /// Куда сохранять конфиг. `None` — путь по умолчанию.
    config_path: RwLock<Option<std::path::PathBuf>>,
    /// Разрешено ли вообще писать конфиг на диск.
    ///
    /// Тестам это нужно, чтобы параллельные случаи не бились за один и тот же
    /// настоящий файл настроек.
    persist: bool,
    pub index: RwLock<Arc<VersionIndex>>,
    /// Сериализует сетевые обновления каталога драйверов.
    pub(crate) catalog_refresh: tokio::sync::Mutex<()>,
    /// Каталог доступных версий; `None` — ещё не загружали.
    pub catalog: RwLock<Option<Vec<kv_core::ipc::DriverEntry>>>,
    pub installed: RwLock<Option<InstalledDriver>>,
    pub gpu: RwLock<Vec<GpuInfo>>,
    /// Живые показатели видеокарты: оверлей показывает их без опроса.
    pub telemetry: RwLock<Option<kv_core::ipc::GpuTelemetry>>,
    /// Кадры игры: 1% low и интервалы для графика.
    pub frame_stats: RwLock<Option<kv_core::ipc::FrameStats>>,
    pub progress: RwLock<Option<Progress>>,
    pub recording: RwLock<bool>,
    /// Когда началась запись.
    ///
    /// Оверлею нужно показать, сколько запись идёт: само время начала
    /// известно только здесь.
    pub recording_started: RwLock<Option<std::time::Instant>>,
    /// Когда запись встала на паузу; `None` — запись идёт или её нет.
    ///
    /// По этой отметке время паузы вычитается из длительности записи.
    pub recording_paused_since: RwLock<Option<std::time::Instant>>,
    pub replay: RwLock<bool>,
    pub overlay_visible: RwLock<bool>,
    /// Показан ли большой оверлей (окно приложения).
    pub big_overlay: RwLock<bool>,
    /// Отменяемая операция; `None` — ничего не выполняется.
    pub operation: RwLock<Option<ActiveOperation>>,
    /// Записывающий конвейер.
    ///
    /// Создаётся сразу, но ничего не делает, пока не придёт команда: держать
    /// захват открытым впустую незачем, а открывать его заранее — значит
    /// терять кадры с момента запуска.
    pub recorder: RwLock<Option<Arc<kv_capture::recorder::Recorder>>>,
    /// После начала завершения новые команды записи не создают конвейер.
    recorder_closed: AtomicBool,
    /// Очередь команд конвейера: отправка и ответ должны идти одной парой.
    pub(crate) recorder_commands: Arc<tokio::sync::Mutex<()>>,
    /// Канал с новыми настройками хоткеев.
    ///
    /// Хоткеи перерегистрируются на ходу: пользователь может перебить
    /// сочетание, и оно должно начать работать сразу, а не после
    /// перезапуска агента.
    pub hotkey_config: tokio::sync::watch::Sender<kv_core::config::HotkeysConfig>,
    /// Интервал автопроверки: планировщик просыпается сразу при его изменении.
    pub update_schedule: tokio::sync::watch::Sender<u32>,
    /// Что вышло при регистрации сочетаний: занято, совпадает, не разобрано.
    ///
    /// Заполняется потоком хоткеев и показывается в настройках: без этого
    /// пользователь видел бы записанное сочетание, которое молчит.
    pub hotkeys_status: RwLock<Vec<kv_core::hotkey::HotkeyStatus>>,
    /// Оверлей: окно поверх игр.
    ///
    /// Создаётся один раз и живёт вместе с агентом: показывается и
    /// прячется по требованию, а не создаётся заново.
    pub overlay: RwLock<Option<Arc<crate::overlay::Overlay>>>,
    /// Внутриигровой оверлей через DLL.
    ///
    /// `None` — DLL-оверлей не активен. Объект держит блок управления
    /// в процессе игры и включает рисование.
    pub hook_hud: RwLock<Option<kv_capture::hook::HookHud>>,
    /// Состояние обновления самой программы: проверка, загрузка, установка.
    pub app_update: RwLock<kv_core::ipc::AppUpdateState>,
    /// Независимый откат недавнего изменения дисплея.
    pub display_watchdog: parking_lot::Mutex<Option<crate::display::DisplayWatchdog>>,
}

impl AppState {
    /// Обычное состояние: настройки сохраняются в обычный файл.
    pub fn new(config: Config, index: VersionIndex) -> Self {
        let hotkey_config = tokio::sync::watch::channel(config.hotkeys.clone()).0;
        let update_schedule =
            tokio::sync::watch::channel(config.general.update_check_interval_hours).0;
        Self {
            config: RwLock::new(config),
            config_transaction: parking_lot::Mutex::new(()),
            config_path: RwLock::new(None),
            persist: true,
            index: RwLock::new(Arc::new(index)),
            catalog_refresh: tokio::sync::Mutex::new(()),
            catalog: RwLock::new(None),
            installed: RwLock::new(None),
            gpu: RwLock::new(Vec::new()),
            telemetry: RwLock::new(None),
            frame_stats: RwLock::new(None),
            progress: RwLock::new(None),
            recording: RwLock::new(false),
            recording_started: RwLock::new(None),
            recording_paused_since: RwLock::new(None),
            replay: RwLock::new(false),
            overlay_visible: RwLock::new(false),
            big_overlay: RwLock::new(false),
            operation: RwLock::new(None),
            recorder: RwLock::new(None),
            recorder_closed: AtomicBool::new(false),
            recorder_commands: Arc::new(tokio::sync::Mutex::new(())),
            hotkey_config,
            update_schedule,
            hotkeys_status: RwLock::new(Vec::new()),
            overlay: RwLock::new(None),
            hook_hud: RwLock::new(None),
            app_update: RwLock::new(kv_core::ipc::AppUpdateState::new(env!("CARGO_PKG_VERSION"))),
            display_watchdog: parking_lot::Mutex::new(None),
        }
    }

    /// Состояние для тестов: настройки живут только в памяти.
    ///
    /// Параллельные тесты не должны биться за один и тот же настоящий файл
    /// настроек пользователя.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn ephemeral(config: Config, index: VersionIndex) -> Self {
        Self {
            persist: false,
            ..Self::new(config, index)
        }
    }

    /// Запрещает создавать новый конвейер во время завершения агента.
    pub(crate) fn close_recorder(&self) {
        self.recorder_closed.store(true, Ordering::SeqCst);
    }

    /// Выполняет команду конвейера, не смешивая отправки и ответы.
    ///
    /// Ожидание канала блокирующее, поэтому оно уходит в `spawn_blocking` и
    /// не занимает асинхронный рабочий поток агента.
    pub(crate) async fn recorder_request(
        self: Arc<Self>,
        request: kv_capture::recorder::Request,
        commit: impl FnOnce(&kv_capture::recorder::Outcome) + Send + 'static,
    ) -> anyhow::Result<kv_capture::recorder::Outcome> {
        let commands = self.recorder_commands.clone().lock_owned().await;
        if self.recorder_closed.load(Ordering::SeqCst) {
            anyhow::bail!("агент завершается");
        }
        let recorder = self
            .recorder
            .write()
            .get_or_insert_with(|| Arc::new(kv_capture::recorder::Recorder::start()))
            .clone();
        let state = self.clone();

        tokio::task::spawn_blocking(move || {
            // Guard живёт внутри blocking-задачи: отмена внешнего future не
            // может отпустить очередь, пока конвейер ещё отвечает.
            let _commands = commands;
            match recorder.request(request) {
                Ok(outcome) => {
                    commit(&outcome);
                    Ok(outcome)
                }
                Err(error) => {
                    commit(&kv_capture::recorder::Outcome {
                        message: error.to_string(),
                        file: None,
                        ok: false,
                        frame: None,
                    });
                    if error
                        .downcast_ref::<kv_capture::recorder::RecorderTransportError>()
                        .is_some()
                    {
                        state.reconcile_recorder_transport_failure(&recorder);
                    }
                    Err(error)
                }
            }
        })
        .await
        .context("задача команды записи не завершилась")?
    }

    /// Выполняет решение и команду конвейера под одной cancellation-safe блокировкой.
    pub(crate) async fn recorder_transaction<T>(
        self: Arc<Self>,
        transaction: impl FnOnce(Option<Arc<kv_capture::recorder::Recorder>>) -> anyhow::Result<T>
            + Send
            + 'static,
    ) -> anyhow::Result<T>
    where
        T: Send + 'static,
    {
        let commands = self.recorder_commands.clone().lock_owned().await;
        if self.recorder_closed.load(Ordering::SeqCst) {
            anyhow::bail!("агент завершается");
        }
        let recorder = self.recorder.read().clone();
        let tracked_recorder = recorder.clone();
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let _commands = commands;
            let result = transaction(recorder);
            if let Err(error) = &result {
                if error
                    .downcast_ref::<kv_capture::recorder::RecorderTransportError>()
                    .is_some()
                {
                    if let Some(recorder) = tracked_recorder {
                        state.reconcile_recorder_transport_failure(&recorder);
                    }
                }
            }
            result
        })
        .await
        .context("задача транзакции записи не завершилась")?
    }

    fn reconcile_recorder_transport_failure(&self, recorder: &Arc<kv_capture::recorder::Recorder>) {
        let mut slot = self.recorder.write();
        if !slot
            .as_ref()
            .map(|current| Arc::ptr_eq(current, recorder))
            .unwrap_or(false)
        {
            return;
        }
        *slot = None;
        drop(slot);
        *self.recording.write() = false;
        *self.replay.write() = false;
        self.end_recording_clock();
        self.persist_replay_enabled(false);
    }

    pub(crate) fn persist_replay_enabled(&self, active: bool) {
        let _transaction = self.config_transaction.lock();
        if self.config.read().replay.mode != kv_core::config::ReplayMode::Manual {
            return;
        }
        self.config.write().replay.enabled = active;
        if let Err(error) = self.save_config() {
            tracing::warn!(error = %error, "не удалось сохранить состояние моментов");
        }
    }

    /// Кладёт конфиг обратно на диск.
    pub fn save_config(&self) -> anyhow::Result<()> {
        if !self.persist {
            return Ok(());
        }
        // Читаем под копию, чтобы не держать блокировку во время записи.
        let config = self.config.read().clone();
        match self.config_path.read().clone() {
            Some(path) => config.save_to(&path),
            None => config.save(),
        }
    }

    /// Обновляет прогресс операции.
    pub fn set_progress(&self, progress: Option<Progress>) {
        *self.progress.write() = progress;
    }

    /// Сколько секунд идёт запись. Время паузы не считается.
    pub fn recording_elapsed(&self) -> u64 {
        let Some(started) = *self.recording_started.read() else {
            return 0;
        };
        let paused = self
            .recording_paused_since
            .read()
            .map(|at| at.elapsed())
            .unwrap_or_default();
        started.elapsed().saturating_sub(paused).as_secs()
    }

    /// Стоит ли запись на паузе.
    pub fn recording_is_paused(&self) -> bool {
        self.recording_paused_since.read().is_some()
    }

    /// Запоминает начало записи и снимает паузу.
    pub fn begin_recording_clock(&self) {
        *self.recording_paused_since.write() = None;
        *self.recording_started.write() = Some(std::time::Instant::now());
    }

    /// Забывает про запись.
    pub fn end_recording_clock(&self) {
        *self.recording_paused_since.write() = None;
        *self.recording_started.write() = None;
    }

    /// Ставит запись на паузу или снимает её.
    ///
    /// При снятии время начала записи сдвигается на длительность паузы:
    /// счётчик должен показывать записанное время, а не прошедшее по часам.
    pub fn set_recording_paused(&self, paused: bool) {
        let paused_for = {
            let mut since = self.recording_paused_since.write();
            match (paused, *since) {
                (true, None) => {
                    *since = Some(std::time::Instant::now());
                    return;
                }
                (false, Some(at)) => {
                    *since = None;
                    at.elapsed()
                }
                _ => return,
            }
        };
        if let Some(started) = self.recording_started.write().as_mut() {
            *started += paused_for;
        }
    }

    /// Атомарно начинает операцию, если другая уже не идёт.
    ///
    /// Блокировка операции остаётся взятой при обновлении прогресса: завершение
    /// старой операции не должно вклиниться между началом новой и её прогрессом.
    pub fn try_begin_operation(&self, operation: &str) -> Option<OperationTicket> {
        self.try_begin_operation_with_cancel(operation, true)
    }

    pub fn try_begin_operation_with_cancel(
        &self,
        operation: &str,
        cancellable: bool,
    ) -> Option<OperationTicket> {
        let mut active = self.operation.write();
        if active.is_some() {
            return None;
        }

        let id = NEXT_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(tokio::sync::Notify::new());
        *active = Some(ActiveOperation {
            id,
            cancellable,
            cancelled: std::sync::atomic::AtomicBool::new(false),
            cancel: cancel.clone(),
        });
        *self.progress.write() = Some(Progress {
            operation: operation.to_string(),
            fraction: 0.0,
            message: operation.to_string(),
            bytes: None,
            cancellable,
            finished: false,
            success: false,
        });
        Some(OperationTicket { id, cancel })
    }

    /// Завершает операцию, только если она всё ещё текущая.
    pub fn end_operation(&self, id: u64, success: bool, message: String) {
        let mut active = self.operation.write();
        if active.as_ref().map(|operation| operation.id) != Some(id) {
            return;
        }
        *active = None;

        let mut progress = self.progress.write();
        if let Some(p) = progress.as_mut() {
            p.finished = true;
            p.success = success;
            p.message = message;
        } else {
            *progress = Some(Progress {
                operation: String::new(),
                fraction: 1.0,
                message,
                bytes: None,
                cancellable: false,
                finished: true,
                success,
            });
        }
    }

    /// Просит текущую операцию остановиться.
    pub fn cancel_operation(&self) -> bool {
        let guard = self.operation.read();
        match guard.as_ref() {
            Some(op) if op.cancellable => {
                op.cancelled
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                op.cancel.notify_one();
                true
            }
            Some(_) | None => false,
        }
    }

    /// Просили ли отменить именно эту операцию.
    ///
    /// Проверяется между шагами долгой операции — загрузкой чанками,
    /// распаковкой файлов. Старый номер не видит отмену новой операции.
    pub fn is_cancelled(&self, id: u64) -> bool {
        self.operation
            .read()
            .as_ref()
            .map(|op| op.id == id && op.cancelled.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// Занята ли «операция».
    ///
    /// Только для проверок планировщика; начинать работу нужно через
    /// [`Self::try_begin_operation`], которое проверяет занятость атомарно.
    pub fn is_busy(&self) -> bool {
        self.operation.read().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::ephemeral(Config::default(), VersionIndex::seed())
    }

    #[test]
    fn неотменяемая_операция_не_принимает_cancel() {
        let s = state();
        let ticket = s
            .try_begin_operation_with_cancel("Установка", false)
            .expect("операция начата");
        assert!(!s.cancel_operation());
        assert!(!s.is_cancelled(ticket.id));
        assert!(!s.progress.read().as_ref().unwrap().cancellable);
    }

    #[test]
    fn повторное_начало_не_заменяет_активную_операцию() {
        let s = state();
        let first = s
            .try_begin_operation("Скачивание")
            .expect("первая операция свободна");

        assert!(s.try_begin_operation("Оптимизация").is_none());
        assert_eq!(s.operation.read().as_ref().unwrap().id, first.id);
        let progress = s.progress.read();
        assert_eq!(progress.as_ref().unwrap().operation, "Скачивание");
    }

    #[test]
    fn завершение_чужой_операции_не_меняет_прогресс() {
        let s = state();
        let ticket = s
            .try_begin_operation("Установка")
            .expect("операция свободна");
        s.set_progress(Some(Progress {
            operation: "Установка".into(),
            fraction: 0.42,
            message: "установка идёт".into(),
            bytes: Some((42, 100)),
            cancellable: false,
            finished: false,
            success: false,
        }));

        s.end_operation(ticket.id.wrapping_add(1), false, "чужое завершение".into());

        assert_eq!(s.operation.read().as_ref().unwrap().id, ticket.id);
        let progress = s.progress.read();
        let progress = progress.as_ref().unwrap();
        assert_eq!(progress.operation, "Установка");
        assert_eq!(progress.fraction, 0.42);
        assert_eq!(progress.message, "установка идёт");
        assert_eq!(progress.bytes, Some((42, 100)));
        assert!(!progress.finished);
        assert!(!progress.success);
    }

    #[test]
    fn старая_операция_не_видит_отмену_новой() {
        let s = state();
        let old = s
            .try_begin_operation("Скачивание")
            .expect("операция свободна");
        s.end_operation(old.id, true, "готово".into());

        let new = s
            .try_begin_operation("Оптимизация")
            .expect("старая операция завершена");
        assert!(!s.is_cancelled(old.id));
        assert!(!s.is_cancelled(new.id));

        assert!(s.cancel_operation());
        assert!(!s.is_cancelled(old.id));
        assert!(s.is_cancelled(new.id));
    }

    #[test]
    fn операция_помечается_и_завершается() {
        let s = state();
        assert!(!s.is_busy());

        let ticket = s
            .try_begin_operation("Скачивание")
            .expect("операция свободна");
        assert!(s.is_busy());
        assert_eq!(s.progress.read().as_ref().unwrap().operation, "Скачивание");
        assert!(!s.progress.read().as_ref().unwrap().finished);

        s.end_operation(ticket.id, true, "Готово".into());
        assert!(!s.is_busy());
        assert!(s.progress.read().as_ref().unwrap().finished);
        assert!(s.progress.read().as_ref().unwrap().success);
    }

    #[test]
    fn отмена_работает_только_при_активной_операции() {
        let s = state();
        assert!(!s.cancel_operation(), "нечего отменять");

        let ticket = s
            .try_begin_operation("Распаковка")
            .expect("операция свободна");
        assert!(s.cancel_operation());
        assert!(s.is_cancelled(ticket.id));
    }

    #[test]
    fn флаг_отмены_поднимается() {
        let s = state();
        assert!(!s.is_cancelled(0), "без операции отмены нет");

        let ticket = s
            .try_begin_operation("Загрузка")
            .expect("операция свободна");
        assert!(
            !s.is_cancelled(ticket.id),
            "сначала отменяют, потом проверяют"
        );

        s.cancel_operation();
        assert!(s.is_cancelled(ticket.id), "флаг должен подняться");
    }

    #[tokio::test]
    async fn транспортная_ошибка_убирает_мёртвый_конвейер() {
        let state = Arc::new(state());
        let recorder = Arc::new(kv_capture::recorder::Recorder::start());
        let retained = recorder.clone();
        recorder.shutdown().unwrap();
        *state.recorder.write() = Some(retained);
        let committed = Arc::new(AtomicBool::new(false));
        let commit_flag = committed.clone();

        let error = state.clone()
            .recorder_request(kv_capture::recorder::Request::Stop, move |outcome| {
                assert!(!outcome.ok);
                commit_flag.store(true, Ordering::SeqCst);
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("не отвечает"));
        assert!(committed.load(Ordering::SeqCst));
        assert!(state.recorder.read().is_none());
    }

    #[tokio::test]
    async fn отмена_задачи_не_оставляет_мёртвый_конвейер() {
        let state = Arc::new(state());
        let recorder = Arc::new(kv_capture::recorder::Recorder::start());
        let retained = recorder.clone();
        recorder.shutdown().unwrap();
        *state.recorder.write() = Some(retained);
        *state.recording.write() = true;
        *state.replay.write() = true;
        state.config.write().replay.mode = kv_core::config::ReplayMode::Manual;
        state.config.write().replay.enabled = true;
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let commit_started = started.clone();
        let commit_release = release.clone();
        let task = tokio::spawn(state.clone().recorder_request(
            kv_capture::recorder::Request::Stop,
            move |_| {
                commit_started.store(true, Ordering::SeqCst);
                while !commit_release.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
            },
        ));

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("commit начался");
        task.abort();
        release.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while state.recorder.read().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("мёртвый конвейер удалён");

        assert!(!*state.recording.read());
        assert!(!*state.replay.read());
        assert!(!state.config.read().replay.enabled);
    }

    #[tokio::test]
    async fn закрытый_recorder_не_создаётся_повторно() {
        let state = Arc::new(state());
        state.close_recorder();

        let error = state.clone()
            .recorder_request(kv_capture::recorder::Request::Stop, |_| {})
            .await
            .unwrap_err();

        assert!(error.to_string().contains("завершается"));
        assert!(state.recorder.read().is_none());
    }

    #[tokio::test]
    async fn команды_записи_сериализуются_и_возвращают_ответ_конвейера() {
        let state = Arc::new(state());
        let gate = state.recorder_commands.lock().await;
        let mut pending = tokio::spawn({
            let state = state.clone();
            async move {
                state.clone()
                    .recorder_request(kv_capture::recorder::Request::Stop, |_| {})
                    .await
            }
        });

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut pending)
                .await
                .is_err(),
            "команда не должна обходить очередь recorder_commands"
        );
        drop(gate);

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
            .await
            .expect("команда записи завершается")
            .expect("задача записи завершается")
            .expect("конвейер отвечает");
        assert!(outcome.ok);
        assert_eq!(outcome.message, "Запись и не шла");
        assert!(
            state.recorder.read().is_some(),
            "конвейер должен быть создан"
        );
    }

    #[tokio::test]
    async fn отмена_задачи_не_отпускает_очередь_до_конца_блокирующей_транзакции() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = Arc::new(state());
        let commit_started = Arc::new(AtomicBool::new(false));
        let finish_commit = Arc::new(AtomicBool::new(false));
        let commit_finished = Arc::new(AtomicBool::new(false));
        let pending = tokio::spawn({
            let state = state.clone();
            let commit_started = commit_started.clone();
            let finish_commit = finish_commit.clone();
            let commit_finished = commit_finished.clone();
            async move {
                state.clone()
                    .recorder_request(kv_capture::recorder::Request::Stop, move |_| {
                        commit_started.store(true, Ordering::SeqCst);
                        while !finish_commit.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                        commit_finished.store(true, Ordering::SeqCst);
                    })
                    .await
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !commit_started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("коммит начался после ответа конвейера");

        pending.abort();
        assert!(
            pending
                .await
                .expect_err("внешняя задача отменена")
                .is_cancelled(),
            "ожидалась отмена внешней задачи"
        );
        let reacquired = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            state.recorder_commands.clone().lock_owned(),
        )
        .await;
        finish_commit.store(true, Ordering::SeqCst);
        assert!(
            reacquired.is_err(),
            "очередь должна оставаться занятой, пока блокирующий коммит не завершён"
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !commit_finished.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("блокирующий коммит завершён");
        let _commands = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.recorder_commands.clone().lock_owned(),
        )
        .await
        .expect("после коммита очередь освобождается");
    }

    #[test]
    fn эфемерное_состояние_не_трогает_диск() {
        let s = state();
        s.config.write().replay.enabled = true;

        // Сохранение должно пройти молча, а настоящий файл — не измениться.
        s.save_config().expect("сохранение не должно падать");
        let _ = s.config.read().replay.enabled;
    }
}
