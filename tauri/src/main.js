import { invoke } from "@tauri-apps/api/core";
import { TrackQueue } from "./queue.js";
import { QueueStorage } from "./queue-storage.js";
import { emitTo, listen } from "@tauri-apps/api/event";
import { setAccent } from "./accent.js";
import { queueLabels } from "./queue-labels.js";
import { getCurrentWindow, availableMonitors, currentMonitor, PhysicalSize, PhysicalPosition } from "@tauri-apps/api/window";
import { enable as autoEnable, disable as autoDisable, isEnabled as autoIsEnabled } from "@tauri-apps/plugin-autostart";
import { isPermissionGranted, requestPermission, sendNotification } from "@tauri-apps/plugin-notification";
import { register as registerShortcut, unregister as unregisterShortcut } from "@tauri-apps/plugin-global-shortcut";
import { chooseOutput, isPaired, monitorInput, monitorProblem } from "./routing.js";
import {
  deriveStatus, isOnScreen, latencyEstimateMs, nextReconnectDelay, reduceAuth, sanitizePhoneName,
  shouldFollowIp, readLastPhone, autoPhoneKey, verifiedPhone,
} from "./state.js";

const DEFAULT_PORT = 50005;
const DEFAULT_HOTKEY = "CmdOrControl+Shift+M";

// --- Localization ------------------------------------------------------------
let lang = "en";
const TR = {
  en: {
    ...queueLabels.en,
    source_label: "Phone source", connect: "Connect", connect_ip: "Connect by IP…", host_label: "Phone IP address",
    disconnect: "Disconnect", searching: "Searching for microphone…", settings: "Settings",
    monitorInput: "Microphone to monitor", autoInput: "Automatic",
    monitorConflict: "Choose separate headphones or speakers in settings. The current output is already used for the call.",
    monitorLoop: "Choose headphones or speakers outside the monitored virtual cable to avoid feedback.",
    monitorOutputError: "Headphones or speakers are unavailable. Check the local output in settings.",
    monitorInputError: "Microphone unavailable. Music plays directly. Check the monitoring input in Settings.",
    monitorCommandError: "Could not switch monitoring. Please try again.",
    monitorPending: "Connecting to the microphone… Click to cancel.",
    monitorLive: "Monitoring microphone input. Click to stop.",
    monitorMuted: "Monitoring paused while muted. Click to stop.",
    monitorCancel: "Cancel microphone monitoring",
    localOutput: "Headphones or speakers", systemOutput: "System default",
    language: "Language", output: "Audio output (device)", refresh: "Refresh list",
    denoise: "Noise suppression (RNNoise)", volume: "Microphone volume", volume_hint: "(voice gain)",
    vad: "VAD gate", vad_hint: "(0 = off, 0.6–0.9 = hard)",
    buffer: "Buffer (10 ms frames, lower = less ping)", autostart: "Launch at login",
    hotkey: "Mute hotkey", hotkey_ok: "Active", hotkey_off: "No hotkey", hotkey_err: "Could not register this shortcut — it may be taken by another app",
    buffer_live: "Applies to the next connection — disconnect and connect again to change it",
    footer: "Open Micro on the phone and tap Start — it appears as a button above. Output auto-selects VB-Cable (CABLE Input).",
    st_connecting: "Connecting…", st_streaming: "Streaming", st_waiting_phone: "Waiting for phone…",
    st_reconnecting: "Reconnecting…", st_lost: "Connection lost — waiting for the phone…",
    st_enter_code: "Enter the code shown on the phone",
    st_waiting_approve: "Waiting for approval on the phone…", st_denied: "Device rejected by the phone",
    st_busy: "The phone is busy with another computer", st_muted: "Muted",
    ping_rtt: "network round-trip", latency_est: "estimated mic→virtual-mic latency",
    err_no_output: "No output device — pick one in settings",
    chooseOutput: "Select an output…",
    outputWarning: "No virtual microphone detected. Select the call output in Settings. Choosing speakers will play your voice and music out loud.",
    err_wrong_phone: "The phone identity has changed. Check the device and connect manually.",
    err_storage: "Cannot access saved pairing data. Check your system key store and free disk space.",
    err_reset: "Reset failed. Check your system key store and restart Micro.",
    err_no_ip: "Enter the phone IP", err_prefix: "Error: ",
    reset: "Reset app", tray_show: "Show", tray_quit: "Quit",
    mute: "Mute", unmute: "Unmute", notif_connected: "Connected", notif_disconnected: "Disconnected",
    enter_code: "Enter the code shown on the phone", ok: "OK", bad_code: "Wrong code — try the new one on the phone",
    device_fp: "Device fingerprint",
    test: "Listen to microphone input",
    muteLegacy: "Unmute on the phone",
    cancelUnmute: "Keep muted",
    muteError: "Unable to confirm the change. Check the phone.",
    startupError: "Could not reset the previous session. Quit Micro and restart.",
    quitTitle: "Queues could not be saved",
    quitBusy: "Waiting for your changes to be saved. You can cancel quitting.",
    quitFailed: "Check free space and permissions, then try again. Quitting now will discard unsaved changes.",
    quitRestore: "The saved queues could not be read. Quitting will discard this session’s changes.",
    quitConnected: "Microphone connection remains active until you quit.",
    quitFallback: "Micro is not responding. Quit and lose unsaved queue changes?",
    routeError: "Could not switch the call output. The previous output is still selected.",
    retry: "Try again", quitWithoutSaving: "Quit without saving",
    autostartError: "Could not change startup settings. Check your system settings.",
    reset_confirm: "Reset Micro? This will delete settings, saved music queues and this device's identity. Your audio files will stay on disk.",
  },
  ru: {
    ...queueLabels.ru,
    source_label: "Источник — телефон", connect: "Подключить", connect_ip: "Подключение по IP…", host_label: "IP-адрес телефона",
    disconnect: "Отключить", searching: "Поиск микрофона…", settings: "Настройки",
    monitorInput: "Микрофон для прослушивания", autoInput: "Автоматически",
    monitorConflict: "Этот выход уже используется для звонка. Выберите отдельные наушники или колонки в настройках.",
    monitorLoop: "Чтобы избежать эха, выберите наушники или колонки вне прослушиваемого виртуального кабеля.",
    monitorOutputError: "Наушники или колонки недоступны. Проверьте устройство в настройках.",
    monitorInputError: "Микрофон недоступен. Музыка идёт напрямую. Проверьте вход для прослушивания в настройках.",
    monitorCommandError: "Не удалось переключить прослушивание. Попробуйте ещё раз.",
    monitorPending: "Подключаем микрофон… Нажмите, чтобы отменить.",
    monitorLive: "Слышен вход микрофона. Нажмите, чтобы отключить прослушивание.",
    monitorMuted: "Прослушивание приостановлено, пока микрофон заглушён. Нажмите, чтобы отключить.",
    monitorCancel: "Отменить прослушивание микрофона",
    localOutput: "Наушники или колонки", systemOutput: "Системное устройство",
    language: "Язык", output: "Вывод звука (устройство)", refresh: "Обновить список",
    denoise: "Шумоподавление (RNNoise)", volume: "Громкость микрофона", volume_hint: "(усиление голоса)",
    vad: "VAD-гейт", vad_hint: "(0 = выкл, 0.6–0.9 = сильный гейт)",
    buffer: "Буфер (кадров по 10 мс, меньше = задержка ниже)", autostart: "Запуск при входе",
    hotkey: "Горячая клавиша mute", hotkey_ok: "Работает", hotkey_off: "Без горячей клавиши", hotkey_err: "Не удалось зарегистрировать сочетание — возможно, его занимает другое приложение",
    buffer_live: "Применяется при следующем подключении — отключитесь и подключитесь снова",
    footer: "Откройте Micro на телефоне и нажмите Start — он появится кнопкой выше. Вывод автоматически ставится на VB-Cable (CABLE Input).",
    st_connecting: "Подключение…", st_streaming: "Поток идёт", st_waiting_phone: "Ожидание телефона…",
    st_reconnecting: "Переподключение…", st_lost: "Связь потеряна — ожидание телефона…",
    st_enter_code: "Введите код, показанный на телефоне",
    st_waiting_approve: "Ожидание одобрения на телефоне…", st_denied: "Телефон отклонил это устройство",
    st_busy: "Телефон занят другим компьютером", st_muted: "Звук отключён",
    ping_rtt: "сетевой пинг (туда-обратно)", latency_est: "оценка задержки мик→вирт-мик",
    err_no_output: "Нет устройства вывода — выберите в настройках",
    chooseOutput: "Выберите выход…",
    outputWarning: "Виртуальный микрофон не найден. Выберите выход для звонка в настройках. Если выбрать колонки, голос и музыка будут слышны в комнате.",
    err_wrong_phone: "Ключ телефона изменился. Проверьте устройство и подключитесь вручную.",
    err_storage: "Нет доступа к данным сопряжения. Проверьте системное хранилище ключей и свободное место на диске.",
    err_reset: "Не удалось выполнить сброс. Проверьте хранилище ключей и перезапустите Micro.",
    err_no_ip: "Введите IP телефона", err_prefix: "Ошибка: ",
    reset: "Сбросить приложение", tray_show: "Показать", tray_quit: "Выход",
    mute: "Заглушить", unmute: "Включить звук", notif_connected: "Подключено", notif_disconnected: "Отключено",
    enter_code: "Введите код, показанный на телефоне", ok: "OK", bad_code: "Неверный код — введите новый с телефона",
    device_fp: "Отпечаток устройства",
    test: "Прослушивать вход микрофона",
    muteLegacy: "Включите звук на телефоне",
    cancelUnmute: "Оставить звук выключенным",
    muteError: "Не удалось подтвердить изменение. Проверьте телефон.",
    startupError: "Не удалось закрыть предыдущий сеанс. Выйдите из Micro и запустите снова.",
    quitTitle: "Не удалось сохранить очереди",
    quitBusy: "Ждём завершения записи. Вы можете отменить выход.",
    quitFailed: "Проверьте место на диске и права на папку. Если выйти сейчас, несохранённые изменения пропадут.",
    quitRestore: "Не удалось прочитать сохранённые очереди. При выходе изменения за этот сеанс пропадут.",
    quitConnected: "Микрофон останется подключённым до выхода.",
    quitFallback: "Micro не отвечает. Выйти с потерей несохранённых изменений очереди?",
    routeError: "Не удалось сменить выход звонка. Выбрано прежнее устройство.",
    retry: "Повторить", quitWithoutSaving: "Выйти без сохранения",
    autostartError: "Не удалось изменить автозапуск. Проверьте настройки системы.",
    reset_confirm: "Сбросить Micro? Настройки, сохранённые очереди музыки и идентификатор этого устройства будут удалены. Аудиофайлы останутся на диске.",
  },
};
const t = (k) => (TR[lang] && TR[lang][k]) || TR.en[k] || k;
function detectLang() {
  for (const l of navigator.languages || [navigator.language || "en"]) {
    const c = String(l).toLowerCase().split("-")[0];
    if (TR[c]) return c;
  }
  return "en";
}
function loadLang() {
  const v = store.get("lang");
  return TR[v] ? v : detectLang();
}
function applyI18n() {
  document.documentElement.lang = lang;
  document.querySelectorAll("[data-i18n]").forEach((el) => (el.textContent = t(el.dataset.i18n)));
  document.querySelectorAll("[data-i18n-title]").forEach((el) => (el.title = t(el.dataset.i18nTitle)));
  document.querySelectorAll("[data-i18n-aria]").forEach((el) => el.setAttribute("aria-label", t(el.dataset.i18nAria)));
  updateMonitorChoices();
  renderSources(true);
  syncTray();
  // Two strings are produced in JS rather than from a [data-i18n] node, so a language switch would
  // otherwise leave them in the previous language: the hotkey hint and the connected status line.
  // Only the *text* is re-rendered — calling applyHotkey here would re-enter registration, and at
  // startup applyI18n runs before the saved shortcut has been restored.
  renderHotkeyMsg();
  if (running) updateStatus();
}

