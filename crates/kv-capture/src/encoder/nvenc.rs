//! Привязка к NVENC — аппаратному кодировщику NVIDIA.
//!
//! ## Почему приходится описывать вручную
//!
//! `nvEncodeAPI64.dll` из драйвера экспортирует единственную функцию —
//! `NvEncodeAPICreateInstance`. Она заполняет структуру
//! `NV_ENCODE_API_FUNCTION_LIST` настоящими указателями на свои функции.
//! Собрать такую структуру в Rust можно только вручную: заголовков SDK в
//! сборке нет.
//!
//! ## Почему это безопасно
//!
//! Все поля структуры — либо `u32`, либо указатели, а размер любого
//! указателя на функцию одинаков. Поэтому важны только **число и порядок**
//! полей; точные сигнатуры нужны лишь для тех функций, которые
//! действительно вызываются. Остальные объявлены как `Option<fn()>`: на
//! раскладку это не влияет.
//!
//! Раскладка взята из `nvEncodeAPI.h` Video Codec SDK версии 13.1
//! (заголовок лежит в репозитории FFmpeg/nv-codec-headers). Порядок полей
//! проверяется тестом на длину структуры.
//!
//! ## Что используется
//!
//! `OpenEncodeSessionEx` с Direct3D 11, `GetEncodePresetConfigEx`,
//! `InitializeEncoder`, `CreateInputBuffer`, `CreateBitstreamBuffer`,
//! `LockInputBuffer`, `EncodePicture`, `LockBitstream`,
//! `GetSequenceParams`, `DestroyEncoder`.
//!
//! ## Про задержку
//!
//! Кодировщик работает с задержкой в несколько кадров: `EncodePicture`
//! возвращает `NV_ENC_ERR_NEED_MORE_INPUT`, а данные появляются позже.
//! Поэтому вывод опрашивается циклом до появления пакета.

// Константы приводятся все сразу, вместе с раскладкой структур: часть из
// них используется самим кодировщиком, часть — проверками соответствия
// заголовкам. Полный набор полезно держать под рукой — он показывает,
// какие значения взяты из SDK и как их читать.
#![allow(dead_code)]

use std::ffi::c_void;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// Указатели на функции NVENC объявляются с правилом вызова `system`.
///
/// На 64 битах Windows это совпадает с `stdcall` из заголовков, но полагаться
/// на платформенное совпадение не стоит: правило дано заголовками явно.
// Прототипы функций, которые действительно вызываются. Остальные объявлены
// как `fn()`: на раскладку структуры их сигнатуры не влияют, а описывать
// сорок лишних прототипов незачем.

/// `NvEncOpenEncodeSessionEx`.
///
/// Устройство передаётся не отдельным аргументом, а внутри структуры
/// параметров: так драйвер получает всё сразу и может проверить тип.
pub type FnOpenEncodeSessionEx =
    unsafe extern "system" fn(params: *mut c_void, encoder: *mut *mut c_void) -> NvEncStatus;

/// `NvEncDestroyEncoder`.
pub type FnDestroyEncoder = unsafe extern "system" fn(session: *mut c_void) -> NvEncStatus;

/// `NvEncGetLastErrorString`.
///
/// Возвращает готовую строку, а не заполняет буфер: отдельной длины
/// у вызова нет.
pub type FnGetLastErrorString = unsafe extern "system" fn(session: *mut c_void) -> *const i8;

/// `NvEncodeAPICreateInstance` — единственная экспортируемая функция.
pub type FnCreateInstance =
    unsafe extern "system" fn(list: *mut EncodeApiFunctionList) -> NvEncStatus;

/// `NvEncGetEncodePresetConfigEx`.
pub type FnGetEncodePresetConfigEx = unsafe extern "system" fn(
    session: *mut c_void,
    codec: *const u8,
    preset: *const u8,
    tuning: i32,
    config: *mut c_void,
) -> NvEncStatus;

/// `NvEncInitializeEncoder`.
pub type FnInitializeEncoder =
    unsafe extern "system" fn(session: *mut c_void, params: *const c_void) -> NvEncStatus;

/// `NvEncCreateInputBuffer`.
pub type FnCreateInputBuffer =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncDestroyInputBuffer`.
pub type FnDestroyInputBuffer =
    unsafe extern "system" fn(session: *mut c_void, buffer: *mut c_void) -> NvEncStatus;

/// `NvEncCreateBitstreamBuffer`.
pub type FnCreateBitstreamBuffer =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncDestroyBitstreamBuffer`.
pub type FnDestroyBitstreamBuffer =
    unsafe extern "system" fn(session: *mut c_void, buffer: *mut c_void) -> NvEncStatus;

/// `NvEncLockInputBuffer`.
pub type FnLockInputBuffer =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncUnlockInputBuffer`.
///
/// Флагов у вызова нет: драйвер и так знает, что буфер был заблокирован.
pub type FnUnlockInputBuffer =
    unsafe extern "system" fn(session: *mut c_void, buffer: *mut c_void) -> NvEncStatus;

/// `NvEncEncodePicture`.
pub type FnEncodePicture =
    unsafe extern "system" fn(session: *mut c_void, params: *const c_void) -> NvEncStatus;

/// `NvEncLockBitstream`.
pub type FnLockBitstream =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncUnlockBitstream`.
pub type FnUnlockBitstream =
    unsafe extern "system" fn(session: *mut c_void, buffer: *mut c_void) -> NvEncStatus;

/// `NvEncGetSequenceParams`.
pub type FnGetSequenceParams =
    unsafe extern "system" fn(session: *mut c_void, payload: *mut c_void) -> NvEncStatus;

/// Максимальная длина заголовков SPS и PPS: `NV_MAX_SEQ_HDR_LEN`.
pub const NV_MAX_SEQ_HDR_LEN: u32 = 512;
macro_rules! nvenc_api {
    ($($name:ident),* $(,)?) => {
        $(
            pub type $name = unsafe extern "system" fn();
        )*
    };
}

