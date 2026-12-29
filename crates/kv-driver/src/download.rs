//! Скачивание установщиков драйверов.
//!
//! Пакеты весят 500–900 МБ, поэтому загрузка должна быть устойчивой к обрывам:
//! файл пишется во временное имя, поддерживается докачка через `Range`, а
//! готовый результат переименовывается атомарно. Прерванная загрузка никогда
//! не остаётся «наполовину готовым» установщиком.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

/// Куда и что качать.
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub url: String,
    pub dest: PathBuf,
}

/// Итог загрузки.
#[derive(Debug, Clone, Copy)]
pub struct DownloadStats {
    pub bytes: u64,
    /// `true`, если файл уже был полностью скачан и мы его не перезаписывали.
    pub reused: bool,
}

/// Колбэк прогресса: `(скачано, всего)`.
pub type ProgressFn<'a> = &'a mut dyn FnMut(u64, Option<u64>);

/// Скачивает файл в `dest`.
///
/// Если `dest` уже существует и совпадает с сервером по размеру и ETag,
/// файл переиспользуется без скачивания.
///
/// `cancelled` вызывается между чанками: это единственный способ прервать
/// гигабайтную загрузку, не дожидаясь её конца. Частичный файл остаётся на
/// диске под именем `.part`, и следующий запуск докачает его.
pub async fn download(
    client: &reqwest::Client,
    req: &DownloadRequest,
    progress: ProgressFn<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<DownloadStats> {
    let prepared = prepare(client, req).await?;

    if prepared.reused {
        return Ok(DownloadStats {
            bytes: prepared.total.unwrap_or(0),
            reused: true,
        });
    }

    if cancelled() {
        bail!("загрузка отменена");
    }

    let (mut file, mut written) = open_for_append(&prepared.tmp_path).await?;
    let mut stream = client
        .get(&req.url)
        // Без User-Agent часть CDN отвечает 403: HEAD его отправлял, а GET нет.
        .header("User-Agent", crate::USER_AGENT)
        .header("Range", format!("bytes={}-", written))
        .send()
        .await
        .context("не удалось начать загрузку")?
        .error_for_status()
        .context("сервер отклонил запрос на докачку")?
        .bytes_stream();

    let total = prepared.total;
    let mut last_report = written;
    while let Some(chunk) = stream.next().await {
        // Отмену проверяем до записи чанка: иначе после нажатия «отменить»
        // файл успевает вырасти ещё на сотни мегабайт.
        if cancelled() {
            file.flush().await.ok();
            drop(file);
            bail!("загрузка отменена");
        }

        let chunk = chunk.context("обрыв соединения во время загрузки")?;
        file.write_all(&chunk)
            .await
            .context("ошибка записи в файл")?;
        written += chunk.len() as u64;

        // Не дёргаем колбэк на каждом чанке — UI не успевает перерисоваться.
        if written - last_report >= 4 * 1024 * 1024 {
            progress(written, total);
            last_report = written;
        }
    }

    file.flush().await.context("не удалось сбросить буфер")?;
    drop(file);

    if let Some(expected) = total {
        if written != expected {
            bail!("загрузка прервана: скачано {written} из {expected} байт");
        }
    }

    std::fs::rename(&prepared.tmp_path, &req.dest)
        .with_context(|| format!("не удалось сохранить загрузку в {}", req.dest.display()))?;

    // Отпечаток пишется последним: файл без него будет перекачан, но
    // недокачанный не будет принят за готовый.
    if let Err(e) = write_stamp(&req.dest, written, prepared.etag.as_deref()) {
        tracing::warn!(error = %e, "не удалось сохранить отпечаток загрузки");
    }

    tracing::info!(bytes = written, url = %req.url, "драйвер скачан");
    Ok(DownloadStats {
        bytes: written,
        reused: false,
    })
}

/// Что удалось выяснить о загрузке до её начала.
struct Prepared {
    tmp_path: PathBuf,
    total: Option<u64>,
    etag: Option<String>,
    /// Файл уже скачан целиком.
    reused: bool,
}

/// Проверяет, есть ли смысл качать, и создаёт временный файл.
async fn prepare(client: &reqwest::Client, req: &DownloadRequest) -> Result<Prepared> {
    if let Some(parent) = req.dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("не удалось создать {}", parent.display()))?;
    }

    let tmp_path = temp_sibling(&req.dest);

    let head = client
        .head(&req.url)
        .header("User-Agent", crate::USER_AGENT)
        .send()
        .await
        .context("сервер не ответил на HEAD")?
        .error_for_status()
        .context("установщик недоступен")?;

    let total = head.content_length().filter(|n| *n > 0);
    let etag = head
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Файл на месте и совпадает с сервером — качать не нужно. Отпечаток
    // сверяем, если он есть: у старых загрузок его может не быть.
    if let (Ok(meta), Some(total)) = (tokio::fs::metadata(&req.dest).await, total) {
        if meta.len() == total && stamp_matches(&read_stamp(&req.dest), meta.len(), etag.as_deref())
        {
            return Ok(Prepared {
                tmp_path,
                total: Some(total),
                etag,
                reused: true,
            });
        }
    }

    // Частичный файл того же размера — докачиваем.
    if let (Ok(meta), Some(total)) = (tokio::fs::metadata(&tmp_path).await, total) {
        if meta.len() == total {
            tokio::fs::rename(&tmp_path, &req.dest)
                .await
                .with_context(|| {
                    format!("не удалось сохранить загрузку в {}", req.dest.display())
                })?;
            if let Err(e) = write_stamp(&req.dest, total, etag.as_deref()) {
                tracing::warn!(error = %e, "не удалось сохранить отпечаток загрузки");
            }
            return Ok(Prepared {
                tmp_path,
                total: Some(total),
                etag,
                reused: true,
            });
        }
    }

    if !tmp_path.exists() {
        tokio::fs::File::create(&tmp_path)
            .await
            .with_context(|| format!("не удалось создать {}", tmp_path.display()))?;
    }

    Ok(Prepared {
        tmp_path,
        total,
        etag,
        reused: false,
    })
}

