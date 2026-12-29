//! Кодирование видео.
//!
//! ## Почему Media Foundation, а не прямой NVENC
//!
//! Идеальным был бы прямой вызов NVENC: он быстрее всех и не тянет за собой
//! Media Foundation. Но на практике `nvEncodeAPI64.dll` в драйвере NVIDIA
//! экспортирует только `NvEncodeAPICreateInstance` — обходной путь, для
//! которого приходится вручную вёрстать структуру из примерно девяноста
//! указателей на функции по памяти, без заголовков SDK. Ошибка в раскладке
//! означает порчу памяти, а проверить её можно только на живой машине с
//! конкретным драйвером.
//!
//! Media Foundation даёт тот же результат: на машине с NVIDIA аппаратный
//! кодировщик H.264 — это и есть NVENC, просто через системный слой. Схема
//! объектов обычная COM, все структуры типизированы, и тот же код работает на
//! встроенной графике Intel и AMD, где NVENC нет.
//!
//! ## Что это меняет для пользователя
//!
//! Практически ничего. Аппаратное кодирование то же, нагрузка на процессор
//! близка к нулю. Просто перестаёт быть риск собрать видео на драйвере, у
//! которого не совпала раскладка структур.

pub mod h264;
pub mod nv;
pub mod nvenc;

/// Видеокодек записи.
///
/// H.264 понимает любой плеер и площадка. HEVC и AV1 сжимают сильнее при
/// том же качестве, но требуют более свежего плеера; AV1 к тому же есть
/// только на видеокартах NVIDIA поколения Ada и новее.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Codec {
    /// H.264 (AVC) — самый совместимый.
    #[default]
    H264,
    /// H.265 (HEVC) — примерно вдвое меньше файл при том же качестве.
    Hevc,
    /// AV1 — ещё компактнее, нужен кодировщик Ada и новее.
    Av1,
}

/// Параметры кодирования.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodeParams {
    /// Ширина кадра в пикселях. Должна быть чётной: кодировщик H.264
    /// округляет макроблоки и не примет нечётный размер.
    pub width: u32,
    pub height: u32,
    /// Кадров в секунду.
    pub fps: u32,
    /// Битрейт в кбит/с.
    pub bitrate_kbps: u32,
    /// Ключевой кадр раз в сколько секунд.
    ///
    /// Нужен для перемотки. В «моментах» файл вырезается из кольца по
    /// границам GOP, поэтому без этого параметра сохранение может начаться
    /// с середины картинки.
    pub keyframe_seconds: u32,
    /// Полная цветность (4:4:4) вместо обычной (4:2:0).
    ///
    /// Цвета не теряются на полях, но файл получается больше, а запись не
    /// подойдёт для площадок, которые такой поток не понимают.
    pub full_color: bool,
    /// Формат кадра для кодировщика: `NV_ENC_BUFFER_FORMAT_*`.
    ///
    /// Задаётся редко и в основном для проверки: по умолчанию берётся
    /// плоский YUV 4:2:0, который понимает любой кодировщик.
    pub buffer_format: i32,
    /// Правки цвета: яркость, контраст, насыщенность, оттенок.
    pub adjust: crate::shader::Adjust,
    /// Как растягивать кадр под широкий экран.
    ///
    /// Off — писать как есть. Wide — растянуть без полей,
    /// Bars — сохранить пропорции и добавить поля.
    pub stretch: crate::stretch::Mode,
    /// Как распределять биты между кадрами.
    ///
    /// Значения совпадают с `NV_ENC_PARAMS_RC_MODE`: 1 — переменный битрейт
    /// (качество держится ровным, размер файла гуляет), 2 — постоянный
    /// (размер известен заранее, но в сложных сценах картинка мылится).
    pub rate_control: i32,
    /// Записывать системный звук.
    pub audio_system: bool,
    /// Записывать микрофон.
    pub audio_microphone: bool,
    /// Устройство системного звука: идентификатор WASAPI. Пусто — по умолчанию.
    pub audio_system_device: String,
    /// Устройство микрофона: идентификатор WASAPI. Пусто — по умолчанию.
    pub audio_microphone_device: String,
    /// Усиление микрофона: 1.0 — без изменений.
    pub mic_gain: f32,
    /// Писать микрофон только пока зажата клавиша push-to-talk.
    pub push_to_talk: bool,
    /// Виртуальный код клавиши push-to-talk; 0 — не назначена.
    pub ptt_key: u32,
    /// Рисовать курсор мыши в кадре.
    ///
    /// Настройка захвата, а не кодировщика: она едет вместе с остальными
    /// параметрами сеанса, чтобы не заводить второй набор полей.
    pub capture_cursor: bool,
    /// Видеокодек: H.264, HEVC или AV1.
    pub codec: Codec,
    /// Кодировать HEVC/AV1 в 10 бит из 8-битного входа NVENC.
    pub ten_bit: bool,
}

