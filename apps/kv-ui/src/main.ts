/**
 * Окно настроек KVIDIA.
 *
 * Интерфейс написан без фреймворка: страниц мало, состояние — несколько
 * объектов из агента, а лишние зависимости в окне, которое открывают изредка,
 * только расходуют память.
 */

import "./style.css";

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";

import { AgentUnavailable, api } from "./api";
import { humanBytes, setLanguage, t } from "./i18n";
import type {
  AudioDevices,
  CaptureEntry,
  ComponentCatalog,
  ConfigPatch,
  Danger,
  DisplayInfo,
  DriverEntry,
  GameInfo,
  GameProfile,
  GpuPreference,
  MonitorInfo,
  NvidiaAppInfo,
  NvidiaOption,
  NvidiaPreset,
  NvidiaSetting,
  NvidiaView,
  OverlayConfig,
  Progress,
  PttTest,
  ReplayMode,
  State,
  TweakInfo,
} from "./types";

type Tab =
  | "main"
  | "nvidia"
  | "display"
  | "capture"
  | "gallery"
  | "overlay"
  | "settings"
  | "diagnostics";

const TABS: { id: Tab; label: string }[] = [
  { id: "main", label: "tab.main" },
  { id: "nvidia", label: "tab.nvidia" },
  { id: "display", label: "tab.display" },
  { id: "capture", label: "tab.capture" },
  { id: "gallery", label: "tab.gallery" },
  { id: "overlay", label: "tab.overlay" },
  { id: "settings", label: "tab.settings" },
  { id: "diagnostics", label: "tab.diagnostics" },
];

interface View {
  tab: Tab;
  state: State | null;
  drivers: DriverEntry[];
  /** Состав пакета: null, пока драйвер не скачан. */
  components: ComponentCatalog | null;
  /** Правки реестра и режимы установки. */
  tweaks: TweakInfo[];
  /** Настройки драйвера выбранного профиля. */
  nvidia: NvidiaView | null;
  /** Профиль драйвера; `null` — общие настройки. */
  nvidiaProfile: string | null;
  /** Активная категория настроек драйвера. */
  nvidiaGroup: string;
  /** Поиск по настройкам драйвера. */
  nvidiaSettingQuery: string;
  /** Настройки не загрузились: в карточке не должно висеть «чтение». */
  nvidiaError: string | null;
  /** Подключённые мониторы; `null` — ещё не читали. */
  displays: DisplayInfo[] | null;
  /** Выбранный монитор. */
  displayDevice: string;
  /** Ползунки гаммы: значения переживают перерисовку вкладки. */
  displayBrightness: number;
  displayContrast: number;
  displayGamma: number;
  /** Установленные игры; `null` — ещё не искали. */
  games: GameInfo[] | null;
  /** Названия игр для выбора моментов; `null` — ещё не загружены. */
  replayGames: string[] | null;
  /** Идёт загрузка списка игр для моментов. */
  replayGamesLoading: boolean;
  /** Строка поиска игр: сохраняется между перерисовками. */
  gamesQuery: string;
  /** Игра, для которой открыт профиль. */
  selectedGame: GameInfo | null;
  /** Редактируемый профиль записи; null — форма закрыта. */
  editingGameIndex: number | null;
  /** У игры не нашлось профиля: предлагаем создать. */
  gameMissingProfile: boolean;
  /** Открыта форма добавления игры. */
  addGameOpen: boolean;
  addGameName: string;
  addGameExe: string;
  /** Состояние NVIDIA App и GeForce Experience. */
  nvidiaApps: NvidiaAppInfo[] | null;
  /** Выбранная версия драйвера: пустая — самая свежая. */
  selectedDriver: string;
  /** Поиск по номеру версии драйвера. */
  driverQuery: string;
  /** Ход долгой операции: показывается значком в шапке. */
  progress: Progress | null;
  /** Открыта ли подробная панель операции. */
  progressOpen: boolean;
  busy: string | null;
  /** Что окно сейчас делает с обновлением программы. */
  updateBusy: "check" | "download" | "install" | null;
  /** Текстовый отчёт диагностики; `null` — ещё не собран. */
  diagnostics: string | null;
  /** Файлы в папке записей; `null` — ещё не читали. */
  captures: CaptureEntry[] | null;
  /** Идёт чтение папки записей. */
  capturesLoading: boolean;
  /** Звуковые устройства; `null` — ещё не читали. */
  audioDevices: AudioDevices | null;
  /** PNG предпросмотра как data URL. */
  recordingPreview: string | null;
  previewBusy: boolean;
  /** Активный тест push-to-talk. */
  pttTest: PttTest | null;
  pttTesting: boolean;
  pttTimer: number;
  error: string | null;
  offline: boolean;
  /** Агент не отвечает: в ошибке показываем кнопку его запуска. */
  agentDown: boolean;
}

const view: View = {
  tab: "main",
  state: null,
  drivers: [],
  components: null,
  tweaks: [],
  nvidia: null,
  nvidiaProfile: null,
  nvidiaGroup: "sync",
  nvidiaSettingQuery: "",
  nvidiaError: null,
  displays: null,
  displayDevice: "",
  displayBrightness: 0,
  displayContrast: 0,
  displayGamma: 100,
  games: null,
  replayGames: null,
  replayGamesLoading: false,
  gamesQuery: "",
  selectedGame: null,
  editingGameIndex: null,
  gameMissingProfile: false,
  addGameOpen: false,
  addGameName: "",
  addGameExe: "",
  nvidiaApps: null,
  selectedDriver: "",
  driverQuery: "",
  progress: null,
  progressOpen: false,
  busy: null,
  updateBusy: null,
  diagnostics: null,
  captures: null,
  capturesLoading: false,
  audioDevices: null,
  recordingPreview: null,
  previewBusy: false,
  pttTest: null,
  pttTesting: false,
  pttTimer: 0,
  error: null,
  offline: false,
  agentDown: false,
};

const app = document.querySelector<HTMLDivElement>("#app")!;
app.innerHTML = `
  <header class="bar">
    <div class="brand" data-tauri-drag-region>${t("app.title")}</div>
    <nav class="tabs" role="tablist" aria-label="${escapeHtml(t("app.title"))}"></nav>
    <div class="bar-drag" data-tauri-drag-region></div>
    <div class="community">
      <div class="community-item">
        <button type="button" class="community-btn telegram" data-action="open-telegram"
                data-tooltip-key="community.telegram" aria-label="${escapeHtml(t("community.telegram"))}">
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M11.944 0A12 12 0 0 0 0 12a12 12 0 0 0 12 12 12 12 0 0 0 12-12A12 12 0 0 0 12 0a12 12 0 0 0-.056 0zm4.962 7.224c.1-.002.321.023.465.14a.506.506 0 0 1 .171.325c.016.093.036.306.02.472-.18 1.898-.962 6.502-1.36 8.627-.168.9-.499 1.201-.82 1.23-.696.065-1.225-.46-1.9-.902-1.056-.693-1.653-1.124-2.678-1.8-1.185-.78-.417-1.21.258-1.91.177-.184 3.247-2.977 3.307-3.23.007-.032.014-.15-.056-.212s-.174-.041-.249-.024c-.106.024-1.793 1.14-5.061 3.345-.48.33-.913.49-1.302.48-.428-.008-1.252-.241-1.865-.44-.752-.245-1.349-.374-1.297-.789.027-.216.325-.437.893-.663 3.498-1.524 5.83-2.529 6.998-3.014 3.332-1.386 4.025-1.627 4.476-1.635z"/>
          </svg>
        </button>
        <span class="community-tip" data-tooltip-key="community.telegram">${escapeHtml(
          t("community.telegram"),
        )}</span>
      </div>
      <div class="community-item">
        <button type="button" class="community-btn donate" data-action="open-donate"
                data-tooltip-key="community.donate" aria-label="${escapeHtml(t("community.donate"))}">
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 21.35l-1.45-1.32C5.4 15.36 2 12.28 2 8.5 2 5.42 4.42 3 7.5 3c1.74 0 3.41.81 4.5 2.09C13.09 3.81 14.76 3 16.5 3 19.58 3 22 5.42 22 8.5c0 3.78-3.4 6.86-8.55 11.54L12 21.35z"/>
          </svg>
        </button>
        <span class="community-tip" data-tooltip-key="community.donate">${escapeHtml(
          t("community.donate"),
        )}</span>
      </div>
    </div>
    <div class="status" data-tauri-drag-region></div>
    <button class="progress-icon" id="progress-icon" hidden title="${escapeHtml(
      t("progress.title"),
    )}" aria-label="${escapeHtml(t("progress.title"))}">
      <svg viewBox="0 0 16 16" aria-hidden="true">
        <circle cx="8" cy="8" r="6" />
        <path d="M8 2a6 6 0 0 1 6 6" />
      </svg>
      <span class="progress-label" id="progress-label"></span>
    </button>
    <div class="window-controls">
      <button class="wc" data-window="minimize" title="${escapeHtml(t("window.minimize"))}" aria-label="${escapeHtml(t("window.minimize"))}">
        <svg viewBox="0 0 12 12" aria-hidden="true"><path d="M2 6.5h8" /></svg>
      </button>
      <button class="wc" data-window="maximize" title="${escapeHtml(t("window.maximize"))}" aria-label="${escapeHtml(t("window.maximize"))}">
        <svg viewBox="0 0 12 12" aria-hidden="true"><rect x="2.5" y="2.5" width="7" height="7" /></svg>
      </button>
      <button class="wc close" data-window="close" title="${escapeHtml(t("window.close"))}" aria-label="${escapeHtml(t("window.close"))}">
        <svg viewBox="0 0 12 12" aria-hidden="true"><path d="M3 3l6 6M9 3l-6 6" /></svg>
      </button>
    </div>
  </header>
  <div class="progress-panel" id="progress-panel" hidden></div>
  <main class="content"></main>
  <div class="scrollbar" id="custom-scrollbar" aria-hidden="true" hidden>
    <div class="scrollbar-thumb" id="custom-scrollbar-thumb"></div>
  </div>
  <div class="display-undo" id="display-undo" hidden>
    <span id="display-undo-text" aria-live="polite"></span>
    <button class="primary" id="display-undo-keep"></button>
    <button id="display-undo-revert"></button>
  </div>
  <div class="toast" hidden></div>
`;

const tabsEl = app.querySelector<HTMLElement>(".tabs")!;
const contentEl = app.querySelector<HTMLElement>(".content")!;
const statusEl = app.querySelector<HTMLElement>(".status")!;
const toastEl = app.querySelector<HTMLElement>(".toast")!;
toastEl.setAttribute("role", "status");
toastEl.setAttribute("aria-live", "polite");

tabsEl.addEventListener("keydown", (event) => {
  if (!["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) {
    return;
  }
  const current = (event.target as HTMLElement | null)?.closest<HTMLElement>("[data-tab]");
  if (!current) return;
  const index = TABS.findIndex((tab) => tab.id === current.dataset.tab);
  if (index < 0) return;
  event.preventDefault();
  const nextIndex =
    event.key === "Home"
      ? 0
      : event.key === "End"
        ? TABS.length - 1
        : (index + (["ArrowRight", "ArrowDown"].includes(event.key) ? 1 : -1) + TABS.length) %
          TABS.length;
  const nextTab = TABS[nextIndex];
  if (!nextTab) return;
  const next = tabsEl.querySelector<HTMLElement>(`[data-tab="${nextTab.id}"]`);
  next?.focus();
  next?.click();
  tabsEl.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]')?.focus();
});

const scrollbarEl = app.querySelector<HTMLElement>("#custom-scrollbar")!;
const scrollbarThumbEl = app.querySelector<HTMLElement>("#custom-scrollbar-thumb")!;
const displayUndoEl = app.querySelector<HTMLElement>("#display-undo")!;
const displayUndoTextEl = app.querySelector<HTMLElement>("#display-undo-text")!;
const displayUndoKeepEl = app.querySelector<HTMLButtonElement>("#display-undo-keep")!;
const displayUndoRevertEl = app.querySelector<HTMLButtonElement>("#display-undo-revert")!;
const COMMUNITY_LINKS: Record<string, string> = {
  "open-telegram": "https://t.me/kowareyuuwasbroken",
  "open-donate": "https://www.donationalerts.com/r/kowareyuu",
};

/**
 * Обновляет подписи и подсказки после смены языка.
 *
 * Подсказка — отдельный элемент рядом с кнопкой: так она стабильно
 * появляется при наведении и меняет текст вместе с остальным интерфейсом.
 */
function refreshTooltipLabels(): void {
  app.querySelectorAll<HTMLElement>("[data-tooltip-key]").forEach((element) => {
    const key = element.dataset.tooltipKey;
    if (!key) return;
    const text = t(key);
    if (element.classList.contains("community-tip")) {
      element.textContent = text;
    } else {
      element.setAttribute("aria-label", text);
    }
  });
}

app.querySelectorAll<HTMLButtonElement>(".community-btn").forEach((button) => {
  button.onclick = async () => {
    const url = COMMUNITY_LINKS[button.dataset.action ?? ""];
    if (!url) return;
    try {
      await api.openUrl(url);
    } catch (e) {
      reportError(e);
      render();
    }
  };
});

/*
 * Полоса прокрутки содержимого.
 *
 * Нативную полосу WebView2 не даёт стилизовать, поэтому она скрыта, а
 * здесь рисуется своя. Высота и положение считаются от размеров окна,
 * поэтому полоса всегда стоит у правого края, а не рядом с карточками.
 */
const SCROLLBAR_INSET = 8;
let scrollbarDragging = false;
let scrollbarStartY = 0;
let scrollbarStartScroll = 0;

function updateScrollbar(): void {
  if (document.body.classList.contains("overlay-mode")) {
    scrollbarEl.hidden = true;
    return;
  }
  const rect = contentEl.getBoundingClientRect();
  const viewport = contentEl.clientHeight;
  const total = contentEl.scrollHeight;
  const overflow = total - viewport;
  const trackHeight = Math.max(0, rect.height - SCROLLBAR_INSET * 2);
  if (overflow <= 1 || trackHeight <= 0) {
    scrollbarEl.hidden = true;
    return;
  }

  const thumbHeight = Math.min(
    trackHeight,
    Math.max(36, Math.round((trackHeight * viewport) / total)),
  );
  const maxOffset = Math.max(0, trackHeight - thumbHeight);
  const offset =
    overflow > 0 ? Math.round((contentEl.scrollTop / overflow) * maxOffset) : 0;

  scrollbarEl.hidden = false;
  scrollbarEl.style.top = `${rect.top + SCROLLBAR_INSET}px`;
  scrollbarEl.style.height = `${trackHeight}px`;
  scrollbarThumbEl.style.height = `${thumbHeight}px`;
  scrollbarThumbEl.style.transform = `translateY(${offset}px)`;
}

function scheduleScrollbar(): void {
  requestAnimationFrame(updateScrollbar);
}

contentEl.addEventListener("scroll", updateScrollbar, { passive: true });
window.addEventListener("resize", scheduleScrollbar);
new MutationObserver(scheduleScrollbar).observe(contentEl, {
  childList: true,
  subtree: true,
});

scrollbarThumbEl.addEventListener("pointerdown", (event) => {
  if (event.button !== 0) return;
  scrollbarDragging = true;
  scrollbarStartY = event.clientY;
  scrollbarStartScroll = contentEl.scrollTop;
  scrollbarEl.classList.add("dragging");
  scrollbarThumbEl.setPointerCapture(event.pointerId);
  event.preventDefault();
});

scrollbarThumbEl.addEventListener("pointermove", (event) => {
  if (!scrollbarDragging) return;
  const trackHeight = scrollbarEl.clientHeight;
  const thumbHeight = scrollbarThumbEl.offsetHeight;
  const maxOffset = Math.max(1, trackHeight - thumbHeight);
  const overflow = contentEl.scrollHeight - contentEl.clientHeight;
  const delta = event.clientY - scrollbarStartY;
  const next = scrollbarStartScroll + (delta / maxOffset) * overflow;
  contentEl.scrollTop = Math.min(overflow, Math.max(0, next));
});

function endScrollbarDrag(): void {
  if (!scrollbarDragging) return;
  scrollbarDragging = false;
  scrollbarEl.classList.remove("dragging");
}

scrollbarThumbEl.addEventListener("pointerup", endScrollbarDrag);
scrollbarThumbEl.addEventListener("pointercancel", endScrollbarDrag);

/*
 * Подтверждение возврата дисплея.
 *
 * Снимок и дедлайн хранятся в агенте: откат сработает, даже если это окно
 * закроют. Здесь остаётся только обратный отсчёт и кнопки подтверждения.
 */
const DISPLAY_UNDO_SECONDS = 15;
let displayUndoTimer = 0;
let displayUndoDeadline = 0;
let displayUndoRevert: (() => Promise<unknown>) | null = null;

function updateDisplayUndoText(): void {
  const left = Math.max(0, Math.ceil((displayUndoDeadline - Date.now()) / 1000));
  displayUndoTextEl.textContent = `${t("display.undo.text")} ${left} ${t(
    "display.seconds",
  )}`;
}

function clearDisplayUndo(): void {
  if (displayUndoTimer) {
    window.clearInterval(displayUndoTimer);
    displayUndoTimer = 0;
  }
  displayUndoRevert = null;
  displayUndoEl.hidden = true;
}

async function runDisplayUndo(): Promise<void> {
  const fallback = displayUndoRevert;
  clearDisplayUndo();
  try {
    await api.revertDisplayChanges();
  } catch (e) {
    if (fallback) {
      try {
        await fallback();
      } catch (fallbackError) {
        reportError(fallbackError);
      }
    } else {
      reportError(e);
    }
  }
  await loadDisplays(false);
}

async function keepDisplayUndo(): Promise<void> {
  try {
    await api.keepDisplayChanges();
  } catch (e) {
    reportError(e);
    return;
  }
  clearDisplayUndo();
  await loadDisplays(false);
}

function canChangeDisplay(): boolean {
  if (displayUndoRevert) {
    toast(t("display.undo.busy"));
    return false;
  }
  return true;
}

function beginDisplayUndo(revert: () => Promise<unknown>): void {
  clearDisplayUndo();
  displayUndoRevert = revert;
  displayUndoDeadline = Date.now() + DISPLAY_UNDO_SECONDS * 1000;
  displayUndoKeepEl.textContent = t("display.undo.keep");
  displayUndoRevertEl.textContent = t("display.undo.revert");
  updateDisplayUndoText();
  displayUndoEl.hidden = false;
  displayUndoTimer = window.setInterval(() => {
    if (Date.now() >= displayUndoDeadline) {
      void runDisplayUndo();
      return;
    }
    updateDisplayUndoText();
  }, 250);
}

displayUndoKeepEl.addEventListener("click", () => void keepDisplayUndo());
displayUndoRevertEl.addEventListener("click", () => void runDisplayUndo());

// На узком окне вкладки прокручиваются колесом: полосу прокрутки прячем,
// иначе она выглядела бы чужеродно рядом с шапкой.
tabsEl.addEventListener(
  "wheel",
  (event) => {
    if (tabsEl.scrollWidth <= tabsEl.clientWidth) return;
    if (Math.abs(event.deltaY) <= Math.abs(event.deltaX)) return;
    tabsEl.scrollLeft += event.deltaY;
    event.preventDefault();
  },
  { passive: false },
);

/** Таймер скрытия уведомления. */
let toastTimer = 0;

// ------------------------------------------------------------------ обновление

/**
 * Показывает ошибку.
 *
 * Если агент не отвечает, сообщение об этом должно быть с кнопкой
 * запуска: искать агента вручную пользователь не должен. Ошибка при этом
 * может прийти откуда угодно — из состояния, из списка драйверов, из
 * сохранения настроек, — и обрабатываться должна одинаково.
 */
function reportError(error: unknown): void {
  if (error instanceof AgentUnavailable) {
    view.agentDown = true;
    // Текст нужен и в баннере, и в уведомлении: баннер остаётся на
    // экране, а уведомление — нет.
    view.error = error.message;
    toast(t("agent.offline.toast"), {
      label: t("agent.start"),
      run: () => void startAgent(),
    });
    return;
  }

  view.agentDown = false;
  view.error = String(error instanceof Error ? error.message : error);
}

async function refresh(): Promise<void> {
  try {
    view.state = await api.state();
    view.offline = false;
    view.agentDown = false;
    view.error = null;
    setLanguage(view.state.config.general.language);
    render();
  } catch (e) {
    reportError(e);
    render();
  }
}

/**
 * Запускает фонового агента.
 *
 * Агент нужен окну: без него оно пустое. Поэтому кнопка «запустить» есть
 * и в уведомлении, и на экране, когда агент не отвечает.
 */
async function startAgent(): Promise<void> {
  try {
    await api.startAgent();
    toast(t("agent.started"));
    await refresh();
  } catch (error) {
    toast(String(error instanceof Error ? error.message : error));
  }
}