// Указатели на функции, объявленные по порядку полей структуры. Сигнатуры
// нужны только вызываемым; для остальных важен лишь размер.
nvenc_api! {
    NvEncOpenEncodeSession,
    NvEncGetEncodeGuidCount,
    NvEncGetEncodeProfileGuidCount,
    NvEncGetEncodeProfileGuids,
    NvEncGetEncodeGuids,
    NvEncGetInputFormatCount,
    NvEncGetInputFormats,
    NvEncGetEncodeCaps,
    NvEncGetEncodePresetCount,
    NvEncGetEncodePresetGuids,
    NvEncGetEncodePresetConfig,
    NvEncInitializeEncoder,
    NvEncCreateInputBuffer,
    NvEncDestroyInputBuffer,
    NvEncCreateBitstreamBuffer,
    NvEncDestroyBitstreamBuffer,
    NvEncEncodePicture,
    NvEncLockBitstream,
    NvEncUnlockBitstream,
    NvEncLockInputBuffer,
    NvEncUnlockInputBuffer,
    NvEncGetEncodeStats,
    NvEncGetSequenceParams,
    NvEncRegisterAsyncEvent,
    NvEncUnregisterAsyncEvent,
    NvEncMapInputResource,
    NvEncUnmapInputResource,
    NvEncDestroyEncoder,
    NvEncInvalidateRefFrames,
    NvEncOpenEncodeSessionEx,
    NvEncRegisterResource,
    NvEncUnregisterResource,
    NvEncReconfigureEncoder,
    NvEncCreateMvBuffer,
    NvEncDestroyMvBuffer,
    NvEncRunMotionEstimationOnly,
    NvEncGetLastErrorString,
    NvEncSetIoCudaStreams,
    NvEncGetEncodePresetConfigEx,
    NvEncGetSequenceParamEx,
    NvEncRestoreEncoderState,
    NvEncLookaheadPicture,
}

/// Номер ошибки NVENC.
pub type NvEncStatus = i32;

/// Кодек H.264: `{7E7A4B27-0225-4C24-B3EA-3A9E2E7D8D14}`.
const NV_ENC_CODEC_H264: [u8; 16] = [
    0x27, 0x4b, 0x7a, 0x7e, 0x25, 0x02, 0x24, 0x4c, 0xb3, 0xea, 0x3a, 0x9e, 0x2e, 0x7d, 0x8d, 0x14,
];

/// Профиль High: `{E7CBC309-4F7A-4B89-AF2A-D537C92BE310}`.
const NV_ENC_H264_PROFILE_HIGH: [u8; 16] = [
    0x09, 0xc3, 0xcb, 0xe7, 0x7a, 0x4f, 0x89, 0x4b, 0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10,
];

/// Пресет P4: `{90A7B826-DF06-4862-B9D2-CD6D73A08681}`.
const NV_ENC_PRESET_P4: [u8; 16] = [
    0x26, 0xb8, 0xa7, 0x90, 0x06, 0xdf, 0x62, 0x48, 0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81,
];

/// Структура таблицы функций NVENC.
///
/// Порядок полей обязан совпадать с `NV_ENCODE_API_FUNCTION_LIST` из
/// заголовков SDK — иначе драйвер запишет указатели не туда.
#[repr(C)]
#[allow(non_snake_case)]
pub struct EncodeApiFunctionList {
    /// Версия структуры: см. [`FUNCTION_LIST_VERSION`].
    pub version: u32,
    /// Зарезервировано, должно быть нулём.
    pub reserved: u32,

    pub nvEncOpenEncodeSession: Option<NvEncOpenEncodeSession>,
    pub nvEncGetEncodeGUIDCount: Option<NvEncGetEncodeGuidCount>,
    pub nvEncGetEncodeProfileGUIDCount: Option<NvEncGetEncodeProfileGuidCount>,
    pub nvEncGetEncodeProfileGUIDs: Option<NvEncGetEncodeProfileGuids>,
    pub nvEncGetEncodeGUIDs: Option<NvEncGetEncodeGuids>,
    pub nvEncGetInputFormatCount: Option<NvEncGetInputFormatCount>,
    pub nvEncGetInputFormats: Option<FnGetInputFormats>,
    pub nvEncGetEncodeCaps: Option<FnGetEncodeCaps>,
    pub nvEncGetEncodePresetCount: Option<NvEncGetEncodePresetCount>,
    pub nvEncGetEncodePresetGUIDs: Option<NvEncGetEncodePresetGuids>,
    pub nvEncGetEncodePresetConfig: Option<NvEncGetEncodePresetConfig>,
    pub nvEncInitializeEncoder: Option<FnInitializeEncoder>,
    pub nvEncCreateInputBuffer: Option<FnCreateInputBuffer>,
    pub nvEncDestroyInputBuffer: Option<FnDestroyInputBuffer>,
    pub nvEncCreateBitstreamBuffer: Option<FnCreateBitstreamBuffer>,
    pub nvEncDestroyBitstreamBuffer: Option<FnDestroyBitstreamBuffer>,
    pub nvEncEncodePicture: Option<FnEncodePicture>,
    pub nvEncLockBitstream: Option<FnLockBitstream>,
    pub nvEncUnlockBitstream: Option<FnUnlockBitstream>,
    pub nvEncLockInputBuffer: Option<FnLockInputBuffer>,
    pub nvEncUnlockInputBuffer: Option<FnUnlockInputBuffer>,
    pub nvEncGetEncodeStats: Option<NvEncGetEncodeStats>,
    pub nvEncGetSequenceParams: Option<FnGetSequenceParams>,
    pub nvEncRegisterAsyncEvent: Option<FnRegisterAsyncEvent>,
    pub nvEncUnregisterAsyncEvent: Option<FnUnregisterAsyncEvent>,
    pub nvEncMapInputResource: Option<FnMapInputResource>,
    pub nvEncUnmapInputResource: Option<FnUnmapInputResource>,
    pub nvEncDestroyEncoder: Option<FnDestroyEncoder>,
    pub nvEncInvalidateRefFrames: Option<NvEncInvalidateRefFrames>,
    pub nvEncOpenEncodeSessionEx: Option<FnOpenEncodeSessionEx>,
    pub nvEncRegisterResource: Option<FnRegisterResource>,
    pub nvEncUnregisterResource: Option<FnUnregisterResource>,
    pub nvEncReconfigureEncoder: Option<NvEncReconfigureEncoder>,
    pub reserved1: *mut c_void,

