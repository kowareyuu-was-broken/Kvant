//! Сервер IPC: принимает соединения от окна настроек и разбирает запросы.
//!
//! Транспорт — локальный сокет: именованный канал на Windows и Unix-сокет на
//! Unix. Никаких портов и правил файрвола.
//!
//! Протокол — JSON, разделённый переводами строк. Окно может держать одно
//! соединение и получать как ответы на свои запросы, так и события агента
//! (прогресс загрузки), без опроса.
//!
//! Клиентская часть живёт в [`kv_core::client`] — её используют и окно, и
//! диагностический режим агента.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use interprocess::local_socket::tokio::prelude::{LocalSocketListener, LocalSocketStream};
use interprocess::local_socket::traits::tokio::Listener as _;
#[cfg(windows)]
use interprocess::local_socket::traits::StreamCommon as _;
use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
#[cfg(windows)]
use interprocess::os::windows::local_socket::ListenerOptionsExt;
#[cfg(windows)]
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use kv_core::client::channel_name;
use kv_core::ipc::{Progress, Request, Response};

use crate::handler;
use crate::state::AppState;

const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Сравнивает канонические пути разрешённых исполняемых файлов без учёта регистра Windows.
fn authorized_peer_path(peer: &Path, allowed: &[PathBuf]) -> bool {
    let peer = peer.as_os_str();
    allowed
        .iter()
        .any(|path| peer.eq_ignore_ascii_case(path.as_os_str()))
}

/// Канонический путь агента и существующих окон настроек рядом с ним.
#[cfg(windows)]
fn peer_allowlist(agent: &Path) -> Result<Vec<PathBuf>> {
    let mut allowed = vec![agent.to_path_buf()];
    for name in ["kv-ui.exe", "Kvant.exe"] {
        let candidate = agent.with_file_name(name);
        if !candidate.is_file() {
            continue;
        }
        let path = std::fs::canonicalize(&candidate).with_context(|| {
            format!(
                "не удалось канонизировать путь {name}: {}",
                candidate.display()
            )
        })?;
        allowed.push(path);
    }
    Ok(allowed)
}

/// Состояние чтения запросов переживает отмену future в `tokio::select!`.
struct RequestReader<R> {
    reader: R,
    partial_line: Vec<u8>,
}

impl<R> RequestReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            partial_line: Vec::new(),
        }
    }
}

impl<R: AsyncBufRead + Unpin> RequestReader<R> {
    /// Читает одну строку JSON, не накапливая больше [`MAX_REQUEST_BYTES`] байт без перевода строки.
    async fn read_line_limited(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let filled = self.reader.fill_buf().await?;
            if filled.is_empty() {
                if self.partial_line.is_empty() {
                    return Ok(None);
                }
                break;
            }

            if let Some(newline) = filled.iter().position(|&byte| byte == b'\n') {
                let content = &filled[..newline];
                if content.len() > MAX_REQUEST_BYTES - self.partial_line.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "IPC-запрос превышает лимит размера",
                    ));
                }
                self.partial_line.extend_from_slice(content);
                self.reader.consume(newline + 1);
                break;
            }

            if filled.len() > MAX_REQUEST_BYTES - self.partial_line.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "IPC-запрос превышает лимит размера",
                ));
            }
            let filled_len = filled.len();
            self.partial_line.extend_from_slice(filled);
            self.reader.consume(filled_len);
        }

        let line = std::mem::take(&mut self.partial_line);
        String::from_utf8(line)
            .map(Some)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }
}

