//! Кодировщик H.264 на NVENC.
//!
//! ## Порядок работы
//!
//! 1. `OpenEncodeSessionEx` — сеанс на устройстве Direct3D 11.
//! 2. `GetEncodePresetConfigEx` — разумная конфигурация по умолчанию.
//! 3. Правка конфигурации под нужный битрейт и частоту кадров.
//! 4. `InitializeEncoder`, затем буферы кадра и вывода.
//! 5. Для каждого кадра: `LockInputBuffer`, копирование, `UnlockInputBuffer`,
//!    `EncodePicture`.
//! 6. Вывод: `LockBitstream` с признаком «не ждать», пока он даёт данные.
//!
//! ## Задержка
//!
//! Кодировщик работает с опережением: `EncodePicture` может попросить ещё
//! кадров, а данные появляются позже. Поэтому вывод читается отдельным
//! циклом, и пустой результат — обычное дело, а не ошибка.
//!
//! ## Конфигурация
//!
//! Своя конфигурация в `InitializeParams::encode_config` не передаётся:
//! драйвер берёт настройки пресета сам. Пресет проверен на практике, а любая
//! ошибка в поле проявилась бы здесь, в самом начале, и ломала бы запись
//! целиком вместо того, чтобы портить качество.
//!
//! ## Преобразование кадра
//!
//! Захват экрана отдаёт BGRA, NVENC принимает плоский YUV 4:2:0. Приведение
//! выполняется на процессоре: при 1920×1080 это около миллиона пикселей,
//! что незаметно на фоне копирования кадра из видеопамяти.

use std::ffi::c_void;
use std::ptr;

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::nvenc::{self, Api};
use crate::encoder::{Codec, EncodeParams, Packet, VideoEncoder};

/// `NV_ENC_CODEC_H264_GUID` — `{6BC82762-4E63-4CA4-AA85-1E50F321F6BF}`.
const CODEC_H264: [u8; 16] = [
    0x62, 0x27, 0xc8, 0x6b, 0x63, 0x4e, 0xa4, 0x4c, 0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf,
];

/// `NV_ENC_H264_PROFILE_HIGH_GUID`.
const PROFILE_HIGH: [u8; 16] = [
    0x09, 0xc3, 0xcb, 0xe7, 0x7a, 0x4f, 0x89, 0x4b, 0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10,
];

/// `NV_ENC_H264_PROFILE_HIGH_444_GUID` — профиль с полной цветностью.
///
/// Каждый пиксель хранится целиком: цвета не теряются на полях, но файл
/// получается заметно больше, а старые проигрыватели такой поток не понимают.
const PROFILE_HIGH_444: [u8; 16] = [
    0xcb, 0x63, 0xc6, 0x7a, 0x98, 0xa5, 0x60, 0x49, 0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52,
];

/// `NV_ENC_CODEC_HEVC_GUID` — `{790CDC88-4522-4D7B-9425-BDA9975F7603}`.
const CODEC_HEVC: [u8; 16] = [
    0x88, 0xdc, 0x0c, 0x79, 0x22, 0x45, 0x7b, 0x4d, 0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03,
];

/// `NV_ENC_CODEC_AV1_GUID` — `{0A352289-0AA7-4759-862D-5D15CD16D254}`.
const CODEC_AV1: [u8; 16] = [
    0x89, 0x22, 0x35, 0x0a, 0xa7, 0x0a, 0x59, 0x47, 0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54,
];

/// `NV_ENC_HEVC_PROFILE_MAIN_GUID` — профиль HEVC 8 бит 4:2:0.
const PROFILE_HEVC_MAIN: [u8; 16] = [
    0x9a, 0xc3, 0x14, 0xb5, 0x5b, 0xb5, 0xfa, 0x40, 0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec,
];

/// `NV_ENC_HEVC_PROFILE_MAIN10_GUID` — профиль HEVC 10 бит 4:2:0.
const PROFILE_HEVC_MAIN10: [u8; 16] = [
    0x6c, 0x2b, 0x4d, 0xfa, 0x5b, 0x3a, 0x1a, 0x41, 0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5,
];

/// `NV_ENC_AV1_PROFILE_MAIN_GUID` — профиль AV1 8 бит 4:2:0.
const PROFILE_AV1_MAIN: [u8; 16] = [
    0xf5, 0x39, 0x2a, 0x5f, 0x4e, 0xf1, 0x95, 0x4f, 0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97,
];

/// `NV_ENC_PRESET_P1_GUID` — самый быстрый пресет.
///
/// Выбран не только по скорости: начиная с третьего пресета в режиме высокого
/// качества драйвер сам включает B-кадры, а они задерживают вывод на несколько
/// кадров. Для записи экрана важнее отзывчивость, чем выигрыш в сжатии.
const PRESET_P1: [u8; 16] = [
    0x3e, 0x8d, 0x0a, 0xfc, 0xf8, 0x45, 0xf8, 0x4c, 0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf,
];

/// Размер выходного буфера.
///
/// С запасом: кодировщик не выдаст больше размера кадра, но при B-кадрах в
/// буфере может оказаться сразу несколько кадров.
const BITSTREAM_BUFFER_SIZE: u32 = 4 * 1024 * 1024;

// Значения перечислений из заголовков SDK.

/// `NV_ENC_BUFFER_FORMAT_IYUV` — плоский YUV 4:2:0: сначала яркость, потом
/// отдельно синяя и красная половины.
pub const BUFFER_FORMAT_IYUV: i32 = 0x0000_0100;
/// `NV_ENC_BUFFER_FORMAT_NV12` — полу-плоский YUV 4:2:0: яркость, затем
/// чередующиеся синий и красный.
pub const BUFFER_FORMAT_NV12: i32 = 0x0000_0001;
/// `NV_ENC_BUFFER_FORMAT_ARGB` — упакованный BGRA.
///
/// Раскладка байтов совпадает с тем, что отдаёт захват экрана, поэтому
/// кадр можно отдать кодировщику прямо из видеопамяти, без преобразования.
pub const BUFFER_FORMAT_ARGB: i32 = 0x0100_0000;
/// `NV_ENC_CAPS_SUPPORT_10BIT_ENCODE`.
const CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
// `NV_ENC_MEMORY_HEAP_AUTOSELECT`.
const MEMORY_HEAP_AUTOSELECT: i32 = 0;
// `NV_ENC_PIC_TYPE_P`.
const PIC_TYPE_P: i32 = 0;
/// `NV_ENC_PIC_TYPE_IDR` — кадр, с которого начинается декодирование.
const PIC_TYPE_IDR: i32 = 3;
// `NV_ENC_PIC_STRUCT_FRAME`.
const PIC_STRUCT_FRAME: i32 = 1;
/// `NV_ENC_PIC_FLAG_OUTPUT_SPSPPS` — писать SPS и PPS в каждый IDR.
const PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
/// `NV_ENC_PIC_FLAG_EOS` — конец потока.
const PIC_FLAG_EOS: u32 = 0x8;
/// `NV_ENC_ERR_NEED_MORE_INPUT` — кодек просит ещё кадров.
const NO_DATA_YET: i32 = 17;
/// `NV_ENC_ERR_ENCODER_BUSY` — кодировщик занят.
const ENCODER_BUSY: i32 = 18;

/// Вывода ещё просто нет — это не отказ.
///
/// «Нужны ещё данные» и «кодировщик занят» — обычные состояния опроса.
/// Всё остальное — настоящая ошибка, и о ней надо сказать, иначе запись
/// молча останется пустой.
fn is_no_data_yet(status: i32) -> bool {
    matches!(status, NO_DATA_YET | ENCODER_BUSY)
}
// `NV_ENC_MULTI_PASS_DISABLED`.
const MULTI_PASS_DISABLED: i32 = 0;
// `NV_ENC_QP_MAP_DISABLED`.
const QP_MAP_DISABLED: i32 = 0;
// `NV_ENC_LOOKAHEAD_LEVEL_AUTOSELECT`.
const LOOKAHEAD_LEVEL_AUTOSELECT: i32 = 15;
// `NV_ENC_MV_PRECISION_DEFAULT`.
const MV_PRECISION_DEFAULT: i32 = 0;
// `NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME`.
const FRAME_FIELD_MODE_FRAME: i32 = 1;
/// `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY` — запись важнее вещания в реальном времени.
const TUNING_INFO_ULTRA_LOW_LATENCY: i32 = 3;
/// Бесконечный GOP: ключевые кадры расставляются внутри кодировщика.
const INFINITE_GOP: u32 = 0xffff_ffff;
/// Секунда в сотых долях микросекунды — единица отметок времени.
const FRAME_DURATION_100NS: u64 = 10_000_000;

/// Начало `NV_ENC_PIC_PARAMS_H264` в буфере `codec_pic_params`.
///
/// Раскладка сверена с полями структуры в `nvEncodeAPI.h` SDK 13.1:
/// `displayPOCSyntax`, `reserved3`, `refPicFlag`, `colourPlaneId`. На
/// little-endian x64 первый `u64` содержит первые два `u32`, второй — последние
/// два. Поэтому `refPicFlag=1` — это `1`, а не `1 << 32`.
///
/// В комментарии к `NvEncEncodePicture` того же заголовка ещё упоминается
/// `frameNumSyntax`, которого в структуре уже нет. Проверка на RTX 4050
/// (драйвер 617.42, SDK API 13.1) подтвердила поле `refPicFlag`: при нулевом
/// значении все P-кадры становятся IDR, при единице — IDR только на границах
/// GOP. `reserved3` намеренно остаётся нулём.
///
/// B-кадров нет, поэтому каждый кадр опорный. POC начинается заново в каждом
/// GOP, как и нумерация кадров H.264 после IDR.
fn h264_codec_pic_params(frame_index: u32, gop_length: u32) -> [u64; 2] {
    [u64::from(frame_index % gop_length), 1]
}

/// Параметры VUI: `NV_ENC_CONFIG_H264_VUI_PARAMETERS`.
///
/// Оставляются пустыми: без VUI плеер берёт параметры из контейнера, а лишние
/// поля в SPS только расходуют место.
#[repr(C)]
#[derive(Clone, Copy)]
struct VuiParameters {
    overscan_info_present_flag: u32,
    overscan_info: u32,
    video_signal_type_present_flag: u32,
    video_format: i32,
    video_full_range_flag: u32,
    colour_description_present_flag: u32,
    colour_primaries: i32,
    transfer_characteristics: i32,
    colour_matrix: i32,
    chroma_sample_location_flag: u32,
    chroma_sample_location_top: u32,
    chroma_sample_location_bot: u32,
    bitstream_restriction_flag: u32,
    timing_info_present_flag: u32,
    num_unit_in_ticks: u32,
    time_scale: u32,
    reserved: [u32; 12],
}

impl Default for VuiParameters {
    fn default() -> Self {
        Self {
            overscan_info_present_flag: 0,
            overscan_info: 0,
            video_signal_type_present_flag: 0,
            video_format: 0,
            video_full_range_flag: 0,
            colour_description_present_flag: 0,
            colour_primaries: 0,
            transfer_characteristics: 0,
            colour_matrix: 0,
            chroma_sample_location_flag: 0,
            chroma_sample_location_top: 0,
            chroma_sample_location_bot: 0,
            bitstream_restriction_flag: 0,
            timing_info_present_flag: 0,
            num_unit_in_ticks: 0,
            time_scale: 0,
            reserved: [0; 12],
        }
    }
}

/// Конфигурация H.264: `NV_ENC_CONFIG_H264`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConfigH264 {
    /// Флаги и зарезервированные биты, упакованные в одно слово.
    bitfields: u32,
    level: u32,
    idr_period: u32,
    separate_colour_plane_flag: u32,
    disable_deblocking_filter_idc: u32,
    num_temporal_layers: u32,
    sps_id: u32,
    pps_id: u32,

    adaptive_transform_mode: i32,
    fmo_mode: i32,
    bdirect_mode: i32,
    entropy_coding_mode: i32,
    stereo_mode: i32,

    intra_refresh_period: u32,
    intra_refresh_cnt: u32,
    max_num_ref_frames: u32,
    slice_mode: u32,
    slice_mode_data: u32,

    vui: VuiParameters,

    ltr_num_frames: u32,
    ltr_trust_mode: u32,
    chroma_format_idc: u32,
    max_temporal_layers: u32,

    use_bframes_as_ref: i32,
    num_ref_l0: i32,
    num_ref_l1: i32,
    output_bit_depth: i32,
    input_bit_depth: i32,
    tf_level: i32,

    reserved1: [u32; 264],
    reserved2: [*mut c_void; 64],
}

impl Default for ConfigH264 {
    fn default() -> Self {
        Self {
            bitfields: 0,
            // Уровень выбирает драйвер: угадывать уровень под разрешение
            // рискованнее, чем позволить решить ему.
            level: 0,
            idr_period: 0,
            separate_colour_plane_flag: 0,
            disable_deblocking_filter_idc: 0,
            num_temporal_layers: 0,
            // Идентификаторы наборов нулевые — такие же, как у драйвера по
            // умолчанию. Другие значения драйвер не согласует.
            sps_id: 0,
            pps_id: 0,
            adaptive_transform_mode: 0,
            fmo_mode: 0,
            bdirect_mode: 0,
            entropy_coding_mode: 0,
            stereo_mode: 0,
            intra_refresh_period: 0,
            intra_refresh_cnt: 0,
            max_num_ref_frames: 0,
            // Весь кадр одним срезом: меньше накладных расходов.
            slice_mode: 0,
            slice_mode_data: 0,
            vui: VuiParameters::default(),
            ltr_num_frames: 0,
            ltr_trust_mode: 0,
            // 4:2:0 — единственный формат, который понимает любой плеер.
            chroma_format_idc: 1,
            max_temporal_layers: 0,
            use_bframes_as_ref: 0,
            num_ref_l0: 0,
            num_ref_l1: 0,
            output_bit_depth: 0,
            input_bit_depth: 0,
            tf_level: 0,
            reserved1: [0; 264],
            reserved2: [ptr::null_mut(); 64],
        }
    }
}

