//! Проба захвата звука.
//!
//! Запускается вручную: `cargo run --release --example audio_capture`.
//! Слушает системный звук и микрофон три секунды и печатает, сколько
//! пакетов пришло.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use kv_capture::audio::{AudioMeters, Event, Options, Source, Worker};

fn main() -> anyhow::Result<()> {
    for (track, source) in [(0usize, Source::System), (1usize, Source::Microphone)] {
        println!("=== {} ===", source.title());
        let mut worker = Worker::start(
            track,
            source,
            Options::default(),
            Arc::new(AudioMeters::default()),
        );
        let started = Instant::now();
        let mut packets = 0usize;
        let mut bytes = 0usize;
        let mut ready = false;
        let mut failed = None;

        while started.elapsed() < Duration::from_secs(3) {
            match worker.events.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Ready {
                    rate,
                    channels,
                    asc,
                    bitrate,
                }) => {
                    ready = true;
                    println!(
                        "  дорожка: {rate} Гц, {channels} кан., {bitrate} бит/с, ASC {asc:02x?}"
                    );
                }
                Ok(Event::Packet { data, .. }) => {
                    packets += 1;
                    bytes += data.len();
                }
                Ok(Event::Failed(message)) => {
                    failed = Some(message);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        worker.stop_and_join();
        while let Ok(event) = worker.events.try_recv() {
            if let Event::Packet { data, .. } = event {
                packets += 1;
                bytes += data.len();
            }
        }

        if let Some(message) = failed {
            println!("  не вышло: {message}");
        } else {
            println!(
                "  готово: {ready}, пакетов {packets}, байт {bytes}, за {:.1} с",
                started.elapsed().as_secs_f32()
            );
        }
    }
    Ok(())
}
