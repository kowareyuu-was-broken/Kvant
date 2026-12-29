use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::{
    delta_runs, edts_box, extended_mdat_header, full_box, wrap, MDAT_HEADER_SIZE, MOVIE_TIMESCALE,
};

const MAX_MOOV_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SAMPLES: usize = 10_000_000;
const NS_PER_SECOND: u128 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrimSummary {
    pub actual_start_seconds: f64,
    pub actual_end_seconds: f64,
    pub video_samples: usize,
    pub audio_samples: usize,
}

#[derive(Clone, Copy)]
struct BoxRef {
    kind: [u8; 4],
    start: usize,
    payload_start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct TopBox {
    kind: [u8; 4],
    offset: u64,
    size: u64,
    header: u64,
}

struct Track {
    trak: Vec<u8>,
    timescale: u32,
    dts: Vec<u64>,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    sync: Vec<usize>,
    global_ns: Vec<u128>,
    last_delta: u32,
    video: bool,
}

struct SelectedTrack {
    track_index: usize,
    first: usize,
    end: usize,
    offset_units: u64,
    duration_units: u64,
    runs: Vec<(u32, u32)>,
    sync: Vec<u32>,
    new_offsets: Vec<u64>,
    trak: Vec<u8>,
}

struct CopySample {
    selected: usize,
    sample: usize,
    old_offset: u64,
    size: u32,
}

pub fn trim_file(
    input_path: &Path,
    output_path: &Path,
    start_seconds: f64,
    end_seconds: f64,
) -> Result<TrimSummary> {
    if !start_seconds.is_finite() || !end_seconds.is_finite() || start_seconds < 0.0 {
        bail!("начало и конец обрезки должны быть конечными положительными числами");
    }
    if end_seconds <= start_seconds {
        bail!("конец обрезки должен быть позже начала");
    }
    if output_path.exists() {
        bail!("файл обрезки уже существует");
    }

    let start_ns = (start_seconds * NS_PER_SECOND as f64).round() as u128;
    let end_ns = (end_seconds * NS_PER_SECOND as f64).round() as u128;
    let mut input = File::open(input_path).context("не удалось открыть исходный MP4")?;
    let file_len = input.metadata()?.len();
    let top = read_top_boxes(&mut input, file_len)?;
    let ftyp = exactly_one(&top, b"ftyp")?;
    let mdat = exactly_one(&top, b"mdat")?;
    let moov_box = exactly_one(&top, b"moov")?;
    if ftyp.size > 1024 * 1024 || moov_box.size > MAX_MOOV_BYTES {
        bail!("MP4 содержит неподдерживаемо большой заголовок");
    }

    let mut ftyp_data = vec![0u8; ftyp.size as usize];
    input.seek(SeekFrom::Start(ftyp.offset))?;
    input.read_exact(&mut ftyp_data)?;
    let mut moov = vec![0u8; moov_box.size as usize];
    input.seek(SeekFrom::Start(moov_box.offset))?;
    input.read_exact(&mut moov)?;

    let moov_body = moov_payload(&moov)?;
    let movie_timescale = movie_timescale(moov_body)?;
    let trak_boxes = parse_boxes(moov_body, 0, moov_body.len())?
        .into_iter()
        .filter(|box_ref| box_ref.kind == *b"trak")
        .collect::<Vec<_>>();
    let mut tracks = Vec::with_capacity(trak_boxes.len());
    for box_ref in trak_boxes {
        tracks.push(parse_track(moov_body, box_ref, movie_timescale)?);
    }
    let video_index = tracks
        .iter()
        .position(|track| track.video)
        .context("в MP4 нет видеодорожки")?;
    let video = &tracks[video_index];
    if video.sync.is_empty() || video.sync[0] != 0 {
        bail!("у видеодорожки нет начального ключевого кадра");
    }
    if video.global_ns.windows(2).any(|pair| pair[0] >= pair[1]) {
        bail!("метки видеодорожки не возрастают");
    }

    let start_index = video
        .sync
        .iter()
        .copied()
        .find(|index| video.global_ns[*index] >= start_ns)
        .context("после выбранного начала нет ключевого кадра")?;
    let end_index = video.global_ns.partition_point(|time| *time < end_ns);
    if end_index <= start_index {
        bail!(
            "выбранный диапазон не содержит видео после ключевого кадра (start={start_index}, end={end_index}, timescale={}, sync={:?}, times={:?})",
            video.timescale,
            &video.sync[..video.sync.len().min(6)],
            &video.global_ns[..video.global_ns.len().min(6)]
        );
    }
    let actual_start_ns = video.global_ns[start_index];
    let actual_end_ns = if end_index < video.global_ns.len() {
        video.global_ns[end_index]
    } else {
        let last = video.global_ns.len() - 1;
        video.global_ns[last] + ns_from_units(u128::from(video.last_delta), video.timescale)
    };
    if actual_end_ns <= actual_start_ns {
        bail!("выбранный диапазон пуст");
    }

    let mdat_data_start = mdat.offset + mdat.header;
    let mdat_data_len = mdat.size - mdat.header;
    let mut selected = Vec::new();
    let mut copies = Vec::new();
    for (track_index, track) in tracks.iter().enumerate() {
        let first = track
            .global_ns
            .partition_point(|time| *time < actual_start_ns);
        let end = track
            .global_ns
            .partition_point(|time| *time < actual_end_ns);
        if end <= first {
            continue;
        }
        if track.video && (first != start_index || end != end_index) {
            bail!("границы видео не совпали с выбранным диапазоном");
        }
        for sample in first..end {
            let size = u64::from(track.sizes[sample]);
            let offset = track.offsets[sample];
            if offset < mdat_data_start
                || offset.checked_add(size).unwrap_or(u64::MAX)
                    > mdat_data_start.saturating_add(mdat_data_len)
            {
                bail!("образец MP4 выходит за пределы mdat");
            }
            copies.push(CopySample {
                selected: selected.len(),
                sample,
                old_offset: offset,
                size: track.sizes[sample],
            });
        }
        let relative = track.dts[first..end]
            .iter()
            .map(|dts| dts - track.dts[first])
            .collect::<Vec<_>>();
        let runs = delta_runs(&relative, track.last_delta)?;
        let duration_units = runs
            .iter()
            .try_fold(0u64, |total, &(count, delta)| {
                total.checked_add(u64::from(count) * u64::from(delta))
            })
            .context("длительность дорожки переполнена")?;
        let offset_ns = track.global_ns[first].saturating_sub(actual_start_ns);
        let offset_units = units_from_ns(offset_ns, track.timescale)?;
        let sync = track
            .sync
            .iter()
            .filter_map(|sample| {
                if *sample >= first && *sample < end {
                    Some((*sample - first + 1) as u32)
                } else {
                    None
                }
            })
            .collect();
        selected.push(SelectedTrack {
            track_index,
            first,
            end,
            offset_units,
            duration_units,
            runs,
            sync,
            new_offsets: vec![0; end - first],
            trak: track.trak.clone(),
        });
    }
    if !selected
        .iter()
        .any(|selected| tracks[selected.track_index].video)
    {
        bail!("в диапазоне не осталось видеодорожки");
    }
    copies.sort_by_key(|copy| copy.old_offset);

    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output_path)
        .context("не удалось создать файл обрезки")?;