#[cfg(windows)]
fn current_user_security_descriptor() -> Result<SecurityDescriptor> {
    use widestring::{U16CStr, U16CString};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, IsValidSid, TokenUser, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess() возвращает псевдодескриптор с правами TOKEN_QUERY,
    // а token указывает на выделенное вызывающей стороной место для дескриптора.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("не удалось открыть токен текущего процесса")?;

    let descriptor = (|| -> Result<SecurityDescriptor> {
        let mut needed = 0u32;
        // Первый вызов только запрашивает размер; ERROR_INSUFFICIENT_BUFFER ожидаем.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        let needed = usize::try_from(needed).context("некорректный размер TOKEN_USER")?;
        if needed < std::mem::size_of::<TOKEN_USER>() {
            anyhow::bail!("GetTokenInformation не вернул размер TOKEN_USER");
        }

        // Выравнивание usize достаточно для TOKEN_USER; SID находится внутри этого буфера.
        let mut storage = vec![0usize; needed.div_ceil(std::mem::size_of::<usize>())];
        let storage_len = storage
            .len()
            .checked_mul(std::mem::size_of::<usize>())
            .context("слишком большой буфер TOKEN_USER")?;
        let storage_len = u32::try_from(storage_len).context("слишком большой буфер TOKEN_USER")?;
        let mut returned = 0u32;
        // SAFETY: storage выровнен, жив до чтения SID, а storage_len соответствует его размеру.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(storage.as_mut_ptr().cast()),
                storage_len,
                &mut returned,
            )
        }
        .context("не удалось получить SID текущего пользователя")?;
        if (returned as usize) < std::mem::size_of::<TOKEN_USER>()
            || (returned as usize) > storage.len() * std::mem::size_of::<usize>()
        {
            anyhow::bail!("GetTokenInformation вернул некорректный TOKEN_USER");
        }

        // SAFETY: GetTokenInformation заполнила TOKEN_USER в выровненном живом буфере.
        let token_user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
        let sid = token_user.User.Sid;
        // SAFETY: SID указывает внутрь заполненного буфера и проверяется Windows.
        if sid.is_invalid() || !unsafe { IsValidSid(sid) }.as_bool() {
            anyhow::bail!("токен содержит некорректный SID пользователя");
        }

        let mut string_sid = windows::core::PWSTR(std::ptr::null_mut());
        // SAFETY: sid проверен, а string_sid указывает на место для возвращаемого указателя.
        unsafe { ConvertSidToStringSidW(sid, &mut string_sid) }
            .context("не удалось преобразовать SID в строку")?;
        if string_sid.0.is_null() {
            anyhow::bail!("ConvertSidToStringSidW вернул пустой SID");
        }

        // SAFETY: Windows вернула nul-terminated строку, выделенную через LocalAlloc.
        let sid_text = unsafe { U16CStr::from_ptr_str(string_sid.0) }.to_string_lossy();
        // SAFETY: string_sid принадлежит LocalAlloc и больше не используется после освобождения.
        if !unsafe { LocalFree(Some(HLOCAL(string_sid.0.cast()))) }.is_invalid() {
            return Err(std::io::Error::last_os_error())
                .context("не удалось освободить строку SID");
        }

        let sddl = format!("D:P(A;;GRGW;;;{sid_text})");
        let sddl = U16CString::from_str(&sddl)
            .map_err(|error| anyhow::anyhow!("не удалось подготовить SDDL: {error}"))?;
        SecurityDescriptor::deserialize(&sddl).context("не удалось создать защищённый IPC DACL")
    })();

    // SAFETY: token получен выше и должен быть закрыт при любом исходе внутреннего блока.
    unsafe { CloseHandle(token) }.context("не удалось закрыть токен текущего процесса")?;
    descriptor
}

#[cfg(windows)]
fn authorize_peer(stream: &LocalSocketStream) -> Result<()> {
    use std::ffi::OsStr;

    let pid = stream
        .peer_creds()
        .context("не удалось получить credentials IPC-клиента")?
        .pid()
        .context("IPC-клиент не сообщил PID")?;
    let peer_path = crate::process_path(pid).context("не удалось определить путь IPC-клиента")?;
    let peer = std::fs::canonicalize(&peer_path)
        .with_context(|| format!("не удалось канонизировать путь IPC-клиента: {peer_path}"))?;

    let agent = std::env::current_exe().context("не удалось определить путь kv-agent.exe")?;
    let agent = std::fs::canonicalize(&agent).with_context(|| {
        format!(
            "не удалось канонизировать путь kv-agent.exe: {}",
            agent.display()
        )
    })?;
    if !agent
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(OsStr::new("kv-agent.exe")))
    {
        anyhow::bail!("текущий исполняемый файл не является kv-agent.exe");
    }

    let allowlist = peer_allowlist(&agent)?;
    if !authorized_peer_path(&peer, &allowlist) {
        tracing::debug!(pid, peer = %peer.display(), "IPC-клиент отклонён");
        anyhow::bail!("IPC-клиент не является kv-agent.exe или окном Kvant");
    }

    Ok(())
}

