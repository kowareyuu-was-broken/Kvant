//! Клиент IPC — отправка запросов фоновому агенту.
//!
//! Живёт в `kv-core`, потому что запросы отправляют два процесса: окно
//! настроек и сам агент в диагностическом режиме (`kv-agent client`).
//! Серверная часть остаётся в `kv-agent`.

use std::time::Duration;

use anyhow::{Context, Result};
use interprocess::local_socket::tokio::prelude::LocalSocketStream;
use interprocess::local_socket::{ConnectOptions, GenericNamespaced, ToNsName};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::ipc::{Request, Response};

/// Имя канала. У каждого пользователя своё, чтобы два сеанса не мешали друг другу.
pub fn channel_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    format!("kv-agent-{user}")
}

/// Открывает соединение с агентом.
pub async fn connect() -> Result<LocalSocketStream> {
    let name = channel_name()
        .to_ns_name::<GenericNamespaced>()
        .context("некорректное имя канала")?;
    ConnectOptions::new()
        .name(name)
        .connect_tokio_as::<LocalSocketStream>()
        .await
        .context("не удалось подключиться к агенту: он запущен?")
}

/// Отправляет запрос и ждёт ответа.
pub async fn send(request: &Request) -> Result<Response> {
    send_with_timeout(request, Duration::from_secs(300)).await
}

/// То же, но с ограничением по времени.
///
/// Обычные запросы отвечают мгновенно, но скачивание драйвера идёт минутами:
/// окно держит соединение открытым и слушает события, а короткие команды
/// ограничиваем, чтобы висящий агент не подвешивал интерфейс.
pub async fn send_with_timeout(request: &Request, timeout: Duration) -> Result<Response> {
    let stream = connect().await?;

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut text = serde_json::to_string(request).context("не удалось подготовить запрос")?;
    text.push('\n');
    write_half
        .write_all(text.as_bytes())
        .await
        .context("не удалось отправить запрос")?;
    write_half.flush().await?;
    // Своя половина закрыта — иначе чтения ответа не будет.
    drop(write_half);

    let read = async {
        let mut lines = BufReader::new(read_half).lines();
        let line = lines
            .next_line()
            .await?
            .context("агент закрыл соединение без ответа")?;
        serde_json::from_str(&line).context("не удалось разобрать ответ агента")
    };

    match tokio::time::timeout(timeout, read).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!("агент не ответил за {} с", timeout.as_secs()),
    }
}

/// Подписывается на события агента.
///
/// Соединение остаётся открытым: агент шлёт в него события о ходе
/// долгих операций — сколько скачано, что установлено.
///
/// Возвращённый канал закрывается, когда агент пропадает: по этому и
/// понимают, что связь оборвалась.
pub async fn watch() -> Result<tokio::sync::mpsc::Receiver<Response>> {
    let stream = connect().await?;
    let (sender, receiver) = tokio::sync::mpsc::channel(32);

    tokio::spawn(async move {
        let (read_half, write_half) = tokio::io::split(stream);
        // Половина для записи живёт до конца подписки: если её отпустить,
        // агент увидит конец соединения и перестанет слать события.
        let _write_half = write_half;

        let mut lines = BufReader::new(read_half).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(response) = serde_json::from_str::<Response>(line) else {
                continue;
            };
            if sender.send(response).await.is_err() {
                break;
            }
        }
    });

    Ok(receiver)
}

/// Проверяет, отвечает ли агент.
pub async fn is_running() -> bool {
    connect().await.is_ok()
}

/// Проверяет доступность агента с ограничением по времени.
///
/// `connect` ждёт до системного таймаута канала — для проверки «жив ли агент»
/// это слишком долго, поэтому ограничиваем ожидание.
pub async fn is_running_fast() -> bool {
    matches!(
        tokio::time::timeout(Duration::from_millis(500), connect()).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn имя_канала_уникально_для_пользователя() {
        let name = channel_name();
        assert!(name.starts_with("kv-agent-"));
        assert!(name.contains(&std::env::var("USERNAME").unwrap_or_else(|_| "user".into())));
    }

    #[tokio::test]
    async fn без_агента_ошибка_внятная() {
        if is_running_fast().await {
            return;
        }
        let err = send(&Request::GetState).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("агент"), "получено: {text}");
    }
}