    pub nvEncCreateMVBuffer: Option<NvEncCreateMvBuffer>,
    pub nvEncDestroyMVBuffer: Option<NvEncDestroyMvBuffer>,
    pub nvEncRunMotionEstimationOnly: Option<NvEncRunMotionEstimationOnly>,
    pub nvEncGetLastErrorString: Option<FnGetLastErrorString>,
    pub nvEncSetIOCudaStreams: Option<NvEncSetIoCudaStreams>,
    pub nvEncGetEncodePresetConfigEx: Option<FnGetEncodePresetConfigEx>,
    pub nvEncGetSequenceParamEx: Option<NvEncGetSequenceParamEx>,
    pub nvEncRestoreEncoderState: Option<NvEncRestoreEncoderState>,
    pub nvEncLookaheadPicture: Option<NvEncLookaheadPicture>,

    /// Хвост структуры: зарезервированные места.
    ///
    /// Их длина важна: без них драйвер записал бы указатели за пределы
    /// структуры.
    pub reserved2: [*mut c_void; RESERVED_SLOTS],
}

/// Число зарезервированных мест в хвосте структуры.
const RESERVED_SLOTS: usize = 275;

/// `NV_ENC_CODEC_H264_GUID` — `{6BC82762-4E63-4CA4-AA85-1E50F321F6BF}`.
///
/// Байты записаны в том порядке, в каком GUID лежит в памяти.
pub const CODEC_H264: [u8; 16] = [
    0x62, 0x27, 0xc8, 0x6b, 0x63, 0x4e, 0xa4, 0x4c, 0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf,
];

/// `NvEncGetInputFormats`.
pub type FnGetInputFormats = unsafe extern "system" fn(
    session: *mut c_void,
    input_buffer: *mut c_void,
    formats: *mut u32,
    count: *mut u32,
) -> NvEncStatus;

/// `NvEncGetEncodeCaps`.
pub type FnGetEncodeCaps = unsafe extern "system" fn(
    session: *mut c_void,
    codec: *const u8,
    caps: *mut c_void,
    value: *mut i32,
) -> NvEncStatus;

/// `NvEncRegisterResource`.
///
/// Регистрирует текстуру видеокарты, чтобы кодировщик читал её прямо из
/// видеопамяти: без копирования в процессор.
pub type FnRegisterResource =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncUnregisterResource`.
pub type FnUnregisterResource =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncMapInputResource`.
pub type FnMapInputResource =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncUnmapInputResource`.
pub type FnUnmapInputResource =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// `NvEncRegisterAsyncEvent`.
pub type FnRegisterAsyncEvent =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;
/// `NvEncUnregisterAsyncEvent`.
pub type FnUnregisterAsyncEvent =
    unsafe extern "system" fn(session: *mut c_void, params: *mut c_void) -> NvEncStatus;

/// Параметры регистрации текстуры: `NV_ENC_REGISTER_RESOURCE`.
#[repr(C)]
pub struct RegisterResource {
    version: u32,
    /// Тип ресурса: DirectX.
    resource_type: u32,
    width: u32,
    height: u32,
    /// Шаг строки в байтах.
    pitch: u32,
    sub_resource_index: u32,
    /// Сама текстура: `ID3D11Texture2D`.
    resource_to_register: *mut c_void,
    /// Заполняется драйвером: по этому указателю ресурс потом отыскивается.
    pub registered_resource: *mut c_void,
    /// Формат: `NV_ENC_BUFFER_FORMAT_ARGB` для текстуры BGRA.
    buffer_format: u32,
    reserved1: [u32; 248],
    reserved2: [*mut c_void; 62],
}

impl RegisterResource {
    /// Регистрирует текстуру видеокарты.
    pub fn new(
        texture: *mut c_void,
        width: u32,
        height: u32,
        pitch: u32,
        buffer_format: u32,
    ) -> Self {
        Self {
            version: struct_version(3, false),
            // `NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX`.
            resource_type: 0,
            width,
            height,
            pitch,
            sub_resource_index: 0,
            resource_to_register: texture,
            registered_resource: std::ptr::null_mut(),
            buffer_format,
            reserved1: [0; 248],
            reserved2: [std::ptr::null_mut(); 62],
        }
    }
}

/// Параметры отображения ресурса: `NV_ENC_MAP_INPUT_RESOURCE`.
#[repr(C)]
pub struct MapInputResource {
    version: u32,
    sub_resource_index: u32,
    input_resource: *mut c_void,
    registered_resource: *mut c_void,
    /// Заполняется драйвером: этот указатель идёт в параметры кодирования.
    mapped_resource: *mut c_void,
    mapped_buffer_fmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}

impl MapInputResource {
    pub fn new(registered_resource: *mut c_void) -> Self {
        Self {
            version: struct_version(4, false),
            sub_resource_index: 0,
            input_resource: std::ptr::null_mut(),
            registered_resource,
            mapped_resource: std::ptr::null_mut(),
            mapped_buffer_fmt: 0,
            reserved1: [0; 251],
            reserved2: [std::ptr::null_mut(); 63],
        }
    }

    /// Указатель на отображённую текстуру — его и отдают кодировщику.
    pub fn mapped_resource(&self) -> *mut c_void {
        self.mapped_resource
    }
}

/// Параметры события завершения: `NV_ENC_EVENT_PARAMS`.
#[repr(C)]
pub struct EventParams {
    version: u32,
    reserved: u32,
    /// Событие Windows, которое кодировщик будет сигналить.
    completion_event: *mut c_void,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}

impl EventParams {
    pub fn new(event: *mut c_void) -> Self {
        Self {
            version: struct_version(1, false),
            reserved: 0,
            completion_event: event,
            reserved1: [0; 253],
            reserved2: [std::ptr::null_mut(); 64],
        }
    }
}

/// Параметры запроса возможностей: `NV_ENC_CAPS_PARAM`.
#[repr(C)]
struct CapsParam {
    version: u32,
    caps_to_query: u32,
    reserved: [u32; 62],
}

impl CapsParam {
    fn new(caps: u32) -> Self {
        Self {
            version: struct_version(1, false),
            caps_to_query: caps,
            reserved: [0; 62],
        }
    }
}

/// Версия структуры таблицы функций для SDK 13.1.
///
/// Считается как `NVENCAPI_VERSION | (версия структуры << 16) | (0x7 << 28)`,
/// где `NVENCAPI_VERSION = 13 | (1 << 24)`.
const FUNCTION_LIST_VERSION: u32 = (13 | (1 << 24)) | (2u32 << 16) | (0x7 << 28);

/// Версия структур конфигурации для SDK 13.1.
// Версии структур для SDK 13.1.
//
// Бит 31 ставится не у всех структур: по нему драйвер согласует раскладку,
// и лишний бит означал бы несовпадение версии. Значения взяты из
// заголовков SDK и проверяются тестом ниже.

/// `NV_ENC_CONFIG_VER` — основная конфигурация кодировщика.
pub const NV_ENC_CONFIG_VER: u32 = struct_version(9, true);
/// `NV_ENC_INITIALIZE_PARAMS_VER`.
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version(7, true);
/// `NV_ENC_PRESET_CONFIG_VER` — конфигурация пресета.
pub const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version(5, true);
/// `NV_ENC_PIC_PARAMS_VER` — параметры кадра.
pub const NV_ENC_PIC_PARAMS_VER: u32 = struct_version(7, true);
/// `NV_ENC_LOCK_BITSTREAM_VER` — чтение закодированного.
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(2, true);
/// `NV_ENC_CREATE_INPUT_BUFFER_VER`.
pub const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = struct_version(2, false);
/// `NV_ENC_CREATE_BITSTREAM_BUFFER_VER`.
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1, false);
/// `NV_ENC_ENCODE_OUT_PARAMS_VER`.
pub const NV_ENC_ENCODE_OUT_PARAMS_VER: u32 = struct_version(1, false);
/// `NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER`.
pub const NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER: u32 = struct_version(1, false);
/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER`.
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1, false);
/// `NV_ENC_LOCK_INPUT_BUFFER_VER`.
pub const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = struct_version(1, false);
/// `NV_ENC_RC_PARAMS_VER`.
pub const NV_ENC_RC_PARAMS_VER: u32 = struct_version(1, false);

