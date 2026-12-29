//! Разбор и модификация `setup.cfg` — манифеста установщика NVIDIA
//! (фреймворк NVI2).
//!
//! Формат — XML вида:
//!
//! ```xml
//! <setup title="${{ProductTitle}}" version="581.42" installerMin="2.1002.158.1139">
//!   <install>
//!     <sub-package name="NvTelemetry">
//!       <properties>
//!         <bool name="IsNvAppComponent" value="true"/>
//!       </properties>
//!     </sub-package>
//!   </install>
//! </setup>
//! ```
//!
//! ## Почему не пересобираем XML целиком
//!
//! В файле есть узлы, о которых мы не знаем: локализованные строки почти на
//! тридцать языков, описания UI-форм, шрифты. Полная десериализация в
//! структуры и обратная сериализация потеряют их или испортят разметку.
//! Поэтому модификация идёт **точечной правкой исходного текста**: вырезаем
//! нужные блоки `<sub-package …>`, оставляя остальной файл байт в байт.
//! Так результат выглядит ровно так же, как если бы NVIDIA вырезала эти
//! компоненты сама.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Один компонент пакета (элемент `<sub-package>`).
#[derive(Debug, Clone, Serialize)]
pub struct Component {
    /// Имя из атрибута `name`.
    pub name: String,
    /// Помечен ли как принадлежащий NVIDIA App.
    ///
    /// NVIDIA сама расставляет `<bool name="IsNvAppComponent" value="true"/>`,
    /// поэтому список не нужно держать вручную: он остаётся верным и для
    /// будущих версий драйверов.
    pub is_nv_app: bool,
    /// Атрибут `disposition`, например `demand`.
    pub disposition: Option<String>,
    /// Атрибут `hidden`, например `true` или `UI`.
    pub hidden: Option<String>,
    /// Компоненты, которые этот требует (`type="requires"`).
    pub requires: Vec<String>,
}

/// Разобранный `setup.cfg`.
#[derive(Debug, Clone, Serialize)]
pub struct SetupConfig {
    /// Версия драйвера из атрибута `version`.
    pub version: String,
    /// Минимальная версия установщика (`installerMin`).
    pub installer_min: String,
    /// Все компоненты пакета.
    pub components: Vec<Component>,
}

impl SetupConfig {
    /// Разбирает `setup.cfg`.
    pub fn parse(xml: &str) -> Result<Self> {
        let setup_attrs = find_element_attrs(xml, "setup")
            .context("в setup.cfg нет корневого элемента <setup>")?;
        let attrs = parse_attributes(setup_attrs);

        let version = attrs.get("version").cloned().unwrap_or_default();
        if version.is_empty() {
            bail!("в setup.cfg отсутствует атрибут version");
        }

        let mut components = Vec::new();
        for block in find_elements(xml, "sub-package") {
            let Some(raw) = find_element_attrs(block, "sub-package") else {
                continue;
            };
            let a = parse_attributes(raw);
            let Some(name) = a.get("name").cloned() else {
                continue;
            };

            let requires = find_elements(block, "package")
                .into_iter()
                .filter_map(|p| {
                    let pa = parse_attributes(find_element_attrs(p, "package")?);
                    if pa.get("type").map(String::as_str) == Some("requires") {
                        pa.get("package").cloned()
                    } else {
                        None
                    }
                })
                .collect();

            let is_nv_app = find_elements(block, "bool").into_iter().any(|b| {
                let ba = parse_attributes(find_element_attrs(b, "bool").unwrap_or(""));
                ba.get("name").map(String::as_str) == Some("IsNvAppComponent")
                    && ba.get("value").map(String::as_str) == Some("true")
            });

            components.push(Component {
                name,
                is_nv_app,
                disposition: a.get("disposition").cloned(),
                hidden: a.get("hidden").cloned(),
                requires,
            });
        }

        if components.is_empty() {
            bail!("в setup.cfg не найдено ни одного <sub-package> — структура изменилась?");
        }

        Ok(Self {
            version,
            installer_min: attrs.get("installerMin").cloned().unwrap_or_default(),
            components,
        })
    }

    /// Компоненты, помеченные NVIDIA как часть NVIDIA App.
    pub fn nv_app_components(&self) -> Vec<&Component> {
        self.components.iter().filter(|c| c.is_nv_app).collect()
    }