    let result = (|| -> Result<TrimSummary> {
        output.write_all(&ftyp_data)?;
        let mdat_header_position = output.stream_position()?;
        output.write_all(&extended_mdat_header(0))?;
        let data_start = output.stream_position()?;
        let mut buffer = vec![0u8; 64 * 1024];
        for copy in &copies {
            input.seek(SeekFrom::Start(copy.old_offset))?;
            let mut remaining = u64::from(copy.size);
            let mut written = 0u64;
            while remaining > 0 {
                let wanted = remaining.min(buffer.len() as u64) as usize;
                input.read_exact(&mut buffer[..wanted])?;
                output.write_all(&buffer[..wanted])?;
                remaining -= wanted as u64;
                written += wanted as u64;
            }
            if written != u64::from(copy.size) {
                bail!("не удалось скопировать образец целиком");
            }
            let position = copy.sample - selected[copy.selected].first;
            let new_offset = data_start + written - u64::from(copy.size);
            selected[copy.selected].new_offsets[position] = new_offset;
        }
        let data_len = output.stream_position()? - data_start;
        output.seek(SeekFrom::Start(mdat_header_position))?;
        output.write_all(&extended_mdat_header(MDAT_HEADER_SIZE + data_len))?;
        output.seek(SeekFrom::End(0))?;

        let mut rebuilt_moov = wrap(
            b"moov",
            &rebuild_moov(moov_body, movie_timescale, &tracks, &selected)?,
        );
        let movie_position = rebuilt_moov
            .windows(4)
            .position(|window| window == b"mvhd")
            .context("в moov нет mvhd")?;
        let movie_duration = selected
            .iter()
            .map(|selected| {
                let duration_ns = ns_from_units(
                    u128::from(selected.duration_units),
                    tracks[selected.track_index].timescale,
                );
                units_from_ns(
                    ns_from_units(
                        u128::from(selected.offset_units),
                        tracks[selected.track_index].timescale,
                    ) + duration_ns,
                    MOVIE_TIMESCALE,
                )
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .unwrap_or(0);
        let duration =
            u32::try_from(movie_duration).context("длительность фильма слишком велика")?;
        patch_u32(
            &mut rebuilt_moov,
            movie_position + 4 + 16,
            duration,
            "mvhd duration",
        )?;
        let moov_size =
            u32::try_from(rebuilt_moov.len()).context("слишком большой moov после обрезки")?;
        patch_u32(&mut rebuilt_moov, 0, moov_size, "moov size")?;
        output.write_all(&rebuilt_moov)?;
        output.flush()?;

        Ok(TrimSummary {
            actual_start_seconds: actual_start_ns as f64 / NS_PER_SECOND as f64,
            actual_end_seconds: actual_end_ns as f64 / NS_PER_SECOND as f64,
            video_samples: end_index - start_index,
            audio_samples: selected
                .iter()
                .filter(|selected| !tracks[selected.track_index].video)
                .map(|selected| selected.end - selected.first)
                .sum(),
        })
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(output_path);
    }
    result
}

fn rebuild_moov(
    moov: &[u8],
    movie_timescale: u32,
    tracks: &[Track],
    selected: &[SelectedTrack],
) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(moov.len());
    let boxes = parse_boxes(moov, 0, moov.len())?;
    let mut track_index = 0usize;
    for box_ref in boxes {
        let raw = &moov[box_ref.start..box_ref.end];
        if box_ref.kind != *b"trak" {
            output.extend_from_slice(raw);
            continue;
        }
        let current = track_index;
        track_index += 1;
        let Some(selected_track) = selected
            .iter()
            .find(|selected| selected.track_index == current)
        else {
            continue;
        };
        let track = &tracks[current];
        let mut trak = selected_track.trak.clone();
        let mdia_ref = child(&trak, 8, b"mdia").with_context(|| {
            let children = parse_boxes(&trak, 8, trak.len())
                .map(|boxes| {
                    boxes
                        .into_iter()
                        .map(|box_ref| String::from_utf8_lossy(&box_ref.kind).to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            format!("у дорожки {current} нет mdia, дети: {children:?}")
        })?;
        let mut mdia_body = trak[mdia_ref.payload_start..mdia_ref.end].to_vec();
        let minf_ref = child(&mdia_body, 0, b"minf").context("у дорожки нет minf")?;
        let mut minf_body = mdia_body[minf_ref.payload_start..minf_ref.end].to_vec();
        let stbl_ref = child(&minf_body, 0, b"stbl").context("у дорожки нет stbl")?;
        let mut new_stbl = minf_body[stbl_ref.start..stbl_ref.end].to_vec();
        new_stbl = replace_box(&new_stbl, b"stts", &stts_box(&selected_track.runs)?)?;
        new_stbl = replace_box(&new_stbl, b"stsc", &stsc_box())?;
        let sizes = &track.sizes[selected_track.first..selected_track.end];
        new_stbl = replace_box(&new_stbl, b"stsz", &stsz_box(sizes)?)?;
        let has_stco = child(&new_stbl, 0, b"stco").or_else(|| child(&new_stbl, 8, b"stco"));
        let offsets_result = if has_stco.is_some() {
            replace_box(
                &new_stbl,
                b"stco",
                &super::co64_box(&selected_track.new_offsets)?,
            )
        } else {
            replace_box(
                &new_stbl,
                b"co64",
                &super::co64_box(&selected_track.new_offsets)?,
            )
        };
        new_stbl = offsets_result.with_context(|| format!("смещения дорожки {current}"))?;
        let sync_box = if selected_track.sync.is_empty() {
            Vec::new()
        } else {
            let mut body = Vec::with_capacity(4 + selected_track.sync.len() * 4);
            body.extend_from_slice(&(selected_track.sync.len() as u32).to_be_bytes());
            for sample in &selected_track.sync {
                body.extend_from_slice(&sample.to_be_bytes());
            }
            full_box(b"stss", 0, 0, &body)
        };
        new_stbl = replace_box(&new_stbl, b"stss", &sync_box)?;
        let stbl_size =
            u32::try_from(new_stbl.len()).context("слишком большой stbl после обрезки")?;
        patch_u32(&mut new_stbl, 0, stbl_size, "stbl size")?;
        minf_body = replace_box(&minf_body, b"stbl", &new_stbl)?;

        let mdhd_ref = child(&mdia_body, 0, b"mdhd").context("у дорожки нет mdhd")?;
        let mut mdhd = mdia_body[mdhd_ref.start..mdhd_ref.end].to_vec();
        let mdhd_duration = u32::try_from(selected_track.duration_units)
            .context("длительность mdhd слишком велика")?;
        patch_u32(
            &mut mdhd,
            mdhd_ref.payload_start - mdhd_ref.start + 16,
            mdhd_duration,
            "mdhd duration",
        )?;
        mdia_body = replace_box(&mdia_body, b"mdhd", &mdhd)?;
        mdia_body = replace_box(&mdia_body, b"minf", &wrap(b"minf", &minf_body))?;
        trak = replace_box(&trak, b"mdia", &wrap(b"mdia", &mdia_body))?;

        let tkhd_ref = child(&trak, 8, b"tkhd").context("у дорожки нет tkhd")?;
        let mut tkhd = trak[tkhd_ref.start..tkhd_ref.end].to_vec();
        let duration_ns = ns_from_units(u128::from(selected_track.duration_units), track.timescale);
        let offset_ns = ns_from_units(u128::from(selected_track.offset_units), track.timescale);
        let movie_duration =
            u32::try_from(units_from_ns(offset_ns + duration_ns, movie_timescale)?)?;
        patch_u32(
            &mut tkhd,
            tkhd_ref.payload_start - tkhd_ref.start + 20,
            movie_duration,
            "tkhd duration",
        )?;
        trak = replace_box(&trak, b"tkhd", &tkhd)?;
        let edts = edts_box(
            selected_track.offset_units,
            selected_track.duration_units,
            track.timescale,
        )?;
        if child(&trak, 8, b"edts").is_some() {
            trak = replace_box(&trak, b"edts", &edts)?;
        } else if !edts.is_empty() {
            trak = insert_after(&trak, b"tkhd", &edts)?;
        }
        let trak_size = u32::try_from(trak.len()).context("слишком большой trak после обрезки")?;
        patch_u32(&mut trak, 0, trak_size, "trak size")?;
        output.extend_from_slice(&trak);
    }
    Ok(output)
}

fn parse_track(moov: &[u8], box_ref: BoxRef, movie_timescale: u32) -> Result<Track> {
    let trak = moov[box_ref.start..box_ref.end].to_vec();
    let base = box_ref.payload_start - box_ref.start;
    let mdia = child(&trak, base, b"mdia").context("у дорожки нет mdia")?;
    let mdhd = child(&trak, mdia.payload_start, b"mdhd").context("у дорожки нет mdhd")?;
    let timescale = box_u32(&trak, mdhd, 12, "mdhd timescale")?;
    if timescale == 0 {
        bail!("нулевая шкала времени дорожки");
    }
    let minf = child(&trak, mdia.payload_start, b"minf").context("у дорожки нет minf")?;
    let stbl = child(&trak, minf.payload_start, b"stbl").context("у дорожки нет stbl")?;
    let stts = child(&trak, stbl.payload_start, b"stts").context("у дорожки нет stts")?;
    let stsc = child(&trak, stbl.payload_start, b"stsc").context("у дорожки нет stsc")?;
    let stsz = child(&trak, stbl.payload_start, b"stsz").context("у дорожки нет stsz")?;
    let stbl_data = &trak[stbl.start..stbl.end];

    let stsc_count = box_u32(&trak, stsc, 4, "stsc count")?;
    if box_u32(&trak, stsz, 4, "stsz sample size")? != 0 {
        bail!("обрезка не поддерживает постоянный размер образца");
    }
    let sample_count = box_u32(&trak, stsz, 8, "stsz count")? as usize;
    if sample_count > MAX_SAMPLES {
        bail!("слишком много образцов в MP4");
    }
    if sample_count == 0 {
        if stsc_count != 0 {
            bail!("у пустой дорожки не должно быть кусков stsc");
        }
    } else if stsc_count != 1
        || box_u32(&trak, stsc, 8, "stsc first")? != 1
        || box_u32(&trak, stsc, 12, "stsc samples")? != 1
        || box_u32(&trak, stsc, 16, "stsc description")? != 1
    {
        bail!("обрезка поддерживает только MP4 Kvant с одним образцом в куске");
    }
    let sizes = (0..sample_count)
        .map(|index| box_u32(&trak, stsz, 12 + index * 4, "stsz size"))
        .collect::<Result<Vec<_>>>()?;
    let offsets = offsets_from_stbl(stbl_data)?;
    if offsets.len() != sample_count {
        bail!("число смещений не совпадает с образцами");
    }

    let run_count = box_u32(&trak, stts, 4, "stts count")? as usize;
    let mut dts = Vec::with_capacity(sample_count);
    let mut time = 0u64;
    let mut last_delta = 0u32;
    for index in 0..run_count {
        let count = box_u32(&trak, stts, 8 + index * 8, "stts samples")?;
        let delta = box_u32(&trak, stts, 12 + index * 8, "stts delta")?;
        if count == 0 || delta == 0 {
            bail!("некорректная запись stts");
        }
        if dts.len() + count as usize > sample_count {
            bail!("stts содержит больше образцов, чем stsz");
        }
        for _ in 0..count {
            dts.push(time);
            time = time
                .checked_add(u64::from(delta))
                .context("время stts переполнено")?;
        }
        last_delta = delta;
    }
    if dts.len() != sample_count || (sample_count > 0 && last_delta == 0) {
        bail!("stts не описывает все образцы");
    }

    let sync = child(&trak, stbl.payload_start, b"stss")
        .map(|stss| {
            let count = box_u32(&trak, stss, 4, "stss count")? as usize;
            (0..count)
                .map(|index| {
                    let sample = box_u32(&trak, stss, 8 + index * 4, "stss sample")? as usize;
                    if sample == 0 || sample > sample_count {
                        bail!("stss ссылается на отсутствующий образец");
                    }
                    Ok(sample - 1)
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();

    let video = child(&trak, stbl.payload_start, b"stsd")
        .and_then(|stsd| {
            let entries = parse_boxes(&trak, stsd.payload_start + 8, stsd.end).ok()?;
            entries
                .first()
                .map(|entry| matches!(&entry.kind, b"avc1" | b"hvc1" | b"av01"))
        })
        .unwrap_or(false);
    let edit_offset = child(&trak, base, b"edts")
        .and_then(|edts| child(&trak, edts.payload_start, b"elst"))
        .map(|elst| {
            let count = box_u32(&trak, elst, 4, "elst count")?;
            if count < 2 || box_u32(&trak, elst, 12, "elst media time")? != u32::MAX {
                bail!("неподдерживаемый монтажный список elst");
            }
            box_u32(&trak, elst, 8, "elst offset")
        })
        .transpose()?
        .unwrap_or(0);
    if movie_timescale == 0 {
        bail!("нулевая шкала времени фильма");
    }
    let global_ns = dts
        .iter()
        .map(|dts| {
            ns_from_units(u128::from(edit_offset), movie_timescale)
                + ns_from_units(u128::from(*dts), timescale)
        })
        .collect();

    Ok(Track {
        trak,
        timescale,
        dts,
        sizes,
        offsets,
        sync,
        global_ns,
        last_delta,
        video,
    })
}

fn read_top_boxes(file: &mut File, file_len: u64) -> Result<Vec<TopBox>> {
    let mut boxes = Vec::new();
    let mut offset = 0u64;
    while offset < file_len {
        if file_len - offset < 8 {
            bail!("оборванный заголовок MP4");
        }
        let mut header = [0u8; 16];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut header[..8])?;
        let size32 = u32::from_be_bytes(header[..4].try_into().unwrap());
        let kind = header[4..8].try_into().unwrap();
        let (size, header_size) = if size32 == 1 {
            file.read_exact(&mut header[8..16])?;
            let size = u64::from_be_bytes(header[8..16].try_into().unwrap());
            if size < 16 {
                bail!("неверный расширенный размер бокса MP4");
            }
            (size, 16)
        } else if size32 == 0 {
            (file_len - offset, 8)
        } else {
            (u64::from(size32), 8)
        };
        if offset.checked_add(size).unwrap_or(u64::MAX) > file_len {
            bail!("бокс MP4 выходит за пределы файла");
        }
        boxes.push(TopBox {
            kind,
            offset,
            size,
            header: header_size,
        });
        offset += size;
    }
    Ok(boxes)
}

fn exactly_one(boxes: &[TopBox], kind: &[u8; 4]) -> Result<TopBox> {
    let mut found = boxes.iter().filter(|box_ref| &box_ref.kind == kind);
    let first = found
        .next()
        .copied()
        .with_context(|| format!("в MP4 нет бокса {}", String::from_utf8_lossy(kind)))?;
    if found.next().is_some() {
        bail!("в MP4 несколько боксов {}", String::from_utf8_lossy(kind));
    }
    Ok(first)
}

fn parse_boxes(data: &[u8], start: usize, end: usize) -> Result<Vec<BoxRef>> {
    if start > end || end > data.len() {
        bail!("неверные границы боксов MP4");
    }
    let mut boxes = Vec::new();
    let mut position = start;
    while position < end {
        if end - position < 8 {
            bail!("оборванный заголовок дочернего бокса MP4");
        }
        let size32 = u32::from_be_bytes(data[position..position + 4].try_into().unwrap());
        let kind = data[position + 4..position + 8].try_into().unwrap();
        let (size, payload_start) = if size32 == 1 {
            if end - position < 16 {
                bail!("оборванный расширенный заголовок MP4");
            }
            let size = u64::from_be_bytes(data[position + 8..position + 16].try_into().unwrap());
            if size < 16 {
                bail!("неверный расширенный размер MP4");
            }
            (size, position + 16)
        } else if size32 == 0 {
            ((end - position) as u64, position + 8)
        } else {
            (u64::from(size32), position + 8)
        };
        let size = usize::try_from(size).context("размер бокса MP4 слишком велик")?;
        let box_end = position
            .checked_add(size)
            .context("размер бокса MP4 переполнен")?;
        if box_end > end {
            bail!("дочерний бокс MP4 выходит за пределы родителя");
        }
        boxes.push(BoxRef {
            kind,
            start: position,
            payload_start,
            end: box_end,
        });
        position = box_end;
    }
    Ok(boxes)
}

fn child(data: &[u8], payload_start: usize, kind: &[u8; 4]) -> Option<BoxRef> {
    let parent_end = if payload_start <= data.len() {
        data.len()
    } else {
        return None;
    };
    parse_boxes(data, payload_start, parent_end)
        .ok()?
        .into_iter()
        .find(|box_ref| &box_ref.kind == kind)
}

fn offsets_from_stbl(stbl: &[u8]) -> Result<Vec<u64>> {
    let container = parse_boxes(stbl, 0, stbl.len())?;
    if container.len() != 1 || container[0].kind != *b"stbl" || container[0].end != stbl.len() {
        bail!("некорректный бокс stbl");
    }
    let boxes = parse_boxes(stbl, container[0].payload_start, container[0].end)?;
    let co64 = boxes.iter().find(|box_ref| box_ref.kind == *b"co64");
    let stco = boxes.iter().find(|box_ref| box_ref.kind == *b"stco");
    let (box_ref, width) = match (co64, stco) {
        (Some(_), Some(_)) => bail!("в stbl одновременно есть co64 и stco"),
        (Some(box_ref), None) => (box_ref, 8),
        (None, Some(box_ref)) => (box_ref, 4),
        (None, None) => bail!("в stbl нет смещений co64 или stco"),
    };
    let count = box_u32(stbl, *box_ref, 4, "offset count")? as usize;
    if count > MAX_SAMPLES {
        bail!("слишком много смещений в MP4");
    }
    (0..count)
        .map(|index| {
            if width == 8 {
                box_u64(stbl, *box_ref, 8 + index * 8, "co64 offset")
            } else {
                Ok(u64::from(box_u32(
                    stbl,
                    *box_ref,
                    8 + index * 4,
                    "stco offset",
                )?))
            }
        })
        .collect()
}

fn replace_box(data: &[u8], kind: &[u8; 4], replacement: &[u8]) -> Result<Vec<u8>> {
    let target = child(data, 0, kind).or_else(|| child(data, 8, kind));
    let Some(target) = target else {
        if replacement.is_empty() {
            return Ok(data.to_vec());
        }
        bail!("в MP4 нет бокса {}", String::from_utf8_lossy(kind));
    };
    let mut output = Vec::with_capacity(data.len() + replacement.len());
    output.extend_from_slice(&data[..target.start]);
    output.extend_from_slice(replacement);
    output.extend_from_slice(&data[target.end..]);
    Ok(output)
}

fn insert_after(data: &[u8], kind: &[u8; 4], insertion: &[u8]) -> Result<Vec<u8>> {
    let target = child(data, 0, kind)
        .or_else(|| child(data, 8, kind))
        .with_context(|| format!("в MP4 нет бокса {}", String::from_utf8_lossy(kind)))?;
    let mut output = Vec::with_capacity(data.len() + insertion.len());
    output.extend_from_slice(&data[..target.end]);
    output.extend_from_slice(insertion);
    output.extend_from_slice(&data[target.end..]);
    Ok(output)
}

fn box_u32(data: &[u8], box_ref: BoxRef, offset: usize, field: &str) -> Result<u32> {
    let position = box_ref
        .payload_start
        .checked_add(offset)
        .context("смещение поля MP4 переполнено")?;
    let end = position
        .checked_add(4)
        .context("размер поля MP4 переполнен")?;
    if end > box_ref.end || end > data.len() {
        bail!("поле {field} выходит за пределы бокса");
    }
    Ok(u32::from_be_bytes(data[position..end].try_into().unwrap()))
}

fn box_u64(data: &[u8], box_ref: BoxRef, offset: usize, field: &str) -> Result<u64> {
    let position = box_ref
        .payload_start
        .checked_add(offset)
        .context("смещение поля MP4 переполнено")?;
    let end = position
        .checked_add(8)
        .context("размер поля MP4 переполнен")?;
    if end > box_ref.end || end > data.len() {
        bail!("поле {field} выходит за пределы бокса");
    }
    Ok(u64::from_be_bytes(data[position..end].try_into().unwrap()))
}

fn patch_u32(data: &mut [u8], position: usize, value: u32, field: &str) -> Result<()> {
    let end = position
        .checked_add(4)
        .context("смещение поля MP4 переполнено")?;
    if end > data.len() {
        bail!("поле {field} выходит за пределы moov");
    }
    data[position..end].copy_from_slice(&value.to_be_bytes());
    Ok(())
}

fn moov_payload(moov: &[u8]) -> Result<&[u8]> {
    let boxes = parse_boxes(moov, 0, moov.len())?;
    if boxes.len() != 1 || boxes[0].kind != *b"moov" || boxes[0].end != moov.len() {
        bail!("некорректный бокс moov");
    }
    Ok(&moov[boxes[0].payload_start..boxes[0].end])
}

fn movie_timescale(moov: &[u8]) -> Result<u32> {
    let mvhd = child(moov, 0, b"mvhd").context("в moov нет mvhd")?;
    let timescale = box_u32(moov, mvhd, 12, "mvhd timescale")?;
    if timescale == 0 {
        bail!("нулевая шкала времени фильма");
    }
    Ok(timescale)
}

fn ns_from_units(units: u128, timescale: u32) -> u128 {
    units * NS_PER_SECOND / u128::from(timescale)
}

fn units_from_ns(ns: u128, timescale: u32) -> Result<u64> {
    u64::try_from((ns * u128::from(timescale) + NS_PER_SECOND / 2) / NS_PER_SECOND)
        .context("время не помещается в шкалу MP4")
}

fn stts_box(runs: &[(u32, u32)]) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(4 + runs.len() * 8);
    body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for &(count, delta) in runs {
        body.extend_from_slice(&count.to_be_bytes());
        body.extend_from_slice(&delta.to_be_bytes());
    }
    Ok(full_box(b"stts", 0, 0, &body))
}

fn stsc_box() -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&1u32.to_be_bytes());
    full_box(b"stsc", 0, 0, &body)
}

fn stsz_box(sizes: &[u32]) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(8 + sizes.len() * 4);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for size in sizes {
        body.extend_from_slice(&size.to_be_bytes());
    }
    Ok(full_box(b"stsz", 0, 0, &body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::Mp4Writer;

    fn sample_stream() -> Vec<u8> {
        let mut out = Vec::new();
        for nal in [
            &[0x67u8, 0x64, 0x00, 0x1e, 0x11, 0x22][..],
            &[0x68u8, 0xeb, 0x3c, 0x80][..],
        ] {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }

    fn frame(index: u32) -> Vec<u8> {
        let nal = [0x65u8, 0x11, 0x22, 0x33, index as u8];
        let mut out = Vec::new();
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(&nal);
        out
    }

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.mp4");
        let mut writer = Mp4Writer::create(
            &path,
            640,
            360,
            2,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .unwrap();
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 160_000)
            .unwrap();
        for index in 0..9 {
            writer
                .write_sample(&frame(index), index % 2 == 0, index as u64 * 5_000_000)
                .unwrap();
        }
        for index in 0..17 {
            writer
                .write_audio_sample(0, &[0xA0 + index as u8; 7], index as u64 * 2_500_000)
                .unwrap();
        }
        writer.finish().unwrap();
        (dir, path)
    }

    #[test]
    fn trim_выбирает_ключевые_кадры_и_переписывает_только_нужные_сэмплы() {
        let (dir, input) = fixture();
        let before = std::fs::read(&input).unwrap();
        let output = dir.path().join("trimmed.mp4");
        let summary = trim_file(&input, &output, 1.2, 3.2).unwrap();

        assert_eq!(summary.actual_start_seconds, 2.0);
        assert_eq!(summary.actual_end_seconds, 3.5);
        assert_eq!(summary.video_samples, 3);
        assert!(summary.audio_samples > 0);
        assert!(std::fs::metadata(&output).unwrap().len() < before.len() as u64);
        assert_eq!(std::fs::read(&input).unwrap(), before);

        let inspected = inspect_file(&output).unwrap_or_else(|error| panic!("{error:#}"));
        assert_eq!(inspected[0].sample_count, 3);
        assert_eq!(inspected[0].sync_samples, vec![1, 3]);
        assert_eq!(inspected[0].first_payload_byte, 4);
        assert!(inspected[1..].iter().all(|track| track.sample_count > 0));
    }

    #[test]
    fn старые_смещения_stco_читаются() {
        let mut stco = Vec::new();
        stco.extend_from_slice(&24u32.to_be_bytes());
        stco.extend_from_slice(b"stco");
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&2u32.to_be_bytes());
        stco.extend_from_slice(&32u32.to_be_bytes());
        stco.extend_from_slice(&4_294_967_295u32.to_be_bytes());
        let mut stbl = Vec::new();
        stbl.extend_from_slice(&32u32.to_be_bytes());
        stbl.extend_from_slice(b"stbl");
        stbl.extend_from_slice(&stco);
        assert_eq!(offsets_from_stbl(&stbl).unwrap(), vec![32, 4_294_967_295]);
    }

    #[test]
    fn trim_пропускает_пустую_звуковую_дорожку() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("empty-audio.mp4");
        let mut writer = Mp4Writer::create(
            &input,
            640,
            360,
            2,
            &sample_stream(),
            crate::encoder::Codec::H264,
        )
        .unwrap();
        writer
            .add_audio_track(0, 48_000, 2, &[0x11, 0x90], 160_000)
            .unwrap();
        for index in 0..3 {
            writer
                .write_sample(&frame(index), index % 2 == 0, index as u64 * 5_000_000)
                .unwrap();
        }
        writer.finish().unwrap();

        let output = dir.path().join("trimmed-empty-audio.mp4");
        let summary = trim_file(&input, &output, 0.0, 2.0).unwrap();

        assert_eq!(summary.audio_samples, 0);
        let inspected = inspect_file(&output).unwrap();
        assert_eq!(inspected.len(), 1);
        assert_eq!(inspected[0].sample_count, 3);
    }

    #[test]
    fn trim_читает_старые_смещения_stco() {
        let (dir, input) = fixture();
        let mut data = std::fs::read(&input).unwrap();
        let co64_kind = data.windows(4).position(|bytes| bytes == b"co64").unwrap();
        let co64_start = co64_kind - 4;
        let old_size = u32::from_be_bytes(data[co64_start..co64_kind].try_into().unwrap());
        let count = u32::from_be_bytes(data[co64_kind + 8..co64_kind + 12].try_into().unwrap());
        let mut stco = Vec::with_capacity(16 + count as usize * 4);
        stco.extend_from_slice(&(16 + count * 4).to_be_bytes());
        stco.extend_from_slice(b"stco");
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&count.to_be_bytes());
        for index in 0..count {
            let start = co64_kind + 12 + index as usize * 8;
            let offset = u32::from_be_bytes(data[start + 4..start + 8].try_into().unwrap());
            stco.extend_from_slice(&offset.to_be_bytes());
        }
        data.splice(co64_start..co64_start + old_size as usize, stco);
        let shrink = old_size - (16 + count * 4);
        for kind in [b"stbl", b"minf", b"mdia", b"trak", b"moov"] {
            let kind_position = data.windows(4).position(|bytes| bytes == kind).unwrap();
            let size_position = kind_position - 4;
            let size = u32::from_be_bytes(data[size_position..kind_position].try_into().unwrap());
            data[size_position..kind_position].copy_from_slice(&(size - shrink).to_be_bytes());
        }
        let moov_kind = data.windows(4).position(|bytes| bytes == b"moov").unwrap();
        assert_eq!(&data[moov_kind + 8..moov_kind + 12], b"mvhd");
        std::fs::write(&input, data).unwrap();

        let output = dir.path().join("trimmed-stco.mp4");
        let summary =
            trim_file(&input, &output, 1.2, 3.2).unwrap_or_else(|error| panic!("{error:#}"));
        assert_eq!(summary.actual_start_seconds, 2.0);
        let inspected = inspect_file(&output).unwrap();
        assert_eq!(inspected[0].sample_count, 3);
    }

    #[test]
    fn trim_отклоняет_пустой_диапазон_до_создания_файла() {
        let (dir, input) = fixture();
        let output = dir.path().join("invalid.mp4");
        assert!(trim_file(&input, &output, 3.0, 2.0).is_err());
        assert!(!output.exists());
    }

    struct InspectedTrack {
        sample_count: usize,
        sync_samples: Vec<u32>,
        first_payload_byte: u8,
    }

    fn inspect_file(path: &Path) -> Result<Vec<InspectedTrack>> {
        let data = std::fs::read(path)?;
        let mut file = File::open(path)?;
        let top = read_top_boxes(&mut file, data.len() as u64).context("верхние боксы")?;
        let moov_box = exactly_one(&top, b"moov").context("выбор moov")?;
        let moov = &data[moov_box.offset as usize..(moov_box.offset + moov_box.size) as usize];
        let moov_body = moov_payload(moov).context("payload moov")?;
        let movie_scale = movie_timescale(moov_body).context("шкала фильма")?;
        let mut result = Vec::new();
        let moov_children = parse_boxes(moov_body, 0, moov_body.len()).context("дети moov")?;
        for box_ref in moov_children {
            if box_ref.kind != *b"trak" {
                continue;
            }
            let trak_bytes = &moov_body[box_ref.start..box_ref.end];
            let children = parse_boxes(trak_bytes, 8, trak_bytes.len())
                .context("дети trak")?
                .into_iter()
                .map(|child| String::from_utf8_lossy(&child.kind).to_string())
                .collect::<Vec<_>>();
            let track = parse_track(moov_body, box_ref, movie_scale)
                .with_context(|| format!("не разобрана дорожка, дети: {children:?}"))?;
            let sync_samples = track
                .sync
                .iter()
                .map(|sample| (*sample + 1) as u32)
                .collect();
            let mut first = [0u8; 9];
            let mut input = File::open(path)?;
            input.seek(SeekFrom::Start(track.offsets[0]))?;
            let first_len = (track.sizes[0] as usize).min(first.len());
            input.read_exact(&mut first[..first_len])?;
            result.push(InspectedTrack {
                sample_count: track.sizes.len(),
                sync_samples,
                first_payload_byte: if track.video { first[8] } else { 0 },
            });
        }
        Ok(result)
    }
}