async function loadDrivers(): Promise<void> {
  // Сверху показывается, что именно происходит: список драйверов не
  // «загружается», а обновляется — скачивания тут нет.
  view.busy = t("drivers.updating");
  view.error = null;
  render();
  try {
    view.drivers = await api.refreshDrivers();
    // Установленный драйвер и содержимое кэша перечитываются тем же
    // действием: иначе надписи «скачан» и «готов» жили бы отдельно от
    // реального состояния диска.
    view.state = await api.state();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Подгружает данные вкладки, если они ещё не получены.
 *
 * «Основное» без вызова агента выглядит пустым, а список драйверов без
 * сканирования — как «доступных версий нет». Поэтому данные тянутся при
 * первом открытии вкладки, а не при каждом переключении обратно.
 */
async function ensureLoaded(tab: Tab): Promise<void> {
  if (tab === "main" && view.state) {
    if (view.drivers.length === 0) {
      await loadDrivers();
    }
    if (view.tweaks.length === 0 || view.nvidiaApps === null) {
      await loadCleanup();
    }
    return;
  }
  if (tab === "nvidia") {
    if (view.games === null) {
      await loadGames();
    }
    if (!view.nvidia && !view.gameMissingProfile) {
      await loadNvidia();
    }
  }
  if (tab === "capture" && view.state?.config.replay.mode === "games") {
    if (view.replayGames === null && !view.replayGamesLoading) {
      await loadReplayGames();
    }
  }
  if ((tab === "capture" || tab === "settings") && view.audioDevices === null) {
    await loadAudioDevices();
  }
  if (tab === "diagnostics" && view.diagnostics === null) {
    await loadDiagnostics();
  }
  if (tab === "display" && view.displays === null) {
    await loadDisplays();
  }
  if (tab === "gallery" && view.captures === null && !view.capturesLoading) {
    await loadCaptures();
  }
}

/** Читает папку записей: снимки и видео, новые сверху. */
async function loadCaptures(): Promise<void> {
  if (view.capturesLoading) return;
  view.capturesLoading = true;
  view.error = null;
  render();
  try {
    view.captures = await api.captures();
  } catch (e) {
    // Пустой список честнее вечной надписи «читаем»: ошибка уже показана.
    view.captures = [];
    reportError(e);
  } finally {
    view.capturesLoading = false;
    render();
  }
}

async function loadRecordingPreview(): Promise<void> {
  if (view.previewBusy) return;
  view.previewBusy = true;
  render();
  try {
    const preview = await api.recordingPreview();
    view.recordingPreview = `data:image/png;base64,${preview.png_base64}`;
  } catch (e) {
    reportError(e);
  } finally {
    view.previewBusy = false;
    render();
  }
}

function updateAudioMeterDom(): void {
  const levels = view.state?.audio_levels ?? { system: 0, microphone: 0, ptt_pressed: false };
  for (const [source, value] of [
    ["system", levels.system],
    ["microphone", levels.microphone],
  ] as const) {
    const fill = contentEl.querySelector<HTMLElement>(`#audio-meter-${source} .meter-fill`);
    const text = contentEl.querySelector<HTMLElement>(`#audio-meter-${source} .meter-value`);
    const percent = Math.round(Math.max(0, Math.min(1, value)) * 100);
    if (fill) fill.style.width = `${percent}%`;
    if (text) text.textContent = `${percent}%`;
  }
}

async function pollAudioLevels(): Promise<void> {
  if (view.tab !== "capture" || view.offline) return;
  try {
    const levels = await api.audioLevels();
    if (view.state) view.state.audio_levels = levels;
    updateAudioMeterDom();
  } catch {
    // Метры не должны ронять окно: основной опрос состояния покажет ошибку.
  }
}

function updatePttTestDom(): void {
  const status = view.pttTest;
  const element = contentEl.querySelector<HTMLElement>("#ptt-test-status");
  if (!element) return;
  element.dataset.state = status?.pressed ? "on" : "off";
  element.textContent = !status
    ? t("record.ptt.waiting")
    : !status.configured
      ? t("record.ptt.notConfigured")
      : status.pressed
        ? t("record.ptt.pressed")
        : t("record.ptt.released");
}

async function pollPttTest(): Promise<void> {
  try {
    view.pttTest = await api.testPushToTalk();
    updatePttTestDom();
  } catch (e) {
    stopPttTest();
    reportError(e);
  }
}

function startPttTest(): void {
  stopPttTimer();
  view.pttTesting = true;
  view.pttTest = null;
  render();
  updatePttTestDom();
  void pollPttTest();
  view.pttTimer = window.setInterval(() => void pollPttTest(), 100);
}

function stopPttTimer(): void {
  if (view.pttTimer) window.clearInterval(view.pttTimer);
  view.pttTimer = 0;
}

function stopPttTest(): void {
  stopPttTimer();
  view.pttTesting = false;
  render();
}

/** Читает звуковые устройства для выбора в настройках записи. */
async function loadAudioDevices(): Promise<void> {
  try {
    view.audioDevices = await api.audioDevices();
  } catch (e) {
    // Пустой список не ломает настройку: устройство по умолчанию остаётся.
    view.audioDevices = { system: [], microphone: [] };
    reportError(e);
  } finally {
    render();
  }
}

/** Загружает список игр для выбора, в каких включать моменты. */
async function loadReplayGames(): Promise<void> {
  if (view.replayGamesLoading) return;
  view.replayGamesLoading = true;
  render();
  try {
    view.replayGames = await api.replayGames();
  } catch (e) {
    // Пустой список честнее вечной надписи «ищем»: ошибка уже показана.
    view.replayGames = [];
    reportError(e);
  } finally {
    view.replayGamesLoading = false;
    render();
  }
}

/** Собирает отчёт диагностики заново. */
async function loadDiagnostics(): Promise<void> {
  view.diagnostics = null;
  view.error = null;
  render();
  try {
    view.diagnostics = await api.diagnostics();
  } catch (e) {
    reportError(e);
  } finally {
    render();
  }
}

/**
 * Загружает настройки драйвера для выбранного профиля.
 *
 * Прежние значения стираются сразу: иначе на время запроса под новым
 * именем профиля висели бы настройки предыдущего.
 */
async function loadNvidia(): Promise<void> {
  const profile = view.nvidiaProfile;
  view.nvidia = null;
  view.nvidiaSettingQuery = "";
  view.nvidiaError = null;
  view.busy = t("nvidia.loading");
  view.error = null;
  render();
  try {
    const settings = await api.nvidia(profile);
    // Пока шёл запрос, пользователь мог открыть другую игру: результат
    // прежнего профиля не должен затирать новый.
    if (view.nvidiaProfile === profile) {
      view.nvidia = settings;
      view.nvidiaError = null;
    }
  } catch (e) {
    if (view.nvidiaProfile === profile) {
      view.nvidiaError = e instanceof Error ? e.message : String(e);
    }
    reportError(e);
  } finally {
    if (view.nvidiaProfile === profile) {
      view.busy = null;
      render();
    }
  }
}

/** Разбирает число из поля: пусто — сброс, `0x…` — шестнадцатеричное. */
function parseNvidiaValue(raw: string): number | null | undefined {
  const text = raw.trim();
  if (!text) return null;
  let value: number;
  if (/^0x[0-9a-f]+$/i.test(text)) {
    value = Number.parseInt(text.slice(2), 16);
  } else if (/^\d+$/.test(text)) {
    value = Number(text);
  } else {
    return undefined;
  }
  if (!Number.isSafeInteger(value) || value < 0 || value > 0xffff_ffff) {
    return undefined;
  }
  return value;
}

/** Меняет настройку драйвера и обновляет её значение на месте. */
async function changeNvidiaSetting(key: string, value: number | null): Promise<void> {
  const hadError = view.error !== null;
  try {
    await api.setNvidiaSetting(view.nvidiaProfile, key, value);
    const setting = view.nvidia?.settings.find((item) => item.key === key);
    if (setting) {
      setting.value = value;
    }
    view.error = null;
  } catch (e) {
    reportError(e);
    // Перерисовка возвращает в поле прежнее значение.
    render();
    return;
  }
  // Успешное изменение уже видно в самом списке. Полная перерисовка здесь
  // сбросила бы прокрутку длинного списка настроек.
  if (hadError) render();
}

/** Ищет установленные игры при первом открытии вкладки. */
async function loadGames(): Promise<void> {
  view.games = null;
  view.error = null;
  render();
  try {
    view.games = await api.games();
  } catch (e) {
    reportError(e);
  } finally {
    render();
  }
}

/**
 * Читает подключённые мониторы и режимы.
 *
 * `showLoading = false` сохраняет текущую страницу на время запроса: после
 * смены режима или HDR не хочется прыгать в начало.
 */
async function loadDisplays(showLoading = true): Promise<void> {
  if (showLoading) {
    view.displays = null;
    view.error = null;
    render();
  }
  try {
    const displays = await api.displays();
    view.displays = displays;
    view.error = null;
    if (!displays.some((display) => display.device === view.displayDevice)) {
      view.displayDevice =
        (displays.find((display) => display.primary) ?? displays[0])?.device ?? "";
    }
  } catch (e) {
    reportError(e);
  } finally {
    render();
  }
}

/** Выбранный монитор. */
function currentDisplay(): DisplayInfo | null {
  return (
    view.displays?.find((display) => display.device === view.displayDevice) ??
    view.displays?.[0] ??
    null
  );
}

/**
 * Открывает игру: ищет её профиль по имени exe.
 *
 * Драйвер сам знает, какой профиль привязан к файлу игры, поэтому поиск
 * точный, а не по названию: названия в Steam и в профилях NVIDIA часто
 * отличаются.
 */
async function openGame(game: GameInfo): Promise<void> {
  view.selectedGame = game;
  view.gameMissingProfile = false;
  view.addGameOpen = false;
  view.nvidiaProfile = null;
  view.nvidia = null;
  view.busy = t("nvidia.loading");
  view.error = null;
  render();
  try {
    const profiles = await api.findNvidiaProfile(game.exe);
    const first = profiles[0];
    if (first) {
      view.nvidiaProfile = first.name;
      const settings = await api.nvidia(first.name);
      if (view.nvidiaProfile === first.name) {
        view.nvidia = settings;
      }
    } else {
      view.gameMissingProfile = true;
      view.addGameOpen = true;
      view.addGameName = game.title;
      view.addGameExe = game.exe;
    }
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
  if (!view.gameMissingProfile) {
    revealSettings();
  } else {
    contentEl.querySelector<HTMLInputElement>("#game-profile-exe")?.focus();
  }
}

/** Прокручивает к настройкам: список игр длинный и иначе их не видно. */
function revealSettings(): void {
  requestAnimationFrame(() => {
    contentEl
      .querySelector("#nvidia-settings")
      ?.scrollIntoView({ behavior: "smooth", block: "start" });
  });
}

/** Возвращает начало списка настроек без плавной прокрутки. */
function jumpToSettings(): void {
  contentEl.querySelector("#nvidia-settings")?.scrollIntoView({ block: "start" });
}

/** Общие настройки драйвера — без привязки к конкретной игре. */
async function selectGlobalSettings(): Promise<void> {
  view.selectedGame = null;
  view.gameMissingProfile = false;
  view.addGameOpen = false;
  view.addGameName = "";
  view.addGameExe = "";
  view.nvidiaProfile = null;
  await loadNvidia();
  revealSettings();
}

/** Открывает форму добавления игры, если её не нашлось. */
function openAddGame(prefill = "", exe = ""): void {
  view.addGameOpen = true;
  view.addGameName = prefill;
  view.addGameExe = exe;
  render();
  // Имя уже может быть заполнено поиском: курсор сразу в поле файла.
  contentEl.querySelector<HTMLInputElement>("#game-profile-exe")?.focus();
}

function closeAddGame(): void {
  view.addGameOpen = false;
  view.addGameName = "";
  view.addGameExe = "";
  render();
}

/** Создаёт профиль драйвера для игры, которой не было в списке. */
async function createGameProfile(): Promise<void> {
  const name =
    contentEl.querySelector<HTMLInputElement>("#game-profile-name")?.value.trim() ?? "";
  // Драйвер ищет профиль по имени файла, поэтому путь из буфера обмена
  // отбрасываем: иначе профиль привяжется к строке с каталогом.
  const exe =
    contentEl
      .querySelector<HTMLInputElement>("#game-profile-exe")
      ?.value.trim()
      .split(/[\\/]/)
      .pop() ?? "";
  if (!name || !exe) {
    toast(t("nvidia.create.required"));
    return;
  }

  view.busy = t("nvidia.create.busy");
  view.error = null;
  render();
  try {
    await api.createNvidiaProfile(name, exe);
    toast(t("nvidia.created"));
    view.nvidiaProfile = name;
    view.gameMissingProfile = false;
    view.addGameOpen = false;
    view.addGameName = "";
    view.addGameExe = "";
    const target = view.games?.find(
      (game) => game.exe.toLowerCase() === exe.toLowerCase(),
    );
    if (target) {
      target.profile = name;
      target.profile_known = true;
    }
    const settings = await api.nvidia(name);
    if (view.nvidiaProfile === name) {
      view.nvidia = settings;
    }
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
  if (view.nvidiaProfile === name && !view.gameMissingProfile) {
    revealSettings();
  }
}

/** Удаляет профиль драйвера. */
async function deleteNvidiaProfile(name: string): Promise<void> {
  if (!name || !window.confirm(t("nvidia.delete.confirm"))) {
    return;
  }
  view.busy = t("nvidia.deleting");
  render();
  try {
    await api.deleteNvidiaProfile(name);
    toast(t("nvidia.deleted"));
    view.nvidiaProfile = null;
    view.selectedGame = null;
    view.gameMissingProfile = false;
    for (const game of view.games ?? []) {
      if (game.profile === name) game.profile = null;
    }
    view.addGameOpen = false;
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
  }
  await loadNvidia();
}

async function setGameGpuPreference(game: GameInfo, value: string): Promise<void> {
  if (value !== "auto" && value !== "power_saving" && value !== "high_performance") return;
  const preference: GpuPreference = value;
  view.busy = t("nvidia.games.gpu.busy");
  render();
  try {
    await api.setGameGpuPreference(game.executable_path, preference);
    game.gpu_preference = preference;
    toast(t("nvidia.games.gpu.saved"));
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

async function applyNvidiaPreset(value: string): Promise<void> {
  const preset = NVIDIA_PRESETS.find((item) => item.id === value)?.id;
  if (!preset) return;
  view.busy = t("nvidia.preset.busy");
  render();
  try {
    await api.applyNvidiaPreset(view.nvidiaProfile, preset);
    toast(t("nvidia.preset.applied"));
    await loadNvidia();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

async function exportDrsBackup(): Promise<void> {
  view.busy = t("nvidia.backup.exporting");
  render();
  try {
    const path = await api.exportDrsBackup();
    if (path) toast(t("nvidia.backup.exported"));
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

async function importDrsBackup(): Promise<void> {
  if (!window.confirm(t("nvidia.backup.importConfirm"))) return;
  view.busy = t("nvidia.backup.importing");
  render();
  try {
    const summary = await api.importDrsBackup();
    if (summary) {
      toast(
        t("nvidia.backup.imported")
          .replace("{profiles}", String(summary.profiles))
          .replace("{settings}", String(summary.settings)),
      );
    }
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
  await loadNvidia();
}

/**
 * Загружает состав пакета и каталог настроек.
 *
 * Состав известен только после скачивания драйвера — тогда вместо него
 * показывается подсказка, а не пустой список.
 */
async function loadCleanup(): Promise<void> {
  view.busy = t("drivers.loading");
  render();
  try {
    const [components, tweaks, nvidiaApps] = await Promise.all([
      api.components(),
      api.customizations(),
      api.nvidiaApps(),
    ]);
    view.components = components;
    view.tweaks = tweaks;
    view.nvidiaApps = nvidiaApps;
    view.error = null;
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/** Перечитывает состояние NVIDIA App и GeForce Experience. */
async function loadNvidiaApps(): Promise<void> {
  try {
    view.nvidiaApps = await api.nvidiaApps();
    view.error = null;
  } catch (e) {
    reportError(e);
  }
  render();
}

/** Запускает официальный деинсталлятор приложения NVIDIA. */
async function removeNvidiaApp(app: NvidiaAppInfo): Promise<void> {
  if (!window.confirm(`${app.title}: ${t("cleanup.apps.confirm")}`)) {
    return;
  }
  view.busy = t("cleanup.apps.removing");
  render();
  try {
    await api.removeNvidiaApp(app.id);
    toast(t("cleanup.apps.started"));
    await loadNvidiaApps();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Переключает компонент пакета и сохраняет выбор.
 *
 * Список удаляемых компонентов хранится в конфиге целиком, а не дельтой по
 * одной позиции: иначе со временем в конфиге накопились бы записи о снятых
 * галочках. За основу берётся то, что агент уже считает удалённым.
 */
async function toggleComponent(id: string, removed: boolean): Promise<void> {
  const preset = view.state?.config.driver.apply_safe_preset ?? true;
  const base = preset ? defaultRemoved() : [];
  const next = removed ? [...new Set([...base, id])] : base.filter((name) => name !== id);

  await patch({ driver: { remove_components: next, apply_safe_preset: preset } });

  // Ответ агента — источник истины: перерисовываем по нему.
  view.components = await api.components();
  render();
}

/** Компоненты, снимаемые безопасным набором. */
function defaultRemoved(): string[] {
  return (view.components?.components ?? []).filter((c) => c.removed_by_safe_preset).map((c) => c.id);
}

/** Переключает правку реестра. */
async function toggleTweak(id: string, enabled: boolean): Promise<void> {
  const current = [...(view.state?.config.driver.registry_tweaks ?? [])];
  const existing = current.find((x) => x.id === id);

  if (existing) {
    existing.enabled = enabled;
  } else {
    current.push({ id, enabled });
  }

  await patch({ driver: { registry_tweaks: current } });
  view.tweaks = await api.customizations();
  render();
}

/** Переключает режим установки. */
async function toggleInstallMode(id: string, enabled: boolean): Promise<void> {
  const fields: Record<string, ConfigPatch> = {
    "clean-install": { driver: { clean_install: enabled } },
    "suppress-reboot": { driver: { suppress_reboot: enabled } },
    "keep-downloads": { driver: { keep_downloads: enabled } },
    "cleanup-after-install": { driver: { cleanup_after_install: enabled } },
  };
  const field = fields[id];
  if (!field) return;

  await patch(field);
  view.tweaks = await api.customizations();
  render();
}

async function patch(patchBody: ConfigPatch): Promise<boolean> {
  try {
    if (view.state) view.state.config = await api.patch(patchBody);
    if (view.state) setLanguage(view.state.config.general.language);
    view.error = null;
    // Сочетания занимаются в агенте отдельным потоком: состояние нужно
    // перечитать чуть позже, иначе предупреждение о конфликте появится
    // только со следующим опросом через пять секунд.
    if (patchBody.hotkeys) {
      window.setTimeout(() => void refresh(), 400);
    }
    return true;
  } catch (e) {
    reportError(e);
    return false;
  } finally {
    render();
  }
}

/**
 * Показывает уведомление.
 *
 * Уведомление может нести действие: уведомление о том, что агент не
 * запущен, должно само предлагать его запустить — иначе пользователю
 * приходится искать, чем запустить.
 */
function toast(
  message: string,
  action?: { label: string; run: () => void },
): void {
  toastEl.innerHTML = "";
  toastEl.appendChild(document.createTextNode(message));

  if (action) {
    const button = document.createElement("button");
    button.className = "link";
    button.textContent = action.label;
    button.onclick = () => {
      toastEl.hidden = true;
      action.run();
    };
    toastEl.appendChild(button);

    // Уведомление с действием само не исчезает: иначе кнопку не успеть
    // нажать.
    window.clearTimeout(toastTimer);
  } else {
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => {
      toastEl.hidden = true;
    }, 4000);
  }

  toastEl.hidden = false;
}

// ------------------------------------------------------------------- отрисовка

/**
 * Версия установленного драйвера в формате NVIDIA.
 *
 * В реестре версия записана по-виндовому (`32.0.16.1742`), а NVIDIA называет
 * тот же выпуск коротко (`617.42`). Сопоставление уже посчитал каталог: у
 * установленной записи стоит признак `is_installed`.
 */
function installedShortVersion(): string | null {
  return view.drivers.find((driver) => driver.is_installed)?.version ?? null;
}

/** Установленная версия целиком и короткая NVIDIA в скобках. */
function installedVersionLabel(): string {
  const installed = view.state?.installed_driver;
  if (!installed) return t("drivers.notFound");
  const short = installedShortVersion();
  return short ? `${installed.version} (${short})` : installed.version;
}

/** Дата драйвера из реестра: `9-30-2026` → `30.09.2026`. */
function formatDriverDate(raw: string): string {
  const match = raw.trim().match(/^(\d{1,4})[-./](\d{1,2})[-./](\d{1,4})$/);
  const first = match?.[1];
  const middle = match?.[2];
  const last = match?.[3];
  if (!first || !middle || !last) return raw;
  if (first.length === 4) return `${last.padStart(2, "0")}.${middle.padStart(2, "0")}.${first}`;
  return `${middle.padStart(2, "0")}.${first.padStart(2, "0")}.${last}`;
}

/**
 * Строка состояния: что сейчас происходит.
 *
 * Пока идёт операция, здесь видно её ход: сколько процентов скачано.
 */
function statusMarkup(): string {
  if (view.offline) {
    return `<span class="dot off"></span>`;
  }
  if (view.busy) {
    return `<span class="dot busy"></span><span class="muted">${escapeHtml(view.busy)}</span>`;
  }
  if (view.progress && !view.progress.finished) {
    const percent = Math.round(view.progress.fraction * 100);
    return `<span class="dot busy"></span><span class="muted">${escapeHtml(
      `${view.progress.operation}: ${percent}%`,
    )}</span>`;
  }
  if (view.state?.installed_driver) {
    return `<span class="dot ok"></span><span class="muted">${escapeHtml(
      installedShortVersion() ?? view.state.installed_driver.version,
    )}</span>`;
  }
  return "";
}

function render(): void {
  // Перерисовка не должна сбрасывать прокрутку и незавершённый ввод.
  const contentScroll = contentEl.scrollTop;
  const gamesScroll =
    contentEl.querySelector<HTMLElement>(".replay-games")?.scrollTop ?? 0;
  const active = document.activeElement as HTMLElement | null;
  const focusField = active?.dataset.field;
  const focusAction = active?.dataset.action;
  const focusTab = active?.dataset.tab;
  const focusId = active?.id;
  const focusValue =
    active instanceof HTMLInputElement || active instanceof HTMLTextAreaElement
      ? active.value
      : null;
  const selectionStart =
    active instanceof HTMLInputElement || active instanceof HTMLTextAreaElement
      ? active.selectionStart
      : null;
  const selectionEnd =
    active instanceof HTMLInputElement || active instanceof HTMLTextAreaElement
      ? active.selectionEnd
      : null;
  const restoreFocus = () => {
    let target: HTMLElement | null = null;
    if (focusField) {
      target = Array.from(contentEl.querySelectorAll<HTMLElement>("[data-field]")).find(
        (element) => element.dataset.field === focusField,
      ) ?? null;
    } else if (focusAction) {
      target = Array.from(contentEl.querySelectorAll<HTMLElement>("[data-action]")).find(
        (element) => element.dataset.action === focusAction,
      ) ?? null;
    } else if (focusTab) {
      target = Array.from(tabsEl.querySelectorAll<HTMLElement>("[data-tab]")).find(
        (element) => element.dataset.tab === focusTab,
      ) ?? null;
    } else if (focusId) {
      target = document.getElementById(focusId);
    }
    if (!target) return;
    target.focus({ preventScroll: true });
    if (
      focusValue !== null &&
      target instanceof HTMLInputElement &&
      target.value !== focusValue
    ) {
      target.value = focusValue;
    }
    if (
      selectionStart !== null &&
      selectionEnd !== null &&
      (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement)
    ) {
      target.setSelectionRange(selectionStart, selectionEnd);
    }
  };
  refreshTooltipLabels();

  // В окне оверлея нет ни вкладок, ни шапки: только панель поверх игры.
  if (isOverlay) {
    contentEl.innerHTML = view.state ? overlayWindowView() : "";
    bindOverlay();
    restoreFocus();
    return;
  }

  tabsEl.innerHTML = TABS.map(
    (tab) => `<button class="tab${view.tab === tab.id ? " active" : ""}" data-tab="${tab.id}" role="tab" aria-selected="${view.tab === tab.id}" tabindex="${view.tab === tab.id ? 0 : -1}">${t(tab.label)}</button>`,
  ).join("");

  // На узком окне вкладки могут не поместиться: активную прокручиваем
  // в видимую часть, чтобы она не оказалась за краем.
  const activeTab = tabsEl.querySelector<HTMLElement>(".tab.active");
  if (activeTab) {
    const tabRect = activeTab.getBoundingClientRect();
    const tabsRect = tabsEl.getBoundingClientRect();
    if (tabRect.left < tabsRect.left) {
      tabsEl.scrollLeft -= tabsRect.left - tabRect.left;
    } else if (tabRect.right > tabsRect.right) {
      tabsEl.scrollLeft += tabRect.right - tabsRect.right;
    }
  }

  statusEl.innerHTML = statusMarkup();

  if (view.offline) {
    contentEl.innerHTML = offlineView();
    bind();
    return;
  }

  // Состояние ещё не пришло: рисовать вкладки поверх пустоты бессмысленно.
  if (!view.state) {
    contentEl.innerHTML = `<section class="card"><p class="muted">${escapeHtml(
      view.error ?? t("drivers.loading"),
    )}</p></section>`;
    bind();
    return;
  }

  const body = {
    main: mainView,
    nvidia: nvidiaPanel,
    display: displayView,
    capture: captureView,
    gallery: galleryView,
    overlay: overlayView,
    settings: settingsView,
    diagnostics: diagnosticsView,
  }[view.tab];

  // В баннере ошибки — кнопка запуска агента, если дело именно в нём:
  // сообщение без кнопки оставляет пользователя без дела.
  const banner = view.error
    ? `<div class="error">${escapeHtml(view.error)}${
        view.agentDown
          ? `<button class="link" data-action="start-agent-inline">${escapeHtml(
              t("agent.start"),
            )}</button>`
          : ""
      }</div>`
    : "";

  contentEl.innerHTML = banner + body();
  bind();
  updateAudioMeterDom();
  updatePttTestDom();

  contentEl.scrollTop = contentScroll;
  const list = contentEl.querySelector<HTMLElement>(".replay-games");
  if (list) list.scrollTop = gamesScroll;
  restoreFocus();
}

/**
 * Показывает ход операции.
 *
 * Значок в шапке появляется, пока идёт операция, и открывает панель с
 * подробностями: сколько скачано, с какой скоростью и когда ждать конца.
 */
function showProgress(progress: Progress | null): void {
  view.progress = progress;
  renderProgress();
  // Строка состояния тоже показывает ход операции.
  statusEl.innerHTML = statusMarkup();
}

/// Значок операции и панель с подробностями.
function renderProgress(): void {
  const icon = document.querySelector<HTMLButtonElement>("#progress-icon");
  const panel = document.querySelector<HTMLDivElement>("#progress-panel");
  const label = document.querySelector<HTMLSpanElement>("#progress-label");
  if (!icon || !panel || !label) return;

  const progress = view.progress;
  const running = progress !== null && !progress.finished;

  icon.hidden = !running;
  label.textContent = running ? `${Math.round(progress.fraction * 100)}%` : "";

  if (!running || !view.progressOpen) {
    panel.hidden = true;
    return;
  }

  const bytes = progress.bytes;
  const speed = estimateSpeed(bytes);
  const left = bytes && bytes[1] > 0 && speed > 0 ? (bytes[1] - bytes[0]) / speed : null;

  panel.innerHTML = `
    <div class="progress-head">
      <strong>${escapeHtml(progress.operation)}</strong>
      <span class="muted">${Math.round(progress.fraction * 100)}%</span>
    </div>
    <div class="progress-bar"><i style="width:${Math.round(progress.fraction * 100)}%"></i></div>
    <p class="muted">${escapeHtml(progress.message)}</p>
    ${
      progress.cancellable
        ? `<button class="link" data-action="cancel-operation">${escapeHtml(t("progress.cancel"))}</button>`
        : ""
    }
    ${
      speed
        ? `<p class="muted">${escapeHtml(t("progress.speed"))}: ${escapeHtml(
            humanBytes(speed),
          )}/с${
            left ? ` · ${escapeHtml(t("progress.left"))}: ${escapeHtml(formatDuration(left))}` : ""
          }</p>`
        : ""
    }
  `;
  panel.hidden = false;
}

/**
 * Скорость загрузки по разнице между событиями.
 *
 * Считается на стороне окна: агенту проще не заниматься этим.
 *
 * Точек должно быть несколько: события о ходе загрузки приходят чаще, чем
 * раз в секунду, и по двум соседним замерам скорость то скачет, то
 * пропадает совсем — особенно когда события приходят реже, чем чаще.
 */
function estimateSpeed(bytes: [number, number] | null): number {
  if (!bytes) return 0;

  const now = Date.now();
  const last = progressSamples[progressSamples.length - 1];

  // Счётчик пошёл заново — значит, началась другая операция, и старые
  // точки больше не годятся.
  if (last && bytes[0] < last.bytes) {
    progressSamples.length = 0;
  }

  progressSamples.push({ at: now, bytes: bytes[0] });

  // Оставляем точки только из последних секунд: за более долгий срок
  // средняя скорость уже не похожа на текущую.
  while (progressSamples.length > 2) {
    const oldest = progressSamples[0];
    if (!oldest || now - oldest.at <= SPEED_WINDOW_MS) break;
    progressSamples.shift();
  }

  const first = progressSamples[0];
  const newest = progressSamples[progressSamples.length - 1];
  if (!first || !newest) return 0;

  const seconds = (newest.at - first.at) / 1000;
  if (seconds < 0.4) return 0;

  const delta = newest.bytes - first.bytes;
  return delta > 0 ? Math.round(delta / seconds) : 0;
}

/** Последние замеры скорости. */
const progressSamples: { at: number; bytes: number }[] = [];

/** За какое окно считается средняя скорость, миллисекунды. */
const SPEED_WINDOW_MS = 4000;

/** «2 мин 30 с» — время ожидания человеком. */
function formatDuration(seconds: number): string {
  const total = Math.max(0, Math.round(seconds));
  const minutes = Math.floor(total / 60);
  const rest = total % 60;
  return minutes > 0 ? `${minutes} мин ${rest} с` : `${rest} с`;
}

function offlineView(): string {
  return `
    <section class="card offline">
      <h2>${escapeHtml(t("agent.offline.title"))}</h2>
      <p class="muted">${escapeHtml(t("agent.offline.hint"))}</p>
      <div class="actions">
        <button class="primary" id="start-agent">${escapeHtml(t("agent.start"))}</button>
        <button id="retry">${escapeHtml(t("agent.retry"))}</button>
      </div>
    </section>`;
}

/**
 * Что можно сделать с выбранным драйвером.
 *
 * Действие зависит от состояния: скачанный, но не установленный драйвер
 * можно поставить, а установленный — удалить с диска.
 */
function driverAction(
  driver: DriverEntry | undefined,
  downloaded: Set<string>,
): { kind: "download" | "install" | "delete" | "none"; label: string } {
  if (!driver) {
    return { kind: "none", label: "" };
  }

  const isDownloaded = downloaded.has(driver.version);
  if (isDownloaded && driver.is_installed) {
    return { kind: "delete", label: t("drivers.deleteInstaller") };
  }
  if (isDownloaded) {
    return { kind: "install", label: t("drivers.install") };
  }
  if (driver.is_installed) {
    return { kind: "download", label: t("drivers.redownload") };
  }
  return { kind: "download", label: t("drivers.download") };
}

/**
 * Вкладка «Основное»: установленный драйвер, его установка и очистка.
 *
 * Раньше это были две вкладки, между которыми приходилось переключаться,
 * чтобы посмотреть версию и поправить состав пакета. Теперь всё на одном
 * экране: сверху состояние, ниже — что ставить и что вырезать.
 */
function mainView(): string {
  const state = view.state!;
  const installed = state.installed_driver;
  const downloaded = new Set(state.downloaded ?? []);
  const optimized = new Set(state.optimized ?? []);
  const safe = state.config.driver.apply_safe_preset;
  const policy = state.config.driver.policy;
  const autoDownload = policy !== "notify";
  const autoInstall = policy === "auto-install";

  // На главной не засоряем выбор историей: по умолчанию видны только
  // установленная и более новые версии. Остальные находятся поиском.
  const driverQuery = view.driverQuery.trim().toLowerCase();
  const currentAndNewer = view.drivers.filter((driver) => driver.is_installed || driver.is_newer);
  const matching = driverQuery
    ? view.drivers.filter((driver) => driver.version.toLowerCase().includes(driverQuery))
    : currentAndNewer.length
      ? currentAndNewer
      : view.drivers.slice(0, 1);
  const versions = matching.slice(0, 60);
  const selected =
    versions.find((driver) => driver.version === view.selectedDriver) ?? versions[0];
  const action = driverAction(selected, downloaded);
  const update = view.drivers.find((driver) => driver.is_newer);
  const newest = view.drivers[0];
  const hasCatalog = view.drivers.length > 0;

  const options = versions
    .map((driver) => {
      // У установленной версии достаточно отметки «установлен»: слова
      // «скачан» и «готов» рядом с ней читаются как «драйвер установлен
      // заново», хотя речь всего лишь о файле установщика в кэше.
      const marks = [
        driver.is_installed ? t("drivers.currentBadge") : "",
        driver.is_newer ? t("drivers.newer") : "",
        !driver.is_installed && downloaded.has(driver.version)
          ? t("drivers.downloadedBadge")
          : "",
        !driver.is_installed && downloaded.has(driver.version) && optimized.has(driver.version)
          ? t("drivers.readyBadge")
          : "",
      ].filter(Boolean);

      const suffix = marks.length ? ` — ${marks.join(", ")}` : "";
      return `<option value="${escapeHtml(driver.version)}" ${
        driver.version === selected?.version ? "selected" : ""
      }>${escapeHtml(driver.version)} (${Math.round(driver.size_mb)} ${escapeHtml(t("common.mb"))})${escapeHtml(
        suffix,
      )}</option>`;
    })
    .join("");

  const statusBadge =
    !installed || !hasCatalog
      ? ""
      : update
        ? `<span class="badge new">${escapeHtml(t("drivers.updateAvailable"))}</span>`
        : `<span class="badge safe">${escapeHtml(t("drivers.latest"))}</span>`;

  const updateHint = update
    ? `<p class="muted">${escapeHtml(t("drivers.available"))}: <strong class="green">${escapeHtml(
        update.version,
      )}</strong></p>`
    : installed
      ? hasCatalog
        ? `<p class="muted">${escapeHtml(t("drivers.latestHint"))}</p>`
        : ""
      : newest
        ? `<p class="muted">${escapeHtml(t("drivers.available"))}: <strong class="green">${escapeHtml(
            newest.version,
          )}</strong></p>`
        : "";

  const release = installed?.release_date
    ? `<p class="muted">${escapeHtml(t("drivers.releaseDate"))}: ${escapeHtml(
        formatDriverDate(installed.release_date),
      )}</p>`
    : "";

  return `
    <section class="card driver-hero">
      <div class="driver-hero-info">
        <p class="eyebrow">${escapeHtml(t("drivers.current"))}</p>
        <p class="big ${installed ? "" : "missing"}">${escapeHtml(installedVersionLabel())}</p>
        ${release}
      </div>
      <div class="driver-hero-status">
        ${statusBadge}
        ${updateHint}
      </div>
    </section>

    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("drivers.installTitle"))}</h2>
        <button data-action="refresh">${escapeHtml(t("drivers.refresh"))}</button>
      </div>
      <p class="muted">${escapeHtml(t("drivers.pickHint"))}</p>

      <label class="field">
        <span>${escapeHtml(t("drivers.search"))}</span>
        <input type="text" id="driver-search" value="${escapeHtml(
          view.driverQuery,
        )}" placeholder="${escapeHtml(t("drivers.search.placeholder"))}"
          aria-label="${escapeHtml(t("drivers.search"))}"/>
        <em class="muted">${escapeHtml(t("drivers.search.hint"))}</em>
      </label>

      ${
        versions.length
          ? `<label class="field">
              <span>${escapeHtml(t("drivers.version"))}</span>
              <select id="driver-version">${options}</select>
            </label>`
          : `<p class="muted">${escapeHtml(t("drivers.search.empty"))}</p>`
      }

      ${
        downloaded.size || optimized.size
          ? `<p class="muted">${escapeHtml(t("drivers.marks.hint"))}</p>`
          : ""
      }

      <div class="row">
        ${
          action.kind === "none"
            ? `<span class="muted">${escapeHtml(
                versions.length ? t("drivers.loading") : t("drivers.search.empty"),
              )}</span>`
            : `<button id="driver-action" data-kind="${action.kind}" data-version="${escapeHtml(
                selected?.version ?? "",
              )}" class="${
                action.kind === "install" || selected?.is_newer || !installed ? "primary" : ""
              }">${escapeHtml(action.label)}</button>`
        }
        ${
          selected && downloaded.has(selected.version) && !optimized.has(selected.version)
            ? `<button id="optimize-driver" data-version="${escapeHtml(
                selected.version,
              )}">${escapeHtml(t("drivers.optimize"))}</button>`
            : ""
        }
      </div>

      <label class="check">
        <input type="checkbox" data-field="safe" ${safe ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("drivers.safe"))}</strong>
          <em class="muted">${escapeHtml(t("drivers.safe.hint"))}</em>
        </span>
      </label>

      <label class="check">
        <input type="checkbox" data-field="optimizeAfterDownload" ${
          state.config.driver.optimize_after_download ? "checked" : ""
        }/>
        <span>
          <strong>${escapeHtml(t("drivers.optimizeAfterDownload"))}</strong>
          <em class="muted">${escapeHtml(t("drivers.optimizeAfterDownload.hint"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="clean" ${state.config.driver.clean_install ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("drivers.clean"))}</strong>
          <em class="muted">${escapeHtml(t("drivers.clean.hint"))}</em>
        </span>
      </label>

      <div class="card-section">
        <h3>${escapeHtml(t("drivers.updates.title"))}</h3>
        <p class="muted">${escapeHtml(t("drivers.updates.hint"))}</p>
        <label class="check">
          <input type="checkbox" data-field="autoDownload" ${autoDownload ? "checked" : ""}/>
          <span>
            <strong>${escapeHtml(t("drivers.autoDownload"))}</strong>
            <em class="muted">${escapeHtml(t("drivers.autoDownload.hint"))}</em>
          </span>
        </label>
        <label class="check">
          <input type="checkbox" data-field="autoInstall" ${autoInstall ? "checked" : ""} ${
            autoDownload ? "" : "disabled"
          }/>
          <span>
            <strong>${escapeHtml(t("drivers.autoInstall"))}</strong>
            <em class="muted">${escapeHtml(t("drivers.autoInstall.hint"))}</em>
          </span>
        </label>
      </div>

      <div class="card-foot">
        <span class="muted">${escapeHtml(t("drivers.count"))}: ${view.drivers.length}${
          downloaded.size
            ? ` · ${escapeHtml(t("drivers.downloadedCount"))}: ${downloaded.size}`
            : ""
        }</span>
        <button data-action="clear-cache">${escapeHtml(t("drivers.clearCache"))}</button>
      </div>
    </section>

    ${cleanupView()}`;
}

/**
 * Раздел «Очистка» — выбор состава установки вручную.
 *
 * Три группы: компоненты пакета (зависят от версии драйвера), правки реестра
 * и режим установки. У каждой позиции есть пометка о безопасности и текст с
 * объяснением последствий.
 */
function cleanupView(): string {
  const components = view.components;
  const catalog = view.tweaks;
  const willRemove = components?.components.filter((c) => c.removed && !c.already_removed) ?? [];

  const legend = (["safe", "caution", "dangerous", "required"] as const)
    .map((level) => `<span class="legend-item"><span class="badge ${level}">${levelLabel(level)}</span></span>`)
    .join("");

  // --- компоненты пакета ---
  // Ядро драйвера не показываем: оно никогда не удаляется, а строка
  // «обязательно» только занимает место в списке.
  const componentRows = components
    ? components.components
        .filter((c) => c.id !== "Display.Driver")
        .slice()
        .sort((a, b) => rank(a.danger) - rank(b.danger) || b.size - a.size)
        .map((c) => {
          const locked = c.danger === "required";
          const desc = t(`cmp.${c.id}.desc`);
          return `
            <li class="row ${c.removed ? "removed" : ""}">
              <label class="check">
                <input type="checkbox" data-component="${escapeHtml(c.id)}"
                       ${c.removed ? "checked" : ""} ${locked ? "disabled" : ""}/>
                <span>
                  <strong>${escapeHtml(t(`cmp.${c.id}`) === `cmp.${c.id}` ? c.id : t(`cmp.${c.id}`))}</strong>
                  <em class="muted">${escapeHtml(desc === `cmp.${c.id}.desc` ? c.description || c.id : desc)}</em>
                </span>
              </label>
              <span class="meta">
                <span class="muted mono">${
                  c.size > 0 || !c.already_removed ? humanBytes(c.size) : "—"
                }</span>
                ${
                  c.already_removed
                    ? `<span class="badge">${escapeHtml(t("cleanup.alreadyRemoved"))}</span>`
                    : ""
                }
                <span class="badge ${c.danger}">${levelLabel(c.danger)}</span>
              </span>
            </li>`;
        })
        .join("")
    : "";

  const registryRows = catalog
    .filter((x) => x.target === "registry")
    .map((x) => tweakRow(x, `tw.${x.id}`))
    .join("");

  const installRows = catalog
    .filter((x) => x.target === "install-mode")
    .map((x) => tweakRow(x, `tw.${x.id}`))
    .join("");

  const manifestRows = catalog
    .filter((x) => x.target === "manifest")
    .map((x) => tweakRow(x, `tw.${x.id}`))
    .join("");

  const appsBlock =
    view.nvidiaApps === null
      ? `<p class="muted empty">${escapeHtml(t("cleanup.apps.loading"))}</p>`
      : `<ul class="tweaks">${view.nvidiaApps
          .map(
            (app) => `<li class="row">
              <span class="nvidia-text">
                <strong>${escapeHtml(app.title)}</strong>
                <em class="muted">${
                  app.installed
                    ? escapeHtml(
                        [app.version, app.location]
                          .filter((value): value is string => Boolean(value))
                          .join(" · "),
                      )
                    : escapeHtml(t("cleanup.apps.notInstalledHint"))
                }</em>
              </span>
              <span class="meta">
                <span class="badge ${app.installed ? "caution" : "safe"}">${escapeHtml(
                  app.installed ? t("cleanup.apps.installed") : t("cleanup.apps.notInstalled"),
                )}</span>
                ${
                  app.installed && app.can_uninstall
                    ? `<button data-action="remove-nvapp" data-id="${escapeHtml(
                        app.id,
                      )}" data-title="${escapeHtml(app.title)}">${escapeHtml(
                        t("cleanup.apps.remove"),
                      )}</button>`
                    : ""
                }
                ${
                  app.installed && !app.can_uninstall
                    ? `<span class="muted">${escapeHtml(t("cleanup.apps.noUninstaller"))}</span>`
                    : ""
                }
              </span>
            </li>`,
          )
          .join("")}</ul>`;

  return `
    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("cleanup.group.components"))}</h2>
        ${
          components
            ? `<span class="badge none">${escapeHtml(components.package_version)}</span>`
            : ""
        }
      </div>
      <p class="muted">${escapeHtml(t("cleanup.group.componentsHint"))}</p>
      <p class="muted">${escapeHtml(t("cleanup.hint"))}</p>
      <div class="legend">${legend}</div>
      ${
        components
          ? `<p class="summary">
               ${escapeHtml(t("cleanup.freed"))}: <strong>${humanBytes(
                 Math.max(0, components.size_before - components.size_after_estimate),
               )}</strong>
               · ${escapeHtml(t("cleanup.componentsWillRemove"))}: <strong>${willRemove.length}</strong>
             </p>
             <ul class="tweaks">${componentRows}</ul>`
          : `<p class="muted empty">${escapeHtml(t("cleanup.noPackage"))}</p>`
      }
    </section>

    <section class="card">
      <h2>${escapeHtml(t("cleanup.tweaks.title"))}</h2>
      <p class="muted">${escapeHtml(t("cleanup.tweaks.hint"))}</p>

      <div class="card-section">
        <h3>${escapeHtml(t("cleanup.group.registry"))}</h3>
        <p class="muted">${escapeHtml(t("cleanup.group.registryHint"))}</p>
        <ul class="tweaks">${registryRows}</ul>
      </div>

      <div class="card-section">
        <h3>${escapeHtml(t("cleanup.group.install"))}</h3>
        <p class="muted">${escapeHtml(t("cleanup.group.installHint"))}</p>
        <ul class="tweaks">${installRows}</ul>
      </div>

      <div class="card-section">
        <h3>${escapeHtml(t("cleanup.group.manifest"))}</h3>
        <p class="muted">${escapeHtml(t("cleanup.group.manifestHint"))}</p>
        <ul class="tweaks">${manifestRows}</ul>
      </div>
    </section>

    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("cleanup.apps.title"))}</h2>
        <button data-action="refresh-nvapps">${escapeHtml(t("cleanup.apps.refresh"))}</button>
      </div>
      <p class="muted">${escapeHtml(t("cleanup.apps.hint"))}</p>
      ${appsBlock}
    </section>`;
}

/** Строка настройки с описанием и пометкой опасности. */
function tweakRow(tweak: TweakInfo, titleKey: string): string {
  const title = t(titleKey);
  const desc = t(`${titleKey}.desc`);
  const showSubject = tweak.target === "registry";

  return `
    <li class="row">
      <label class="check">
        <input type="checkbox" data-tweak="${escapeHtml(tweak.id)}" ${tweak.enabled ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(title === titleKey ? tweak.id : title)}</strong>
          <em class="muted">${escapeHtml(desc === `${titleKey}.desc` ? tweak.id : desc)}</em>
          ${
            showSubject
              ? `<em class="muted mono subject">${escapeHtml(tweak.subject)}${
                  tweak.value_name ? `\\${tweak.value_name} = ${escapeHtml(tweak.value_data ?? "")}` : ""
                }</em>`
              : ""
          }
        </span>
      </label>
      <span class="badge ${tweak.danger}">${levelLabel(tweak.danger)}</span>
    </li>`;
}

/** Пометка опасности из перечисления на язык интерфейса. */
function levelLabel(danger: Danger): string {
  const key = danger === "required" ? "cleanup.required" : `cleanup.${danger}`;
  const text = t(key);
  return text === key ? danger : text;
}

/** Опасные позиции идут вверх — их нужно видеть первыми. */
function rank(danger: Danger): number {
  return danger === "dangerous" ? 0 : danger === "caution" ? 1 : danger === "safe" ? 2 : 3;
}

/** Обновляет подписи ползунков гаммы без перерисовки страницы. */
function syncDisplayGammaLabels(): void {
  const brightness = contentEl.querySelector<HTMLInputElement>("#display-brightness");
  const contrast = contentEl.querySelector<HTMLInputElement>("#display-contrast");
  const gamma = contentEl.querySelector<HTMLInputElement>("#display-gamma");
  const brightnessOut = contentEl.querySelector<HTMLOutputElement>(
    "#display-brightness-value",
  );
  const contrastOut = contentEl.querySelector<HTMLOutputElement>("#display-contrast-value");
  const gammaOut = contentEl.querySelector<HTMLOutputElement>("#display-gamma-value");
  if (brightness && brightnessOut) brightnessOut.textContent = brightness.value;
  if (contrast && contrastOut) contrastOut.textContent = contrast.value;
  if (gamma && gammaOut) gammaOut.textContent = (Number(gamma.value) / 100).toFixed(2);
}

/** Меняет разрешение, частоту и ориентацию. */
async function applyDisplayModeAction(button: HTMLButtonElement): Promise<void> {
  const display = currentDisplay();
  if (!display) return;
  const resolution = contentEl.querySelector<HTMLSelectElement>("#display-resolution");
  const refresh = contentEl.querySelector<HTMLSelectElement>("#display-refresh");
  const orientation = contentEl.querySelector<HTMLSelectElement>("#display-orientation");
  const [width, height] = (resolution?.value ?? "").split("x").map(Number);
  const refreshValue = Number(refresh?.value ?? 0);
  const orientationValue = Number(orientation?.value ?? display.orientation);
  if (!width || !height || !refreshValue) {
    toast(t("display.mode.invalid"));
    return;
  }
  if (!canChangeDisplay()) return;

  const old = {
    width: display.width,
    height: display.height,
    refresh: display.refresh,
    orientation: display.orientation,
  };
  button.disabled = true;
  try {
    await api.applyDisplayMode(
      display.device,
      width,
      height,
      refreshValue,
      orientationValue,
    );
    beginDisplayUndo(() =>
      api.applyDisplayMode(
        display.device,
        old.width,
        old.height,
        old.refresh,
        old.orientation,
      ),
    );
    await loadDisplays(false);
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Применяет своё разрешение с возможностью отката. */
async function applyCustomDisplayModeAction(button: HTMLButtonElement): Promise<void> {
  const display = currentDisplay();
  if (!display) return;
  const width = Number(
    contentEl.querySelector<HTMLInputElement>("#display-custom-width")?.value || 0,
  );
  const height = Number(
    contentEl.querySelector<HTMLInputElement>("#display-custom-height")?.value || 0,
  );
  const refresh = Number(
    contentEl.querySelector<HTMLInputElement>("#display-custom-refresh")?.value || 0,
  );
  if (width < 320 || height < 200 || refresh < 24) {
    toast(t("display.mode.invalid"));
    return;
  }
  if (!canChangeDisplay()) return;

  const old = {
    width: display.width,
    height: display.height,
    refresh: display.refresh,
    orientation: display.orientation,
  };
  button.disabled = true;
  try {
    await api.applyDisplayMode(display.device, width, height, refresh, display.orientation);
    beginDisplayUndo(() =>
      api.applyDisplayMode(
        display.device,
        old.width,
        old.height,
        old.refresh,
        old.orientation,
      ),
    );
    await loadDisplays(false);
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Меняет масштабирование монитора. */
async function applyDisplayScalingAction(button: HTMLButtonElement): Promise<void> {
  const display = currentDisplay();
  if (!display) return;
  const scaling = Number(
    contentEl.querySelector<HTMLSelectElement>("#display-scaling")?.value || 0,
  );
  if (!scaling || !canChangeDisplay()) return;
  const old = display.scaling;
  button.disabled = true;
  try {
    await api.setDisplayScaling(display.device, scaling);
    beginDisplayUndo(() =>
      old ? api.setDisplayScaling(display.device, old) : api.revertDisplayChanges(),
    );
    await loadDisplays(false);
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Меняет глубину, формат и диапазон цвета NVIDIA. */
async function applyDisplayColorAction(button: HTMLButtonElement): Promise<void> {
  const display = currentDisplay();
  if (!display?.color) return;
  if (!canChangeDisplay()) return;
  const depth = contentEl.querySelector<HTMLSelectElement>("#display-depth");
  const format = contentEl.querySelector<HTMLSelectElement>("#display-format");
  const range = contentEl.querySelector<HTMLSelectElement>("#display-range");
  if (!depth || !format || !range) return;

  const old = display.color;
  button.disabled = true;
  try {
    await api.setDisplayColor(
      display.device,
      Number(depth.value),
      Number(format.value),
      Number(range.value),
    );
    beginDisplayUndo(() =>
      api.setDisplayColor(display.device, old.depth, old.format, old.range),
    );
    await loadDisplays(false);
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Применяет или сбрасывает яркость, контраст и гамму. */
async function applyDisplayGammaAction(
  button: HTMLButtonElement,
  reset = false,
): Promise<void> {
  const display = currentDisplay();
  if (!display || !canChangeDisplay()) return;
  const brightness = contentEl.querySelector<HTMLInputElement>("#display-brightness");
  const contrast = contentEl.querySelector<HTMLInputElement>("#display-contrast");
  const gamma = contentEl.querySelector<HTMLInputElement>("#display-gamma");
  if (!brightness || !contrast || !gamma) return;

  if (reset) {
    brightness.value = "0";
    contrast.value = "0";
    gamma.value = "100";
    syncDisplayGammaLabels();
  }

  const brightnessValue = Number(brightness.value);
  const contrastValue = Number(contrast.value);
  const gammaValue = Number(gamma.value);

  button.disabled = true;
  try {
    await api.setDisplayGamma(
      display.device,
      brightnessValue,
      contrastValue,
      gammaValue / 100,
    );
    view.displayBrightness = brightnessValue;
    view.displayContrast = contrastValue;
    view.displayGamma = gammaValue;
    beginDisplayUndo(() => api.revertDisplayChanges());
    toast(t("display.gamma.applied"));
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Включает или выключает HDR. */
async function toggleDisplayHdrAction(button: HTMLButtonElement): Promise<void> {
  const display = currentDisplay();
  if (!display?.hdr_supported) return;
  if (!canChangeDisplay()) return;
  const old = display.hdr_enabled;
  button.disabled = true;
  try {
    await api.setDisplayHdr(display.device, !old);
    beginDisplayUndo(() => api.setDisplayHdr(display.device, old));
    await loadDisplays(false);
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Запускает CRU или его служебную утилиту. */
async function openDisplayToolAction(
  button: HTMLButtonElement,
  tool: "cru" | "reset" | "restart" | "nvidia",
): Promise<void> {
  if (tool === "reset" || tool === "restart") {
    const question =
      tool === "reset" ? t("display.cru.resetConfirm") : t("display.cru.restartConfirm");
    if (!window.confirm(question)) return;
  }
  button.disabled = true;
  try {
    await api.openDisplayTool(tool);
    toast(
      tool === "nvidia"
        ? t("nvidia.vsr.opened")
        : t(tool === "cru" ? "display.cru.opened" : "display.cru.started"),
    );
  } catch (e) {
    reportError(e);
    render();
  } finally {
    if (button.isConnected) button.disabled = false;
  }
}

/** Уникальные разрешения монитора, крупные сверху. */
function displayResolutions(display: DisplayInfo): { width: number; height: number }[] {
  const unique = new Map<string, { width: number; height: number }>();
  for (const mode of display.modes) {
    unique.set(`${mode.width}x${mode.height}`, {
      width: mode.width,
      height: mode.height,
    });
  }
  return Array.from(unique.values()).sort(
    (a, b) => b.width * b.height - a.width * a.height || b.width - a.width,
  );
}

/** Частоты для выбранного разрешения, высокие сверху. */
function displayRefreshRates(
  display: DisplayInfo,
  width: number,
  height: number,
): number[] {
  const rates = new Set<number>();
  for (const mode of display.modes) {
    if (mode.width === width && mode.height === height && mode.refresh > 1) {
      rates.add(mode.refresh);
    }
  }
  return Array.from(rates).sort((a, b) => b - a);
}

/** Подпись параметра цвета; числовое значение — запасной вариант. */
function displayColorLabel(kind: "format" | "range", value: number): string {
  const key = `display.${kind}.${value}`;
  const text = t(key);
  return text === key ? String(value) : text;
}

function refreshOptionsMarkup(rates: number[], selected: number): string {
  return rates
    .map(
      (rate) =>
        `<option value="${rate}" ${rate === selected ? "selected" : ""}>${rate} ${escapeHtml(
          t("display.hz"),
        )}</option>`,
    )
    .join("");
}

/**
 * Вкладка «Дисплей»: монитор, режим, цвет, HDR и CRU.
 */
function displayView(): string {
  const displays = view.displays;
  if (displays === null) {
    return `<section class="card"><h2>${escapeHtml(
      t("display.title"),
    )}</h2><p class="muted empty">${escapeHtml(t("display.loading"))}</p></section>`;
  }
  if (!displays.length) {
    return `<section class="card"><h2>${escapeHtml(
      t("display.title"),
    )}</h2><p class="muted empty">${escapeHtml(t("display.empty"))}</p></section>`;
  }

  const display = currentDisplay() ?? displays[0];
  if (!display) return "";
  const adapter = display.adapter || t("display.unknownAdapter");
  const monitor = display.monitor || t("display.unknownMonitor");
  const resolutions = displayResolutions(display);
  const refreshRates = displayRefreshRates(display, display.width, display.height);
  const primaryBadge = display.primary
    ? `<span class="badge safe">${escapeHtml(t("display.primary"))}</span>`
    : "";

  const monitorOptions = displays
    .map(
      (item) =>
        `<option value="${escapeHtml(item.device)}" ${
          item.device === display.device ? "selected" : ""
        }>${item.primary ? "★ " : ""}${escapeHtml(item.adapter)}${
          item.monitor ? ` — ${escapeHtml(item.monitor)}` : ""
        } · ${item.width}×${item.height}</option>`,
    )
    .join("");

  const resolutionOptions = resolutions
    .map(
      (item) =>
        `<option value="${item.width}x${item.height}" ${
          item.width === display.width && item.height === display.height ? "selected" : ""
        }>${item.width} × ${item.height}</option>`,
    )
    .join("");

  const orientationOptions = [
    [0, "display.orientation.default"],
    [1, "display.orientation.90"],
    [2, "display.orientation.180"],
    [3, "display.orientation.270"],
  ]
    .map(
      ([value, key]) =>
        `<option value="${value}" ${
          display.orientation === value ? "selected" : ""
        }>${escapeHtml(t(key as string))}</option>`,
    )
    .join("");

  const color = display.color;
  const colorBlock = color
    ? (() => {
        const depths = Array.from(new Set([8, 10, 12, color.depth])).sort((a, b) => a - b);
        const formats = Array.from(new Set([0, 1, 2, 3, color.format])).sort(
          (a, b) => a - b,
        );
        const ranges = Array.from(new Set([0, 1, color.range])).sort((a, b) => a - b);
        const depthOptions = depths
          .map(
            (depth) =>
              `<option value="${depth}" ${
                depth === color.depth ? "selected" : ""
              }>${depth} ${escapeHtml(t("display.bits"))}</option>`,
          )
          .join("");
        const formatOptions = formats
          .map(
            (format) =>
              `<option value="${format}" ${
                format === color.format ? "selected" : ""
              }>${escapeHtml(displayColorLabel("format", format))}</option>`,
          )
          .join("");
        const rangeOptions = ranges
          .map(
            (range) =>
              `<option value="${range}" ${
                range === color.range ? "selected" : ""
              }>${escapeHtml(displayColorLabel("range", range))}</option>`,
          )
          .join("");
        return `<div class="display-grid">
          <label class="field"><span>${escapeHtml(t("display.color.depth"))}</span>
            <select id="display-depth">${depthOptions}</select></label>
          <label class="field"><span>${escapeHtml(t("display.color.format"))}</span>
            <select id="display-format">${formatOptions}</select></label>
          <label class="field"><span>${escapeHtml(t("display.color.range"))}</span>
            <select id="display-range">${rangeOptions}</select></label>
        </div>
        <button class="primary" data-action="apply-display-color">${escapeHtml(
          t("display.color.apply"),
        )}</button>`;
      })()
    : `<p class="muted">${escapeHtml(t("display.color.unavailable"))}</p>
       <p class="muted small">${escapeHtml(adapter)}</p>`;

  const hdr = display.hdr_supported
    ? `<div class="row-between">
         <p class="muted">${escapeHtml(
           display.hdr_enabled ? t("display.hdr.onHint") : t("display.hdr.offHint"),
         )}</p>
         <span class="badge ${display.hdr_enabled ? "safe" : "none"}">${escapeHtml(
           display.hdr_enabled ? t("display.hdr.on") : t("display.hdr.off"),
         )}</span>
       </div>
       <button data-action="toggle-display-hdr">${escapeHtml(
         display.hdr_enabled ? t("display.hdr.disable") : t("display.hdr.enable"),
       )}</button>`
    : `<p class="muted">${escapeHtml(t("display.hdr.unsupported"))}</p>`;

  return `
    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("display.title"))}</h2>
        <button data-action="refresh-displays">${escapeHtml(t("display.refresh"))}</button>
      </div>
      <p class="muted">${escapeHtml(t("display.hint"))}</p>
      <label class="field">
        <span>${escapeHtml(t("display.monitor"))}</span>
        <select id="display-device">${monitorOptions}</select>
      </label>
      <p class="muted">
        ${escapeHtml(adapter)} · ${escapeHtml(monitor)} · ${display.width}×${display.height}
        · ${display.refresh} ${escapeHtml(t("display.hz"))} ${primaryBadge}
      </p>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.mode.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.mode.hint"))}</p>
      <div class="display-grid">
        <label class="field">
          <span>${escapeHtml(t("display.resolution"))}</span>
          <select id="display-resolution">${resolutionOptions}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("display.refresh.rate"))}</span>
          <select id="display-refresh">${refreshOptionsMarkup(
            refreshRates,
            refreshRates.includes(display.refresh) ? display.refresh : refreshRates[0] ?? 0,
          )}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("display.orientation"))}</span>
          <select id="display-orientation">${orientationOptions}</select>
        </label>
      </div>
      <button class="primary" data-action="apply-display-mode">${escapeHtml(
        t("display.mode.apply"),
      )}</button>
      <p class="muted small">${escapeHtml(t("display.mode.safety"))}</p>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.custom.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.custom.hint"))}</p>
      <div class="display-grid">
        <label class="field">
          <span>${escapeHtml(t("display.custom.width"))}</span>
          <input type="number" id="display-custom-width" min="320" max="7680" step="1" value="${display.width}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("display.custom.height"))}</span>
          <input type="number" id="display-custom-height" min="200" max="4320" step="1" value="${display.height}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("display.custom.refresh"))}</span>
          <input type="number" id="display-custom-refresh" min="24" max="500" step="1" value="${display.refresh}"/>
        </label>
      </div>
      <button class="primary" data-action="apply-custom-display-mode">${escapeHtml(
        t("display.custom.apply"),
      )}</button>
      <p class="muted small">${escapeHtml(t("display.custom.safety"))}</p>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.scaling.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.scaling.hint"))}</p>
      <label class="field">
        <span>${escapeHtml(t("display.scaling.title"))}</span>
        <select id="display-scaling">
          ${(
            [
              [1, t("display.scaling.identity")],
              [2, t("display.scaling.centered")],
              [3, t("display.scaling.stretched")],
              [4, t("display.scaling.aspect")],
            ] as [number, string][]
          )
            .map(
              ([value, label]) =>
                `<option value="${value}" ${
                  display.scaling === value ? "selected" : ""
                }>${escapeHtml(label)}</option>`,
            )
            .join("")}
        </select>
      </label>
      <button data-action="apply-display-scaling">${escapeHtml(
        t("display.scaling.apply"),
      )}</button>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.color.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.color.hint"))}</p>
      ${colorBlock}
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.gamma.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.gamma.hint"))}</p>
      <div class="display-sliders">
        <label class="slider-field">
          <span>${escapeHtml(t("display.gamma.brightness"))} <output id="display-brightness-value">${
            view.displayBrightness
          }</output></span>
          <input type="range" id="display-brightness" min="-100" max="100" step="1" value="${
            view.displayBrightness
          }"/>
        </label>
        <label class="slider-field">
          <span>${escapeHtml(t("display.gamma.contrast"))} <output id="display-contrast-value">${
            view.displayContrast
          }</output></span>
          <input type="range" id="display-contrast" min="-100" max="100" step="1" value="${
            view.displayContrast
          }"/>
        </label>
        <label class="slider-field">
          <span>${escapeHtml(t("display.gamma.gamma"))} <output id="display-gamma-value">${(
            view.displayGamma / 100
          ).toFixed(2)}</output></span>
          <input type="range" id="display-gamma" min="50" max="250" step="1" value="${
            view.displayGamma
          }"/>
        </label>
      </div>
      <div class="row">
        <button class="primary" data-action="apply-display-gamma">${escapeHtml(
          t("display.gamma.apply"),
        )}</button>
        <button data-action="reset-display-gamma">${escapeHtml(
          t("display.gamma.reset"),
        )}</button>
      </div>
      <p class="muted small">${escapeHtml(t("display.gamma.note"))}</p>
    </section>

    <section class="card">
      <h2>HDR</h2>
      ${hdr}
    </section>

    <section class="card">
      <h2>${escapeHtml(t("display.cru.title"))}</h2>
      <p class="muted">${escapeHtml(t("display.cru.hint"))}</p>
      <div class="row">
        <button class="primary" data-action="open-display-tool" data-tool="cru">${escapeHtml(
          t("display.cru.open"),
        )}</button>
        <button data-action="open-display-tool" data-tool="reset">${escapeHtml(
          t("display.cru.reset"),
        )}</button>
        <button data-action="open-display-tool" data-tool="restart">${escapeHtml(
          t("display.cru.restart"),
        )}</button>
      </div>
      <p class="muted small">${escapeHtml(t("display.cru.license"))}</p>
    </section>`;
}

/**
 * Категории настроек драйвера, как вкладки NVIDIA Profile Inspector.
 *
 * Порядок совпадает со справочником драйвера; пустые категории не
 * показываются. «Прочее» — настройки, которые драйвер знает, но
 * справочник не описывает.
 */
const SEARCH_ICON = `<svg class="search-icon" viewBox="0 0 16 16" aria-hidden="true">
  <circle cx="7" cy="7" r="4.5"/><path d="M10.5 10.5 14 14"/>