const $ = (id) => document.getElementById(id);

// localStorage can throw (blocked site data, private profiles) — never let a preference kill init.
const store = {
  get(k) { try { return localStorage.getItem(k); } catch (_) { return null; } },
  set(k, v) { try { localStorage.setItem(k, v); } catch (_) {} },
  remove(k) { try { localStorage.removeItem(k); } catch (_) {} },
  clear() { try { localStorage.clear(); } catch (_) {} },
};

// --- Inline icons (constant markup, currentColor) ------------------------------
const svg = (p) => `<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true">${p}</svg>`;
const ICON_MIC = svg('<path d="M12 14a3 3 0 0 0 3-3V5a3 3 0 0 0-6 0v6a3 3 0 0 0 3 3zm5-3a5 5 0 0 1-10 0H5a7 7 0 0 0 6 6.92V21h2v-3.08A7 7 0 0 0 19 11h-2z"/>');
const ICON_MIC_OFF = svg('<path d="M19 11h-1.7a5.4 5.4 0 0 1-.44 2.05l1.24 1.23A6.9 6.9 0 0 0 19 11zM15 11.16V5a3 3 0 0 0-6 .18l6 5.98zM4.27 3 3 4.27l6 6V11a3 3 0 0 0 3 3 2.9 2.9 0 0 0 .66-.08l1.66 1.66A5.5 5.5 0 0 1 12 16a5 5 0 0 1-5-5H5a7 7 0 0 0 6 6.92V21h2v-3.28a6.8 6.8 0 0 0 2.55-.9L19.73 21 21 19.73 4.27 3z"/>');
const ICON_HEADPHONES = svg(`
  <path d="M12 3a9 9 0 0 0-9 9v7a2 2 0 0 0 2 2h2a1 1 0 0 0 1-1v-6a1 1 0 0 0-1-1H5v-1a7 7 0 0 1 14 0v1h-2a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2a2 2 0 0 0 2-2v-7a9 9 0 0 0-9-9z"/>
  <path class="monitor-live" d="M9 14h1.5v4H9zm2.25-3h1.5v10h-1.5zm2.25 2H15v6h-1.5z"/>
  <path class="monitor-muted" d="M9.5 12h1.8v8H9.5zm3.2 0h1.8v8h-1.8z"/>
  <path class="monitor-error" d="M10.8 9h2.4l-.3 7h-1.8zm0 9h2.4v2.4h-2.4z"/>`);
const ICON_POWER = svg('<path d="M13 3h-2v10h2V3zm4.83 2.17-1.42 1.42a7 7 0 1 1-8.83 0L6.17 5.17a9 9 0 1 0 11.66 0z"/>');


// --- State -------------------------------------------------------------------
let pageId, running = false, connecting = false;
let target = null;
let nextAttempt = 0, storageError = false;
let connectedId = null;     // phone id (discovery) of the current target, if known
let statusTimer = null, sweepTimer = null, lastPcm = 0;
let authState = null;       // "code" | "bad" | "pending" | "denied" | "busy" | null
let session = "none";       // "none" | "up" | "lost"  (from the backend "session" event)
let statusText = "", statusCls = "", statusTitle = "", statusStats = "";
let lastStats = null;
let muted = true, wasStreaming = false, triedAuto = false;
let mix = null, muteError = false, pendingOpen = null;
let monitoring = false, audioOutOk = true;
let monitorOutputOk = true, monitorInputOk = true;
let monitorActive = false, monitorCommandFailed = false;
let monitorRequest = null, monitorApplied = null, monitorCommands = Promise.resolve();
let systemOutput = null;
let recordingDevices = [];
let inputRetry = null;
let reconnectTimer = null, reconnectDelay = 1000; // backoff for auto-reconnect after a setup error
let pendingNetError = false; // a net-error that arrived while connect() was still resolving
let connectP = null;         // in-flight connect() invoke, awaited by stop() so the two never interleave
let trayState = "";
let notifyOk = false;
let hotkey = "";            // currently registered global shortcut ("" = none)
let sourcesSig = "";        // last rendered source-list signature (skip identical re-renders)
const profileCounts = { vuEvents: 0, statsEvents: 0, layoutEvents: 0 };
const phones = new Map();   // id(phone) || ip -> { ip, port, name, id, seen }
const ipSeen = new Map();   // phone id + address -> last discovery reply

function setTrayState(s) {
  if (s === trayState) return;
  trayState = s;
  invoke("set_tray_icon", { state: s }).catch(() => {});
}
async function notify(body) {
  if (!notifyOk) return;
  try { sendNotification({ title: "Micro", body }); } catch (_) {}
}
// A started worker does not yet know whether this phone allows audio.
function playBlock() {
  if (!running) return "connectForMusic";
  if (authState === "denied" || session === "mismatch") return "mixDenied";
  if (session === "lost" || reconnectTimer) return "mixLost";
  if (mix?.blocked) return "mixBlocked";
  if (pendingOpen || mix?.unmuting) return "mixUnmuting";
  return session === "up" && mix?.ready ? "" : "mixWaiting";
}

function muteAction() {
  if (!running || session !== "up" || reconnectTimer || !mix || mix.blocked ||
      (!mix.ready && !mix.unmuting) || (mix.legacy && muted)) return null;
  return { attempt: mix.attempt, revision: mix.revision, on: !!pendingOpen || mix.unmuting || !muted };
}

function renderMute(button = $("muteBtn")) {
  if (!button) return;
  const action = muteAction();
  button.disabled = !action;
  button.classList.toggle("on", muted && !!mix?.ready);
  button.innerHTML = muted ? ICON_MIC_OFF : ICON_MIC;
  const key = pendingOpen || mix?.unmuting ? "cancelUnmute" : playBlock() ||
    (mix?.legacy && muted ? "muteLegacy" : muted ? "unmute" : "mute");
  button.title = t(key);
  button.setAttribute("aria-label", button.title);
  button.setAttribute("aria-pressed", String(muted));
}

