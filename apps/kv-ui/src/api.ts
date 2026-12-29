/**
 * Мост к фоновому агенту.
 *
 * Прямо из окна обращаться к IPC нельзя: это локальный сокет, а не веб-сокет.
 * Поэтому окно вызывает команды Rust-части (`invoke`), а та уже спрашивает
 * агента. Так логика протокола остаётся в одном месте — в `kv-core`.
 */

import { invoke } from "@tauri-apps/api/core";

import type {
  AppUpdateState,
  AudioDevices,
  AudioLevels,
  CaptureEntry,
  ComponentCatalog,
  Config,
  ConfigPatch,
  DriverEntry,
  GameInfo,
  GpuPreference,
  NvidiaAppInfo,
  NvidiaPreset,
  NvidiaProfileEntry,
  NvidiaView,
  DisplayInfo,
  Progress,
  PttTest,
  RecordingPreview,
  Response,
  State,
  TweakInfo,
} from "./types";

/** Ошибка с текстом от агента. */
export class AgentError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AgentError";
  }
}

/** Агент не отвечает. */
export class AgentUnavailable extends Error {
  constructor() {
    super("Фоновый агент не запущен.");
    this.name = "AgentUnavailable";
  }
}

/**
 * Отправляет запрос агенту через Rust-мост.
 *
 * Команда Tauri возвращает JSON **строкой**: так протокол не дублируется на
 * стороне окна и новые запросы агента не требуют пересборки фронтенда.
 * Разбор строки — единственное место, где окно знает о формате.
 */
async function call(command: string, args?: Record<string, unknown>): Promise<Response> {
  let raw: string;
  try {
    raw = await invoke<string>(command, args);
  } catch (e) {
    const text = String(e);
    if (text.includes("не удалось подключиться") || text.includes("агент")) {
      throw new AgentUnavailable();
    }
    throw new AgentError(text);
  }

  let parsed: Response;
  try {
    parsed = JSON.parse(raw) as Response;
  } catch {
    throw new AgentError(`ответ агента не разобран: ${raw.slice(0, 120)}`);
  }

  return parsed;
}

/** Разворачивает ответ: успех отдаёт данные, ошибка — бросает исключение. */
function unwrap<T>(response: Response, key: string): T {
  if (response.t === "error") {
    throw new AgentError(response.message);
  }
  if (response.t !== key) {
    throw new AgentError(`агент ответил неожиданно: ${response.t}`);
  }
  return response as unknown as T;
}