</svg>`;

const NVIDIA_GROUPS: { key: string; labelKey: string }[] = [
  { key: "compat", labelKey: "nvidia.group.compat" },
  { key: "sync", labelKey: "nvidia.group.sync" },
  { key: "aa", labelKey: "nvidia.group.aa" },
  { key: "texture", labelKey: "nvidia.group.texture" },
  { key: "upscaling", labelKey: "nvidia.group.upscaling" },
  { key: "render", labelKey: "nvidia.group.render" },
  { key: "system", labelKey: "nvidia.group.system" },
  { key: "sli", labelKey: "nvidia.group.sli" },
  { key: "stereo", labelKey: "nvidia.group.stereo" },
  { key: "opengl", labelKey: "nvidia.group.opengl" },
  { key: "advanced", labelKey: "nvidia.group.advanced" },
];

const NVIDIA_PRESETS: { id: NvidiaPreset; labelKey: string }[] = [
  { id: "dlss_quality", labelKey: "nvidia.preset.dlssQuality" },
  { id: "dlss_performance", labelKey: "nvidia.preset.dlssPerformance" },
  { id: "gsync_on", labelKey: "nvidia.preset.gsyncOn" },
  { id: "gsync_off", labelKey: "nvidia.preset.gsyncOff" },
  { id: "rtx_hdr_on", labelKey: "nvidia.preset.rtxHdrOn" },
  { id: "rtx_hdr_off", labelKey: "nvidia.preset.rtxHdrOff" },
];

function nvidiaGroupLabel(key: string): string {
  const group = NVIDIA_GROUPS.find((item) => item.key === key);
  return group ? t(group.labelKey) : key;
}

/**
 * Вкладка «Параметры NVIDIA»: полная замена NVIDIA Profile Inspector.
 *
 * Здесь все настройки драйвера, разложенные по категориям Profile
 * Inspector. Глобальные настройки и профиль игры отличаются лишь тем,
 * куда пишется значение.
 */
function nvidiaPanel(): string {
  const profile = view.nvidiaProfile;
  const current = view.nvidia;
  const apps = current?.apps ?? [];

  const query = view.gamesQuery.trim().toLowerCase();
  const matches = (view.games ?? [])
    .map((game, index) => ({ game, index }))
    .filter(
      ({ game }) =>
        !query ||
        game.title.toLowerCase().includes(query) ||
        game.exe.toLowerCase().includes(query) ||
        game.path.toLowerCase().includes(query),
    );

  const gamesBlock =
    view.games === null
      ? `<p class="muted empty">${escapeHtml(t("nvidia.games.loading"))}</p>`
      : matches.length
        ? `<div class="games-list"><ul class="tweaks">${matches
            .map(
              ({ game, index }) => `<li class="row ${
                view.selectedGame?.path === game.path && view.selectedGame?.exe === game.exe
                  ? "selected"
                  : ""
              }">
                <span class="nvidia-text">
                  <strong>${escapeHtml(game.title)}</strong>
                  <em class="muted">${escapeHtml(game.source)} · ${escapeHtml(game.path)}</em>
                </span>
                <span class="meta">
                  ${
                    game.profile
                      ? `<span class="badge safe" title="${escapeHtml(game.profile)}">${escapeHtml(
                          t("nvidia.games.hasProfile"),
                        )}</span>`
                      : game.profile_known
                        ? `<span class="badge none">${escapeHtml(t("nvidia.games.noProfileBadge"))}</span>`
                        : ""
                  }
                  <span class="muted mono">${escapeHtml(game.exe)}</span>
                  <label class="gpu-preference">
                    <span class="muted">${escapeHtml(t("nvidia.games.gpu"))}</span>
                    <select data-action="set-game-gpu" data-index="${index}" aria-label="${escapeHtml(
                      `${game.title}: ${t("nvidia.games.gpu")}`,
                    )}">
                      <option value="auto" ${
                        game.gpu_preference === "auto" ? "selected" : ""
                      }>${escapeHtml(t("nvidia.games.gpu.auto"))}</option>
                      <option value="power_saving" ${
                        game.gpu_preference === "power_saving" ? "selected" : ""
                      }>${escapeHtml(t("nvidia.games.gpu.power"))}</option>
                      <option value="high_performance" ${
                        game.gpu_preference === "high_performance" ? "selected" : ""
                      }>${escapeHtml(t("nvidia.games.gpu.high"))}</option>
                    </select>
                  </label>
                  <button data-action="open-game" data-index="${index}">${escapeHtml(
                    t("nvidia.games.open"),
                  )}</button>
                </span>
              </li>`,
            )
            .join("")}</ul></div>`
        : `<p class="muted empty">${escapeHtml(
            query ? t("nvidia.games.nothing") : t("nvidia.games.empty"),
          )}</p>`;

  const addCard = view.addGameOpen
    ? `<section class="card">
        <h2>${escapeHtml(t("nvidia.add.title"))}</h2>
        <p class="muted">${escapeHtml(t("nvidia.add.hint"))}</p>
        <label class="field">
          <span>${escapeHtml(t("nvidia.create.name"))}</span>
          <input type="text" id="game-profile-name" value="${escapeHtml(view.addGameName)}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("nvidia.create.exe"))}</span>
          <div class="field-row">
            <input type="text" id="game-profile-exe" value="${escapeHtml(
              view.addGameExe,
            )}" placeholder="game.exe"/>
            <button data-action="pick-exe">${escapeHtml(t("nvidia.add.browse"))}</button>
          </div>
          <em class="muted">${escapeHtml(t("nvidia.create.exe.hint"))}</em>
        </label>
        <div class="row">
          <button class="primary" data-action="create-game-profile">${escapeHtml(
            t("nvidia.create.button"),
          )}</button>
          <button data-action="close-add-game">${escapeHtml(t("nvidia.add.cancel"))}</button>
        </div>
      </section>`
    : "";

  const selectedMatches =
    !query ||
    !view.selectedGame ||
    view.selectedGame.title.toLowerCase().includes(query) ||
    view.selectedGame.exe.toLowerCase().includes(query) ||
    view.selectedGame.path.toLowerCase().includes(query);

  const knownGames = (view.games ?? []).filter((game) => game.profile_known);
  const withProfile = knownGames.filter((game) => game.profile).length;
  const summary = view.games?.length
    ? `<p class="muted games-summary">${escapeHtml(t("nvidia.games.found"))}: <strong>${
        view.games.length
      }</strong> · ${escapeHtml(t("nvidia.games.withProfile"))}: <strong>${withProfile}</strong></p>`
    : "";

  const missingBlock =
    view.gameMissingProfile && !view.addGameOpen && selectedMatches
      ? `<div class="game-missing">
          <div>
            <strong>${escapeHtml(t("nvidia.noProfile.title"))}${
              view.selectedGame ? ` — ${escapeHtml(view.selectedGame.title)}` : ""
            }</strong>
            <p class="muted">${escapeHtml(t("nvidia.noProfile.hint"))}</p>
          </div>
          <button class="primary" data-action="open-add-game">${escapeHtml(
            t("nvidia.games.add"),
          )}</button>
        </div>`
      : "";

  const allSettings = current?.settings ?? [];
  const settingQuery = view.nvidiaSettingQuery.trim().toLowerCase();
  const groups = NVIDIA_GROUPS.map((group) => ({
    ...group,
    count: allSettings.filter((setting) => setting.group === group.key).length,
  })).filter((group) => group.count > 0);
  const activeGroup = groups.some((group) => group.key === view.nvidiaGroup)
    ? view.nvidiaGroup
    : (groups[0]?.key ?? "sync");
  const visibleSettings = settingQuery
    ? allSettings.filter((setting) => {
        const id = `0x${setting.id.toString(16).padStart(8, "0")}`;
        const title = t(`nvidia.setting.${setting.key}`);
        return `${setting.name} ${title} ${setting.key} ${nvidiaGroupLabel(
          setting.group,
        )} ${id}`
          .toLowerCase()
          .includes(settingQuery);
      })
    : allSettings.filter((setting) => setting.group === activeGroup);

  const settingsToolbar = current
    ? `<div class="settings-nav">
        <div class="settings-search">
          <div class="search-box">
            ${SEARCH_ICON}
            <input type="search" id="nvidia-setting-search" value="${escapeHtml(
              view.nvidiaSettingQuery,
            )}" placeholder="${escapeHtml(t("nvidia.settings.placeholder"))}"
              aria-label="${escapeHtml(t("nvidia.settings.search"))}"/>
          </div>
          <span class="muted settings-count">${visibleSettings.length} / ${allSettings.length}</span>
        </div>
        <div class="group-tabs">
          ${groups
            .map(
              (group) => `<button class="group-tab ${
                !settingQuery && group.key === activeGroup ? "active" : ""
              }" data-action="select-nvidia-group" data-group="${escapeHtml(group.key)}">
                ${escapeHtml(t(group.labelKey))}<span class="count">${group.count}</span>
              </button>`,
            )
            .join("")}
        </div>
      </div>`
    : "";

  const settingsBody = current
    ? visibleSettings.length
      ? `<ul class="tweaks nvidia-settings-list">${visibleSettings
          .map(nvidiaSettingRow)
          .join("")}</ul>`
      : `<p class="muted empty">${escapeHtml(
          settingQuery ? t("nvidia.settings.empty") : t("nvidia.settings.none"),
        )}</p>`
    : `<p class="muted empty">${escapeHtml(
        view.nvidiaError ? t("nvidia.settings.unavailable") : t("nvidia.loading"),
      )}</p>`;

  const extraHint = visibleSettings.some((setting) => setting.key.startsWith("extra_"))
    ? `<p class="settings-note">${escapeHtml(t("nvidia.settings.extraHint"))}</p>`
    : "";

  const backupCard = `<section class="card">
      <h2>${escapeHtml(t("nvidia.backup.title"))}</h2>
      <p class="muted">${escapeHtml(t("nvidia.backup.hint"))}</p>
      <div class="row">
        <button data-action="export-drs-backup" ${view.busy ? "disabled" : ""}>${escapeHtml(
          t("nvidia.backup.export"),
        )}</button>
        <button data-action="import-drs-backup" ${view.busy ? "disabled" : ""}>${escapeHtml(
          t("nvidia.backup.import"),
        )}</button>
      </div>
    </section>`;

  const presetCard = `<section class="card">
      <h2>${escapeHtml(t("nvidia.preset.title"))}</h2>
      <p class="muted">${escapeHtml(
        t("nvidia.preset.hint").replace("{profile}", profile ?? t("nvidia.global")),
      )}</p>
      <div class="row preset-actions">
        ${NVIDIA_PRESETS.map(
          (preset) => `<button data-action="apply-nvidia-preset" data-preset="${preset.id}" ${
            view.busy || !current ? "disabled" : ""
          }>${escapeHtml(t(preset.labelKey))}</button>`,
        ).join("")}
      </div>
      <h3>${escapeHtml(t("nvidia.vsr.title"))}</h3>
      <p class="muted">${escapeHtml(t("nvidia.vsr.hint"))}</p>
      <button data-action="open-display-tool" data-tool="nvidia" ${
        view.busy ? "disabled" : ""
      }>${escapeHtml(t("nvidia.vsr.open"))}</button>
    </section>`;

  const settingsCard = view.gameMissingProfile
    ? ""
    : `<section class="card" id="nvidia-settings">
        <div class="row-between">
          <h2>${escapeHtml(profile ?? t("nvidia.global"))}</h2>
          <div class="row">
            ${
              profile !== null
                ? `<button data-action="select-nvidia-global">${escapeHtml(
                    t("nvidia.global"),
                  )}</button>
                   <button data-action="delete-nvidia-profile" data-name="${escapeHtml(
                     profile,
                   )}">${escapeHtml(t("nvidia.delete"))}</button>`
                : ""
            }
            <button data-action="reload-nvidia">${escapeHtml(t("nvidia.refresh"))}</button>
          </div>
        </div>
        ${apps.length ? `<p class="muted mono">${escapeHtml(apps.join(", "))}</p>` : ""}
        <p class="muted">${escapeHtml(t("nvidia.default.hint"))}</p>
        ${settingsToolbar}
        ${extraHint}
        ${settingsBody}
      </section>`;

  return `
    <section class="card">
      <h2>${escapeHtml(t("nvidia.title"))}</h2>
      <p class="muted">${escapeHtml(t("nvidia.hint"))}</p>

      <div class="search-row">
        <div class="search-box">
          ${SEARCH_ICON}
          <input type="search" id="game-search" value="${escapeHtml(
            view.gamesQuery,
          )}" placeholder="${escapeHtml(t("nvidia.games.placeholder"))}"
            aria-label="${escapeHtml(t("nvidia.games.search"))}"/>
        </div>
        <button data-action="refresh-games">${escapeHtml(t("nvidia.games.refresh"))}</button>
        <button data-action="open-add-game">${escapeHtml(t("nvidia.games.add"))}</button>
        <button data-action="select-nvidia-global">${escapeHtml(t("nvidia.global"))}</button>
      </div>

      ${summary}
      ${missingBlock}
      ${view.addGameOpen ? "" : gamesBlock}
    </section>

    ${addCard}
    ${backupCard}
    ${presetCard}
    ${settingsCard}`;
}

/** Подпись варианта: перевод, если он есть, иначе строка драйвера. */
function nvidiaOptionLabel(setting: NvidiaSetting, option: NvidiaOption): string {
  const key = `nvidia.option.${setting.key}.${option.key}`;
  const translated = t(key);
  return translated === key ? option.label : translated;
}

/** Значение для человека: подпись варианта, число или шестнадцатеричный вид. */
function nvidiaValueLabel(setting: NvidiaSetting, value: number): string {
  const option = setting.options.find((item) => item.value === value);
  if (option) return nvidiaOptionLabel(setting, option);
  if (value > 99_999) {
    return `0x${value.toString(16).toUpperCase().padStart(8, "0")}`;
  }
  return String(value);
}

/** Строка настройки: подпись слева, значение справа. */
function nvidiaSettingRow(setting: NvidiaSetting): string {
  const base = `nvidia.setting.${setting.key}`;
  const translated = t(base);
  const title = translated === base ? setting.name : translated;
  const hintKey = `${base}.hint`;
  const hint = t(hintKey);
  const description = hint === hintKey ? (setting.description ?? "") : hint;
  const shortDescription =
    description.length > 180 ? `${description.slice(0, 180).trimEnd()}…` : description;
  const hex = `0x${setting.id.toString(16).toUpperCase().padStart(8, "0")}`;
  const defaultValue =
    setting.default_value === null
      ? null
      : nvidiaValueLabel(setting, setting.default_value);
  const meta = [hex, defaultValue === null ? "" : `${t("nvidia.defaultShort")}: ${defaultValue}`]
    .filter(Boolean)
    .join(" · ");
  // Значение драйвера уже показано в строке метаданных: в самом поле
  // достаточно короткой надписи, иначе длинный вариант обрезается.
  const defaultLabel = t("nvidia.default");

  let control: string;
  if (setting.options.length) {
    const options = setting.options
      .map((option) => {
        const label = nvidiaOptionLabel(setting, option);
        return `<option value="${option.value}" title="${escapeHtml(label)}" ${
          setting.value === option.value ? "selected" : ""
        }>${escapeHtml(label)}</option>`;
      })
      .join("");
    control = `<select data-nvidia-setting="${escapeHtml(setting.key)}">
      <option value="" ${setting.value === null ? "selected" : ""}>${escapeHtml(
        defaultLabel,
      )}</option>${options}
    </select>`;
  } else {
    control = `<input type="text" inputmode="numeric"
      value="${setting.value ?? ""}" placeholder="${escapeHtml(defaultLabel)}"
      data-nvidia-number="${escapeHtml(setting.key)}"/>`;
  }

  return `<li class="row nvidia-setting">
    <span class="nvidia-text">
      <strong>${escapeHtml(title)}</strong>
      ${
        shortDescription
          ? `<em class="muted setting-desc" title="${escapeHtml(description)}">${escapeHtml(
              shortDescription,
            )}</em>`
          : ""
      }
      <em class="muted mono setting-meta">${escapeHtml(meta)}</em>
    </span>
    ${control}
  </li>`;
}

/**
 * Вкладка «Запись».
 *
 * Здесь всё, что относится к записи экрана и видео: что снимать, с какой
 * частотой, сколько бит, куда складывать. В «Настройках» остаётся то, что
 * относится к программе целиком.
 */
/**
 * Оверлей открывается вторым окном приложения.
 *
 * Тот же самый интерфейс, но в режиме оверлея: вместо окна настроек
 * показывается панель поверх игры.
 *
 * Окно узнаёт себя по метке, которую задаёт Rust при создании: заголовок
 * и адрес для этого не годятся — заголовок ставит страница, а параметр
 * адреса теряется при загрузке из файла.
 */
const isOverlay = getCurrentWindow().label === "overlay";

// В окне оверлея нет ни шапки, ни фона: только панель поверх игры.
// Класс ставится до первой отрисовки, иначе мелькнул бы тёмный экран.
document.body.classList.toggle("overlay-mode", isOverlay);

/*
 * Масштаб интерфейса под размер окна.
 *
 * WebView масштабирует страницу целиком: текст, отступы и кнопки остаются
 * соразмерными, а не просто переставляются. Считать масштаб по CSS-ширине
 * нельзя — она сама зависит от него, поэтому берётся физический размер окна
 * и системный DPI.
 */
const BASE_UI_WIDTH = 960;
const MIN_UI_ZOOM = 0.85;
const MAX_UI_ZOOM = 1.15;

let appliedZoom = 0;
let zoomTimer = 0;

async function applyUiZoom(): Promise<void> {
  if (isOverlay) return;
  try {
    const window_ = getCurrentWindow();
    const [size, dpi] = await Promise.all([window_.innerSize(), window_.scaleFactor()]);
    const logicalWidth = size.width / dpi;
    if (!logicalWidth) return;

    const zoom = Math.min(MAX_UI_ZOOM, Math.max(MIN_UI_ZOOM, logicalWidth / BASE_UI_WIDTH));
    // Тот же масштаб повторно не ставим: resize приходит пачками, а каждое
    // применение — обмен с оболочкой.
    if (Math.abs(zoom - appliedZoom) < 0.005) return;
    appliedZoom = zoom;
    await getCurrentWebview().setZoom(zoom);
    scheduleScrollbar();
  } catch {
    // Окно закрывается или мост недоступен: масштаб не критичен.
  }
}

/** Пересчитывает масштаб после того, как окно перестало дёргаться. */
function scheduleUiZoom(): void {
  if (isOverlay || zoomTimer) return;
  zoomTimer = window.setTimeout(() => {
    zoomTimer = 0;
    void applyUiZoom();
  }, 80);
}

if (!isOverlay) {
  void applyUiZoom();
  const window_ = getCurrentWindow();
  void window_.onResized(() => scheduleUiZoom()).catch(() => undefined);
  void window_.onScaleChanged(() => scheduleUiZoom()).catch(() => undefined);
}

/**
 * Оверлей: панель поверх игры.
 *
 * Показывает, идёт ли запись, чем занята видеокарта, фильтры и профили
 * игр. Всё, чем пользуются во время игры, — здесь, чтобы не сворачивать
 * игру и не лезть в программу.
 */
function overlayWindowView(): string {
  const state = view.state;
  const telemetry = state?.telemetry ?? null;
  const frameStats = state?.frame_stats ?? null;
  const recording = state?.recording ?? false;
  const paused = state?.recording_paused ?? false;
  const color = state?.config.color;
  const games = state?.config.games ?? [];
  const file = state?.recording_file ?? "";
  const closeKey = state?.config.hotkeys.open_overlay.binding ?? "";
  const closeHint = closeKey ? `${closeKey} · ${t("overlay.hide")}` : t("overlay.hide");

  const metric = (label: string, value: string) => `
    <div class="ov-metric">
      <span class="ov-metric-value">${escapeHtml(value)}</span>
      <span class="ov-metric-label">${escapeHtml(label)}</span>
    </div>`;

  return `
    <div class="ov">
      <div class="ov-panel">
        <header class="ov-head">
          <span class="ov-logo">Kvant</span>
          <span class="ov-hint">${escapeHtml(closeHint)}</span>
        </header>

        <section class="ov-block ${recording ? "live" : ""}">
          <div class="ov-state">
            <span class="ov-dot"></span>
            ${escapeHtml(
              recording
                ? paused
                  ? t("overlay.state.paused")
                  : t("overlay.state.on")
                : t("overlay.state.off"),
            )}
          </div>
          <div class="ov-time" id="ov-time">${escapeHtml(recordingTimer)}</div>
          <div class="ov-file">${escapeHtml(t("overlay.file"))}</div>
          <div class="ov-file-name">${escapeHtml(file || "—")}</div>
          <div class="ov-actions">
            <button class="primary" data-ov="recording">${escapeHtml(
              recording ? t("overlay.stop") : t("overlay.start"),
            )}</button>
            ${
              recording
                ? `<button data-ov="pause">${escapeHtml(
                    paused ? t("overlay.resume") : t("overlay.pause"),
                  )}</button>`
                : ""
            }
            <button data-ov="moment">${escapeHtml(t("overlay.moment"))}</button>
            <button data-ov="folder">${escapeHtml(t("overlay.folder"))}</button>
          </div>
        </section>

        <section class="ov-block">
          <div class="ov-metrics">
            ${metric(t("ov.fps"), telemetry ? `${Math.round(telemetry.fps)}` : "—")}
            ${metric(
              t("ov.frameTime"),
              telemetry && telemetry.frame_time_ms > 0
                ? `${telemetry.frame_time_ms.toFixed(1)} ${t("ov.ms")}`
                : "—",
            )}
            ${metric(
              t("ov.low"),
              frameStats && frameStats.low_fps > 0
                ? `${Math.round(frameStats.low_fps)}`
                : "—",
            )}
            ${metric(
              t("ov.temperature"),
              telemetry ? `${telemetry.temperature_c} °C` : "—",
            )}
            ${metric(
              t("ov.memory"),
              telemetry
                ? `${telemetry.memory_used_mb} / ${telemetry.memory_total_mb}`
                : "—",
            )}
          </div>
          <canvas class="ov-graph" id="ov-graph" width="480" height="70"></canvas>
          <div class="ov-graph-caption">${escapeHtml(t("ov.frameGraph"))}</div>
          <canvas class="ov-graph" id="ov-frame-graph" width="480" height="70"></canvas>
        </section>

        <section class="ov-block">
          <h3>${escapeHtml(t("color.title"))}</h3>
          <div class="ov-filters">
            ${filters
              .map(
                ([value, title]) =>
                  `<button class="${color?.filter === value ? "on" : ""}" data-filter="${value}">${escapeHtml(
                    t(title),
                  )}</button>`,
              )
              .join("")}
          </div>
        </section>

        ${
          games.length
            ? `<section class="ov-block">
                <h3>${escapeHtml(t("games.title"))}</h3>
                <div class="ov-games">
                  ${games
                    .map(
                      (game) =>
                        `<div class="ov-game"><strong>${escapeHtml(
                          game.title,
                        )}</strong><span class="muted">${game.fps} fps · ${game.bitrate_kbps}</span></div>`,
                    )
                    .join("")}
                </div>
              </section>`
            : ""
        }
      </div>
    </div>`;
}

/**
 * Показывает или прячет большой оверлей.
 *
 * Команда уходит в Rust: окно создаётся с прозрачностью, поверх всего и
 * с флагом «не показывать в захвате» — из браузера это не сделать.
 *
 * Повторный вызов с тем же значением ничего не делает: состояние
 * опрашивается каждые несколько секунд, а каждое `show` заново
 * активирует окно и отбирает фокус у игры.
 */
let overlayShown = false;

async function syncOverlay(visible: boolean): Promise<void> {
  if (visible === overlayShown) return;
  overlayShown = visible;
  try {
    await invoke("show_overlay", { visible });
  } catch (e) {
    // Не вышло — в следующий раз попробуем снова.
    overlayShown = !visible;
    console.error("не удалось показать оверлей", e);
  }
}

let modalSequence = 0;

function openAccessibleModal(
  backdrop: HTMLDivElement,
  modal: HTMLDivElement,
  title: HTMLElement,
  body: HTMLElement,
  initialFocus: HTMLElement,
  onEscape: () => void,
): () => void {
  const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const appRoot = document.getElementById("app");
  const id = ++modalSequence;
  title.id = `modal-title-${id}`;
  body.id = `modal-description-${id}`;
  modal.setAttribute("aria-labelledby", title.id);
  modal.setAttribute("aria-describedby", body.id);
  modal.tabIndex = -1;
  appRoot?.setAttribute("inert", "");
  appRoot?.setAttribute("aria-hidden", "true");

  const focusable = () =>
    Array.from(
      modal.querySelectorAll<HTMLElement>(
        'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    ).filter((element) => element.getClientRects().length > 0);
  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key === "Escape") {
      event.preventDefault();
      onEscape();
      return;
    }
    if (event.key !== "Tab") return;
    const items = focusable();
    if (items.length === 0) {
      event.preventDefault();
      modal.focus();
      return;
    }
    const first = items[0]!;
    const last = items[items.length - 1]!;
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  };
  backdrop.addEventListener("keydown", onKeyDown);
  document.body.append(backdrop);
  initialFocus.focus();

  return () => {
    backdrop.removeEventListener("keydown", onKeyDown);
    backdrop.remove();
    appRoot?.removeAttribute("inert");
    appRoot?.removeAttribute("aria-hidden");
    if (previous?.isConnected) previous.focus();
  };
}

/** Открыт ли вопрос о DLL-режиме: второй раз его не показываем. */
let hookDialogOpen = false;

/**
 * Спрашивает разрешение на DLL-режим в игре с античитом.
 *
 * `true` — можно загружать DLL, `false` — только обычный захват,
 * `null` — пользователь передумал. Вопрос задаётся каждый раз: это не
 * галочка «больше не спрашивать», а предупреждение о риске блокировки.
 */
function askHookConsent(): Promise<boolean | null> {
  const state = view.state;
  const anticheat = state?.anticheat ?? null;
  const mode = state?.config.capture.hook ?? "off";
  if (!state?.hook_ready) return Promise.resolve(false);
  if (!anticheat || mode === "off") return Promise.resolve(true);
  if (hookDialogOpen) return Promise.resolve(null);

  return new Promise((resolve) => {
    hookDialogOpen = true;
    const backdrop = document.createElement("div");
    backdrop.className = "modal-backdrop";

    const modal = document.createElement("div");
    modal.className = "modal";
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");

    const icon = document.createElement("span");
    icon.className = "modal-icon";
    icon.textContent = "!";

    const title = document.createElement("h3");
    title.textContent = t("hook.confirm.title");

    const body = document.createElement("p");
    body.className = "modal-body";
    body.textContent = t("hook.confirm.body").replace("{name}", anticheat);

    const danger = document.createElement("p");
    danger.className = "dll-danger-note";
    danger.textContent = t("record.hook.modalDanger");

    const hint = document.createElement("p");
    hint.className = "modal-hint";
    hint.textContent = `${t("hook.confirm.hint")} ${t("hook.confirm.blackScreen")}`;

    const actions = document.createElement("div");
    actions.className = "modal-actions";

    let cleanup = () => {};
    const finish = (value: boolean | null) => {
      cleanup();
      hookDialogOpen = false;
      resolve(value);
    };

    const cancel = document.createElement("button");
    cancel.textContent = t("hook.confirm.cancel");
    cancel.onclick = () => finish(null);

    const without = document.createElement("button");
    without.textContent = t("hook.confirm.wgc");
    without.onclick = () => finish(false);

    const dll = document.createElement("button");
    dll.className = "danger";
    dll.textContent = t("hook.confirm.dll");
    dll.onclick = () => finish(true);

    backdrop.onclick = (event) => {
      if (event.target === backdrop) finish(null);
    };
    actions.append(cancel, without, dll);
    modal.append(icon, title, body, danger, hint, actions);
    backdrop.append(modal);
    cleanup = openAccessibleModal(backdrop, modal, title, body, cancel, () => finish(null));
  });
}

/** Спрашивает подтверждение на включение внутриигрового оверлея. */
function confirmHookHud(): Promise<boolean> {
  if (hookDialogOpen) return Promise.resolve(false);
  return new Promise((resolve) => {
    hookDialogOpen = true;
    const backdrop = document.createElement("div");
    backdrop.className = "modal-backdrop";
    const modal = document.createElement("div");
    modal.className = "modal";
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");

    const icon = document.createElement("span");
    icon.className = "modal-icon";
    icon.textContent = "!";
    const title = document.createElement("h3");
    title.textContent = t("overlay.hook.confirm.title");
    const body = document.createElement("p");
    body.className = "modal-body";
    body.textContent = t("overlay.hook.confirm.body");
    const danger = document.createElement("p");
    danger.className = "dll-danger-note";
    danger.textContent = t("overlay.hook.modalDanger");
    const hint = document.createElement("p");
    hint.className = "modal-hint";
    hint.textContent = t("overlay.hook.confirm.hint");
    const actions = document.createElement("div");
    actions.className = "modal-actions";

    let cleanup = () => {};
    const finish = (value: boolean) => {
      cleanup();
      hookDialogOpen = false;
      resolve(value);
    };

    const cancel = document.createElement("button");
    cancel.textContent = t("overlay.hook.confirm.cancel");
    cancel.onclick = () => finish(false);
    const enable = document.createElement("button");
    enable.className = "danger";
    enable.textContent = t("overlay.hook.confirm.enable");
    enable.onclick = () => finish(true);

    backdrop.onclick = (event) => {
      if (event.target === backdrop) finish(false);
    };
    actions.append(cancel, enable);
    modal.append(icon, title, body, danger, hint, actions);
    backdrop.append(modal);
    cleanup = openAccessibleModal(backdrop, modal, title, body, cancel, () => finish(false));
  });
}

/** Начинает запись из окна Kvant с вопросом о DLL-режиме. */
async function startRecordingFromUi(): Promise<boolean> {
  const state = view.state;
  const mode = state?.config.capture.hook ?? "off";
  // Разрешение спрашивается только для игры с античитом. В обычной игре
  // агент сам решает, нужен ли DLL, и подтверждение ему не требуется.
  if (state?.hook_ready && mode !== "off" && state.anticheat) {
    const consent = await askHookConsent();
    if (consent === null) return false;
    await api.setRecording(true, consent);
  } else {
    await api.setRecording(true, false);
  }
  return true;
}

/** Включает моменты из окна Kvant с вопросом о DLL-режиме. */
async function startReplayFromUi(): Promise<boolean> {
  const state = view.state;
  const mode = state?.config.capture.hook ?? "off";
  if (state?.hook_ready && mode !== "off" && state.anticheat) {
    const consent = await askHookConsent();
    if (consent === null) return false;
    await api.setReplay(true, consent);
  } else {
    await api.setReplay(true, false);
  }
  return true;
}

/** Время записи для оверлея. */
let recordingTimer = "00:00:00";

/** Попадает ли панель в запись: применяется, только когда значение меняется. */
let overlayCaptureExcluded = true;

/** История кадров для графика. */
const fpsHistory: number[] = [];

/** Последние интервалы кадров (мс) для графика frametime. */
let frameTimes: number[] = [];

/**
 * Оживает кнопки оверлея.
 *
 * Оверлей — отдельное окно со своей логикой: оно не знает про вкладки
 * и работает только с записью, фильтрами и профилями.
 */
function bindOverlay(): void {
  contentEl.querySelectorAll<HTMLButtonElement>("[data-ov]").forEach((button) => {
    button.onclick = async () => {
      const action = button.dataset.ov;
      try {
        if (action === "recording") {
          if (view.state?.recording) {
            await api.setRecording(false);
          } else if (!(await startRecordingFromUi())) {
            return;
          }
        } else if (action === "pause") {
          await api.setRecordingPaused(!(view.state?.recording_paused ?? false));
        } else if (action === "moment") {
          // Кольца моментов нет — включаем его. Сохранять сразу нечего:
          // буфер ещё пуст, поэтому говорим, что теперь работает.
          if (!view.state?.replay_enabled) {
            if (!(await startReplayFromUi())) return;
            toast(t("overlay.moment.enabled"));
          } else {
            await api.saveMoment();
            toast(t("record.moment.saved"));
          }
        } else if (action === "folder") {
          await api.openCaptures();
        }
        await refresh();
      } catch (e) {
        reportError(e);
        render();
      }
    };
  });

  // Фильтры применяются сразу: игра уже идёт, перезапускать её нельзя.
  contentEl.querySelectorAll<HTMLButtonElement>("[data-filter]").forEach((button) => {
    button.onclick = async () => {
      const filter = button.dataset.filter ?? "none";
      try {
        await api.patch({ color: { filter, enabled: filter !== "none" } });
        await refresh();
      } catch (e) {
        reportError(e);
        render();
      }
    };
  });

  drawGraph();
  drawFrameGraph();
}

/**
 * Рисует график кадров.
 *
 * График показывает последние секунды: по нему видно, что кадры проседают
 * именно сейчас, а не «когда-то было».
 */
function drawGraph(): void {
  const canvas = document.querySelector<HTMLCanvasElement>("#ov-graph");
  if (!canvas) return;

  const context = canvas.getContext("2d");
  if (!context) return;

  const width = canvas.width;
  const height = canvas.height;
  context.clearRect(0, 0, width, height);

  const max = Math.max(60, ...fpsHistory);
  const step = width / Math.max(1, 60);

  // Линия сетки: подписи делят диапазон на четыре части.
  context.strokeStyle = "rgba(255,255,255,0.08)";
  context.lineWidth = 1;
  for (let i = 1; i < 4; i++) {
    const y = (height / 4) * i;
    context.beginPath();
    context.moveTo(0, y);
    context.lineTo(width, y);
    context.stroke();
  }

  if (fpsHistory.length < 2) return;

  context.strokeStyle = "#76b900";
  context.lineWidth = 2;
  context.beginPath();
  fpsHistory.forEach((fps, index) => {
    const x = width - (fpsHistory.length - index) * step;
    const y = height - (fps / max) * (height - 4) - 2;
    if (index === 0) context.moveTo(x, y);
    else context.lineTo(x, y);
  });
  context.stroke();
}

/**
 * Рисует график интервалов кадров (frametime).
 *
 * В отличие от графика FPS, здесь видны именно просадки: длинный кадр —
 * высокий пик. Пунктир отмечает 16.7 мс (60 FPS): всё, что выше, — ниже
 * шестидесяти кадров.
 */
function drawFrameGraph(): void {
  const canvas = document.querySelector<HTMLCanvasElement>("#ov-frame-graph");
  if (!canvas) return;
  const context = canvas.getContext("2d");
  if (!context) return;

  const width = canvas.width;
  const height = canvas.height;
  context.clearRect(0, 0, width, height);

  const data = frameTimes.slice(-60);
  const max = Math.max(33.3, ...data);
  const step = width / Math.max(1, 60);

  context.strokeStyle = "rgba(255,255,255,0.08)";
  context.lineWidth = 1;
  for (let i = 1; i < 4; i++) {
    const y = (height / 4) * i;
    context.beginPath();
    context.moveTo(0, y);
    context.lineTo(width, y);
    context.stroke();
  }

  // Отметка 60 FPS: 16.7 мс.
  const refY = height - (16.7 / max) * (height - 4) - 2;
  context.strokeStyle = "rgba(255,255,255,0.25)";
  context.setLineDash([4, 4]);
  context.beginPath();
  context.moveTo(0, refY);
  context.lineTo(width, refY);
  context.stroke();
  context.setLineDash([]);

  if (data.length < 2) return;

  context.strokeStyle = "#e0a63c";
  context.lineWidth = 2;
  context.beginPath();
  data.forEach((ms, index) => {
    const x = width - (data.length - index) * step;
    const y = height - (Math.min(ms, max) / max) * (height - 4) - 2;
    if (index === 0) context.moveTo(x, y);
    else context.lineTo(x, y);
  });
  context.stroke();
}

/**
 * Поле частоты кадров: ползунок с остановками и ручной ввод.
 *
 * Ползунок удобен тем, кто выбирает из привычных значений, а поле ввода —
 * тем, кому нужна точная цифра. Значения связаны: правка в любом месте
 * отражается в обоих.
 */
function fpsField(
  field: string,
  value: number,
  min: number,
  max: number,
  stops: number[],
): string {
  const marks = stops
    .map(
      (stop) =>
        `<span class="slider-stop" style="left:${Math.round(
          ((stop - min) / (max - min)) * 100,
        )}%">${stop}</span>`,
    )
    .join("");

  return `
    <div class="slider-row">
      <input type="range" class="slider" data-slider="${field}"
             min="${min}" max="${max}" step="1" value="${value}"/>
      ${marks}
    </div>
    <input type="number" class="slider-value" min="${min}" max="${max}" step="1"
           data-field="${field}" value="${value}"/>`;
}