function refreshMix() {
  muted = !!playBlock() || mix?.muted !== false;
  renderMute();
  renderMonitor();
  publishQueue();
  updateStatus();
}

function acceptMute(report) {
  if (!target || target.attempt !== report?.attempt || !Number.isSafeInteger(report.revision) ||
      report.revision < 0 || (mix && report.revision < mix.revision) ||
      typeof report.muted !== "boolean" || typeof report.ready !== "boolean") return;
  if (report.revision > (mix?.revision ?? -1)) pendingOpen = null;
  mix = report;
  muteError = false;
  if (running) refreshMix();
}

async function toggleMute(action = muteAction()) {
  if (!action || !running || target?.attempt !== action.attempt) return;
  // A second press may arrive before the first IPC response. It must still be
  // able to cancel the opening request. Never display a speculative unmute.
  if (!action.on) {
    if (action.revision !== mix?.revision || !muteAction() || pendingOpen) return;
    pendingOpen = action;
    refreshMix();
  }
  try {
    acceptMute(await invoke("set_mute", action));
  } catch (error) {
    console.error("Mute command failed", error);
    if (target?.attempt === action.attempt && mix?.revision === action.revision) {
      muteError = true;
      updateStatus();
    }
  } finally {
    if (pendingOpen === action) {
      pendingOpen = null;
      refreshMix();
    }
  }
}

// The main window owns both the playback event stream and the in-memory queues.
// The editor can be destroyed at any time. It receives data only for the visible list.
const queueStorage = new QueueStorage(invoke, publishQueue);
const clipQueue = new TrackQueue(invoke, publishQueue, queueStorage);
let restored, readingMetadata = false, importIssue = "";
let imports = Promise.resolve(), picking = null;
let quitting = null;
let resetting = false;

function emitMusic(event, payload) {
  return emitTo("queue", event, payload).catch(error => {
    console.error("Music update failed", error);
    $("queueError").textContent = t("queueUnavailable");
  });
}

// Read only the visible list, in small batches off the native event loop. Header
// probes never run in a render callback, and progress carries no playlist data.
async function readDurations() {
  if (readingMetadata || !queueVisible) return;
  readingMetadata = true;
  try {
    while (queueVisible) {
      const tracks = clipQueue.tracks;
      const pending = tracks.filter(track => !track.missing && track.durationMs === undefined);
      if (!pending.length) break;
      for (let i = 0; i < pending.length && queueVisible && clipQueue.tracks === tracks; i += 12) {
        const batch = pending.slice(i, i + 12);
        const info = await invoke("track_durations", { ids: batch.map(track => track.id) });
        const times = new Map(info);
        for (const track of batch) {
          track.durationMs ??= times.get(track.id) || 0;
          if (track === clipQueue.current && !clipQueue.durationMs) clipQueue.durationMs = track.durationMs;
        }
        if (queueVisible && tracks === clipQueue.tracks) {
          await emitMusic("queue-times", batch.map(track => [track.id, track.durationMs]));
        }
      }
    }
  } catch (error) {
    console.error("Track durations unavailable", error);
  } finally {
    readingMetadata = false;
  }
}

function showProgress({ payload }) {
  if (!clipQueue.progress(payload) || !queueVisible) return;
  const { generation, positionMs, durationMs } = clipQueue;
  emitMusic("queue-progress", { generation, positionMs, durationMs });
}

function acceptDrop({ payload: token }) {
  if (quitting || resetting) return;
  const queueId = clipQueue.selectedId;
  imports = imports.then(async () => {
    try {
      const { tracks, skipped } = await invoke("import_drop", { token });
      importIssue = skipped ? "dropSkipped" : "";
      clipPickError = false;
      if (!clipQueue.add(tracks, queueId)) publishQueue();
    } catch (error) {
      console.error("Music drop failed", error);
      publishQueue("dropError");
    }
  });
}
let clipVolume = Number(store.get("clipVolume") ?? 100);
if (!Number.isInteger(clipVolume) || clipVolume < 0 || clipVolume > 100) clipVolume = 100;
let appliedVolume = clipVolume, volumeError = false, applyingVolume = false;
let pickerOpen = false, clipPickError = false, queueVisible = false;
let queueRevision = 0, accent = null;

function publishQueue(issue = "") {
  $("reset").disabled = !!quitting || resetting;
  const warning = queueStorage.issue ? t(queueStorage.issue) : "";
  if ($("storageWarning").textContent !== warning) $("storageWarning").textContent = warning;
  if (!queueVisible) return;
  const { queues, tracks, selectedId, playingId, current, generation, status, failedTrack } = clipQueue;
  emitMusic("queue-state", {
    revision: ++queueRevision, lang, accent, playBlock: playBlock(), audioOutOk, muted, pickerOpen,
    quitting: !!quitting || resetting, runId: clipQueue.runId,
    queues: queues.map(({ id, name }) => ({ id, name })),
    clipVolume, volumeError,
    tracks, selectedId, playingId, current, generation, status, failedTrack,
    paused: clipQueue.paused, adjusting: clipQueue.adjusting,
    positionMs: clipQueue.positionMs, durationMs: clipQueue.durationMs,
    pickError: clipPickError, issue: issue || importIssue, storageIssue: queueStorage.issue,
  });
  readDurations();
}

// Freeze edits while draining imports and writes. The native request ID makes a
// late reply harmless after cancellation or a reload. No timer discards edits.
function showQuit(request, busy) {
  if (quitting !== request || request.finishing) return;
  const dialog = $("quitDialog");
  const restore = queueStorage.issue === "restoreError";
  $("quitTitle").textContent = t(busy ? "savingQueues" : "quitTitle");
  $("quitMessage").textContent = t(busy ? "quitBusy" : restore ? "quitRestore" : "quitFailed");
  $("quitConnected").hidden = !running && !connecting;
  $("retrySave").hidden = busy || restore;
  $("quitDiscard").hidden = busy;
  if (!dialog.open) {
    dialog.showModal();
    invoke("ack_quit", { id: request.id, reveal: true }).catch(console.error);
  }
}

async function finishQuit(request) {
  if (!request || quitting !== request || request.finishing) return;
  request.finishing = true;
  try {
    await invoke("finish_quit", { id: request.id });
  } catch (error) {
    console.error(error);
    request.finishing = false;
    showQuit(request, false);
  }
}

async function saveBeforeQuit(request) {
  if (!request || request.busy || request.finishing) return;
  request.busy = true;
  const timer = setTimeout(() => showQuit(request, true), 500);
  if ($("quitDialog").open) showQuit(request, true);
  try {
    await Promise.all([imports, picking]);
    if (quitting !== request) return;
    if (await queueStorage.flushOnQuit(clipQueue)) return finishQuit(request);
  } catch (error) {
    console.error("Could not finish saving queues", error);
  } finally {
    clearTimeout(timer);
    request.busy = false;
  }
  showQuit(request, false);
}

async function cancelQuit() {
  if (!quitting || quitting.finishing) return;
  const { id } = quitting;
  quitting = null;
  $("quitDialog").close();
  publishQueue();
  await invoke("cancel_quit", { id }).catch(console.error);
}

async function requestQuit({ payload: id }) {
  if (quitting || !Number.isSafeInteger(id) || id < 1) return;
  if (resetting) return invoke("cancel_quit", { id }).catch(console.error);
  const request = { id };
  quitting = request;
  publishQueue();
  try {
    if (await invoke("ack_quit", { id, reveal: false })) return saveBeforeQuit(request);
  } catch (error) {
    console.error(error);
  }
  if (quitting === request) {
    quitting = null;
    publishQueue();
  }
}

// The slider is local to the music window. Keep the last accepted level here
// across window closes, without sending the entire playlist for each input.
async function setClipVolume(percent) {
  if (!Number.isInteger(percent) || percent < 0 || percent > 100) return;
  clipVolume = percent;
  if (applyingVolume) return;
  applyingVolume = true;
  try {
    // At most one native write in flight. Skip intermediate slider positions.
    do {
      const requested = clipVolume;
      try {
        await invoke("set_clip_volume", { percent: requested });
        appliedVolume = requested;
        store.set("clipVolume", String(appliedVolume));
        if (volumeError) {
          volumeError = false;
          publishQueue();
        }
      } catch (error) {
        console.error(error);
        if (requested === clipVolume) {
          clipVolume = appliedVolume;
          volumeError = true;
          publishQueue();
        }
      }
    } while (clipVolume !== appliedVolume);
  } finally {
    applyingVolume = false;
  }
}