    /// Компонент по имени.
    pub fn component(&self, name: &str) -> Option<&Component> {
        self.components.iter().find(|c| c.name == name)
    }

    /// Корректность профиля: нельзя удалять то, что требуется остальному,
    /// и нельзя удалять само ядро драйвера.
    pub fn validate_removal(&self, remove: &HashSet<String>) -> Vec<String> {
        let mut problems = Vec::new();

        for name in remove {
            let Some(component) = self.component(name) else {
                problems.push(format!("компонент {name} не найден в пакете"));
                continue;
            };
            let _ = component;

            if is_core(name) {
                problems.push(format!("{name} — системный компонент, его нельзя удалить"));
                continue;
            }

            // Кто-то из оставляемых компонентов требует удаляемый.
            for other in &self.components {
                if !remove.contains(&other.name) && other.requires.iter().any(|r| r == name) {
                    problems.push(format!("{} требует {}", other.name, name));
                }
            }
        }

        problems
    }

    /// Каталоги пакета, соответствующие удаляемым компонентам.
    ///
    /// Имена папок не всегда совпадают с именем компонента
    /// (`Display.NvApp.NvCPL` → `NvCpl`), поэтому используется таблица
    /// соответствий.
    pub fn directories_to_remove(&self, remove: &HashSet<String>) -> Vec<String> {
        let mut groups: HashMap<&str, Vec<&str>> = HashMap::new();
        for component in &self.components {
            if let Some(directory) = component_directory(&component.name) {
                groups.entry(directory).or_default().push(&component.name);
            }
        }
        let mut dirs: Vec<String> = groups
            .into_iter()
            .filter(|(_, components)| components.iter().all(|name| remove.contains(*name)))
            .map(|(directory, _)| directory.to_string())
            .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }
}

/// Соответствие между именем компонента в `setup.cfg` и папкой в архиве.
///
/// Имена не совпадают дословно (`Display.NvApp.NvCPL` → `NvCpl`,
/// `VirtualAudio.Driver` → `NvVAD`), поэтому таблица явная. Наблюдалось в
/// пакетах ветки 5xx.
pub fn component_directory(component: &str) -> Option<&'static str> {
    Some(match component {
        // Ядро.
        "Display.Driver" => "Display.Driver",
        "Display.NVWMI" => "Display.Driver\\NVWMI",
        "Display.PhysX" => "PhysX",
        "Display.NView" => "Display.Nview",
        "HDAudio.Driver" => "HDAudio",
        "MSVCRuntime2017" | "MSVCRuntime2019" => "MSVCRT",

        // NVIDIA App.
        // `Display.NvApp` — само приложение, крупнейший блок в пакете.
        // NVIDIA не помечает его флагом `IsNvAppComponent`, поэтому пресет
        // добавляет его явно.
        "Display.NvApp" => "NvApp",
        "Display.NvApp.MessageBus" => "NvApp.MessageBus",
        "Display.NvApp.NvBackend" => "NvBackend",
        "Display.NvApp.NvCPL" => "NvCpl",
        "NvContainer" | "NvContainer.LocalSystem" | "NvContainer.Session" | "NvContainer.User" => {
            "NvContainer"
        }
        // Отдельного каталога нет: NvPluginWatchdog лежит внутри NvContainer.
        "NvPlugin.Watchdog" => "NvContainer",
        "NvDLISR" => "NvDLISR",
        "VirtualAudio.Driver" => "NvVAD",
        "ShadowPlay" => "ShadowPlay",
        "FrameViewSdk" => "FrameViewSDK",
        "NvTelemetry" => "NvTelemetry",
        "Ansel" => "Ansel",

        _ => return None,
    })
}

/// Компоненты, без которых драйвер работать не будет.
fn is_core(name: &str) -> bool {
    matches!(
        name,
        "Display.Driver"
            | "Display.NVWMI"
            | "HDAudio.Driver"
            | "MSVCRuntime2017"
            | "MSVCRuntime2019"
    )
}

/// Результат правки `setup.cfg`.
#[derive(Debug, Clone, Default)]
pub struct Modification {
    /// Удалённые компоненты.
    pub removed: Vec<String>,
    /// Компоненты, которые остались нетронутыми, потому что их нельзя убрать.
    pub kept: Vec<String>,
}

