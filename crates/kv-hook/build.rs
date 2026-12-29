//! Сборка шейдеров при сборке программы.
//!
//! ## Зачем это так
//!
//! Шейдер можно компилировать и во время работы программы. Но тогда
//! при каждом запуске тратится время на компиляцию, а в системе должен
//! быть компилятор шейдеров. Готовый код шейдера кладётся в программу
//! один раз — и она работает быстрее, и зависимости от настроек машины
//! не остаётся.
//!
//! ## Где искать компилятор
//!
//! `fxc.exe` входит в Windows SDK. Он лежит в папке `bin` рядом с
//! версией SDK. Если компилятора нет, сборка не падает: шейдеры просто
//! останутся пустыми, и программа обойдётся без растягивания и правки
//! цвета — с честным сообщением об этом.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Шейдер, который собираем.
const SHADER: &str = "shaders/hud.hlsl";
/// Шейдер живого цветового фильтра.
const FILTER_SHADER: &str = "shaders/filter.hlsl";

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR задан"));
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("корень крейта задан"));
    let source = manifest.join(SHADER);
    let filter_source = manifest.join(FILTER_SHADER);

    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-changed={}", filter_source.display());
    println!("cargo:rerun-if-changed=build.rs");

    let Some(compiler) = find_compiler() else {
        panic!("не найден fxc.exe (Windows SDK): шейдеры hook-оверлея обязательны для сборки");
    };

    compile(
        &compiler,
        &source,
        "vs_5_0",
        "VSMain",
        &out_dir.join("hud_vertex.bin"),
    );
    compile(
        &compiler,
        &source,
        "ps_5_0",
        "PSMain",
        &out_dir.join("hud_pixel.bin"),
    );
    compile(
        &compiler,
        &filter_source,
        "vs_5_0",
        "VSMain",
        &out_dir.join("filter_vertex.bin"),
    );
    compile(
        &compiler,
        &filter_source,
        "ps_5_0",
        "PSMain",
        &out_dir.join("filter_pixel.bin"),
    );
}

/// Компилирует шейдер в машинный код.
fn compile(compiler: &Path, source: &Path, target: &str, entry: &str, output: &Path) {
    let result = Command::new(compiler)
        .arg("/T")
        .arg(target)
        .arg("/E")
        .arg(entry)
        .arg("/Fo")
        .arg(output)
        .arg(source)
        .output();

    match result {
        Ok(result) if result.status.success() => {
            println!("cargo:warning=шейдер {target} собран");
        }
        Ok(result) => {
            let message = String::from_utf8_lossy(&result.stderr).to_string();
            panic!("шейдер {target} не собрался: {message}");
        }
        Err(e) => {
            panic!("компилятор шейдеров не запустился: {e}");
        }
    }
}

/// Ищет компилятор шейдеров Windows.
fn find_compiler() -> Option<PathBuf> {
    // Сначала переменные окружения: при сборке из Visual Studio они уже
    // заданы.
    let mut roots: Vec<PathBuf> = Vec::new();
    for name in ["WindowsSdkDir", "WindowsSdkVerBinPath", "WindowsSdkBinPath"] {
        if let Ok(value) = std::env::var(name) {
            roots.push(PathBuf::from(value));
        }
    }

    // Затем обычное место установки SDK.
    if let Ok(program_files) = std::env::var("ProgramFiles(x86)") {
        roots.push(
            PathBuf::from(program_files)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }
    if let Ok(program_files) = std::env::var("ProgramFiles") {
        roots.push(
            PathBuf::from(program_files)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }

    for root in roots {
        // В корне лежат версии SDK: берём самую свежую.
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();

        for version in versions.iter().rev() {
            for folder in ["x64", "x86"] {
                let candidate = version.join(folder).join("fxc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}