async function openQueue() {
  const button = $("openQueue");
  if (button.disabled) return;
  button.disabled = true;
  $("queueError").textContent = "";
  try {
    restored ??= queueStorage.load(clipQueue);
    await restored;
    await invoke("open_queue", { pageId, title: t("music") });
    publishQueue();
  } catch (error) {
    console.error(error);
    $("queueError").textContent = t("queueOpenError");
  } finally {
    button.disabled = false;
  }
}

async function pickTracks(queueId) {
  if (pickerOpen) return;
  pickerOpen = true;
  clipPickError = false;
  publishQueue();
  try {
    // Bind this picker to its original destination even if a different list becomes visible.
    clipQueue.add(await invoke("pick_tracks"), queueId);
  } catch (error) {
    console.error(error);
    clipPickError = true;
  } finally {
    pickerOpen = false;
    publishQueue();
  }
}

function handleQueueCommand({ payload }) {
  if (!payload || typeof payload !== "object") return;
  const { action, queueId, id, name, destination, generation } = payload;
  if (action === "ready") {
    queueVisible = true;
    return publishQueue();
  }
  if (quitting || resetting) return publishQueue();
  if (action === "volume") return setClipVolume(payload.percent);
  importIssue = "";
  if (action === "pause" && payload.paused === true) {
    if (clipQueue.current && payload.runId === clipQueue.runId) return clipQueue.setPaused(true);
    return publishQueue();
  }
  if (action === "pause" || action === "seek") {
    if (action === "pause" && playBlock()) return publishQueue();
    if (!clipQueue.current || generation !== clipQueue.generation || clipQueue.adjusting) return publishQueue();
    if (action === "pause") return clipQueue.setPaused(payload.paused);
    return clipQueue.seek(payload.positionMs);
  }
  if (action === "select") {
    if (!clipQueue.select(queueId)) publishQueue("queueChanged");
    return;
  }
  if (action === "stop") {
    if (payload.runId === clipQueue.runId) return clipQueue.stop();
    return publishQueue();
  }
  if (queueId !== clipQueue.selectedId) return publishQueue("queueChanged");
  let accepted;
  switch (action) {
    case "add":
      if (!pickerOpen) picking = pickTracks(queueId);
      return picking;
    case "play":
      if (!playBlock() && clipQueue.tracks.some(track => track.id === id)) return clipQueue.play(id, queueId);
      break;
    case "create": accepted = clipQueue.create(name); break;
    case "rename": accepted = clipQueue.rename(queueId, name); break;
    case "delete": accepted = !pickerOpen && clipQueue.deleteQueue(queueId); break;
    case "remove": accepted = clipQueue.remove(id, queueId); break;
    case "transfer": accepted = clipQueue.transfer(id, destination, queueId); break;
    case "move":
      // Resolve both ends by id. If playback advanced during a drag, indices may have shifted.
      accepted = clipQueue.move(id, clipQueue.tracks.findIndex(track => track.id === destination), queueId);
      break;
    default: return;
  }
  if (!accepted) publishQueue("queueChanged");
}

// The headphones play either music directly or a recording of the selected virtual mic.
function updateMonitorChoices() {
  const output = $("device").value;
  const autoOption = $("monitorInput").options[0];
  if (autoOption) {
    const pair = monitorInput(output, recordingDevices);
    autoOption.text = pair ? `${t("autoInput")} · ${pair}` : t("autoInput");
  }
  for (const option of $("localOutput").options) {
    // Keep the default selectable so it follows OS changes, even when it currently conflicts.
    option.disabled = !!option.value && option.value === output;
  }
}

function currentMonitorInput() {
  return monitorInput($("device").value, recordingDevices, $("monitorInput").value);
}

// The button toggles the request. Only the local audio callback can confirm the
// input is audible. Update in place to preserve keyboard focus and the source row.
function renderMonitor() {
  const input = currentMonitorInput();
  const key = running && (monitorCommandFailed ? "monitorCommandError" : monitorProblem({
    output: $("device").value,
    local: $("localOutput").value || systemOutput,
    input, monitoring, localOk: monitorOutputOk, inputOk: monitorInputOk,
  }));
  const button = $("monitorBtn");
  const state = key ? "error" : !monitoring ? "off" : muted ? "muted" : monitorActive ? "live" : "pending";
  const label = { live: "monitorLive", pending: "monitorPending", muted: "monitorMuted" }[state];
  const status = label ? t(label) : "";
  if (button) {
    button.dataset.state = state;
    button.classList.toggle("on", state === "live");
    button.setAttribute("aria-pressed", String(monitoring));
    button.setAttribute("aria-busy", String(state === "pending"));
    button.setAttribute("aria-describedby", key ? "monitorError" : "monitorStatus");
    button.title = status || t(monitoring ? "monitorCancel" : "test");
  }
  const description = $("monitorStatus");
  if (description.textContent !== status) description.textContent = status;
  const message = $("monitorError");
  message.classList.toggle("hidden", !key);
  const text = key ? t(key) : "";
  if (message.textContent !== text) message.textContent = text;
  // Rust retries a named device. If the matching endpoint was missing at startup,
  // there is no name to retry until we enumerate recording devices again.
  if (running && monitoring && !input) {
    inputRetry ??= setTimeout(() => {
      inputRetry = null;
      listOutputs();
    }, 5000);
  } else {
    clearTimeout(inputRetry);
    inputRetry = null;
  }
}

function syncMonitor() {
  if (!running) return;
  const device = $("localOutput").value || null;
  const input = currentMonitorInput();
  const request = { on: monitoring, device, input: isPaired(device || systemOutput, input) ? null : input };
  monitorRequest = request;
  monitorCommandFailed = false;
  renderMonitor();
  // Serialize changes to the native stream. A rapid burst can supersede a queued
  // command, and a rejection must roll back to the last acknowledged request.
  monitorCommands = monitorCommands.then(async () => {
    if (!running || monitorRequest !== request) return;
    // An off/on pair may collapse into the already active route. Native code
    // keeps the stream and emits no new readiness event in that case.
    const previous = monitorApplied;
    const previousActive = monitorActive, previousInputOk = monitorInputOk;
    if (previous?.on !== request.on || previous?.device !== device || previous?.input !== request.input) {
      monitorActive = false;
      monitorInputOk = true;
      renderMonitor();
    }
    try {
      await invoke("set_monitor", request);
      if (running) monitorApplied = request;
    } catch (error) {
      console.error(error);
      if (!running) return;
      monitorActive = previousActive;
      monitorInputOk = previousInputOk;
      if (monitorRequest === request) {
        monitorRequest = null;
        monitoring = monitorApplied?.on ?? false;
        monitorCommandFailed = true;
      }
      renderMonitor();
    }
  });
}

function toggleMonitor() {
  if (!running) return;
  monitoring = !monitoring;
  syncMonitor();
}
function readGain() {
  const v = parseFloat($("gain").value);
  return isFinite(v) ? Math.max(0, Math.min(4, v)) : 1.5; // ceiling matches the slider (max=4)
}
function readBuffer() {
  // Mirror `max="40"` from index.html. The HTML attribute only styles a typed value as invalid; it
  // does not clamp it, and an out-of-range prefill reaches the audio engine as permanent silence.
  const v = Math.max(1, Math.min(40, parseInt($("buffer").value, 10) || 3));
  if ($("buffer").value !== String(v)) $("buffer").value = String(v); // show what was applied
  return v;
}

// Bind every connection event to the attempt which initiated it. The expected
// public key is independently checked in Rust before any HELO is sent.
function launchConnection() {
  mix = pendingOpen = null;
  muteError = false;
  muted = true;
  target.attempt = ++nextAttempt;
  target.device = $("device").value;
  if (running) refreshMix();
  const { host, port, expectedKey, verifyMove, attempt } = target;
  return invoke("connect", {
    pageId, target: { host, port, expectedKey, verifyMove, attempt },
    device: target.device, monitorDevice: $("localOutput").value || null,
    buffer: readBuffer(), gain: readGain(),
  });
}

// Retry network and storage errors with exponential backoff. Manual stop cancels this timer.
function scheduleReconnect() {
  if (!running || !target) return;
  clearTimeout(reconnectTimer);
  setTrayState(muted ? "muted" : "idle");
  reconnectTimer = setTimeout(doReconnect, reconnectDelay);
  reconnectDelay = nextReconnectDelay(reconnectDelay); // pure, and unit-tested in state.js
  refreshMix();
}
async function doReconnect() {
  clearTimeout(reconnectTimer);
  reconnectTimer = null;
  if (!running || !target || connectP) return;
  // Only the phone session changes. The device streams, mute and queue stay live.
  session = "none";
  authState = null;
  hideCodePrompt();
  lastPcm = 0;
  try {
    connectP = launchConnection();
    await connectP;
    connectP = null;
    if (!running) return; // stop() waits for this connection and owns the disconnect.
    syncMonitor();
    renderSources(true);
  } catch (error) {
    connectP = null;
    storageError = String(error).startsWith("storage:");
    scheduleReconnect(); // spawning the net thread failed again → keep retrying with backoff
  }
}