/// Убирает из `setup.cfg` перечисленные компоненты.
///
/// Возвращает новый текст файла; исходный не меняется.
pub fn remove_components(xml: &str, remove: &HashSet<String>) -> Result<(String, Modification)> {
    let config = SetupConfig::parse(xml)?;

    let mut modif = Modification::default();
    let mut to_remove: HashSet<String> = HashSet::new();

    for name in remove {
        if config.component(name).is_some() && !is_core(name) {
            to_remove.insert(name.to_string());
        } else {
            modif.kept.push(name.to_string());
        }
    }

    // Сортируем, чтобы результат правки был воспроизводимым: порядок
    // обхода HashSet меняется от запуска к запуску.
    let mut ordered: Vec<&String> = to_remove.iter().collect();
    ordered.sort();

    let mut out = xml.to_string();
    for name in ordered {
        let removed = remove_element(&mut out, "sub-package", Some(("name", name.as_str())));
        if removed {
            modif.removed.push(name.to_string());
        }

        // Чистим висячие ссылки вида <package type="after" package="NvTelemetry"/>.
        // Иначе установщик будет искать несуществующий пакет.
        for ty in ["after", "requires", "installs", "uninstalls"] {
            let needle = format!("<package type=\"{ty}\" package=\"{name}\"/>");
            out = out.replace(&needle, "");
        }
    }

    Ok((out, modif))
}

/// Убирает из `setup.cfg` файл согласия на телеметрию установщика.
///
/// Файл согласия — это `NvApp\FunctionalConsent_*.txt`: пока он есть в
/// манифесте, установщик показывает окно с запросом и отправляет сам факт
/// согласия. Без него окна не будет.
///
/// Возвращает новый текст файла и признак того, что строка была вырезана.
pub fn remove_installer_consent(xml: &str) -> Result<(String, bool)> {
    let mut out = xml.to_string();
    let removed = remove_file_entry(&mut out, "FunctionalConsentFile");
    Ok((out, removed))
}

/// Вырезает из манифеста строку `<file name="${{...FunctionalConsentFile}}"/>`.
///
/// Имя в манифесте задаётся шаблоном, поэтому искомое место ищется по
/// куску имени, а не по точному совпадению.
fn remove_file_entry(xml: &mut String, marker: &str) -> bool {
    let mut removed = false;
    let mut search_from = 0usize;

    while let Some(rel) = xml[search_from..].find('<') {
        let start = search_from + rel;
        let Some(attrs_end) = xml[start..].find('>').map(|p| start + p) else {
            break;
        };

        let head = &xml[start..=attrs_end];
        let is_file = head.starts_with("<file ");
        let has_marker = head.contains(marker);

        if is_file && has_marker {
            // Убираем элемент целиком. `attrs_end` указывает на `>`, поэтому
            // самозакрытие проверяем по тексту до него.
            let mut end = attrs_end + 1;
            if !xml[start..attrs_end].trim_end().ends_with('/') {
                if let Some(close) = xml[end..].find("</file>") {
                    end += close + "</file>".len();
                } else {
                    // Нет закрывающего тега — не оставляем висячий payload.
                    search_from = attrs_end + 1;
                    continue;
                }
            }
            xml.replace_range(start..end, "");
            removed = true;
            search_from = start;
            continue;
        }

        search_from = attrs_end + 1;
    }

    removed
}

/// Удаляет из XML одиночный элемент вместе с содержимым.
///
/// Возвращает `true`, если элемент был найден и вырезан.
fn remove_element(xml: &mut String, tag: &str, id: Option<(&str, &str)>) -> bool {
    let mut search_from = 0usize;

    while let Some(rel) = xml[search_from..].find('<') {
        let start = search_from + rel;
        let Some(attrs_end) = xml[start..].find('>').map(|p| start + p) else {
            break;
        };

        let head = &xml[start..=attrs_end];
        let Some(name) = head
            .strip_prefix('<')
            .and_then(|h| h.split_whitespace().next())
        else {
            search_from = start + 1;
            continue;
        };
        if name != tag {
            search_from = start + 1;
            continue;
        }

        if let Some((key, want)) = id {
            // `head` начинается с имени тега — отбрасываем его, прежде чем
            // разбирать атрибуты.
            let attrs_part = match head[1..].find(char::is_whitespace) {
                Some(p) => &head[1 + p..],
                None => continue,
            };
            let attrs = parse_attributes(attrs_part);
            if attrs.get(key).map(String::as_str) != Some(want) {
                search_from = start + 1;
                continue;
            }
        }

        // Самозакрывающийся тег: `attrs_end` указывает на `>`, поэтому
        // проверяем символ `/` перед ним.
        if xml[start..attrs_end].trim_end().ends_with('/') {
            xml.replace_range(start..attrs_end + 1, "");
            return true;
        }

        let close = format!("</{tag}>");
        let Some(close_at) = xml[attrs_end + 1..].find(&close).map(|p| attrs_end + 1 + p) else {
            break;
        };
        let end = close_at + close.len();
        xml.replace_range(start..end, "");
        return true;
    }

    false
}

