//! Поиск установленных игр.
//!
//! Игры берутся из лаунчеров, а не из ярлыков: у Steam, Epic и GOG есть
//! списки установленного, и в них указано, где лежит игра. Ярлыки
//! разбирать пришлось бы через COM и всё равно неточно — игра может быть
//! запущена без ярлыка.
//!
//! Поиск задуман как подсказка: если игра не нашлась, её профиль создают
//! вручную. Ничего не пишется и не меняется — только чтение.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use kv_core::ipc::GameInfo;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::registry_read;

/// Все игры из поддерживаемых лаунчеров.
pub fn installed() -> Vec<GameInfo> {
    let mut games = Vec::new();
    games.extend(steam_games());
    games.extend(epic_games());
    games.extend(gog_games());

    let mut seen = HashSet::new();
    games.retain(|game| {
        let key = format!("{}\\{}", game.path.to_lowercase(), game.exe.to_lowercase());
        seen.insert(key)
    });
    games.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    games
}

/// Игра из лаунчера: название и каталог установки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameLocation {
    pub title: String,
    pub path: String,
}

/// Установленные игры без поиска исполняемых файлов.
///
/// Наблюдателю за моментами нужен только путь: процесс игры запускается
/// из её каталога. Обход каталогов в [`installed`] занимает секунды, а
/// здесь читаются лишь манифесты лаунчеров — это мгновенно.
pub fn installed_locations() -> Vec<GameLocation> {
    let mut games = Vec::new();
    games.extend(steam_locations());
    games.extend(epic_locations());
    games.extend(gog_locations());

    let mut seen = HashSet::new();
    games.retain(|game| seen.insert(game.path.to_lowercase()));
    games.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    games
}

/// Названия установленных игр без повторов.
pub fn installed_titles() -> Vec<String> {
    let mut seen = HashSet::new();
    installed_locations()
        .into_iter()
        .map(|game| game.title)
        .filter(|title| !title.trim().is_empty())
        .filter(|title| seen.insert(title.to_lowercase()))
        .collect()
}

fn steam_locations() -> Vec<GameLocation> {
    let Some(root) = steam_root() else {
        return Vec::new();
    };

    let mut libraries = vec![root.clone()];
    libraries.extend(library_paths(&root));

    let mut games = Vec::new();
    let mut seen_libraries = HashSet::new();
    for library in libraries {
        if !seen_libraries.insert(library.display().to_string().to_lowercase()) {
            continue;
        }
        let steamapps = library.join("steamapps");
        let Ok(entries) = std::fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("appmanifest_") || !name.ends_with(".acf") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some((title, install_dir)) = parse_acf(&text) else {
                continue;
            };
            if !is_game_title(&title) {
                continue;
            }
            let dir = steamapps.join("common").join(&install_dir);
            if dir.is_dir() {
                games.push(GameLocation {
                    title,
                    path: dir.display().to_string(),
                });
            }
        }
    }
    games
}

fn epic_locations() -> Vec<GameLocation> {
    let Some(program_data) = std::env::var_os("ProgramData") else {
        return Vec::new();
    };
    let path = PathBuf::from(program_data)
        .join("Epic")
        .join("UnrealEngineLauncher")
        .join("LauncherInstalled.dat");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(list) = json
        .get("InstallationList")
        .and_then(|value| value.as_array())
    else {
        return Vec::new();
    };

    let mut games = Vec::new();
    for item in list {
        let Some(location) = item.get("InstallLocation").and_then(|value| value.as_str()) else {
            continue;
        };
        let app_name = item
            .get("AppName")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let lower = app_name.to_lowercase();
        if lower.contains("unrealengine") || lower.contains("epicgameslauncher") {
            continue;
        }
        let dir = PathBuf::from(location);
        if !dir.is_dir() {
            continue;
        }
        let title = if app_name.is_empty() {
            dir.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            app_name.to_string()
        };
        games.push(GameLocation {
            title,
            path: dir.display().to_string(),
        });
    }
    games
}

fn gog_locations() -> Vec<GameLocation> {
    let mut games = Vec::new();
    for path in [
        r"SOFTWARE\WOW6432Node\GOG.com\Games",
        r"SOFTWARE\GOG.com\Games",
    ] {
        for key in registry_read::subkeys(HKEY_LOCAL_MACHINE, path) {
            let subkey = format!("{path}\\{key}");
            let Some(title) = registry_read::read_string(HKEY_LOCAL_MACHINE, &subkey, "gameName")
            else {
                continue;
            };
            let Some(dir) = registry_read::read_string(HKEY_LOCAL_MACHINE, &subkey, "path") else {
                continue;
            };
            let dir = PathBuf::from(dir);
            if dir.is_dir() {
                games.push(GameLocation {
                    title,
                    path: dir.display().to_string(),
                });
            }
        }
    }
    games
}

