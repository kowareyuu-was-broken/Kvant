//! Проверка чтения параметров цвета NVIDIA. Ничего не меняет.

use kv_nvapi::display::ColorControl;

fn main() -> anyhow::Result<()> {
    let color = ColorControl::open()?;
    for n in 1..=4 {
        let device = format!(r"\.\DISPLAY{n}");
        match color.query(&device) {
            Ok(state) => println!(
                "{device}: bpc={} format={} range={}",
                state.bpc, state.format, state.range
            ),
            Err(error) => println!("{device}: {error:#}"),
        }
    }
    Ok(())
}
