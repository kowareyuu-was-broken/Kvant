//! Профили драйвера NVIDIA: своя замена NVIDIA Profile Inspector.
//!
//! ## Что это
//!
//! Драйвер хранит настройки в базе профилей (DRS). У каждого профиля есть
//! имя, список приложений и набор значений: вертикальная синхронизация,
//! режим питания, предзагрузка кадров и прочее. Панель NVIDIA и Profile
//! Inspector правят ровно эту базу через NVAPI — здесь то же самое, только
//! без чужих исполняемых файлов.
//!
//! ## Как устроено
//!
//! NVAPI не экспортирует функции по именам: есть один вход
//! `nvapi_QueryInterface`, которому дают числовой идентификатор функции.
//! Идентификаторы и структуры взяты из официального заголовка NVIDIA
//! (`nvapi.h`, `nvapi_interface.h`), поэтому раскладка памяти здесь не
//! выдумана.
//!
//! ## Опасность
//!
//! Запись в базу драйвера действует на всю систему. Поэтому наружу
//! выставляются только явные операции: прочитать, создать профиль,
//! поставить значение и сохранить. Всё остальное — дело вызывающего.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsString};
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::ptr;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;

mod backup;
mod presets;
pub use backup::{DrsProfileSnapshot, DrsSettingSnapshot, DrsSnapshot, RestoreSummary};

/// Длина строки NVAPI в символах (не байтах).
const STRING_MAX: usize = 2048;
/// Максимальный размер двоичного значения настройки.
const BINARY_MAX: usize = 4096;

/// Код успеха NVAPI.
const NVAPI_OK: i32 = 0;
/// Конец перечисления (`NvAPI_Status`).
const NVAPI_END_ENUMERATION: i32 = -7;
/// Профиль не найден (`NvAPI_Status`).
const NVAPI_PROFILE_NOT_FOUND: i32 = -163;
/// Настройка не найдена (`NvAPI_Status`).
const NVAPI_SETTING_NOT_FOUND: i32 = -160;
/// Приложение не найдено (`NvAPI_Status`).
const NVAPI_EXECUTABLE_NOT_FOUND: i32 = -166;

/// Идентификаторы функций NVAPI из `nvapi_interface.h`.
mod id {
    pub const INITIALIZE: u32 = 0x0150_e828;
    pub const DRS_CREATE_SESSION: u32 = 0x0694_d52e;
    pub const DRS_DESTROY_SESSION: u32 = 0xdad9_cff8;
    pub const DRS_LOAD_SETTINGS: u32 = 0x375d_bd6b;
    pub const DRS_SAVE_SETTINGS: u32 = 0xfcbc_7e14;
    pub const DRS_CREATE_PROFILE: u32 = 0xcc17_6068;
    pub const DRS_DELETE_PROFILE: u32 = 0x1709_3206;
    pub const DRS_GET_PROFILE_INFO: u32 = 0x61cd_6fd6;
    pub const DRS_FIND_PROFILE_BY_NAME: u32 = 0x7e4a_9a0b;
    pub const DRS_ENUM_PROFILES: u32 = 0xbc37_1ee0;
    pub const DRS_CREATE_APPLICATION: u32 = 0x4347_a9de;
    pub const DRS_DELETE_APPLICATION: u32 = 0x2c69_4bc6;
    pub const DRS_SET_SETTING: u32 = 0x577d_d202;
    pub const DRS_GET_SETTING: u32 = 0x73bf_8338;
    pub const DRS_ENUM_SETTINGS: u32 = 0xae30_39da;
    /// Перечисление идентификаторов, которые знает установленный драйвер.
    pub const DRS_ENUM_AVAILABLE_SETTING_IDS: u32 = 0xe5de_48e5;
    /// Старый вариант той же функции для прежних драйверов.
    pub const DRS_ENUM_AVAILABLE_SETTING_IDS_OLD: u32 = 0xf020_614a;
    /// Значения по умолчанию и допустимые значения настройки.
    pub const DRS_ENUM_AVAILABLE_SETTING_VALUES: u32 = 0x2ec3_9f90;
    /// Имя настройки по её идентификатору.
    pub const DRS_GET_SETTING_NAME_FROM_ID: u32 = 0x1eb1_3791;
    /// Старый вариант функции имени для прежних драйверов.
    pub const DRS_GET_SETTING_NAME_FROM_ID_OLD: u32 = 0xd61c_be6e;
    pub const DRS_DELETE_PROFILE_SETTING: u32 = 0xe4a2_6362;
    pub const DRS_ENUM_APPLICATIONS: u32 = 0x7fa2_173a;
    pub const DRS_FIND_APPLICATION_BY_NAME: u32 = 0xeee5_66b2;
    pub const DRS_GET_BASE_PROFILE: u32 = 0xda84_66a0;
}

/// Настройки, которые понятны пользователю и есть на всех картах GeForce.
pub mod settings {
    /// Режим управления питанием.
    pub const PREFERRED_PSTATE: u32 = 0x1057_eb71;
    /// Максимум предзагруженных кадров.
    pub const PRERENDERLIMIT: u32 = 0x007b_a09e;
    /// Вертикальная синхронизация.
    pub const VSYNCMODE: u32 = 0x00a8_79cf;
    /// Управление разрывом при вертикальной синхронизации.
    pub const VSYNC_TEAR_CONTROL: u32 = 0x005a_375c;
    /// Ограничение частоты кадров.
    pub const FRL_FPS: u32 = 0x1083_5002;
    /// Сглаживание MFAA.
    pub const MFAA: u32 = 0x0098_c1ac;
    /// Кэш шейдеров.
    pub const SHADER_CACHE: u32 = 0x0019_8fff;

