//! Проба полного круга звука: захват → AAC → декодирование.
//!
//! Запускается вручную: `cargo run --release --example audio_roundtrip`.
//! Играет тон, ловит его из системы, кодирует и декодирует обратно.
//! Если пик decoded не нулевой — звук действительно пишется.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::RecvTimeoutError;
use kv_capture::audio::{AudioMeters, Event, Options, Source, Worker};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFStartup,
    MFT_CATEGORY_AUDIO_DECODER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO, MFT_REGISTER_TYPE_INFO,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

fn main() -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, 0)?;
    }

    let tone = std::env::temp_dir().join("kv-tone.wav");
    let mut child = if tone.exists() {
        Some(
            std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "(New-Object Media.SoundPlayer '{}').PlaySync()",
                        tone.display()
                    ),
                ])
                .spawn()
                .context("тон не запустился")?,
        )
    } else {
        println!("нет файла тона, пишу тишину: {}", tone.display());
        None
    };
    std::thread::sleep(Duration::from_millis(600));

    let mut worker = Worker::start(
        0,
        Source::System,
        Options::default(),
        Arc::new(AudioMeters::default()),
    );
    let started = Instant::now();
    let mut asc = Vec::new();
    let mut packets = Vec::new();
    let mut first_at = None;
    let mut last_at = Duration::ZERO;
    while started.elapsed() < Duration::from_millis(2_500) {
        match worker.events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Ready { asc: value, .. }) => asc = value,
            Ok(Event::Packet { data, .. }) => {
                first_at.get_or_insert_with(|| started.elapsed());
                last_at = started.elapsed();
                packets.push(data)
            }
            Ok(Event::Failed(message)) => bail!("захват не пошёл: {message}"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    worker.stop_and_join();
    while let Ok(event) = worker.events.try_recv() {
        if let Event::Packet { data, .. } = event {
            packets.push(data);
        }
    }
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }

    println!("пакетов AAC: {}, ASC {:02x?}", packets.len(), asc);
    if let Some(first_at) = first_at {
        println!(
            "звук шёл с {:.2} с по {:.2} с захвата",
            first_at.as_secs_f64(),
            last_at.as_secs_f64()
        );
    }
    let (peak, samples) = decode(&packets, &asc)?;
    println!(
        "пик после декодирования: {peak}; длительность звука: {:.2} с",
        samples as f64 / 48_000.0
    );

    unsafe {
        let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
        CoUninitialize();
    }
    Ok(())
}

/// Декодирует пакеты встроенным декодером AAC и возвращает пик.
fn decode(packets: &[Vec<u8>], asc: &[u8]) -> Result<(i32, usize)> {
    let transform = unsafe { create_decoder() }?;

    let input = unsafe { MFCreateMediaType() }?;
    let mut user_data = vec![0u8; 12];
    user_data.extend_from_slice(asc);
    unsafe {
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
        input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 20_000)?;
        input.SetBlob(&MF_MT_USER_DATA, &user_data)?;
        transform.SetInputType(0, &input, 0)?;
    }

    let output = unsafe { find_pcm_type(&transform) }?;
    unsafe { transform.SetOutputType(0, &output, 0)? };

    let info: MFT_OUTPUT_STREAM_INFO = unsafe { transform.GetOutputStreamInfo(0)? };
    let mut peak = 0i32;
    let mut samples = 0usize;
    for (index, packet) in packets.iter().enumerate() {
        let sample = unsafe { MFCreateSample() }?;
        let buffer = unsafe { MFCreateMemoryBuffer(packet.len() as u32) }?;
        unsafe {
            let mut pointer = std::ptr::null_mut();
            buffer.Lock(&mut pointer, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), pointer, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime((index as i64) * 2_133_333)?;
            transform.ProcessInput(0, &sample, 0)?;
        }
        let (part, count) = unsafe { drain(&transform, &info)? };
        peak = peak.max(part);
        samples += count;
    }

    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
    }
    let (part, count) = unsafe { drain(&transform, &info)? };
    peak = peak.max(part);
    samples += count;
    Ok((peak, samples))
}

/// Забирает готовый звук и возвращает пик за порцию.
unsafe fn drain(transform: &IMFTransform, info: &MFT_OUTPUT_STREAM_INFO) -> Result<(i32, usize)> {
    let mut peak = 0i32;
    let mut total = 0usize;
    loop {
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        if info.dwFlags & 0x100 == 0 {
            let sample = unsafe { MFCreateSample() }?;
            let buffer = unsafe { MFCreateMemoryBuffer(info.cbSize.max(4096)) }?;
            unsafe { sample.AddBuffer(&buffer)? };
            output.pSample = std::mem::ManuallyDrop::new(Some(sample));
        }
        let mut status = 0u32;
        match unsafe { transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status) }
        {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
            Err(e) => return Err(e.into()),
        }
        let sample = unsafe { std::mem::ManuallyDrop::take(&mut output.pSample) };
        let events = unsafe { std::mem::ManuallyDrop::take(&mut output.pEvents) };
        drop(events);
        let Some(sample) = sample else { break };
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
        let length = unsafe { buffer.GetCurrentLength() }? as usize;
        if length == 0 {
            continue;
        }
        let mut pointer = std::ptr::null_mut();
        unsafe {
            buffer.Lock(&mut pointer, None, None)?;
            let samples = std::slice::from_raw_parts(pointer.cast::<i16>(), length / 2);
            total += samples.len() / 2;
            for &value in samples {
                peak = peak.max(i32::from(value).abs());
            }
            buffer.Unlock()?;
        }
    }
    Ok((peak, total))
}

unsafe fn create_decoder() -> Result<IMFTransform> {
    let wanted = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        windows::Win32::Media::MediaFoundation::MFTEnumEx(
            MFT_CATEGORY_AUDIO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT,
            Some(&wanted),
            None,
            &mut activate,
            &mut count,
        )?;
    }
    if count == 0 || activate.is_null() {
        bail!("в Windows нет декодера AAC");
    }
    let list = unsafe { std::slice::from_raw_parts(activate, count as usize) };
    let first = list.iter().flatten().next();
    let transform = first.map(|first| unsafe { first.ActivateObject::<IMFTransform>() });
    unsafe { CoTaskMemFree(Some(activate.cast())) };
    transform
        .context("декодер AAC не активировался")?
        .context("декодер AAC не создался")
}

unsafe fn find_pcm_type(transform: &IMFTransform) -> Result<IMFMediaType> {
    for index in 0..16 {
        let Ok(kind) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
            break;
        };
        let subtype = unsafe { kind.GetGUID(&MF_MT_SUBTYPE) }?;
        if subtype == MFAudioFormat_PCM {
            let channels = unsafe { kind.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0) };
            let rate = unsafe { kind.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0) };
            println!("декодер отдаёт: {channels} кан., {rate} Гц");
            return Ok(kind);
        }
    }
    bail!("декодер AAC не предлагает PCM")
}
