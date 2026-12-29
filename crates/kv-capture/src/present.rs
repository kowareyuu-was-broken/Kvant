//! Настоящий FPS: события Present из ETW.
//!
//! ## Откуда берётся цифра
//!
//! Каждый кадр, который приложение отдаёт на экран, DXGI или D3D9 сообщает
//! системе через ETW — трассировку событий Windows. Здесь открывается
//! сеанс трассировки, включается провайдер DXGI, и события считаются по
//! процессам. Это тот же источник, которым пользуется PresentMon: цифра
//! не зависит от того, как часто мы сами успеваем снимать экран.
//!
//! ## Почему не NVML
//!
//! Драйвер отдаёт счётчик кадров, но он врёт: у него своя частота опроса
//! и свои представления о том, что считать кадром. В оверлее от такой
//! цифры больше вреда, чем пользы.
//!
//! ## Права
//!
//! Сеанс трассировки создаётся обычным пользователем: провайдер DXGI
//! доступен без администратора. Если система отказала, счётчик просто не
//! запускается — оверлей остаётся без FPS, но всё остальное работает.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Result};
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    CONTROLTRACE_HANDLE, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};

/// Провайдер Microsoft-Windows-DXGI: кадры Direct3D 11 и 12.
const DXGI_PROVIDER: GUID = GUID::from_u128(0xca11_c036_0102_4a2d_a6ad_f03c_fed5_d3c9);
/// Провайдер Microsoft-Windows-D3D9: старые игры.
const D3D9_PROVIDER: GUID = GUID::from_u128(0x783a_ca0a_790e_4d7f_8451_aa85_0511_c6b9);

/// Событие «кадр показан» у DXGI.
const DXGI_PRESENT: u16 = 42;
/// Событие «кадр показан» у D3D9.
const D3D9_PRESENT: u16 = 1;

/// Имя сеанса трассировки: постоянное, чтобы после падения программы
/// старый сеанс можно было закрыть, а не копить новые.
const SESSION: &str = "KvantPresent";

/// Счётчики кадров по процессам.
static PRESENTS: OnceLock<Mutex<HashMap<u32, u64>>> = OnceLock::new();

/// Метки времени Present по процессам: нужны для 1% low и графика.
static TIMES: OnceLock<Mutex<HashMap<u32, VecDeque<u64>>>> = OnceLock::new();

/// Сколько последних кадров хранить на процесс.
///
/// 2048 кадров — около 34 секунд при 60 Гц. Этого хватает и для 1% low,
/// и для короткого графика, а память остаётся небольшой.
const MAX_TIMES: usize = 2048;

fn presents() -> &'static Mutex<HashMap<u32, u64>> {
    PRESENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn times() -> &'static Mutex<HashMap<u32, VecDeque<u64>>> {
    TIMES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Считает события кадров. Вызывается системой в её потоке.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    // SAFETY: система передаёт живое событие на время вызова.
    let record = unsafe { &*record };
    let header = &record.EventHeader;
    let id = header.EventDescriptor.Id;
    let provider = header.ProviderId;

    let present = (provider == DXGI_PROVIDER && id == DXGI_PRESENT)
        || (provider == D3D9_PROVIDER && id == D3D9_PRESENT);
    if !present {
        return;
    }

    if let Ok(mut counts) = presents().lock() {
        *counts.entry(header.ProcessId).or_insert(0) += 1;
    }

    // ETW отдаёт метку времени в единицах по 100 нс. Храним её для
    // расчёта Frame time и 1% low: одного счётчика для этого мало.
    if let Ok(mut samples) = times().lock() {
        let queue = samples.entry(header.ProcessId).or_default();
        queue.push_back(header.TimeStamp as u64);
        while queue.len() > MAX_TIMES {
            queue.pop_front();
        }
    }
}