// The prefill is chosen when the session opens, so editing it mid-call silently does nothing.
// Rather than let the user drag it and hear no change, disable it and say why in visible text —
// a title on a disabled input is not reliably shown, and never at all to a keyboard user.
function syncBufferEnabled() {
  // The initial connect snapshots these settings on its worker. Native set_*
  // calls cannot reach an output that hasn't been created yet.
  for (const id of ["device", "refresh", "gain", "localOutput", "monitorInput", "reset"]) {
    $(id).disabled = connecting || (changingOutput && (id === "device" || id === "refresh"));
  }
  $("quitConnected").hidden = !running && !connecting;
  const el = $("buffer");
  const hint = $("bufferHint");
  if (!el) return;
  el.disabled = running || connecting;
  if (hint) {
    hint.textContent = el.disabled ? t("buffer_live") : "";
    hint.hidden = !el.disabled;
  }
}

// VAD gate is derived from RNNoise — meaningless when denoise is off.
function syncVadEnabled() {
  const on = $("denoise").checked;
  $("vad").disabled = !on;
  $("vadRow").style.opacity = on ? "" : "0.45";
}

function setStatus(text, cls, title, stats) {
  statusText = text;
  statusCls = cls || "";
  statusTitle = title || "";
  // Rendered next to the status but *outside* the live region: kbps/loss/ping change every second,
  // and announcing them on a polite live region means a screen reader reads the whole line again
  // once per second, forever, drowning out everything else the user is doing.
  statusStats = stats || "";
  updateActiveStatus();
}
// The status lives in the active device row (a live region) while connected; otherwise (errors
// before a session, e.g. an empty IP) it is shown on its own live-region line under the list.
function updateActiveStatus() {
  const el = document.querySelector(".source-btn.active .btn-status");
  const line = $("status");
  const stats = document.querySelector(".source-btn.active .btn-stats");
  if (stats) {
    stats.textContent = statusStats;
    stats.title = statusTitle;
  }
  if (el) {
    el.textContent = statusText;
    el.className = "btn-status" + (statusCls ? " " + statusCls : "");
    el.title = statusTitle;
    line.textContent = "";
    line.className = "status-line";
  } else {
    line.textContent = running ? "" : statusText;
    line.className = "status-line" + (statusCls ? " " + statusCls : "");
  }
}

// --- Sources (with TTL) ------------------------------------------------------
function addFound(ip, port, name, id) {
  // Key by the phone's identity so Wi-Fi + USB-tether IPs collapse to one entry (latest IP wins).
  const key = id || ip;
  const ex = phones.get(key);
  // While connected to this phone keep the IP actually in use (don't flip to the other interface).
  const useIp = running && target && ex && id === connectedId && ex.ip === target.host ? target.host : ip;
  // An IP can be leased to a different device. Retire the obsolete discovery
  // row, keeping the identity bound to a live session separate from discovery.
  for (const [other, phone] of phones) {
    if (other !== key && phone.ip === useIp) phones.delete(other);
  }
  // The name comes from an unauthenticated discovery reply, so it is attacker-controlled; the
  // sanitizer lives in state.js, where it is unit-tested.
  const safeName = sanitizePhoneName(name);
  if (target && id && id === connectedId) target.name = safeName;
  phones.set(key, { ip: useIp, port, name: safeName, id, seen: Date.now() });
  ipSeen.set(JSON.stringify([id, ip]), Date.now());
  renderSources();
}
function phoneName(ip) {
  if (ip === target?.host && connectedId) return target.name || phones.get(connectedId)?.name || ip;
  for (const p of phones.values()) if (p.ip === ip) return p.name;
  return ip;
}
function sweepPhones() {
  const now = Date.now();
  let changed = false;
  for (const [key, info] of phones) {
    if (now - info.seen > 15000 && !(running && connectedId === key)) {
      phones.delete(key);
      changed = true;
    }
  }
  for (const [ip, seen] of ipSeen) if (now - seen > 60000) ipSeen.delete(ip);
  if (changed) renderSources();
}

// Rebuilds the list only when something that is rendered actually changed (the discovery reply
// arrives every ~5 s per phone; the status text is updated in place, not part of the signature).
function renderSources(force) {
  const box = $("sources");
  if (!box) return;

  const entries = new Map(phones);
  const activeKey = running && target ? connectedId || target.host : null;
  if (activeKey) {
    for (const [key, info] of entries) {
      if (key !== activeKey && info.ip === target.host) entries.delete(key);
    }
    entries.set(activeKey, {
      ip: target.host, port: target.port, name: phoneName(target.host), id: connectedId,
    });
  }
  // Mute and monitor updates patch their buttons in place.
  const sig = JSON.stringify([
    [...entries.values()].map((p) => [p.id, p.ip, p.port, p.name]),
    running, connecting, target && target.host, activeKey, lang,
  ]);
  if (!force && sig === sourcesSig) return;
  sourcesSig = sig;

  // Rebuilding replaces every node, which sends focus back to <body> — a keyboard or screen-reader
  // user tabbing through the list loses their place on every state change. Remember where focus was
  // and put it back on the equivalent node afterwards.
  const focusedId = document.activeElement && box.contains(document.activeElement)
    ? document.activeElement.id || document.activeElement.dataset.focusKey || ""
    : "";

  box.innerHTML = "";
  if (entries.size === 0 && !running) {
    const ph = document.createElement("div");
    ph.className = "searching";
    ph.textContent = t("searching");
    box.appendChild(ph);
  }

  for (const [key, info] of entries) {
    const ip = info.ip;
    const active = key === activeKey;
    if (active) {
      const row = document.createElement("div");
      row.className = "source-btn active";
      const col = document.createElement("div");
      col.className = "src-info";
      const n = document.createElement("b"); n.textContent = info.name;
      const sub = document.createElement("div"); sub.className = "src-sub";
      const i = document.createElement("span"); i.textContent = ip;
      const st = document.createElement("span");
      st.className = "btn-status" + (statusCls ? " " + statusCls : "");
      st.setAttribute("role", "status");
      st.setAttribute("aria-live", "polite");
      st.textContent = statusText;
      st.title = statusTitle;
      // Telemetry lives outside the live region; see setStatus.
      // Outside the live region, but NOT aria-hidden: a screen-reader user must still be able to
      // read the connection quality on demand — they just should not have it announced at them
      // once a second.
      const stx = document.createElement("span");
      stx.className = "btn-stats";
      stx.textContent = statusStats;
      stx.title = statusTitle;
      sub.append(i, st, stx);
      col.append(n, sub);
      const muteBtn = document.createElement("button");
      muteBtn.id = "muteBtn";
      muteBtn.className = "mute-btn icon-btn";
      renderMute(muteBtn);
      // Remember the action the user actually pressed even if the phone
      // changes state between pointerdown and click.
      let pressed;
      muteBtn.addEventListener("pointerdown", () => { pressed = muteAction(); });
      muteBtn.addEventListener("pointercancel", () => { pressed = undefined; });
      muteBtn.addEventListener("keydown", event => {
        if (!event.repeat && [" ", "Enter"].includes(event.key)) pressed = muteAction();
      });
      muteBtn.addEventListener("blur", () => { pressed = undefined; });
      muteBtn.addEventListener("click", () => {
        toggleMute(pressed);
        pressed = undefined;
      });
      const testBtn = document.createElement("button");
      testBtn.id = "monitorBtn";
      testBtn.className = "mute-btn icon-btn test-btn";
      testBtn.innerHTML = ICON_HEADPHONES;
      testBtn.setAttribute("aria-label", t("test"));
      testBtn.addEventListener("click", toggleMonitor);
      const stopBtn = document.createElement("button");
      stopBtn.className = "stop-btn icon-btn";
      stopBtn.innerHTML = ICON_POWER;
      stopBtn.title = t("disconnect");
      stopBtn.setAttribute("aria-label", stopBtn.title);
      stopBtn.addEventListener("click", stop);
      muteBtn.dataset.focusKey = "mute";
      testBtn.dataset.focusKey = "monitor";
      stopBtn.dataset.focusKey = "stop";
      const btns = document.createElement("div");
      btns.className = "active-btns";
      btns.append(muteBtn, testBtn, stopBtn);
      row.append(col, btns);
      box.appendChild(row);
    } else {
      const b = document.createElement("button");
      b.className = "source-btn";
      b.dataset.focusKey = "phone:" + (info.id || ip);
      b.disabled = running || connecting;
      const n = document.createElement("b"); n.textContent = info.name;
      const i = document.createElement("span"); i.textContent = ip;
      b.append(n, i);
      b.addEventListener("click", () => connectTo(ip, info.port || DEFAULT_PORT, info.id));
      box.appendChild(b);
    }
  }

  if (running) {
    // Already connected — no point offering "connect by IP".
    $("manual").classList.add("hidden");
  } else {
    const manualBtn = document.createElement("button");
    manualBtn.className = "source-btn manual-btn";
    manualBtn.dataset.focusKey = "manual";
    manualBtn.textContent = t("connect_ip");
    manualBtn.disabled = connecting;
    manualBtn.addEventListener("click", () => {
      const m = $("manual");
      m.classList.toggle("hidden");
      if (!m.classList.contains("hidden")) $("host").focus();
    });
    box.appendChild(manualBtn);
  }
  if (focusedId) {
    const again = box.querySelector(`#${CSS.escape(focusedId)}`) ||
      box.querySelector(`[data-focus-key="${CSS.escape(focusedId)}"]`);
    if (again && !again.disabled) again.focus();
  }
  syncBufferEnabled();
  updateActiveStatus();
  renderMonitor();
}

