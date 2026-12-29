//! Клиент публичного каталога драйверов NVIDIA.
//!
//! Используются два эндпоинта:
//!
//! * `nvidia.com/Download/API/lookupValueSearch.aspx` — таксономия
//!   (тип продукта → серия → конкретная модель). Отвечает XML.
//! * `gfwsl.geforce.com/.../AjaxDriverService.php` — список релизов с
//!   метаданными и прямыми ссылками.
//!
//! Второй эндпоинт официально устарел и отдаёт срез примерно до 2021 года,
//! поэтому [`crate::urls`] используется как основной способ получить свежую
//! версию: URL установщика строится по шаблону и проверяется HEAD-запросом.

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::urls::DriverVersion;

/// Идентификатор Windows 11 64-bit в системе нумерации NVIDIA.
/// 57 = Windows 10 64-bit, тот же набор драйверов идёт и на Windows 11.
pub const OS_ID_WIN10_64: u32 = 57;

const TAXONOMY_URL: &str = "https://www.nvidia.com/Download/API/lookupValueSearch.aspx";
const DRIVER_LOOKUP_URL: &str =
    "https://gfwsl.geforce.com/services_toolkit/services/com/nvidia/services/AjaxDriverService.php";

/// Тип продукта: GeForce, TITAN, RTX PRO, Quadro и т. д.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductType {
    pub name: String,
    pub id: u32,
}

/// Серия внутри типа: «GeForce RTX 30 Series».
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Series {
    pub name: String,
    pub psid: u32,
}

/// Конкретная модель внутри серии.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    pub name: String,
    pub pfid: u32,
}

/// Клиент каталога драйверов.
#[derive(Debug, Clone)]
pub struct Catalog {
    http: reqwest::Client,
    /// Кэш таксономии, чтобы не ходить в сеть повторно.
    taxonomy: std::sync::Arc<parking_lot::Mutex<HashMap<u32, Vec<Series>>>>,
}

impl Catalog {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(crate::USER_AGENT)
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .context("не удалось создать HTTP-клиент каталога")?;

        Ok(Self {
            http,
            taxonomy: Default::default(),
        })
    }

    /// Типы продуктов (GeForce = 1, TITAN = 11, …).
    pub async fn product_types(&self) -> Result<Vec<ProductType>> {
        let xml = self.lookup(1, None).await?;
        Ok(parse_lookup_pairs(&xml)
            .into_iter()
            .map(|(name, id)| ProductType { name, id })
            .collect())
    }

    /// Серии внутри типа продукта.
    pub async fn series(&self, psid_of_type: u32) -> Result<Vec<Series>> {
        if let Some(cached) = self.taxonomy.lock().get(&psid_of_type) {
            return Ok(cached.clone());
        }

        let xml = self.lookup(2, Some(psid_of_type)).await?;
        let parsed: Vec<Series> = parse_lookup_pairs(&xml)
            .into_iter()
            .map(|(name, psid)| Series { name, psid })
            .collect();

        self.taxonomy.lock().insert(psid_of_type, parsed.clone());
        Ok(parsed)
    }

    /// Модели внутри серии.
    pub async fn products(&self, psid: u32) -> Result<Vec<Product>> {
        let xml = self.lookup(3, Some(psid)).await?;
        Ok(parse_lookup_pairs(&xml)
            .into_iter()
            .map(|(name, pfid)| Product { name, pfid })
            .collect())
    }

    /// Все GeForce-модели вместе с серией — одним обходом таксономии.
    pub async fn geforce_models(&self) -> Result<Vec<(Series, Product)>> {
        let mut out = Vec::new();
        for series in self.series(1).await? {
            let Ok(products) = self.products(series.psid).await else {
                continue;
            };
            out.extend(products.into_iter().map(|p| (series.clone(), p)));
        }
        Ok(out)
    }

    /// Подбирает серию и модель по названию карты, например
    /// `NVIDIA GeForce RTX 3080`.
    ///
    /// Сравнение идёт по нормализованной строке: регистр не важен,
    /// лишние пробелы и префикс `NVIDIA` отбрасываются.
    pub async fn match_gpu(&self, gpu_name: &str) -> Result<Option<(Series, Product)>> {
        let target = normalize_gpu_name(gpu_name);
        let all = self.geforce_models().await?;

        // Сначала точное совпадение, затем по префиксу — «RTX 3080» должен
        // выбрать «RTX 3080», а не «RTX 3080 Ti».
        all.iter()
            .find(|(_, p)| normalize_gpu_name(&p.name) == target)
            .or_else(|| {
                all.iter().find(|(_, p)| {
                    let n = normalize_gpu_name(&p.name);
                    target.starts_with(&n) || n.starts_with(&target)
                })
            })
            .cloned()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("не удалось определить серию для {gpu_name:?}"))
    }

    /// Список релизов из каталога NVIDIA.
    ///
    /// Эндпоинт устарел и возвращает только старые версии, поэтому метод
    /// полезен как источник метаданных для уже известных версий; актуальные
    /// версии стоит получать через [`crate::urls::probe`].
    pub async fn releases(&self, psid: u32, pfid: u32, limit: u32) -> Result<Vec<Release>> {
        let url = format!(
            "{DRIVER_LOOKUP_URL}?func=DriverManualLookup&psid={psid}&pfid={pfid}\
             &osID={OS_ID_WIN10_64}&languageCode=1033&beta=null&isWHQL=0\
             &dltype=-1&sort1=0&numberOfResults={limit}"
        );

        let resp = self
            .http
            .get(url)
            .header("Referer", "https://www.nvidia.com/en-us/geforce/drivers/")
            .header("Accept", "application/json, text/javascript, */*; q=0.01")
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .await
            .context("каталог драйверов недоступен")?
            .error_for_status()
            .context("каталог драйверов вернул ошибку")?;

        let body: LookupResponse = resp
            .json()
            .await
            .context("не удалось разобрать ответ каталога")?;

        Ok(body.ids.into_iter().map(|i| i.download_info).collect())
    }

    async fn lookup(&self, type_id: u32, parent: Option<u32>) -> Result<String> {
        let url = match parent {
            Some(p) => format!("{TAXONOMY_URL}?TypeID={type_id}&ParentID={p}"),
            None => format!("{TAXONOMY_URL}?TypeID={type_id}"),
        };

        self.http
            .get(&url)
            .header("Referer", "https://www.nvidia.com/Download/Find.aspx/")
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .await
            .context("таксономия продуктов недоступна")?
            .error_for_status()
            .context("таксономия продуктов вернула ошибку")?
            .text()
            .await
            .context("не удалось прочитать таксономию продуктов")
    }
}