/**
 * Кнопка пресета записи: разрешение, частота и битрейт одной настройкой.
 *
 * Активный пресет выделяется как основная кнопка: иначе непонятно, какие
 * настройки сейчас действуют.
 */
function capturePresetButton(
  title: string,
  active: boolean,
  width: number,
  height: number,
  fps: number,
  bitrate: number,
): string {
  return `<button class="${active ? "primary" : ""}" data-action="capture-preset" data-width="${width}" data-height="${height}" data-fps="${fps}" data-bitrate="${bitrate}">${escapeHtml(title)}</button>`;
}

/** Кнопка режима моментов: выбранный режим выделяется как основной. */
function replayModeButton(title: string, mode: string, active: boolean): string {
  return `<button class="${active ? "primary" : ""}" data-action="replay-mode" data-mode="${mode}">${escapeHtml(title)}</button>`;
}

/** Список игр с галочками «включать моменты». */
function replayGamesList(known: string[] | null, excluded: string[]): string {
  if (known === null || view.replayGamesLoading) {
    return `<p class="muted empty">${escapeHtml(t("replay.games.loading"))}</p>`;
  }

  const names: string[] = [];
  const seen = new Set<string>();
  for (const name of [...known, ...excluded]) {
    const trimmed = name.trim();
    const key = trimmed.toLowerCase();
    if (!trimmed || seen.has(key)) continue;
    seen.add(key);
    names.push(trimmed);
  }
  names.sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));

  if (!names.length) {
    return `<p class="muted empty">${escapeHtml(t("replay.games.empty"))}</p>`;
  }

  // Сравнение то же, что у агента: исключение — часть названия. Тогда
  // «Doom» выключает и «Doom Eternal».
  const isOff = (title: string) => {
    const lower = title.toLowerCase();
    return excluded.some((name) => {
      const part = name.trim().toLowerCase();
      return part !== "" && lower.includes(part);
    });
  };

  return names
    .map(
      (title) => `<label class="check">
        <input type="checkbox" data-replay-game="${escapeHtml(title)}" ${
          isOff(title) ? "" : "checked"
        }/>
        <span><strong>${escapeHtml(title)}</strong></span>
      </label>`,
    )
    .join("");
}