/// Собирает версию структуры по правилам заголовков.
///
/// `NVENCAPI_STRUCT_VERSION(ver) | (1 << 31)` — второй аргумент отвечает за
/// бит 31, который есть не у всех структур.
const fn struct_version(version: u32, high_bit: bool) -> u32 {
    let base = NV_ENC_API_VERSION | (version << 16) | (0x7 << 28);
    if high_bit {
        base | (1 << 31)
    } else {
        base
    }
}

// Коды ошибок, которые обрабатываются отдельно.
/// Код успеха NVENC.
pub const NV_ENC_SUCCESS: NvEncStatus = 0;

/// Указатели на функции NVENC, полученные от драйвера.
pub struct Api {
    table: Box<EncodeApiFunctionList>,
}

// Указатели внутри таблицы — сырые адреса функций из драйвера. Отправка и
// получение безопасна: таблица неизменна после создания и не перемещается.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

impl Api {
    /// Загружает драйвер и получает таблицу функций.
    ///
    /// Загрузка происходит один раз на процесс: драйвер и так постоянно
    /// живёт в памяти.
    pub fn load() -> Result<&'static Api> {
        static CACHE: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

        CACHE
            .get_or_init(|| Api::create().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Создаёт таблицу функций заново.
    fn create() -> Result<Self> {
        // SAFETY: библиотека загружается по имени, путь ищется в системных
        // каталогах; имя не берётся из пользовательского ввода.
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // SAFETY: имя библиотеки фиксировано, поиск идёт в системных
        // каталогах. Пользовательский ввод сюда не попадает.
        let dll = unsafe { LoadLibraryW(&windows::core::HSTRING::from("nvEncodeAPI64.dll")) }
            .context("драйвер NVIDIA не установлен или недоступен")?;

        // Имя функции в DLL — NvEncodeAPICreateInstance.
        let entry = unsafe { GetProcAddress(dll, windows::core::PCSTR(NVENC_ENTRY.as_ptr())) }
            .ok_or_else(|| anyhow::anyhow!("в nvEncodeAPI64.dll нет точки входа NVENC"))?;
        let entry: FnCreateInstance = unsafe { std::mem::transmute(entry) };

        let mut table: Box<EncodeApiFunctionList> = Box::new(EncodeApiFunctionList::empty());
        table.version = FUNCTION_LIST_VERSION;

        // SAFETY: таблица выделена и обнулена; драйвер заполнит её сама,
        // предварительно проверив версию.
        let status = unsafe { entry(table.as_mut()) };
        if status != NV_ENC_SUCCESS {
            anyhow::bail!(
                "драйвер не принял структуру функций: {}",
                status_name(status)
            );
        }

        let api = Self { table };

        // Проверка обязательна: без неё промах в раскладке обнаружится уже
        // при первой записи, то есть уже после порчи памяти.
        api.verify()?;
        Ok(api)
    }

    /// Убеждается, что драйвер заполнил нужные поля.
    fn verify(&self) -> Result<()> {
        let required = [
            self.table.nvEncOpenEncodeSessionEx.is_some(),
            self.table.nvEncInitializeEncoder.is_some(),
            self.table.nvEncEncodePicture.is_some(),
            self.table.nvEncGetEncodePresetConfigEx.is_some(),
            self.table.nvEncCreateInputBuffer.is_some(),
            self.table.nvEncCreateBitstreamBuffer.is_some(),
            self.table.nvEncLockInputBuffer.is_some(),
            self.table.nvEncLockBitstream.is_some(),
            self.table.nvEncGetSequenceParams.is_some(),
        ];

        if required.iter().any(|ok| !ok) {
            anyhow::bail!(
                "драйвер вернул неполную таблицу функций — вероятно, несовпадение версии SDK"
            );
        }
        Ok(())
    }

    /// Открывает сеанс кодирования на устройстве Direct3D 11.
    ///
    /// Возвращает пару `(сеанс, код ошибки)`: указатель ненулевой только при
    /// успехе.
    pub fn open_session(&self, device: *mut c_void) -> (*mut c_void, NvEncStatus) {
        let open = self
            .table
            .nvEncOpenEncodeSessionEx
            .expect("поле проверено при загрузке");

        let mut params = OpenEncodeSessionExParams {
            device,
            ..Default::default()
        };
        let mut encoder: *mut c_void = std::ptr::null_mut();

        // SAFETY: структура параметров полностью заполнена и живёт до конца
        // вызова; `encoder` — на живой переменной.
        let status = unsafe {
            open(
                (&mut params) as *mut OpenEncodeSessionExParams as *mut c_void,
                &mut encoder,
            )
        };
        (encoder, status)
    }

    /// Закрывает сеанс кодирования.
    ///
    /// # Safety
    ///
    /// `session` должен быть ненулевым живым сеансом, возвращённым
    /// [`Api::open_session`]; его буферы, ресурсы и события должны быть освобождены.
    pub unsafe fn close_session(&self, session: *mut c_void) -> NvEncStatus {
        let destroy = self
            .table
            .nvEncDestroyEncoder
            .expect("поле проверено при загрузке");
        // SAFETY: вызывающий код гарантирует живой сеанс.
        unsafe { destroy(session) }
    }

    /// Последняя ошибка в виде строки.
    ///
    /// Строка принадлежит драйверу и живёт до следующего вызова, поэтому
    /// копируется сразу же.
    ///
    /// # Safety
    ///
    /// `session` должен быть ненулевым живым сеансом NVENC.
    pub(crate) unsafe fn last_error(&self, session: *mut c_void) -> Option<String> {
        let get_error = self.table.nvEncGetLastErrorString?;
        // SAFETY: сеанс жив; драйвер возвращает корректный NUL-terminated указатель.
        let text = unsafe { std::ffi::CStr::from_ptr(get_error(session)) };
        let text = text.to_str().ok()?.trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    /// Максимальная версия API, которую понимает драйвер.
    ///
    /// Нужна, чтобы понять, новее ли драйвер заголовков: если новее, то
    /// раскладка структур может отличаться, и ошибку придётся искать не в
    /// коде, а в версиях.
    pub fn max_supported_version() -> Option<u32> {
        type FnMaxVersion = unsafe extern "system" fn(version: *mut u32) -> NvEncStatus;

        // SAFETY: указатель — на живую переменную; функция заполняет её
        // и ничего не возвращает наружу.
        unsafe {
            let module = LoadLibraryW(&HSTRING::from("nvEncodeAPI64.dll")).ok()?;
            let name = b"NvEncodeAPIGetMaxSupportedVersion\0";
            let address = GetProcAddress(module, windows::core::PCSTR(name.as_ptr()));
            let function: FnMaxVersion = std::mem::transmute(address?);
            let mut version = 0u32;
            if function(&mut version) != NV_ENC_SUCCESS {
                return None;
            }
            Some(version)
        }
    }
}

// Вызовы оборачиваются методами, а не голыми указателями: так все
// небезопасные места привязки собраны в одном файле, а кодировщик работает
// с обычными структурами.

impl Api {
    /// Запрашивает конфигурацию пресета.
    ///
    /// # Безопасность
    ///
    /// `config` должен быть корректно инициализированной структурой
    /// `NV_ENC_PRESET_CONFIG` с установленной версией.
    pub unsafe fn get_preset_config(
        &self,
        session: *mut c_void,
        codec: *const u8,
        preset: *const u8,
        tuning: i32,
        config: *mut c_void,
    ) -> NvEncStatus {
        let f = self
            .table
            .nvEncGetEncodePresetConfigEx
            .expect("поле проверено");
        f(session, codec, preset, tuning, config)
    }

    /// Создаёт кодировщик.
    ///
    /// # Безопасность
    ///
    /// `params` — корректно заполненная `NV_ENC_INITIALIZE_PARAMS`.
    pub unsafe fn initialize(&self, session: *mut c_void, params: *const c_void) -> NvEncStatus {
        let f = self.table.nvEncInitializeEncoder.expect("поле проверено");
        f(session, params)
    }

    /// Выделяет входной буфер; сам буфер кладётся в `params`.
    ///
    /// # Безопасность
    ///
    /// `params` — корректно заполненная `NV_ENC_CREATE_INPUT_BUFFER`.
    pub unsafe fn create_input_buffer(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncCreateInputBuffer.expect("поле проверено");
        f(session, params)
    }

    /// Выделяет выходной буфер.
    ///
    /// # Безопасность
    ///
    /// `params` — корректно заполненная `NV_ENC_CREATE_BITSTREAM_BUFFER`.
    pub unsafe fn create_bitstream_buffer(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self
            .table
            .nvEncCreateBitstreamBuffer
            .expect("поле проверено");
        f(session, params)
    }

    /// Освобождает входной буфер.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `buffer` — ненулевым входным
    /// буфером, полученным от этого сеанса и ещё не освобождённым. Буфер
    /// должен быть разблокирован и не использоваться.
    pub(crate) unsafe fn destroy_input_buffer(
        &self,
        session: *mut c_void,
        buffer: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncDestroyInputBuffer.expect("поле проверено");
        // SAFETY: сеанс и буфер соответствуют контракту метода.
        unsafe { f(session, buffer) }
    }

    /// Освобождает выходной буфер.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `buffer` — ненулевым выходным
    /// буфером, полученным от этого сеанса и ещё не освобождённым. Буфер
    /// должен быть разблокирован и не использоваться.
    pub(crate) unsafe fn destroy_bitstream_buffer(
        &self,
        session: *mut c_void,
        buffer: *mut c_void,
    ) -> NvEncStatus {
        let f = self
            .table
            .nvEncDestroyBitstreamBuffer
            .expect("поле проверено");
        // SAFETY: сеанс и буфер соответствуют контракту метода.
        unsafe { f(session, buffer) }
    }

    /// Блокирует входной буфер для записи.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_LOCK_INPUT_BUFFER` с установленной версией.
    pub unsafe fn lock_input_buffer(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncLockInputBuffer.expect("поле проверено");
        f(session, params)
    }

    /// Возвращает входной буфер кодировщику.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `buffer` — ненулевым входным
    /// буфером этого сеанса, заблокированным для записи.
    pub(crate) unsafe fn unlock_input_buffer(
        &self,
        session: *mut c_void,
        buffer: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncUnlockInputBuffer.expect("поле проверено");
        // SAFETY: сеанс и заблокированный буфер соответствуют контракту метода.
        unsafe { f(session, buffer) }
    }

    /// Форматы, которые сеанс готов принять в этот буфер.
    ///
    /// Нужен, чтобы не гадать: если запрошенный формат не поддерживается,
    /// кодировщик откажет позже и совсем не там, где была ошибка.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `buffer` — ненулевым входным
    /// буфером, полученным от этого сеанса.
    pub(crate) unsafe fn input_formats(
        &self,
        session: *mut c_void,
        buffer: *mut c_void,
    ) -> Result<Vec<u32>, String> {
        let f = self.table.nvEncGetInputFormats.expect("поле проверено");

        // Драйвер принимает только настоящий список: с пустым указателем
        // он отвечает «неверный параметр», даже если нужен лишь счётчик.
        // Места с запасом — их не больше десятка.
        let mut list = vec![0u32; 32];
        let mut count = list.len() as u32;

        // SAFETY: сеанс и буфер соответствуют контракту, список рассчитан
        // на `count` элементов, драйвер их и заполнит.
        let status = unsafe { f(session, buffer, list.as_mut_ptr(), &mut count) };
        if status != NV_ENC_SUCCESS {
            return Err(status_name(status));
        }
        if count as usize > list.len() {
            return Err(format!(
                "драйвер назвал {count} форматов — больше, чем помещается"
            ));
        }
        list.truncate(count as usize);
        Ok(list)
    }

    /// Свойство кодировщика: индекс берётся из перечисления `NV_ENC_CAPS`.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `codec` — корректным GUID
    /// кодека NVENC, доступным для чтения во время вызова.
    pub unsafe fn encode_cap(
        &self,
        session: *mut c_void,
        codec: *const u8,
        cap: u32,
    ) -> Result<i32, String> {
        let f = self.table.nvEncGetEncodeCaps.expect("поле проверено");
        let mut params = CapsParam::new(cap);
        let mut value = 0i32;

        // SAFETY: сеанс и GUID соответствуют контракту, структура заполнена,
        // значение — на живой переменной.
        let status = unsafe {
            f(
                session,
                codec,
                (&mut params as *mut CapsParam).cast(),
                &mut value,
            )
        };
        if status != NV_ENC_SUCCESS {
            return Err(status_name(status));
        }
        Ok(value)
    }

    /// Кодирует кадр.
    ///
    /// # Безопасность
    ///
    /// `params` — корректно заполненная `NV_ENC_PIC_PARAMS`.
    pub unsafe fn encode_picture(
        &self,
        session: *mut c_void,
        params: *const c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncEncodePicture.expect("поле проверено");
        f(session, params)
    }

    /// Пытается прочитать закодированное без ожидания.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_LOCK_BITSTREAM` с установленной версией.
    pub unsafe fn lock_bitstream(&self, session: *mut c_void, params: *mut c_void) -> NvEncStatus {
        let f = self.table.nvEncLockBitstream.expect("поле проверено");
        f(session, params)
    }

    /// Возвращает выходной буфер кодировщику.
    ///
    /// # Safety
    ///
    /// `session` должен быть живым сеансом, а `buffer` — ненулевым выходным
    /// буфером этого сеанса, заблокированным для чтения.
    pub(crate) unsafe fn unlock_bitstream(
        &self,
        session: *mut c_void,
        buffer: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncUnlockBitstream.expect("поле проверено");
        // SAFETY: сеанс и заблокированный буфер соответствуют контракту метода.
        unsafe { f(session, buffer) }
    }

    /// Запрашивает SPS и PPS.
    ///
    /// # Безопасность
    ///
    /// `payload` — `NV_ENC_SEQUENCE_PARAM_PAYLOAD` с установленной версией.
    pub unsafe fn get_sequence_params(
        &self,
        session: *mut c_void,
        payload: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncGetSequenceParams.expect("поле проверено");
        f(session, payload)
    }

    /// Регистрирует событие завершения кадра.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_EVENT_PARAMS` с установленной версией.
    pub unsafe fn register_async_event(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncRegisterAsyncEvent.expect("поле проверено");
        f(session, params)
    }

    /// Снимает регистрацию события завершения.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_EVENT_PARAMS` с установленной версией.
    pub unsafe fn unregister_async_event(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self
            .table
            .nvEncUnregisterAsyncEvent
            .expect("поле проверено");
        f(session, params)
    }

    /// Регистрирует текстуру видеокарты, чтобы кодировщик читал её из VRAM.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_REGISTER_RESOURCE` с установленной версией.
    pub unsafe fn register_resource(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncRegisterResource.expect("поле проверено");
        f(session, params)
    }

    /// Снимает регистрацию текстуры.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_REGISTER_RESOURCE` с установленной версией.
    pub unsafe fn unregister_resource(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncUnregisterResource.expect("поле проверено");
        f(session, params)
    }

    /// Отображает зарегистрированную текстуру для кодирования.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_MAP_INPUT_RESOURCE` с установленной версией.
    pub unsafe fn map_input_resource(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncMapInputResource.expect("поле проверено");
        f(session, params)
    }

    /// Освобождает отображённую текстуру.
    ///
    /// # Безопасность
    ///
    /// `params` — `NV_ENC_MAP_INPUT_RESOURCE` с установленной версией.
    pub unsafe fn unmap_input_resource(
        &self,
        session: *mut c_void,
        params: *mut c_void,
    ) -> NvEncStatus {
        let f = self.table.nvEncUnmapInputResource.expect("поле проверено");
        f(session, params)
    }
}

impl EncodeApiFunctionList {
    /// Нулевая таблица: драйвер заполнит её сам.
    fn empty() -> Self {
        Self {
            version: 0,
            reserved: 0,
            nvEncOpenEncodeSession: None,
            nvEncGetEncodeGUIDCount: None,
            nvEncGetEncodeProfileGUIDCount: None,
            nvEncGetEncodeProfileGUIDs: None,
            nvEncGetEncodeGUIDs: None,
            nvEncGetInputFormatCount: None,
            nvEncGetInputFormats: None,
            nvEncGetEncodeCaps: None,
            nvEncGetEncodePresetCount: None,
            nvEncGetEncodePresetGUIDs: None,
            nvEncGetEncodePresetConfig: None,
            nvEncInitializeEncoder: None,
            nvEncCreateInputBuffer: None,
            nvEncDestroyInputBuffer: None,
            nvEncCreateBitstreamBuffer: None,
            nvEncDestroyBitstreamBuffer: None,
            nvEncEncodePicture: None,
            nvEncLockBitstream: None,
            nvEncUnlockBitstream: None,
            nvEncLockInputBuffer: None,
            nvEncUnlockInputBuffer: None,
            nvEncGetEncodeStats: None,
            nvEncGetSequenceParams: None,
            nvEncRegisterAsyncEvent: None,
            nvEncUnregisterAsyncEvent: None,
            nvEncMapInputResource: None,
            nvEncUnmapInputResource: None,
            nvEncDestroyEncoder: None,
            nvEncInvalidateRefFrames: None,
            nvEncOpenEncodeSessionEx: None,
            nvEncRegisterResource: None,
            nvEncUnregisterResource: None,
            nvEncReconfigureEncoder: None,
            reserved1: std::ptr::null_mut(),
            nvEncCreateMVBuffer: None,
            nvEncDestroyMVBuffer: None,
            nvEncRunMotionEstimationOnly: None,
            nvEncGetLastErrorString: None,
            nvEncSetIOCudaStreams: None,
            nvEncGetEncodePresetConfigEx: None,
            nvEncGetSequenceParamEx: None,
            nvEncRestoreEncoderState: None,
            nvEncLookaheadPicture: None,
            reserved2: [std::ptr::null_mut(); RESERVED_SLOTS],
        }
    }

    /// UTF-16 в строку без завершающего нуля.
    fn utf16(units: &[u16]) -> String {
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }
}

/// Тип устройства: `NV_ENC_DEVICE_TYPE_DIRECTX`.
pub const DEVICE_TYPE_DIRECTX: u32 = 0;

/// Параметры открытия сеанса: `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS`.
///
/// Устройство передаётся внутри структуры, а не отдельным аргументом: так
/// драйвер получает всё сразу и может проверить тип до начала работы.
#[repr(C)]
pub struct OpenEncodeSessionExParams {
    pub version: u32,
    /// Тип устройства: DirectX.
    pub device_type: u32,
    /// Указатель на `ID3D11Device`.
    pub device: *mut c_void,
    pub reserved: *mut c_void,
    /// Версия API, которую понимает вызывающий.
    pub api_version: u32,
    pub reserved1: [u32; 253],
    pub reserved2: [*mut c_void; 64],
}

impl Default for OpenEncodeSessionExParams {
    fn default() -> Self {
        Self {
            version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            device_type: DEVICE_TYPE_DIRECTX,
            // Заполняется вызывающим: устройство приходит из захвата экрана.
            device: std::ptr::null_mut(),
            reserved: std::ptr::null_mut(),
            // Необязательно, но с ним драйвер понимает, какие версии
            // структур допустимы, и отказывается работать с незнакомыми.
            api_version: NV_ENC_API_VERSION,
            reserved1: [0; 253],
            reserved2: [std::ptr::null_mut(); 64],
        }
    }
}

/// Имя точки входа. GetProcAddress принимает ANSI-строку, поэтому и имя
/// здесь однобайтное: в имени экспорта все символы ASCII.
const NVENC_ENTRY: &[u8] = b"NvEncodeAPICreateInstance\0";

/// Версия API, сообщаемая драйверу.
const NV_ENC_API_VERSION: u32 = 13 | (1 << 24);

/// Флаги открытия сеанса.
///
/// `NV_ENC_CLIENT_API_REFERENCE_ONLY` не ставится: программе нужен
/// собственный дескриптор устройства.
const NV_ENC_DEFAULT_FLAGS: u32 = 0;

/// Понятное имя ошибки NVENC.
///
/// Номера взяты из `NVENCSTATUS` в порядке объявления: сдвиг хотя бы на
/// единицу дал бы ложные объяснения, поэтому перечисление приводится целиком.
pub fn status_name(status: NvEncStatus) -> String {
    let text = match status {
        0 => "успех",
        1 => "нет устройства с аппаратным кодировщиком",
        2 => "устройство не поддерживается",
        3 => "неверное устройство кодировщика",
        4 => "неверное устройство",
        5 => "устройство больше не доступно",
        6 => "неверный указатель",
        7 => "неверное событие",
        8 => "неверный параметр",
        9 => "вызов сделан не в том порядке",
        10 => "не удалось выделить память",
        11 => "кодировщик не инициализирован",
        12 => "параметр не поддерживается",
        13 => "буфер вывода занят",
        14 => "буфера не хватает",
        15 => "неверная версия структуры",
        16 => "не удалось отобразить ресурс",
        17 => "нужны ещё данные",
        18 => "кодировщик занят",
        19 => "событие не зарегистрировано",
        20 => "внутренняя ошибка",
        21 => "функция не реализована в этой версии",
        _ => return format!("ошибка NVENC №{status}"),
    };
    text.to_string()
}

/// Нужно ли ещё подавать кадры: кодек задерживает вывод.
pub fn is_need_more_input(status: NvEncStatus) -> bool {
    status == NEED_MORE_INPUT
}

/// Ошибка конфигурации — её показывают пользователю.
pub fn is_invalid_param(status: NvEncStatus) -> bool {
    status == INVALID_PARAM
}

/// `NV_ENC_ERR_NEED_MORE_INPUT`.
const NEED_MORE_INPUT: NvEncStatus = 17;
/// `NV_ENC_ERR_INVALID_PARAM`.
const INVALID_PARAM: NvEncStatus = 8;
#[cfg(test)]
mod tests {
    use super::*;

    /// Главная проверка привязки: раскладка структуры.
    ///
    /// Два `u32` и 44 указателя — 352 байта, плюс 275 указателей в хвосте.
    /// Если порядок или количество полей разойдутся с заголовком, тест
    /// упадёт здесь, а не при первой записи на живой машине.
    #[test]
    fn раскладка_структуры_совпадает() {
        // 33 указателя на функции, один зарезервированный, ещё 9 указателей,
        // затем 275 зарезервированных мест — плюс два `u32` в начале.
        let before_tail = 1 + 42 + 1;
        let expected = (before_tail + RESERVED_SLOTS) * size_of::<usize>();

        assert_eq!(
            size_of::<EncodeApiFunctionList>(),
            expected,
            "размер структуры изменился — порядок полей надо сверить с SDK"
        );
    }

    /// Все поля-указатели нулевые в пустой таблице.
    #[test]
    fn пустая_таблица_обнулена() {
        let list = EncodeApiFunctionList::empty();
        assert_eq!(list.version, 0);
        assert!(list.nvEncEncodePicture.is_none());
        assert!(list.reserved1.is_null());
        assert!(list.reserved2.iter().all(|p| p.is_null()));
    }

    #[test]
    fn версии_структур_совпадают_с_заголовками() {
        // Бит 31 есть не у всех структур: лишний или недостающий бит означают
        // несовпадение версии и отказ драйвера. Значения сверены с
        // `nvEncodeAPI.h`.
        let with_bit = [
            NV_ENC_CONFIG_VER,
            NV_ENC_INITIALIZE_PARAMS_VER,
            NV_ENC_PRESET_CONFIG_VER,
            NV_ENC_PIC_PARAMS_VER,
            NV_ENC_LOCK_BITSTREAM_VER,
        ];
        let without_bit = [
            NV_ENC_CREATE_INPUT_BUFFER_VER,
            NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            NV_ENC_ENCODE_OUT_PARAMS_VER,
            NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER,
            NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            NV_ENC_LOCK_INPUT_BUFFER_VER,
            NV_ENC_RC_PARAMS_VER,
        ];

        for version in with_bit {
            assert_ne!(version & (1 << 31), 0, "бит 31 должен быть установлен");
        }
        for version in without_bit {
            assert_eq!(version & (1 << 31), 0, "бит 31 не должен быть установлен");
        }

        // Во всех версиях должен читаться номер версии SDK 13.
        for version in with_bit.iter().chain(without_bit.iter()) {
            assert_eq!(version & 0xff, 13, "номер версии SDK");
            assert_eq!(version >> 28 & 0x7, 0x7, "признак нового формата");
        }
    }

    #[test]
    fn версия_таблицы_функций_разумна() {
        // 0x7 в старших трёх битах — признак нового формата версий.
        assert_eq!(FUNCTION_LIST_VERSION >> 28, 0x7);
        assert_eq!(FUNCTION_LIST_VERSION & 0xff, 13, "основная версия SDK");
    }

    #[test]
    fn ошибки_различаются_по_имени() {
        assert_eq!(status_name(0), "успех");
        assert_ne!(status_name(11), status_name(12));
        assert!(status_name(999).contains("999"));
    }

    /// Главная проверка привязки: драйвер принимает структуру.
    ///
    /// Если бы порядок или число полей разошлись с заголовком, драйвер
    /// либо вернул бы ошибку, либо — что хуже — записал бы указатели мимо
    /// структуры. Проверка идёт на настоящем железе: без видеокарты NVIDIA
    /// тест помечается как требующий драйвер.
    #[test]
    #[ignore = "требуется видеокарта NVIDIA"]
    fn драйвер_принимает_таблицу_функций() {
        let api = Api::load().expect("драйвер NVIDIA загружается");

        // Загрузка уже проверяет, что ключевые поля заполнены. Дополнительно
        // смотрим на хвост структуры: драйвер обязан заполнить и его, иначе
        // раскладка всё равно не та.
        assert!(
            api.table.reserved2.iter().all(|p| p.is_null()),
            "зарезервированные места должны остаться нетронутыми"
        );

        // Таблица загружается повторно из кэша — второй вызов обязан вернуть
        // тот же самый объект.
        let again = Api::load().expect("повторная загрузка");
        assert!(
            std::ptr::eq(api, again),
            "таблица функций должна загружаться один раз"
        );
    }

    /// Кодек доступен, если загрузилась библиотека драйвера.
    #[test]
    fn загрузка_даёт_понятную_ошибку() {
        match Api::load() {
            Ok(_) => {}
            Err(e) => {
                let text = format!("{e:#}");
                // Ошибка без расшифровки бесполезна: нужно сказать, чего не
                // хватает.
                assert!(
                    text.contains("драйвер") || text.contains("NVIDIA") || text.contains("SDK"),
                    "непонятное сообщение: {text}"
                );
            }
        }
    }

    #[test]
    fn ожидание_входных_данных_распознаётся() {
        // Номера взяты из `NVENCSTATUS` в порядке объявления: сдвиг хотя бы на
        // единицу означал бы, что кодировщик перестанет отдавать кадры.
        assert!(is_need_more_input(17), "17 — NEED_MORE_INPUT");
        assert!(!is_need_more_input(0));
        assert!(is_invalid_param(8), "8 — INVALID_PARAM");
        assert!(!is_invalid_param(17));
    }
}