/// Приводит название карты к сравнимому виду.
pub fn normalize_gpu_name(raw: &str) -> String {
    let mut s = raw.to_ascii_lowercase();
    for noise in ["nvidia ", "geforce ", "(tm)", "graphics card", "adapter"] {
        s = s.replace(noise, " ");
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Разбирает XML-ответ `lookupValueSearch` в пары `(имя, id)`.
///
/// Формат фиксирован и всегда такой:
/// `<LookupValue …><Name>GeForce RTX 30 Series</Name><Value>120</Value></LookupValue>`
fn parse_lookup_pairs(xml: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;

    while let Some(name_start) = xml[i..].find("<Name>").map(|p| i + p) {
        let after_name = name_start + "<Name>".len();
        let Some(name_end) = xml[after_name..].find("</Name>").map(|p| after_name + p) else {
            break;
        };
        let name = xml[after_name..name_end].trim().to_string();

        let value_start = match xml[name_end..].find("<Value>").map(|p| name_end + p) {
            Some(v) => v + "<Value>".len(),
            None => break,
        };
        let value_end = match xml[value_start..].find("</Value>").map(|p| value_start + p) {
            Some(v) => v,
            None => break,
        };

        if let Ok(id) = xml[value_start..value_end].trim().parse::<u32>() {
            out.push((name, id));
        }
        i = value_end + "</Value>".len();
        let _ = bytes;
    }

    out
}

/// Один релиз из ответа `AjaxDriverService`.
#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    #[serde(rename = "ID")]
    pub catalog_id: String,
    pub version: String,
    #[serde(rename = "ReleaseDateTime", default)]
    pub release_date: String,
    #[serde(rename = "DownloadURL", default)]
    pub download_url: String,
    #[serde(rename = "DownloadURLFileSize", default)]
    pub size_text: String,
    #[serde(rename = "NameLocalized", default)]
    pub name: String,
    #[serde(rename = "IsBeta", default)]
    pub is_beta: String,
    #[serde(rename = "IsWHQL", default)]
    pub is_whql: String,
    #[serde(rename = "DetailsURL", default)]
    pub details_url: String,
}

impl Release {
    pub fn parsed_version(&self) -> Option<DriverVersion> {
        DriverVersion::parse(&self.version)
    }

    /// Разбирает `"735.6 MB"` в байты.
    pub fn size_bytes(&self) -> Option<u64> {
        parse_human_size(&self.size_text)
    }

    /// Считается ли релиз Studio-драйвером.
    pub fn is_studio(&self) -> bool {
        decode_percent(&self.name)
            .to_ascii_lowercase()
            .contains("studio")
    }
}

/// Разбирает размер вида `"735.6 MB"` или `"1.2 GB"` в байты.
pub fn parse_human_size(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = text.split_at(split);
    let value: f64 = number.trim().parse().ok()?;

    let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "b" => 1.0,
        _ => return None,
    };

    Some((value * multiplier) as u64)
}