function connectTo(host, port, id) {
  if (running || connecting) return;
  start(host, port || DEFAULT_PORT, id || null);
}

// --- Output device -----------------------------------------------------------
function fillDevices(select, names, selected, placeholder) {
  select.replaceChildren();
  if (placeholder) select.add(new Option(t(placeholder), ""));
  for (const name of names) select.add(new Option(name, name));
  if (selected && !names.includes(selected)) select.add(new Option(selected, selected));
  select.value = selected;
}

let refreshId = 0;
let changingOutput = false;
async function listOutputs() {
  const request = ++refreshId;
  const [names, inputs, currentDefault] = await Promise.all([
    invoke("list_outputs").catch(() => []),
    invoke("list_inputs").catch(() => []),
    invoke("default_output").catch(() => null),
  ]);
  if (request !== refreshId) return;
  systemOutput = currentDefault;
  recordingDevices = inputs;
  const previous = $("device").value;
  const output = chooseOutput(names, previous || store.get("outputDeviceId"));
  fillDevices($("device"), names, output, output ? null : "chooseOutput");
  if (!output) {
    $("device").options[0].disabled = true;
    $("device").options[0].dataset.i18n = "chooseOutput";
  }
  $("outputWarning").classList.toggle("hidden", !!output);
  fillDevices($("monitorInput"), inputs, store.get("monitorInput") || "", "autoInput");
  fillDevices($("localOutput"), names, store.get("localOutput") || "", "systemOutput");
  $("localOutput").options[0].dataset.i18n = "systemOutput";
  updateMonitorChoices();
  syncMonitor();
}

async function changeOutput() {
  const selector = $("device");
  const device = selector.value;
  if (connecting || changingOutput) {
    if (target?.device) selector.value = target.device;
    return;
  }
  if (!device) return;
  $("outputWarning").classList.add("hidden");
  $("routeError").textContent = "";
  if (running) {
    const owner = target;
    changingOutput = true;
    syncBufferEnabled();
    try {
      await invoke("set_output_device", { device });
      if (target === owner) owner.device = device;
    } catch (error) {
      console.error("Call output command failed", error);
      if (target === owner) {
        selector.value = owner.device;
        $("routeError").textContent = t("routeError");
      }
    } finally {
      changingOutput = false;
      syncBufferEnabled();
    }
  }
  store.set("outputDeviceId", selector.value);
  updateMonitorChoices();
  syncMonitor();
}

// --- Start / stop ------------------------------------------------------------
function hideCodePrompt() {
  $("codePrompt").classList.add("hidden");
  $("fpRow").classList.add("hidden");
  $("code").value = "";
}

async function start(host, port, id, expectedKey = null) {
  if (running || connecting) return;
  host = (host || $("host").value || "").trim();
  if (!host) { setStatus(t("err_no_ip"), "err"); return; }
  if (!$("device").value) {
    $("outputWarning").classList.remove("hidden");
    $("device").closest("details").open = true;
    $("device").focus();
    return;
  }
  port = port || DEFAULT_PORT;
  connecting = true;
  renderSources(true);

  try {
    await invoke("set_denoise", { on: $("denoise").checked });
    await invoke("set_vad", { gate: parseFloat($("vad").value) || 0 });
    await invoke("set_code", { code: "" }); // cleared; set only if the phone asks to pair
    hideCodePrompt();

    // Session state is reset BEFORE the backend starts so no early event is dropped.
    target = { host, port, expectedKey, verifyMove: false, startedAt: Date.now() };
    connectedId = id || [...phones.values()].find(p => p.ip === host)?.id || null;
    target.name = phones.get(connectedId)?.name;
    authState = null;
    session = "none";
    lastPcm = 0;
    lastStats = null;
    muted = true;
    monitoring = monitorActive = monitorCommandFailed = false;
    monitorRequest = monitorApplied = null;
    audioOutOk = true;
    monitorOutputOk = monitorInputOk = true;
    wasStreaming = false;
    pendingNetError = false;
    storageError = false;

    // Native cpal output (device by name, prefill in 10 ms frames, gain).
    connectP = launchConnection();
    await connectP;
    connectP = null;

    running = true;
    clearTimeout(reconnectTimer); reconnectTimer = null;
    reconnectDelay = 1000;
    $("manual").classList.add("hidden");
    $("vu").classList.remove("hidden");
    refreshMix();
    renderSources(true);
    syncTray();
    statusTimer = setInterval(updateStatus, 500);
    if (pendingNetError) { pendingNetError = false; scheduleReconnect(); }
  } catch (e) {
    console.error(e);
    connectP = null;
    try { await invoke("disconnect", { pageId }); } catch (_) {}
    running = false;
    target = null;
    connectedId = null;
    setStatus(String(e).startsWith("storage:") ? t("err_storage") : t("err_prefix") + (e?.message || e), "err");
  } finally {
    connecting = false;
    renderSources(true);
  }
}

async function stop() {
  if (!running) return;
  running = false;
  connecting = true; // Block a new session until its predecessor has released the devices.
  const stopped = clipQueue.stop();
  publishQueue();
  monitoring = monitorActive = monitorCommandFailed = false;
  monitorRequest = monitorApplied = null;
  renderMonitor();
  // A manual disconnect is final for this launch: the phone is still on the network, so auto-connect
  // must not undo the click a moment later. It resumes on the next app start.
  triedAuto = true;
  clearTimeout(reconnectTimer); reconnectTimer = null;
  reconnectDelay = 1000;
  pendingNetError = false;
  clearInterval(statusTimer); statusTimer = null;
  if (connectP) { try { await connectP; } catch (_) {} } // never interleave with an in-flight connect
  await Promise.all([stopped, monitorCommands]);
  try { await invoke("disconnect", { pageId }); } catch (_) {} // also stops the cpal streams
  connecting = false;
  target = null;
  connectedId = null;
  lastStats = null;
  muted = true;
  mix = pendingOpen = null;
  muteError = false;
  storageError = false;
  session = "none";
  authState = null;
  $("vu").classList.add("hidden");
  $("vubar").style.width = "0%";
  hideCodePrompt();
  invoke("set_code", { code: "" }).catch(() => {});
  if (wasStreaming) notify(t("notif_disconnected"));
  wasStreaming = false;
  setStatus("");
  setTrayState("idle");
  renderSources(true);
  syncTray();
}

function updateStatus() {
  if (!running) return;
  const now = Date.now();
  const d = deriveStatus({ audioOutOk, storageError, reconnecting: !!reconnectTimer, authState, muted,
    session, lastPcm, now, mixStatus: muteError ? "muteError" : playBlock() ||
      (mix?.legacy && muted ? "muteLegacy" : "") });
  let text = t(d.key), title = "", stats = "";
  if (d.streaming) {
    reconnectDelay = 1000; // audio is flowing → reset the reconnect backoff
    if (lastStats) {
      const e2e = latencyEstimateMs(lastStats.ping, readBuffer());
      // No leading separator: this renders as its own line under the status, not inline with it.
      stats = `${lastStats.kbps} kbps · ${lastStats.loss}% · ${lastStats.ping} ms ⇄ · ~${e2e} ms`;
      title = `${lastStats.ping} ms ${t("ping_rtt")} · ~${e2e} ms ${t("latency_est")}`;
    }
    if (!wasStreaming) {
      wasStreaming = true;
      notify(t("notif_connected") + " — " + phoneName(target.host));
    }
  }
  setStatus(text, d.cls, title, stats);
  setTrayState(d.tray);
}

// --- Tray (localized + dynamic) ----------------------------------------------
function syncTray() {
  const connectedName = running && target ? phoneName(target.host) : null;
  invoke("update_tray", {
    show: t("tray_show"),
    quit: t("tray_quit"),
    quitWarning: t("quitFallback"),
    disconnect: running ? t("disconnect") : null,
    status: connectedName,
  }).catch(() => {});
}

// --- Global mute hotkey ------------------------------------------------------
// An empty value means "no hotkey" and is persisted as such; a failed registration keeps the last
// working shortcut (field and store stay consistent with what is actually registered).
/** Re-render the hotkey hint from the *registered* shortcut. Text only — never re-registers. */
function renderHotkeyMsg() {
  const msg = $("hotkeyMsg");
  if (!msg) return;
  msg.textContent = hotkey ? t("hotkey_ok") : t("hotkey_off");
  msg.className = "hint" + (hotkey ? " ok" : "");
}