/// Занимает IPC-канал.
///
/// Канал занимается до появления значка в трее: если он уже занят, значит
/// агент работает. Второй значок пользователю не нужен, и второй агент не
/// нужен тоже — но если он останется жить, в трее будет два значка.
///
/// Создание слушателя идёт внутри runtime: именованные каналы Windows
/// регистрируются в его обработчике, и вне runtime канал не создаётся.
pub async fn bind() -> Result<LocalSocketListener> {
    let name = channel_name()
        .to_ns_name::<GenericNamespaced>()
        .context("некорректное имя канала")?;
    let mut options = ListenerOptions::new().name(name);
    #[cfg(windows)]
    {
        let descriptor =
            current_user_security_descriptor().context("не удалось подготовить DACL IPC-канала")?;
        options = options.security_descriptor(descriptor);
    }
    let listener = options
        .create_tokio_as::<LocalSocketListener>()
        .context("не удалось занять IPC-канал: агент уже запущен?")?;

    tracing::info!(channel = %channel_name(), "IPC-слушатель запущен");
    Ok(listener)
}

/// Запускает сервер и обрабатывает соединения, пока его не отменят.
pub async fn serve(
    state: Arc<AppState>,
    listener: LocalSocketListener,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let connections = Arc::new(Semaphore::new(32));

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                tracing::info!("IPC-слушатель останавливается");
                return Ok(());
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let Ok(permit) = connections.clone().try_acquire_owned() else {
                            tracing::debug!("IPC-соединение отклонено: достигнут лимит 32");
                            continue;
                        };
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _connection_permit = permit;
                            if let Err(e) = handle_connection(stream, state).await {
                                tracing::debug!(error = %e, "соединение закрыто");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "не удалось принять соединение");
                        // Канал мог остаться занят после падения прошлого
                        // агента: пересоздаём через паузу.
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        }
    }
}

/// Обслуживает одно соединение: читает запросы, пишет ответы и события.
///
/// Пока идёт долгая операция, агент шлёт в соединение события о ходе
/// работы. Без этого окно не знает, сколько скачано, и может только ждать.
async fn handle_connection(stream: LocalSocketStream, state: Arc<AppState>) -> Result<()> {
    #[cfg(windows)]
    authorize_peer(&stream).context("IPC-клиент не авторизован")?;

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = RequestReader::new(BufReader::new(read_half));

    tracing::debug!("клиент подключился");

    // Последнее отправленное событие: повторять одно и то же незачем.
    let mut last_progress: Option<Progress> = None;
    // Состояние большого оверлея: отправляем, только когда оно меняется.
    let mut last_overlay: Option<bool> = None;

    loop {
        tokio::select! {
            // Запрос от клиента.
            line = reader.read_line_limited() => {
                let Some(line) = line? else {
                    break;
                };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<Request>(line) {
                    Ok(request) => handler::dispatch(&state, request).await,
                    Err(e) => Response::Error { message: format!("не удалось разобрать запрос: {e}") },
                };

                // Ответ обязателен даже при ошибке разбора: иначе клиент будет ждать
                // до таймаута вместо того, чтобы показать текст ошибки.
                let mut text = serde_json::to_string(&response)
                    .map_err(|e| anyhow::anyhow!("не удалось сериализовать ответ: {e}"))?;
                text.push('\n');
                write_half.write_all(text.as_bytes()).await?;
                write_half.flush().await?;
            }

            // Событие о ходе операции: ждать запроса нельзя, пока идёт
            // скачивание, — запросов в это время нет.
            _ = tokio::time::sleep(std::time::Duration::from_millis(400)) => {
                // Оверлей живёт в окне приложения: сообщаем ему, когда он
                // должен появиться или исчезнуть.
                let overlay = *state.big_overlay.read();
                if last_overlay != Some(overlay) {
                    last_overlay = Some(overlay);
                    let mut text = serde_json::to_string(&Response::Overlay { visible: overlay })
                        .map_err(|e| anyhow::anyhow!("не удалось сериализовать событие: {e}"))?;
                    text.push('\n');
                    write_half.write_all(text.as_bytes()).await?;
                    write_half.flush().await?;
                }

                let current = state.progress.read().clone();
                if current == last_progress {
                    continue;
                }
                last_progress = current.clone();

                let Some(progress) = current else {
                    continue;
                };

                let mut text = serde_json::to_string(&Response::Progress(Box::new(progress)))
                    .map_err(|e| anyhow::anyhow!("не удалось сериализовать событие: {e}"))?;
                text.push('\n');
                write_half.write_all(text.as_bytes()).await?;
                write_half.flush().await?;
            }
        }
    }

    tracing::debug!("клиент отключился");
    Ok(())
}