/** Частота кадров при записи. */
function captureView(): string {
  const state = view.state;
  const capture = state?.config.capture;
  if (!capture) return "";

  const audioDevices = view.audioDevices;
  const deviceOptions = (
    devices: { id: string; name: string }[] | undefined,
    selected: string,
  ) =>
    `<option value="">${escapeHtml(t("record.audio.defaultDevice"))}</option>` +
    (devices ?? [])
      .map(
        (d) =>
          `<option value="${escapeHtml(d.id)}" ${
            selected === d.id ? "selected" : ""
          }>${escapeHtml(d.name)}</option>`,
      )
      .join("");

  const advice = state?.advice ?? null;
  const recording = state?.recording ?? false;
  const paused = state?.recording_paused ?? false;
  const replayLive = state?.replay_enabled ?? false;
  const replay = state?.config.replay;
  const replayMode = replay?.mode ?? "manual";
  const excludedGames = replay?.excluded_games ?? [];
  const replayBadge = replayLive
    ? t("replay.badge.on")
    : replayMode === "games"
      ? t("replay.badge.games")
      : replayMode === "always"
        ? t("replay.badge.always")
        : t("replay.badge.off");
  const momentHint = replayLive
    ? ""
    : replayMode === "games"
      ? t("record.moment.waitGame")
      : replayMode === "always"
        ? t("record.moment.waitRecording")
        : t("record.moment.disabled");
  const recordStatus = recording
    ? paused
      ? t("record.status.paused")
      : t("record.status.recording")
    : t("record.status.idle");

  const adviceBlock = advice
    ? `<div class="advice">
         <span class="muted">${escapeHtml(t("record.advice"))}: <strong>${advice.bitrate_kbps}</strong> ${escapeHtml(
           t("record.advice.unit"),
         )} · <strong>${advice.fps}</strong> ${escapeHtml(t("record.advice.fps"))}</span>
         <em class="muted">${escapeHtml(advice.reason)}</em>
         <button class="link" data-action="apply-advice">${escapeHtml(t("record.advice.apply"))}</button>
       </div>`
    : "";

  const hook = capture.hook ?? "off";
  const hookReady = state?.hook_ready ?? false;
  const hookBlock = `<section class="card">
      <div class="row-between">
        <div class="row" style="align-items:center; gap:8px;">
          <h2>${escapeHtml(t("record.hook.title"))}</h2>
          <span class="dll-danger">${escapeHtml(t("dll.danger"))}</span>
        </div>
        <span class="badge ${hookReady && hook !== "off" ? "safe" : "none"}">${escapeHtml(
          hookReady ? t("record.hook.ready") : t("record.hook.missing"),
        )}</span>
      </div>
      <p class="muted">${escapeHtml(t("record.hook.hint"))}</p>
      <div class="dll-danger-note">${escapeHtml(t("record.hook.dangerNote"))}</div>
      <div class="overlay-warning">
        <span class="overlay-warning-icon">!</span>
        <span>${escapeHtml(t("record.hook.warning"))}</span>
      </div>
      <label class="field">
        <span>${escapeHtml(t("record.hook.mode"))}</span>
        <select data-field="capture.hook">
          <option value="off" ${hook === "off" ? "selected" : ""}>${escapeHtml(t("record.hook.mode.off"))}</option>
          <option value="auto" ${hook === "auto" ? "selected" : ""}>${escapeHtml(t("record.hook.mode.auto"))}</option>
          <option value="always" ${hook === "always" ? "selected" : ""}>${escapeHtml(t("record.hook.mode.always"))}</option>
        </select>
        <em class="muted">${escapeHtml(t(`record.hook.mode.${hook}.hint`))}</em>
      </label>
      <label class="field">
        <span>${escapeHtml(t("record.hook.target"))}</span>
        <input type="text" data-field="capture.hook_target" maxlength="500" value="${escapeHtml(
          capture.hook_target ?? "",
        )}" placeholder="Counter-Strike 2; Risk of Rain 2.exe"/>
        <em class="muted">${escapeHtml(t("record.hook.target.hint"))}</em>
      </label>
    </section>`;

  const replayBlock = replay
    ? `<section class="card">
        <div class="row-between">
          <h2>${escapeHtml(t("replay.title"))}</h2>
          <span class="badge ${replayLive ? "safe" : "none"}">${escapeHtml(replayBadge)}</span>
        </div>
        <p class="muted">${escapeHtml(t("replay.hint"))}</p>

        <label class="field">
          <span>${escapeHtml(t("replay.mode"))}</span>
          <div class="row">
            ${replayModeButton(t("replay.mode.manual"), "manual", replayMode === "manual")}
            ${replayModeButton(t("replay.mode.games"), "games", replayMode === "games")}
            ${replayModeButton(t("replay.mode.always"), "always", replayMode === "always")}
          </div>
          <em class="muted">${escapeHtml(t(`replay.mode.${replayMode}.hint`))}</em>
        </label>

        ${
          replayMode === "games"
            ? `<div class="replay-games-field">
                <span>${escapeHtml(t("replay.games.title"))}</span>
                <em class="muted">${escapeHtml(t("replay.games.hint"))}</em>
                <div class="games-list replay-games">${replayGamesList(
                  view.replayGames,
                  excludedGames,
                )}</div>
                <div class="row">
                  <button class="link" data-action="replay-games-refresh">${escapeHtml(
                    t("replay.games.refresh"),
                  )}</button>
                  ${
                    excludedGames.length
                      ? `<button class="link" data-action="replay-games-all">${escapeHtml(
                          t("replay.games.all"),
                        )}</button>`
                      : ""
                  }
                </div>
              </div>`
            : ""
        }

        ${
          replayMode === "manual"
            ? `<div class="row">
                <button class="${replayLive ? "" : "primary"}" data-action="toggle-replay">${escapeHtml(
                  replayLive ? t("replay.stop") : t("replay.start"),
                )}</button>
              </div>`
            : ""
        }

        <div class="field-grid">
          <label class="field">
            <span>${escapeHtml(t("replay.buffer"))}, ${escapeHtml(t("common.seconds"))}</span>
            <input type="number" min="10" max="1800" step="10" data-field="replay.buffer_seconds" value="${
              replay.buffer_seconds
            }"/>
            <em class="muted">${escapeHtml(t("replay.buffer.hint"))}</em>
          </label>

          <label class="field">
            <span>${escapeHtml(t("replay.save"))}, ${escapeHtml(t("common.seconds"))}</span>
            <input type="number" min="1" max="1800" step="1" data-field="replay.save_last_seconds" value="${
              replay.save_last_seconds
            }"/>
            <em class="muted">${escapeHtml(t("replay.save.hint"))}</em>
          </label>

          <label class="field">
            <span>${escapeHtml(t("replay.overlayClip"))}, ${escapeHtml(t("common.seconds"))}</span>
            <input type="number" min="1" max="1800" step="1" data-field="replay.overlay_clip_seconds" value="${
              replay.overlay_clip_seconds
            }"/>
            <em class="muted">${escapeHtml(t("replay.overlayClip.hint"))}</em>
          </label>

          <label class="field">
            <span>${escapeHtml(t("replay.fps"))}</span>
            ${fpsField("replay.fps", replay.fps, 5, 240, [60, 120, 240])}
            <em class="muted">${escapeHtml(t("replay.fps.hint"))}</em>
          </label>

          <label class="field">
            <span>${escapeHtml(t("replay.bitrate"))}</span>
            <input type="number" min="1000" max="200000" step="1000" data-field="replay.bitrate_kbps" value="${
              replay.bitrate_kbps
            }"/>
          </label>
        </div>

        <label class="check">
          <input type="checkbox" data-field="replay.memory_only" ${
            replay.memory_only ? "checked" : ""
          }/>
          <span>
            <strong>${escapeHtml(t("replay.memoryOnly"))}</strong>
            <em class="muted">${escapeHtml(t("replay.memoryOnly.hint"))}</em>
          </span>
        </label>

        <label class="field">
          <span>${escapeHtml(t("replay.maxMemory"))}</span>
          <input type="number" min="0" max="16384" step="64" data-field="replay.max_memory_mb" value="${
            replay.max_memory_mb
          }"/>
          <em class="muted">${escapeHtml(t("replay.maxMemory.hint"))}</em>
        </label>
      </section>`
    : "";

  return `
    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("record.title"))}</h2>
        <span class="badge ${recording ? (paused ? "caution" : "safe") : "none"}">${escapeHtml(
          recordStatus,
        )}</span>
      </div>
      <p class="muted">${escapeHtml(t("record.hint"))}</p>

      <div class="row">
        <button class="primary" data-action="toggle-recording">${escapeHtml(
          recording ? t("record.stop") : t("record.start"),
        )}</button>
        ${
          recording
            ? `<button data-action="toggle-pause">${escapeHtml(
                paused ? t("record.resume") : t("record.pause"),
              )}</button>`
            : ""
        }
        <button data-action="save-moment" ${
          replayLive ? "" : `disabled title="${escapeHtml(momentHint)}"`
        }>${escapeHtml(t("record.moment.save"))}</button>
        <button data-action="save-highlight" ${
          replayLive ? "" : `disabled title="${escapeHtml(momentHint)}"`
        }>${escapeHtml(t("record.highlight.save"))}</button>
        <button data-action="screenshot">${escapeHtml(t("record.screenshot"))}</button>
      </div>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("record.highlight.title"))}</h2>
      <p class="muted">${escapeHtml(t("record.highlight.hint"))}</p>
      <div class="row">
        <label class="field">
          <span>${escapeHtml(t("record.highlight.duration"))}</span>
          <select id="highlight-seconds">
            ${[15, 30, 60, 120]
              .map(
                (seconds) =>
                  `<option value="${seconds}" ${
                    seconds === replay.overlay_clip_seconds ? "selected" : ""
                  }>${seconds} ${escapeHtml(t("common.seconds"))}</option>`,
              )
              .join("")}
          </select>
        </label>
        <button class="primary" data-action="save-highlight" ${
          replayLive ? "" : "disabled"
        }>${escapeHtml(t("record.highlight.save"))}</button>
      </div>
    </section>

    ${replayBlock}

    <section class="card">
      <h2>${escapeHtml(t("record.video.title"))}</h2>
      <p class="muted">${escapeHtml(t("record.video.hint"))}</p>

      <label class="field">
        <span>${escapeHtml(t("record.source"))}</span>
        <select data-field="capture.source">
          ${captureSourceOption(capture.source, "monitor")}
          ${captureSourceOption(capture.source, "window")}
          ${captureSourceOption(capture.source, "desktop")}
        </select>
        <em class="muted">${escapeHtml(t("record.source." + capture.source + ".hint"))}</em>
      </label>

      ${
        capture.source === "monitor"
          ? `<label class="field">
              <span>${escapeHtml(t("record.monitor"))}</span>
              <select data-field="capture.monitor_index">
                ${state.monitors
                  .map(
                    (monitor) => `<option value="${monitor.index}" ${
                      capture.monitor_index === monitor.index ? "selected" : ""
                    }>${escapeHtml(monitor.name)} · ${monitor.width}×${monitor.height}${
                      monitor.primary ? ` · ${escapeHtml(t("overlay.monitor.primary"))}` : ""
                    }</option>`,
                  )
                  .join("")}
              </select>
            </label>`
          : ""
      }

      ${
        capture.source === "window"
          ? `<label class="field">
              <span>${escapeHtml(t("record.windowTarget"))}</span>
              <input type="text" data-field="capture.window_target" value="${escapeHtml(
                capture.window_target,
              )}" placeholder="Counter-Strike 2"/>
              <em class="muted">${escapeHtml(t("record.windowTarget.hint"))}</em>
            </label>`
          : ""
      }

      <label class="field">
        <span>${escapeHtml(t("record.presets"))}</span>
        <div class="row">
          ${capturePresetButton(
            t("record.presets.native"),
            capture.target_width === 0 || capture.target_height === 0,
            0,
            0,
            0,
            0,
          )}
          ${capturePresetButton(
            "1080p60",
            capture.target_width === 1920 && capture.target_height === 1080 && capture.fps === 60,
            1920,
            1080,
            60,
            20_000,
          )}
          ${capturePresetButton(
            "1440p60",
            capture.target_width === 2560 && capture.target_height === 1440 && capture.fps === 60,
            2560,
            1440,
            60,
            32_000,
          )}
          ${capturePresetButton(
            "4K60",
            capture.target_width === 3840 && capture.target_height === 2160 && capture.fps === 60,
            3840,
            2160,
            60,
            60_000,
          )}
        </div>
        <em class="muted">${escapeHtml(t("record.presets.hint"))}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.bitrateMode"))}</span>
        <select data-field="capture.bitrate_mode">
          <option value="quality" ${capture.bitrate_mode === "quality" ? "selected" : ""}>${escapeHtml(
            t("record.bitrateMode.quality"),
          )}</option>
          <option value="size" ${capture.bitrate_mode === "size" ? "selected" : ""}>${escapeHtml(
            t("record.bitrateMode.size"),
          )}</option>
        </select>
        <em class="muted">${escapeHtml(t("record.bitrateMode." + capture.bitrate_mode + ".hint"))}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.bitrate"))}</span>
        <input type="number" min="1000" max="200000" step="1000" data-field="capture.bitrate_kbps" value="${
          capture.bitrate_kbps
        }"/>
        <em class="muted">${escapeHtml(t("record.bitrate.hint"))}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.codec"))}</span>
        <select data-field="capture.codec">
          <option value="h264" ${capture.codec === "h264" ? "selected" : ""}>${escapeHtml(
            t("record.codec.h264"),
          )}</option>
          <option value="hevc" ${capture.codec === "hevc" ? "selected" : ""}>${escapeHtml(
            t("record.codec.hevc"),
          )}</option>
          <option value="av1" ${capture.codec === "av1" ? "selected" : ""}>${escapeHtml(
            t("record.codec.av1"),
          )}</option>
        </select>
        <em class="muted">${escapeHtml(t("record.codec.hint"))}</em>
      </label>
      <label class="check">
        <input type="checkbox" data-field="capture.ten_bit" ${
          capture.ten_bit ? "checked" : ""
        } ${capture.codec === "h264" ? "disabled" : ""}/>
        <span>
          <strong>${escapeHtml(t("record.tenBit"))}</strong>
          <em class="muted">${escapeHtml(t("record.tenBit.hint"))}</em>
        </span>
      </label>
      ${adviceBlock}

      <label class="field">
        <span>${escapeHtml(t("record.fps"))}</span>
        ${fpsField("capture.fps", capture.fps, 5, 240, [60, 120, 240])}
        <em class="muted">${escapeHtml(t("record.fps.hint"))}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.stretchWindow"))}</span>
        <select data-field="capture.stretch_window">
          <option value="off" ${capture.stretch_window === "off" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.off"),
          )}</option>
          <option value="wide" ${capture.stretch_window === "wide" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.wide"),
          )}</option>
          <option value="bars" ${capture.stretch_window === "bars" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.bars"),
          )}</option>
        </select>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.stretchScreen"))}</span>
        <select data-field="capture.stretch_screen">
          <option value="off" ${capture.stretch_screen === "off" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.off"),
          )}</option>
          <option value="wide" ${capture.stretch_screen === "wide" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.wide"),
          )}</option>
          <option value="bars" ${capture.stretch_screen === "bars" ? "selected" : ""}>${escapeHtml(
            t("record.stretch.bars"),
          )}</option>
        </select>
        <em class="muted">${escapeHtml(t("record.stretch.hint"))}</em>
      </label>

      <label class="check">
        <input type="checkbox" data-field="capture.full_color" ${capture.full_color ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("record.fullColor"))}</strong>
          <em class="muted">${escapeHtml(t("record.fullColor.hint"))}</em>
        </span>
      </label>

      <label class="check">
        <input type="checkbox" data-field="capture.cursor" ${capture.cursor ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("record.cursor"))}</strong>
          <em class="muted">${escapeHtml(t("record.cursor.hint"))}</em>
        </span>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.keyframe"))}</span>
        <input type="number" min="1" max="30" data-field="capture.keyframe_seconds" value="${
          capture.keyframe_seconds
        }"/>
        <em class="muted">${escapeHtml(t("record.keyframe.hint"))}</em>
      </label>
    </section>

    ${hookBlock}

    <section class="card">
      <h2>${escapeHtml(t("record.preview.title"))}</h2>
      <p class="muted">${escapeHtml(t("record.preview.hint"))}</p>
      <div class="recording-preview">
        ${
          view.recordingPreview
            ? `<img src="${escapeHtml(view.recordingPreview)}" alt="${escapeHtml(
                t("record.preview.title"),
              )}"/>`
            : `<p class="empty">${escapeHtml(t("record.preview.empty"))}</p>`
        }
      </div>
      <button data-action="refresh-preview" ${view.previewBusy ? "disabled" : ""}>${escapeHtml(
        view.previewBusy ? t("record.preview.loading") : t("record.preview.refresh"),
      )}</button>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("record.audio.title"))}</h2>
      <p class="muted">${escapeHtml(t("record.audio.hint"))}</p>
      <div class="audio-meters">
        ${(["system", "microphone"] as const)
          .map(
            (source) => `<div class="audio-meter" id="audio-meter-${source}">
              <div class="meter-head">
                <span>${escapeHtml(
                  source === "system" ? t("record.audio.system") : t("record.audio.mic"),
                )}</span>
                <span class="meter-value">0%</span>
              </div>
              <div class="meter-track"><div class="meter-fill"></div></div>
            </div>`,
          )
          .join("")}
      </div>

      <label class="check">
        <input type="checkbox" data-field="capture.record_audio" ${
          capture.record_audio ? "checked" : ""
        }/>
        <span>
          <strong>${escapeHtml(t("record.audio.system"))}</strong>
          <em class="muted">${escapeHtml(t("record.audio.system.hint"))}</em>
        </span>
      </label>
      <label class="field">
        <span>${escapeHtml(t("record.audio.systemDevice"))}</span>
        <select data-field="capture.audio_system_device">${deviceOptions(
          audioDevices?.system,
          capture.audio_system_device,
        )}</select>
      </label>

      <label class="check">
        <input type="checkbox" data-field="capture.record_microphone" ${
          capture.record_microphone ? "checked" : ""
        }/>
        <span>
          <strong>${escapeHtml(t("record.audio.mic"))}</strong>
          <em class="muted">${escapeHtml(t("record.audio.mic.hint"))}</em>
        </span>
      </label>
      <label class="field">
        <span>${escapeHtml(t("record.audio.micDevice"))}</span>
        <select data-field="capture.audio_microphone_device">${deviceOptions(
          audioDevices?.microphone,
          capture.audio_microphone_device,
        )}</select>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.audio.gain"))}</span>
        <input type="number" min="0" max="4" step="0.1" data-field="capture.mic_gain" value="${
          capture.mic_gain
        }"/>
        <em class="muted">${escapeHtml(t("record.audio.gain.hint"))}</em>
      </label>

      <label class="check">
        <input type="checkbox" data-field="capture.push_to_talk" ${
          capture.push_to_talk ? "checked" : ""
        }/>
        <span>
          <strong>${escapeHtml(t("record.audio.ptt"))}</strong>
          <em class="muted">${escapeHtml(t("record.audio.ptt.hint"))}</em>
        </span>
      </label>
      <label class="field">
        <span>${escapeHtml(t("record.audio.pttKey"))}</span>
        <input type="text" data-field="capture.ptt_key" value="${escapeHtml(
          capture.ptt_key.binding,
        )}" placeholder="V"/>
        <em class="muted">${escapeHtml(t("record.audio.pttKey.hint"))}</em>
      </label>
      <div class="row">
        <button data-action="${view.pttTesting ? "stop-ptt-test" : "start-ptt-test"}">${escapeHtml(
          view.pttTesting ? t("record.ptt.stop") : t("record.ptt.start"),
        )}</button>
        <span id="ptt-test-status" class="ptt-test-status" data-state="off">${escapeHtml(
          view.pttTesting ? t("record.ptt.waiting") : t("record.ptt.idle"),
        )}</span>
      </div>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("record.folder.title"))}</h2>
      <p class="muted">${escapeHtml(t("record.folder.hint"))}</p>

      <label class="field">
        <span>${escapeHtml(t("record.folder.label"))}</span>
        <input type="text" data-field="capture.folder" value="${escapeHtml(capture.folder)}"/>
        <em class="muted">${escapeHtml(t("record.folder.current"))}: ${escapeHtml(
          state?.captures_dir ?? "",
        )}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.folder.limit"))}</span>
        <input type="number" min="0" max="1048576" step="128" data-field="capture.max_folder_size_mb" value="${
          capture.max_folder_size_mb
        }"/>
        <em class="muted">${escapeHtml(t("record.folder.limit.hint"))}</em>
      </label>

      <label class="field">
        <span>${escapeHtml(t("record.nameTemplate"))}</span>
        <input type="text" data-field="capture.name_template" value="${escapeHtml(
          capture.name_template,
        )}" placeholder="Kvant {date} {time}"/>
        <em class="muted">${escapeHtml(t("record.nameTemplate.hint"))}</em>
      </label>

      <div class="row">
        <button data-action="open-folder">${escapeHtml(t("record.folder.open"))}</button>
        <button class="link" data-action="reset-folder">${escapeHtml(t("record.folder.reset"))}</button>
      </div>
    </section>`;
}

/** Дата файла для человека; время приходит секундами от начала эпохи. */
function captureDate(seconds: number): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  return Number.isNaN(date.getTime()) ? "—" : date.toLocaleString();
}

/** Галерея: снимки и записи из папки записей. */
function galleryView(): string {
  const captures = view.captures;
  const dir = view.state?.captures_dir ?? "";

  const body =
    captures === null || view.capturesLoading
      ? `<p class="muted">${escapeHtml(t("gallery.loading"))}</p>`
      : captures.length === 0
        ? `<p class="empty">${escapeHtml(t("gallery.empty"))}</p>`
        : `<div class="gallery-list">${captures.map(galleryRow).join("")}</div>`;

  return `
    <section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("gallery.title"))}</h2>
        ${
          captures === null
            ? ""
            : `<span class="badge none">${escapeHtml(String(captures.length))}</span>`
        }
      </div>
      <p class="muted">${escapeHtml(t("gallery.hint"))}</p>

      <div class="row">
        <button data-action="gallery-refresh" ${
          view.capturesLoading ? "disabled" : ""
        }>${escapeHtml(t("gallery.refresh"))}</button>
        <button class="link" data-action="open-folder">${escapeHtml(
          t("record.folder.open"),
        )}</button>
      </div>

      ${body}

      ${
        dir
          ? `<p class="muted small">${escapeHtml(t("record.folder.current"))}: ${escapeHtml(
              dir,
            )}</p>`
          : ""
      }
    </section>`;
}

/** Одна строка галереи: имя, тип, размер, дата и действия. */
function galleryRow(entry: CaptureEntry): string {
  const kind = entry.kind === "video" ? t("gallery.kind.video") : t("gallery.kind.image");
  const name = escapeHtml(entry.name);
  return `<div class="gallery-row">
      <span class="gallery-kind ${entry.kind}">${escapeHtml(kind)}</span>
      <div class="gallery-info">
        <strong title="${name}">${name}</strong>
        <span class="muted">${escapeHtml(humanBytes(entry.size))} · ${escapeHtml(
          captureDate(entry.modified),
        )}</span>
      </div>
      <div class="gallery-actions">
        <button data-action="open-capture" data-name="${name}">${escapeHtml(
          t("gallery.open"),
        )}</button>
        <button data-action="rename-capture" data-name="${name}">${escapeHtml(
          t("gallery.rename"),
        )}</button>
        <button data-action="share-capture" data-name="${name}">${escapeHtml(
          t("gallery.share"),
        )}</button>
        ${
          entry.kind === "video"
            ? `<button data-action="trim-capture" data-name="${name}">${escapeHtml(
                t("gallery.trim"),
              )}</button>`
            : ""
        }
        <button class="danger" data-action="delete-capture" data-name="${name}">${escapeHtml(
          t("gallery.delete"),
        )}</button>
      </div>
    </div>`;
}

function overlayView(): string {
  const overlay = view.state?.config.overlay;
  if (!overlay) return "";
  const overlayVisible = view.state?.overlay_visible ?? false;

  const check = (field: string, label: string, checked: boolean) => `
      <label class="check">
        <input type="checkbox" data-field="${field}" ${checked ? "checked" : ""}/>
        <span><strong>${escapeHtml(label)}</strong></span>
      </label>`;

  const corners: [string, string][] = [
    ["top-left", t("overlay.corner.topLeft")],
    ["top-right", t("overlay.corner.topRight")],
    ["bottom-left", t("overlay.corner.bottomLeft")],
    ["bottom-right", t("overlay.corner.bottomRight")],
  ];

  const monitors = view.state?.monitors ?? [];
  const monitorOptions = monitors
    .map((monitor: MonitorInfo) => {
      const primary = monitor.primary ? ` · ${t("overlay.monitor.primary")}` : "";
      // Система часто не знает человеческого имени монитора и отдаёт
      // \\.\DISPLAY1. Такой номер ничего не говорит, поэтому подписываем
      // мониторы по порядку.
      const name = monitor.name.includes("DISPLAY")
        ? `${t("overlay.monitor.label")} ${monitor.index + 1}`
        : monitor.name;
      const label = `${name} · ${monitor.width}×${monitor.height}${primary}`;
      return `<option value="${monitor.index}" ${
        overlay.monitor === monitor.index ? "selected" : ""
      }>${escapeHtml(label)}</option>`;
    })
    .join("");

  const docks: [string, string][] = [
    ["left", t("overlay.dock.left")],
    ["right", t("overlay.dock.right")],
    ["top", t("overlay.dock.top")],
    ["bottom", t("overlay.dock.bottom")],
    ["manual", t("overlay.dock.manual")],
  ];
  const metricPlaces: [string, string][] = [
    ["top-left", t("overlay.corner.topLeft")],
    ["top-right", t("overlay.corner.topRight")],
    ["bottom-left", t("overlay.corner.bottomLeft")],
    ["bottom-right", t("overlay.corner.bottomRight")],
    ["manual", t("overlay.metrics.place.manual")],
  ];
  const crosshair = overlay.crosshair;
  const hookHud = overlay.hook_hud ?? false;
  const hookReady = view.state?.hook_ready ?? false;
  const anticheat = view.state?.anticheat ?? null;
  const anticheatNote = anticheat
    ? `<p class="muted">${escapeHtml(
        t("overlay.hook.ac").replace("{name}", anticheat),
      )}</p>`
    : "";

  return `
    <section class="card">
      <h2>${escapeHtml(t("overlay.title"))}</h2>
      <p class="muted">${escapeHtml(t("overlay.pending"))}</p>
      <div class="overlay-warning">
        <span class="overlay-warning-icon">!</span>
        <span>${escapeHtml(t("overlay.fullscreenWarning"))}</span>
      </div>
      <p class="muted">${escapeHtml(t("overlay.dock.hint"))}</p>
      <div class="row">
        <button class="primary" data-action="toggle-panel">
          ${escapeHtml(t(overlayVisible ? "overlay.panel.hide" : "overlay.panel.show"))}
        </button>
      </div>

      <label class="field">
        <span>${escapeHtml(t("overlay.dock"))}</span>
        <select data-field="overlay.dock">
          ${docks
            .map(
              ([value, label]) =>
                `<option value="${value}" ${overlay.dock === value ? "selected" : ""}>${escapeHtml(
                  label,
                )}</option>`,
            )
            .join("")}
        </select>
      </label>

      ${check("overlay.panel_recording", t("overlay.panel.recording"), overlay.panel_recording)}
      ${check("overlay.panel_moments", t("overlay.panel.moments"), overlay.panel_moments)}
    </section>

    <section class="card">
      <div class="row-between">
        <div class="row" style="align-items:center; gap:8px;">
          <h2>${escapeHtml(t("overlay.hook.title"))}</h2>
          <span class="dll-danger">${escapeHtml(t("dll.danger"))}</span>
        </div>
        <span class="badge ${hookReady ? "safe" : "none"}">${escapeHtml(
          hookReady ? t("overlay.hook.ready") : t("overlay.hook.missing"),
        )}</span>
      </div>
      <p class="muted">${escapeHtml(t("overlay.hook.hint"))}</p>
      <div class="dll-danger-note">${escapeHtml(t("overlay.hook.dangerNote"))}</div>
      <div class="overlay-warning">
        <span class="overlay-warning-icon">!</span>
        <span>${escapeHtml(t("overlay.hook.warning"))}</span>
      </div>
      ${anticheatNote}
      <label class="check">
        <input type="checkbox" data-field="overlay.hook_hud" ${hookHud ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("overlay.hook.enable"))}</strong>
          <em class="muted">${escapeHtml(t("overlay.hook.hint2"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="overlay.hook_filter" ${
          overlay.hook_filter ? "checked" : ""
        }/>
        <span>
          <strong>${escapeHtml(t("overlay.hook.filter"))}</strong>
          <em class="muted">${escapeHtml(t("overlay.hook.filterHint"))}</em>
        </span>
      </label>
      <p class="muted">${escapeHtml(t("overlay.hook.gamesHint"))}</p>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("overlay.metrics.title"))}</h2>
      <p class="muted">${escapeHtml(t("overlay.windows.hint"))}</p>
      ${check("overlay.metrics", t("overlay.windows.metrics"), overlay.metrics)}
      <p class="muted">${escapeHtml(t("overlay.metrics.manualHint"))}</p>

      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("overlay.metrics.place"))}</span>
          <select data-field="overlay.metrics_place">
            ${metricPlaces
              .map(
                ([value, label]) =>
                  `<option value="${value}" ${
                    overlay.metrics_place === value ? "selected" : ""
                  }>${escapeHtml(label)}</option>`,
              )
              .join("")}
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.metrics.layout"))}</span>
          <select data-field="overlay.metrics_layout">
            <option value="column" ${overlay.metrics_layout === "column" ? "selected" : ""}>${escapeHtml(
              t("overlay.metrics.layout.column"),
            )}</option>
            <option value="row" ${overlay.metrics_layout === "row" ? "selected" : ""}>${escapeHtml(
              t("overlay.metrics.layout.row"),
            )}</option>
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.metrics.titleText"))}</span>
          <input type="text" data-field="overlay.metrics_title" maxlength="60" value="${escapeHtml(
            overlay.metrics_title,
          )}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.metrics.scale"))}</span>
          <input type="number" min="0.5" max="3" step="0.05" data-field="overlay.metrics_scale" value="${
            overlay.metrics_scale
          }"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.metrics.opacity"))}</span>
          <input type="number" min="0.1" max="1" step="0.05" data-field="overlay.metrics_opacity" value="${
            overlay.metrics_opacity
          }"/>
        </label>
      </div>

      ${check("overlay.metrics_background", t("overlay.metrics.background"), overlay.metrics_background)}

      <p class="muted">${escapeHtml(t("overlay.metrics.fields"))}</p>
      <div class="field-grid">
        ${check("overlay.show_fps", t("ov.fps"), overlay.show_fps)}
        ${check("overlay.show_frametime", t("overlay.frametime"), overlay.show_frametime)}
        ${check("overlay.show_low", t("overlay.low"), overlay.show_low)}
        ${check("overlay.show_gpu_usage", t("overlay.metrics.gpuUsage"), overlay.show_gpu_usage)}
        ${check("overlay.show_gpu_temp", t("overlay.gpuTemp"), overlay.show_gpu_temp)}
        ${check("overlay.show_vram", t("overlay.vram"), overlay.show_vram)}
        ${check("overlay.show_gpu_clock", t("overlay.gpuClock"), overlay.show_gpu_clock)}
        ${check("overlay.show_mem_clock", t("overlay.memClock"), overlay.show_mem_clock)}
        ${check("overlay.show_gpu_power", t("overlay.metrics.gpuPower"), overlay.show_gpu_power)}
        ${check("overlay.show_gpu_fan", t("overlay.metrics.gpuFan"), overlay.show_gpu_fan)}
        ${check("overlay.show_cpu_usage", t("overlay.metrics.cpuUsage"), overlay.show_cpu_usage)}
        ${check("overlay.show_cpu_temp", t("overlay.metrics.cpuTemp"), overlay.show_cpu_temp)}
        ${check("overlay.show_cpu_clock", t("overlay.metrics.cpuClock"), overlay.show_cpu_clock)}
        ${check("overlay.show_ram", t("overlay.metrics.ram"), overlay.show_ram)}
      </div>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("crosshair.title"))}</h2>
      <p class="muted">${escapeHtml(t("crosshair.hint"))}</p>
      ${check("overlay.crosshair.enabled", t("crosshair.enabled"), crosshair.enabled)}

      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("crosshair.style"))}</span>
          <select data-field="overlay.crosshair.style">
            ${(
              [
                ["cross", t("crosshair.style.cross")],
                ["dot", t("crosshair.style.dot")],
                ["circle", t("crosshair.style.circle")],
                ["cross-dot", t("crosshair.style.crossDot")],
              ] as [string, string][]
            )
              .map(
                ([value, label]) =>
                  `<option value="${value}" ${
                    crosshair.style === value ? "selected" : ""
                  }>${escapeHtml(label)}</option>`,
              )
              .join("")}
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.size"))}</span>
          <input type="number" min="2" max="80" step="1" data-field="overlay.crosshair.size" value="${
            crosshair.size
          }"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.thickness"))}</span>
          <input type="number" min="1" max="12" step="1" data-field="overlay.crosshair.thickness" value="${
            crosshair.thickness
          }"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.gap"))}</span>
          <input type="number" min="0" max="60" step="1" data-field="overlay.crosshair.gap" value="${
            crosshair.gap
          }"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.color"))}</span>
          <input type="color" data-field="overlay.crosshair.color" value="${escapeHtml(
            crosshair.color,
          )}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.opacity"))}</span>
          <input type="number" min="0.1" max="1" step="0.05" data-field="overlay.crosshair.opacity" value="${
            crosshair.opacity
          }"/>
        </label>
      </div>
      ${check("overlay.crosshair.outline", t("crosshair.outline"), crosshair.outline)}
    </section>

    <section class="card">
      <h2>${escapeHtml(t("overlay.windows.title"))}</h2>
      <p class="muted">${escapeHtml(t("overlay.windows.hint"))}</p>
      ${check("overlay.indicator", t("overlay.windows.indicator"), overlay.indicator)}
      ${check("overlay.record_in_capture", t("overlay.record"), overlay.record_in_capture)}
      <p class="muted">${escapeHtml(t("overlay.record.hint"))}</p>

      ${
        monitors.length > 1
          ? `<label class="field">
        <span>${escapeHtml(t("overlay.monitor.label"))}</span>
        <select data-field="overlay.monitor">${monitorOptions}</select>
        <em class="muted">${escapeHtml(t("overlay.monitor.hint"))}</em>
      </label>`
          : ""
      }

      <label class="field">
        <span>${escapeHtml(t("overlay.corner.label"))}</span>
        <select data-field="overlay.indicator_corner">
          ${corners
            .map(
              ([value, label]) =>
                `<option value="${value}" ${
                  overlay.indicator_corner === value ? "selected" : ""
                }>${escapeHtml(label)}</option>`,
            )
            .join("")}
        </select>
        <em class="muted">${escapeHtml(t("overlay.corner.hint"))}</em>
      </label>
    </section>`;
}

/** Пункт выбора источника захвата: отмечен, если он выбран. */
function captureSourceOption(current: string, value: string): string {
  const label = t("record.source." + value);
  return `<option value="${value}" ${current === value ? "selected" : ""}>${escapeHtml(label)}</option>`;
}

function gameTriStateOptions(value: boolean | undefined): string {
  return `<option value="" ${value === undefined ? "selected" : ""}>${escapeHtml(
    t("games.inherit"),
  )}</option>
    <option value="on" ${value === true ? "selected" : ""}>${escapeHtml(t("games.on"))}</option>
    <option value="off" ${value === false ? "selected" : ""}>${escapeHtml(t("games.off"))}</option>`;
}

function gameDeviceOptions(
  devices: { id: string; name: string }[] | undefined,
  selected: string | undefined,
): string {
  const known = devices ?? [];
  const missing =
    selected && !known.some((device) => device.id === selected)
      ? `<option value="${escapeHtml(selected)}" selected>${escapeHtml(selected)}</option>`
      : "";
  return `<option value="">${escapeHtml(t("games.inherit"))}</option>${missing}${known
    .map(
      (device) =>
        `<option value="${escapeHtml(device.id)}" ${
          selected === device.id ? "selected" : ""
        }>${escapeHtml(device.name)}</option>`,
    )
    .join("")}`;
}

function gameProfileEditor(game: GameProfile | null, foregroundTitle: string | null): string {
  const capture = game?.capture ?? {};
  const overlay = game?.overlay ?? {};
  const corners: Array<[OverlayConfig["indicator_corner"], string]> = [
    ["top-left", "overlay.corner.topLeft"],
    ["top-right", "overlay.corner.topRight"],
    ["bottom-left", "overlay.corner.bottomLeft"],
    ["bottom-right", "overlay.corner.bottomRight"],
  ];
  return `<section class="card" id="game-profile-editor">
      <h2>${escapeHtml(game ? t("games.editTitle") : t("games.title"))}</h2>
      <p class="muted">${escapeHtml(t("games.fullHint"))}</p>
      <label class="field">
        <span>${escapeHtml(t("games.title.placeholder"))}</span>
        <input type="text" id="game-title" value="${escapeHtml(game?.title ?? foregroundTitle ?? "")}"/>
      </label>
      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("record.fps"))}</span>
          <input type="number" id="game-fps" min="10" max="240" step="1" value="${game?.fps ?? 60}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.bitrate"))}</span>
          <input type="number" id="game-bitrate" min="1000" max="200000" step="1000" value="${
            game?.bitrate_kbps ?? 16000
          }"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("color.filter"))}</span>
          <select id="game-filter">
            ${filters
              .map(
                ([value, title]) =>
                  `<option value="${value}" ${(game?.filter ?? "none") === value ? "selected" : ""}>${escapeHtml(
                    t(title),
                  )}</option>`,
              )
              .join("")}
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.stretchScreen"))}</span>
          <select id="game-stretch">
            ${(["off", "wide", "bars"] as const)
              .map(
                (value) =>
                  `<option value="${value}" ${(game?.stretch ?? "off") === value ? "selected" : ""}>${escapeHtml(
                    t(`record.stretch.${value}`),
                  )}</option>`,
              )
              .join("")}
          </select>
        </label>
      </div>

      <h3>${escapeHtml(t("games.captureTitle"))}</h3>
      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("record.source"))}</span>
          <select id="game-source">
            <option value="" ${capture.source === undefined ? "selected" : ""}>${escapeHtml(
              t("games.inherit"),
            )}</option>
            ${(["desktop", "monitor", "window", "region"] as const)
              .map((value) => captureSourceOption(capture.source ?? "", value))
              .join("")}
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.monitor"))}</span>
          <input type="number" id="game-monitor" min="0" step="1" value="${
            capture.monitor_index ?? ""
          }" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("games.windowTarget"))}</span>
          <input type="text" id="game-window-target" value="${escapeHtml(
            capture.window_target ?? "",
          )}" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.stretchWindow"))}</span>
          <select id="game-stretch-window">
            <option value="" ${capture.stretch_window === undefined ? "selected" : ""}>${escapeHtml(
              t("games.inherit"),
            )}</option>
            ${(["off", "wide", "bars"] as const)
              .map(
                (value) =>
                  `<option value="${value}" ${
                    capture.stretch_window === value ? "selected" : ""
                  }>${escapeHtml(t(`record.stretch.${value}`))}</option>`,
              )
              .join("")}
          </select>
        </label>
      </div>

      <h3>${escapeHtml(t("record.audio.title"))}</h3>
      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("record.audio.system"))}</span>
          <select id="game-record-audio">${gameTriStateOptions(capture.record_audio)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.audio.systemDevice"))}</span>
          <select id="game-audio-system-device">${gameDeviceOptions(
            view.audioDevices?.system,
            capture.audio_system_device,
          )}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.audio.mic"))}</span>
          <select id="game-record-microphone">${gameTriStateOptions(
            capture.record_microphone,
          )}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.audio.micDevice"))}</span>
          <select id="game-audio-microphone-device">${gameDeviceOptions(
            view.audioDevices?.microphone,
            capture.audio_microphone_device,
          )}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.audio.ptt"))}</span>
          <select id="game-push-to-talk">${gameTriStateOptions(capture.push_to_talk)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("record.audio.gain"))}</span>
          <input type="number" id="game-mic-gain" min="0" max="4" step="0.1" value="${
            capture.mic_gain ?? ""
          }" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
      </div>

      <h3>${escapeHtml(t("games.overlayTitle"))}</h3>
      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("overlay.enabled"))}</span>
          <select id="game-overlay-enabled">${gameTriStateOptions(overlay.enabled)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.monitor.label"))}</span>
          <input type="number" id="game-overlay-monitor" min="0" step="1" value="${
            overlay.monitor ?? ""
          }" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.windows.indicator"))}</span>
          <select id="game-overlay-indicator">${gameTriStateOptions(overlay.indicator)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.corner.label"))}</span>
          <select id="game-overlay-corner">
            <option value="" ${overlay.indicator_corner === undefined ? "selected" : ""}>${escapeHtml(
              t("games.inherit"),
            )}</option>
            ${corners
              .map(
                ([value, label]) =>
                  `<option value="${value}" ${
                    overlay.indicator_corner === value ? "selected" : ""
                  }>${escapeHtml(t(label))}</option>`,
              )
              .join("")}
          </select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.scale"))}</span>
          <input type="number" id="game-overlay-scale" min="0.5" max="2" step="0.05" value="${
            overlay.scale ?? ""
          }" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.opacity"))}</span>
          <input type="number" id="game-overlay-opacity" min="0.1" max="1" step="0.05" value="${
            overlay.opacity ?? ""
          }" placeholder="${escapeHtml(t("games.inherit"))}"/>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.record"))}</span>
          <select id="game-overlay-record">${gameTriStateOptions(
            overlay.record_in_capture,
          )}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.windows.metrics"))}</span>
          <select id="game-overlay-metrics">${gameTriStateOptions(overlay.metrics)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("overlay.hook.enable"))}</span>
          <select id="game-overlay-hook-hud">${gameTriStateOptions(overlay.hook_hud)}</select>
        </label>
        <label class="field">
          <span>${escapeHtml(t("crosshair.enabled"))}</span>
          <select id="game-overlay-crosshair">${gameTriStateOptions(
            overlay.crosshair?.enabled,
          )}</select>
        </label>
      </div>
      <div class="row">
        <button class="primary" data-action="${
          game ? "save-game-profile" : "add-game"
        }">${escapeHtml(game ? t("games.save") : t("games.add"))}</button>
        ${
          game
            ? `<button data-action="cancel-game-edit">${escapeHtml(t("games.cancelEdit"))}</button>`
            : ""
        }
      </div>
    </section>`;
}

function readGameProfileForm(existing: GameProfile | null): GameProfile | null {
  const input = (id: string) =>
    contentEl.querySelector<HTMLInputElement | HTMLSelectElement>(`#${id}`)?.value.trim() ?? "";
  const number = (id: string, fallback: number): number => {
    const value = Number(input(id));
    return Number.isFinite(value) ? value : fallback;
  };
  const optionalNumber = (id: string): number | undefined => {
    const raw = input(id);
    if (!raw) return undefined;
    const value = Number(raw);
    return Number.isFinite(value) ? value : undefined;
  };
  const optionalText = (id: string): string | undefined => input(id) || undefined;
  const triState = (id: string): boolean | undefined => {
    const value = input(id);
    return value === "" ? undefined : value === "on";
  };
  const title = input("game-title");
  if (!title) return null;

  const crosshairState = triState("game-overlay-crosshair");
  const crosshairBase = existing?.overlay.crosshair ?? view.state?.config.overlay.crosshair;
  const source = input("game-source");
  const stretchWindow = input("game-stretch-window");
  const corner = input("game-overlay-corner");
  return {
    title,
    fps: number("game-fps", 60),
    bitrate_kbps: number("game-bitrate", 16000),
    stretch: input("game-stretch") as GameProfile["stretch"],
    filter: input("game-filter") || "none",
    capture: {
      source: source ? (source as GameProfile["capture"]["source"]) : undefined,
      monitor_index: optionalNumber("game-monitor"),
      window_target: optionalText("game-window-target"),
      stretch_window: stretchWindow
        ? (stretchWindow as GameProfile["capture"]["stretch_window"])
        : undefined,
      record_audio: triState("game-record-audio"),
      audio_system_device: optionalText("game-audio-system-device"),
      record_microphone: triState("game-record-microphone"),
      audio_microphone_device: optionalText("game-audio-microphone-device"),
      push_to_talk: triState("game-push-to-talk"),
      mic_gain: optionalNumber("game-mic-gain"),
    },
    overlay: {
      enabled: triState("game-overlay-enabled"),
      monitor: optionalNumber("game-overlay-monitor"),
      indicator: triState("game-overlay-indicator"),
      indicator_corner: corner
        ? (corner as NonNullable<GameProfile["overlay"]["indicator_corner"]>)
        : undefined,
      scale: optionalNumber("game-overlay-scale"),
      opacity: optionalNumber("game-overlay-opacity"),
      record_in_capture: triState("game-overlay-record"),
      metrics: triState("game-overlay-metrics"),
      hook_hud: triState("game-overlay-hook-hud"),
      crosshair:
        crosshairState === undefined || !crosshairBase
          ? undefined
          : { ...crosshairBase, enabled: crosshairState },
    },
  };
}