async function applyHotkey(value) {
  const want = (value || "").trim();
  if (want === hotkey) {
    renderHotkeyMsg();
    return;
  }
  const msg = $("hotkeyMsg");
  if (!want) {
    if (hotkey) { try { await unregisterShortcut(hotkey); } catch (_) {} }
    hotkey = "";
    store.set("hotkey", "");
    msg.textContent = t("hotkey_off");
    msg.className = "hint";
    return;
  }
  try {
    let down = false;
    await registerShortcut(want, event => {
      if (event.state === "Released") {
        down = false;
      } else if (event.state === "Pressed" && !down && hotkey === want) {
        down = true;
        toggleMute();
      }
    });
    if (hotkey) { try { await unregisterShortcut(hotkey); } catch (_) {} }
    hotkey = want;
    store.set("hotkey", want);
    msg.textContent = t("hotkey_ok");
    msg.className = "hint ok";
  } catch (e) {
    console.warn("shortcut", e);
    $("hotkey").value = hotkey;
    msg.textContent = t("hotkey_err");
    msg.className = "hint err";
  }
}

// --- Window geometry ---------------------------------------------------------
// Physical pixels, so restoring never depends on the DPI of whichever monitor is current.
const WIN_POS_KEY = "winPosPhys";
const MIN_WINDOW_HEIGHT = 200;

// Keep the outer window within the current monitor's work area, including its title bar.
async function windowBounds() {
  const win = getCurrentWindow();
  const monitor = await currentMonitor();
  if (!monitor) return null;
  const [inner, outer] = await Promise.all([win.innerSize(), win.outerSize()]);
  const frame = Math.max(0, outer.height - inner.height);
  const maxHeight = Math.max(1, monitor.workArea.size.height - frame);
  await win.setMaxSize(new PhysicalSize(Math.round(500 * monitor.scaleFactor), maxHeight));
  return { monitor, frame, maxHeight };
}

// Content changes resize the window; manual resizing remains possible between content changes.
async function syncHeight() {
  const measured = Math.ceil(document.querySelector(".app")?.offsetHeight || 0);
  if (!measured) return;
  try {
    const win = getCurrentWindow();
    const bounds = await windowBounds();
    if (!bounds) return;
    const { monitor, frame, maxHeight } = bounds;
    const height = Math.min(maxHeight, Math.max(MIN_WINDOW_HEIGHT * monitor.scaleFactor, measured * monitor.scaleFactor));
    const pos = await win.outerPosition();
    const top = monitor.workArea.position.y;
    const bottom = top + monitor.workArea.size.height;
    const y = Math.max(top, Math.min(pos.y, bottom - height - frame));
    if (y !== pos.y) await win.setPosition(new PhysicalPosition(pos.x, Math.round(y)));
    await win.setSize(new PhysicalSize(Math.round(500 * monitor.scaleFactor), Math.round(height)));
  } catch (e) {
    console.warn("window geometry", e);
  }
}

async function restorePosition() {
  const raw = store.get(WIN_POS_KEY);
  if (!raw) return;
  try {
    const p = JSON.parse(raw);
    // Only restore onto a monitor that exists right now. A stale position (undocked screen, or the
    // (-32000,-32000) Windows parks minimized windows at) would put the window out of reach.
    const monitors = await availableMonitors();
    if (!isOnScreen(p, monitors)) {
      console.warn("stored window position is off-screen — letting the OS place the window", p);
      store.remove(WIN_POS_KEY);
      return;
    }
    await getCurrentWindow().setPosition(new PhysicalPosition(p.x, p.y));
  } catch (e) {
    console.warn("setPosition", e);
    store.remove(WIN_POS_KEY);
  }
}