/// Возвращает **полные** элементы с данным именем, вместе с их тегами.
///
/// Возвращать элемент целиком нужно, чтобы вызывающий код мог прочитать
/// атрибуты открывающего тега: содержимое без `<sub-package …>` не содержит
/// имени компонента. Самозакрывающиеся элементы возвращаются как есть.
fn find_elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = xml[pos..].find(&open) {
        let start = pos + rel;
        let Some(attrs_end) = xml[start..].find('>').map(|p| start + p) else {
            break;
        };

        // Самозакрывающийся элемент: возвращаем его целиком.
        if xml[..attrs_end].ends_with('/') {
            out.push(&xml[start..attrs_end + 1]);
            pos = attrs_end + 1;
            continue;
        }

        // Идём от открывающего тега к парному закрывающему, считая вложенные
        // элементы с тем же именем. Сравниваем позиции первых вхождений
        // открывающего и закрывающего тегов, чтобы не выйти за границу
        // текущего элемента.
        let mut cursor = attrs_end + 1;
        let mut depth = 1usize;

        loop {
            let next_close = xml[cursor..].find(&close).map(|p| cursor + p);
            let Some(close_at) = next_close else { break };

            let nested_open = xml[cursor..].find(&open).map(|p| cursor + p);
            match nested_open {
                // Открывающих тегов больше нет — дальше только закрывающие.
                None => {
                    depth -= 1;
                    if depth == 0 {
                        out.push(&xml[start..close_at + close.len()]);
                        break;
                    }
                    cursor = close_at + close.len();
                }
                Some(open_at) if open_at < close_at => {
                    depth += 1;
                    cursor = open_at + open.len();
                }
                Some(_) => {
                    depth -= 1;
                    if depth == 0 {
                        out.push(&xml[start..close_at + close.len()]);
                        break;
                    }
                    cursor = close_at + close.len();
                }
            }
        }

        pos = cursor.max(attrs_end + 1);
    }

    out
}

/// Возвращает строку атрибутов открывающего тега `<tag …` без имени тега.
fn find_element_attrs<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let start = xml.find(&open)?;
    let head = &xml[start..start + open.len()];
    // Чтобы `<setupXyz` не подошёл под `<setup`.
    if !head[open.len()..]
        .chars()
        .next()
        .map(char::is_whitespace)
        .unwrap_or(true)
    {
        return None;
    }
    let end = xml[start..].find('>')? + start;
    Some(&xml[start + open.len()..end])
}

