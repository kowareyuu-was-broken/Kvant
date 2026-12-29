//! Шейдеры: проверка на настоящей видеокарте.
//!
//! Отдельный файл, а не тест в общем наборе: компиляция шейдеров —
//! отдельный случай, и падение в ней не должно мешать остальным проверкам.

use kv_capture::shader::Adjust;
use kv_capture::stretch::{Mode, Scaler};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

/// Шейдеры должны компилироваться: без них не работает ни растягивание,
/// ни правка цвета.
#[test]
fn shaders_compile() {
    let (vertex, pixel) = kv_capture::shader::compile_shaders().expect("шейдеры компилируются");
    assert!(!vertex.is_empty(), "код шейдера вершин пуст");
    assert!(!pixel.is_empty(), "код шейдера пикселей пуст");
    eprintln!(
        "шейдер вершин: {} байт, пикселей: {} байт",
        vertex.len(),
        pixel.len()
    );
}

/// Полная цветность: кодировщик должен принять профиль 4:4:4.
///
/// Проверяется по профилю в заголовке потока: для 4:4:4 там стоит
/// профиль High 4:4:4, а для обычного — High.
#[test]
fn full_color_encodes() {
    use kv_capture::encoder::EncodeParams;
    use kv_capture::recorder::{Recorder, Request, Target};

    let recorder = Recorder::start();
    let params = EncodeParams {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 4000,
        keyframe_seconds: 1,
        full_color: true,
        ..Default::default()
    };

    let outcome = recorder
        .request(Request::Record {
            target: Target::Desktop,
            params,
            folder: None,
            template: String::new(),
        })
        .expect("запись началась");
    assert!(outcome.message.contains("Запись"), "{}", outcome.message);

    // Ждём первые кадры.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let frames = recorder
            .counters()
            .frames
            .load(std::sync::atomic::Ordering::Relaxed);
        if frames > 0 || std::time::Instant::now() > deadline {
            eprintln!("кадров: {frames}");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let outcome = recorder
        .request(Request::Stop)
        .expect("запись остановилась");
    let file = outcome.file.expect("файл должен быть");
    let data = std::fs::read(&file).expect("файл читается");

    // Профиль записан в заголовке потока (avcC): сразу после имени бокса
    // идёт версия, а за ней — код профиля. Искать его по всему файлу
    // нельзя: в данных кадра такие байты встречаются случайно.
    let position = data
        .windows(4)
        .position(|window| window == b"avcC")
        .expect("заголовок потока найден");
    let profile = data[position + 5];
    eprintln!("профиль в заголовке: {profile}");
    assert_eq!(profile, 244, "профиль должен быть High 4:4:4");

    let _ = std::fs::remove_file(&file);
}

/// RGBA8 из hook должна превратиться в BGRA8 без перестановки красного и синего.
#[test]
fn rgba8_source_becomes_bgra8_output() {
    use kv_capture::wgc;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SUBRESOURCE_DATA,
        D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

    let (device, context) = wgc::create_device().expect("D3D11 device");
    let pixels = [255u8, 0, 0, 255, 0, 0, 255, 255];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: pixels.len() as u32,
        SysMemSlicePitch: 0,
    };
    let mut source: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&initial), Some(&mut source))
            .expect("RGBA8 texture");
    }
    let source = source.expect("source texture");

    let mut scaler = Scaler::new(Mode::Off, (2, 1), Adjust::default()).with_conversion(true);
    let output = scaler
        .apply(&device, &context, &source)
        .expect("conversion pass");

    let mut output_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { output.GetDesc(&mut output_desc) };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        BindFlags: 0,
        ..output_desc
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .expect("staging texture");
        context.CopyResource(staging.as_ref().unwrap(), &output);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(
                staging.as_ref().unwrap(),
                0,
                D3D11_MAP_READ,
                0,
                Some(&mut mapped),
            )
            .expect("map staging");
        let row = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped.RowPitch as usize);
        assert_eq!(&row[..8], &[0, 0, 255, 255, 255, 0, 0, 255]);
        context.Unmap(staging.as_ref().unwrap(), 0);
    }
}

/// Растягивание и правка цвета должны работать на настоящей видеокарте.
#[test]
fn scaler_works() {
    let primary = kv_capture::monitor::primary().expect("монитор есть");
    let capture =
        kv_capture::wgc::Capture::monitor(&primary.device_name).expect("захват открывается");

    // Кадр 4:3, как у старых игр.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1024,
        Height: 768,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut source: Option<ID3D11Texture2D> = None;
    unsafe {
        capture
            .device()
            .CreateTexture2D(&desc, None, Some(&mut source))
            .expect("текстура создаётся");
    }
    let source = source.expect("текстура есть");

    let target = kv_capture::stretch::wide_size((1024, 768));
    assert_eq!(target, (1366, 768), "ширина должна быть 1366");

    // С растягиванием.
    let mut scaler = Scaler::new(Mode::Wide, target, Adjust::default());
    let stretched = scaler
        .apply(capture.device(), capture.context(), &source)
        .expect("кадр растягивается");

    let mut stretched_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { stretched.GetDesc(&mut stretched_desc) };
    assert_eq!(stretched_desc.Width, 1366);
    assert_eq!(stretched_desc.Height, 768);

    // С правкой цвета: кадр не растягивается, но проходит через шейдер.
    let mut colored = Scaler::new(
        Mode::Off,
        (1024, 768),
        Adjust {
            brightness: 0.1,
            contrast: 1.2,
            saturation: 1.3,
            gamma: 1.0,
            temperature: 0.0,
            tint: [1.05, 1.0, 0.95],
        },
    );
    let result = colored
        .apply(capture.device(), capture.context(), &source)
        .expect("кадр правится");

    // Без растягивания размер не меняется: правка цвета размер не трогает.
    let mut result_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { result.GetDesc(&mut result_desc) };
    assert_eq!(result_desc.Width, 1024);
    assert_eq!(result_desc.Height, 768);

    // Пресет разрешения: растягивание выключено, но кадр должен
    // уменьшиться до выбранного размера.
    let mut resized = Scaler::new(Mode::Off, (640, 360), Adjust::default());
    let small = resized
        .apply(capture.device(), capture.context(), &source)
        .expect("кадр масштабируется");

    let mut small_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { small.GetDesc(&mut small_desc) };
    assert_eq!((small_desc.Width, small_desc.Height), (640, 360));
}
