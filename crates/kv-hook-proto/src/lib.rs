//! Общий протокол `kv-hook.dll` и агента.
//!
//! Обе стороны читают один и тот же блок разделяемой памяти. Поля, которые
//! пишет одна сторона и читает другая, меняются только атомарно: обычная
//! запись в общую память не даёт ни видимости, ни порядка.
//!
//! ## Что чем владеет
//!
//! * DLL пишет: `magic`, `seq`, `frames`, `last_frame_qpc`, `pid`,
//!   `protocol`, `dll_version`, размеры и формат кадра, `generation`,
//!   `error`.
//! * Агент пишет: `state` (идёт запись или нет) и `target_fps`.
//!
//! ## Почему текстура, а не пиксели
//!
//! Кадр забирается из видеопамяти игры общей текстурой Direct3D. Копирование
//! в память процесса на каждом кадре стоило бы миллисекунды и останавливало
//! бы игру; общая текстура остаётся на видеокарте и копируется аппаратно.

/// Метка, по которой агент отличает свой блок от чужого.
pub const MAGIC: u64 = 0x3154_4E41_564B_4844;

/// Версия протокола. Несовпадение означает, что DLL и агент собраны
/// из разных версий, и общий блок читать нельзя.
///
/// 2 — добавлены данные внутриигрового оверлея; 3 — прицел;
/// 4 — живой цветовой фильтр игры.
pub const PROTOCOL_VERSION: u32 = 4;

/// Размер общего блока. Полей немного, но блок выровнен по странице:
/// так его можно расширять, не меняя имя.
pub const MAP_BYTES: usize = 4096;

/// Префикс имени блока управления.
pub const CONTROL_PREFIX: &str = "Local\\KvantHookControl_";

/// Префикс имени общей текстуры кадра.
pub const FRAME_PREFIX: &str = "KvantHookFrame_";

/// Запись не идёт: DLL только держит перехват.
pub const STATE_IDLE: u32 = 0;

/// Агент просит кадры.
pub const STATE_ACTIVE: u32 = 1;

pub const ERROR_NONE: u32 = 0;
/// Формат заднего буфера не BGRA8: кодировщик такой кадр не примет.
pub const ERROR_FORMAT: u32 = 1;
/// У заднего буфера больше одной подвыборки (MSAA).
pub const ERROR_MULTISAMPLE: u32 = 2;
/// Не удалось создать общую текстуру.
pub const ERROR_TEXTURE: u32 = 3;
/// Не удалось получить задний буфер.
pub const ERROR_BUFFER: u32 = 4;
/// Не удалось включить перехват Present.
pub const ERROR_HOOK: u32 = 5;

/// Сколько строк показателей помещается в оверлей.
pub const HUD_LINES: usize = 8;
/// Длина подписи строки в UTF-16.
pub const HUD_LABEL_UNITS: usize = 24;
/// Длина значения строки в UTF-16.
pub const HUD_VALUE_UNITS: usize = 40;
/// Длина заголовка оверлея в UTF-16.
pub const HUD_TITLE_UNITS: usize = 32;

/// Одна строка показателей внутриигрового оверлея.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HudLine {
    pub label: [u16; HUD_LABEL_UNITS],
    pub value: [u16; HUD_VALUE_UNITS],
}

/// Блок управления, разделяемый между игрой и агентом.
#[repr(C)]
pub struct Control {
    pub magic: u64,
    pub seq: u64,
    pub frames: u64,
    pub last_frame_qpc: u64,
    pub pid: u32,
    pub protocol: u32,
    pub dll_version: u32,
    pub state: u32,
    pub target_fps: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub generation: u32,
    pub error: u32,
    pub error_extra: u32,
    pub reserved: u32,

    /// Агент просит рисовать внутриигровой оверлей.
    pub hud_active: u32,
    /// Счётчик записи HUD: нечётный — идёт запись строк.
    pub hud_seq: u32,
    /// Бит 0 — рисовать заголовок; остальные зарезервированы.
    pub hud_flags: u32,
    /// 0 — слева сверху, 1 — справа сверху, 2 — слева снизу, 3 — справа снизу.
    pub hud_position: u32,
    /// Масштаб в битах f32.
    pub hud_scale_bits: u32,
    /// Прозрачность в битах f32.
    pub hud_opacity_bits: u32,
    /// Рисовать оверлей до захвата, чтобы он попал в запись.
    pub hud_record: u32,
    /// Идёт запись.
    pub hud_recording: u32,
    /// Запись на паузе.
    pub hud_paused: u32,
    /// Включён буфер моментов.
    pub hud_replay: u32,
    /// Сколько секунд идёт запись.
    pub hud_seconds: u32,
    /// Сколько строк заполнено.
    pub hud_line_count: u32,
    pub hud_crosshair: u32,
    pub hud_crosshair_style: u32,
    pub hud_crosshair_size: u32,
    pub hud_crosshair_thickness: u32,
    pub hud_crosshair_gap: u32,
    /// Цвет 0x00RRGGBB.
    pub hud_crosshair_color: u32,
    pub hud_crosshair_outline: u32,
    pub hud_crosshair_opacity_bits: u32,
    pub hud_title: [u16; HUD_TITLE_UNITS],
    pub hud_lines: [HudLine; HUD_LINES],