impl Default for EncodeParams {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 16_000,
            keyframe_seconds: 2,
            adjust: crate::shader::Adjust::default(),
            stretch: crate::stretch::Mode::Off,
            full_color: false,
            buffer_format: crate::encoder::nv::BUFFER_FORMAT_IYUV,
            // Переменный битрейт: качество держится ровным, а в простое
            // кадры почти ничего не стоят.
            rate_control: 1,
            audio_system: true,
            audio_microphone: false,
            audio_system_device: String::new(),
            audio_microphone_device: String::new(),
            mic_gain: 1.0,
            push_to_talk: false,
            ptt_key: 0,
            capture_cursor: true,
            codec: Codec::H264,
            ten_bit: false,
        }
    }
}

impl EncodeParams {
    /// Битрейт в битах в секунду — так его ждёт Media Foundation.
    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_kbps.saturating_mul(1000)
    }

    /// Параметры кодирования из настроек записи.
    ///
    /// Размер кадра берётся из цели: пока она не задана, кодируется родное
    /// разрешение источника, и кодировщик подстраивает его сам.
    pub fn from_config(config: &kv_core::config::CaptureConfig) -> Self {
        let width = if config.target_width == 0 {
            0
        } else {
            config.target_width
        };
        let height = if config.target_height == 0 {
            0
        } else {
            config.target_height
        };

        Self {
            width,
            height,
            fps: config.fps,
            bitrate_kbps: config.bitrate_kbps,
            keyframe_seconds: 2,
            adjust: crate::shader::Adjust::default(),
            stretch: crate::stretch::Mode::Off,
            full_color: false,
            buffer_format: crate::encoder::nv::BUFFER_FORMAT_IYUV,
            // «Качество» — переменный битрейт, «размер» — постоянный.
            rate_control: match config.bitrate_mode {
                kv_core::config::BitrateMode::Quality => 1,
                kv_core::config::BitrateMode::Size => 2,
            },
            audio_system: config.record_audio,
            audio_microphone: config.record_microphone,
            audio_system_device: config.audio_system_device.clone(),
            audio_microphone_device: config.audio_microphone_device.clone(),
            mic_gain: config.mic_gain,
            push_to_talk: config.push_to_talk,
            ptt_key: kv_core::hotkey::parse_ptt_key(&config.ptt_key.binding).unwrap_or(0),
            capture_cursor: config.cursor,
            codec: match config.codec {
                kv_core::config::VideoCodec::H264 => Codec::H264,
                kv_core::config::VideoCodec::Hevc => Codec::Hevc,
                kv_core::config::VideoCodec::Av1 => Codec::Av1,
            },
            ten_bit: config.ten_bit,
        }
    }

    /// Приводит размеры к чётным.
    ///
    /// Кодировщик принимает только чётные размеры: нечётный по краю
    /// обрезается до чётного, и итоговое разрешение не совпадает с тем, что
    /// записано в файл.
    pub fn even(&self) -> Self {
        Self {
            width: self.width & !1,
            height: self.height & !1,
            ..self.clone()
        }
    }

    /// Пригодны ли параметры.
    pub fn is_valid(&self) -> bool {
        self.width >= 16
            && self.height >= 16
            && self.width % 2 == 0
            && self.height % 2 == 0
            && self.fps > 0
            && self.fps <= 240
            && self.bitrate_kbps >= 100
    }

    /// Что не так с параметрами — для сообщения пользователю.
    pub fn problem(&self) -> Option<&'static str> {
        if self.width < 16 || self.height < 16 {
            return Some("размер кадра меньше 16 пикселей");
        }
        if self.width % 2 != 0 || self.height % 2 != 0 {
            return Some("размер кадра должен быть чётным");
        }
        if self.fps == 0 || self.fps > 240 {
            return Some("частота кадров должна быть от 1 до 240");
        }
        if self.bitrate_kbps < 100 {
            return Some("битрейт слишком мал");
        }
        if self.ten_bit && self.codec == Codec::H264 {
            return Some("10-битная запись поддерживается только для HEVC и AV1");
        }
        None
    }
}