/// Корень Steam: сначала настройка пользователя, затем машинная.
fn steam_root() -> Option<PathBuf> {
    let path = registry_read::read_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath")
        .or_else(|| {
            registry_read::read_string(
                HKEY_LOCAL_MACHINE,
                r"SOFTWARE\WOW6432Node\Valve\Steam",
                "InstallPath",
            )
        })?;
    let path = PathBuf::from(path.replace('/', "\\"));
    path.is_dir().then_some(path)
}

fn steam_games() -> Vec<GameInfo> {
    let Some(root) = steam_root() else {
        return Vec::new();
    };

    let mut libraries = vec![root.clone()];
    libraries.extend(library_paths(&root));

    let mut games = Vec::new();
    let mut seen_libraries = HashSet::new();
    for library in libraries {
        if !seen_libraries.insert(library.display().to_string().to_lowercase()) {
            continue;
        }
        let steamapps = library.join("steamapps");
        let Ok(entries) = std::fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("appmanifest_") || !name.ends_with(".acf") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some((title, install_dir)) = parse_acf(&text) else {
                continue;
            };
            if !is_game_title(&title) {
                continue;
            }
            let dir = steamapps.join("common").join(&install_dir);
            if !dir.is_dir() {
                continue;
            }
            let Some(executable_path) = find_exe_path(&dir, &title) else {
                continue;
            };
            let Some(exe) = executable_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
            else {
                continue;
            };
            games.push(GameInfo {
                title,
                exe,
                path: dir.display().to_string(),
                executable_path: executable_path.display().to_string(),
                gpu_preference: kv_core::ipc::GpuPreference::Auto,
                source: "Steam".to_string(),
                profile: None,
                profile_known: false,
            });
        }
    }
    games
}

/// Дополнительные библиотеки Steam из `libraryfolders.vdf`.
fn library_paths(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) else {
        return Vec::new();
    };
    parse_library_paths(&text)
        .into_iter()
        .map(|path| PathBuf::from(path.replace('/', "\\")))
        .filter(|path| path.is_dir())
        .collect()
}

/// Разбор `libraryfolders.vdf`: новый формат с `"path"`, старый — с номерами.
fn parse_library_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let quoted = quoted_values(line);
        if quoted.len() < 2 {
            continue;
        }
        let is_new = quoted[0].eq_ignore_ascii_case("path");
        let is_old = quoted[0].chars().all(|c| c.is_ascii_digit());
        if is_new || is_old {
            let path = quoted[1].trim();
            if path.contains(':') {
                paths.push(path.to_string());
            }
        }
    }
    paths
}

/// Пара имя/каталог из `appmanifest_*.acf`.
fn parse_acf(text: &str) -> Option<(String, String)> {
    let mut title = None;
    let mut dir = None;
    for line in text.lines() {
        let quoted = quoted_values(line);
        if quoted.len() < 2 {
            continue;
        }
        if quoted[0].eq_ignore_ascii_case("name") {
            title = Some(quoted[1].clone());
        } else if quoted[0].eq_ignore_ascii_case("installdir") {
            dir = Some(quoted[1].clone());
        }
    }
    Some((title?, dir?))
}

/// Игры Epic из файла лаунчера.
fn epic_games() -> Vec<GameInfo> {
    let Some(program_data) = std::env::var_os("ProgramData") else {
        return Vec::new();
    };
    let path = PathBuf::from(program_data)
        .join("Epic")
        .join("UnrealEngineLauncher")
        .join("LauncherInstalled.dat");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(list) = json.get("InstallationList").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut games = Vec::new();
    for item in list {
        let Some(location) = item.get("InstallLocation").and_then(|v| v.as_str()) else {
            continue;
        };
        let dir = PathBuf::from(location);
        if !dir.is_dir() {
            continue;
        }
        let app_name = item.get("AppName").and_then(|v| v.as_str()).unwrap_or("");
        // Сам лаунчер и движок играми не считаются.
        let lower = app_name.to_lowercase();
        if lower.contains("unrealengine") || lower.contains("epicgameslauncher") {
            continue;
        }
        let title = if app_name.is_empty() {
            dir.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            app_name.to_string()
        };
        if let Some(exe_path) = find_exe_path(&dir, &title) {
            let Some(exe) = exe_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
            else {
                continue;
            };
            games.push(GameInfo {
                title,
                exe,
                path: dir.display().to_string(),
                executable_path: exe_path.display().to_string(),
                gpu_preference: kv_core::ipc::GpuPreference::Auto,
                source: "Epic Games".to_string(),
                profile: None,
                profile_known: false,
            });
        }
    }
    games
}