/// Сеанс трассировки, считающий кадры.
///
/// Живёт, пока жив объект: при удалении сеанс закрывается и системные
/// ресурсы освобождаются.
pub struct PresentCounter {
    /// Дескриптор открытой трассы: по нему её можно закрыть.
    trace: PROCESSTRACE_HANDLE,
    /// Дескриптор сеанса: по нему сеанс останавливается.
    session: CONTROLTRACE_HANDLE,
    /// Имя сеанса: нужно и при остановке.
    name: Vec<u16>,
    /// Поток, в котором работает `ProcessTrace`.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PresentCounter {
    /// Запускает счётчик. Ошибка означает, что система не дала трассировку.
    pub fn start() -> Result<Self> {
        let name = wide(SESSION);
        let mut buffer = props(&name);

        // Прошлый запуск мог не закрыть сеанс: тогда его надо погасить,
        // иначе новый не создастся.
        // SAFETY: буфер свой, имя своё.
        unsafe {
            let _ = ControlTraceW(
                CONTROLTRACE_HANDLE::default(),
                PCWSTR(name.as_ptr()),
                buffer.as_mut_ptr().cast(),
                EVENT_TRACE_CONTROL_STOP,
            );
        }

        let mut session = CONTROLTRACE_HANDLE::default();
        // SAFETY: структура заполнена, буфер живёт до конца вызова.
        let status = unsafe {
            StartTraceW(
                &mut session,
                PCWSTR(name.as_ptr()),
                buffer.as_mut_ptr().cast(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("система не дала сеанс трассировки: {status:?}");
        }

        let mut enabled = 0;
        for provider in [&DXGI_PROVIDER, &D3D9_PROVIDER] {
            // SAFETY: сеанс создан, сеанс и провайдер — живые значения.
            let result = unsafe {
                EnableTraceEx2(
                    session,
                    provider,
                    EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                    TRACE_LEVEL_INFORMATION as u8,
                    0,
                    0,
                    0,
                    None,
                )
            };
            if result == ERROR_SUCCESS {
                enabled += 1;
            } else {
                tracing::debug!(provider = %provider_name(provider), status = ?result, "провайдер кадров не включился");
            }
        }
        if enabled == 0 {
            // SAFETY: сеанс создан нами.
            unsafe {
                let _ = ControlTraceW(
                    session,
                    PCWSTR(name.as_ptr()),
                    buffer.as_mut_ptr().cast(),
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
            bail!("ни один провайдер кадров не включился");
        }

        let mut logfile = EVENT_TRACE_LOGFILEW::default();
        logfile.LoggerName = PWSTR(name.as_ptr() as *mut u16);
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(on_event);

        // SAFETY: имя и структура живут до выхода из функции; системный
        // дескриптор закрывается в Drop.
        let trace = unsafe { OpenTraceW(&mut logfile) };
        if trace.Value == u64::MAX {
            // SAFETY: сеанс создан нами.
            unsafe {
                let _ = ControlTraceW(
                    session,
                    PCWSTR(name.as_ptr()),
                    buffer.as_mut_ptr().cast(),
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
            bail!("трасса открылась, но не запустилась");
        }

        let handle = trace;
        let thread = std::thread::Builder::new()
            .name("kv-present".to_string())
            .spawn(move || {
                // SAFETY: дескриптор открыт и жив, пока счётчик не закрыт.
                unsafe {
                    let _ = ProcessTrace(&[handle], None, None);
                }
            })
            .ok();

        Ok(Self {
            trace,
            session,
            name,
            thread,
        })
    }

    /// Сколько кадров процесс показал с момента запуска счётчика.
    pub fn count(&self, pid: u32) -> u64 {
        presents()
            .lock()
            .ok()
            .and_then(|counts| counts.get(&pid).copied())
            .unwrap_or(0)
    }

    /// Средний FPS самых медленных 1% кадров.
    ///
    /// Считается по реальным интервалам Present: берём самые длинные
    /// интервалы, усредняем и переводим в кадры в секунду.
    pub fn one_percent_low(&self, pid: u32) -> Option<f64> {
        let samples = self.recent_times(pid, MAX_TIMES)?;
        one_percent_low_from(&samples)
    }

    /// Последние интервалы кадров в миллисекундах, от старых к новым.
    pub fn recent_intervals(&self, pid: u32, limit: usize) -> Vec<f32> {
        let Some(samples) = self.recent_times(pid, limit.saturating_add(1)) else {
            return Vec::new();
        };
        let mut intervals = intervals_from(&samples);
        if intervals.len() > limit {
            intervals.drain(0..intervals.len() - limit);
        }
        intervals
    }

    fn recent_times(&self, pid: u32, limit: usize) -> Option<Vec<u64>> {
        let samples = times().lock().ok()?;
        let queue = samples.get(&pid)?;
        let start = queue.len().saturating_sub(limit);
        Some(queue.iter().skip(start).copied().collect())
    }

    /// Процессы, которые показывают кадры, от частых к редким.
    pub fn busiest(&self, limit: usize) -> Vec<(u32, u64)> {
        let Ok(counts) = presents().lock() else {
            return Vec::new();
        };
        let mut list: Vec<(u32, u64)> = counts.iter().map(|(pid, count)| (*pid, *count)).collect();
        list.sort_by(|a, b| b.1.cmp(&a.1));
        list.truncate(limit);
        list
    }
}

impl Drop for PresentCounter {
    fn drop(&mut self) {
        // SAFETY: дескрипторы получены при запуске и ещё не закрыты.
        unsafe {
            let _ = CloseTrace(self.trace);
            let mut buffer = props(&self.name);
            let _ = ControlTraceW(
                self.session,
                PCWSTR(self.name.as_ptr()),
                buffer.as_mut_ptr().cast(),
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Интервалы между кадрами в миллисекундах.
fn intervals_from(samples: &[u64]) -> Vec<f32> {
    samples
        .windows(2)
        .filter_map(|pair| {
            let delta = pair[1].checked_sub(pair[0])?;
            let ms = delta as f32 / 10_000.0;
            (ms > 0.0).then_some(ms)
        })
        .collect()
}

/// 1% low по последовательности меток Present.
fn one_percent_low_from(samples: &[u64]) -> Option<f64> {
    let mut intervals = intervals_from(samples);
    if intervals.is_empty() {
        return None;
    }
    intervals.sort_by(|a, b| b.total_cmp(a));
    let take = (intervals.len() / 100).max(1).min(intervals.len());
    let sum: f32 = intervals[..take].iter().sum();
    let average = f64::from(sum) / take as f64;
    (average > 0.0).then_some(1000.0 / average)
}

/// Строка с завершающим нулём.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Буфер под свойства сеанса с именем внутри.
fn props(name: &[u16]) -> Vec<u8> {
    let size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + name.len() * 2 + 256;
    let mut buffer = vec![0u8; size];
    let properties = buffer.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();

    // SAFETY: буфер выделен с запасом под саму структуру и имя.
    unsafe {
        (*properties).Wnode.BufferSize = size as u32;
        (*properties).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // Метка времени — системное время, а не счётчик тактов.
        (*properties).Wnode.ClientContext = 1;
        (*properties).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        (*properties).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr().cast::<u8>(),
            buffer
                .as_mut_ptr()
                .add((*properties).LoggerNameOffset as usize),
            name.len() * 2,
        );
    }
    buffer
}

fn provider_name(provider: &GUID) -> &'static str {
    match *provider {
        DXGI_PROVIDER => "DXGI",
        D3D9_PROVIDER => "D3D9",
        _ => "неизвестный",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn интервалы_и_один_процент_низких_считаются() {
        // 100 кадров по 10 мс — 100 FPS.
        let mut samples = vec![0u64];
        for _ in 0..100 {
            samples.push(samples.last().copied().unwrap() + 100_000);
        }
        let intervals = intervals_from(&samples);
        assert_eq!(intervals.len(), 100);
        assert!((intervals[0] - 10.0).abs() < 0.01);
        let low = one_percent_low_from(&samples).expect("1% low");
        assert!((low - 100.0).abs() < 0.5, "low={low}");
    }

    #[test]
    fn один_медленный_кадр_снижает_один_процент() {
        let mut samples = vec![0u64];
        for _ in 0..100 {
            samples.push(samples.last().copied().unwrap() + 100_000);
        }
        // Один кадр занял 100 мс.
        samples.push(samples.last().copied().unwrap() + 1_000_000);
        let low = one_percent_low_from(&samples).expect("1% low");
        assert!(low < 100.0, "low={low}");
    }
}
