//! Проба счётчика кадров: кто и сколько показывает.
//!
//! Запускается вручную: `cargo run --release --example present_probe`.
//! Пять секунд раз в секунду печатает процессы, которые показали больше
//! всего кадров.

use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    let counter = kv_capture::present::PresentCounter::start()?;
    println!("счётчик запущен");

    let pid = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<u32>().ok());

    let mut previous = 0u64;
    let mut at = Instant::now();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_secs(1));
        let now = Instant::now();
        let elapsed = now.duration_since(at).as_secs_f64();
        at = now;

        if let Some(pid) = pid {
            let count = counter.count(pid);
            let fps = (count.saturating_sub(previous)) as f64 / elapsed;
            previous = count;
            println!("процесс {pid}: {fps:.1} кадров/с");
        } else {
            println!("самые активные: {:?}", counter.busiest(5));
        }
    }
    Ok(())
}