/// Конфигурация HEVC: `NV_ENC_CONFIG_HEVC`.
///
/// Раскладка из `nvEncodeAPI.h`. В отличие от H.264, `chromaFormatIDC`
/// здесь — двухбитное поле внутри общего слова флагов (биты 9–10).
#[repr(C)]
#[derive(Clone, Copy)]
struct ConfigHevc {
    level: u32,
    tier: u32,
    min_cu_size: i32,
    max_cu_size: i32,
    /// Флаги; `chromaFormatIDC` занимает биты 9–10.
    bitfields: u32,
    idr_period: u32,
    intra_refresh_period: u32,
    intra_refresh_cnt: u32,
    max_num_ref_frames_in_dpb: u32,
    ltr_num_frames: u32,
    vps_id: u32,
    sps_id: u32,
    pps_id: u32,
    slice_mode: u32,
    slice_mode_data: u32,
    max_temporal_layers_minus1: u32,
    vui: VuiParameters,
    ltr_trust_mode: u32,
    use_bframes_as_ref: i32,
    num_ref_l0: i32,
    num_ref_l1: i32,
    tf_level: i32,
    disable_deblocking_filter_idc: u32,
    output_bit_depth: i32,
    input_bit_depth: i32,
    num_temporal_layers: u32,
    num_views: u32,
    reserved1: [u32; 208],
    reserved2: [*mut c_void; 64],
}

impl Default for ConfigHevc {
    fn default() -> Self {
        Self {
            level: 0,
            tier: 0,
            min_cu_size: 0,
            max_cu_size: 0,
            // chromaFormatIDC = 1 (4:2:0) в битах 9–10.
            bitfields: 1 << 9,
            idr_period: 0,
            intra_refresh_period: 0,
            intra_refresh_cnt: 0,
            max_num_ref_frames_in_dpb: 0,
            ltr_num_frames: 0,
            vps_id: 0,
            sps_id: 0,
            pps_id: 0,
            slice_mode: 0,
            slice_mode_data: 0,
            max_temporal_layers_minus1: 0,
            vui: VuiParameters::default(),
            ltr_trust_mode: 0,
            use_bframes_as_ref: 0,
            num_ref_l0: 0,
            num_ref_l1: 0,
            tf_level: 0,
            disable_deblocking_filter_idc: 0,
            output_bit_depth: 0,
            input_bit_depth: 0,
            num_temporal_layers: 0,
            num_views: 0,
            reserved1: [0; 208],
            reserved2: [ptr::null_mut(); 64],
        }
    }
}

/// Конфигурация AV1: `NV_ENC_CONFIG_AV1`.
///
/// Указатели на тайлы и зерно плёнки чередуются с целыми полями:
/// `#[repr(C)]` сам расставляет выравнивание, как в заголовке SDK.
/// `chromaFormatIDC` — биты 7–8 общего слова флагов.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConfigAv1 {
    level: u32,
    tier: u32,
    min_part_size: i32,
    max_part_size: i32,
    /// Флаги; `chromaFormatIDC` занимает биты 7–8.
    bitfields: u32,
    idr_period: u32,
    intra_refresh_period: u32,
    intra_refresh_cnt: u32,
    max_num_ref_frames_in_dpb: u32,
    num_tile_columns: u32,
    num_tile_rows: u32,
    reserved2: u32,
    tile_widths: *mut u32,
    tile_heights: *mut u32,
    max_temporal_layers_minus1: u32,
    color_primaries: i32,
    transfer_characteristics: i32,
    matrix_coefficients: i32,
    color_range: u32,
    chroma_sample_position: u32,
    use_bframes_as_ref: i32,
    film_grain_params: *mut c_void,
    num_fwd_refs: i32,
    num_bwd_refs: i32,
    output_bit_depth: i32,
    input_bit_depth: i32,
    ltr_num_frames: u32,
    num_temporal_layers: u32,
    tf_level: i32,
    reserved1: [u32; 230],
    reserved3: [*mut c_void; 62],
}

impl Default for ConfigAv1 {
    fn default() -> Self {
        Self {
            level: 0,
            tier: 0,
            min_part_size: 0,
            max_part_size: 0,
            // chromaFormatIDC = 1 (4:2:0) в битах 7–8.
            bitfields: 1 << 7,
            idr_period: 0,
            intra_refresh_period: 0,
            intra_refresh_cnt: 0,
            max_num_ref_frames_in_dpb: 0,
            num_tile_columns: 0,
            num_tile_rows: 0,
            reserved2: 0,
            tile_widths: ptr::null_mut(),
            tile_heights: ptr::null_mut(),
            max_temporal_layers_minus1: 0,
            color_primaries: 0,
            transfer_characteristics: 0,
            matrix_coefficients: 0,
            color_range: 0,
            chroma_sample_position: 0,
            use_bframes_as_ref: 0,
            film_grain_params: ptr::null_mut(),
            num_fwd_refs: 0,
            num_bwd_refs: 0,
            output_bit_depth: 0,
            input_bit_depth: 0,
            ltr_num_frames: 0,
            num_temporal_layers: 0,
            tf_level: 0,
            reserved1: [0; 230],
            reserved3: [ptr::null_mut(); 62],
        }
    }
}

/// Объединение конфигураций кодеков: `NV_ENC_CODEC_CONFIG`.
///
/// Размер объединения задаёт самый большой член — H.264 (1792 байта),
/// поэтому добавление HEVC и AV1 не меняет раскладку `NV_ENC_CONFIG`.
#[repr(C)]
#[derive(Clone, Copy)]
union CodecConfig {
    h264: ConfigH264,
    hevc: ConfigHevc,
    av1: ConfigAv1,
}

impl CodecConfig {
    /// Нулевая конфигурация под выбранный кодек.
    fn new(codec: crate::encoder::Codec) -> Self {
        match codec {
            crate::encoder::Codec::H264 => Self {
                h264: ConfigH264::default(),
            },
            crate::encoder::Codec::Hevc => Self {
                hevc: ConfigHevc::default(),
            },
            crate::encoder::Codec::Av1 => Self {
                av1: ConfigAv1::default(),
            },
        }
    }
}

/// Квантизатор: `NV_ENC_QP`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Qp {
    qp_inter_p: u32,
    qp_inter_b: u32,
    qp_intra: u32,
}

/// Параметры управления потоком: `NV_ENC_RC_PARAMS`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RcParams {
    version: u32,
    rate_control_mode: i32,
    const_qp: Qp,
    average_bit_rate: u32,
    max_bit_rate: u32,
    vbv_buffer_size: u32,
    vbv_initial_delay: u32,
    /// Флаги и битовые поля, упакованные в одно слово.
    bitfields: u32,
    min_qp: Qp,
    max_qp: Qp,
    initial_rc_qp: Qp,
    temporallayer_idx_mask: u32,
    temporal_layer_qp: [u8; 8],
    target_quality: u8,
    target_quality_lsb: u8,
    lookahead_depth: u16,
    low_delay_key_frame_scale: u8,
    y_dc_qp_index_offset: i8,
    u_dc_qp_index_offset: i8,
    v_dc_qp_index_offset: i8,
    qp_map_mode: i32,
    multi_pass: i32,
    alpha_layer_bitrate_ratio: u32,
    cb_qp_index_offset: i8,
    cr_qp_index_offset: i8,
    reserved2: u16,
    lookahead_level: i32,
    view_bitrate_ratios: [u8; 7],
    reserved3: u8,
    reserved1: u32,
}

/// Основная конфигурация кодировщика: `NV_ENC_CONFIG`.
#[repr(C)]
struct Config {
    version: u32,
    profile_guid: [u8; 16],
    gop_length: u32,
    frame_interval_p: i32,
    mono_chrome_encoding: u32,
    frame_field_mode: i32,
    mv_precision: i32,
    rc_params: RcParams,
    codec_config: CodecConfig,
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}

/// Параметры создания входного буфера: `NV_ENC_CREATE_INPUT_BUFFER`.
#[repr(C)]
struct CreateInputBuffer {
    version: u32,
    width: u32,
    height: u32,
    memory_heap: i32,
    buffer_fmt: i32,
    reserved: u32,
    input_buffer: *mut c_void,
    sys_mem_buffer: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 63],
}

/// Параметры создания выходного буфера: `NV_ENC_CREATE_BITSTREAM_BUFFER`.
#[repr(C)]
struct CreateBitstreamBuffer {
    version: u32,
    size: u32,
    memory_heap: i32,
    reserved: u32,
    bitstream_buffer: *mut c_void,
    bitstream_buffer_ptr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}

/// Параметры кодирования кадра: `NV_ENC_PIC_PARAMS`.
#[repr(C)]
struct PicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    input_pitch: u32,
    encode_pic_flags: u32,
    frame_idx: u32,
    input_time_stamp: u64,
    input_duration: u64,
    input_buffer: *mut c_void,
    output_bitstream: *mut c_void,
    completion_event: *mut c_void,
    buffer_fmt: i32,
    picture_struct: i32,
    picture_type: i32,
    /// Место под структуры параметров конкретного кодака.
    ///
    /// Объединение `NV_ENC_CODEC_PIC_PARAMS` выровнено по восьми байтам и
    /// крупнее любого своего члена, поэтому здесь выровненный буфер.
    ///
    /// Размер взят с запасом, и это безопасно именно потому, что все поля
    /// после объединения заполняются нулями: драйвер прочитает на своих
    /// смещениях нули из этого запаса — ровно то, что и требовалось. Наоборот,
    /// если бы буфер был меньше настоящего, драйвер писал бы за его конец.
    /// Раскладку задавать вручную опаснее, чем оставить её с запасом.
    codec_pic_params: [u64; 256],
    me_hint_counts_per_block: [u32; 8],
    me_external_hints: *mut c_void,
    reserved2: [u32; 7],
    reserved5: [*mut c_void; 2],
    qp_delta_map: *mut i8,
    qp_delta_map_size: u32,
    reserved_bit_fields: u32,
    me_hint_ref_pic_dist: [u16; 2],
    diff_pic_num_hint: i32,
    alpha_buffer: *mut c_void,
    me_external_sb_hints: *mut c_void,
    me_sb_hints_count: u32,
    state_buffer_idx: u32,
    output_recon_buffer: *mut c_void,
    reserved3: [u32; 284],
    reserved6: [*mut c_void; 57],
}

/// Параметры чтения закодированного: `NV_ENC_LOCK_BITSTREAM`.
///
/// Буфер вывода передаётся **в** структуре, а содержимое и его размер
/// приходят **обратно**.
#[repr(C)]
struct LockBitstream {
    version: u32,
    /// Бит 0 — не ждать, бит 1 — long-term reference, бит 2 — статистика.
    bitfields: u32,
    /// Буфер, который читаем: из `NvEncCreateBitstreamBuffer`.
    output_bitstream: *mut c_void,
    slice_offsets: *mut u32,
    frame_idx: u32,
    hw_encode_status: u32,
    num_slices: u32,
    bitstream_size_in_bytes: u32,
    output_time_stamp: u64,
    output_duration: u64,
    bitstream_buffer_ptr: *mut c_void,
    picture_type: i32,
    picture_struct: i32,
    frame_avg_qp: u32,
    frame_satd: u32,
    ltr_frame_idx: u32,
    ltr_frame_bitmap: u32,
    temporal_id: u32,
    intra_mb_count: u32,
    inter_mb_count: u32,
    average_mv_x: i32,
    average_mv_y: i32,
    alpha_layer_size_in_bytes: u32,
    output_stats_ptr_size: u32,
    reserved: u32,
    output_stats_ptr: *mut c_void,
    frame_idx_display: u32,
    reserved1: [u32; 219],
    reserved2: [*mut c_void; 63],
    reserved_internal: [u32; 8],
}

/// Параметры блокировки входного буфера: `NV_ENC_LOCK_INPUT_BUFFER`.
///
/// Буфер передаётся **в** структуре, а данные и шаг строки приходят **обратно**.
/// Драйвер сообщает не только сам буфер, но и адрес данных и шаг строки.
/// Шаг может отличаться от ширины кадра, поэтому писать в буфер, считая
/// соседние пиксели соседними байтами, нельзя.
#[repr(C)]
struct LockInputBuffer {
    version: u32,
    /// Бит 0 — не ждать; остальные зарезервированы.
    bitfields: u32,
    input_buffer: *mut c_void,
    /// Адрес начала данных в памяти: сюда и пишется кадр.
    buffer_data_ptr: *mut c_void,
    /// Шаг строки в байтах.
    pitch: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 64],
}

/// Параметры получения SPS и PPS: `NV_ENC_SEQUENCE_PARAM_PAYLOAD`.
#[repr(C)]
struct SequenceParams {
    version: u32,
    in_buffer_size: u32,
    sps_id: u32,
    pps_id: u32,
    /// Буфер, в который драйвер пишет параметры.
    sps_pps_buffer: *mut u8,
    /// Куда драйвер пишет, сколько байт он записал.
    out_sps_pps_payload_size: *mut u32,
    reserved: [u32; 250],
    reserved2: [*mut c_void; 64],
}

/// Параметры инициализации кодировщика: `NV_ENC_INITIALIZE_PARAMS`.
#[repr(C)]
struct InitializeParams {
    version: u32,
    encode_guid: [u8; 16],
    preset_guid: [u8; 16],
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    enable_encode_async: u32,
    enable_ptd: u32,
    /// Флаги и битовые поля, упакованные в одно слово.
    bitfields: u32,
    priv_data_size: u32,
    reserved: u32,
    priv_data: *mut c_void,
    encode_config: *mut Config,
    max_encode_width: u32,
    max_encode_height: u32,
    max_me_hint_counts_per_block: [u32; 8],
    tuning_info: i32,
    buffer_format: i32,
    num_state_buffers: u32,
    output_stats_level: i32,
    reserved1: [u32; 284],
    reserved2: [*mut c_void; 64],
}