fn gog_games() -> Vec<GameInfo> {
    let mut games = Vec::new();
    for path in [
        r"SOFTWARE\WOW6432Node\GOG.com\Games",
        r"SOFTWARE\GOG.com\Games",
    ] {
        for key in registry_read::subkeys(HKEY_LOCAL_MACHINE, path) {
            let subkey = format!("{path}\\{key}");
            let Some(title) = registry_read::read_string(HKEY_LOCAL_MACHINE, &subkey, "gameName")
            else {
                continue;
            };
            let Some(dir) = registry_read::read_string(HKEY_LOCAL_MACHINE, &subkey, "path") else {
                continue;
            };
            let dir = PathBuf::from(dir);
            if !dir.is_dir() {
                continue;
            }

            let exe_path = registry_read::read_string(HKEY_LOCAL_MACHINE, &subkey, "exe")
                .and_then(|exe| {
                    let full = dir.join(exe.replace('/', "\\"));
                    full.is_file().then_some(full)
                })
                .or_else(|| find_exe_path(&dir, &title));
            let Some(exe_path) = exe_path else {
                continue;
            };
            let Some(exe) = exe_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
            else {
                continue;
            };
            games.push(GameInfo {
                title,
                exe,
                path: dir.display().to_string(),
                executable_path: exe_path.display().to_string(),
                gpu_preference: kv_core::ipc::GpuPreference::Auto,
                source: "GOG".to_string(),
                profile: None,
                profile_known: false,
            });
        }
    }
    games
}