export const api = {
  /** Отвечает ли агент. */
  async ping(): Promise<boolean> {
    return invoke<boolean>("agent_ping");
  },

  /**
   * Запускает фонового агента, если он не отвечает.
   *
   * Нужна пользователю ровно тогда, когда он и не знает, что делать: окно
   * открыто, а программа молчит.
   */
  async startAgent(): Promise<boolean> {
    return invoke<boolean>("agent_start");
  },

  /**
   * Проверяет агента и поднимает, если его нет.
   *
   * Вызывается при открытии окна: открытое окно без агента бесполезно.
   */
  async ensureAgent(): Promise<boolean> {
    return invoke<boolean>("agent_ensure");
  },

  async state(): Promise<State> {
    return unwrap<State>(await call("agent_request", { json: '{"t":"get_state"}' }), "state");
  },

  async config(): Promise<Config> {
    return unwrap<Config>(await call("agent_request", { json: '{"t":"get_config"}' }), "config");
  },

  /** Текстовый отчёт диагностики. */
  async diagnostics(): Promise<string> {
    const response = await call("agent_request", { json: '{"t":"diagnostics"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "diagnostics") {
      throw new AgentError(`ожидался отчёт диагностики, получен ${response.t}`);
    }
    return response.report;
  },

  /** Открывает папку, в которой лежит журнал агента. */
  async openLogFolder(): Promise<void> {
    const response = await call("agent_request", { json: '{"t":"open_log_folder"}' });
    if (response.t === "error") throw new AgentError(response.message);
  },

  /** Показывает или прячет панель оверлея. */
  async setOverlay(visible: boolean): Promise<void> {
    const request = JSON.stringify({ t: "set_overlay", visible });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
  },

  /** Показывает или прячет большой интерактивный оверлей. */
  async setBigOverlay(visible: boolean): Promise<void> {
    const request = JSON.stringify({ t: "set_big_overlay", visible });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
  },

  /** Открывает внешнюю ссылку в браузере по умолчанию. */
  async openUrl(url: string): Promise<void> {
    await invoke("open_url", { url });
  },

  async patch(patch: ConfigPatch): Promise<Config> {
    const request = JSON.stringify({ t: "patch_config", patch });
    return unwrap<Config>(await call("agent_request", { json: request }), "config");
  },

  async refreshDrivers(): Promise<DriverEntry[]> {
    const response = await call("agent_request", { json: '{"t":"refresh_drivers"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "drivers") throw new AgentError(`ожидался список драйверов, получен ${response.t}`);
    return response.drivers;
  },

  async components(version?: string): Promise<ComponentCatalog | null> {
    const request = JSON.stringify({ t: "components", version: version ?? null });
    const response = await call("agent_request", { json: request });

    // Пока драйвер не скачан, состава ещё нет — это не ошибка, а пустой
    // раздел с подсказкой.
    if (response.t === "error" && response.message.includes("скачана")) {
      return null;
    }
    return unwrap<ComponentCatalog>(response, "components");
  },

  /** Проверяет, есть ли новая версия программы на GitHub. */
  async checkAppUpdate(): Promise<AppUpdateState> {
    const response = await call("agent_request", { json: '{"t":"check_app_update"}' });
    return unwrap<AppUpdateState>(response, "app_update");
  },

  /** Скачивает найденное обновление программы. */
  async downloadAppUpdate(): Promise<AppUpdateState> {
    const response = await call("agent_request", { json: '{"t":"download_app_update"}' });
    return unwrap<AppUpdateState>(response, "app_update");
  },

  /** Устанавливает скачанное обновление и перезапускает программу. */
  async installAppUpdate(): Promise<AppUpdateState> {
    const response = await call("agent_request", { json: '{"t":"install_app_update"}' });
    return unwrap<AppUpdateState>(response, "app_update");
  },

  /** Каталог настроек модификации: реестр и режим установки. */
  async customizations(): Promise<TweakInfo[]> {
    const response = await call("agent_request", { json: '{"t":"get_customizations"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "customizations") throw new AgentError(`ожидался каталог настроек, получен ${response.t}`);
    return response.tweaks;
  },

  async download(version: string): Promise<void> {
    const request = JSON.stringify({
      t: "download_driver",
      version: { version, catalog_id: null, channel: "game-ready" },
    });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async install(version: string): Promise<void> {
    const request = JSON.stringify({
      t: "install_driver",
      version: { version, catalog_id: null, channel: "game-ready" },
      profile: null,
    });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async cancel(): Promise<void> {
    const response = await call("agent_request", { json: '{"t":"cancel_driver_op"}' });
    if (response.t === "error") throw new AgentError(response.message);
  },

  /** Ход текущей операции: что скачано и сколько осталось. */
  async progress(): Promise<Progress | null> {
    const response = await call("agent_request", {
      json: JSON.stringify({ t: "get_progress" }),
    });
    if (response.t !== "progress") return null;
    return response;
  },

  /** Подписывает окно на события агента: ход скачивания и установки. */
  async watchAgent(): Promise<void> {
    await invoke("agent_watch");
  },

  /** Удаляет скачанный установщик версии. */
  async deleteDownload(version: string): Promise<void> {
    unwrap(
      await call("agent_request", {
        json: JSON.stringify({ t: "delete_download", version }),
      }),
      "ok",
    );
  },

  /** Готовит скачанный драйвер: распаковывает и вырезает лишнее. */
  async optimize(version: string): Promise<void> {
    unwrap(
      await call("agent_request", {
        json: JSON.stringify({ t: "optimize_driver", version }),
      }),
      "ok",
    );
  },

  async clearCache(): Promise<void> {
    unwrap(await call("agent_request", { json: '{"t":"clear_driver_cache"}' }), "ok");
  },

  /** Открыть папку с записями. */
  async openCaptures(): Promise<void> {
    unwrap(await call("agent_request", { json: '{"t":"open_captures_folder"}' }), "ok");
  },

  /** Начать или остановить запись.
   *
   * `hook` — решение пользователя о DLL-режиме в игре с античитом:
   * `true` — подтвердил, `false` — отказался. Без значения агент решает
   * сам и в игре с античитом DLL не загружает.
   */
  async setRecording(active: boolean, hook?: boolean): Promise<void> {
    unwrap(
      await call("agent_request", {
        json: JSON.stringify({ t: "set_recording", active, hook }),
      }),
      "ok",
    );
  },

  /** Приостановить запись или продолжить её. */
  async setRecordingPaused(paused: boolean): Promise<void> {
    unwrap(
      await call("agent_request", {
        json: JSON.stringify({ t: "set_recording_paused", paused }),
      }),
      "ok",
    );
  },

  /** Включить или выключить кольцо моментов. */
  async setReplay(active: boolean, hook?: boolean): Promise<void> {
    unwrap(
      await call("agent_request", {
        json: JSON.stringify({ t: "set_replay", active, hook }),
      }),
      "ok",
    );
  },

  /** Названия игр для выбора, в каких включать моменты. */
  async replayGames(): Promise<string[]> {
    const response = await call("agent_request", { json: '{"t":"get_replay_games"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "replay_games") {
      throw new AgentError(`ожидался список игр, получен ${response.t}`);
    }
    return response.games;
  },

  /** Звуковые устройства: воспроизведение и запись. */
  async audioDevices(): Promise<AudioDevices> {
    const response = await call("agent_request", { json: '{"t":"list_audio_devices"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "audio_devices") {
      throw new AgentError(`ожидался список устройств, получен ${response.t}`);
    }
    return { system: response.system, microphone: response.microphone };
  },

  async audioLevels(): Promise<AudioLevels> {
    const response = await call("agent_request", { json: '{"t":"get_audio_levels"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "audio_levels") {
      throw new AgentError(`ожидались уровни звука, получен ${response.t}`);
    }
    return response.levels;
  },

  async recordingPreview(): Promise<RecordingPreview> {
    const response = await call("agent_request", { json: '{"t":"recording_preview"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "recording_preview") {
      throw new AgentError(`ожидался предпросмотр, получен ${response.t}`);
    }
    return {
      png_base64: response.png_base64,
      width: response.width,
      height: response.height,
    };
  },

  async testPushToTalk(): Promise<PttTest> {
    const response = await call("agent_request", { json: '{"t":"test_push_to_talk"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "ptt_test") {
      throw new AgentError(`ожидался тест push-to-talk, получен ${response.t}`);
    }
    return {
      binding: response.binding,
      configured: response.configured,
      pressed: response.pressed,
    };
  },

  /** Сохранить последние секунды в файл. */
  async saveMoment(): Promise<void> {
    unwrap(await call("agent_request", { json: '{"t":"save_moment","seconds":null}' }), "saved");
  },

  /** Сохранить highlight заданной длительности. */
  async saveHighlight(seconds: number): Promise<void> {
    const request = JSON.stringify({ t: "save_highlight", seconds });
    unwrap(await call("agent_request", { json: request }), "saved");
  },

  /** Сделать снимок экрана. Возвращает путь к сохранённому файлу. */
  async screenshot(): Promise<string> {
    const response = await call("agent_request", { json: '{"t":"screenshot"}' });
    return unwrap<{ path: string }>(response, "saved").path;
  },

  /** Файлы в папке записей, новые сверху. */
  async captures(): Promise<CaptureEntry[]> {
    const response = await call("agent_request", { json: '{"t":"list_captures"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "captures") {
      throw new AgentError(`ожидался список файлов, получен ${response.t}`);
    }
    return response.captures;
  },

  /** Открыть файл записи в программе по умолчанию. */
  async openCapture(name: string): Promise<void> {
    const request = JSON.stringify({ t: "open_capture", name });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Удалить файл записи. */
  async deleteCapture(name: string): Promise<void> {
    const request = JSON.stringify({ t: "delete_capture", name });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async renameCapture(name: string, newName: string): Promise<void> {
    const request = JSON.stringify({ t: "rename_capture", name, new_name: newName });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async shareCapture(name: string): Promise<void> {
    const request = JSON.stringify({ t: "share_capture", name });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async trimCapture(
    name: string,
    startSeconds: number,
    endSeconds: number,
  ): Promise<{ path: string; actual_start_seconds: number; actual_end_seconds: number }> {
    const request = JSON.stringify({
      t: "trim_capture",
      name,
      start_seconds: startSeconds,
      end_seconds: endSeconds,
    });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "capture_trimmed") {
      throw new AgentError(`ожидался результат обрезки, получен ${response.t}`);
    }
    return {
      path: response.path,
      actual_start_seconds: response.actual_start_seconds,
      actual_end_seconds: response.actual_end_seconds,
    };
  },

  /** Настройки драйвера: общие или конкретного профиля. */
  async nvidia(profile: string | null): Promise<NvidiaView> {
    const request = JSON.stringify({ t: "get_nvidia", profile });
    return unwrap<NvidiaView>(await call("agent_request", { json: request }), "nvidia");
  },

  /** Профиль драйвера по имени исполняемого файла игры. */
  async findNvidiaProfile(exe: string): Promise<NvidiaProfileEntry[]> {
    const request = JSON.stringify({ t: "find_nvidia_profile", exe });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "nvidia_profiles") {
      throw new AgentError(`ожидался профиль игры, получен ${response.t}`);
    }
    return response.profiles;
  },

  /** Состояние NVIDIA App и GeForce Experience. */
  async nvidiaApps(): Promise<NvidiaAppInfo[]> {
    const response = await call("agent_request", { json: '{"t":"get_nvidia_apps"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "nvidia_apps") {
      throw new AgentError(`ожидалось состояние приложений, получен ${response.t}`);
    }
    return response.apps;
  },

  /** Запускает официальный деинсталлятор NVIDIA App или GeForce Experience. */
  async removeNvidiaApp(id: string): Promise<void> {
    const request = JSON.stringify({ t: "remove_nvidia_app", id });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Установленные игры из поддерживаемых лаунчеров. */
  async games(): Promise<GameInfo[]> {
    const response = await call("agent_request", { json: '{"t":"get_installed_games"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "installed_games") {
      throw new AgentError(`ожидался список игр, получен ${response.t}`);
    }
    return response.games;
  },

  /** Выбрать GPU Windows для конкретного исполняемого файла. */
  async setGameGpuPreference(path: string, preference: GpuPreference): Promise<void> {
    const request = JSON.stringify({ t: "set_game_gpu_preference", path, preference });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Профили драйвера по части имени. */
  async searchNvidiaProfiles(query: string): Promise<NvidiaProfileEntry[]> {
    const request = JSON.stringify({ t: "search_nvidia_profiles", query, limit: 40 });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "nvidia_profiles") {
      throw new AgentError(`ожидался список профилей, получен ${response.t}`);
    }
    return response.profiles;
  },

  /** Изменить настройку драйвера; `null` — вернуть значение драйвера. */
  async setNvidiaSetting(
    profile: string | null,
    key: string,
    value: number | null,
  ): Promise<void> {
    const request = JSON.stringify({ t: "set_nvidia_setting", profile, key, value });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Применить атомарный пресет к общему или игровому профилю. */
  async applyNvidiaPreset(profile: string | null, preset: NvidiaPreset): Promise<void> {
    const request = JSON.stringify({ t: "apply_nvidia_preset", profile, preset });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Создать профиль драйвера для игры. */
  async createNvidiaProfile(name: string, exe: string): Promise<void> {
    const request = JSON.stringify({ t: "create_nvidia_profile", name, exe });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Удалить профиль драйвера. */
  async deleteNvidiaProfile(name: string): Promise<void> {
    const request = JSON.stringify({ t: "delete_nvidia_profile", name });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  /** Экспортирует DRS-снимок и предлагает путь сохранения. */
  async exportDrsBackup(): Promise<string | null> {
    const response = await call("agent_request", { json: '{"t":"export_drs_snapshot"}' });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "drs_snapshot") {
      throw new AgentError(`ожидался снимок DRS, получен ${response.t}`);
    }
    return await invoke<string | null>("save_drs_backup", { json: response.json });
  },

  /** Открывает DRS-снимок и восстанавливает его после подтверждения. */
  async importDrsBackup(): Promise<{
    profiles: number;
    settings: number;
    created_profiles: number;
    deleted_profiles: number;
  } | null> {
    const json = await invoke<string | null>("open_drs_backup");
    if (json === null) return null;
    const request = JSON.stringify({ t: "restore_drs_snapshot", json });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "drs_restored") {
      throw new AgentError(`ожидался итог восстановления DRS, получен ${response.t}`);
    }
    return {
      profiles: response.profiles,
      settings: response.settings,
      created_profiles: response.created_profiles,
      deleted_profiles: response.deleted_profiles,
    };
  },

  /** Выбрать exe игры в системном проводнике. `null` — окно закрыли. */
  async pickExecutable(): Promise<string | null> {
    return await invoke<string | null>("pick_executable");
  },

  /** Подключённые мониторы, режимы и цвет. */
  async displays(): Promise<DisplayInfo[]> {
    const request = JSON.stringify({ t: "get_displays" });
    const response = await call("agent_request", { json: request });
    if (response.t === "error") throw new AgentError(response.message);
    if (response.t !== "displays") {
      throw new AgentError(`ожидался список мониторов, получен ${response.t}`);
    }
    return response.displays;
  },

  async applyDisplayMode(
    device: string,
    width: number,
    height: number,
    refresh: number,
    orientation: number,
  ): Promise<void> {
    const request = JSON.stringify({
      t: "apply_display_mode",
      device,
      width,
      height,
      refresh,
      orientation,
    });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async setDisplayScaling(device: string, scaling: number): Promise<void> {
    const request = JSON.stringify({ t: "set_display_scaling", device, scaling });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async setDisplayColor(
    device: string,
    depth: number,
    format: number,
    range: number,
  ): Promise<void> {
    const request = JSON.stringify({ t: "set_display_color", device, depth, format, range });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async setDisplayGamma(
    device: string,
    brightness: number,
    contrast: number,
    gamma: number,
  ): Promise<void> {
    const request = JSON.stringify({
      t: "set_display_gamma",
      device,
      brightness,
      contrast,
      gamma,
    });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async setDisplayHdr(device: string, enabled: boolean): Promise<void> {
    const request = JSON.stringify({ t: "set_display_hdr", device, enabled });
    unwrap(await call("agent_request", { json: request }), "ok");
  },

  async keepDisplayChanges(): Promise<boolean> {
    const response = unwrap<{ pending: boolean }>(
      await call("agent_request", { json: '{"t":"keep_display_changes"}' }),
      "display_confirmation",
    );
    return response.pending;
  },

  async revertDisplayChanges(): Promise<boolean> {
    const response = unwrap<{ pending: boolean }>(
      await call("agent_request", { json: '{"t":"revert_display_changes"}' }),
      "display_confirmation",
    );
    return response.pending;
  },

  async openDisplayTool(tool: "cru" | "reset" | "restart" | "nvidia"): Promise<void> {
    const request = JSON.stringify({ t: "open_display_tool", tool });
    unwrap(await call("agent_request", { json: request }), "ok");
  },
};