/// Конфигурация пресета: `NV_ENC_PRESET_CONFIG`.
#[repr(C)]
struct PresetConfig {
    version: u32,
    reserved: u32,
    preset_cfg: Config,
    reserved1: [u32; 256],
    reserved2: [*mut c_void; 64],
}

/// Кодировщик H.264 на NVENC.
///
/// ## Кольцо буферов
///
/// Кодировщик работает конвейером: кадр кодируется, пока предыдущий читается.
/// Для этого нужны несколько выходных буферов и несколько входных, и они
/// используются по кругу. С одним буфером кодировщик не может вести себя
/// так, как задумано, и выдача заканчивается ошибкой.
pub struct NvEncoder {
    api: &'static Api,
    session: *mut c_void,
    /// Сбой оставил состояние драйверных ресурсов неопределённым.
    ///
    /// Такой кодировщик больше не используется, а `Drop` намеренно оставляет
    /// ресурсы жить, чтобы не освобождать их за драйвером.
    poisoned: bool,
    /// Откуда берутся кадры.
    input: Input,
    /// Слоты GPU-кольца, которые сейчас отображены в NVENC.
    ///
    /// У CPU-пути все элементы остаются `false`: входные буферы блокируются
    /// и освобождаются внутри одного вызова кодирования.
    mapped_slots: Vec<bool>,
    /// Буферы вывода, по кругу.
    bitstream_buffers: Vec<*mut c_void>,
    /// События завершения: по одному на каждый слот кольца.
    events: Vec<windows::Win32::Foundation::HANDLE>,
    /// Сколько кадров ещё можно отправить до чтения вывода.
    output_delay: u32,
    /// Сколько кадров отправлено.
    to_send: u32,
    /// Сколько кадров прочитано.
    got: u32,
    params: EncodeParams,
    /// SPS и PPS с длинами в начале — для заголовка MP4.
    headers: Vec<u8>,
    /// Номер следующего кадра.
    frame_index: u32,
    /// Пакеты, ждущие выдачи.
    ready: Vec<Packet>,
}

/// Откуда кодировщик берёт кадры.
enum Input {
    /// Из памяти процессора: кадр копируется на CPU и там же преобразуется.
    ///
    /// Проще, но дороже: каждое преобразование — это миллион вычислений на
    /// кадр, и видеокарта каждый раз ждёт процессор.
    Cpu {
        /// Буферы кадра, по кругу.
        buffers: Vec<*mut c_void>,
    },
    /// Из видеопамяти: кадр копируется на видеокарте и кодируется оттуда.
    ///
    /// Так кадр вообще не покидает видеокарту: нет копирования в процессор,
    /// нет преобразования на процессоре и нет остановки видеокарты.
    Gpu {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        /// Свои текстуры, по кругу: текстуру захвата отдавать кодировщику
        /// нельзя, пул может переиспользовать её под следующий кадр.
        textures: Vec<ID3D11Texture2D>,
        /// Зарегистрированные в кодировщике текстуры.
        registered: Vec<*mut c_void>,
    },
}

impl NvEncoder {
    /// Создаёт кодировщик на устройстве Direct3D 11.
    ///
    /// Кадры берутся из памяти процессора: для этого есть [`NvEncoder::new_gpu`].
    pub fn new(params: EncodeParams, device: *mut c_void) -> Result<Self> {
        Self::create(params, device, None)
    }

    /// Создаёт кодировщик, берущий кадры прямо из видеопамяти.
    ///
    /// Так кадр не покидает видеокарту: копирования в процессор и
    /// преобразования на процессоре нет вовсе, а значит нет и остановки
    /// видеокарты на каждом кадре. Для записи экрана это разница между
    /// «идёт без пропусков» и «идёт, если повезёт».
    ///
    /// `device` и `context` должны принадлежать устройству, из которого
    /// приходят кадры: копирование между устройствами не работает.
    pub fn new_gpu(
        params: EncodeParams,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        Self::create(
            params,
            device.as_raw() as *mut c_void,
            Some((device.clone(), context.clone())),
        )
    }

    /// Общая часть конструкторов: открывает сеанс и готовит кольцо буферов.
    fn create(
        params: EncodeParams,
        device: *mut c_void,
        gpu: Option<(ID3D11Device, ID3D11DeviceContext)>,
    ) -> Result<Self> {
        let mut params = params.even();
        if gpu.is_some() {
            // GPU-текстуры регистрируются как BGRA (NV_ENC_BUFFER_FORMAT_ARGB).
            params.buffer_format = BUFFER_FORMAT_ARGB;
        }
        if let Some(problem) = params.problem() {
            anyhow::bail!("параметры кодирования не годятся: {problem}");
        }
        if device.is_null() {
            anyhow::bail!("устройство не передано");
        }

        let api = Api::load()?;
        let (session, status) = api.open_session(device);
        if session.is_null() {
            anyhow::bail!("NVENC не открыл сеанс: {}", nvenc::status_name(status));
        }

        // Сессия открыта: с этого момента освобождать её нужно в `Drop`,
        // даже если дальнейшая настройка не удалась.
        let mut encoder = Self {
            api,
            session,
            poisoned: false,
            input: match gpu {
                Some((device, context)) => Input::Gpu {
                    device,
                    context,
                    textures: Vec::new(),
                    registered: Vec::new(),
                },
                None => Input::Cpu {
                    buffers: Vec::new(),
                },
            },
            mapped_slots: Vec::new(),
            bitstream_buffers: Vec::new(),
            events: Vec::new(),
            output_delay: 0,
            to_send: 0,
            got: 0,
            params: params.clone(),
            headers: Vec::new(),
            frame_index: 0,
            ready: Vec::new(),
        };

        encoder.initialize(&params)?;
        encoder.create_buffers(&params)?;
        encoder.read_sequence_params();
        Ok(encoder)
    }

    /// Запрещает повторно использовать кодировщик после неопределённого сбоя.
    fn ensure_usable(&self) -> Result<()> {
        if self.poisoned {
            anyhow::bail!(
                "NVENC: кодировщик отравлен ошибкой драйвера; дальнейшее использование запрещено"
            );
        }
        Ok(())
    }

    /// Конфигурация по пресету с последующей правкой под наши нужды.
    fn initialize(&mut self, params: &EncodeParams) -> Result<()> {
        // Кодек и профиль выбираются настройкой. Полная цветность (4:4:4)
        // есть только у H.264; HEVC и AV1 пишутся в обычном 4:2:0.
        let (codec_guid, profile_guid) = match params.codec {
            Codec::H264 => (
                CODEC_H264,
                if params.full_color {
                    PROFILE_HIGH_444
                } else {
                    PROFILE_HIGH
                },
            ),
            Codec::Hevc => (
                CODEC_HEVC,
                if params.ten_bit {
                    PROFILE_HEVC_MAIN10
                } else {
                    PROFILE_HEVC_MAIN
                },
            ),
            Codec::Av1 => (CODEC_AV1, PROFILE_AV1_MAIN),
        };
        if params.ten_bit {
            // SAFETY: сессия жива, GUID кодека остаётся действительным на время вызова.
            let supported = unsafe {
                self.api.encode_cap(
                    self.session,
                    codec_guid.as_ptr(),
                    CAPS_SUPPORT_10BIT_ENCODE,
                )
            };
            match supported {
                Ok(1) => {}
                Ok(_) => anyhow::bail!("NVENC не поддерживает 10-битное кодирование"),
                Err(detail) => anyhow::bail!("NVENC не поддерживает 10-битное кодирование: {detail}"),
            }
        }

        let mut preset = PresetConfig {
            version: nvenc::NV_ENC_PRESET_CONFIG_VER,
            reserved: 0,
            preset_cfg: Config {
                version: nvenc::NV_ENC_CONFIG_VER,
                profile_guid,
                gop_length: INFINITE_GOP,
                frame_interval_p: 1,
                mono_chrome_encoding: 0,
                frame_field_mode: FRAME_FIELD_MODE_FRAME,
                mv_precision: MV_PRECISION_DEFAULT,
                rc_params: RcParams::default(),
                codec_config: CodecConfig::new(params.codec),
                reserved: [0; 278],
                reserved2: [ptr::null_mut(); 64],
            },
            reserved1: [0; 256],
            reserved2: [ptr::null_mut(); 64],
        };

        // Пресет даёт разумные значения по умолчанию; своими руками
        // перечислять их — значит ошибаться в каждом поле.
        // SAFETY: структура полностью инициализирована версией и нулём.
        let status = unsafe {
            self.api.get_preset_config(
                self.session,
                codec_guid.as_ptr(),
                PRESET_P1.as_ptr(),
                TUNING_INFO_ULTRA_LOW_LATENCY,
                (&mut preset as *mut PresetConfig).cast(),
            )
        };
        if status != nvenc::NV_ENC_SUCCESS {
            anyhow::bail!(
                "NVENC не вернул конфигурацию пресета: {}",
                nvenc::status_name(status)
            );
        }

        let config = &mut preset.preset_cfg;
        config.profile_guid = profile_guid;
        let gop_length = params.fps.max(1) * params.keyframe_seconds.max(1);
        if params.codec == Codec::H264 {
            config.gop_length = gop_length;
            // Без B-кадров: они задерживают вывод на несколько кадров, а для
            // «момента» важнее отзывчивость, чем выигрыш в сжатии.
            config.frame_interval_p = 1;
            config.mono_chrome_encoding = 0;
            config.frame_field_mode = FRAME_FIELD_MODE_FRAME;
            config.mv_precision = MV_PRECISION_DEFAULT;

            let rc = &mut config.rc_params;
            rc.version = nvenc::NV_ENC_RC_PARAMS_VER;
            // Пресет приносит свои биты: опережение, адаптивное квантование и
            // прочее. Оставлять часть из них — значит получить настройку, у
            // которой включено то, чему мы задали нулевое значение. Поэтому
            // биты сбрасываются целиком, а нужное включается осознанно.
            rc.bitfields = 0;
            // Режим распределения бит выбирает пользователь: «качество» —
            // переменный битрейт, «размер» — постоянный.
            rc.rate_control_mode = params.rate_control;
            rc.average_bit_rate = params.bitrate_bps();
            // Верхняя граница: даже в режиме «качество» минута сложной сцены
            // не должна раздуть файл на полгигабайта.
            rc.max_bit_rate = params.bitrate_bps() * 2;
            // Запас по буферу: чем больше, тем ровнее битрейт, но тем позже
            // кодировщик реагирует на смену сложности картинки.
            rc.vbv_buffer_size = params.bitrate_bps() / std::cmp::max(1, params.fps) * 2;
            rc.vbv_initial_delay = rc.vbv_buffer_size;
            rc.multi_pass = MULTI_PASS_DISABLED;
            rc.qp_map_mode = QP_MAP_DISABLED;
            rc.lookahead_level = LOOKAHEAD_LEVEL_AUTOSELECT;

            // Опережение выключено: оно задерживает вывод на столько кадров,
            // на сколько задан глубиной, а «момент» должен появляться сразу.
            rc.lookahead_depth = 0;
        } else {
            // HEVC и AV1: пресет уже задаёт корректные для кодека биты
            // управления потоком и точность движения. Сбрасывать их целиком
            // (как для H.264) нельзя — драйвер отвергает такую конфигурацию.
            // Меняем только то, что зависит от настроек пользователя.
            config.gop_length = gop_length;
            // Без B-кадров: задержка вывода важнее выигрыша в сжатии.
            config.frame_interval_p = 1;
            let rc = &mut config.rc_params;
            rc.version = nvenc::NV_ENC_RC_PARAMS_VER;
            rc.rate_control_mode = params.rate_control;
            rc.average_bit_rate = params.bitrate_bps();
            rc.max_bit_rate = params.bitrate_bps() * 2;
            rc.vbv_buffer_size = params.bitrate_bps() / std::cmp::max(1, params.fps) * 2;
            rc.vbv_initial_delay = rc.vbv_buffer_size;
            rc.lookahead_depth = 0;
        }

        // Правки под кодек. Доступ к полю объединения небезопасен сам по
        // себе, но здесь выбран именно тот член, который соответствует
        // кодеку сеанса, и структура жива до конца настройки.
        // SAFETY: член объединения выбран по params.codec; конфигурация
        // инициализирована пресетом и живёт до конца функции.
        unsafe {
            match params.codec {
                Codec::H264 => {
                    let h264 = &mut config.codec_config.h264;
                    h264.chroma_format_idc = 1; // 4:2:0
                    h264.level = 0; // выбирает драйвер
                    h264.idr_period = gop_length;
                    h264.slice_mode = 0;
                    h264.slice_mode_data = 0;
                    h264.sps_id = 0;
                    h264.pps_id = 0;
                    h264.max_num_ref_frames = 0;
                    h264.vui = VuiParameters::default();
                }
                Codec::Hevc => {
                    // Пресет уже отдаёт готовую конфигурацию HEVC с
                    // корректными идентификаторами наборов и размером DPB.
                    // Вручную эти поля не трогаем: нулевые значения драйвер
                    // HEVC отвергает уже на кодировании кадра.
                    let hevc = &mut config.codec_config.hevc;
                    hevc.idr_period = gop_length;
                    hevc.output_bit_depth = if params.ten_bit { 10 } else { 8 };
                    hevc.input_bit_depth = 8;
                }
                Codec::Av1 => {
                    // Как и HEVC: конфигурацию AV1 целиком берём из пресета,
                    // но период IDR задаём явно для сохранения «моментов».
                    let av1 = &mut config.codec_config.av1;
                    av1.idr_period = gop_length;
                    av1.output_bit_depth = if params.ten_bit { 10 } else { 8 };
                    av1.input_bit_depth = 8;
                }
            }
        }

        let init = InitializeParams {
            version: nvenc::NV_ENC_INITIALIZE_PARAMS_VER,
            encode_guid: codec_guid,
            preset_guid: PRESET_P1,
            encode_width: params.width,
            encode_height: params.height,
            dar_width: params.width,
            dar_height: params.height,
            frame_rate_num: params.fps,
            frame_rate_den: 1,
            // Асинхронный режим: кодировщик работает сам и сигналит событием.
            // Без него кадр приходится забирать сразу, и конвейер не
            // складывается.
            enable_encode_async: 0,
            // H.264: тип кадра задаём явно через pictureType, поэтому PTD
            // выключен. FORCEIDR в этом режиме не применяется: SDK разрешает
            // этот флаг только при PTD=1. HEVC и AV1 по-прежнему используют PTD.
            enable_ptd: if params.codec == Codec::H264 { 0 } else { 1 },
            bitfields: 0,
            priv_data_size: 0,
            reserved: 0,
            priv_data: ptr::null_mut(),
            // Конфигурация передаётся всегда: кодировщик без неё берёт
            // настройки сам, и тогда структура кадров получается случайной.
            encode_config: &mut preset.preset_cfg,
            max_encode_width: params.width,
            max_encode_height: params.height,
            max_me_hint_counts_per_block: [0; 8],
            tuning_info: TUNING_INFO_ULTRA_LOW_LATENCY,
            buffer_format: params.buffer_format,
            num_state_buffers: 0,
            output_stats_level: 0,
            reserved1: [0; 284],
            reserved2: [ptr::null_mut(); 64],
        };

        // SAFETY: сессия открыта, структура полностью заполнена.
        let status = unsafe {
            self.api
                .initialize(self.session, (&init as *const InitializeParams).cast())
        };
        if status != nvenc::NV_ENC_SUCCESS {
            // SAFETY: сессия открыта и ещё не закрыта.
            let detail = unsafe { self.api.last_error(self.session) }.unwrap_or_default();
            anyhow::bail!(
                "NVENC не инициализировал кодировщик ({}): {}",
                nvenc::status_name(status),
                detail.trim()
            );
        }

        Ok(())
    }