/// Ищет главный exe в каталоге игры.
///
/// В каталоге лежат деинсталляторы, краш-обработчики и вспомогательные
/// программы; запускать их профилем игры бессмысленно. Поэтому помощники
/// отбрасываются, а совпадение имени с названием игры считается лучшим.
fn find_exe_path(dir: &Path, title: &str) -> Option<PathBuf> {
    let wanted = normalize(title);
    let folder = normalize(
        &dir.file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default(),
    );

    let mut best: Option<(i32, u64, PathBuf)> = None;
    let mut visited = 0usize;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((current, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 20_000 {
                break;
            }
            let path = entry.path();
            if path.is_dir() {
                if depth < 3 && !is_auxiliary_dir(&path) {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                != Some("exe".to_string())
            {
                continue;
            }
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            let lower = name.to_lowercase();
            if is_helper(&lower) {
                continue;
            }

            let stem = path
                .file_stem()
                .map(|stem| normalize(stem.to_string_lossy().as_ref()))
                .unwrap_or_default();
            let size = path.metadata().map(|m| m.len()).unwrap_or(0);
            let mut score = 0;
            if !wanted.is_empty() && stem == wanted {
                score += 100;
            }
            if !folder.is_empty() && (stem.contains(&folder) || folder.contains(&stem)) {
                // Папка часто называется по издателю или лаунчеру: у PUBG так
                // выигрывал ExecPubg.exe. Поэтому совпадение с папкой весит
                // меньше, чем размер настоящего бинарника.
                score += 30;
            }
            if !wanted.is_empty() && (stem.contains(&wanted) || wanted.contains(&stem)) {
                score += 20;
            }
            // Главный файл игры почти всегда лежит в корне, а инструменты —
            // в bin, tools и прочих подкаталогах.
            score += match depth {
                0 => 40,
                1 => 18,
                2 => 8,
                _ => 0,
            };
            // У игровых движков основной бинарник в разы крупнее лаунчеров
            // и утилит, лежащих рядом.
            if size > 200 * 1024 * 1024 {
                score += 60;
            } else if size > 50 * 1024 * 1024 {
                score += 40;
            } else if size > 10 * 1024 * 1024 {
                score += 20;
            } else if size > 2 * 1024 * 1024 {
                score += 10;
            }
            let better = best
                .as_ref()
                .map(|(best_score, best_size, _)| {
                    score > *best_score || (score == *best_score && size > *best_size)
                })
                .unwrap_or(true);
            if better {
                best = Some((score, size, path));
            }
        }
    }
    best.map(|(_, _, path)| path)
}

/// Каталоги, в которых лежат чужие программы и движки, а не игра.
fn is_auxiliary_dir(path: &Path) -> bool {
    const AUXILIARY: &[&str] = &[
        "redist",
        "redistributables",
        "_commonredist",
        "thirdparty",
        "engine",
        "support",
        "installers",
    ];
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    AUXILIARY.iter().any(|dir| name.contains(dir))
}

fn is_helper(name: &str) -> bool {
    const HELPERS: &[&str] = &[
        "unins",
        "uninstall",
        "setup",
        "install",
        "redist",
        "vcredist",
        "dxsetup",
        "dxwebsetup",
        "crash",
        "report",
        "easyanticheat",
        "battleye",
        "steam_api",
        "touchup",
        "cleanup",
        "prereq",
        "helper",
        "browser",
        "plugin",
        "busybox",
        "quickedit",
        "vconsole",
        "studiomdl",
        "hlfaceposer",
        "elementviewer",
        "dmxedit",
        "bspzip",
        "vpk",
    ];
    HELPERS.iter().any(|helper| name.contains(helper))
}

/// В библиотеке Steam лежат не только игры: наборы библиотек и утилиты.
/// Их список не должен выглядеть как список игр.
fn is_game_title(title: &str) -> bool {
    const SKIP: &[&str] = &[
        "redistributable",
        "steamworks",
        "dedicated server",
        " sdk",
        "tool",
        // Утилиты, которые ставятся через Steam, но играми не являются.
        "obs studio",
        "occt",
        "soundpad",
        "wallpaper engine",
    ];
    let lower = title.to_lowercase();
    !SKIP.iter().any(|word| lower.contains(word))
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Значения в кавычках в одной строке VDF.
fn quoted_values(line: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        values.push(after[..end].replace("\\\\", "\\"));
        rest = &after[end + 1..];
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kv-games-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn exe_name(dir: &Path, title: &str) -> Option<String> {
        find_exe_path(dir, title)?
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
    }

    #[test]
    fn библиотеки_steam_разбираются() {
        let text = r#"
"libraryfolders"
{
    "0"
    {
        "path"        "C:\\Program Files (x86)\\Steam"
    }
    "1"
    {
        "path"        "D:\\Games\\Steam"
    }
}
"#;
        assert_eq!(
            parse_library_paths(text),
            vec![
                r"C:\Program Files (x86)\Steam".to_string(),
                r"D:\Games\Steam".to_string()
            ]
        );
    }

    #[test]
    fn манифест_steam_разбирается() {
        let text = r#"
"AppState"
{
    "appid"        "570"
    "name"         "Dota 2"
    "installdir"   "dota 2 beta"
}
"#;
        assert_eq!(
            parse_acf(text),
            Some(("Dota 2".to_string(), "dota 2 beta".to_string()))
        );
    }

    #[test]
    fn главный_exe_предпочитается_помощникам() {
        let dir = temp_dir("exe");
        std::fs::write(dir.join("Uninstall.exe"), b"").unwrap();
        std::fs::write(dir.join("UnityCrashHandler64.exe"), b"").unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/helper.exe"), b"").unwrap();
        std::fs::write(dir.join("MyGame.exe"), b"").unwrap();

        assert_eq!(exe_name(&dir, "My Game").as_deref(), Some("MyGame.exe"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn главный_бинарник_крупнее_лаунчера() {
        let dir = temp_dir("pubg");
        std::fs::create_dir_all(dir.join("TslGame/Binaries/Win64")).unwrap();
        let write = |path: &Path, size: u64| {
            let file = std::fs::File::create(path).unwrap();
            file.set_len(size).unwrap();
        };
        write(&dir.join("TslGame/Binaries/Win64/TslGame.exe"), 240_000_000);
        write(&dir.join("TslGame/Binaries/Win64/ExecPubg.exe"), 8_000_000);

        assert_eq!(
            exe_name(&dir, "PUBG: BATTLEGROUNDS").as_deref(),
            Some("TslGame.exe")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn консоль_движка_не_главный_exe() {
        let dir = temp_dir("cs2");
        std::fs::create_dir_all(dir.join("game/bin/win64")).unwrap();
        let write = |path: &Path, size: u64| {
            let file = std::fs::File::create(path).unwrap();
            file.set_len(size).unwrap();
        };
        write(&dir.join("game/bin/win64/cs2.exe"), 3_000_000);
        write(&dir.join("game/bin/win64/vconsole2.exe"), 6_000_000);

        assert_eq!(
            exe_name(&dir, "Counter-Strike 2").as_deref(),
            Some("cs2.exe")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn игра_без_своего_exe_пропускается() {
        let dir = temp_dir("tmod");
        std::fs::create_dir_all(dir.join("LaunchUtils")).unwrap();
        std::fs::write(dir.join("LaunchUtils/busybox64.exe"), b"").unwrap();
        std::fs::write(dir.join("LaunchUtils/QuickEditDisable.exe"), b"").unwrap();

        assert_eq!(exe_name(&dir, "tModLoader"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn epic_список_читается() {
        let text = r#"{"InstallationList":[
            {"InstallLocation":"D:\\Epic\\Game","AppName":"Game"},
            {"InstallLocation":"D:\\Epic\\UE","AppName":"UnrealEngine"}
        ]}"#;
        let json: serde_json::Value = serde_json::from_str(text).unwrap();
        let list = json["InstallationList"].as_array().unwrap();
        assert_eq!(list[0]["AppName"], "Game");
        assert_eq!(list[0]["InstallLocation"], r"D:\Epic\Game");
    }
}