    /// Значения режима питания.
    pub mod pstate {
        pub const ADAPTIVE: u32 = 0;
        pub const PREFER_MAX: u32 = 1;
        pub const DRIVER_CONTROLLED: u32 = 2;
        pub const CONSISTENT_PERFORMANCE: u32 = 3;
        pub const PREFER_MIN: u32 = 4;
        pub const OPTIMAL_POWER: u32 = 5;
    }

    /// Значения вертикальной синхронизации.
    pub mod vsync {
        /// Как решит приложение.
        pub const PASSIVE: u32 = 0x6092_5292;
        pub const OFF: u32 = 0x0841_6747;
        pub const ON: u32 = 0x4781_4940;
        /// Быстрая синхронизация: нет разрывов и ограничения частоты.
        pub const FAST: u32 = 0x1888_8888;
        /// Половина частоты обновления.
        pub const HALF: u32 = 0x3261_0244;
        /// Треть частоты обновления.
        pub const THIRD: u32 = 0x7127_1021;
        /// Четверть частоты обновления.
        pub const QUARTER: u32 = 0x1324_5256;
    }

    /// Значения управления разрывом.
    pub mod tear {
        pub const DISABLE: u32 = 0x9686_1077;
        pub const ENABLE: u32 = 0x9994_1284;
    }

    /// Включение и выключение.
    pub mod toggle {
        pub const OFF: u32 = 0;
        pub const ON: u32 = 1;
    }
}

/// Один из вариантов значения настройки.
#[derive(Debug, Clone, Deserialize)]
pub struct OptionSpec {
    /// Стабильный ключ варианта. Для известных настроек совпадает с ключом
    /// перевода, для остальных строится из числового значения.
    pub key: String,
    pub value: u32,
    /// Подпись из метаданных драйвера; интерфейс может заменить её переводом.
    pub label: String,
}

/// Настройка драйвера из каталога.
#[derive(Debug, Clone, Deserialize)]
pub struct Spec {
    /// Стабильный ключ для интерфейса и запросов на изменение.
    pub key: String,
    /// Идентификатор в базе драйвера.
    pub id: u32,
    /// Название на языке драйвера, обычно английское.
    pub name: String,
    /// Категория: sync, aa, texture и так далее.
    pub group: String,
    /// Варианты для списка. Пусто — значение вводится числом.
    #[serde(default)]
    pub options: Vec<OptionSpec>,
    /// Границы числового значения.
    #[serde(default)]
    pub min: u32,
    #[serde(default)]
    pub max: u32,
    /// Пояснение для известных настроек; у остальных его нет.
    #[serde(default)]
    pub description: Option<String>,
}

/// Полный каталог настроек драйвера.
///
/// Данные сгенерированы из метаданных NVIDIA Profile Inspector
/// (<https://github.com/Orbmu2k/nvidiaProfileInspector>, MIT License,
/// Copyright (c) 2016 Orbmu2k): идентификаторы и подписи настроек DRS.
/// Это не код программы, а справочник настроек драйвера.
///
/// В каталог входят только числовые (DWORD) настройки: строковые и двоичные
/// значения в интерфейсе не поддерживаются. Настройки, которых нет в
/// установленном драйвере, отсеиваются при чтении профиля.
pub fn catalog() -> &'static [Spec] {
    static CATALOG: OnceLock<Vec<Spec>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../data/drs_settings.json"))
            .expect("каталог настроек драйвера повреждён")
    })
}

/// Числовой идентификатор настройки по ключу интерфейса.
pub fn setting_id(key: &str) -> Option<u32> {
    catalog()
        .iter()
        .find(|spec| spec.key == key)
        .map(|spec| spec.id)
}

/// Ключ для настройки, которой нет в справочнике.
pub fn extra_setting_key(id: u32) -> String {
    format!("extra_{id:08x}")
}

/// Идентификатор из ключа настройки, которой нет в справочнике.
pub fn extra_setting_id(key: &str) -> Option<u32> {
    let hex = key.strip_prefix("extra_")?;
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// Строка NVAPI: массив фиксированной длины.
type NvString = [u16; STRING_MAX];

/// Версия структуры: размер младшими битами, версия старшими.
const fn version(size: usize, version: u32) -> u32 {
    (size as u32) | (version << 16)
}

/// Значение настройки: число или двоичные данные.
///
/// В заголовке NVIDIA это объединение: у числа на этом месте лежит
/// `u32Value`, у двоичных данных — `valueLength` и сами байты. Раскладка
/// общая, поэтому одно поле служит обоим.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct SettingValue {
    value: u32,
    data: [u8; BINARY_MAX],
}

/// Настройка профиля (`NVDRS_SETTING_V1`).
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct Setting {
    version: u32,
    name: NvString,
    id: u32,
    kind: u32,
    location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: SettingValue,
    current: SettingValue,
}

/// Сведения о профиле (`NVDRS_PROFILE_V1`).
#[repr(C)]
#[derive(Clone, Copy)]
struct ProfileInfo {
    version: u32,
    name: NvString,
    gpu_support: u32,
    is_predefined: u32,
    apps: u32,
    settings: u32,
}

/// Сколько вариантов значения отдаёт драйвер (`NVAPI_SETTING_MAX_VALUES`).
const SETTING_VALUES_MAX: usize = 100;

/// Значения настройки (`NVDRS_SETTING_VALUES`).
///
/// Нас интересует только значение по умолчанию и тип; остальное — список
/// допустимых значений, который у нас уже есть в каталоге.
#[repr(C)]
#[derive(Clone, Copy)]
struct SettingValues {
    version: u32,
    count: u32,
    kind: u32,
    default: SettingValue,
    values: [SettingValue; SETTING_VALUES_MAX],
}