/// Один закодированный кадр.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Данные кадра в формате AVCC (длина записана перед данными).
    pub data: Vec<u8>,
    /// Ключевой ли кадр: с него начинается новый сегмент.
    pub keyframe: bool,
    /// Время прихода в единицах кодировщика (100-наносекундные интервалы).
    pub pts_100ns: u64,
}

/// Кодировщик видео.
pub trait VideoEncoder {
    /// Кодирует кадр и возвращает готовые пакеты.
    ///
    /// Возвращает пустой вектор, когда кодировщик ещё не выдал данные: он
    /// работает с задержкой, и это нормально.
    fn encode(&mut self, frame: &[u8], pts_100ns: u64) -> anyhow::Result<Vec<Packet>>;

    /// Параметры SPS и PPS: без них файл не откроется.
    fn headers(&self) -> Vec<u8>;

    /// Параметры, с которыми работает кодировщик.
    fn params(&self) -> &EncodeParams;

    /// Досылает оставшиеся кадры и освобождает ресурсы.
    fn flush(&mut self) -> anyhow::Result<Vec<Packet>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn десять_бит_доезжает_до_hevc_и_av1_но_не_h264() {
        let mut config = kv_core::config::CaptureConfig::default();
        config.ten_bit = true;
        config.target_width = 1920;
        config.target_height = 1080;
        config.codec = kv_core::config::VideoCodec::Hevc;
        let params = EncodeParams::from_config(&config);
        assert!(params.ten_bit);
        assert!(params.problem().is_none(), "{:?}", params.problem());

        config.codec = kv_core::config::VideoCodec::Av1;
        assert!(EncodeParams::from_config(&config).problem().is_none());
        config.codec = kv_core::config::VideoCodec::H264;
        assert!(EncodeParams::from_config(&config).problem().is_some());
    }

    #[test]
    fn битрейт_переводится_в_биты() {
        let p = EncodeParams {
            bitrate_kbps: 16_000,
            ..Default::default()
        };
        assert_eq!(p.bitrate_bps(), 16_000_000);
    }

    #[test]
    fn нечётные_размеры_округляются_вниз() {
        let p = EncodeParams {
            width: 1921,
            height: 1081,
            ..Default::default()
        }
        .even();

        assert_eq!(p.width, 1920);
        assert_eq!(p.height, 1080);
    }

    #[test]
    fn нечётный_кадр_считается_негодным() {
        let p = EncodeParams {
            width: 1921,
            ..Default::default()
        };
        assert!(!p.is_valid());
        assert!(p.problem().is_some());
    }

    #[test]
    fn разумные_параметры_годятся() {
        let p = EncodeParams::default();
        assert!(p.is_valid(), "{:?}", p.problem());
    }

    /// Режим распределения бит должен доезжать до кодировщика.
    ///
    /// «Качество» — переменный битрейт, «размер» — постоянный. Значения
    /// совпадают с `NV_ENC_PARAMS_RC_MODE`.
    #[test]
    fn режим_потока_доезжает_до_кодировщика() {
        let mut config = kv_core::config::CaptureConfig::default();

        config.bitrate_mode = kv_core::config::BitrateMode::Quality;
        assert_eq!(EncodeParams::from_config(&config).rate_control, 1);

        config.bitrate_mode = kv_core::config::BitrateMode::Size;
        assert_eq!(EncodeParams::from_config(&config).rate_control, 2);
    }

    /// Остальные настройки записи тоже должны доезжать.
    #[test]
    fn настройки_записи_доезжают_до_кодировщика() {
        let mut config = kv_core::config::CaptureConfig::default();
        config.fps = 30;
        config.bitrate_kbps = 8000;

        let params = EncodeParams::from_config(&config);
        assert_eq!(params.fps, 30);
        assert_eq!(params.bitrate_bps(), 8_000_000);
    }

    #[test]
    fn вырожденные_параметры_отвергаются() {
        for p in [
            EncodeParams {
                width: 8,
                height: 8,
                ..Default::default()
            },
            EncodeParams {
                fps: 0,
                ..Default::default()
            },
            EncodeParams {
                fps: 500,
                ..Default::default()
            },
            EncodeParams {
                bitrate_kbps: 1,
                ..Default::default()
            },
        ] {
            assert!(!p.is_valid(), "{p:?} не должно проходить");
            assert!(p.problem().is_some(), "{p:?} должно объяснять причину");
        }
    }
}
