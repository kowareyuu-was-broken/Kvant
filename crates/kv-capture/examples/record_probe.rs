//! Проба записи: экран плюс системный звук.
//!
//! Запускается вручную: `cargo run --release --example record_probe`.
//! Пишет короткий файл и «момент», чтобы проверить весь путь целиком:
//! захват, NVENC, AAC, MP4 и кольцо.

use std::time::Duration;

use kv_capture::encoder::EncodeParams;
use kv_capture::recorder::{Recorder, Request, Target};

fn params() -> EncodeParams {
    EncodeParams {
        fps: 30,
        bitrate_kbps: 8_000,
        keyframe_seconds: 2,
        audio_system: true,
        audio_microphone: false,
        ..EncodeParams::default()
    }
}

fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("kv-record-probe");
    let _ = std::fs::create_dir_all(&dir);
    println!("папка: {}", dir.display());

    let tone = std::env::temp_dir().join("kv-tone.wav");
    let mut player = if tone.exists() {
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(New-Object Media.SoundPlayer '{}').PlaySync()",
                    tone.display()
                ),
            ])
            .spawn()
            .ok()
    } else {
        None
    };

    let recorder = Recorder::start();

    let outcome = recorder.request(Request::Record {
        target: Target::Desktop,
        params: params(),
        folder: Some(dir.clone()),
        template: String::new(),
    })?;
    println!("запись: {}", outcome.message);
    std::thread::sleep(Duration::from_secs(4));
    let outcome = recorder.request(Request::Stop)?;
    println!("стоп: {}", outcome.message);
    if let Some(file) = &outcome.file {
        report("запись", file)?;
    }

    let outcome = recorder.request(Request::Moments {
        target: Target::Desktop,
        params: params(),
        folder: Some(dir.clone()),
        buffer_seconds: 30,
        save_seconds: 2,
        memory_mb: 256,
        memory_only: true,
    })?;
    println!("моменты: {}", outcome.message);
    std::thread::sleep(Duration::from_secs(4));
    let outcome = recorder.request(Request::SaveMoment {
        seconds: None,
        highlight: false,
    })?;
    println!("момент: {}", outcome.message);
    if let Some(file) = &outcome.file {
        report("момент", file)?;
    }
    let _ = recorder.request(Request::Stop)?;
    if let Some(mut player) = player.take() {
        let _ = player.kill();
        let _ = player.wait();
    }

    Ok(())
}

/// Печатает размер файла и сколько в нём кадров и звуковых пакетов.
///
/// Разбор настоящий, по боксам: поиск подстроки «soun» ничего не говорит
/// о том, попали ли в дорожку пакеты.
fn report(title: &str, path: &std::path::Path) -> anyhow::Result<()> {
    let data = std::fs::read(path)?;
    let mut handlers = Vec::new();
    let mut counts = Vec::new();
    walk(&data, &mut |kind, body| match kind {
        b"hdlr" if body.len() >= 12 => {
            handlers.push(match &body[8..12] {
                b"vide" => "видео",
                b"soun" => "звук",
                _ => "прочее",
            });
        }
        b"stsz" if body.len() >= 12 => {
            counts.push(u32::from_be_bytes(body[8..12].try_into().unwrap()));
        }
        _ => {}
    });
    let tracks: Vec<String> = handlers
        .iter()
        .zip(counts.iter())
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect();
    println!(
        "{title}: {} байт, дорожки: {}",
        data.len(),
        tracks.join(", ")
    );
    println!("  {}", path.display());
    Ok(())
}

/// Обходит боксы MP4 и заглядывает в контейнеры.
fn walk(data: &[u8], visit: &mut dyn FnMut(&[u8; 4], &[u8])) {
    let mut pos = 0;
    while pos + 8 <= data.len() {
        let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        if size < 8 || pos + size > data.len() {
            break;
        }
        let body = &data[pos + 8..pos + size];
        visit(&kind, body);
        if matches!(&kind, b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl") {
            walk(body, visit);
        }
        pos += size;
    }
}
