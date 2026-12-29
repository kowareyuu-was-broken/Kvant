//! Разбор и построение URL установщиков драйверов NVIDIA.
//!
//! Имена файлов на CDN NVIDIA устроены регулярно:
//!
//! ```text
//! https://us.download.nvidia.com/Windows/<версия>/
//!     <версия>-desktop-win10-win11-64bit-international-dch-whql.exe
//! ```
//!
//! Благодаря этому можно проверить существование любой версии обычным
//! HEAD-запросом, не обращаясь к каталогу NVIDIA. Этим пользуется
//! [`probe`] — он «прощупывает» версии, которых ещё нет в локальном кэше.

use std::fmt;

/// Архитектура установщика.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Desktop,
    Notebook,
}

impl Target {
    pub const ALL: [Target; 2] = [Target::Desktop, Target::Notebook];

    fn slug(self) -> &'static str {
        match self {
            Target::Desktop => "desktop",
            Target::Notebook => "notebook",
        }
    }
}

/// Языковой пакет установщика.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// Международный (English).
    International,
}

impl Language {
    fn slug(self) -> &'static str {
        match self {
            Language::International => "international",
        }
    }
}

/// Сборка одного установщика: версия + архитектура + язык + канал.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Installer {
    pub version: DriverVersion,
    pub target: Target,
    pub language: Language,
}

impl Installer {
    pub const fn new(version: DriverVersion, target: Target) -> Self {
        Self {
            version,
            target,
            language: Language::International,
        }
    }

    /// Имя файла без пути.
    pub fn file_name(&self) -> String {
        format!(
            "{version}-{target}-win10-win11-64bit-{language}-dch-whql.exe",
            version = self.version,
            target = self.target.slug(),
            language = self.language.slug(),
        )
    }

    /// Полный URL на зеркале NVIDIA.
    pub fn url(&self) -> String {
        format!(
            "https://us.download.nvidia.com/Windows/{version}/{name}",
            version = self.version,
            name = self.file_name(),
        )
    }
}

/// Версия драйвера вида `566.36`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DriverVersion {
    major: u16,
    minor: u16,
}

impl DriverVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Разбирает строку вида `"566.36"`. Терпим к пробелам и префиксам вроде
    /// `"nv_disp_"`, которые встречаются в именах файлов и в реестре.
    pub fn parse(raw: &str) -> Option<Self> {
        let cleaned: String = raw
            .trim()
            .rsplit(|c: char| !c.is_ascii_digit() && c != '.')
            .next()?
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();

        let mut parts = cleaned.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor })
    }

    pub const fn major(self) -> u16 {
        self.major
    }

    pub const fn minor(self) -> u16 {
        self.minor
    }

    /// Числовое значение для сравнения: `56636`.
    pub const fn as_u32(self) -> u32 {
        (self.major as u32) * 1000 + (self.minor as u32)
    }

    /// Перебирает версии в диапазоне, по убыванию. Используется для
    /// обнаружения новых релизов, которых ещё нет в кэше.
    pub fn descending_range(latest: Self, count: u16) -> impl Iterator<Item = DriverVersion> {
        let end = latest.as_u32();
        (0..count as u32).filter_map(move |i| {
            let raw = end.checked_sub(i)?;
            Some(Self {
                major: (raw / 1000) as u16,
                minor: (raw % 1000) as u16,
            })
        })
    }
}

impl fmt::Display for DriverVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl std::str::FromStr for DriverVersion {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        DriverVersion::parse(s).ok_or_else(|| format!("не похоже на версию драйвера: {s:?}"))
    }
}

impl serde::Serialize for DriverVersion {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for DriverVersion {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        DriverVersion::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("плохая версия: {raw}")))
    }
}

/// Ответ HEAD-запроса по конкретному установщику.
#[derive(Debug, Clone, Copy)]
pub struct ProbeResult {
    pub installer: Installer,
    /// `false`, если сервер ответил 404.
    pub exists: bool,
    pub size_bytes: Option<u64>,
}

/// Проверяет, существует ли установщик, и какого он размера.
///
/// Один HEAD-запрос ≈ 20 мс, поэтому несколько версий можно проверять
/// параллельно. 404 от CDN означает «версии нет».
pub async fn probe(client: &reqwest::Client, installer: Installer) -> anyhow::Result<ProbeResult> {
    let url = installer.url();
    let resp = client.head(&url).send().await?;
    let exists = probe_status(resp.status())?;

    let size_bytes = if exists {
        resp.content_length().filter(|n| *n > 0)
    } else {
        None
    };

    Ok(ProbeResult {
        installer,
        exists,
        size_bytes,
    })
}

fn probe_status(status: reqwest::StatusCode) -> anyhow::Result<bool> {
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !status.is_success() {
        anyhow::bail!("CDN NVIDIA ответил {status}");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn версия_разбирается() {
        assert_eq!(
            DriverVersion::parse("566.36"),
            Some(DriverVersion::new(566, 36))
        );
        assert_eq!(
            DriverVersion::parse("  580.88 "),
            Some(DriverVersion::new(580, 88))
        );
        assert_eq!(
            DriverVersion::parse("nv_disp_igdl_581.42"),
            Some(DriverVersion::new(581, 42))
        );
        assert_eq!(
            DriverVersion::parse("581"),
            Some(DriverVersion::new(581, 0))
        );
        assert_eq!(DriverVersion::parse("мусор"), None);
        assert_eq!(DriverVersion::parse("1.2.3"), None);
    }

    #[test]
    fn ответ_cdn_различает_отсутствие_версии_и_сбой() {
        assert!(!probe_status(reqwest::StatusCode::NOT_FOUND).unwrap());
        assert!(probe_status(reqwest::StatusCode::OK).unwrap());
        assert!(probe_status(reqwest::StatusCode::SERVICE_UNAVAILABLE).is_err());
        assert!(probe_status(reqwest::StatusCode::FORBIDDEN).is_err());
    }

    #[test]
    fn версии_сравниваются_численно() {
        let a = DriverVersion::new(580, 88);
        let b = DriverVersion::new(581, 42);
        assert!(a < b, "580.88 < 581.42");
        assert!(b > a);
        assert_eq!(a.as_u32(), 580_088);
    }

    #[test]
    fn url_собирается_по_шаблону_nvidia() {
        let i = Installer::new(DriverVersion::new(581, 42), Target::Desktop);
        assert_eq!(
            i.file_name(),
            "581.42-desktop-win10-win11-64bit-international-dch-whql.exe"
        );
        assert_eq!(
            i.url(),
            "https://us.download.nvidia.com/Windows/581.42/581.42-desktop-win10-win11-64bit-international-dch-whql.exe"
        );
    }

    #[test]
    fn перебор_версий_не_пересекает_ноль() {
        let v = DriverVersion::descending_range(DriverVersion::new(566, 1), 5);
        let got: Vec<_> = v.map(|x| x.to_string()).collect();
        assert_eq!(got, ["566.1", "566.0", "565.999", "565.998", "565.997"]);
    }

    #[test]
    fn сериализация_в_json_даёт_строку() {
        let v = DriverVersion::new(566, 36);
        let j = serde_json::to_string(&v).unwrap();
        assert_eq!(j, "\"566.36\"");
        assert_eq!(
            serde_json::from_str::<DriverVersion>("\"566.36\"").unwrap(),
            v
        );
    }
}