/// Раскодирует `%20` и `%2F` — NVIDIA отдаёт часть полей в виде URL-экранирования.
pub fn decode_percent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Deserialize)]
struct LookupResponse {
    #[serde(rename = "IDS", default)]
    ids: Vec<LookupItem>,
}

#[derive(Deserialize)]
struct LookupItem {
    #[serde(rename = "downloadInfo")]
    download_info: Release,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_разбирается_на_пары() {
        let xml = r#"<LookupValueSearch><LookupValues>
            <LookupValue><Name>GeForce</Name><Value>1</Value></LookupValue>
            <LookupValue><Name>GeForce RTX 30 Series</Name><Value>120</Value></LookupValue>
            <LookupValue><Name>TITAN</Name><Value>11</Value></LookupValue>
        </LookupValues></LookupValueSearch>"#;

        assert_eq!(
            parse_lookup_pairs(xml),
            vec![
                ("GeForce".to_string(), 1),
                ("GeForce RTX 30 Series".to_string(), 120),
                ("TITAN".to_string(), 11),
            ]
        );
    }

    #[test]
    fn пустой_xml_даёт_пустой_список() {
        let xml = "<LookupValueSearch><LookupValues></LookupValues></LookupValueSearch>";
        assert!(parse_lookup_pairs(xml).is_empty());
    }

    #[test]
    fn размер_разбирается() {
        // 735.6 МБ = 771 332 505 байт.
        assert_eq!(parse_human_size("735.6 MB"), Some(771_332_505));
        assert_eq!(parse_human_size("1.5 GB"), Some(1_610_612_736));
        assert_eq!(parse_human_size(""), None);
        assert_eq!(parse_human_size("много"), None);
    }

    #[test]
    fn имена_gpu_нормализуются() {
        assert_eq!(normalize_gpu_name("NVIDIA GeForce RTX 3080"), "rtx 3080");
        assert_eq!(normalize_gpu_name("GeForce RTX 3080"), "rtx 3080");
        assert_eq!(
            normalize_gpu_name("  NVIDIA   GeForce  RTX 3080  "),
            "rtx 3080"
        );
    }

    #[test]
    fn percent_коды_раскодируются() {
        assert_eq!(
            decode_percent("NVIDIA%20Studio%20Driver"),
            "NVIDIA Studio Driver"
        );
        assert_eq!(decode_percent("plain"), "plain");
        assert_eq!(decode_percent("100%"), "100%");
    }

    #[test]
    fn ответ_каталога_разбирается() {
        let json = r#"{"Success":"2","IDS":[
            {"downloadInfo":{"ID":"1","version":"581.42","ReleaseDateTime":"Oct 15, 2025",
             "DownloadURL":"https://example/a.exe","DownloadURLFileSize":"896.2 MB",
             "NameLocalized":"NVIDIA%20Studio%20Driver","IsBeta":"0","IsWHQL":"1",
             "DetailsURL":"https://example/d"}},
            {"downloadInfo":{"ID":"2","version":"580.88","ReleaseDateTime":"Sep 1, 2025",
             "DownloadURL":"https://example/b.exe","DownloadURLFileSize":"890.8 MB",
             "NameLocalized":"GeForce%20Game%20Ready%20Driver","IsBeta":"0","IsWHQL":"1",
             "DetailsURL":"https://example/d2"}}
        ]}"#;

        let parsed: LookupResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.ids.len(), 2);

        let studio = &parsed.ids[0].download_info;
        assert_eq!(studio.parsed_version(), Some(DriverVersion::new(581, 42)));
        assert!(studio.is_studio());
        assert_eq!(studio.size_bytes(), Some(939_733_811));

        let grd = &parsed.ids[1].download_info;
        assert!(!grd.is_studio());
    }
}