    /// Выделяет кольцо входных и выходных буферов и события завершения.
    ///
    /// Размер кольца считается так же, как в эталонном образце NVIDIA:
    /// интервал между кадрами плюс глубина опережения плюс запас. Запас
    /// нужен, чтобы кодировщик успевал кодировать, пока предыдущий кадр
    /// читается.
    fn create_buffers(&mut self, params: &EncodeParams) -> Result<()> {
        const EXTRA_OUTPUT_DELAY: u32 = 3;

        let depth = params.fps.max(1) / 30 + EXTRA_OUTPUT_DELAY;
        let count = depth.max(2) as usize;
        self.output_delay = count as u32 - 1;
        self.mapped_slots = vec![false; count];

        for index in 0..count {
            // Событие завершения: кодировщик сигналит его, когда кадр готов.
            let event = create_event();
            let mut params_event = nvenc::EventParams::new(event.0 as *mut c_void);
            // SAFETY: сессия инициализирована, структура заполнена.
            let status = unsafe {
                self.api.register_async_event(
                    self.session,
                    (&mut params_event as *mut nvenc::EventParams).cast(),
                )
            };
            if status != nvenc::NV_ENC_SUCCESS {
                anyhow::bail!("NVENC не принял событие: {}", nvenc::status_name(status));
            }
            self.events.push(event);

            match &mut self.input {
                Input::Cpu { buffers } => {
                    let mut input = CreateInputBuffer {
                        version: nvenc::NV_ENC_CREATE_INPUT_BUFFER_VER,
                        width: params.width,
                        height: params.height,
                        memory_heap: MEMORY_HEAP_AUTOSELECT,
                        buffer_fmt: params.buffer_format,
                        reserved: 0,
                        input_buffer: ptr::null_mut(),
                        sys_mem_buffer: ptr::null_mut(),
                        reserved1: [0; 58],
                        reserved2: [ptr::null_mut(); 63],
                    };
                    // SAFETY: сессия инициализирована, структура полностью заполнена.
                    let status = unsafe {
                        self.api.create_input_buffer(
                            self.session,
                            (&mut input as *mut CreateInputBuffer).cast(),
                        )
                    };
                    if status != nvenc::NV_ENC_SUCCESS || input.input_buffer.is_null() {
                        anyhow::bail!(
                            "не удалось выделить буфер кадра: {}",
                            nvenc::status_name(status)
                        );
                    }

                    // Формат стоит уточнить у драйвера: так иначе несовместимость
                    // обнаружилась бы позже и совсем не там, где её вызвали. Ответ
                    // драйвера здесь совещательный — некоторые его версии отвечают на
                    // такой вопрос отказом, работая при этом исправно.
                    if index == 0 {
                        // SAFETY: сессия инициализирована, буфер получен от неё.
                        let formats =
                            unsafe { self.api.input_formats(self.session, input.input_buffer) };
                        match formats {
                            Ok(formats) if !formats.contains(&(params.buffer_format as u32)) => {
                                let list: Vec<String> =
                                    formats.iter().map(|f| format!("{f:#x}")).collect();
                                tracing::warn!(
                                    поддерживаемые = %list.join(", "),
                                    "NVENC не называет выбранный формат кадра среди поддерживаемых"
                                );
                            }
                            Ok(_) => {}
                            Err(problem) => {
                                tracing::debug!(%problem, "NVENC не назвал поддерживаемые форматы кадра");
                            }
                        }
                    }

                    buffers.push(input.input_buffer);
                }
                Input::Gpu {
                    device,
                    textures,
                    registered,
                    ..
                } => {
                    // Своя текстура на каждый слот кольца. Формат — тот же
                    // BGRA, что и у кадра захвата: тогда копирование идёт без
                    // преобразования, а NVENC принимает такой формат напрямую.
                    let texture = create_gpu_texture(device, params.width, params.height)?;

                    let mut registration = nvenc::RegisterResource::new(
                        texture.as_raw() as *mut c_void,
                        params.width,
                        params.height,
                        params.width * 4,
                        BUFFER_FORMAT_ARGB as u32,
                    );
                    // SAFETY: сессия инициализирована, структура заполнена.
                    let status = unsafe {
                        self.api.register_resource(
                            self.session,
                            (&mut registration as *mut nvenc::RegisterResource).cast(),
                        )
                    };
                    if status != nvenc::NV_ENC_SUCCESS {
                        anyhow::bail!(
                            "NVENC не принял текстуру видеокарты: {}",
                            nvenc::status_name(status)
                        );
                    }

                    textures.push(texture);
                    registered.push(registration.registered_resource);
                }
            }

            let mut bitstream = CreateBitstreamBuffer {
                version: nvenc::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
                size: BITSTREAM_BUFFER_SIZE,
                memory_heap: MEMORY_HEAP_AUTOSELECT,
                reserved: 0,
                bitstream_buffer: ptr::null_mut(),
                bitstream_buffer_ptr: ptr::null_mut(),
                reserved1: [0; 58],
                reserved2: [ptr::null_mut(); 64],
            };
            // SAFETY: см. выше.
            let status = unsafe {
                self.api.create_bitstream_buffer(
                    self.session,
                    (&mut bitstream as *mut CreateBitstreamBuffer).cast(),
                )
            };
            if status != nvenc::NV_ENC_SUCCESS || bitstream.bitstream_buffer.is_null() {
                anyhow::bail!(
                    "не удалось выделить выходной буфер: {}",
                    nvenc::status_name(status)
                );
            }
            self.bitstream_buffers.push(bitstream.bitstream_buffer);
        }

        tracing::debug!(count, "NVENC: кольцо буферов создано");
        Ok(())
    }

    /// Пробует получить SPS и PPS отдельным вызовом.
    ///
    /// Буфер для параметров даёт программа: драйвер пишет в него сам, но
    /// только если буфер предоставлен. С пустым указателем он отвечает
    /// отказом, и параметры пришлось бы вытаскивать из первого кадра.
    fn read_sequence_params(&mut self) {
        // Запас сверх `NV_MAX_SEQ_HDR_LEN`: драйвер пишет ровно столько,
        // сколько нужно, но проверка размера у него жёстче.
        let mut buffer = vec![0u8; nvenc::NV_MAX_SEQ_HDR_LEN as usize * 2];
        let mut size = 0u32;

        let mut payload = SequenceParams {
            version: nvenc::NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER,
            in_buffer_size: buffer.len() as u32,
            sps_id: 0,
            pps_id: 0,
            sps_pps_buffer: buffer.as_mut_ptr(),
            out_sps_pps_payload_size: &mut size,
            reserved: [0; 250],
            reserved2: [ptr::null_mut(); 64],
        };

        // SAFETY: сессия инициализирована, структура заполнена.
        let status = unsafe {
            self.api
                .get_sequence_params(self.session, (&mut payload as *mut SequenceParams).cast())
        };

        if status != nvenc::NV_ENC_SUCCESS {
            tracing::debug!(status, "NVENC не отдал параметры потока отдельным вызовом");
            return;
        }

        let size = size as usize;
        if size > 0 && size <= buffer.len() {
            // SAFETY: драйвер записал в буфер ровно `size` байт.
            let data = unsafe { std::slice::from_raw_parts(buffer.as_ptr(), size) };
            // Параметры приходят в формате Annex B, а для MP4 нужны
            // NAL-единицы с длиной впереди.
            match split_annexb(data, self.params.codec) {
                Some((headers, _)) => self.headers = headers,
                None => self.headers = data.to_vec(),
            }
        }
    }

    /// Забирает готовые кадры.
    ///
    /// Порядок строго тот же, в котором кадры отправлялись: кодировщик
    /// освобождает буфер по кругу, и чтение не по порядку сбивает его.
    fn drain(&mut self) -> Result<()> {
        // Пока в кольце есть кадры, до которых дошла очередь.
        while self.got + self.output_delay < self.to_send {
            let slot = (self.got % self.events.len() as u32) as usize;

            let mut lock = LockBitstream {
                version: nvenc::NV_ENC_LOCK_BITSTREAM_VER,
                // Ждать готовности кадра: с кольцом буферов кодировщик
                // успевает готовить следующие кадры, пока мы читаем этот.
                bitfields: 0,
                output_bitstream: self.bitstream_buffers[slot],
                slice_offsets: ptr::null_mut(),
                frame_idx: 0,
                hw_encode_status: 0,
                num_slices: 0,
                bitstream_size_in_bytes: 0,
                output_time_stamp: 0,
                output_duration: 0,
                bitstream_buffer_ptr: ptr::null_mut(),
                picture_type: PIC_TYPE_P,
                picture_struct: PIC_STRUCT_FRAME,
                frame_avg_qp: 0,
                frame_satd: 0,
                ltr_frame_idx: 0,
                ltr_frame_bitmap: 0,
                temporal_id: 0,
                intra_mb_count: 0,
                inter_mb_count: 0,
                average_mv_x: 0,
                average_mv_y: 0,
                alpha_layer_size_in_bytes: 0,
                output_stats_ptr_size: 0,
                reserved: 0,
                output_stats_ptr: ptr::null_mut(),
                frame_idx_display: 0,
                reserved1: [0; 219],
                reserved2: [ptr::null_mut(); 63],
                reserved_internal: [0; 8],
            };

            // SAFETY: структура полностью заполнена, сессия жива.
            let status = unsafe {
                self.api
                    .lock_bitstream(self.session, (&mut lock as *mut LockBitstream).cast())
            };
            if status != nvenc::NV_ENC_SUCCESS {
                if !is_no_data_yet(status) {
                    // Молча проглотить такое нельзя: иначе запись молча
                    // осталась бы пустой, и причину было бы не найти.
                    // SAFETY: сессия открыта и ещё не закрыта.
                    let detail = unsafe { self.api.last_error(self.session) }.unwrap_or_default();
                    anyhow::bail!(
                        "NVENC не отдал кадр ({} №{status}, кадр {}, слот {slot}): {detail}",
                        nvenc::status_name(status),
                        self.got
                    );
                }
                break;
            }

            let size = lock.bitstream_size_in_bytes as usize;
            if size > 0 && !lock.bitstream_buffer_ptr.is_null() {
                // SAFETY: драйвер только что указал буфер и его размер.
                let data = unsafe {
                    std::slice::from_raw_parts(lock.bitstream_buffer_ptr as *const u8, size)
                };

                // Первый кадр несёт SPS и PPS в начале потока. Параметры
                // нужны для заголовка файла, картинка — для самой записи.
                let raw: Vec<u8> = if self.headers.is_empty() {
                    match split_annexb(data, self.params.codec) {
                        Some((headers, picture)) => {
                            self.headers = headers;
                            picture
                        }
                        None => data.to_vec(),
                    }
                } else {
                    data.to_vec()
                };

                // Дальше поток идёт с длинами: так его понимает контейнер.
                // AV1 отдаёт кадры уже в формате OBU — стартовых кодов
                // Annex B там нет, и преобразование только опустошило бы
                // пакет. Для AV1 берём данные как есть.
                let picture = match self.params.codec {
                    Codec::Av1 => raw,
                    _ => annexb_to_length_prefixed(&raw),
                };

                if !picture.is_empty() {
                    self.ready.push(Packet {
                        data: picture,
                        keyframe: lock.picture_type == PIC_TYPE_IDR,
                        pts_100ns: lock.output_time_stamp,
                    });
                }
            }

            // Буфер возвращается в любом случае, иначе кодировщик встанет.
            // SAFETY: сессия жива, выходной буфер заблокирован для чтения.
            let status = unsafe {
                self.api
                    .unlock_bitstream(self.session, lock.output_bitstream)
            };
            if let Err(error) = ensure_bitstream_unlocked(status) {
                self.poisoned = true;
                tracing::error!(slot, status, error = %nvenc::status_name(status), "NVENC не разблокировал битстрим");
                return Err(error);
            }

            // Текстура кадра освобождается тоже: пока она отображена,
            // кодировщик не сможет взять этот слот под следующий кадр.
            if let Input::Gpu { registered, .. } = &self.input {
                if self.mapped_slots[slot] {
                    let mut map = nvenc::MapInputResource::new(registered[slot]);
                    // SAFETY: сессия жива, ресурс зарегистрирован и отображён.
                    let status = unsafe {
                        self.api.unmap_input_resource(
                            self.session,
                            (&mut map as *mut nvenc::MapInputResource).cast(),
                        )
                    };
                    if status != nvenc::NV_ENC_SUCCESS {
                        // Слот остаётся отображённым, а повторное использование
                        // кодировщика небезопасно. Кадр не считается прочитанным.
                        self.poisoned = true;
                        tracing::error!(
                            slot,
                            status,
                            error = %nvenc::status_name(status),
                            "NVENC не освободил отображение GPU-текстуры при выводе"
                        );
                        anyhow::bail!(
                            "NVENC не освободил отображение GPU-текстуры при выводе (слот {slot}): {}",
                            nvenc::status_name(status)
                        );
                    }
                    self.mapped_slots[slot] = false;
                }
            }

            self.got += 1;
        }

        Ok(())
    }