/// Приложение профиля (`NVDRS_APPLICATION_V4`).
#[repr(C)]
#[derive(Clone, Copy)]
struct Application {
    version: u32,
    is_predefined: u32,
    app_name: NvString,
    friendly_name: NvString,
    launcher: NvString,
    file_in_folder: NvString,
    flags: u32,
    command_line: NvString,
}

/// Раскладка сверена с заголовком NVIDIA: если она разъедется, драйвер
/// прочитает мусор, поэтому размеры проверяются тестом.
const SETTING_VERSION: u32 = version(size_of::<Setting>(), 1);
const PROFILE_VERSION: u32 = version(size_of::<ProfileInfo>(), 1);
const APPLICATION_VERSION: u32 = version(size_of::<Application>(), 4);
const SETTING_VALUES_VERSION: u32 = version(size_of::<SettingValues>(), 1);

/// Тип настройки: число.
const DWORD_TYPE: u32 = 0;
/// Значение задано профилем пользователя, а не базой.
const CURRENT_PROFILE_LOCATION: u32 = 0;

type QueryInterface = unsafe extern "system" fn(u32) -> *mut c_void;
type Initialize = unsafe extern "system" fn() -> i32;
type CreateSession = unsafe extern "system" fn(*mut *mut c_void) -> i32;
type DestroySession = unsafe extern "system" fn(*mut c_void) -> i32;
type SessionCall = unsafe extern "system" fn(*mut c_void) -> i32;
type GetProfile = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type GetProfileInfo = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut ProfileInfo) -> i32;
type FindProfile = unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32;
type EnumProfiles = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
type CreateProfile =
    unsafe extern "system" fn(*mut c_void, *mut ProfileInfo, *mut *mut c_void) -> i32;
type DeleteProfile = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
type CreateApplication =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Application) -> i32;
type DeleteApplication = unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16) -> i32;
type SetSetting = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Setting) -> i32;
type GetSetting = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut Setting) -> i32;
type EnumSettings =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32, *mut Setting) -> i32;
type EnumAvailableSettingIds = unsafe extern "system" fn(*mut u32, *mut u32) -> i32;
type EnumAvailableSettingValues =
    unsafe extern "system" fn(u32, *mut u32, *mut SettingValues) -> i32;
type GetSettingNameFromId = unsafe extern "system" fn(u32, *mut u16) -> i32;
type DeleteProfileSetting = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> i32;
type EnumApplications =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32, *mut Application) -> i32;
type FindApplication =
    unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void, *mut Application) -> i32;

/// Загруженная NVAPI.
struct Library {
    initialize: Initialize,
    create_session: CreateSession,
    destroy_session: DestroySession,
    load_settings: SessionCall,
    save_settings: SessionCall,
    create_profile: CreateProfile,
    delete_profile: DeleteProfile,
    get_profile_info: GetProfileInfo,
    find_profile: FindProfile,
    enum_profiles: EnumProfiles,
    create_application: CreateApplication,
    delete_application: DeleteApplication,
    set_setting: SetSetting,
    get_setting: GetSetting,
    enum_settings: EnumSettings,
    enum_available_setting_ids: Option<EnumAvailableSettingIds>,
    enum_available_setting_values: Option<EnumAvailableSettingValues>,
    get_setting_name_from_id: Option<GetSettingNameFromId>,
    delete_profile_setting: DeleteProfileSetting,
    enum_applications: EnumApplications,
    find_application: FindApplication,
    get_base_profile: GetProfile,
    /// Библиотека держится загруженной, пока живы указатели на функции.
    _module: windows::Win32::Foundation::HMODULE,
}