    /// Агент просит применить живой цветовой фильтр к кадру игры.
    pub filter_active: u32,
    /// Яркость в битах f32.
    pub filter_brightness_bits: u32,
    /// Контраст в битах f32.
    pub filter_contrast_bits: u32,
    /// Насыщенность в битах f32.
    pub filter_saturation_bits: u32,
    /// Гамма в битах f32.
    pub filter_gamma_bits: u32,
    /// Теплота в битах f32.
    pub filter_temperature_bits: u32,
}

macro_rules! field_atomic {
    ($($method:ident => $field:ident : $atomic:ident),* $(,)?) => {
        impl Control {
            $(
                /// Доступ к полю как к атому.
                ///
                /// # Safety
                ///
                /// `ptr` должен указывать на живой отображённый блок управления
                /// до окончания использования возвращённой ссылки.
                #[inline]
                pub unsafe fn $method(ptr: *mut Control) -> &'static std::sync::atomic::$atomic {
                    // SAFETY: поле лежит внутри блока и выровнено так же,
                    // как атомарный тип: все u64 идут первыми, все u32
                    // имеют одинаковое выравнивание.
                    unsafe { &*std::ptr::addr_of!((*ptr).$field).cast() }
                }
            )*
        }
    };
}

field_atomic! {
    magic_at => magic: AtomicU64,
    seq_at => seq: AtomicU64,
    frames_at => frames: AtomicU64,
    last_frame_qpc_at => last_frame_qpc: AtomicU64,
    pid_at => pid: AtomicU32,
    protocol_at => protocol: AtomicU32,
    dll_version_at => dll_version: AtomicU32,
    state_at => state: AtomicU32,
    target_fps_at => target_fps: AtomicU32,
    width_at => width: AtomicU32,
    height_at => height: AtomicU32,
    format_at => format: AtomicU32,
    generation_at => generation: AtomicU32,
    error_at => error: AtomicU32,
    error_extra_at => error_extra: AtomicU32,
    hud_active_at => hud_active: AtomicU32,
    hud_seq_at => hud_seq: AtomicU32,
    hud_flags_at => hud_flags: AtomicU32,
    hud_position_at => hud_position: AtomicU32,
    hud_scale_bits_at => hud_scale_bits: AtomicU32,
    hud_opacity_bits_at => hud_opacity_bits: AtomicU32,
    hud_record_at => hud_record: AtomicU32,
    hud_recording_at => hud_recording: AtomicU32,
    hud_paused_at => hud_paused: AtomicU32,
    hud_replay_at => hud_replay: AtomicU32,
    hud_seconds_at => hud_seconds: AtomicU32,
    hud_line_count_at => hud_line_count: AtomicU32,
    hud_crosshair_at => hud_crosshair: AtomicU32,
    hud_crosshair_style_at => hud_crosshair_style: AtomicU32,
    hud_crosshair_size_at => hud_crosshair_size: AtomicU32,
    hud_crosshair_thickness_at => hud_crosshair_thickness: AtomicU32,
    hud_crosshair_gap_at => hud_crosshair_gap: AtomicU32,
    hud_crosshair_color_at => hud_crosshair_color: AtomicU32,
    hud_crosshair_outline_at => hud_crosshair_outline: AtomicU32,
    hud_crosshair_opacity_bits_at => hud_crosshair_opacity_bits: AtomicU32,
    filter_active_at => filter_active: AtomicU32,
    filter_brightness_bits_at => filter_brightness_bits: AtomicU32,
    filter_contrast_bits_at => filter_contrast_bits: AtomicU32,
    filter_saturation_bits_at => filter_saturation_bits: AtomicU32,
    filter_gamma_bits_at => filter_gamma_bits: AtomicU32,
    filter_temperature_bits_at => filter_temperature_bits: AtomicU32,
}

/// Имя блока управления для процесса игры.
pub fn control_name(pid: u32) -> String {
    format!("{CONTROL_PREFIX}{pid}")
}

/// Имя общей текстуры кадра.
///
/// Поколение меняется при смене разрешения или формата: агент по нему
/// понимает, что старую текстуру пора открыть заново.
pub fn frame_name(pid: u32, generation: u32) -> String {
    format!("{FRAME_PREFIX}{pid}_{generation}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn блок_управления_влезает_в_страницу() {
        assert!(std::mem::size_of::<Control>() <= MAP_BYTES);
        assert_eq!(std::mem::align_of::<Control>(), 8);
    }

    #[test]
    fn поля_лежат_по_ожидаемым_смещениям() {
        assert_eq!(std::mem::offset_of!(Control, magic), 0);
        assert_eq!(std::mem::offset_of!(Control, seq), 8);
        assert_eq!(std::mem::offset_of!(Control, generation) % 4, 0);
        assert_eq!(std::mem::offset_of!(Control, hud_active) % 4, 0);
        assert_eq!(std::mem::offset_of!(Control, hud_lines) % 4, 0);
    }

    #[test]
    fn оверлей_помещается_в_блок() {
        assert!(std::mem::size_of::<Control>() <= MAP_BYTES);
        assert_eq!(
            std::mem::size_of::<HudLine>(),
            (HUD_LABEL_UNITS + HUD_VALUE_UNITS) * 2
        );
    }

    #[test]
    fn имена_содержат_идентификатор_процесса() {
        assert_eq!(control_name(42), "Local\\KvantHookControl_42");
        assert_eq!(frame_name(42, 3), "KvantHookFrame_42_3");
    }
}