    /// Отправляет кадр кодировщику.
    ///
    /// `input_buffer` — откуда кодировщик возьмёт кадр: для пути с
    /// процессора это заблокированный буфер, для пути с видеокарты —
    /// отображённая текстура.
    fn encode_slot(
        &mut self,
        slot: usize,
        input_buffer: *mut c_void,
        pitch: u32,
        pts_100ns: u64,
    ) -> Result<Vec<Packet>> {
        let width = self.params.width;
        let height = self.params.height;
        // Первый кадр и каждая граница GOP H.264 обязаны быть IDR:
        // иначе «момент» может начаться с P-кадра без опорных данных.
        let gop_length = self.params.fps.max(1) * self.params.keyframe_seconds.max(1);
        let keyframe = self.frame_index == 0
            || (self.params.codec == Codec::H264 && self.frame_index % gop_length == 0);
        let mut codec_pic_params = [0u64; 256];
        if self.params.codec == Codec::H264 {
            // При PTD=0 H.264 требует displayPOCSyntax и refPicFlag.
            codec_pic_params[..2]
                .copy_from_slice(&h264_codec_pic_params(self.frame_index, gop_length));
        }

        let pic = PicParams {
            version: nvenc::NV_ENC_PIC_PARAMS_VER,
            input_width: width,
            input_height: height,
            // Шаг строки: он может быть шире кадра, и если сообщить ширину,
            // кодировщик прочтёт строки со сдвигом.
            input_pitch: pitch,
            // SPS/PPS нужны на каждом IDR. Сам тип IDR/P задаётся явно в
            // pictureType, потому что FORCEIDR при PTD=0 не применяется.
            encode_pic_flags: PIC_FLAG_OUTPUT_SPSPPS,
            frame_idx: self.frame_index,
            input_time_stamp: pts_100ns,
            // Длительность кадра нужна кодировщику для учёта темпа: без неё
            // управление потоком не знает, сколько времени занимает кадр,
            // и кадр не отдаётся.
            input_duration: FRAME_DURATION_100NS / u64::from(self.params.fps.max(1)),
            input_buffer,
            output_bitstream: self.bitstream_buffers[slot],
            // Событие, по которому станет ясно, что кадр готов.
            completion_event: self.events[slot].0 as *mut c_void,
            buffer_fmt: self.params.buffer_format,
            picture_struct: PIC_STRUCT_FRAME,
            picture_type: if keyframe { PIC_TYPE_IDR } else { PIC_TYPE_P },
            codec_pic_params,
            me_hint_counts_per_block: [0; 8],
            me_external_hints: ptr::null_mut(),
            reserved2: [0; 7],
            reserved5: [ptr::null_mut(); 2],
            qp_delta_map: ptr::null_mut(),
            qp_delta_map_size: 0,
            reserved_bit_fields: 0,
            me_hint_ref_pic_dist: [0; 2],
            diff_pic_num_hint: 0,
            alpha_buffer: ptr::null_mut(),
            me_external_sb_hints: ptr::null_mut(),
            me_sb_hints_count: 0,
            state_buffer_idx: 0,
            output_recon_buffer: ptr::null_mut(),
            reserved3: [0; 284],
            reserved6: [ptr::null_mut(); 57],
        };

        // SAFETY: кадр загружен в буфер, выходной буфер выделен.
        let status = unsafe {
            self.api
                .encode_picture(self.session, (&pic as *const PicParams).cast())
        };
        if status != nvenc::NV_ENC_SUCCESS && !nvenc::is_need_more_input(status) {
            anyhow::bail!(
                "NVENC отказался кодировать кадр: {}",
                nvenc::status_name(status)
            );
        }

        self.frame_index = self.frame_index.wrapping_add(1);
        self.to_send = self.to_send.wrapping_add(1);
        self.drain()?;
        Ok(std::mem::take(&mut self.ready))
    }

    /// Кодирует кадр, взятый прямо из видеопамяти.
    ///
    /// Кадр копируется на видеокарте в собственную текстуру кодировщика и
    /// читается оттуда. Ни копирования в процессор, ни преобразования на
    /// процессоре — значит, нет и остановки видеокарты на каждом кадре.
    ///
    /// Копировать приходится потому, что текстуру захвата отдавать
    /// кодировщику нельзя: пул может переиспользовать её под следующий кадр
    /// прямо во время кодирования.
    pub fn encode_texture(
        &mut self,
        source: &ID3D11Texture2D,
        pts_100ns: u64,
    ) -> Result<Vec<Packet>> {
        self.ensure_usable()?;

        let (width, height) = {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: указатель — на живую переменную.
            unsafe { source.GetDesc(&mut desc) };
            (desc.Width, desc.Height)
        };

        if width != self.params.width || height != self.params.height {
            anyhow::bail!(
                "кадр {width}×{height} не совпадает с размером кодирования {}×{}",
                self.params.width,
                self.params.height
            );
        }

        self.ready.clear();

        let Input::Gpu {
            context,
            textures,
            registered,
            ..
        } = &mut self.input
        else {
            anyhow::bail!("кодировщик работает с кадрами из памяти процессора");
        };

        // Слот кольца: свой у каждого кадра.
        let slot = (self.to_send % textures.len() as u32) as usize;

        // Копирование на видеокарте: та же операция, что и раньше, но целиком
        // в памяти видеокарты, без всякой синхронизации с процессором.
        // SAFETY: обе текстуры одного устройства и одного формата.
        unsafe {
            context.CopyResource(&textures[slot], source);
        }

        // Текстура отображается для кодирования: кодировщик читает её прямо
        // из видеопамяти.
        let mut map = nvenc::MapInputResource::new(registered[slot]);
        // SAFETY: сессия инициализирована, ресурс зарегистрирован.
        let status = unsafe {
            self.api.map_input_resource(
                self.session,
                (&mut map as *mut nvenc::MapInputResource).cast(),
            )
        };
        if status != nvenc::NV_ENC_SUCCESS {
            anyhow::bail!(
                "не удалось отдать текстуру кодировщику: {}",
                nvenc::status_name(status)
            );
        }
        self.mapped_slots[slot] = true;

        let mapped = map.mapped_resource();
        let result = self.encode_slot(slot, mapped, width * 4, pts_100ns);
        if result.is_err() {
            // После отображения любой отказ оставляет слот занятым: следующая
            // попытка не должна копировать в него новый кадр.
            self.poisoned = true;
        }
        result
    }
}

impl VideoEncoder for NvEncoder {
    /// Кодирует кадр из памяти процессора.
    ///
    /// Нужен запасным путём: когда видеокарта недоступна или правки цвета
    /// делаются на процессоре.
    fn encode(&mut self, bgr: &[u8], pts_100ns: u64) -> Result<Vec<Packet>> {
        self.ensure_usable()?;

        let width = self.params.width;
        let height = self.params.height;

        if bgr.len() < width as usize * height as usize * 4 {
            anyhow::bail!("кадр меньше ожидаемого размера");
        }

        let Input::Cpu { buffers } = &self.input else {
            anyhow::bail!("кодировщик работает с кадрами из видеопамяти");
        };

        self.ready.clear();

        // Слот кольца: свой у каждого кадра.
        let slot = (self.to_send % buffers.len() as u32) as usize;

        let mut lock = LockInputBuffer {
            version: nvenc::NV_ENC_LOCK_INPUT_BUFFER_VER,
            bitfields: 0,
            // Буфер, который блокируем: без него драйверу нечего
            // блокировать, и он молча ничего не вернёт.
            input_buffer: buffers[slot],
            buffer_data_ptr: ptr::null_mut(),
            pitch: 0,
            reserved1: [0; 251],
            reserved2: [ptr::null_mut(); 64],
        };
        // SAFETY: буфер выделен кодировщиком под кадр заданного размера.
        let status = unsafe {
            self.api
                .lock_input_buffer(self.session, (&mut lock as *mut LockInputBuffer).cast())
        };
        if status != nvenc::NV_ENC_SUCCESS {
            anyhow::bail!(
                "не удалось заблокировать буфер кадра: {}",
                nvenc::status_name(status)
            );
        }

        // Подготовка кадра остаётся в отдельной области: после успешной
        // блокировки любой её исход должен пройти через разблокировку буфера.
        let preparation = (|| -> Result<()> {
            if lock.buffer_data_ptr.is_null() {
                // Показать все поля: пустой указатель означает, что либо буфер не
                // создан, либо драйвер его не узнал — а это разные поломки.
                anyhow::bail!(
                    "NVENC вернул пустой буфер кадра (буфер {:p}, данные {:p}, шаг {})",
                    lock.input_buffer,
                    lock.buffer_data_ptr,
                    lock.pitch
                );
            }

            // Шаг строки может быть шире кадра: последние байты строки —
            // выравнивание, писать в них нельзя, а читать из них нечего.
            let pitch = lock.pitch;
            if pitch < width || (pitch - width) % 4 != 0 {
                anyhow::bail!("NVENC вернул непригодный шаг строки: {pitch}");
            }

            let plane = match self.params.buffer_format {
                BUFFER_FORMAT_NV12 => Plane::SemiPlanar,
                _ => Plane::Planar,
            };

            // SAFETY: буфер заблокирован кодировщиком под кадр ровно такого
            // размера, какой задан при инициализации.
            unsafe {
                bgra_to_yuv(
                    bgr,
                    width as usize,
                    height as usize,
                    pitch as usize,
                    lock.buffer_data_ptr as *mut u8,
                    plane,
                );
            }
            Ok(())
        })();

        // SAFETY: сессия жива, входной буфер заблокирован для записи.
        let status = unsafe {
            self.api
                .unlock_input_buffer(self.session, lock.input_buffer)
        };
        if status != nvenc::NV_ENC_SUCCESS {
            // Буфер может остаться заблокированным: разрушать его в `Drop`
            // нельзя, а следующий кадр нельзя писать в неизвестное состояние.
            self.poisoned = true;
            let unlock_error = anyhow::anyhow!(
                "не удалось вернуть буфер кадра: {}",
                nvenc::status_name(status)
            );
            return match preparation {
                Ok(()) => Err(unlock_error),
                // В сообщении остаются обе причины: и ошибка подготовки,
                // и отказ разблокировки.
                Err(error) => Err(anyhow::anyhow!("{error}; {unlock_error}")),
            };
        }

        // При успешной разблокировке возвращаем исходную ошибку подготовки,
        // если она была, и только затем отправляем кадр кодировщику.
        preparation?;
        self.encode_slot(slot, lock.input_buffer, lock.pitch, pts_100ns)
    }
    /// Отправляет кадр кодировщику.
    ///
    /// `input_buffer` — откуда кодировщик возьмёт кадр: для пути с
    /// процессора это заблокированный буфер, для пути с видеокарты —
    fn headers(&self) -> Vec<u8> {
        self.headers.clone()
    }

    fn params(&self) -> &EncodeParams {
        &self.params
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        self.ensure_usable()?;

        self.ready.clear();

        // Метка конца потока: без неё кодировщик не отдаст последние кадры,
        // которые остались в кольце.
        let slot = (self.to_send % self.bitstream_buffers.len() as u32) as usize;

        // Метка указывает на те же буферы, что и следующий кадр: без них
        // кодировщик не знает, куда положить последний кадр, и тот остаётся
        // незавершённым.
        let (input_buffer, output_bitstream) = match &self.input {
            Input::Cpu { buffers } => (buffers[slot], self.bitstream_buffers[slot]),
            Input::Gpu { textures, .. } => (
                textures[slot].as_raw() as *mut c_void,
                self.bitstream_buffers[slot],
            ),
        };

        let pic = PicParams {
            version: nvenc::NV_ENC_PIC_PARAMS_VER,
            encode_pic_flags: PIC_FLAG_EOS,
            input_buffer,
            output_bitstream,
            completion_event: self.events[slot].0 as *mut c_void,
            ..zeroed_pic_params()
        };
        // SAFETY: структура заполнена, сеанс жив.
        let status = unsafe {
            self.api
                .encode_picture(self.session, (&pic as *const PicParams).cast())
        };
        if status != nvenc::NV_ENC_SUCCESS && !nvenc::is_need_more_input(status) {
            tracing::debug!(status, "NVENC не принял метку конца потока");
        }
        // Счётчик отправленных кадров не растёт: метка конца потока кадром
        // не является, иначе на выходе появится лишний пустой кадр.

        // Теперь ждать задержки не нужно: поток закрыт, и все оставшиеся
        // кадры можно забрать.
        let delay = self.output_delay;
        self.output_delay = 0;
        let result = self.drain();
        self.output_delay = delay;
        result?;

        Ok(std::mem::take(&mut self.ready))
    }
}