async function saveGameProfile(index: number | null): Promise<void> {
  const games = view.state?.config.games ?? [];
  const existing = index === null ? null : (games[index] ?? null);
  if (index !== null && !existing) return;
  const invalid = contentEl.querySelector<HTMLInputElement | HTMLSelectElement>(
    "#game-profile-editor input:invalid, #game-profile-editor select:invalid",
  );
  if (invalid) {
    invalid.reportValidity();
    return;
  }
  const profile = readGameProfileForm(existing);
  if (!profile) {
    toast(t("games.title.placeholder"));
    return;
  }
  if (
    games.some(
      (game, position) =>
        position !== index && game.title.toLowerCase() === profile.title.toLowerCase(),
    )
  ) {
    toast(t("games.duplicate"));
    return;
  }
  const next = existing
    ? games.map((game, position) => (position === index ? profile : game))
    : [...games, profile];
  if (await patch({ games: next })) {
    toast(existing ? t("games.saved") : t("games.added"));
    view.editingGameIndex = null;
    await refresh();
  }
}

/** Названия полей хоткеев: по ним строится текст предупреждения. */
const HOTKEY_LABELS: Record<string, string> = {
  toggle_recording: "settings.hotkey.recording",
  toggle_pause: "settings.hotkey.pause",
  save_moment: "settings.hotkey.moment",
  screenshot: "settings.hotkey.screenshot",
  toggle_overlay: "settings.hotkey.overlay",
  open_overlay: "settings.hotkey.bigoverlay",
  toggle_metrics: "settings.hotkey.metrics",
  toggle_filters: "settings.hotkey.filters",
  open_ui: "settings.hotkey.ui",
};