impl Library {
    fn load() -> Result<Self> {
        use windows::core::HSTRING;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // SAFETY: имя библиотеки фиксировано, пользовательский ввод сюда не
        // попадает.
        let module = unsafe { LoadLibraryW(&HSTRING::from("nvapi64.dll")) }
            .map_err(|e| anyhow!("NVAPI недоступна: {e}"))?;

        // SAFETY: имя функции — константа из SDK.
        let query = unsafe { GetProcAddress(module, windows::core::s!("nvapi_QueryInterface")) }
            .ok_or_else(|| anyhow!("в NVAPI нет точки входа"))?;
        // SAFETY: сигнатура объявлена самой NVAPI.
        let query: QueryInterface = unsafe { std::mem::transmute(query) };

        let resolve = |id: u32| -> Result<*mut c_void> {
            // SAFETY: идентификатор — константа из заголовка NVIDIA.
            let pointer = unsafe { query(id) };
            if pointer.is_null() {
                bail!("NVAPI не отдала функцию 0x{id:08x}");
            }
            Ok(pointer)
        };

        // SAFETY: все указатели получены от самой NVAPI и имеют
        // объявленные в заголовке сигнатуры.
        unsafe {
            // Функция появилась не во всех драйверах; без неё каталог
            // показывается целиком, поэтому её отсутствие не ошибка.
            let available = {
                let pointer = query(id::DRS_ENUM_AVAILABLE_SETTING_IDS);
                if pointer.is_null() {
                    query(id::DRS_ENUM_AVAILABLE_SETTING_IDS_OLD)
                } else {
                    pointer
                }
            };
            let enum_available_setting_ids: Option<EnumAvailableSettingIds> = if available.is_null()
            {
                None
            } else {
                Some(std::mem::transmute(available))
            };
            let available_values = query(id::DRS_ENUM_AVAILABLE_SETTING_VALUES);
            let enum_available_setting_values: Option<EnumAvailableSettingValues> =
                if available_values.is_null() {
                    None
                } else {
                    Some(std::mem::transmute(available_values))
                };
            let name_pointer = {
                let pointer = query(id::DRS_GET_SETTING_NAME_FROM_ID);
                if pointer.is_null() {
                    query(id::DRS_GET_SETTING_NAME_FROM_ID_OLD)
                } else {
                    pointer
                }
            };
            let get_setting_name_from_id: Option<GetSettingNameFromId> = if name_pointer.is_null() {
                None
            } else {
                Some(std::mem::transmute(name_pointer))
            };
            Ok(Self {
                initialize: std::mem::transmute(resolve(id::INITIALIZE)?),
                create_session: std::mem::transmute(resolve(id::DRS_CREATE_SESSION)?),
                destroy_session: std::mem::transmute(resolve(id::DRS_DESTROY_SESSION)?),
                load_settings: std::mem::transmute(resolve(id::DRS_LOAD_SETTINGS)?),
                save_settings: std::mem::transmute(resolve(id::DRS_SAVE_SETTINGS)?),
                create_profile: std::mem::transmute(resolve(id::DRS_CREATE_PROFILE)?),
                delete_profile: std::mem::transmute(resolve(id::DRS_DELETE_PROFILE)?),
                get_profile_info: std::mem::transmute(resolve(id::DRS_GET_PROFILE_INFO)?),
                find_profile: std::mem::transmute(resolve(id::DRS_FIND_PROFILE_BY_NAME)?),
                enum_profiles: std::mem::transmute(resolve(id::DRS_ENUM_PROFILES)?),
                create_application: std::mem::transmute(resolve(id::DRS_CREATE_APPLICATION)?),
                delete_application: std::mem::transmute(resolve(id::DRS_DELETE_APPLICATION)?),
                set_setting: std::mem::transmute(resolve(id::DRS_SET_SETTING)?),
                get_setting: std::mem::transmute(resolve(id::DRS_GET_SETTING)?),
                enum_settings: std::mem::transmute(resolve(id::DRS_ENUM_SETTINGS)?),
                enum_available_setting_ids,
                enum_available_setting_values,
                get_setting_name_from_id,
                delete_profile_setting: std::mem::transmute(resolve(
                    id::DRS_DELETE_PROFILE_SETTING,
                )?),
                enum_applications: std::mem::transmute(resolve(id::DRS_ENUM_APPLICATIONS)?),
                find_application: std::mem::transmute(resolve(id::DRS_FIND_APPLICATION_BY_NAME)?),
                get_base_profile: std::mem::transmute(resolve(id::DRS_GET_BASE_PROFILE)?),
                _module: module,
            })
        }
    }
}

/// Дескриптор профиля драйвера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile(*mut c_void);

/// Сведения профиля, нужные резервному копированию.
#[derive(Debug, Clone)]
struct ProfileDetails {
    name: String,
    is_predefined: bool,
}

/// Настройка, прочитанная из профиля.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingEntry {
    /// Числовой идентификатор настройки.
    pub id: u32,
    /// Значение: у числовых настроек это само число.
    pub value: u32,
    /// Откуда взято значение (`NVDRS_SETTING_LOCATION`).
    pub owner: u32,
}

/// Открытая сессия настроек драйвера.
///
/// Пока сессия жива, база загружена в память; изменения попадают в систему
/// только после [`Drs::save`].
pub struct Drs {
    library: Library,
    session: *mut c_void,
}

/// NVAPI можно вызывать из другого потока, а не из создавшего: сессия не
/// привязана к потоку. Одновременные вызовы из двух потоков не допускаются
/// — за этим следит вызывающий.
unsafe impl Send for Drs {}

impl Drs {
    /// Открывает сессию и загружает настройки.
    pub fn open() -> Result<Self> {
        let library = Library::load()?;

        // SAFETY: инициализация NVAPI идемпотентна.
        let status = unsafe { (library.initialize)() };
        if status != NVAPI_OK {
            bail!("NVAPI не инициализировалась: код {status}");
        }

        let mut session: *mut c_void = ptr::null_mut();
        // SAFETY: указатель — на живую переменную.
        let status = unsafe { (library.create_session)(&mut session) };
        if status != NVAPI_OK || session.is_null() {
            bail!("сессия настроек драйвера не открылась: код {status}");
        }

        // SAFETY: сессия только что создана.
        let status = unsafe { (library.load_settings)(session) };
        if status != NVAPI_OK {
            unsafe { (library.destroy_session)(session) };
            bail!("настройки драйвера не загрузились: код {status}");
        }

        Ok(Self { library, session })
    }

    /// Глобальный профиль: настройки, которые действуют по умолчанию.
    pub fn base(&self) -> Result<Profile> {
        let mut handle: *mut c_void = ptr::null_mut();
        // SAFETY: сессия жива, указатель — на живую переменную.
        let status = unsafe { (self.library.get_base_profile)(self.session, &mut handle) };
        if status != NVAPI_OK || handle.is_null() {
            bail!("базовый профиль не получен: код {status}");
        }
        Ok(Profile(handle))
    }

    /// Профиль по точному имени.
    pub fn find(&self, name: &str) -> Result<Option<Profile>> {
        let wanted = wide(name);
        let mut handle: *mut c_void = ptr::null_mut();
        // SAFETY: строка с завершающим нулём живёт до конца вызова.
        let status =
            unsafe { (self.library.find_profile)(self.session, wanted.as_ptr(), &mut handle) };
        if status == NVAPI_PROFILE_NOT_FOUND || handle.is_null() {
            return Ok(None);
        }
        if status != NVAPI_OK {
            bail!("профиль «{name}» не найден: код {status}");
        }
        Ok(Some(Profile(handle)))
    }

    /// Имена всех профилей, включая базовые. Нужны для списка в интерфейсе.
    pub fn names(&self) -> Vec<String> {
        self.profiles().into_iter().map(|(name, _)| name).collect()
    }