impl Drop for NvEncoder {
    fn drop(&mut self) {
        if self.poisoned {
            // Сеанс и его ресурсы намеренно остаются жить. GPU-текстуры нужны
            // все зарегистрированные: NVENC может ещё обращаться к любой из
            // них, а не только к той, что была отображена в момент сбоя.
            if let Input::Gpu { textures, .. } = &self.input {
                for texture in textures {
                    std::mem::forget(texture.clone());
                }
            }
            // Для CPU-пути состояние блокировки буферов неизвестно, поэтому
            // ни буферы, ни события, ни сеанс здесь не освобождаются.
            return;
        }

        // Сначала снимаем все отображения GPU-текстур: пока хоть одно остаётся,
        // уничтожать буферы, события или сеанс нельзя — драйвер может ещё
        // обращаться к отображённым ресурсам.
        if let Input::Gpu {
            textures,
            registered,
            ..
        } = &self.input
        {
            for (slot, mapped) in self.mapped_slots.iter_mut().enumerate() {
                if !*mapped {
                    continue;
                }
                let mut map = nvenc::MapInputResource::new(registered[slot]);
                // SAFETY: сессия ещё жива, ресурс зарегистрирован, а его
                // отображение отслеживается в mapped_slots.
                let status = unsafe {
                    self.api.unmap_input_resource(
                        self.session,
                        (&mut map as *mut nvenc::MapInputResource).cast(),
                    )
                };
                if status == nvenc::NV_ENC_SUCCESS {
                    *mapped = false;
                } else {
                    self.poisoned = true;
                    tracing::error!(
                        slot,
                        status,
                        error = %nvenc::status_name(status),
                        "NVENC не освободил отображение GPU-текстуры при Drop"
                    );
                    // Утекаем по одной COM-ссылке на каждую зарегистрированную
                    // текстуру и всю сессию с буферами и событиями.
                    for texture in textures {
                        std::mem::forget(texture.clone());
                    }
                    return;
                }
            }

            for (texture, resource) in textures.iter().zip(registered.iter()) {
                let mut registration = nvenc::RegisterResource::new(
                    texture.as_raw() as *mut c_void,
                    self.params.width,
                    self.params.height,
                    self.params.width * 4,
                    BUFFER_FORMAT_ARGB as u32,
                );
                registration.registered_resource = *resource;
                // SAFETY: сессия ещё жива, все отображения сняты,
                // структура заполнена.
                unsafe {
                    let _ = self.api.unregister_resource(
                        self.session,
                        (&mut registration as *mut nvenc::RegisterResource).cast(),
                    );
                }
            }
        }

        for buffer in &self.bitstream_buffers {
            if !buffer.is_null() {
                // SAFETY: сессия жива, выходной буфер получен от неё и не освобождён.
                let _ = unsafe { self.api.destroy_bitstream_buffer(self.session, *buffer) };
            }
        }

        if let Input::Cpu { buffers } = &self.input {
            for buffer in buffers {
                if !buffer.is_null() {
                    // SAFETY: сессия жива, входной буфер получен от неё,
                    // разблокирован и не используется.
                    let _ = unsafe { self.api.destroy_input_buffer(self.session, *buffer) };
                }
            }
        }

        // События снимаются с регистрации до закрытия сеанса: иначе
        // кодировщик попытается сигналить в закрытые дескрипторы.
        for event in &self.events {
            let mut params = nvenc::EventParams::new(event.0 as *mut c_void);
            // SAFETY: сессия ещё жива, структура заполнена.
            unsafe {
                let _ = self.api.unregister_async_event(
                    self.session,
                    (&mut params as *mut nvenc::EventParams).cast(),
                );
            }
            // SAFETY: дескриптор события наш, других ссылок на него нет.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(*event);
            }
        }

        if !self.session.is_null() {
            // SAFETY: все буферы, ресурсы и события освобождены, сессия ещё жива.
            let _ = unsafe { self.api.close_session(self.session) };
        }
    }
}

/// Переводит поток из Annex B в формат с длинами.
///
/// NVENC отдаёт NAL-единицы, разделённые префиксами `00 00 01`. Для контейнера
/// MP4 нужны единицы с длиной впереди: иначе файл невозможно разобрать, не
/// зная, где кончается одна единица и начинается другая.
fn annexb_to_length_prefixed(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0usize;

    while offset < data.len() {
        let Some((_, start)) = find_prefix(data, offset) else {
            break;
        };
        let end = find_prefix(data, start)
            .map(|(_, next)| next)
            .unwrap_or(data.len());
        let mut nal = &data[start..end];

        // Нули в конце единицы относятся уже к следующему префиксу.
        while nal.last() == Some(&0) {
            nal = &nal[..nal.len() - 1];
        }
        if nal.is_empty() {
            offset = end;
            continue;
        }

        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
        offset = end;
    }

    out
}

/// Чистая структура параметров кадра: нужна для метки конца потока, где
/// остальные поля не имеют значения.
fn zeroed_pic_params() -> PicParams {
    PicParams {
        version: nvenc::NV_ENC_PIC_PARAMS_VER,
        input_width: 0,
        input_height: 0,
        input_pitch: 0,
        encode_pic_flags: 0,
        frame_idx: 0,
        input_time_stamp: 0,
        input_duration: 0,
        input_buffer: ptr::null_mut(),
        output_bitstream: ptr::null_mut(),
        completion_event: ptr::null_mut(),
        buffer_fmt: 0,
        picture_struct: PIC_STRUCT_FRAME,
        picture_type: PIC_TYPE_P,
        codec_pic_params: [0; 256],
        me_hint_counts_per_block: [0; 8],
        me_external_hints: ptr::null_mut(),
        reserved2: [0; 7],
        reserved5: [ptr::null_mut(); 2],
        qp_delta_map: ptr::null_mut(),
        qp_delta_map_size: 0,
        reserved_bit_fields: 0,
        me_hint_ref_pic_dist: [0; 2],
        diff_pic_num_hint: 0,
        alpha_buffer: ptr::null_mut(),
        me_external_sb_hints: ptr::null_mut(),
        me_sb_hints_count: 0,
        state_buffer_idx: 0,
        output_recon_buffer: ptr::null_mut(),
        reserved3: [0; 284],
        reserved6: [ptr::null_mut(); 57],
    }
}

/// Создаёт текстуру видеокарты в формате BGRA.
///
/// Формат тот же, что у кадра захвата: тогда копирование идёт без
/// преобразования пикселей, а кодировщик принимает такую текстуру напрямую.
fn create_gpu_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            ..Default::default()
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    // SAFETY: описание заполнено, указатели — на живые переменные.
    unsafe {
        let mut texture: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .context("не удалось создать текстуру видеокарты")?;
        texture.context("устройство не вернуло текстуру")
    }
}

/// Создаёт событие Windows для ожидания готовности кадра.
/// Событие без ожидания: кодировщик просто сигналит его, когда кадр готов.
fn create_event() -> windows::Win32::Foundation::HANDLE {
    use windows::Win32::System::Threading::CreateEventW;

    // SAFETY: параметры — константы, возвращённый дескриптор используется
    // только для ожидания и закрытия.
    unsafe { CreateEventW(None, false, false, None).unwrap_or_default() }
}

/// Создаёт буфер кадра заданного размера и формата.
///
/// Отдельная функция, а не метод `NvEncoder`, потому что через такой буфер
/// драйвер ещё и спрашивает, какие форматы он принимает: для проверки
/// кодировщик собирать незачем.
///
/// # Safety
///
/// `session` должен быть ненулевым живым сеансом NVENC, готовым к созданию буфера.
pub unsafe fn create_input_buffer(
    api: &Api,
    session: *mut c_void,
    width: u32,
    height: u32,
    format: i32,
) -> Result<*mut c_void> {
    let mut input = CreateInputBuffer {
        version: nvenc::NV_ENC_CREATE_INPUT_BUFFER_VER,
        width,
        height,
        memory_heap: MEMORY_HEAP_AUTOSELECT,
        buffer_fmt: format,
        reserved: 0,
        input_buffer: ptr::null_mut(),
        sys_mem_buffer: ptr::null_mut(),
        reserved1: [0; 58],
        reserved2: [ptr::null_mut(); 63],
    };

    // SAFETY: вызывающий код гарантирует живой сеанс, структура полностью заполнена.
    let status =
        unsafe { api.create_input_buffer(session, (&mut input as *mut CreateInputBuffer).cast()) };
    if status != nvenc::NV_ENC_SUCCESS || input.input_buffer.is_null() {
        anyhow::bail!("NVENC не выдал буфер кадра: {}", nvenc::status_name(status));
    }
    Ok(input.input_buffer)
}

/// Тип NAL-единицы с параметрами кодирования.
const NAL_SPS: u8 = 7;
/// Тип NAL-единицы с параметрами кадра.
const NAL_PPS: u8 = 8;

fn ensure_bitstream_unlocked(status: nvenc::NvEncStatus) -> Result<()> {
    if status == nvenc::NV_ENC_SUCCESS {
        Ok(())
    } else {
        anyhow::bail!(
            "NVENC не разблокировал битстрим: {}",
            nvenc::status_name(status)
        )
    }
}

/// Отделяет SPS и PPS от первого кадра.
///
/// NVENC пишет поток в формате Annex B: NAL-единицы разделены префиксами
/// `00 00 01` или `00 00 00 01`. Для файла MP4 они должны идти с длинами
/// впереди, поэтому поток пересобирается: параметры — в заголовок, картинка
/// — обратно в кадр.
///
/// Возвращает `(параметры, кадр)` или `None`, если параметров в данных нет.
fn split_annexb(data: &[u8], codec: Codec) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut headers: Vec<u8> = Vec::new();
    let mut picture: Vec<u8> = Vec::new();
    let mut saw_params = false;

    // Начало текущей единицы: появляется вместе с первым префиксом.
    let mut body_start: Option<usize> = None;
    let mut scan = 0usize;

    while let Some((prefix_start, nal_start)) = find_prefix(data, scan) {
        // Предыдущая единица кончилась там, где начались нули префикса.
        if let Some(start) = body_start {
            classify(
                &data[start..prefix_start],
                codec,
                &mut headers,
                &mut picture,
                &mut saw_params,
            );
        }
        body_start = Some(nal_start);
        scan = nal_start;
    }

    // Последняя единица идёт до конца данных: за ней префикса уже нет.
    if let Some(start) = body_start {
        classify(
            &data[start..],
            codec,
            &mut headers,
            &mut picture,
            &mut saw_params,
        );
    }

    saw_params.then(|| (headers, picture))
}

/// Раскладывает единицу потока: параметры — в заголовок, остальное — в кадр.
///
/// Заголовок MP4 ждёт NAL-единицы с длиной впереди, а в потоке они идут без
/// неё, поэтому длина ставится здесь.
fn classify(
    nal: &[u8],
    codec: Codec,
    headers: &mut Vec<u8>,
    picture: &mut Vec<u8>,
    saw_params: &mut bool,
) {
    // Пустые единицы между соседними префиксами ничего не несут.
    if nal.is_empty() {
        return;
    }

    // Тип параметра зависит от кодека: у H.264 это SPS/PPS в младших битах
    // первого байта, у HEVC — VPS/SPS/PPS в битах 1–6.
    let is_param = match codec {
        Codec::Hevc => matches!((nal[0] >> 1) & 0x3f, 32 | 33 | 34),
        _ => matches!(nal[0] & 0x1f, NAL_SPS | NAL_PPS),
    };
    if is_param {
        *saw_params = true;
        headers.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        headers.extend_from_slice(nal);
    } else {
        // SEI и прочее в заголовок не идут: они остаются в кадре.
        picture.extend_from_slice(nal);
    }
}

/// Находит префикс NAL-единицы начиная с `from`.
///
/// Возвращает `(начало нулей префикса, начало самой единицы)`. Нули перед
/// `01` тоже принадлежат префиксу, поэтому граница единицы определяется по
/// ним: иначе префикс `00 00 00 01` нашёлся бы как `00 00 01`, граница
/// съехала бы влево и часть SPS попала бы в PPS.
fn find_prefix(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let mut prefix_start = i;
            while prefix_start > 0 && data[prefix_start - 1] == 0 {
                prefix_start -= 1;
            }
            return Some((prefix_start, i + 3));
        }
        i += 1;
    }
    None
}

/// Как разложены плоскости цветности в кадре.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Plane {
    /// IYUV: яркость, затем отдельно все синие, затем все красные.
    Planar,
    /// NV12: яркость, затем чередующиеся синий и красный.
    SemiPlanar,
}