/// Удаляет «зависший» сокет, если агент упал, оставив его на диске.
///
/// На Windows именованные каналы живут вместе с процессом-владельцем: после
/// падения агента канал освобождается сам. На Unix оставшийся сокет-файл мешает
/// при следующем запуске — его нужно убрать.
#[cfg(unix)]
pub fn cleanup_stale_socket() {
    use interprocess::local_socket::GenericFilePath;

    let Ok(name) = channel_name().to_fs_name::<GenericFilePath>() else {
        return;
    };
    if std::fs::metadata(&name).is_ok() && !is_running_blocking() {
        std::fs::remove_file(&name).ok();
    }
}

#[cfg(unix)]
fn is_running_blocking() -> bool {
    use interprocess::local_socket::GenericFilePath;

    let Ok(name) = channel_name().to_fs_name::<GenericFilePath>() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(&name).is_ok()
}

#[cfg(windows)]
pub fn cleanup_stale_socket() {}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::task::noop_waker;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{
        duplex, AsyncBufRead, AsyncRead, AsyncWriteExt, BufReader, ErrorKind, ReadBuf,
    };

    #[cfg(windows)]
    #[test]
    fn current_user_security_descriptor_создаётся() {
        assert!(current_user_security_descriptor().is_ok());
    }

    struct ChunkedReader<'a> {
        remaining: &'a [u8],
        chunk_size: usize,
    }

    impl AsyncRead for ChunkedReader<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let available = buf.capacity() - buf.filled().len();
            let count = self.remaining.len().min(available).min(self.chunk_size);
            buf.put_slice(&self.remaining[..count]);
            self.remaining = &self.remaining[count..];
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncBufRead for ChunkedReader<'_> {
        fn poll_fill_buf(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<std::io::Result<&[u8]>> {
            let end = self.remaining.len().min(self.chunk_size);
            Poll::Ready(Ok(&self.remaining[..end]))
        }

        fn consume(mut self: Pin<&mut Self>, amount: usize) {
            self.remaining = &self.remaining[amount..];
        }
    }

    #[cfg(windows)]
    struct IpcTestDir {
        path: PathBuf,
    }

    #[cfg(windows)]
    impl IpcTestDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};

            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "kvant-ipc-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self { path }
        }

        fn agent(&self) -> PathBuf {
            let agent = self.path.join("kv-agent.exe");
            std::fs::write(&agent, b"agent").unwrap();
            std::fs::canonicalize(agent).unwrap()
        }
    }

    #[cfg(windows)]
    impl Drop for IpcTestDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }

    #[test]
    fn authorized_peer_path_accepts_current_agent_and_ui_executables() {
        let agent = Path::new(r"C:\Program Files\KVIDIA\kv-agent.exe");
        let ui = Path::new(r"C:\Program Files\KVIDIA\kv-ui.exe");
        let allowed = vec![agent.to_path_buf(), ui.to_path_buf()];

        assert!(authorized_peer_path(agent, &allowed));
        assert!(authorized_peer_path(ui, &allowed));
    }

    #[test]
    fn authorized_peer_path_compares_canonical_paths_case_insensitively() {
        let agent = Path::new(r"\\?\C:\Program Files\KVIDIA\kv-agent.exe");
        let ui = Path::new(r"\\?\C:\Program Files\KVIDIA\kv-ui.exe");
        let allowed = vec![agent.to_path_buf(), ui.to_path_buf()];

        assert!(authorized_peer_path(
            Path::new(r"\\?\c:\program files\kvidia\KV-AGENT.EXE"),
            &allowed,
        ));
        assert!(authorized_peer_path(
            Path::new(r"\\?\C:\PROGRAM FILES\KVIDIA\KV-UI.EXE"),
            &allowed,
        ));
    }

    #[test]
    fn authorized_peer_path_rejects_same_named_executable_in_another_directory() {
        let agent = Path::new(r"C:\Program Files\KVIDIA\kv-agent.exe");
        let ui = Path::new(r"C:\Program Files\KVIDIA\kv-ui.exe");
        let allowed = vec![agent.to_path_buf(), ui.to_path_buf()];

        assert!(!authorized_peer_path(
            Path::new(r"C:\Users\Public\kv-agent.exe"),
            &allowed,
        ));
        assert!(!authorized_peer_path(
            Path::new(r"C:\Users\Public\kv-ui.exe"),
            &allowed,
        ));
    }

    #[cfg(windows)]
    #[test]
    fn peer_allowlist_allows_agent_without_ui_executable() {
        let dir = IpcTestDir::new();
        let agent = dir.agent();

        let allowlist = peer_allowlist(&agent).unwrap();

        assert_eq!(allowlist, vec![agent.clone()]);
        assert!(authorized_peer_path(&agent, &allowlist));
    }

    #[cfg(windows)]
    #[test]
    fn peer_allowlist_includes_existing_kvant_fallback() {
        let dir = IpcTestDir::new();
        let agent = dir.agent();
        let fallback = dir.path.join("Kvant.exe");
        std::fs::write(&fallback, b"ui").unwrap();
        let fallback = std::fs::canonicalize(fallback).unwrap();

        let allowlist = peer_allowlist(&agent).unwrap();

        assert_eq!(allowlist, vec![agent, fallback]);
    }

    #[cfg(windows)]
    #[test]
    fn peer_allowlist_includes_existing_kv_ui_and_kvant_fallback() {
        let dir = IpcTestDir::new();
        let agent = dir.agent();
        let ui = dir.path.join("kv-ui.exe");
        std::fs::write(&ui, b"ui").unwrap();
        let ui = std::fs::canonicalize(ui).unwrap();
        let fallback = dir.path.join("Kvant.exe");
        std::fs::write(&fallback, b"legacy ui").unwrap();
        let fallback = std::fs::canonicalize(fallback).unwrap();

        let allowlist = peer_allowlist(&agent).unwrap();

        assert_eq!(allowlist, vec![agent, ui, fallback]);
    }

    async fn assert_line_survives_read_cancellation(prefix: &[u8], suffix: &[u8], expected: &str) {
        let (mut writer, input) = duplex(1024);
        let mut reader = RequestReader::new(BufReader::new(input));
        writer.write_all(prefix).await.unwrap();

        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        let mut read = Box::pin(reader.read_line_limited());
        assert!(matches!(read.as_mut().poll(&mut context), Poll::Pending));
        drop(read);

        writer.write_all(suffix).await.unwrap();
        writer.write_all(b"\n").await.unwrap();

        let mut read = Box::pin(reader.read_line_limited());
        let Poll::Ready(result) = read.as_mut().poll(&mut context) else {
            panic!("повторное чтение строки осталось незавершённым");
        };
        assert_eq!(result.unwrap().as_deref(), Some(expected));
    }

    #[tokio::test]
    async fn read_line_limited_resumes_partial_json_after_read_future_is_dropped() {
        let line = r#"{"request":"diagnostics"}"#;
        let split = line.len() / 2;

        assert_line_survives_read_cancellation(
            &line.as_bytes()[..split],
            &line.as_bytes()[split..],
            line,
        )
        .await;
    }

    #[tokio::test]
    async fn read_line_limited_resumes_partial_utf8_after_read_future_is_dropped() {
        let line = r#"{"value":"Привет 😀"}"#;
        let split = line.find('😀').unwrap() + 2;

        assert_line_survives_read_cancellation(
            &line.as_bytes()[..split],
            &line.as_bytes()[split..],
            line,
        )
        .await;
    }

    #[tokio::test]
    async fn read_line_limited_accepts_exact_byte_limit() {
        let mut input = vec![b'a'; MAX_REQUEST_BYTES];
        input.push(b'\n');
        let mut reader = RequestReader::new(ChunkedReader {
            remaining: &input,
            chunk_size: 8192,
        });

        let line = reader.read_line_limited().await.unwrap().unwrap();

        assert_eq!(line.len(), MAX_REQUEST_BYTES);
        assert!(line.bytes().all(|byte| byte == b'a'));
    }

    #[tokio::test]
    async fn read_line_limited_rejects_limit_plus_one_bytes() {
        let mut input = vec![b'a'; MAX_REQUEST_BYTES + 1];
        input.push(b'\n');
        let mut reader = RequestReader::new(ChunkedReader {
            remaining: &input,
            chunk_size: 8192,
        });

        let error = reader.read_line_limited().await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn read_line_limited_handles_multibyte_utf8_split_across_buffers() {
        let mut reader = RequestReader::new(ChunkedReader {
            remaining: "{\"value\":\"Привет 😀\"}\nnext\n".as_bytes(),
            chunk_size: 1,
        });

        assert_eq!(
            reader.read_line_limited().await.unwrap(),
            Some("{\"value\":\"Привет 😀\"}".to_owned()),
        );
        assert_eq!(
            reader.read_line_limited().await.unwrap(),
            Some("next".to_owned())
        );
        assert_eq!(reader.read_line_limited().await.unwrap(), None);
    }
}