function hotkeyLabel(field: string): string {
  return t(HOTKEY_LABELS[field] ?? field);
}

/**
 * Предупреждение под полем сочетания.
 *
 * Показывается только когда что-то не так: работающее сочетание не должно
 * занимать место лишней строкой.
 */
function hotkeyProblem(field: string): string {
  const status = (view.state?.hotkeys ?? []).find((item) => item.field === field);
  if (!status) return "";

  let text = "";
  switch (status.state) {
    case "invalid":
      text = `${t("settings.hotkey.problem.invalid")}: ${status.detail ?? status.binding}`;
      break;
    case "duplicate":
      // Ни одно из совпавших действий не занято: пользователь должен
      // видеть, с каким именно полем конфликт.
      text = `${t("settings.hotkey.problem.duplicate")}: ${status.conflicts
        .map(hotkeyLabel)
        .join(", ")}`;
      break;
    case "occupied":
      text = t("settings.hotkey.problem.occupied");
      break;
    default:
      return "";
  }
  return `<em class="hotkey-problem">${escapeHtml(text)}</em>`;
}

function settingsView(): string {
  const general = view.state?.config.general;
  if (!general) return "";
  const hotkeys = view.state?.config.hotkeys;
  const color = view.state?.config.color;
  const games = view.state?.config.games;
  const foregroundTitle = view.state?.foreground_title;
  return `
    <section class="card">
      <h2>${escapeHtml(t("settings.interface.title"))}</h2>
      <p class="muted">${escapeHtml(t("settings.interface.hint"))}</p>

      <label class="field">
        <span>${escapeHtml(t("settings.language"))}</span>
        <select data-field="language">
          <option value="system" ${general.language === "system" ? "selected" : ""}>${escapeHtml(
            t("settings.language.system"),
          )}</option>
          <option value="ru" ${general.language === "ru" ? "selected" : ""}>Русский</option>
          <option value="en" ${general.language === "en" ? "selected" : ""}>English</option>
        </select>
        <em class="muted">${escapeHtml(t("settings.language.hint"))}</em>
      </label>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("settings.behavior.title"))}</h2>
      <p class="muted">${escapeHtml(t("settings.behavior.hint"))}</p>

      <label class="check">
        <input type="checkbox" data-field="autostart" ${general.autostart ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("settings.autostart"))}</strong>
          <em class="muted">${escapeHtml(t("settings.autostart.hint"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="showTrayIcon" ${general.show_tray_icon ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("settings.trayIcon"))}</strong>
          <em class="muted">${escapeHtml(t("settings.trayIcon.hint"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="openUiOnStart" ${general.open_ui_on_start ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("settings.openUiOnStart"))}</strong>
          <em class="muted">${escapeHtml(t("settings.openUiOnStart.hint"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="closeToTray" ${general.close_to_tray ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("settings.closeToTray"))}</strong>
          <em class="muted">${escapeHtml(t("settings.closeToTray.hint"))}</em>
        </span>
      </label>
      <label class="check">
        <input type="checkbox" data-field="notifications" ${general.notifications ? "checked" : ""}/>
        <span>
          <strong>${escapeHtml(t("settings.notifications"))}</strong>
          <em class="muted">${escapeHtml(t("settings.notifications.hint"))}</em>
        </span>
      </label>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("settings.updates.title"))}</h2>
      <p class="muted">${escapeHtml(t("settings.updates.hint"))}</p>

      <div class="field-grid">
        <label class="field">
          <span>${escapeHtml(t("settings.checkInterval"))}, ${escapeHtml(
            t("settings.checkIntervalUnit"),
          )}</span>
          <input type="number" min="0" max="168" data-field="checkInterval" value="${
            general.update_check_interval_hours
          }"/>
          <em class="muted">${escapeHtml(t("settings.checkInterval.hint"))}</em>
        </label>

        <label class="field">
          <span>${escapeHtml(t("settings.updates.where"))}</span>
          <button class="secondary" data-action="open-driver-updates">${escapeHtml(
            t("settings.updates.open"),
          )}</button>
        </label>
      </div>
    </section>

    <section class="card">
      <h2>${escapeHtml(t("update.title"))}</h2>
      <p class="muted">${escapeHtml(t("update.hint"))}</p>
      <label class="check">
        <input type="checkbox" data-field="appUpdate.enabled" ${view.state?.config.update.enabled ? "checked" : ""}/>
        <span><strong>${escapeHtml(t("update.enabled"))}</strong></span>
      </label>
      <label class="field">
        <span>${escapeHtml(t("update.repo"))}</span>
        <input type="text" data-field="appUpdate.repo" value="${escapeHtml(
          view.state?.config.update.repo ?? "",
        )}" placeholder="owner/repository"/>
      </label>
      <label class="check">
        <input type="checkbox" data-field="appUpdate.prerelease" ${view.state?.config.update.include_prerelease ? "checked" : ""}/>
        <span><strong>${escapeHtml(t("update.prerelease"))}</strong></span>
      </label>
      ${
        view.state?.app_update.error
          ? `<p class="error">${escapeHtml(view.state.app_update.error)}</p>`
          : view.state?.app_update.latest
            ? `<p><strong>${escapeHtml(t("update.latest"))}: ${escapeHtml(
                view.state.app_update.latest.version,
              )}</strong></p>`
            : `<p class="muted">${escapeHtml(
                view.state?.app_update.checked ? t("update.upToDate") : t("update.notChecked"),
              )}</p>`
      }
      <div class="row">
        <button data-action="check-app-update" ${view.updateBusy ? "disabled" : ""}>${escapeHtml(
          t("update.check"),
        )}</button>
        ${
          view.state?.app_update.latest && !view.state.app_update.downloaded
            ? `<button data-action="download-app-update" ${view.updateBusy ? "disabled" : ""}>${escapeHtml(
                t("update.download"),
              )}</button>`
            : ""
        }
        ${
          view.state?.app_update.downloaded
            ? `<button class="primary" data-action="install-app-update" ${view.updateBusy ? "disabled" : ""}>${escapeHtml(
                t("update.install"),
              )}</button>`
            : ""
        }
      </div>
    </section>

    ${
      games
        ? `<section class="card">
      <div class="row-between">
        <h2>${escapeHtml(t("games.title"))}</h2>
        <button data-action="new-game-profile">${escapeHtml(t("games.new"))}</button>
      </div>
      <p class="muted">${escapeHtml(t("games.hint"))}</p>
      ${
        games.length
          ? games
              .map(
                (game, index) => `<div class="row-between game-profile-row">
          <span class="nvidia-text">
            <strong>${escapeHtml(game.title)}</strong>
            <em class="muted">${game.fps} fps · ${game.bitrate_kbps} · ${escapeHtml(
              game.filter,
            )} · ${escapeHtml(game.capture.source ?? t("games.inherit"))} · ${escapeHtml(
              game.overlay.enabled === undefined
                ? t("games.inherit")
                : game.overlay.enabled
                  ? t("games.on")
                  : t("games.off"),
            )}</em>
          </span>
          <span class="row">
            <button data-action="edit-game-profile" data-index="${index}">${escapeHtml(
              t("games.edit"),
            )}</button>
            <button class="link" data-action="remove-game" data-index="${index}">${escapeHtml(
              t("games.remove"),
            )}</button>
          </span>
        </div>`,
              )
              .join("")
          : `<p class="muted">${escapeHtml(t("games.current"))}: ${escapeHtml(foregroundTitle ?? "—")}</p>`
      }
    </section>
    ${gameProfileEditor(
      view.editingGameIndex === null ? null : (games[view.editingGameIndex] ?? null),
      foregroundTitle ?? null,
    )}`
        : ""
    }

    ${
      color
        ? `<section class="card">
      <h2>${escapeHtml(t("color.title"))}</h2>
      <p class="muted">${escapeHtml(t("color.hint"))}</p>

      <label class="check">
        <input type="checkbox" data-field="color.enabled" ${color.enabled ? "checked" : ""}/>
        <span><strong>${escapeHtml(t("color.enabled"))}</strong></span>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.filter"))}</span>
        <select data-field="color.filter">
          ${filters
            .map(
              ([value, title]) =>
                `<option value="${value}" ${color.filter === value ? "selected" : ""}>${escapeHtml(t(title))}</option>`,
            )
            .join("")}
        </select>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.brightness"))}</span>
        <input type="number" min="-1" max="1" step="0.05" data-field="color.brightness" value="${color.brightness}"/>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.contrast"))}</span>
        <input type="number" min="0" max="3" step="0.05" data-field="color.contrast" value="${color.contrast}"/>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.saturation"))}</span>
        <input type="number" min="0" max="3" step="0.05" data-field="color.saturation" value="${color.saturation}"/>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.gamma"))}</span>
        <input type="number" min="0.5" max="2.5" step="0.05" data-field="color.gamma" value="${color.gamma}"/>
      </label>

      <label class="field">
        <span>${escapeHtml(t("color.temperature"))}</span>
        <input type="number" min="-1" max="1" step="0.05" data-field="color.temperature" value="${color.temperature}"/>
      </label>

      <div class="card-section">
        <h3>${escapeHtml(t("color.profiles"))}</h3>
        <p class="muted">${escapeHtml(t("color.profiles.hint"))}</p>
        ${
          color.profiles.length
            ? `<div class="row">
                <select id="color-profile">
                  ${color.profiles
                    .map(
                      (profile) =>
                        `<option value="${escapeHtml(profile.name)}">${escapeHtml(profile.name)}</option>`,
                    )
                    .join("")}
                </select>
                <button data-action="apply-color-profile">${escapeHtml(
                  t("color.profiles.apply"),
                )}</button>
                <button class="link" data-action="delete-color-profile">${escapeHtml(
                  t("color.profiles.delete"),
                )}</button>
              </div>`
            : `<p class="muted">${escapeHtml(t("color.profiles.empty"))}</p>`
        }
        <div class="row">
          <input type="text" id="color-profile-name" maxlength="60" placeholder="${escapeHtml(
            t("color.profiles.placeholder"),
          )}"/>
          <button data-action="save-color-profile">${escapeHtml(t("color.profiles.save"))}</button>
        </div>
      </div>
    </section>`
        : ""
    }

    <section class="card">
      <h2>${escapeHtml(t("settings.hotkeys"))}</h2>
      <p class="muted">${escapeHtml(t("settings.hotkeys.hint"))}</p>
      ${
        hotkeys
          ? `<label class="field">
        <span>${escapeHtml(t("settings.hotkey.recording"))}</span>
        <input type="text" data-field="hotkeys.toggle_recording" value="${escapeHtml(hotkeys.toggle_recording.binding)}"/>
        ${hotkeyProblem("toggle_recording")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.pause"))}</span>
        <input type="text" data-field="hotkeys.toggle_pause" value="${escapeHtml(hotkeys.toggle_pause.binding)}"/>
        ${hotkeyProblem("toggle_pause")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.moment"))}</span>
        <input type="text" data-field="hotkeys.save_moment" value="${escapeHtml(hotkeys.save_moment.binding)}"/>
        ${hotkeyProblem("save_moment")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.screenshot"))}</span>
        <input type="text" data-field="hotkeys.screenshot" value="${escapeHtml(hotkeys.screenshot.binding)}"/>
        ${hotkeyProblem("screenshot")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.overlay"))}</span>
        <input type="text" data-field="hotkeys.toggle_overlay" value="${escapeHtml(hotkeys.toggle_overlay.binding)}"/>
        ${hotkeyProblem("toggle_overlay")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.bigoverlay"))}</span>
        <input type="text" data-field="hotkeys.open_overlay" value="${escapeHtml(hotkeys.open_overlay.binding)}"/>
        ${hotkeyProblem("open_overlay")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.metrics"))}</span>
        <input type="text" data-field="hotkeys.toggle_metrics" value="${escapeHtml(hotkeys.toggle_metrics.binding)}"/>
        ${hotkeyProblem("toggle_metrics")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.filters"))}</span>
        <input type="text" data-field="hotkeys.toggle_filters" value="${escapeHtml(hotkeys.toggle_filters.binding)}"/>
        ${hotkeyProblem("toggle_filters")}
      </label>
      <label class="field">
        <span>${escapeHtml(t("settings.hotkey.ui"))}</span>
        <input type="text" data-field="hotkeys.open_ui" value="${escapeHtml(hotkeys.open_ui.binding)}"/>
        ${hotkeyProblem("open_ui")}
      </label>`
          : ""
      }
    </section>

`;
}

/** Вкладка диагностики: готовый отчёт и кнопки для него. */
function diagnosticsView(): string {
  const report = view.diagnostics;

  return `
    <section class="card">
      <h2>${escapeHtml(t("diag.title"))}</h2>
      <p class="muted">${escapeHtml(t("diag.hint"))}</p>

      <div class="row">
        <button class="primary" data-action="diag-refresh">${escapeHtml(
          t("diag.refresh"),
        )}</button>
        <button data-action="diag-copy" ${report === null ? "disabled" : ""}>${escapeHtml(
          t("diag.copy"),
        )}</button>
        <button data-action="diag-open-log">${escapeHtml(t("diag.openLog"))}</button>
      </div>

      ${
        report === null
          ? `<p class="muted">${escapeHtml(t("diag.loading"))}</p>`
          : `<pre class="diag-report">${escapeHtml(report)}</pre>`
      }
    </section>`;
}

// ------------------------------------------------------------------ события

/**
 * Скачивает установщик драйвера.
 */
async function downloadDriver(version: string): Promise<void> {
  view.busy = t("drivers.download");
  render();
  try {
    await api.download(version);
    toast(`${t("drivers.download")}: ${version}`);
    await refresh();
    await loadCleanup();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Готовит скачанный драйвер: распаковывает и вырезает лишнее.
 */
async function optimizeDriver(version: string): Promise<void> {
  view.busy = t("drivers.optimizing");
  render();
  try {
    await api.optimize(version);
    toast(t("drivers.optimized"));
    await refresh();
    await loadCleanup();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Устанавливает скачанный драйвер.
 */
async function installDriver(version: string): Promise<void> {
  if (!window.confirm(`${t("drivers.install.confirm")}\n${version}`)) return;
  view.busy = t("drivers.installing");
  render();
  try {
    await api.install(version);
    toast(`${t("drivers.install")}: ${version}`);
    await refresh();
    await loadDrivers();
    await loadCleanup();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Удаляет скачанный установщик: после установки он больше не нужен, а
 * места занимает много.
 */
async function deleteDriver(version: string): Promise<void> {
  if (!window.confirm(t("drivers.delete.confirm"))) return;
  view.busy = t("drivers.deleting");
  render();
  try {
    await api.deleteDownload(version);
    toast(t("drivers.deleted"));
    await refresh();
    await loadCleanup();
  } catch (e) {
    reportError(e);
  } finally {
    view.busy = null;
    render();
  }
}

/**
 * Спрашивает GitHub, нет ли новой версии программы.
 *
 * Ответ приходит в состоянии окна, поэтому карточку перерисовывает
 * обычное обновление состояния.
 */
async function checkAppUpdate(): Promise<void> {
  view.updateBusy = "check";
  view.busy = t("update.checking");
  render();
  try {
    await api.checkAppUpdate();
    await refresh();
  } catch (e) {
    reportError(e);
  } finally {
    view.updateBusy = null;
    view.busy = null;
    render();
  }
}

/**
 * Скачивает найденный выпуск.
 *
 * Ход скачивания виден в строке состояния: агент присылает прогресс так же,
 * как при скачивании драйвера.
 */
async function downloadAppUpdate(): Promise<void> {
  view.updateBusy = "download";
  view.busy = t("update.downloading");
  render();
  try {
    await api.downloadAppUpdate();
    toast(t("update.ready"));
    await refresh();
  } catch (e) {
    reportError(e);
  } finally {
    view.updateBusy = null;
    view.busy = null;
    render();
  }
}

/**
 * Запускает установку скачанного выпуска.
 *
 * Агент подменяет файлы и перезапускает себя сам, поэтому окно после этого
 * только сообщает, что происходит, и не ждёт ответа.
 */
async function installAppUpdate(): Promise<void> {
  view.updateBusy = "install";
  view.busy = t("update.installing");
  render();
  try {
    await api.installAppUpdate();
    toast(t("update.installing"));
    await refresh();
  } catch (e) {
    reportError(e);
  } finally {
    view.updateBusy = null;
    view.busy = null;
    render();
  }
}

function bind(): void {
  // Значок операции: по нажатию открывается панель с подробностями.
  //
  // Обработчик задаётся через onclick, а не через addEventListener: значок
  // живёт в шапке и не пересоздаётся при каждой перерисовке, а слушатели
  // накапливались бы — и одно нажатие переключало панель несколько раз
  // подряд, то есть ничего не переключало.
  const progressIcon = contentEl.ownerDocument.querySelector<HTMLButtonElement>("#progress-icon");
  if (progressIcon) {
    progressIcon.onclick = () => {
      view.progressOpen = !view.progressOpen;
      renderProgress();
    };
  }

  // Кнопки окна: рамку рисуем сами, в стиле программы.
  contentEl.ownerDocument
    .querySelectorAll<HTMLButtonElement>(".window-controls .wc")
    .forEach((button) => {
      button.onclick = async () => {
        const action = button.dataset.window;
        try {
          const current = getCurrentWindow();
          if (action === "minimize") {
            await current.minimize();
          } else if (action === "maximize") {
            await current.toggleMaximize();
          } else if (action === "close") {
            if (!isOverlay && view.state?.config.general.close_to_tray) {
              await current.hide();
            } else {
              await current.close();
            }
          }
        } catch (error) {
          toast(String(error instanceof Error ? error.message : error));
        }
      };
    });

  tabsEl.querySelectorAll<HTMLButtonElement>(".tab").forEach((button) => {
    button.onclick = () => {
      view.tab = button.dataset.tab as Tab;
      // Новая вкладка открывается с начала: иначе после длинной страницы
      // короткая окажется прокрученной в середину.
      contentEl.scrollTop = 0;
      render();
      void ensureLoaded(view.tab);
    };
  });

  contentEl.querySelector("#retry")?.addEventListener("click", () => void refresh());

  // Запуск агента прямо из окна: иначе пользователю пришлось бы искать
  // kv-agent.exe в папке сборки или идти в диспетчер задач.
  contentEl.querySelector("#start-agent")?.addEventListener("click", async (event) => {
    const button = event.currentTarget as HTMLButtonElement;
    button.disabled = true;
    button.textContent = t("agent.starting");
    try {
      await startAgent();
    } finally {
      button.disabled = false;
      button.textContent = t("agent.start");
    }
  });

  contentEl.querySelectorAll<HTMLButtonElement>("[data-action]").forEach((button) => {
    button.onclick = async () => {
      switch (button.dataset.action) {
        case "start-agent-inline":
          await startAgent();
          break;
        case "refresh":
          await loadDrivers();
          break;
        case "open-driver-updates":
          view.tab = "main";
          contentEl.scrollTop = 0;
          render();
          await ensureLoaded("main");
          break;
        case "clear-cache":
          if (!window.confirm(t("drivers.clearCache.confirm"))) break;
          try {
            await api.clearCache();
            toast(t("drivers.cacheCleared"));
            await refresh();
            await loadCleanup();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        case "toggle-recording": {
          // Запись включается и выключается отсюда же: вкладка «Запись»
          // должна быть самодостаточной.
          const active = !(view.state?.recording ?? false);
          try {
            if (active) {
              if (!(await startRecordingFromUi())) break;
            } else {
              await api.setRecording(false);
            }
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "toggle-pause": {
          const paused = !(view.state?.recording_paused ?? false);
          try {
            await api.setRecordingPaused(paused);
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "toggle-replay": {
          const active = !(view.state?.replay_enabled ?? false);
          try {
            if (active) {
              if (!(await startReplayFromUi())) break;
            } else {
              await api.setReplay(false);
            }
            toast(active ? t("replay.enabled") : t("replay.disabled"));
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "replay-mode": {
          const mode = button.dataset.mode as ReplayMode | undefined;
          if (!mode || mode === view.state?.config.replay.mode) break;
          await patch({ replay: { mode } });
          // Список игр нужен только режиму «только в играх».
          if (mode === "games" && view.replayGames === null) {
            void loadReplayGames();
          }
          break;
        }
        case "replay-games-refresh":
          await loadReplayGames();
          break;
        case "replay-games-all":
          await patch({ replay: { excluded_games: [] } });
          break;
        case "save-moment":
          try {
            await api.saveMoment();
            toast(t("record.moment.saved"));
            view.captures = null;
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        case "save-highlight": {
          const seconds = Number(
            contentEl.querySelector<HTMLSelectElement>("#highlight-seconds")?.value ??
              view.state?.config.replay.overlay_clip_seconds ??
              30,
          );
          try {
            await api.saveHighlight(seconds);
            toast(t("record.highlight.saved"));
            view.captures = null;
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "screenshot":
          try {
            await api.screenshot();
            // Новый файл должен появиться в галерее при следующем открытии.
            view.captures = null;
            toast(t("record.screenshot.saved"));
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        case "refresh-preview":
          await loadRecordingPreview();
          break;
        case "start-ptt-test":
          startPttTest();
          break;
        case "stop-ptt-test":
          stopPttTest();
          break;
        case "gallery-refresh":
          await loadCaptures();
          break;
        case "open-capture": {
          const name = button.dataset.name;
          if (!name) break;
          try {
            await api.openCapture(name);
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "delete-capture": {
          const name = button.dataset.name;
          if (!name) break;
          if (!window.confirm(`${t("gallery.delete.confirm")}\n${name}`)) break;
          try {
            await api.deleteCapture(name);
            toast(t("gallery.deleted"));
            await loadCaptures();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "rename-capture": {
          const name = button.dataset.name;
          if (!name) break;
          const newName = window.prompt(t("gallery.rename.prompt"), name)?.trim();
          if (!newName || newName === name) break;
          try {
            await api.renameCapture(name, newName);
            toast(t("gallery.renamed"));
            await loadCaptures();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "share-capture": {
          const name = button.dataset.name;
          if (!name) break;
          try {
            await api.shareCapture(name);
            toast(t("gallery.shared"));
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "trim-capture": {
          const name = button.dataset.name;
          if (!name) break;
          const startRaw = window.prompt(t("gallery.trim.start"), "0");
          if (startRaw === null) break;
          const endRaw = window.prompt(t("gallery.trim.end"), "10");
          if (endRaw === null) break;
          const start = Number(startRaw);
          const end = Number(endRaw);
          if (!Number.isFinite(start) || !Number.isFinite(end) || start < 0 || end <= start) {
            toast(t("gallery.trim.invalid"));
            break;
          }
          view.busy = t("gallery.trim.busy");
          render();
          try {
            const result = await api.trimCapture(name, start, end);
            toast(
              t("gallery.trim.done")
                .replace("{start}", result.actual_start_seconds.toFixed(2))
                .replace("{end}", result.actual_end_seconds.toFixed(2)),
            );
            await loadCaptures();
          } catch (e) {
            reportError(e);
          } finally {
            view.busy = null;
            render();
          }
          break;
        }
        case "open-folder":
          try {
            await api.openCaptures();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        case "reset-folder":
          await patch({ capture: { folder: "" } });
          break;
        case "toggle-panel":
          try {
            await api.setBigOverlay(!(view.state?.big_overlay ?? false));
            await refresh();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        case "apply-advice": {
          // Рекомендация подставляется целиком: и битрейт, и частоту.
          const advice = view.state?.advice;
          if (!advice) break;
          if (await patch({
            capture: { bitrate_kbps: advice.bitrate_kbps, fps: advice.fps },
          })) {
            toast(t("record.advice.applied"));
          }
          break;
        }
        case "capture-preset": {
          const width = Number(button.dataset.width ?? 0);
          const height = Number(button.dataset.height ?? 0);
          if (width < 2 || height < 2) {
            // «Как в источнике»: размер берётся у экрана или окна, а
            // битрейт и частоту пользователь настраивает сам.
            if (await patch({ capture: { target_width: 0, target_height: 0 } })) {
              toast(t("record.presets.nativeDone"));
            }
            break;
          }
          if (await patch({
            capture: {
              target_width: width,
              target_height: height,
              fps: Number(button.dataset.fps ?? 60),
              bitrate_kbps: Number(button.dataset.bitrate ?? 0),
              bitrate_mode: "quality",
            },
          })) {
            toast(t("record.presets.applied"));
          }
          break;
        }
        case "add-game":
          await saveGameProfile(null);
          break;
        case "save-game-profile":
          await saveGameProfile(view.editingGameIndex);
          break;
        case "edit-game-profile": {
          view.editingGameIndex = Number(button.dataset.index);
          render();
          contentEl.querySelector("#game-profile-editor")?.scrollIntoView({ block: "start" });
          break;
        }
        case "new-game-profile":
        case "cancel-game-edit":
          view.editingGameIndex = null;
          render();
          contentEl.querySelector("#game-profile-editor")?.scrollIntoView({ block: "start" });
          break;
        case "remove-game": {
          const index = Number(button.dataset.index);
          const current = view.state?.config.games ?? [];
          await patch({ games: current.filter((_, i) => i !== index) });
          if (view.editingGameIndex === index) view.editingGameIndex = null;
          await refresh();
          break;
        }
        case "save-color-profile": {
          const name = (
            contentEl.querySelector("#color-profile-name") as HTMLInputElement | null
          )?.value.trim();
          const color = view.state?.config.color;
          if (!color) break;
          if (!name) {
            toast(t("color.profiles.placeholder"));
            break;
          }
          const next = [
            ...color.profiles.filter(
              (profile) => profile.name.toLowerCase() !== name.toLowerCase(),
            ),
            {
              name,
              brightness: color.brightness,
              contrast: color.contrast,
              saturation: color.saturation,
              gamma: color.gamma,
              temperature: color.temperature,
              filter: color.filter,
            },
          ];
          if (await patch({ color: { profiles: next } })) {
            toast(t("color.profiles.saved"));
          }
          break;
        }
        case "apply-color-profile": {
          const name = contentEl.querySelector<HTMLSelectElement>("#color-profile")?.value;
          const profile = view.state?.config.color.profiles.find(
            (item) => item.name === name,
          );
          if (!profile) break;
          await patch({
            color: {
              enabled: true,
              brightness: profile.brightness,
              contrast: profile.contrast,
              saturation: profile.saturation,
              gamma: profile.gamma,
              temperature: profile.temperature,
              filter: profile.filter,
            },
          });
          break;
        }
        case "delete-color-profile": {
          const name = contentEl.querySelector<HTMLSelectElement>("#color-profile")?.value;
          const color = view.state?.config.color;
          if (!color) break;
          await patch({
            color: {
              profiles: color.profiles.filter((profile) => profile.name !== name),
            },
          });
          break;
        }
        case "open-game": {
          const game = view.games?.[Number(button.dataset.index)];
          if (game) await openGame(game);
          break;
        }
        case "refresh-games":
          await loadGames();
          break;
        case "pick-exe": {
          try {
            const path = await api.pickExecutable();
            if (path) {
              const file = path.split(/[\\/]/).pop() ?? "";
              if (file) {
                view.addGameExe = file;
                if (!view.addGameName.trim()) {
                  view.addGameName = file.replace(/\.exe$/i, "");
                }
                render();
                contentEl.querySelector<HTMLInputElement>("#game-profile-exe")?.focus();
              }
            }
          } catch (e) {
            reportError(e);
          }
          break;
        }
        case "refresh-displays":
          await loadDisplays();
          break;
        case "apply-display-mode":
          await applyDisplayModeAction(button);
          break;
        case "apply-custom-display-mode":
          await applyCustomDisplayModeAction(button);
          break;
        case "apply-display-scaling":
          await applyDisplayScalingAction(button);
          break;
        case "apply-display-color":
          await applyDisplayColorAction(button);
          break;
        case "apply-display-gamma":
          await applyDisplayGammaAction(button);
          break;
        case "reset-display-gamma":
          await applyDisplayGammaAction(button, true);
          break;
        case "toggle-display-hdr":
          await toggleDisplayHdrAction(button);
          break;
        case "open-display-tool": {
          const tool = button.dataset.tool;
          if (tool === "cru" || tool === "reset" || tool === "restart" || tool === "nvidia") {
            await openDisplayToolAction(button, tool);
          }
          break;
        }
        case "select-nvidia-global":
          await selectGlobalSettings();
          break;
        case "select-nvidia-group":
          view.nvidiaGroup = button.dataset.group ?? "sync";
          view.nvidiaSettingQuery = "";
          render();
          jumpToSettings();
          break;
        case "reload-nvidia":
          await loadNvidia();
          break;
        case "open-add-game": {
          const missing = view.gameMissingProfile ? view.selectedGame : null;
          openAddGame(
            missing ? missing.title : view.gamesQuery.trim(),
            missing ? missing.exe : "",
          );
          break;
        }
        case "close-add-game":
          closeAddGame();
          break;
        case "create-game-profile":
          await createGameProfile();
          break;
        case "delete-nvidia-profile":
          await deleteNvidiaProfile(button.dataset.name ?? "");
          break;
        case "apply-nvidia-preset":
          await applyNvidiaPreset(button.dataset.preset ?? "");
          break;
        case "export-drs-backup":
          await exportDrsBackup();
          break;
        case "import-drs-backup":
          await importDrsBackup();
          break;
        case "remove-nvapp": {
          const app = view.nvidiaApps?.find((item) => item.id === button.dataset.id);
          if (app) await removeNvidiaApp(app);
          break;
        }
        case "refresh-nvapps":
          await loadNvidiaApps();
          break;
        case "check-app-update":
          await checkAppUpdate();
          break;
        case "cancel-operation":
          await api.cancel();
          break;
        case "download-app-update":
          await downloadAppUpdate();
          break;
        case "install-app-update":
          await installAppUpdate();
          break;
        case "diag-refresh":
          await loadDiagnostics();
          break;
        case "diag-copy": {
          const report = view.diagnostics;
          if (!report) break;
          try {
            await navigator.clipboard.writeText(report);
            toast(t("diag.copied"));
          } catch (e) {
            reportError(e);
            render();
          }
          break;
        }
        case "diag-open-log":
          try {
            await api.openLogFolder();
          } catch (e) {
            reportError(e);
            render();
          }
          break;
      }
    };
  });

  // Настройки драйвера: списки и числовые поля.
  contentEl.querySelectorAll<HTMLSelectElement>("[data-nvidia-setting]").forEach((select) => {
    select.onchange = () => {
      const key = select.dataset.nvidiaSetting;
      if (!key) return;
      void changeNvidiaSetting(key, select.value === "" ? null : Number(select.value));
    };
  });

  contentEl.querySelectorAll<HTMLInputElement>("[data-nvidia-number]").forEach((input) => {
    input.onchange = () => {
      const key = input.dataset.nvidiaNumber;
      if (!key) return;
      const setting = view.nvidia?.settings.find((item) => item.key === key);
      const value = parseNvidiaValue(input.value);
      if (
        value === undefined ||
        (value !== null && setting && (value < setting.min || value > setting.max))
      ) {
        toast(t("nvidia.invalidNumber"));
        render();
        return;
      }
      void changeNvidiaSetting(key, value);
    };
  });

  // Поиск по настройкам: фильтрует по названию, группе и идентификатору.
  contentEl.querySelector("#nvidia-setting-search")?.addEventListener("input", (event) => {
    view.nvidiaSettingQuery = (event.currentTarget as HTMLInputElement).value;
    render();
    const input = contentEl.querySelector<HTMLInputElement>("#nvidia-setting-search");
    if (input) {
      input.focus();
      input.setSelectionRange(input.value.length, input.value.length);
    }
    jumpToSettings();
  });

  // Выбор монитора и зависимые списки режимов.
  contentEl.querySelector<HTMLSelectElement>("#display-device")?.addEventListener(
    "change",
    (event) => {
      view.displayDevice = (event.currentTarget as HTMLSelectElement).value;
      render();
    },
  );

  const resolutionSelect =
    contentEl.querySelector<HTMLSelectElement>("#display-resolution");
  const refreshSelect = contentEl.querySelector<HTMLSelectElement>("#display-refresh");
  if (resolutionSelect && refreshSelect) {
    resolutionSelect.addEventListener("change", () => {
      const display = currentDisplay();
      if (!display) return;
      const [width = 0, height = 0] = resolutionSelect.value.split("x").map(Number);
      const rates = displayRefreshRates(display, width, height);
      refreshSelect.innerHTML = refreshOptionsMarkup(rates, rates[0] ?? 0);
    });
  }

  // Ползунки гаммы: подписи обновляются сразу.
  ["#display-brightness", "#display-contrast", "#display-gamma"].forEach((selector) => {
    contentEl.querySelector<HTMLInputElement>(selector)?.addEventListener(
      "input",
      syncDisplayGammaLabels,
    );
  });
  syncDisplayGammaLabels();

  // Поиск игр: список фильтруется сразу, без запросов к агенту.
  contentEl.querySelector("#game-search")?.addEventListener("input", (event) => {
    view.gamesQuery = (event.currentTarget as HTMLInputElement).value;
    render();
    // Поле пересоздаётся вместе с разметкой: возвращаем фокус и курсор.
    const input = contentEl.querySelector<HTMLInputElement>("#game-search");
    if (input) {
      input.focus();
      input.setSelectionRange(input.value.length, input.value.length);
    }
  });

  // Выбор GPU Windows меняется сразу, без перезагрузки всего списка.
  contentEl.querySelectorAll<HTMLSelectElement>('select[data-action="set-game-gpu"]').forEach(
    (select) => {
      select.addEventListener("change", () => {
        const game = view.games?.[Number(select.dataset.index)];
        if (game) void setGameGpuPreference(game, select.value);
      });
    },
  );

  // Поля формы добавления переживают перерисовку: значения лежат в view.
  contentEl.querySelector("#game-profile-name")?.addEventListener("input", (event) => {
    view.addGameName = (event.currentTarget as HTMLInputElement).value;
  });
  contentEl.querySelector("#game-profile-exe")?.addEventListener("input", (event) => {
    view.addGameExe = (event.currentTarget as HTMLInputElement).value;
  });

  // Подготовка драйвера: распаковать и вырезать лишнее.
  contentEl.querySelector("#optimize-driver")?.addEventListener("click", async (event) => {
    const button = event.currentTarget as HTMLButtonElement;
    const version = button.dataset.version ?? "";
    button.disabled = true;
    try {
      if (version) await optimizeDriver(version);
    } finally {
      button.disabled = false;
    }
  });

  // Компоненты пакета.
  contentEl.querySelectorAll<HTMLInputElement>("[data-component]").forEach((input) => {
    input.onchange = () => {
      const id = input.dataset.component;
      if (id) void toggleComponent(id, input.checked);
    };
  });

  // Правки реестра и режимы установки.
  contentEl.querySelectorAll<HTMLInputElement>("[data-tweak]").forEach((input) => {
    input.onchange = () => {
      const id = input.dataset.tweak;
      if (!id) return;
      const tweak = view.tweaks.find((x) => x.id === id);
      if (tweak?.target === "install-mode") {
        void toggleInstallMode(id, input.checked);
      } else {
        void toggleTweak(id, input.checked);
      }
    };
  });

  contentEl.querySelectorAll<HTMLButtonElement>("[data-download]").forEach((button) => {
    button.onclick = async () => {
      const version = button.dataset.download;
      if (!version) return;
      await downloadDriver(version);
    };
  });

  contentEl.querySelectorAll<HTMLButtonElement>("[data-install]").forEach((button) => {
    button.onclick = async () => {
      const version = button.dataset.install;
      if (!version) return;
      await installDriver(version);
    };
  });

  // Поиск по версии: главная показывает только установленную и новые,
  // старые релизы доступны через этот фильтр.
  contentEl.querySelector("#driver-search")?.addEventListener("input", (event) => {
    view.driverQuery = (event.currentTarget as HTMLInputElement).value;
    render();
    const input = contentEl.querySelector<HTMLInputElement>("#driver-search");
    if (input) {
      input.focus();
      input.setSelectionRange(input.value.length, input.value.length);
    }
  });

  // Выбор версии драйвера: список заменён выпадающим окном.
  contentEl.querySelector("#driver-version")?.addEventListener("change", (event) => {
    view.selectedDriver = (event.currentTarget as HTMLSelectElement).value;
    render();
  });

  // Действие с выбранной версией: что именно — скачать, поставить или
  // удалить, решает состояние версии.
  contentEl.querySelector("#driver-action")?.addEventListener("click", async (event) => {
    const button = event.currentTarget as HTMLButtonElement;
    const version = button.dataset.version ?? "";
    const kind = button.dataset.kind;

    if (kind === "download") {
      await downloadDriver(version);
    } else if (kind === "install") {
      await installDriver(version);
    } else if (kind === "delete") {
      await deleteDriver(version);
    }
  });

  contentEl.querySelectorAll<HTMLInputElement>("[data-replay-game]").forEach((input) => {
    input.onchange = async () => {
      const title = (input.dataset.replayGame ?? "").trim();
      if (!title) return;
      const current = view.state?.config.replay.excluded_games ?? [];
      const lower = title.toLowerCase();
      // Исключения сравниваются по точному названию: одна игра не должна
      // менять состояние другой с похожим именем.
      const matches = (name: string) => name.trim().toLowerCase() === lower;
      const rest = current.filter((name) => !matches(name));
      await patch({ replay: { excluded_games: input.checked ? rest : [...rest, title] } });
    };
  });

  contentEl.querySelectorAll<HTMLInputElement>("[data-field]").forEach((input) => {
    input.onchange = async () => {
      const field = input.dataset.field;
      switch (field) {
        case "safe":
          await patch({ driver: { apply_safe_preset: input.checked } });
          break;
        case "autoDownload":
          await patch({ driver: { policy: input.checked ? "download" : "notify" } });
          break;
        case "autoInstall":
          await patch({ driver: { policy: input.checked ? "auto-install" : "download" } });
          break;
        case "clean":
          await patch({ driver: { clean_install: input.checked } });
          break;
        case "optimizeAfterDownload":
          await patch({ driver: { optimize_after_download: input.checked } });
          break;
        case "autostart":
          await patch({ general: { autostart: input.checked } });
          break;
        case "closeToTray":
          await patch({ general: { close_to_tray: input.checked } });
          break;
        case "notifications":
          await patch({ general: { notifications: input.checked } });
          break;
        case "showTrayIcon":
          await patch({ general: { show_tray_icon: input.checked } });
          break;
        case "openUiOnStart":
          await patch({ general: { open_ui_on_start: input.checked } });
          break;
        case "language":
          await patch({ general: { language: input.value as never } });
          break;
        case "checkInterval":
          await patch({ general: { update_check_interval_hours: Number(input.value) || 0 } });
          break;
        case "capture.source":
          await patch({ capture: { source: input.value as never } });
          break;
        case "capture.monitor_index":
          await patch({ capture: { monitor_index: Number(input.value) || 0 } });
          break;
        case "capture.window_target":
          await patch({ capture: { window_target: input.value.trim() } });
          break;
        case "capture.hook":
          await patch({ capture: { hook: input.value as never } });
          break;
        case "capture.hook_target":
          await patch({ capture: { hook_target: input.value.trim() } });
          break;
        case "capture.bitrate_mode":
          await patch({ capture: { bitrate_mode: input.value as never } });
          break;
        case "capture.codec":
          await patch({
            capture: {
              codec: input.value as never,
              ...(input.value === "h264" ? { ten_bit: false } : {}),
            },
          });
          break;
        case "capture.ten_bit":
          await patch({ capture: { ten_bit: input.checked } });
          break;
        case "capture.bitrate_kbps":
          await patch({ capture: { bitrate_kbps: Number(input.value) || 0 } });
          break;
        case "capture.fps":
          await patch({ capture: { fps: Number(input.value) || 0 } });
          break;
        case "replay.buffer_seconds":
          await patch({ replay: { buffer_seconds: Number(input.value) || 0 } });
          break;
        case "replay.save_last_seconds":
          await patch({ replay: { save_last_seconds: Number(input.value) || 0 } });
          break;
        case "replay.overlay_clip_seconds":
          await patch({ replay: { overlay_clip_seconds: Number(input.value) || 0 } });
          break;
        case "replay.fps":
          await patch({ replay: { fps: Number(input.value) || 0 } });
          break;
        case "replay.bitrate_kbps":
          await patch({ replay: { bitrate_kbps: Number(input.value) || 0 } });
          break;
        case "replay.memory_only":
          await patch({ replay: { memory_only: input.checked } });
          break;
        case "replay.max_memory_mb":
          await patch({ replay: { max_memory_mb: Number(input.value) || 0 } });
          break;
        case "capture.folder":
          await patch({ capture: { folder: input.value.trim() } });
          break;
        case "capture.max_folder_size_mb":
          await patch({ capture: { max_folder_size_mb: Number(input.value) || 0 } });
          break;
        case "capture.name_template":
          await patch({ capture: { name_template: input.value.trim() } });
          break;
        case "capture.keyframe_seconds":
          await patch({ capture: { keyframe_seconds: Number(input.value) || 0 } });
          break;
        case "capture.full_color":
          await patch({ capture: { full_color: input.checked } });
          break;
        case "capture.cursor":
          await patch({ capture: { cursor: input.checked } });
          break;
        case "capture.record_audio":
          await patch({ capture: { record_audio: input.checked } });
          break;
        case "capture.record_microphone":
          await patch({ capture: { record_microphone: input.checked } });
          break;
        case "capture.audio_system_device":
          await patch({ capture: { audio_system_device: input.value } });
          break;
        case "capture.audio_microphone_device":
          await patch({ capture: { audio_microphone_device: input.value } });
          break;
        case "capture.mic_gain":
          await patch({ capture: { mic_gain: Number(input.value) || 0 } });
          break;
        case "capture.push_to_talk":
          await patch({ capture: { push_to_talk: input.checked } });
          break;
        case "capture.ptt_key":
          await patch({ capture: { ptt_key: { binding: input.value.trim() } } });
          break;
        case "capture.stretch_window":
          await patch({ capture: { stretch_window: input.value as never } });
          break;
        case "capture.stretch_screen":
          await patch({ capture: { stretch_screen: input.value as never } });
          break;
        case "hotkeys.toggle_recording":
          await patch({ hotkeys: { toggle_recording: { binding: input.value.trim() } } });
          break;
        case "hotkeys.toggle_pause":
          await patch({ hotkeys: { toggle_pause: { binding: input.value.trim() } } });
          break;
        case "hotkeys.save_moment":
          await patch({ hotkeys: { save_moment: { binding: input.value.trim() } } });
          break;
        case "hotkeys.screenshot":
          await patch({ hotkeys: { screenshot: { binding: input.value.trim() } } });
          break;
        case "hotkeys.toggle_overlay":
          await patch({ hotkeys: { toggle_overlay: { binding: input.value.trim() } } });
          break;
        case "hotkeys.open_overlay":
          await patch({ hotkeys: { open_overlay: { binding: input.value.trim() } } });
          break;
        case "hotkeys.open_ui":
          await patch({ hotkeys: { open_ui: { binding: input.value.trim() } } });
          break;
        case "hotkeys.toggle_filters":
          await patch({ hotkeys: { toggle_filters: { binding: input.value.trim() } } });
          break;
        case "hotkeys.toggle_metrics":
          await patch({ hotkeys: { toggle_metrics: { binding: input.value.trim() } } });
          break;
        case "overlay.hook_hud":
          if (input.checked && !(await confirmHookHud())) {
            input.checked = false;
            break;
          }
          await patch({ overlay: { hook_hud: input.checked } });
          break;
        case "overlay.hook_filter":
          await patch({ overlay: { hook_filter: input.checked } });
          break;
        case "overlay.show_fps":
          await patch({ overlay: { show_fps: input.checked } });
          break;
        case "overlay.show_frametime":
          await patch({ overlay: { show_frametime: input.checked } });
          break;
        case "overlay.show_low":
          await patch({ overlay: { show_low: input.checked } });
          break;
        case "overlay.show_gpu_temp":
          await patch({ overlay: { show_gpu_temp: input.checked } });
          break;
        case "overlay.show_vram":
          await patch({ overlay: { show_vram: input.checked } });
          break;
        case "overlay.show_gpu_clock":
          await patch({ overlay: { show_gpu_clock: input.checked } });
          break;
        case "overlay.show_mem_clock":
          await patch({ overlay: { show_mem_clock: input.checked } });
          break;
        case "overlay.record_in_capture":
          await patch({ overlay: { record_in_capture: input.checked } });
          break;
        case "overlay.metrics":
          await patch({ overlay: { metrics: input.checked } });
          break;
        case "overlay.indicator":
          await patch({ overlay: { indicator: input.checked } });
          break;
        case "overlay.indicator_corner":
          await patch({ overlay: { indicator_corner: input.value as never } });
          break;
        case "overlay.monitor":
          await patch({ overlay: { monitor: Number(input.value) } });
          break;
        case "overlay.dock":
          await patch({ overlay: { dock: input.value as never } });
          break;
        case "overlay.panel_recording":
          await patch({ overlay: { panel_recording: input.checked } });
          break;
        case "overlay.panel_moments":
          await patch({ overlay: { panel_moments: input.checked } });
          break;
        case "overlay.metrics_place":
          await patch({ overlay: { metrics_place: input.value as never } });
          break;
        case "overlay.metrics_layout":
          await patch({ overlay: { metrics_layout: input.value as never } });
          break;
        case "overlay.metrics_title":
          await patch({ overlay: { metrics_title: input.value.trim() } });
          break;
        case "overlay.metrics_scale":
          await patch({ overlay: { metrics_scale: Number(input.value) || 1 } });
          break;
        case "overlay.metrics_opacity":
          await patch({ overlay: { metrics_opacity: Number(input.value) || 0.85 } });
          break;
        case "overlay.metrics_background":
          await patch({ overlay: { metrics_background: input.checked } });
          break;
        case "overlay.show_gpu_usage":
          await patch({ overlay: { show_gpu_usage: input.checked } });
          break;
        case "overlay.show_gpu_power":
          await patch({ overlay: { show_gpu_power: input.checked } });
          break;
        case "overlay.show_gpu_fan":
          await patch({ overlay: { show_gpu_fan: input.checked } });
          break;
        case "overlay.show_cpu_usage":
          await patch({ overlay: { show_cpu_usage: input.checked } });
          break;
        case "overlay.show_cpu_temp":
          await patch({ overlay: { show_cpu_temp: input.checked } });
          break;
        case "overlay.show_cpu_clock":
          await patch({ overlay: { show_cpu_clock: input.checked } });
          break;
        case "overlay.show_ram":
          await patch({ overlay: { show_ram: input.checked } });
          break;
        case "overlay.crosshair.enabled":
        case "overlay.crosshair.style":
        case "overlay.crosshair.size":
        case "overlay.crosshair.thickness":
        case "overlay.crosshair.gap":
        case "overlay.crosshair.color":
        case "overlay.crosshair.opacity":
        case "overlay.crosshair.outline": {
          const current = view.state?.config.overlay.crosshair;
          if (!current) break;
          const name = field.slice("overlay.crosshair.".length);
          const value =
            name === "enabled" || name === "outline"
              ? input.checked
              : name === "style" || name === "color"
                ? input.value
                : Number(input.value) || 0;
          await patch({ overlay: { crosshair: { ...current, [name]: value } as never } });
          break;
        }
        case "color.enabled":
          await patch({ color: { enabled: input.checked } });
          break;
        case "color.filter":
          await patch({ color: { filter: input.value } });
          break;
        case "color.brightness":
          await patch({ color: { brightness: Number(input.value) || 0 } });
          break;
        case "color.contrast":
          await patch({ color: { contrast: Number(input.value) || 1 } });
          break;
        case "color.saturation":
          await patch({ color: { saturation: Number(input.value) || 1 } });
          break;
        case "color.gamma":
          await patch({ color: { gamma: Number(input.value) || 1 } });
          break;
        case "color.temperature":
          await patch({ color: { temperature: Number(input.value) || 0 } });
          break;
        case "appUpdate.enabled":
          await patch({ update: { enabled: input.checked } });
          break;
        case "appUpdate.repo": {
          // Адрес проверяется здесь же: агент молча оставит прежний, и
          // поле на вид «не сохранилось» без объяснения.
          const repo = input.value.trim().replace(/\/+$/, "");
          if (!/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(repo)) {
            toast(t("update.repo.invalid"));
            render();
            break;
          }
          await patch({ update: { repo } });
          break;
        }
        case "appUpdate.prerelease":
          await patch({ update: { include_prerelease: input.checked } });
          break;
      }

      // Ползунок и поле ввода показывают одно и то же значение: правили
      // в поле — поехал ползунок, и наоборот.
      const slider = contentEl.querySelector<HTMLInputElement>(
        `[data-slider="${field}"]`,
      );
      if (slider) slider.value = input.value;
    };
  });

  // Ползунок: при перетаскивании значение меняется сразу, а полю ввода
  // передаётся то, что выбрал ползунок.
  contentEl.querySelectorAll<HTMLInputElement>("[data-slider]").forEach((slider) => {
    const field = slider.dataset.slider;
    slider.oninput = () => {
      const input = contentEl.querySelector<HTMLInputElement>(`[data-field="${field}"]`);
      if (input) input.value = slider.value;
    };
    slider.onchange = () => {
      const input = contentEl.querySelector<HTMLInputElement>(`[data-field="${field}"]`);
      if (!input) return;
      input.value = slider.value;
      input.dispatchEvent(new Event("change"));
    };
  });
}

/** Фильтры: имя и название для выбора.
 *
 * Список повторяет тот, что в настройках программы: расхождение было бы
 * заметно пользователю.
 */
const filters: [string, string][] = [
  ["none", "filter.none"],
  ["vivid", "filter.vivid"],
  ["cinematic", "filter.cinematic"],
  ["warm", "filter.warm"],
  ["cold", "filter.cold"],
  ["mono", "filter.mono"],
];

/** Экранирование: агент присылает текст ошибок напрямую. */
function escapeHtml(text: string): string {
  return text.replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!,
  );
}

// ---------------------------------------------------------------------- старт

void (async () => {
  // Окно оверлея работает само: спрашивает агента раз в секунду и рисует
  // живые цифры. Основное окно только слушает агента.
  if (isOverlay) {
    await refresh();
    window.setInterval(() => {
      void api
        .state()
        .then((state) => {
          view.state = state;

          // Оверлей больше не нужен: закрываем окно, а если окно настроек
          // было спрятано при запуске — завершаем и процесс. Иначе после
          // выключения остался бы невидимый фон.
          if (!state.big_overlay) {
            void invoke("close_overlay_session").catch(() => {
              /* окно уже закрыто */
            });
            return;
          }

          // Время берём у агента: он знает настоящий момент начала записи,
          // а не момент, когда открылось это окно.
          const seconds = state.recording ? state.recording_seconds : 0;
          const hours = Math.floor(seconds / 3600);
          const minutes = Math.floor((seconds % 3600) / 60);
          const rest = seconds % 60;
          recordingTimer = `${String(hours).padStart(2, "0")}:${String(minutes).padStart(
            2,
            "0",
          )}:${String(rest).padStart(2, "0")}`;

          const fps = state.telemetry?.fps ?? 0;
          fpsHistory.push(fps);
          if (fpsHistory.length > 60) fpsHistory.shift();
          frameTimes = state.frame_stats?.frame_times_ms ?? [];

          // Настройка «попадает ли оверлей в запись» меняется в окне
          // настроек, поэтому окно оверлея применяет её само.
          const exclude = !state.config.overlay.record_in_capture;
          if (exclude !== overlayCaptureExcluded) {
            overlayCaptureExcluded = exclude;
            void invoke("set_overlay_capture", { exclude }).catch(() => {
              /* останется как было */
            });
          }

          render();
        })
        .catch(() => {
          /* агент недоступен — оверлей покажет последнее, что знал */
        });
    }, 1000);
    return;
  }

  // Подписка на ход операций: без неё окно не знает, что идёт скачивание.
  void listen<Progress>("kv-progress", (event) => {
    showProgress(event.payload);
  }).catch((e) => {
    console.error("не удалось подписаться на события агента", e);
  });

  // Агент может попросить показать большой оверлей: окно создаётся и
  // убирается по команде.
  void listen<boolean>("kv-overlay", (event) => {
    void syncOverlay(event.payload);
  }).catch((e) => {
    console.error("не удалось подписаться на события оверлея", e);
  });

  // Агент должен быть живым: окно без него ничего не покажет. Если его
  // нет — он запускается, и ждать приходится здесь, а не пользователю.
  try {
    await api.ensureAgent();
  } catch (e) {
    reportError(e);
  }

  // Подписка на события идёт отдельным соединением: запросы и события
  // не должны мешать друг другу.
  void api.watchAgent().catch(() => {
    /* подписка не удалась — окно покажет обычную ошибку */
  });

  await refresh();
  if (!view.offline) void ensureLoaded(view.tab);

  window.setInterval(() => void pollAudioLevels(), 100);
  window.setInterval(() => {
    if (
      view.tab === "capture" &&
      (view.state?.recording || view.state?.replay_enabled) &&
      !view.previewBusy
    ) {
      void loadRecordingPreview();
    }
  }, 2000);

  // Агент может упасть уже во время работы. Окно должно заметить это
  // само и предложить его запустить, а не ждать, пока пользователь
  // что-то нажмёт и увидит ошибку.
  window.setInterval(() => {
    void api
      .state()
      .then((state) => {
        // Агент снова отвечает — ошибка больше не нужна.
        view.agentDown = false;
        view.error = null;
        view.state = state;
        // Язык мог смениться из другого окна или через конфиг.
        setLanguage(state.config.general.language);
        // Ход операции берём из состояния: он приходит тем же
        // запросом, что и всё остальное.
        showProgress(state.progress ?? null);
        // Большой оверлей: состояние — запасной путь, если событие
        // потерялось (окно могло быть закрыто в момент прихода).
        void syncOverlay(state.big_overlay ?? false);
        render();
      })
      .catch((e) => {
        // Ошибка уже показана — повторно её выводить незачем.
        if (view.agentDown) return;
        reportError(e);
        render();
      });
  }, 5000);

  // Пока идёт скачивание, статус меняется — опрашиваем раз в секунду.
  window.setInterval(() => {
    if (!view.offline && view.busy) void refresh();
  }, 1000);
})();

/*
 * Ход операции спрашиваем сами, раз в секунду.
 *
 * Отдельный запрос надёжнее событий: событие может потеряться, а запрос
 * либо ответит, либо скажет, что агента нет.
 */
window.setInterval(() => {
  void api
    .progress()
    .then((progress) => {
      // Операции нет — прячем значок.
      if (progress === null) {
        if (view.progress) showProgress(null);
        return;
      }
      showProgress(progress);
    })    .catch((error) => {
      // Ошибку показываем: иначе непонятно, почему прогресс не виден.
      console.error("не удалось получить ход операции", error);
      view.error = error instanceof Error ? error.message : String(error);
      render();
    });
}, 1000);