/// Приводит кадр BGRA к YUV 4:2:0 нужного вида.
///
/// # Безопасность
///
/// `dst` должен указывать на буфер, где для каждой из `height` строк
/// отведено не меньше `pitch` байт.
pub unsafe fn bgra_to_yuv(
    bgr: &[u8],
    width: usize,
    height: usize,
    pitch: usize,
    dst: *mut u8,
    plane: Plane,
) {
    // Полуплоскости яркости, U и V идут подряд, каждая построчно.
    let luma_size = pitch * height;
    let chroma_width = width / 2;
    let chroma_height = height / 2;
    let chroma_pitch = pitch / 2;
    let u_offset = luma_size;
    // В полу-плоском виде синий и красный чередуются одним блоком.
    let v_offset = match plane {
        Plane::Planar => u_offset + chroma_pitch * chroma_height,
        Plane::SemiPlanar => u_offset,
    };

    for y in 0..height {
        // Строка кадра в выходном буфере: начало яркости.
        let out = dst.add(y * pitch);

        for x in 0..width {
            let src = (y * width + x) * 4;
            let b = bgr[src] as u32;
            let g = bgr[src + 1] as u32;
            let r = bgr[src + 2] as u32;

            // BT.601 в целых числах: коэффициенты в сумме дают ровно 256,
            // поэтому белый превращается в 255, а не в 219.
            let luma = (77 * r + 150 * g + 29 * b) >> 8;
            *out.add(x) = luma.min(255) as u8;
        }

        if chroma_height == 0 {
            continue;
        }

        // Строка цветности — с шагом вдвое меньше: соседние пиксели
        // усредняются попарно и по вертикали.
        let cy = y / 2;
        let u_row = dst.add(u_offset + cy * chroma_pitch);
        let v_row = match plane {
            Plane::Planar => dst.add(v_offset + cy * chroma_pitch),
            Plane::SemiPlanar => u_row,
        };

        for cx in 0..chroma_width {
            let top = (y * width + cx * 2) * 4;
            let bottom = ((y + 1).min(height - 1) * width + cx * 2) * 4;

            let sum_b =
                bgr[top] as u32 + bgr[top + 4] as u32 + bgr[bottom] as u32 + bgr[bottom + 4] as u32;
            let sum_g = bgr[top + 1] as u32
                + bgr[top + 5] as u32
                + bgr[bottom + 1] as u32
                + bgr[bottom + 5] as u32;
            let sum_r = bgr[top + 2] as u32
                + bgr[top + 6] as u32
                + bgr[bottom + 2] as u32
                + bgr[bottom + 6] as u32;

            // Коэффициенты записаны в порядке R, G, B — как в формуле
            // BT.601, а не в порядке буфера кадра. Сдвиг вправо на 8 делит
            // на 256.
            let cb =
                ((-43i64 * sum_r as i64 - 85 * sum_g as i64 + 128 * sum_b as i64 + 128) >> 8) + 128;
            let cr =
                ((128i64 * sum_r as i64 - 107 * sum_g as i64 - 21 * sum_b as i64 + 128) >> 8) + 128;

            *u_row.add(cx) = cb.clamp(0, 255) as u8;
            match plane {
                Plane::Planar => *v_row.add(cx) = cr.clamp(0, 255) as u8,
                Plane::SemiPlanar => *v_row.add(cx * 2 + 1) = cr.clamp(0, 255) as u8,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `refPicFlag` занимает младшие 32 бита второго `u64`, POC сбрасывается
    /// на границе GOP, а зарезервированные поля остаются нулевыми.
    #[test]
    fn h264_codec_pic_params_match_sdk_layout() {
        let cases = [
            (0, 4, [0, 1]),
            (1, 4, [1, 1]),
            (3, 4, [3, 1]),
            (4, 4, [0, 1]),
            (7, 4, [3, 1]),
            (8, 4, [0, 1]),
            (11, 4, [3, 1]),
            (5, 6, [5, 1]),
            (6, 6, [0, 1]),
        ];
        for (frame_index, gop_length, expected) in cases {
            assert_eq!(
                h264_codec_pic_params(frame_index, gop_length),
                expected,
                "кадр {frame_index}, GOP {gop_length}"
            );
        }
    }

    /// Размеры структур обязаны совпадать с заголовками SDK.
    ///
    /// Это главная страховка привязки: ошибка в числе зарезервированных мест
    /// означала бы, что драйвер пишет данные мимо структуры, и это проявилось
    /// бы повреждением памяти, а не отказом. Числа выверены по `nvEncodeAPI.h`
    /// версии 13.1 и должны совпадать с раскладкой C.
    #[test]
    fn размеры_структур_совпадают_с_sdk() {
        let cases: [(usize, &str); 11] = [
            (1792, "NV_ENC_CONFIG_H264"),
            (1792, "NV_ENC_CODEC_CONFIG"),
            (3584, "NV_ENC_CONFIG"),
            (5128, "NV_ENC_PRESET_CONFIG"),
            (1800, "NV_ENC_INITIALIZE_PARAMS"),
            (776, "NV_ENC_CREATE_INPUT_BUFFER"),
            (776, "NV_ENC_CREATE_BITSTREAM_BUFFER"),
            (1544, "NV_ENC_LOCK_INPUT_BUFFER"),
            (1544, "NV_ENC_LOCK_BITSTREAM"),
            (1544, "NV_ENC_SEQUENCE_PARAM_PAYLOAD"),
            (128, "NV_ENC_RC_PARAMS"),
        ];

        for (expected, name) in cases {
            let actual = match name {
                "NV_ENC_CONFIG_H264" => size_of::<ConfigH264>(),
                "NV_ENC_CODEC_CONFIG" => size_of::<CodecConfig>(),
                "NV_ENC_CONFIG" => size_of::<Config>(),
                "NV_ENC_PRESET_CONFIG" => size_of::<PresetConfig>(),
                "NV_ENC_INITIALIZE_PARAMS" => size_of::<InitializeParams>(),
                "NV_ENC_CREATE_INPUT_BUFFER" => size_of::<CreateInputBuffer>(),
                "NV_ENC_CREATE_BITSTREAM_BUFFER" => size_of::<CreateBitstreamBuffer>(),
                "NV_ENC_LOCK_INPUT_BUFFER" => size_of::<LockInputBuffer>(),
                "NV_ENC_LOCK_BITSTREAM" => size_of::<LockBitstream>(),
                "NV_ENC_SEQUENCE_PARAM_PAYLOAD" => size_of::<SequenceParams>(),
                _ => size_of::<RcParams>(),
            };
            assert_eq!(actual, expected, "размер {name} разошёлся с заголовком");
        }
    }
    ///
    /// Раскладка важнее сигнатур: ошибка в числе зарезервированных мест
    /// означала бы, что драйвер запишет данные мимо структуры.
    #[test]
    fn размеры_структур_разумны() {
        for size in [
            size_of::<ConfigH264>(),
            size_of::<Config>(),
            size_of::<InitializeParams>(),
            size_of::<LockBitstream>(),
            size_of::<SequenceParams>(),
        ] {
            assert!(size > 512, "структура слишком мала: {size}");
            assert_eq!(size % 8, 0, "размер должен быть кратен выравниванию");
        }

        // Заголовок H.264 занимает 1792 байт: 1788 байт полей плюс четыре
        // байта выравнивания перед массивом указателей. Та же цифра
        // получается и в C — правило выравнивания одно и то же.
        assert_eq!(
            size_of::<ConfigH264>(),
            1792,
            "раскладка NV_ENC_CONFIG_H264"
        );
    }

    /// HEVC и AV1 помещаются в объединение и не ломают раскладку.
    #[test]
    fn hevc_и_av1_влезает_в_объединение() {
        // Объединение задаёт H.264 (1792 байта): добавление HEVC и AV1 не
        // должно менять ни размер объединения, ни размер NV_ENC_CONFIG.
        assert_eq!(size_of::<CodecConfig>(), 1792, "объединение конфигураций");
        assert_eq!(
            size_of::<Config>(),
            3584,
            "NV_ENC_CONFIG после добавления кодеков"
        );
        for size in [size_of::<ConfigHevc>(), size_of::<ConfigAv1>()] {
            assert!(
                size <= 1792,
                "конфигурация кодека больше объединения: {size}"
            );
            assert!(size > 512, "конфигурация кодека слишком мала: {size}");
            assert_eq!(size % 8, 0, "выравнивание конфигурации кодека: {size}");
        }
    }

    /// Предохранитель должен остановить CPU-кодирование до обращения к NVENC.
    ///
    /// Тест проверяет только ручной переход в отравленное состояние: реальный
    /// сбой снятия отображения здесь не моделируется.
    #[test]
    fn отравленный_cpu_кодировщик_отказывает_до_работы_драйвера() {
        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, _context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };

        let params = EncodeParams {
            width: 256,
            height: 256,
            fps: 30,
            bitrate_kbps: 2_000,
            ..EncodeParams::default()
        };
        let mut encoder = NvEncoder::new(params, device.as_raw() as *mut c_void)
            .expect("CPU-кодировщик создаётся на тестовом устройстве");
        encoder.poisoned = true;

        let frame = vec![128u8; 256 * 256 * 4];
        let error = encoder
            .encode(&frame, 0)
            .expect_err("отравленный кодировщик не должен обращаться к драйверу");
        assert!(
            error.to_string().contains("отравлен"),
            "ожидалась управляемая ошибка предохранителя: {error:#}"
        );
        assert_eq!(encoder.frame_index, 0, "кадр не должен быть отправлен");
        assert_eq!(
            encoder.to_send, 0,
            "счётчик отправленных кадров не должен меняться"
        );
    }

    /// GPU-путь регистрирует BGRA-текстуры, поэтому его эффективный формат
    /// должен быть ARGB, даже если конструктору передали CPU-формат IYUV.
    #[test]
    fn gpu_путь_выбирает_argb_и_кодирует_bgra_текстуру() {
        use windows::Win32::Graphics::Direct3D11::D3D11_BOX;

        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };
        eprintln!("устройство: {}", crate::wgc::adapter_name(&adapter));

        let source = create_gpu_texture(&device, 256, 256).expect("текстура кадра создаётся");
        let pixels = vec![128u8; 256 * 256 * 4];
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            right: 256,
            bottom: 256,
            back: 1,
            front: 0,
        };
        // SAFETY: текстура имеет размер региона, а буфер содержит полный кадр
        // BGRA и живёт до завершения вызова.
        unsafe {
            context.UpdateSubresource(
                &source,
                0,
                Some(&region),
                pixels.as_ptr().cast(),
                256 * 4,
                0,
            );
        }

        let params = EncodeParams {
            width: 256,
            height: 256,
            buffer_format: BUFFER_FORMAT_IYUV,
            ..EncodeParams::default()
        };
        let mut encoder = NvEncoder::new_gpu(params, &device, &context)
            .expect("GPU-кодировщик создаётся с запрошенным CPU-форматом IYUV");
        assert_eq!(
            encoder.params().buffer_format,
            BUFFER_FORMAT_ARGB,
            "GPU-текстуры кодируются в зарегистрированном формате ARGB"
        );
        encoder
            .encode_texture(&source, 0)
            .expect("BGRA-текстура кодируется через GPU-путь");
    }

    /// Отображённую GPU-текстуру нужно освободить даже без `flush`.
    ///
    /// После одного кадра кодировщик ещё держит слот отображённым из-за
    /// задержки вывода. `Drop` обязан снять отображение до снятия регистрации
    /// и закрытия сеанса, иначе нарушается порядок времени жизни NVENC.
    #[test]
    fn gpu_кадр_освобождается_при_drop_без_flush() {
        use windows::Win32::Graphics::Direct3D11::D3D11_BOX;

        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };
        eprintln!("устройство: {}", crate::wgc::adapter_name(&adapter));

        let source = create_gpu_texture(&device, 256, 256).expect("текстура кадра создаётся");
        let pixels = vec![128u8; 256 * 256 * 4];
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            right: 256,
            bottom: 256,
            back: 1,
            front: 0,
        };
        // SAFETY: текстура имеет размер региона, а буфер содержит полный кадр
        // BGRA и живёт до завершения вызова.
        unsafe {
            context.UpdateSubresource(
                &source,
                0,
                Some(&region),
                pixels.as_ptr().cast(),
                256 * 4,
                0,
            );
        }

        let params = EncodeParams {
            width: 256,
            height: 256,
            fps: 30,
            bitrate_kbps: 2_000,
            buffer_format: BUFFER_FORMAT_ARGB,
            ..EncodeParams::default()
        };
        let mut encoder = match NvEncoder::new_gpu(params, &device, &context) {
            Ok(encoder) => encoder,
            Err(e) => {
                eprintln!("GPU-кодировщик не открылся ({e:#}) — тест пропущен");
                return;
            }
        };
        encoder
            .encode_texture(&source, 0)
            .expect("GPU-кадр кодируется без flush");

        // Не ждём вывода и не отправляем EOS: Drop должен убрать отображение.
        drop(encoder);
        // SAFETY: устройство и контекст живы; Flush завершает отправленные команды.
        unsafe {
            context.Flush();
            device
                .GetDeviceRemovedReason()
                .expect("Direct3D остаётся работоспособным после Drop");
        }
    }

    #[test]
    fn неподдерживаемый_кодек_отличается_от_ошибки_раскладки() {
        assert!(codec_init_error_is_unsupported(
            "параметр не поддерживается"
        ));
        assert!(codec_init_error_is_unsupported(
            "устройство не поддерживается"
        ));
        assert!(!codec_init_error_is_unsupported("неверный параметр"));
        assert!(!codec_init_error_is_unsupported(
            "неверная версия структуры"
        ));
    }

    #[test]
    fn ошибка_разблокировки_битстрима_не_считается_успехом() {
        assert!(ensure_bitstream_unlocked(nvenc::NV_ENC_SUCCESS).is_ok());
        assert!(ensure_bitstream_unlocked(1).is_err());
    }

    fn codec_init_error_is_unsupported(text: &str) -> bool {
        text.contains("параметр не поддерживается")
            || text.contains("устройство не поддерживается")
            || text.contains("функция не реализована")
    }

    /// Реальное кодирование H.264, HEVC и AV1 на видеокарте NVIDIA.
    ///
    /// Проверяет раскладку структур делом: драйвер принимает конфигурацию
    /// и выдаёт кадры с заголовками. Без NVIDIA тест тихо пропускается —
    /// на программном устройстве NVENC не работает.
    #[test]
    fn кодеки_кодируются_на_nvidia() {
        use crate::encoder::{Codec, VideoEncoder};

        // Устройство «по умолчанию» на ноутбуке часто достаётся встроенной
        // графике без NVENC. Берём адаптер NVIDIA явно, как это делает запись.
        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, _context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };
        eprintln!("устройство: {}", crate::wgc::adapter_name(&adapter));

        let mut encoded = Vec::new();
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let params = EncodeParams {
                width: 256,
                height: 256,
                fps: 30,
                bitrate_kbps: 2_000,
                codec,
                buffer_format: BUFFER_FORMAT_NV12,
                ..EncodeParams::default()
            };
            let frame_duration = FRAME_DURATION_100NS / u64::from(params.fps);
            let gop_frames = u64::from(params.fps * params.keyframe_seconds.max(1));
            let mut encoder = match NvEncoder::new(params, device.as_raw() as *mut c_void) {
                Ok(encoder) => encoder,
                // Кодек может не поддерживаться этой видеокартой: это не
                // ошибка раскладки, а отсутствие аппаратной поддержки.
                Err(e) => {
                    let text = format!("{e:#}");
                    if codec == Codec::H264 || !codec_init_error_is_unsupported(&text) {
                        panic!("кодек {codec:?}: кодировщик не открылся: {text}");
                    }
                    eprintln!("{codec:?}: кодек не поддерживается ({text})");
                    continue;
                }
            };
            eprintln!("{codec:?}: кодировщик создан");
            let frame = vec![128u8; 256 * 256 * 4];
            let mut packets = Vec::new();
            // Не меньше двух GOP: одного начального IDR недостаточно, чтобы
            // проверить периодические ключи HEVC и AV1.
            for index in 0..gop_frames * 2 {
                let pts = index * frame_duration;
                match encoder.encode(&frame, pts) {
                    Ok(batch) => packets.extend(batch),
                    Err(e) => panic!("кодек {codec:?}: кадр {index}: {e:#}"),
                }
            }
            eprintln!("{codec:?}: кадры отправлены");
            match encoder.flush() {
                Ok(batch) => packets.extend(batch),
                Err(e) => panic!("кодек {codec:?}: flush: {e:#}"),
            }
            eprintln!("{codec:?}: flush завершён");
            let headers = encoder.headers();
            assert!(!headers.is_empty(), "кодек {codec:?}: нет заголовков");
            assert!(!packets.is_empty(), "кодек {codec:?}: нет кадров");
            let keyframe_pts: Vec<_> = packets
                .iter()
                .filter(|packet| packet.keyframe)
                .map(|packet| packet.pts_100ns)
                .collect();
            assert_eq!(
                keyframe_pts.first(),
                Some(&0),
                "кодек {codec:?}: первый кадр должен быть ключевым"
            );
            assert!(
                keyframe_pts.iter().any(|&pts| pts > 0),
                "кодек {codec:?}: нет ключевого кадра после первого: {keyframe_pts:?}"
            );
            eprintln!(
                "{codec:?}: кадров {}, заголовков {} байт, ключевых {}",
                packets.len(),
                headers.len(),
                packets.iter().filter(|p| p.keyframe).count()
            );

            // Собираем настоящий MP4 и проверяем, что запись формата и
            // параметры кодека легли в файл: без них плеер не откроет запись.
            let dir = std::env::temp_dir().join("kv-codec-mp4");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(format!("{codec:?}.mp4"));
            let mut writer = crate::mp4::Mp4Writer::create(&path, 256, 256, 30, &headers, codec)
                .unwrap_or_else(|e| panic!("кодек {codec:?}: файл не создан: {e:#}"));
            for packet in &packets {
                writer
                    .write_sample(&packet.data, packet.keyframe, packet.pts_100ns)
                    .unwrap_or_else(|e| panic!("кодек {codec:?}: кадр не записан: {e:#}"));
            }
            writer
                .finish()
                .unwrap_or_else(|e| panic!("кодек {codec:?}: файл не закрыт: {e:#}"));
            let file = std::fs::read(&path).expect("файл читается");
            let (entry, config): (&[u8], &[u8]) = match codec {
                Codec::H264 => (b"avc1", b"avcC"),
                Codec::Hevc => (b"hvc1", b"hvcC"),
                Codec::Av1 => (b"av01", b"av1C"),
            };
            let has = |needle: &[u8]| file.windows(needle.len()).any(|w| w == needle);
            assert!(
                has(entry),
                "кодек {codec:?}: нет записи образца {:?}",
                entry
            );
            assert!(has(config), "кодек {codec:?}: нет параметров {:?}", config);
            assert!(has(b"mdat"), "кодек {codec:?}: нет данных mdat");
            assert!(
                file.len() > headers.len() + 1024,
                "кодек {codec:?}: файл подозрительно мал: {} байт",
                file.len()
            );
            eprintln!(
                "{codec:?}: MP4 {} байт, запись формата на месте",
                file.len()
            );
            let _ = std::fs::remove_file(&path);

            encoded.push(codec);
        }
        // H.264 обязан работать на любой NVIDIA с NVENC: если он не
        // закодировал, значит NVENC здесь нет и тест должен был пропуститься.
        assert!(
            encoded.contains(&Codec::H264),
            "NVENC не закодировал даже H.264 — тест должен был пропуститься"
        );
    }

    #[test]
    fn hevc_и_av1_кодируются_в_10_бит() {
        use crate::encoder::{Codec, VideoEncoder};

        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, _context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };
        let mut checked = 0usize;
        for codec in [Codec::Hevc, Codec::Av1] {
            let params = EncodeParams {
                width: 256,
                height: 256,
                fps: 30,
                bitrate_kbps: 2_000,
                codec,
                ten_bit: true,
                buffer_format: BUFFER_FORMAT_NV12,
                ..EncodeParams::default()
            };
            let mut encoder = match NvEncoder::new(params, device.as_raw() as *mut c_void) {
                Ok(encoder) => encoder,
                Err(error) => {
                    let text = format!("{error:#}");
                    if codec_init_error_is_unsupported(&text) {
                        eprintln!("{codec:?}: 10 бит не поддерживается ({text})");
                        continue;
                    }
                    panic!("{codec:?}: 10-битный кодировщик не открылся: {text}");
                }
            };
            let frame = vec![128u8; 256 * 256 * 4];
            let mut packets = Vec::new();
            for index in 0..8u64 {
                packets.extend(encoder.encode(&frame, index * FRAME_DURATION_100NS / 30).unwrap());
            }
            packets.extend(encoder.flush().unwrap());
            let headers = encoder.headers();
            assert!(!headers.is_empty());
            assert!(!packets.is_empty());

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("{codec:?}-10.mp4"));
            let mut writer = crate::mp4::Mp4Writer::create_10bit(
                &path,
                256,
                256,
                30,
                &headers,
                codec,
            )
            .unwrap();
            for packet in &packets {
                writer.write_sample(&packet.data, packet.keyframe, packet.pts_100ns).unwrap();
            }
            writer.finish().unwrap();
            let file = std::fs::read(&path).unwrap();
            match codec {
                Codec::Hevc => {
                    let position = file.windows(4).position(|window| window == b"hvcC").unwrap();
                    assert_eq!(&file[position + 4 + 17..position + 4 + 19], &[0xFA, 0xFA]);
                }
                Codec::Av1 => {
                    let position = file.windows(4).position(|window| window == b"av1C").unwrap();
                    assert_eq!(file[position + 4 + 2] & 0x2C, 0x2C);
                }
                Codec::H264 => unreachable!(),
            }
            checked += 1;
        }
        assert!(checked > 0, "ни один 10-битный кодек не поддерживается");
    }

    /// H.264 должен начинать новый GOP с IDR, а не только на первом кадре.
    ///
    /// Кодируем три коротких GOP на настоящем NVENC: без периодических IDR
    /// в кольце не будет ключевых кадров для сохранения «момента».
    #[test]
    fn h264_периодические_ключевые_кадры() {
        let Some(adapter) = crate::wgc::nvidia_adapter() else {
            eprintln!("NVIDIA не найдена — тест пропущен");
            return;
        };
        let Ok((device, _context)) = crate::wgc::create_device_on(&adapter) else {
            eprintln!("устройство на NVIDIA не создалось — тест пропущен");
            return;
        };
        eprintln!("устройство: {}", crate::wgc::adapter_name(&adapter));

        let fps = 4;
        let params = EncodeParams {
            width: 256,
            height: 256,
            fps,
            keyframe_seconds: 1,
            bitrate_kbps: 2_000,
            codec: Codec::H264,
            buffer_format: BUFFER_FORMAT_NV12,
            ..EncodeParams::default()
        };
        let mut encoder = NvEncoder::new(params, device.as_raw() as *mut c_void)
            .expect("H.264-кодировщик создаётся на тестовом устройстве");
        let mut packets = Vec::new();
        for index in 0..fps * 3 {
            // Меняющаяся картинка не даёт кодировщику прятать проблему
            // периодичности за полностью статичным кадром.
            let mut frame = vec![0u8; 256 * 256 * 4];
            for (offset, pixel) in frame.chunks_exact_mut(4).enumerate() {
                let x = offset % 256;
                let y = offset / 256;
                pixel[0] = (x + y + index as usize * 8) as u8;
                pixel[1] = (x.wrapping_mul(2) + index as usize * 4) as u8;
                pixel[2] = (y.wrapping_mul(2) + index as usize * 4) as u8;
                pixel[3] = 255;
            }
            let pts = u64::from(index) * FRAME_DURATION_100NS / u64::from(fps);
            packets.extend(encoder.encode(&frame, pts).expect("кадр H.264 кодируется"));
        }
        packets.extend(encoder.flush().expect("поток H.264 завершается"));

        let keyframes: Vec<_> = packets
            .iter()
            .enumerate()
            .filter(|(_, packet)| packet.keyframe)
            .map(|(index, packet)| (index, packet.pts_100ns))
            .collect();
        let later_keyframes = keyframes.iter().filter(|(_, pts)| *pts > 0).count();
        let nal_types: Vec<Vec<u8>> = packets
            .iter()
            .map(|packet| {
                let mut types = Vec::new();
                let mut offset = 0;
                while offset + 4 <= packet.data.len() {
                    let len = u32::from_be_bytes(
                        packet.data[offset..offset + 4]
                            .try_into()
                            .expect("четыре байта"),
                    ) as usize;
                    if len == 0 || offset + 4 + len > packet.data.len() {
                        break;
                    }
                    types.push(packet.data[offset + 4] & 0x1f);
                    offset += 4 + len;
                }
                types
            })
            .collect();
        eprintln!(
            "H.264: кадров {}, ключевые (100 нс) {:?}, после первого {}, NAL {:?}",
            packets.len(),
            keyframes,
            later_keyframes,
            nal_types
        );
        assert!(packets.first().expect("кодировщик выдал кадры").keyframe);
        assert!(
            packets.iter().any(|packet| !packet.keyframe),
            "между периодическими IDR должны быть P-кадры, получено {} IDR из {} кадров",
            keyframes.len(),
            packets.len()
        );
        assert_eq!(
            keyframes,
            vec![(0, 0), (4, 10_000_000), (8, 20_000_000)],
            "IDR должны быть ровно на кадрах 0, 4 и 8 с их PTS"
        );
        assert_eq!(
            nal_types.iter().filter(|types| types.contains(&5)).count(),
            3,
            "ровно три IDR на границах GOP"
        );
        assert_eq!(later_keyframes, 2, "нужны два IDR после первого");
        assert_eq!(
            nal_types.iter().filter(|types| types.contains(&5)).count(),
            keyframes.len(),
            "признак ключевого кадра должен совпадать с NAL типа 5"
        );
        assert!(
            nal_types.iter().any(|types| types.contains(&1)),
            "в потоке должны быть NAL типа 1 (P-кадры)"
        );
    }

    /// Разбор потока должен отделять параметры от картинки.
    #[test]
    fn annex_b_разбирается_на_параметры_и_кадр() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42]); // SPS
        data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c]); // PPS
        data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x11, 0x22, 0x33]); // IDR

        let (headers, picture) =
            split_annexb(&data, crate::encoder::Codec::H264).expect("параметры найдены");

        assert_eq!(headers.len(), 4 + 2 + 4 + 3, "SPS и PPS с длинами");
        assert_eq!(picture, vec![0x65, 0x11, 0x22, 0x33]);
        assert_eq!(headers[4] & 0x1f, NAL_SPS);
        assert_eq!(headers[10] & 0x1f, NAL_PPS);
    }

    #[test]
    fn кадр_без_параметров_не_разбирается() {
        // Обычный кадр: параметров в нём нет.
        let data = [0, 0, 0, 1, 0x65, 0x11];
        assert!(split_annexb(&data, crate::encoder::Codec::H264).is_none());
        assert!(split_annexb(&[], crate::encoder::Codec::H264).is_none());
    }

    /// Белый и чёрный должны давать крайние значения.
    #[test]
    fn белый_и_чёрный_дают_крайние_значения() {
        let white = vec![255u8; 2 * 2 * 4];
        let mut out = vec![0u8; 2 * 2 * 3 / 2];
        // SAFETY: буфер выделен ровно под кадр 2×2 в IYUV.
        unsafe {
            bgra_to_yuv(&white, 2, 2, 2, out.as_mut_ptr(), Plane::Planar);
        }

        assert!(out[0] >= 254, "яркость белого: {}", out[0]);
        // Цветность нейтральная — около 128.
        assert!((out[4] as i32 - 128).abs() <= 2, "U белого: {}", out[4]);
        assert!((out[5] as i32 - 128).abs() <= 2, "V белого: {}", out[5]);

        let black = vec![0u8; 2 * 2 * 4];
        let mut out = vec![0u8; 2 * 2 * 3 / 2];
        // SAFETY: буфер выделен ровно под кадр.
        unsafe {
            bgra_to_yuv(&black, 2, 2, 2, out.as_mut_ptr(), Plane::Planar);
        }
        assert!(out[0] <= 1, "яркость чёрного: {}", out[0]);
    }

    /// Красный должен давать низкую яркость и высокую V.
    #[test]
    fn красный_даёт_правильный_оттенок() {
        // Кадр 2×2: у него есть и яркость, и одна пара цветности.
        let mut red = vec![0u8; 2 * 2 * 4];
        for pixel in red.chunks_exact_mut(4) {
            pixel[2] = 255; // BGR: только красный
            pixel[3] = 255;
        }

        let mut out = vec![0u8; 2 * 2 * 3 / 2];
        // SAFETY: буфер выделен ровно под кадр 2×2 в IYUV.
        unsafe {
            bgra_to_yuv(&red, 2, 2, 2, out.as_mut_ptr(), Plane::Planar);
        }

        assert!(out[0] < 90, "яркость красного низкая: {}", out[0]);
        // U ниже нейтрального, V выше: значит кадр действительно красный.
        assert!(out[4] < 128, "U красного: {}", out[4]);
        assert!(out[5] > 128, "V красного: {}", out[5]);
    }
}