// --- Wire up -----------------------------------------------------------------
window.addEventListener("DOMContentLoaded", async () => {
  lang = loadLang();
  $("lang").value = lang;
  // A reloaded WebView has no local session or queue state. Retire the native
  // session and any previous editor before accepting callbacks or new work.
  try {
    pageId = await invoke("prepare_main");
    if (!Number.isSafeInteger(pageId) || pageId < 1) throw Error("Invalid page ID");
  } catch (error) {
    console.error(error);
    $("status").textContent = t("startupError");
    $("openQueue").disabled = true;
    return;
  }
  applyI18n();
  $("retrySave").addEventListener("click", () => saveBeforeQuit(quitting));
  $("quitCancel").addEventListener("click", cancelQuit);
  $("quitDiscard").addEventListener("click", () => finishQuit(quitting));
  $("quitDialog").addEventListener("cancel", event => {
    event.preventDefault();
    cancelQuit();
  });
  await Promise.all([
    listen("clip-started", event => clipQueue.started(event.payload)),
    listen("clip-ended", event => {
      if ((quitting || resetting) && clipQueue.isCurrent(event.payload)) return clipQueue.stop();
      return clipQueue.ended(event.payload, !playBlock());
    }),
    listen("clip-progress", showProgress, { target: "main" }),
    listen("audio-drop", acceptDrop, { target: "main" }),
    listen("queue-quit", requestQuit, { target: "main" }),
    listen("queue-command", handleQueueCommand, { target: "main" }),
    listen("queue-closed", () => { queueVisible = false; }, { target: "main" }),
  ]);
  $("openQueue").addEventListener("click", openQueue);
  setClipVolume(clipVolume);
  $("lang").addEventListener("change", () => { lang = $("lang").value; store.set("lang", lang); applyI18n(); publishQueue(); });

  // Restore saved settings (output device is restored in listOutputs).
  const sd = store.get("denoise"); if (sd !== null) $("denoise").checked = sd === "1";
  const sg = store.get("gain"); if (sg !== null) $("gain").value = sg;
  const sv = store.get("vad"); if (sv !== null) $("vad").value = sv;
  const sb = store.get("buffer"); if (sb !== null) $("buffer").value = sb;
  $("hotkey").value = store.get("hotkey") ?? DEFAULT_HOTKEY;
  $("gainval").textContent = Math.round(readGain() * 100) + "%";
  $("vadval").textContent = (parseFloat($("vad").value) || 0).toFixed(2);

  $("manualConnect").addEventListener("click", () => start($("host").value.trim(), DEFAULT_PORT, null));
  $("host").addEventListener("keydown", (e) => { if (e.key === "Enter") $("manualConnect").click(); });
  const submitCode = () => {
    const code = $("code").value.trim();
    if (!code || authState === "pending") return; // already confirmed; the phone is deciding
    invoke("set_code", { code }).catch(() => {});
    $("codePrompt").classList.add("hidden");
    authState = null;
    setStatus(t("st_connecting"));
  };
  $("codeOk").addEventListener("click", submitCode);
  $("code").addEventListener("keydown", (e) => { if (e.key === "Enter") submitCode(); });
  $("refresh").addEventListener("click", listOutputs);
  syncVadEnabled();
  $("denoise").addEventListener("change", () => {
    store.set("denoise", $("denoise").checked ? "1" : "0");
    invoke("set_denoise", { on: $("denoise").checked }).catch(() => {});
    syncVadEnabled();
  });
  $("vad").addEventListener("input", () => {
    store.set("vad", $("vad").value);
    $("vadval").textContent = (parseFloat($("vad").value) || 0).toFixed(2);
    invoke("set_vad", { gate: parseFloat($("vad").value) || 0 }).catch(() => {});
  });
  $("gain").addEventListener("input", () => {
    const g = readGain();
    store.set("gain", $("gain").value);
    $("gainval").textContent = Math.round(g * 100) + "%";
    invoke("set_gain", { gain: g }).catch(() => {}); // live, native
  });
  $("buffer").addEventListener("change", () => { readBuffer(); store.set("buffer", $("buffer").value); });
  $("device").addEventListener("change", changeOutput);
  $("monitorInput").addEventListener("change", () => {
    store.set("monitorInput", $("monitorInput").value);
    syncMonitor();
  });
  $("localOutput").addEventListener("change", () => {
    const device = $("localOutput").value;
    store.set("localOutput", device);
    syncMonitor();
  });
  $("hotkey").addEventListener("change", () => applyHotkey($("hotkey").value));
  $("reset").addEventListener("click", async () => {
    if (quitting || resetting || !confirm(t("reset_confirm"))) return;
    resetting = true;
    publishQueue();
    // Drain in-flight imports and writes before the native transaction moves the profile.
    // On success the process restarts. On failure keep the current preferences and queues.
    let previous;
    try {
      await stop();
      triedAuto = true;
      connecting = true;
      renderSources(true);
      await Promise.all([imports, picking]);
      await queueStorage.flush();
      previous = Object.entries(localStorage);
      store.clear();
      await invoke("reset", { pageId });
    } catch (error) {
      console.error(error);
      for (const [k, v] of previous || []) store.set(k, v);
      connecting = false;
      setStatus(t("err_reset"), "err");
      renderSources(true);
      resetting = false;
      publishQueue();
      invoke("start_discovery", { pageId }).catch(console.error);
    }
  });

  // Autostart toggle.
  try { $("autostart").checked = await autoIsEnabled(); } catch (_) {}
  $("autostart").addEventListener("change", async () => {
    const box = $("autostart");
    box.disabled = true;
    $("autostartError").textContent = "";
    try {
      box.checked ? await autoEnable() : await autoDisable();
    } catch (e) {
      console.warn(e);
      box.checked = await autoIsEnabled().catch(() => !box.checked);
      $("autostartError").textContent = t("autostartError");
    } finally {
      box.disabled = false;
    }
  });

  // Backend events — registered together (one round-trip each, in parallel) before anything that
  // could emit, so nothing is missed at startup. Session-scoped events gate on `target`, which is
  // set before the connect() invoke, so nothing that happens during the invoke is dropped either.
  await Promise.all([
    listen("vu", (e) => {
      profileCounts.vuEvents++;
      if (!running) return;
      if (e.payload.active) lastPcm = Date.now();
      // sqrt curve: full scale at peak=1 (no early clip), quiet signals stay visible.
      const peak = Math.min(1, Math.max(0, e.payload.peak || 0));
      $("vubar").style.width = Math.round(Math.sqrt(peak) * 100) + "%";
    }),
    listen("default-output", (e) => {
      systemOutput = e.payload;
      updateMonitorChoices();
      syncMonitor();
    }),
    listen("monitor-output-ok", (e) => {
      monitorOutputOk = !!e.payload;
      if (!monitorOutputOk) monitorActive = false;
      renderMonitor();
    }),
    listen("monitor-input-ok", (e) => {
      // An off/on pair can be coalesced while set_monitor is in flight.
      // Keep native observations even when the button is temporarily off.
      if (!running) return;
      monitorInputOk = !!e.payload;
      if (!monitorInputOk) monitorActive = false;
      if (monitoring) renderMonitor();
    }),
    listen("monitor-active", (e) => {
      if (!running) return;
      monitorActive = e.payload === true;
      if (monitoring) renderMonitor();
    }),
    listen("audio-output", (e) => {
      if (audioOutOk === !!e.payload) return;
      audioOutOk = !!e.payload;
      publishQueue();
      updateStatus();
    }),
    listen("stats", (e) => {
      profileCounts.statsEvents++;
      lastStats = { kbps: e.payload.kbps, loss: (e.payload.loss * 100).toFixed(1), ping: e.payload.ping };
    }),
    listen("session", (e) => {
      const event = e.payload;
      if (!target || target.attempt !== event.attempt) return;
      storageError = false;
      if (event.status === "up") {
        const verified = verifiedPhone(target, connectedId, event);
        if (!verified) return;
        target.expectedKey = verified.key;
        target.verifyMove = false;
        store.set("lastPhone", JSON.stringify(verified));
        store.remove("lastHost");
        session = "up";
        authState = null;
        reconnectDelay = 1000;
        hideCodePrompt();
      } else {
        session = event.status === "connecting" ? "none" : event.status;
        pendingOpen = null;
        if (mix) mix = { ...mix, muted: true, ready: false, blocked: false, unmuting: false };
        muteError = false;
        lastPcm = 0;
        if (session === "mismatch") hideCodePrompt();
      }
      refreshMix();
    }),
    listen("auth", (e) => {
      if (!target) return;
      target.lastAuthAt = Date.now();
      authState = reduceAuth(authState, e.payload);
      if (authState === "pending") hideCodePrompt(); // code accepted here; the phone decides now
      refreshMix();
    }),
    // SAS pairing: the phone revealed its key → ask the user for the code shown on the phone. The
    // backend refreshes this on a repeated PS. A wrong code starts a new round (sas-bad).
    // It can never arrive while the backend is still awaiting Allow (it stops sending PC then), so a
    // sas-needed always supersedes "pending" — e.g. after the 20 s PK timeout restarted the round.
    listen("sas-needed", (e) => {
      if (!target) return;
      target.lastAuthAt = Date.now();
      const prompt = $("codePrompt");
      const fp = $("fpName"), fpRow = $("fpRow");
      if (e && e.payload) { fp.textContent = String(e.payload); fpRow.classList.remove("hidden"); }
      if (prompt.classList.contains("hidden")) {
        prompt.classList.remove("hidden");
        $("code").focus();
      }
      if (authState !== "bad") authState = "code";
    }),
    listen("sas-expired", (e) => {
      if (!target || target.attempt !== e.payload) return;
      hideCodePrompt();
      authState = null;
      updateStatus();
    }),
    listen("sas-bad", () => {
      if (!target) return;
      target.lastAuthAt = Date.now();
      $("code").value = "";
      authState = "bad"; // sticky "wrong code" until the user types again
      $("codePrompt").classList.remove("hidden");
      $("code").focus();
      updateStatus();
    }),
    listen("device-found", (e) => {
      const d = e.payload;
      addFound(d.ip, d.port, d.name, d.id);
      if (!running && !connecting && !triedAuto && $("device").value) {
        const expected = autoPhoneKey(readLastPhone(store.get("lastPhone")), d);
        if (expected) {
          triedAuto = true;
          start(d.ip, d.port, d.id, expected);
          return;
        }
      }
      if (target && !connectedId && d.id && d.ip === target.host) {
        connectedId = d.id;
        target.name = phones.get(d.id)?.name;
        renderSources();
        if (session === "up") {
          store.set("lastPhone", JSON.stringify({ host: target.host, id: connectedId, key: target.expectedKey }));
        }
      }
      // The phone moved to another IP (DHCP / interface change) while our session is dead → follow it.
      const now = Date.now();
      if (target && shouldFollowIp({
        running, session, connectedId, foundId: d.id, foundIp: d.ip, targetHost: target.host,
        targetLastSeen: ipSeen.get(JSON.stringify([connectedId, target.host])),
        startedAt: target.startedAt, now, reconnecting: !!connectP, authState, lastAuthAt: target.lastAuthAt,
      })) {
        const ex = phones.get(d.id || d.ip);
        if (ex) ex.ip = d.ip; // keep the row's name; drop the stale address
        target = { ...target, host: d.ip, port: d.port || DEFAULT_PORT, startedAt: now, verifyMove: !target.expectedKey };
        renderSources(true);
        doReconnect();
      }
    }),
    listen("net-error", (e) => {
      if (!target || target.attempt !== e.payload.attempt) return;
      storageError = e.payload.storage;
      console.warn("net-error:", e.payload);
      if (!running) pendingNetError = true; // connect() is still resolving → start() will schedule it
      else scheduleReconnect();
    }),
    listen("remote-mute", e => acceptMute(e.payload)),
    listen("tray-action", (e) => { if (e.payload === "disconnect") stop(); }),
  ]);

  // System accent (Windows); theme follows the OS via CSS.
  invoke("get_accent").then(value => {
    if (!value) return;
    accent = value;
    setAccent(accent);
    publishQueue();
  }).catch(console.error);

  await listOutputs();
  invoke("start_discovery", { pageId }).catch(() => {});
  syncTray();

  // Geometry + housekeeping.
  await restorePosition();
  const win = getCurrentWindow();
  let posTimer = null;
  win.onMoved(({ payload }) => {
    clearTimeout(posTimer);
    // Minimizing fires onMoved with the (-32000,-32000) parking spot, and hiding to the tray can
    // report junk too — persist a position only while the window is really on a monitor.
    posTimer = setTimeout(async () => {
      try {
        if (await win.isMinimized()) return;
        await windowBounds();
        const pos = { x: payload.x, y: payload.y };
        if (!isOnScreen(pos, await availableMonitors())) return;
        store.set(WIN_POS_KEY, JSON.stringify(pos));
      } catch (_) {}
    }, 250);
  }).catch(() => {});
  // One-off cleanup of the pre-1.0 logical-pixel key (it could hold a minimized window's position).
  store.remove("winPos");
  new ResizeObserver(() => { profileCounts.layoutEvents++; syncHeight(); }).observe(document.querySelector(".app"));
  syncHeight();
  sweepTimer = setInterval(sweepPhones, 5000);
  const profile = () => invoke("memory_profile", { sample: {
    ...profileCounts, domNodes: document.querySelectorAll("*").length, hidden: document.hidden, running
  } });
  profile().then((enabled) => {
    if (enabled) {
      const timer = setInterval(() => profile().catch((e) => { clearInterval(timer); console.error("memory profile:", e); }), 30000);
    }
  }).catch((e) => console.error("memory profile:", e));

  // Non-critical extras last: they may pop OS dialogs and must not delay discovery.
  applyHotkey($("hotkey").value);
  try {
    notifyOk = await isPermissionGranted();
    if (!notifyOk) notifyOk = (await requestPermission()) === "granted";
  } catch (_) {}
});