    /// Имена профилей и число приложений в каждом.
    pub fn profiles(&self) -> Vec<(String, u32)> {
        self.profile_handles()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|profile| self.info(profile))
            .collect()
    }

    /// Полный список профилей без молчаливого обрыва на ошибке драйвера.
    fn profile_handles(&self) -> Result<Vec<Profile>> {
        let mut profiles = Vec::new();
        for index in 0..10_000u32 {
            let mut handle: *mut c_void = ptr::null_mut();
            // SAFETY: сессия жива; перечисление заканчивается NVAPI_END_ENUMERATION,
            // когда индекс выходит за пределы.
            let status = unsafe { (self.library.enum_profiles)(self.session, index, &mut handle) };
            if status == NVAPI_END_ENUMERATION {
                break;
            }
            if status != NVAPI_OK || handle.is_null() {
                bail!("профиль №{index} не перечислен: код {status}");
            }
            profiles.push(Profile(handle));
        }
        if profiles.len() == 10_000 {
            bail!("драйвер вернул подозрительно много профилей");
        }
        Ok(profiles)
    }

    /// Сведения профиля, включая признак предопределённого профиля.
    fn profile_details(&self, profile: Profile) -> Result<ProfileDetails> {
        let mut info = ProfileInfo {
            version: PROFILE_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: структура полностью заполнена, буфер свой.
        let status = unsafe { (self.library.get_profile_info)(self.session, profile.0, &mut info) };
        if status != NVAPI_OK {
            bail!("сведения профиля не прочитались: код {status}");
        }
        Ok(ProfileDetails {
            name: narrow(&info.name),
            is_predefined: info.is_predefined != 0,
        })
    }

    /// Имена исполняемых файлов, привязанных к профилю.
    pub fn apps(&self, profile: Profile) -> Vec<String> {
        self.application_names(profile).unwrap_or_default()
    }

    /// Полный список приложений без молчаливого обрыва на ошибке драйвера.
    fn application_names(&self, profile: Profile) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut index = 0u32;
        loop {
            let mut app = Application {
                version: APPLICATION_VERSION,
                ..unsafe { std::mem::zeroed() }
            };
            let mut count = 1u32;
            // SAFETY: сессия и профиль живы, структура своя.
            let status = unsafe {
                (self.library.enum_applications)(
                    self.session,
                    profile.0,
                    index,
                    &mut count,
                    &mut app,
                )
            };
            if status == NVAPI_END_ENUMERATION || count == 0 {
                break;
            }
            if status != NVAPI_OK {
                bail!("приложения профиля не перечислены: код {status}");
            }
            let name = narrow(&app.app_name);
            if !name.is_empty() {
                names.push(name);
            }
            index = index.saturating_add(count);
            if index > 10_000 {
                bail!("драйвер вернул подозрительно много приложений");
            }
        }
        Ok(names)
    }

    /// Приложения простого профиля: только имя exe, без launcher/путей/команд.
    ///
    /// `None` означает, что профиль нельзя восстановить через формат Kvant:
    /// в нём есть метаданные приложения, которых в снимке нет.
    fn simple_apps(&self, profile: Profile) -> Result<Option<Vec<String>>> {
        let mut names = Vec::new();
        let mut index = 0u32;
        loop {
            let mut app = Application {
                version: APPLICATION_VERSION,
                ..unsafe { std::mem::zeroed() }
            };
            let mut count = 1u32;
            // SAFETY: сессия и профиль живы, структура своя.
            let status = unsafe {
                (self.library.enum_applications)(
                    self.session,
                    profile.0,
                    index,
                    &mut count,
                    &mut app,
                )
            };
            if status == NVAPI_END_ENUMERATION || count == 0 {
                break;
            }
            if status != NVAPI_OK {
                bail!("приложения профиля не перечислены: код {status}");
            }
            let name = narrow(&app.app_name);
            if name.is_empty()
                || app.is_predefined != 0
                || app.flags != 0
                || !narrow(&app.launcher).is_empty()
                || !narrow(&app.file_in_folder).is_empty()
                || !narrow(&app.command_line).is_empty()
            {
                return Ok(None);
            }
            names.push(name);
            index = index.saturating_add(count);
            if index > 10_000 {
                bail!("драйвер вернул подозрительно много приложений");
            }
        }
        Ok(Some(names))
    }

    /// Профиль, к которому привязан исполняемый файл.
    ///
    /// По этому имени драйвер узнаёт игру, поэтому поиск нужен, чтобы не
    /// создавать второй профиль для той же игры.
    pub fn find_app(&self, exe: &str) -> Result<Option<Profile>> {
        let wanted = wide(exe);
        let mut app = Application {
            version: APPLICATION_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        let mut handle: *mut c_void = ptr::null_mut();
        // SAFETY: строка с завершающим нулём жива до конца вызова.
        let status = unsafe {
            (self.library.find_application)(self.session, wanted.as_ptr(), &mut handle, &mut app)
        };
        if status == NVAPI_EXECUTABLE_NOT_FOUND
            || status == NVAPI_PROFILE_NOT_FOUND
            || handle.is_null()
        {
            return Ok(None);
        }
        if status != NVAPI_OK {
            bail!("приложение «{exe}» не нашлось: код {status}");
        }
        Ok(Some(Profile(handle)))
    }

    /// Имя профиля и число приложений в нём.
    pub fn info(&self, profile: Profile) -> Option<(String, u32)> {
        let mut info = ProfileInfo {
            version: PROFILE_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: структура полностью заполнена, буфер свой.
        let status = unsafe { (self.library.get_profile_info)(self.session, profile.0, &mut info) };
        if status != NVAPI_OK {
            return None;
        }
        Some((narrow(&info.name), info.apps))
    }

    /// Создаёт профиль для программы.
    ///
    /// `exe` — имя исполняемого файла, например `game.exe`: по нему драйвер
    /// узнаёт игру. Профиль появляется в базе только после [`Drs::save`].
    pub fn create(&self, name: &str, exe: &str) -> Result<Profile> {
        let mut info = ProfileInfo {
            version: PROFILE_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        put(&mut info.name, name);

        let mut handle: *mut c_void = ptr::null_mut();
        // SAFETY: структура заполнена, указатель — на живую переменную.
        let status = unsafe { (self.library.create_profile)(self.session, &mut info, &mut handle) };
        if status != NVAPI_OK || handle.is_null() {
            bail!("профиль «{name}» не создался: код {status}");
        }
        let profile = Profile(handle);

        if let Err(problem) = self.add_app(profile, exe, name) {
            // Полупрофиль без приложения бесполезен: убираем его сразу,
            // пока изменения ещё не сохранены.
            unsafe { (self.library.delete_profile)(self.session, profile.0) };
            return Err(problem);
        }

        Ok(profile)
    }

    /// Добавляет ещё одну привязку exe к профилю.
    pub fn add_app(&self, profile: Profile, exe: &str, friendly_name: &str) -> Result<()> {
        let mut app = Application {
            version: APPLICATION_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        put(&mut app.app_name, exe);
        put(&mut app.friendly_name, friendly_name);

        // SAFETY: приложение привязано к профилю из этой же сессии.
        let status =
            unsafe { (self.library.create_application)(self.session, profile.0, &mut app) };
        if status != NVAPI_OK {
            bail!("приложение «{exe}» не добавилось в профиль: код {status}");
        }
        Ok(())
    }

    /// Убирает привязку exe из профиля.
    pub fn delete_app(&self, profile: Profile, exe: &str) -> Result<()> {
        let wanted = wide(exe);
        // SAFETY: сессия и профиль живы, строка живёт до конца вызова.
        let status = unsafe {
            (self.library.delete_application)(self.session, profile.0, wanted.as_ptr())
        };
        if status == NVAPI_EXECUTABLE_NOT_FOUND {
            return Ok(());
        }
        if status != NVAPI_OK {
            bail!("приложение «{exe}» не удалилось из профиля: код {status}");
        }
        Ok(())
    }

    /// Удаляет профиль, кроме базового и предопределённых профилей драйвера.
    pub fn delete(&self, profile: Profile) -> Result<()> {
        let base = self.base()?;
        if profile.0 == base.0 || self.profile_details(profile)?.is_predefined {
            bail!("базовый и предопределённые профили удалять нельзя");
        }
        // SAFETY: профиль получен из этой же сессии и не является защищённым.
        let status = unsafe { (self.library.delete_profile)(self.session, profile.0) };
        if status != NVAPI_OK {
            bail!("профиль не удалился: код {status}");
        }
        Ok(())
    }

    /// Все числовые настройки профиля.
    ///
    /// Драйвер перечисляет их по одной, поэтому вызовов столько же, сколько
    /// настроек. Пустой список означает, что профиль ничего не задаёт сам и
    /// всё берёт из базового.
    pub fn settings(&self, profile: Profile) -> Vec<SettingEntry> {
        self.setting_entries(profile).unwrap_or_default()
    }

    /// Полный список DWORD-настроек без молчаливого обрыва на ошибке.
    fn setting_entries(&self, profile: Profile) -> Result<Vec<SettingEntry>> {
        let mut entries = Vec::new();
        let mut index = 0u32;
        loop {
            let mut value = Setting {
                version: SETTING_VERSION,
                ..unsafe { std::mem::zeroed() }
            };
            let mut count = 1u32;
            // SAFETY: сессия и профиль живы, структура своя.
            let status = unsafe {
                (self.library.enum_settings)(self.session, profile.0, index, &mut count, &mut value)
            };
            if status == NVAPI_END_ENUMERATION || count == 0 {
                break;
            }
            if status != NVAPI_OK {
                bail!("настройки профиля не перечислены: код {status}");
            }
            if value.kind == DWORD_TYPE {
                entries.push(SettingEntry {
                    id: value.id,
                    value: value.current.value,
                    owner: value.location,
                });
            }
            index = index.saturating_add(count);
            if index > 100_000 {
                bail!("драйвер вернул подозрительно много настроек");
            }
        }
        Ok(entries)
    }

    /// Текущее числовое значение настройки.
    pub fn get_u32(&self, profile: Profile, setting: u32) -> Option<u32> {
        self.try_get_u32(profile, setting).ok().flatten()
    }

    /// То же, но с различением «настройки нет» и настоящей ошибки.
    pub fn try_get_u32(&self, profile: Profile, setting: u32) -> Result<Option<u32>> {
        let mut value = Setting {
            version: SETTING_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: структура полностью заполнена, буфер свой.
        let status =
            unsafe { (self.library.get_setting)(self.session, profile.0, setting, &mut value) };
        if status == NVAPI_SETTING_NOT_FOUND {
            return Ok(None);
        }
        if status != NVAPI_OK {
            bail!("настройка 0x{setting:08x} не прочиталась: код {status}");
        }
        if value.kind != DWORD_TYPE {
            return Ok(None);
        }
        Ok(Some(value.current.value))
    }

    /// Ставит числовое значение настройки.
    ///
    /// Значение уходит в загруженную копию базы: чтобы оно подействовало,
    /// нужен [`Drs::save`].
    pub fn set_u32(&self, profile: Profile, setting: u32, value: u32) -> Result<()> {
        let mut setting_value = Setting {
            version: SETTING_VERSION,
            ..unsafe { std::mem::zeroed() }
        };
        setting_value.id = setting;
        setting_value.kind = DWORD_TYPE;
        setting_value.location = CURRENT_PROFILE_LOCATION;
        setting_value.current.value = value;

        // SAFETY: структура заполнена ровно так, как ждёт драйвер.
        let status =
            unsafe { (self.library.set_setting)(self.session, profile.0, &mut setting_value) };
        if status != NVAPI_OK {
            bail!("настройка 0x{setting:08x} не принята: код {status}");
        }
        Ok(())
    }

    /// Убирает настройку из профиля: снова действует значение драйвера.
    pub fn reset_u32(&self, profile: Profile, setting: u32) -> Result<()> {
        // SAFETY: сессия и профиль живы.
        let status =
            unsafe { (self.library.delete_profile_setting)(self.session, profile.0, setting) };
        if status == NVAPI_SETTING_NOT_FOUND {
            return Ok(());
        }
        if status != NVAPI_OK {
            bail!("настройка 0x{setting:08x} не сбросилась: код {status}");
        }
        Ok(())
    }

    /// Идентификаторы настроек, которые поддерживает установленный драйвер.
    ///
    /// Справочник настроек один для всех версий драйвера, а конкретная
    /// версия знает не все. Без фильтра интерфейс показывал бы настройки,
    /// которые нельзя прочитать и записать.
    pub fn available_setting_ids(&self) -> Result<Vec<u32>> {
        let Some(enumerate) = self.library.enum_available_setting_ids else {
            bail!("драйвер не умеет перечислять настройки");
        };
        let mut ids = vec![0u32; 4096];
        let mut count = ids.len() as u32;
        // SAFETY: буфер принадлежит нам, драйвер заполняет не больше count.
        let status = unsafe { enumerate(ids.as_mut_ptr(), &mut count) };
        if status != NVAPI_OK {
            bail!("список настроек драйвера не получен: код {status}");
        }
        if count == 0 {
            bail!("драйвер вернул пустой список настроек");
        }
        ids.truncate(count.min(ids.len() as u32) as usize);
        Ok(ids)
    }

    /// Имя настройки, которое сообщает сам драйвер.
    pub fn setting_name(&self, setting: u32) -> Option<String> {
        let call = self.library.get_setting_name_from_id?;
        let mut buffer: NvString = [0; STRING_MAX];
        // SAFETY: буфер нужного размера, строку пишет драйвер.
        let status = unsafe { call(setting, buffer.as_mut_ptr()) };
        if status != NVAPI_OK {
            return None;
        }
        Some(narrow(&buffer))
    }

    /// Значение драйвера по умолчанию для настройки.
    ///
    /// Профиль может ничего не задавать, но драйвер всё равно сообщает, что
    /// будет применено. Без этого значения интерфейс показывал бы «по
    /// умолчанию» вместо реального режима для каждой настройки.
    /// Является ли идентификатор доступной DWORD-настройкой этого драйвера.
    pub fn is_dword_setting(&self, setting: u32) -> Result<bool> {
        if !self.available_setting_ids()?.contains(&setting) {
            return Ok(false);
        }
        Ok(self.default_u32(setting).is_some())
    }

    pub fn default_u32(&self, setting: u32) -> Option<u32> {
        let enumerate = self.library.enum_available_setting_values?;
        // 414 КБ: заголовок и 100 вариантов по 4100 байт. Буфер в куче,
        // потому что на стеке он занял бы почти полмегабайта.
        let mut storage = vec![0u32; size_of::<SettingValues>() / size_of::<u32>()];
        let values = storage.as_mut_ptr().cast::<SettingValues>();
        // SAFETY: выровненный буфер нужного размера, инициализирован нулями.
        unsafe {
            (*values).version = SETTING_VALUES_VERSION;
            (*values).count = SETTING_VALUES_MAX as u32;
            let mut count = SETTING_VALUES_MAX as u32;
            let status = enumerate(setting, &mut count, values);
            if status != NVAPI_OK || (*values).kind != DWORD_TYPE {
                return None;
            }
            Some((*values).default.value)
        }
    }

    /// Значения каталога для выбранного профиля.
    ///
    /// Настройки, которых в профиле нет, возвращаются без значения: это не
    /// ноль, а «как решит драйвер». Смешивать эти случаи нельзя — иначе
    /// интерфейс показывал бы выключенную вертикальную синхронизацию там,
    /// где она на самом деле не задана.
    ///
    /// Значения читаются одним перечислением профиля, а не запросом на
    /// каждую настройку: каталог большой, и отдельные вызовы были бы
    /// заметно медленнее.
    pub fn panel(&self, profile: Profile) -> Vec<kv_core::ipc::NvidiaSetting> {
        let available_ids = self.available_setting_ids().ok();
        let available: Option<HashSet<u32>> = available_ids
            .as_ref()
            .map(|ids| ids.iter().copied().collect());
        let values: HashMap<u32, u32> = self
            .settings(profile)
            .into_iter()
            .map(|entry| (entry.id, entry.value))
            .collect();

        let catalog_ids: HashSet<u32> = catalog().iter().map(|spec| spec.id).collect();
        let mut settings: Vec<kv_core::ipc::NvidiaSetting> = catalog()
            .iter()
            .filter(|spec| {
                available
                    .as_ref()
                    .map(|available| available.contains(&spec.id))
                    .unwrap_or(true)
            })
            .map(|spec| {
                let value = values.get(&spec.id).copied();
                let default_value = if value.is_none() {
                    self.default_u32(spec.id)
                } else {
                    None
                };
                kv_core::ipc::NvidiaSetting {
                    key: spec.key.clone(),
                    name: spec.name.clone(),
                    group: spec.group.clone(),
                    id: spec.id,
                    value,
                    default_value,
                    options: spec
                        .options
                        .iter()
                        .map(|option| kv_core::ipc::NvidiaOption {
                            key: option.key.clone(),
                            label: option.label.clone(),
                            value: option.value,
                        })
                        .collect(),
                    min: spec.min,
                    max: spec.max,
                    description: spec.description.clone(),
                }
            })
            .collect();

        // Настройки, которых нет в справочнике, но которые знает этот
        // драйвер: показываем числом в «Прочем». Имя берём у драйвера, а
        // если он его не знает — оставляем идентификатор.
        if let Some(ids) = available_ids {
            let mut seen = HashSet::new();
            let mut extra = 0usize;
            for id in ids {
                if extra >= 80 || !seen.insert(id) || catalog_ids.contains(&id) {
                    continue;
                }
                // Безымянные и неизвестные идентификаторы пропускаем: их
                // тысячи, и запрос значения для каждого — лишний риск
                // уронить драйвер при открытии вкладки.
                let Some(name) = self.setting_name(id).filter(|name| !name.trim().is_empty())
                else {
                    continue;
                };
                let Some(default_value) = self.default_u32(id) else {
                    continue;
                };
                extra += 1;
                settings.push(kv_core::ipc::NvidiaSetting {
                    key: extra_setting_key(id),
                    name,
                    group: "advanced".to_string(),
                    id,
                    value: values.get(&id).copied(),
                    default_value: Some(default_value),
                    options: Vec::new(),
                    min: 0,
                    max: u32::MAX,
                    description: None,
                });
            }
        }

        settings
    }

    /// Сохраняет изменения в базу драйвера.
    pub fn save(&self) -> Result<()> {
        // SAFETY: сессия жива.
        let status = unsafe { (self.library.save_settings)(self.session) };
        if status != NVAPI_OK {
            bail!("настройки драйвера не сохранились: код {status}");
        }
        Ok(())
    }
}

impl Drop for Drs {
    fn drop(&mut self) {
        // SAFETY: сессия создана нами и ещё не закрыта.
        unsafe {
            (self.library.destroy_session)(self.session);
        }
    }
}

/// Строка Rust → строка NVAPI.
fn wide(value: &str) -> NvString {
    let mut buffer = [0u16; STRING_MAX];
    for (slot, unit) in buffer
        .iter_mut()
        .zip(value.encode_utf16().take(STRING_MAX - 1))
    {
        *slot = unit;
    }
    buffer
}

/// Записывает строку в поле структуры.
fn put(field: &mut NvString, value: &str) {
    *field = wide(value);
}

/// Строка NVAPI → строка Rust.
fn narrow(value: &NvString) -> String {
    let length = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(STRING_MAX);
    OsString::from_wide(&value[..length])
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Раскладка структур повторяет заголовок NVIDIA: ошибка здесь
    /// означала бы, что драйвер читает чужие поля.
    #[test]
    fn размеры_совпадают_с_заголовком() {
        assert_eq!(size_of::<SettingValue>(), 4100);
        assert_eq!(size_of::<Setting>(), 12_320);
        assert_eq!(size_of::<ProfileInfo>(), 4_116);
        assert_eq!(size_of::<Application>(), 20_492);
        assert_eq!(size_of::<SettingValues>(), 414_112);
        assert_eq!(SETTING_VERSION, 0x0001_3020);
        assert_eq!(PROFILE_VERSION, 0x0001_1014);
        assert_eq!(APPLICATION_VERSION, 0x0004_500C);
        assert_eq!(SETTING_VALUES_VERSION, 0x0007_51A0);
    }

    #[test]
    fn каталог_настроек_читается() {
        let catalog = catalog();
        assert!(catalog.len() > 500, "каталог подозрительно короткий");
        let mut keys = HashSet::new();
        for setting in catalog {
            assert!(keys.insert(&setting.key), "повтор ключа {}", setting.key);
            assert!(!setting.name.is_empty(), "пустое имя у {}", setting.key);
            assert!(
                [
                    "compat",
                    "sync",
                    "aa",
                    "texture",
                    "upscaling",
                    "render",
                    "system",
                    "sli",
                    "stereo",
                    "opengl",
                    "advanced"
                ]
                .contains(&setting.group.as_str()),
                "неизвестная группа {}",
                setting.group
            );
        }
        assert_eq!(setting_id("vsync"), Some(settings::VSYNCMODE));
        assert_eq!(setting_id("fps_limit"), Some(settings::FRL_FPS));
        assert_eq!(setting_id("shader_cache"), Some(settings::SHADER_CACHE));
    }

    #[test]
    fn ключи_неизвестных_настроек_разбираются() {
        assert_eq!(extra_setting_key(0x00ab_cdef), "extra_00abcdef");
        assert_eq!(extra_setting_id("extra_00abcdef"), Some(0x00ab_cdef));
        assert_eq!(extra_setting_id("extra_"), None);
        assert_eq!(extra_setting_id("extra_zz"), None);
        assert_eq!(extra_setting_id("vsync"), None);
    }

    #[test]
    fn dword_настройка_проверяется_по_доступным_значениям() {
        let Ok(drs) = Drs::open() else {
            eprintln!("NVAPI недоступна — тест пропущен");
            return;
        };
        let Ok(ids) = drs.available_setting_ids() else {
            return;
        };
        let Some(id) = ids.into_iter().find(|id| drs.default_u32(*id).is_some()) else {
            return;
        };
        assert!(drs.is_dword_setting(id).unwrap());
        assert!(!drs.is_dword_setting(u32::MAX).unwrap());
    }

    #[test]
    fn строки_переводятся_в_обе_стороны() {
        let text = wide("Cyberpunk 2077");
        assert_eq!(narrow(&text), "Cyberpunk 2077");
    }
}