async fn open_for_append(path: &Path) -> Result<(tokio::fs::File, u64)> {
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    let written = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    Ok((file, written))
}

/// Путь для временного файла рядом с целью: `setup.exe` → `setup.exe.part`.
fn temp_sibling(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

/// Отпечаток готового файла: размер и ETag сервера.
///
/// Лежит рядом с установщиком под расширением `.done`. По нему видно, что
/// файл скачан целиком и относится к той же версии на сервере.
struct Stamp {
    size: u64,
    etag: Option<String>,
}

fn read_stamp(dest: &Path) -> Option<Stamp> {
    let text = std::fs::read_to_string(dest.with_extension("done")).ok()?;
    let mut lines = text.lines();
    let size = lines.next()?.trim().parse().ok()?;
    let etag = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(Stamp { size, etag })
}

fn write_stamp(dest: &Path, size: u64, etag: Option<&str>) -> std::io::Result<()> {
    std::fs::write(
        dest.with_extension("done"),
        format!("{size}\n{}", etag.unwrap_or_default()),
    )
}

/// Подходит ли отпечаток к файлу на диске.
///
/// Отсутствие отпечатка не мешает переиспользованию: размер, совпавший с
/// сервером, уже означает, что файл скачан целиком. А вот чужой отпечаток
/// (другой размер или ETag) — повод скачать заново.
fn stamp_matches(stamp: &Option<Stamp>, size: u64, etag: Option<&str>) -> bool {
    let Some(stamp) = stamp else {
        return true;
    };
    if stamp.size != size {
        return false;
    }
    match (stamp.etag.as_deref(), etag) {
        (Some(have), Some(want)) => have == want,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn временное_имя_рядом_с_целью() {
        let tmp = temp_sibling(Path::new(r"C:\cache\581.42.exe"));
        assert_eq!(tmp, PathBuf::from(r"C:\cache\581.42.exe.part"));
    }

    #[test]
    fn временное_имя_для_пути_без_имени() {
        let tmp = temp_sibling(Path::new(r"C:\cache"));
        assert!(tmp.to_string_lossy().ends_with(".part"));
    }

    /// Временный путь в системном каталоге; тесты идут параллельно, поэтому
    /// имя включает и функцию, и номер потока.
    fn scratch(name: &str) -> PathBuf {
        let thread = format!("{:?}", std::thread::current().id());
        std::env::temp_dir().join(format!("kvant-{name}-{}", thread.replace(['(', ')'], "")))
    }

    #[test]
    fn отпечаток_записи_и_чтения() {
        let dest = scratch("stamp-roundtrip.exe");
        write_stamp(&dest, 1234, Some("\"abc\"")).unwrap();

        let stamp = read_stamp(&dest).expect("отпечаток должен читаться");
        assert_eq!(stamp.size, 1234);
        assert_eq!(stamp.etag.as_deref(), Some("\"abc\""));

        let _ = std::fs::remove_file(dest.with_extension("done"));
    }

    #[test]
    fn отпечаток_без_etag_допустим() {
        let dest = scratch("stamp-empty.exe");
        write_stamp(&dest, 99, None).unwrap();

        let stamp = read_stamp(&dest).expect("отпечаток должен читаться");
        assert_eq!(stamp.size, 99);
        assert!(stamp.etag.is_none());

        let _ = std::fs::remove_file(dest.with_extension("done"));
    }

    #[test]
    fn переиспользование_требует_совпадения_размера() {
        let stamp = Stamp {
            size: 10,
            etag: Some("\"v1\"".into()),
        };
        assert!(stamp_matches(&Some(stamp), 10, Some("\"v1\"")));
        assert!(!stamp_matches(
            &Some(Stamp {
                size: 10,
                etag: None
            }),
            11,
            None
        ));
        assert!(!stamp_matches(
            &Some(Stamp {
                size: 10,
                etag: Some("\"v1\"".into())
            }),
            10,
            Some("\"v2\"")
        ));
    }

    #[test]
    fn без_отпечатка_файл_принимается_по_размеру() {
        assert!(stamp_matches(&None, 555, Some("\"v1\"")));
    }
}