/// Разбирает `name="value"` из строки атрибутов.
fn parse_attributes(raw: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] as char).is_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !(bytes[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = raw[key_start..i].to_string();

        i += 1; // пропускаем '='
        while i < bytes.len() && (bytes[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let quote = bytes[i];
        let (value, next) = if quote == b'"' || quote == b'\'' {
            let v_start = i + 1;
            match raw[v_start..].find(quote as char) {
                Some(p) => (&raw[v_start..v_start + p], v_start + p + 1),
                None => break,
            }
        } else {
            let v_start = i;
            while i < bytes.len() && !(bytes[i] as char).is_whitespace() {
                i += 1;
            }
            (&raw[v_start..i], i)
        };

        out.insert(key, decode_entities(value));
        i = next;
    }

    out
}

/// Раскодирует `&amp;` и `&lt;` — в атрибутах они встречаются.
fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Отпечаток файла — для отладки и проверки целостности.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<setup title="${{ProductTitle}}" version="581.42" installerMin="2.1002.158.1139">
	<install>
		<sub-package name="Display.Driver">
			<dependencies>
				<package type="after" package="NvTelemetry"/>
			</dependencies>
		</sub-package>
		<sub-package name="NvTelemetry" disposition="demand" hidden="true">
			<properties>
				<bool name="IsNvAppComponent" value="true"/>
			</properties>
		</sub-package>
		<sub-package name="ShadowPlay">
			<properties>
				<bool name="IsNvAppComponent" value="true"/>
			</properties>
		</sub-package>
		<sub-package name="Display.PhysX">
			<constraints>
				<property name="Display.Driver!Feature.Physx" level="silent"/>
			</constraints>
		</sub-package>
	</install>
	<manifest>
		<file name="setup.exe" core="true"/>
	</manifest>
</setup>"#;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn версия_и_компоненты_читаются() {
        let cfg = SetupConfig::parse(SAMPLE).unwrap();
        assert_eq!(cfg.version, "581.42");
        assert_eq!(cfg.components.len(), 4);

        let tel = cfg.component("NvTelemetry").unwrap();
        assert!(tel.is_nv_app);
        assert_eq!(tel.disposition.as_deref(), Some("demand"));
        assert_eq!(tel.hidden.as_deref(), Some("true"));

        assert!(!cfg.component("Display.Driver").unwrap().is_nv_app);
    }

    #[test]
    fn список_компонентов_nvidia_app_находится_автоматически() {
        let cfg = SetupConfig::parse(SAMPLE).unwrap();
        let mut names: Vec<_> = cfg
            .nv_app_components()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["NvTelemetry", "ShadowPlay"]);
    }

    /// Согласие на телеметрию вырезается из манифеста.
    ///
    /// Проверяется на виде настоящего пакета: строка в манифесте задана
    /// шаблоном, и по названию файла её не найти.
    #[test]
    fn согласие_на_телеметрию_вырезается() {
        let xml = r#"<setup><install><file name="setup.exe" core="true"/><file name="${{FunctionalConsentFile}}"/><file name="EULA.txt"/></install></setup>"#;

        let (out, removed) = remove_installer_consent(xml).expect("разбор манифеста");
        assert!(removed, "строка согласия должна вырезаться");
        assert!(
            !out.contains("FunctionalConsentFile"),
            "в манифесте осталось согласие"
        );
        assert!(out.contains("setup.exe"), "остальное должно остаться");
        assert!(out.contains("EULA.txt"), "остальное должно остаться");
    }

    #[test]
    fn без_согласия_ничего_не_меняется() {
        let xml = r#"<setup><install><file name="setup.exe" core="true"/></install></setup>"#;

        let (out, removed) = remove_installer_consent(xml).expect("разбор манифеста");
        assert!(!removed, "вырезать нечего");
        assert_eq!(out, xml, "манифест не должен измениться");
    }

    #[test]
    fn удаление_вырезает_блок_и_висячие_ссылки() {
        let remove = set(&["NvTelemetry"]);
        let (out, modif) = remove_components(SAMPLE, &remove).unwrap();

        assert!(
            !out.contains("<sub-package name=\"NvTelemetry\""),
            "блок удалён"
        );
        assert!(
            !out.contains("package=\"NvTelemetry\""),
            "ссылка из dependencies убрана"
        );
        assert!(
            out.contains("<sub-package name=\"Display.Driver\""),
            "остальное цело"
        );
        assert!(out.contains("<file name=\"setup.exe\""), "манифест цел");
        assert_eq!(modif.removed, vec!["NvTelemetry".to_string()]);

        // Результат должен оставаться валидным для повторного разбора.
        let reparsed = SetupConfig::parse(&out).unwrap();
        assert_eq!(reparsed.components.len(), 3);
        assert!(reparsed.component("NvTelemetry").is_none());
    }

    #[test]
    fn ядро_удалить_нельзя() {
        let remove = set(&["Display.Driver"]);
        let (out, modif) = remove_components(SAMPLE, &remove).unwrap();
        assert!(out.contains("<sub-package name=\"Display.Driver\""));
        assert!(modif.removed.is_empty());
        assert_eq!(modif.kept, vec!["Display.Driver".to_string()]);
    }

    #[test]
    fn несуществующий_компонент_не_ломает_разбор() {
        let cfg = SetupConfig::parse(SAMPLE).unwrap();
        let problems = cfg.validate_removal(&set(&["НетТакого"]));
        assert_eq!(problems, vec!["компонент НетТакого не найден в пакете"]);
    }

    #[test]
    fn каталоги_сопоставляются_с_именами_компонентов() {
        assert_eq!(component_directory("Display.NvApp.NvCPL"), Some("NvCpl"));
        assert_eq!(component_directory("VirtualAudio.Driver"), Some("NvVAD"));
        assert_eq!(component_directory("FrameViewSdk"), Some("FrameViewSDK"));
        assert_eq!(
            component_directory("Display.Driver"),
            Some("Display.Driver")
        );
        assert_eq!(component_directory("Непонятно"), None);
    }

    const SHARED_SAMPLE: &str = r#"<setup version="581.42"><install>
        <sub-package name="NvContainer"/>
        <sub-package name="NvContainer.LocalSystem"/>
        <sub-package name="NvContainer.Session"/>
        <sub-package name="NvContainer.User"/>
        <sub-package name="NvPlugin.Watchdog"/>
        <sub-package name="NvTelemetry"/>
    </install></setup>"#;

    #[test]
    fn каталоги_для_удаления_дедуплицируются() {
        let cfg = SetupConfig::parse(SHARED_SAMPLE).unwrap();
        // Все компоненты, делящие NvContainer, удалены вместе.
        let dirs = cfg.directories_to_remove(&set(&[
            "NvContainer",
            "NvContainer.LocalSystem",
            "NvContainer.Session",
            "NvContainer.User",
            "NvPlugin.Watchdog",
            "NvTelemetry",
        ]));
        assert_eq!(
            dirs,
            vec!["NvContainer".to_string(), "NvTelemetry".to_string()]
        );
    }

    #[test]
    fn одиночное_удаление_сохраняет_общий_каталог() {
        let cfg = SetupConfig::parse(SHARED_SAMPLE).unwrap();
        let dirs = cfg.directories_to_remove(&set(&["NvPlugin.Watchdog"]));
        assert!(
            dirs.is_empty(),
            "NvContainer ещё нужен остальным компонентам"
        );
    }

    #[test]
    fn атрибуты_разбираются_с_экранированием() {
        let a =
            parse_attributes(r#" title="NVIDIA &amp; Co" version='581.42' installerMin="2.1" "#);
        assert_eq!(a["title"], "NVIDIA & Co");
        assert_eq!(a["version"], "581.42");
        assert_eq!(a["installerMin"], "2.1");
    }

    #[test]
    fn битый_setup_cfg_даёт_понятную_ошибку() {
        let err = SetupConfig::parse("<html><body>не тот файл</body></html>").unwrap_err();
        assert!(err.to_string().contains("корневого элемента"));

        let err = SetupConfig::parse("<setup version=\"1.0\"><install/></setup>").unwrap_err();
        assert!(err.to_string().contains("ни одного <sub-package>"));
    }

    #[test]
    fn самозакрывающийся_компонент_удаляется_без_захвата_следующего() {
        let mut xml = concat!(
            "<setup><install>",
            "<sub-package name=\"A\"/>",
            "<sub-package name=\"B\"><properties/></sub-package>",
            "</install></setup>"
        )
        .to_string();
        assert!(remove_element(&mut xml, "sub-package", Some(("name", "A"))));
        assert!(!xml.contains("name=\"A\""));
        assert!(xml.contains("<sub-package name=\"B\"><properties/></sub-package>"));
        assert_eq!(
            xml,
            "<setup><install><sub-package name=\"B\"><properties/></sub-package></install></setup>"
        );
    }

    #[test]
    fn парный_file_удаляется_целиком() {
        let mut xml = concat!(
            "<setup><files>",
            "<file name=\"consent\"><payload>data</payload></file>",
            "<file name=\"keep\"/>",
            "</files></setup>"
        )
        .to_string();
        assert!(remove_file_entry(&mut xml, "consent"));
        assert_eq!(xml, "<setup><files><file name=\"keep\"/></files></setup>");
    }

    #[test]
    fn самозакрывающийся_file_удаляется_целиком() {
        let mut xml = "<setup><file name=\"consent\"/><file name=\"keep\"/></setup>".to_string();
        assert!(remove_file_entry(&mut xml, "consent"));
        assert_eq!(xml, "<setup><file name=\"keep\"/></setup>");
    }

    #[test]
    fn отпечаток_стабилен() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
