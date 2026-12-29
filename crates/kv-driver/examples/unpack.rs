//! Распаковка установщика драйвера в каталог.
//!
//! Нужна для проверки на настоящем пакете: тесты ждут распакованный
//! установщик, а в кэше лежит самораспаковывающийся архив.
//!
//! ```powershell
//! cargo run -p kv-driver --example unpack -- "установщик.exe" "каталог"
//! ```

use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(installer) = args.next() else {
        anyhow::bail!("нужно указать путь к установщику и каталог для распаковки");
    };
    let Some(dest) = args.next() else {
        anyhow::bail!("нужно указать путь к установщику и каталог для распаковки");
    };

    let installer = PathBuf::from(installer);
    let dest = PathBuf::from(dest);

    let size = kv_driver::install::extract(&installer, &dest)?;
    println!("распаковано {} МБ в {}", size / 1024 / 1024, dest.display());
    Ok(())
}
