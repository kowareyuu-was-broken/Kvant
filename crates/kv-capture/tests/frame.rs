//! Проверка настоящего кадра: снимаем монитор и сохраняем снимок в PNG.
//!
//! Тест одновременно доказывает две вещи: захват отдаёт кадры и они пригодны
//! для записи на диск. Готовый PNG остаётся в целевом каталоге, если задана
//! переменная `KVIDIA_FRAME_OUT`.

use std::time::Duration;

use kv_capture::wgc::Capture;

/// Кодирует BGRA в PNG без сторонних зависимостей.
///
/// Снимки экрана — это PNG, и ради кодирования одного кадра тянуть целую
/// библиотеку не хочется: агент и так старается быть лёгким. Строки фильтров
/// и IDAT собираются вручную, CRC считается по таблице.
mod png {
    use std::sync::OnceLock;

    /// CRC-32 таблица для PNG: считается один раз при первом обращении.
    fn table() -> &'static [u32; 256] {
        static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
        TABLE.get_or_init(|| {
            let mut t = [0u32; 256];
            for (i, slot) in t.iter_mut().enumerate() {
                let mut c = i as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
                *slot = c;
            }
            t
        })
    }

    /// Adler-32 для потока zlib: нужен заголовку IDAT.
    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + byte as u32) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn crc32(data: &[u8]) -> u32 {
        let t = table();
        let mut c = 0xffff_ffffu32;
        for &byte in data {
            c = t[((c ^ byte as u32) & 0xff) as usize] ^ (c >> 8);
        }
        c ^ 0xffff_ffff
    }

    /// Оборачивает поток в zlib-контейнер без сжатия.
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01]; // zlib, без сжатия
        let mut offset = 0;

        while offset < data.len() {
            let chunk = (data.len() - offset).min(65535);
            let last = offset + chunk == data.len();

            out.push(u8::from(last));
            out.extend_from_slice(&(chunk as u16).to_le_bytes());
            out.extend_from_slice(&(!(chunk as u16)).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk]);
            offset += chunk;
        }

        out.extend_from_slice(&adler32(data).to_be_bytes());
        out
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 12);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);

        let mut crc_input = kind.to_vec();
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    /// Кодирует кадр BGRA в PNG.
    ///
    /// # Panics
    ///
    /// Размеры кадра не сходятся с буфером — это ошибка самого кодировщика,
    /// и молча выдать битую картинку хуже, чем упасть.
    pub fn encode_bgra(width: u32, height: u32, bgra: &[u8]) -> Vec<u8> {
        assert_eq!(
            bgra.len(),
            (width as usize * height as usize * 4),
            "размер буфера не совпадает с размерами кадра"
        );

        // Каждая строка начинается байтом фильтра; ноль означает «как есть».
        let row = width as usize * 4;
        let mut raw = Vec::with_capacity((row + 1) * height as usize);
        for y in 0..height as usize {
            raw.push(0);
            let start = y * row;
            raw.extend_from_slice(&bgra[start..start + row]);
        }

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

        let mut header = Vec::with_capacity(13);
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8 бит, RGBA
        png.extend_from_slice(&chunk(b"IHDR", &header));
        png.extend_from_slice(&chunk(b"IDAT", &zlib_stored(&raw)));
        png.extend_from_slice(&chunk(b"IEND", &[]));

        png
    }
}

/// Проверяет, что PNG собран правильно: сигнатура, размеры в заголовке.
#[test]
fn png_имеет_правильную_структуру() {
    let bytes = png::encode_bgra(4, 2, &[0; 32]);

    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
    );
    // IHDR: длина, тип, затем ширина и высота.
    assert_eq!(&bytes[12..16], b"IHDR");
    assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 4);
    assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 2);

    assert!(
        bytes.windows(4).any(|w| w == b"IEND"),
        "картинка должна завершаться IEND"
    );
}

/// Главная проверка: настоящий кадр сохраняется в файл.
#[test]
fn кадр_сохраняется_в_png() {
    let Ok(primary) = kv_capture::monitor::primary() else {
        // Без монитора проверять нечего.
        return;
    };

    let capture = Capture::monitor(&primary.device_name).expect("захват открывается");
    let frame = capture
        .next_frame(Duration::from_secs(10))
        .expect("кадр приходит");

    assert!(!frame.is_empty(), "кадр не должен быть пустым");
    assert_eq!(
        frame.pixels.len(),
        (frame.width * frame.height * 4) as usize
    );

    let png = png::encode_bgra(frame.width, frame.height, &frame.pixels);
    assert!(png.len() > 1000, "файл слишком мал для настоящего кадра");

    // Артефакт сохраняется только если путь задан: иначе тест ничего не
    // оставляет после себя.
    if let Ok(path) = std::env::var("KVIDIA_FRAME_OUT") {
        std::fs::write(&path, &png).expect("снимок записывается");
        eprintln!("снимок: {path} ({}×{})", frame.width, frame.height);
    }
}
