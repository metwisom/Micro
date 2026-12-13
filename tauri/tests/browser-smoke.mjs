// Run from tauri/ after npm run build. Chrome uses a fresh temporary profile.
// The two built pages run with simulated IPC. Pointer capture and animation
// frames are controlled explicitly in the drag tests under Chrome's virtual clock.
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { extname, join } from "node:path";
import { promisify } from "node:util";

function simulate() {
  const results = [], history = [], listeners = new Map();
  const devices = ["Speakers", "Headphones"];
  const droppedName = "Лето & 東京 🎧 — 50% #1.wav";
  let savedQueues = null;
  let suspend = false, resume, frame, loaded, picked = 0, rejectVolume = false, longQueue = false;
  let rejectMove = false, rejectMonitor = false;
  let delayMonitor = false, finishMonitor;
  let holdStop = false, deliverStop, failWrite = false, delayWrite = false, releaseWrite;
  let rejectOutput = false;
  let muteReply, muteRevision = 0;
  function openQueue(title) {
    if (!frame) {
      frame = document.createElement("iframe");
      frame.style.cssText = "position:fixed;inset:0;width:500px;height:720px;border:0";
      loaded = new Promise(resolve => { frame.onload = resolve; });
      frame.src = "/queue.html";
      document.body.append(frame);
    }
    frame.title = title;
    frame.hidden = false;
  }
  function closeQueue() {
    listeners.delete("queue");
    frame?.remove();
    frame = null;
    event("queue-closed", null);
  }
  function install(view, label) {
    const callbacks = [], events = new Map();
    listeners.set(label, events);
    view.onerror = message => { document.title = "ERROR " + label + " " + message; };
    view.onunhandledrejection = e => { document.title = "ERROR " + label + " " + e.reason; };
    view.__TAURI_INTERNALS__ = {
      transformCallback(fn) { return callbacks.push(fn) - 1; },
      metadata: { currentWindow: { label }, currentWebview: { label, windowLabel: label } },
      async invoke(cmd, args = {}) {
        history.push([cmd, args]);
        if (cmd === "plugin:event|listen") {
          if (args.target?.label && args.target.label !== label) throw Error("Wrong target for " + args.event);
          events.set(args.event, callbacks[args.handler]);
          return args.handler;
        }
        if (cmd === "plugin:event|emit_to") {
          if (rejectMove && args.payload?.action === "move") throw Error("Move not delivered");
          const receive = listeners.get(args.target.label)?.get(args.event);
          // A real IPC hop is asynchronous and cannot share mutable queue objects.
          const payload = structuredClone(args.payload);
          if (holdStop && payload?.action === "stop") {
            holdStop = false;
            deliverStop = () => receive({ event: args.event, payload });
          } else if (receive) queueMicrotask(() => receive({ event: args.event, payload }));
          return;
        }
        if (["start_discovery", "open_queue", "connect", "disconnect", "reset"].includes(cmd) && args.pageId !== 1)
          throw Error("Missing main page ID for " + cmd);
        if (cmd === "open_queue") return openQueue(args.title);
        if (cmd === "prepare_main") return 1;
        if (cmd === "ack_quit") return true;
        if (cmd === "set_mute") return muteReply;
        if (cmd === "plugin:window|set_title" && args.label === "queue") {
          if (frame) frame.title = args.value;
          return;
        }
        if (cmd === "plugin:window|close" && args.label === "queue") return closeQueue();
        if (cmd === "list_outputs") return devices;
        if (cmd === "list_inputs") return ["CABLE-A Output", "CABLE-B Output"];
        if (cmd === "default_output") return "Headphones";
        if (cmd === "set_output_device" && rejectOutput) throw Error("IPC unavailable");
        if (cmd === "set_monitor" && rejectMonitor) throw Error("Monitor command not delivered");
        if (cmd === "set_monitor" && args.on && delayMonitor) {
          delayMonitor = false;
          await new Promise(resolve => { finishMonitor = resolve; });
        }
        if (cmd === "set_clip_volume" && rejectVolume) throw Error("Volume unavailable");
        if (cmd === "load_queues") return null;
        if (cmd === "save_queues") {
          if (delayWrite) await new Promise(resolve => { releaseWrite = resolve; });
          if (failWrite) throw Error("Disk unavailable");
          savedQueues = structuredClone(args.snapshot);
          return;
        }
        if (cmd === "track_durations") return args.ids.map(id => [id, 120000]);
        if (cmd === "import_drop") {
          if (args.token !== 73 || Object.keys(args).length !== 1) throw Error("Unexpected drop token");
          return { tracks: [{ id: 7, name: droppedName }], skipped: 1 };
        }
        if (cmd === "pick_tracks" && longQueue) {
          return Array.from({ length: 60 }, (_, i) => ({ id: i + 10, name: "Track " + i + ".wav" }));
        }
        if (cmd === "pick_tracks") return picked++ ? [{ id: 4, name: "four.ogg" }] : [
          { id: 1, name: "one.wav" }, { id: 2, name: "x".repeat(155) + ".mp3" }, { id: 3, name: "three.flac" },
        ];
        if (cmd === "connect" && suspend) await new Promise(resolve => { resume = resolve; });
        return null;
      },
    };
    Object.defineProperty(view, "Notification", { value: { permission: "denied" } });
  }
  install(window, "main");
  window.installQueue = view => install(view, "queue");
  const $ = id => document.getElementById(id);
  const q = id => frame.contentDocument.getElementById(id);
  const rows = () => [...q("clipQueue").querySelectorAll("li[data-id]")];
  const order = () => rows().map(row => row.dataset.id).join(",");
  const playingTitle = () => q("transportTitle").textContent;
  const playingLabel = () => q("transportLabel").textContent;
  const transportLabel = () => q("transport").getAttribute("aria-label");
  const savedSelection = () => savedQueues?.queues.find(item => item.id === savedQueues.selectedId);
  const event = (name, payload) => listeners.get("main").get(name)({ payload });
  const wait = (ms = 25) => new Promise(resolve => setTimeout(resolve, ms));
  const all = cmd => history.filter(([n]) => n === cmd).map(([, args]) => args);
  const last = cmd => all(cmd).at(-1);
  const hidden = id => $(id).classList.contains("hidden");
  const check = (ok, label) => {
    if (!ok) throw Error(label);
    results.push(label);
  };
  async function showQueue() {
    const calls = all("open_queue").length;
    $("openQueue").click();
    await wait();
    check(all("open_queue").length === calls + 1 && last("open_queue")?.title && frame, "open-queue");
    await loaded;
    await wait();
    check(frame.contentWindow.location.pathname === "/queue.html" && q("queueSelect")?.options.length, "queue-ready");
  }
  async function action(id, name) {
    const row = rows().find(row => row.dataset.id === String(id));
    const button = row?.querySelector('[data-action="' + name + '"]');
    if (!button || button.disabled) throw Error("unavailable " + name + " for " + id);
    button.click();
    await wait();
  }
  function change(id, value, type = "change") {
    const input = q(id);
    input.value = value;
    input.dispatchEvent(new frame.contentWindow.Event(type, { bubbles: true }));
  }
  function escape() {
    frame.contentDocument.dispatchEvent(new frame.contentWindow.KeyboardEvent("keydown", {
      key: "Escape", bubbles: true, cancelable: true,
    }));
  }
  const disconnect = () => event("net-error", { attempt: last("connect").target.attempt, storage: false });
  const report = (muted, extra = {}) => event("remote-mute", {
    attempt: last("connect").target.attempt, revision: ++muteRevision, muted, ready: true,
    blocked: false, legacy: false, unmuting: false, ...extra,
  });
  const shortcutState = state => last("plugin:global-shortcut|register").handler.onmessage({ state });

  async function run() {
    const reduced = new URLSearchParams(location.search).has("reduce");
    if (reduced) check(matchMedia("(prefers-reduced-motion: reduce)").matches, "forced-reduced-motion");
    $("lang").value = "ru";
    $("lang").dispatchEvent(new Event("change"));
    check($("openQueue").textContent.trim() === "Музыка" && $("openQueue").offsetWidth > 0
      && !document.querySelector("#clipControls, #clipStatus, #clipPlay, #clipStop, #clipVolume, #transport"), "music-button");
    await showQueue();
    check(frame.title === "Музыка" && q("queueDelete").disabled && q("transport").disabled && q("stopTrack").disabled
      && q("transport").offsetWidth > 0 && q("clipVolume").offsetWidth > 0, "initial-empty");
    check(all("load_queues").length === 1 && !last("play_clip"), "restore-without-playing");
    q("clipAdd").click();
    await wait();
    check(order() === "1,2,3" && rows().every(row => row.querySelector(".clip-track").disabled)
      && q("transport").disabled && !last("play_clip"), "prepare-offline");
    check(savedSelection()?.tracks.join(",") === "1,2,3" && savedQueues.queues.length === 1, "save-offline");
    check(last("track_durations")?.ids.join(",") === "1,2,3"
      && rows().every(row => row.querySelector(".track-time").textContent === "2:00"), "queue-durations");
    check(playingLabel().includes("телефон"), "connect-hint");
    $("lang").value = "en";
    $("lang").dispatchEvent(new Event("change"));
    await wait();
    check(frame.title === "Music" && $("openQueue").textContent.trim() === "Music"
      && q("queueSelect").selectedOptions[0].textContent === "Main", "localize");
    $("lang").value = "ru";
    $("lang").dispatchEvent(new Event("change"));
    await wait();
    check(q("queueSelect").selectedOptions[0].textContent === "Основная", "localize-back");
    closeQueue();
    $("host").value = "192.0.2.1";
    $("manualConnect").click();
    await wait();
    check(!last("connect") && !hidden("outputWarning"), "no-speakers");
    devices.splice(0, devices.length, "CABLE-B Input", "Headphones", "CABLE-A Input");
    $("refresh").click();
    await wait();
    suspend = true;
    $("manualConnect").click();
    await wait();
    check(resume && $("device").disabled && $("refresh").disabled && $("gain").disabled
      && $("localOutput").disabled && $("monitorInput").disabled, "route-locked-during-connect");
    $("device").value = "CABLE-A Input";
    $("device").dispatchEvent(new Event("change"));
    suspend = false;
    resume();
    resume = null;
    await wait();
    check(last("connect")?.device === "CABLE-B Input" && last("connect").pageId === 1
      && $("device").value === last("connect").device && !$("device").disabled
      && !localStorage.outputDeviceId && $("openQueue").offsetWidth > 0, "connect");
    rejectOutput = true;
    $("device").value = "CABLE-A Input";
    $("device").dispatchEvent(new Event("change"));
    await wait();
    check($("routeError").textContent && $("device").value === "CABLE-B Input" &&
      localStorage.outputDeviceId === "CABLE-B Input", "route-failure-reverts");
    rejectOutput = false;
    for (const device of ["CABLE-A Input", "CABLE-B Input"]) {
      $("device").value = device;
      $("device").dispatchEvent(new Event("change"));
      await wait();
      check(!$("routeError").textContent && last("set_output_device").device === device &&
        localStorage.outputDeviceId === device && !$("device").disabled, "route-recovery");
    }

    const initial = last("connect").target;
    const phone = { id: "phone", name: "Phone", ip: initial.host, port: initial.port };
    event("device-found", phone);
    event("device-found", { ...phone, id: "phoneB", name: "Other" });
    check(document.querySelectorAll("#muteBtn").length === 1 &&
      document.querySelector(".source-btn.active b").textContent === phone.name, "one-active-phone-per-ip");
    event("device-found", phone);
    event("auth", "AUTH:DENIED");
    await showQueue();
    check(q("transport").disabled && rows().every(row => row.querySelector(".clip-track").disabled)
      && playingLabel().includes("отклонил") && $("muteBtn").disabled, "blocked-while-denied");
    await event("queue-command", { action: "play", id: 1, queueId: 1 });
    check(!last("play_clip"), "reject-unconfirmed-play-command");
    closeQueue();
    event("sas-needed", "device");
    $("code").value = "2345";
    event("sas-expired", initial.attempt - 1);
    check($("code").value === "2345", "stale-expiry");
    event("sas-expired", initial.attempt);
    check(!$("code").value && hidden("codePrompt"), "expired");
    const now = Date.now;
    const moved = { ...phone, ip: "192.0.2.2" };
    Date.now = () => now() + 21000;
    event("device-found", moved);
    await wait();
    const first = last("connect").target;
    check(first.host === moved.ip && first.verifyMove && !first.expectedKey, "move-before-pairing");
    const key = "A".repeat(43) + "=";
    event("session", { status: "up", attempt: first.attempt, key });
    await wait();
    check(JSON.parse(localStorage.lastPhone)?.key === key, "verified");

    await showQueue();
    check(q("transport").disabled && $("muteBtn").disabled &&
      playingLabel().includes("Проверяем") && playingLabel() === document.querySelector(".btn-status").textContent,
      "await-confirmed-mute");
    report(false, { attempt: initial.attempt });
    await wait();
    check($("muteBtn").disabled && q("transport").disabled, "ignore-previous-worker-mute");
    report(true, { ready: false, blocked: true });
    await wait();
    check($("muteBtn").disabled && q("transport").disabled && playingLabel().includes("заблокирован"),
      "mute-storage-block");
    report(true, { legacy: true });
    check($("muteBtn").disabled && $("muteBtn").title.includes("телефоне"), "legacy-unmute-by-phone");
    shortcutState("Pressed");
    shortcutState("Released");
    check(!last("set_mute"), "legacy-shortcut-cannot-unmute");
    report(false, { legacy: true });
    muteReply = { ...last("connect").target, revision: ++muteRevision, muted: true, ready: true, legacy: true };
    shortcutState("Pressed");
    shortcutState("Released");
    await wait();
    check(last("set_mute")?.on && $("muteBtn").disabled, "legacy-shortcut-can-mute");
    report(true);
    await wait();
    check(!$("muteBtn").disabled && playingLabel() === "Звук выключен", "honor-restored-mute");
    muteReply = { attempt: first.attempt, revision: muteRevision + 1, ready: false, muted: true, unmuting: true };
    $("muteBtn").click();
    await wait();
    check(last("set_mute")?.on === false && last("set_mute").attempt === first.attempt &&
      last("set_mute").revision === muteRevision && !$("muteBtn").disabled && q("transport").disabled,
      "unmute-waits-for-confirmation");
    muteRevision++;
    const release = Promise.withResolvers();
    muteReply = release.promise;
    $("muteBtn").click();
    check(last("set_mute").on === true && last("set_mute").revision === muteRevision, "cancel-unmute");
    report(true);
    release.resolve({ attempt: first.attempt, revision: muteRevision - 1, ready: true, muted: false });
    await wait();
    check($("muteBtn").getAttribute("aria-pressed") === "true", "ignore-delayed-unmute");
    const opening = Promise.withResolvers();
    muteReply = opening.promise;
    const countBefore = all("set_mute").length;
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    shortcutState("Pressed");
    shortcutState("Pressed");
    shortcutState("Released");
    check(all("set_mute").length === countBefore + 1 && !last("set_mute").on
      && $("muteBtn").title.includes("Оставить"), "background-shortcut-no-repeat");
    const staleRevision = muteRevision;
    muteReply = { attempt: first.attempt, revision: staleRevision + 2, muted: true, ready: true };
    shortcutState("Pressed");
    shortcutState("Released");
    delete document.hidden;
    await wait();
    opening.resolve({ attempt: first.attempt, revision: staleRevision + 1, muted: true, ready: false, unmuting: true });
    await wait();
    check(all("set_mute").length === countBefore + 2 && last("set_mute").on
      && last("set_mute").revision === staleRevision && $("muteBtn").title === "Включить звук",
      "background-shortcut-cancels-before-ipc");
    muteRevision = staleRevision + 2;
    $("muteBtn").dispatchEvent(new PointerEvent("pointerdown"));
    report(false);
    $("muteBtn").click();
    check(all("set_mute").length === countBefore + 2, "stale-pointer-cannot-unmute");
    $("muteBtn").dispatchEvent(new PointerEvent("pointerdown"));
    report(true);
    muteReply = { attempt: first.attempt, revision: ++muteRevision, muted: true, ready: true };
    $("muteBtn").click();
    await wait();
    check(last("set_mute").on && last("set_mute").revision === muteRevision - 2,
      "stale-mute-pointer-still-mutes");
    report(false);
    await wait();
    const primary = q("queueSelect").value;
    check(!q("transport").disabled && transportLabel() === "Воспроизвести" && q("stopTrack").disabled
      && !$("clipQueue"), "separate-queue");
    check(order() === "1,2,3" && playingTitle() === "one.wav" && all("pick_tracks").length === 1, "picker");
    frame.style.width = "420px";
    frame.style.height = "370px";
    const fits = el => el.scrollWidth <= el.clientWidth + 1;
    check(fits(q("queueEditor")) && fits(q("clipQueue")) && rows().every(fits), "min-width");
    check(rows().every(row => [...row.querySelectorAll(".track-actions button")]
      .map(button => button.dataset.action).join(",") === "transfer,remove"), "no-sort-buttons");
    const shortcut = async (row, key) => {
      const button = row.querySelector(".clip-track");
      button.focus();
      button.dispatchEvent(new frame.contentWindow.KeyboardEvent("keydown", {
        key, altKey: key.startsWith("Arrow"), bubbles: true, cancelable: true,
      }));
      await wait();
    };
    await shortcut(rows()[2], "ArrowUp");
    check(order() === "1,2,3", "no-alt-up");
    await shortcut(rows()[1], "ArrowDown");
    check(order() === "1,2,3" && !all("plugin:event|emit_to").some(args => args.payload?.action === "move"), "no-alt-down");
    // Synthetic events do not own an OS pointer. Keep layout and the actual drop handler.
    const pane = q("clipQueue");
    pane.setPointerCapture = () => {};
    function pointer(target, type, dx = 0, dy = 0) {
      const box = target.getBoundingClientRect();
      target.dispatchEvent(new frame.contentWindow.PointerEvent(type, {
        pointerId: 7, isPrimary: true, bubbles: true, buttons: type === "pointerup" ? 0 : 1,
        clientX: box.left + box.width / 2 + dx, clientY: box.top + box.height / 2 + dy,
      }));
    }
    // Keep all three rows fully in view, away from the autoscroll edges.
    frame.style.height = "600px";
    const handle = rows()[2].querySelector(".handle");
    const start = handle.getBoundingClientRect();
    pointer(handle, "pointerdown");
    pointer(handle, "pointermove", 4, -40);
    check(order() === "1,3,2", "preview-slot");
    const motion = !frame.contentWindow.matchMedia("(prefers-reduced-motion: reduce)").matches;
    check(rows()[2].querySelector(".track-body").getAnimations().some(animation =>
      animation.effect.getKeyframes().some(key => key.transform)) === motion, "neighbour-animation");
    const floating = pane.querySelector("li.drag-source > .track-body");
    const movedHandle = floating?.querySelector(".handle").getBoundingClientRect();
    check(floating?.textContent.includes("three.flac") && frame.contentWindow.getComputedStyle(floating).position === "fixed"
      && Math.abs(movedHandle.left - start.left - 4) <= 1 && Math.abs(movedHandle.top - start.top + 40) <= 1, "drag-follows-pointer");
    escape();
    await wait();
    check(frame && order() === "1,2,3" && !pane.querySelector(".drag-source")
      && !pane.classList.contains("dragging") && !last("play_clip"), "cancel-drag");
    rejectMove = true;
    pointer(rows()[0].querySelector(".handle"), "pointerdown");
    pointer(rows()[2], "pointerup");
    await wait();
    rejectMove = false;
    check(order() === "1,2,3" && !pane.querySelector(".drag-source") && q("queueMessage").textContent, "move-rollback");
    pointer(rows()[2].querySelector(".handle"), "pointerdown");
    pointer(rows()[0], "pointerup");
    await wait();
    check(order() === "3,1,2", "quick-drop");
    // Virtual time does not guarantee a compositor frame between successive drags.
    for (const animation of pane.getAnimations({ subtree: true })) animation.finish();
    pointer(rows()[0].querySelector(".handle"), "pointerdown");
    pointer(rows()[2], "pointerup");
    await wait();
    delete pane.setPointerCapture;
    check(order() === "1,2,3" && !q("queueMessage").textContent, "drag-back-down");
    rows()[1].querySelector(".clip-track").click();
    await wait();
    const original = last("play_clip");
    check(original?.id === 2 && !Object.hasOwn(original, "samples") && q("seekTrack").disabled, "select");
    event("clip-started", original);
    await wait();
    const track = playingTitle(), status = playingLabel();
    check(track.endsWith(".mp3") && status && transportLabel() === "Пауза"
      && !q("stopTrack").disabled && q("stopTrack").getAttribute("aria-label") === "Стоп", "started");
    const durationMs = 3661000;
    const trackRow = rows()[0], writesBeforeProgress = all("save_queues").length;
    event("clip-progress", { ...original, positionMs: 65000, durationMs });
    await wait();
    check(q("positionTime").textContent === "1:05" && q("durationTime").textContent === "1:01:01"
      && !q("seekTrack").disabled && q("seekTrack").valueAsNumber === 65000
      && Number(q("seekTrack").max) === durationMs, "progress-and-duration");
    check(rows()[0] === trackRow && all("save_queues").length === writesBeforeProgress, "progress-no-rebuild-or-save");
    q("transport").click();
    await wait();
    const pause = last("pause_clip");
    check(pause?.id === original.id && pause.generation === original.generation && pause.paused
      && transportLabel() === "Продолжить" && !q("seekTrack").disabled && !last("stop_clip"), "pause");
    const targetMs = 37200;
    change("seekTrack", String(targetMs), "input");
    await wait();
    check(!last("seek_clip") && q("positionTime").textContent === "0:37", "seek-preview");
    change("seekTrack", String(targetMs));
    await wait();
    const seek = last("seek_clip");
    check(seek?.id === original.id && seek.generation === original.generation && seek.nextGeneration > seek.generation
      && seek.positionMs === targetMs && seek.paused && transportLabel() === "Продолжить", "seek-while-paused");
    const p = { id: original.id, generation: seek.nextGeneration };
    event("clip-progress", { ...original, positionMs: 77000, durationMs });
    event("clip-ended", { ...original, failed: false });
    await wait();
    check(q("seekTrack").valueAsNumber === targetMs && order() === "2,1,3"
      && transportLabel() === "Продолжить" && !last("remove_track"), "ignore-pre-seek-events");
    q("transport").click();
    await wait();
    const unpause = last("pause_clip");
    check(unpause.id === p.id && unpause.generation === p.generation && unpause.paused === false
      && all("play_clip").length === 1 && transportLabel() === "Пауза", "continue-from-seek");
    event("clip-started", p);
    event("clip-progress", { ...p, positionMs: 38000, durationMs });
    await wait();
    check(q("positionTime").textContent === "0:38" && playingLabel() === status, "progress-after-seek");
    change("seekTrack", "99500", "input");
    event("clip-progress", { ...p, positionMs: 38500, durationMs });
    await wait();
    check(q("positionTime").textContent === "1:39", "preview-survives-progress");
    q("seekTrack").dispatchEvent(new frame.contentWindow.KeyboardEvent("keydown", {
      key: "Escape", bubbles: true, cancelable: true,
    }));
    await wait();
    check(frame && q("seekTrack").valueAsNumber === 38500 && all("seek_clip").length === 1, "cancel-seek-preview");
    await shortcut(rows()[0], "Delete");
    check(order() === "2,1,3" && !last("remove_track") && !last("stop_clip"), "protect-current");
    check(fits(q("queueEditor")) && fits(q("transport").parentElement) && fits($("openQueue")), "width");
    q("queueNew").click();
    change("queueName", "Encore", "input");
    q("saveQueue").click();
    await wait();
    const select = q("queueSelect");
    const secondary = select.value;
    check(select.options.length === 2 && select.value !== primary &&
      select.selectedOptions[0].textContent.includes("Encore") && !order(), "new-queue");
    q("clipAdd").click();
    await wait();
    check(order() === "4" && playingTitle() === track && playingLabel() === status
      && !q("transport").disabled && transportLabel() === "Пауза" && !q("stopTrack").disabled, "edit-while-playing");
    await action(4, "transfer");
    change("transferSelect", primary);
    q("confirmTransfer").click();
    await wait();
    check(!order() && !last("remove_track"), "transfer-source");
    q("queueRename").click();
    change("queueName", " Основная ", "input");
    q("saveQueue").click();
    await wait();
    check(q("nameDialog").open && q("nameError").textContent, "duplicate-name");
    change("queueName", "Mix", "input");
    q("saveQueue").click();
    await wait();
    check(select.selectedOptions[0].textContent === "Mix" && !q("nameDialog").open, "rename");
    q("showPlaying").click();
    q("queueDelete").click();
    check(q("deleteDialog").open, "pending-selection");
    await wait();
    check(!q("deleteDialog").open, "close-stale-confirmation");
    check(select.value === primary && order() === "2,1,3,4" && q("queueDelete").disabled, "transfer-destination");
    await action(4, "remove");
    check(order() === "2,1,3" && all("remove_track").length === 1 && last("remove_track").id === 4, "remove");

    const writes = all("set_clip_volume").length;
    for (let percent = 91; percent >= 37; --percent) change("clipVolume", String(percent), "input");
    await wait();
    check(all("set_clip_volume").length - writes <= 2 && last("set_clip_volume").percent === 37, "slider-burst");
    check(last("set_clip_volume")?.percent === 37 && localStorage.clipVolume === "37"
      && q("clipVolumeValue").textContent === "37%", "volume");
    escape();
    await wait();
    check(!frame && last("plugin:window|close")?.label === "queue", "close-queue");
    await showQueue();
    check(q("queueSelect").options.length === 2 && order() === "2,1,3" &&
      playingTitle() === track && playingLabel() === status && all("play_clip").length === 1 && !last("stop_clip"), "reopen");
    check(all("load_queues").length === 1 && savedSelection()?.tracks.join(",") === "2,1,3"
      && savedQueues.queues[1].name === "Mix" && q("seekTrack").valueAsNumber === 38500, "reopen-saved-queues-and-time");
    check(q("clipVolume").value === "37" && q("clipVolumeValue").textContent === "37%"
      && last("set_clip_volume")?.percent === 37, "reopen-volume");
    rejectVolume = true;
    change("clipVolume", "83", "input");
    await wait();
    rejectVolume = false;
    check(q("queueMessage").textContent && q("clipVolume").value === "37"
      && q("clipVolumeValue").textContent === "37%" && localStorage.clipVolume === "37", "volume-rollback");
    change("clipVolume", "45", "input");
    await wait();
    check(last("set_clip_volume")?.percent === 45 && !q("queueMessage").textContent
      && q("clipVolumeValue").textContent === "45%", "volume-recovery");
    change("queueSelect", secondary);
    await wait();
    q("queueDelete").click();
    check(q("deleteDialog").open && q("deleteName").textContent === "Mix", "confirm-delete");
    q("confirmDelete").click();
    await wait();
    check(q("queueSelect").options.length === 1 && q("queueSelect").value === primary
      && order() === "2,1,3" && !last("stop_clip"), "delete-empty");
    const sentTo = (event, label) => all("plugin:event|emit_to").some(args =>
      args.event === event && args.target.label === label);
    check(sentTo("queue-command", "main") && sentTo("queue-state", "queue"), "targeted-ipc");
    event("audio-output", false);
    await wait();
    check(playingTitle() === track && playingLabel() !== status, "waiting");
    event("audio-output", true);
    await wait();
    check(playingTitle() === track && playingLabel() === status, "resume");

    const headphones = $("monitorBtn");
    const monitorState = (state, requested) => headphones.dataset.state === state
      && headphones.classList.contains("on") === (state === "live")
      && headphones.getAttribute("aria-busy") === String(state === "pending")
      && headphones.getAttribute("aria-pressed") === String(requested);
    check(monitorState("off", false), "monitor-idle");
    const before = headphones.getBoundingClientRect();
    headphones.focus();
    headphones.click();
    await wait();
    check(last("set_monitor")?.input === "CABLE-B Output" && last("set_monitor").on, "preview");
    check(monitorState("pending", true) && $("monitorStatus").textContent === headphones.title
      && headphones.title.includes("Подключаем") && !headphones.disabled, "monitor-pending");
    const spin = getComputedStyle(headphones, "::after").animationName;
    check(spin === (matchMedia("(prefers-reduced-motion: reduce)").matches ? "none" : "monitor-wait"),
      "monitor-motion");
    event("monitor-input-ok", true);
    check(monitorState("pending", true), "monitor-awaits-audio");
    event("monitor-active", true);
    check(monitorState("live", true) && document.activeElement === headphones
      && headphones.getBoundingClientRect().width === before.width
      && headphones.getBoundingClientRect().height === before.height, "monitor-live-no-reflow");
    headphones.click();
    headphones.click();
    await wait();
    check(monitorState("live", true), "monitor-unchanged-route");
    report(true);
    event("monitor-active", false);
    check(monitorState("muted", true) && headphones.title.includes("приостановлено"), "monitor-muted");
    report(false);
    check(monitorState("pending", true), "monitor-resuming");
    event("monitor-active", true);
    event("monitor-input-ok", false);
    check(!hidden("monitorError") && monitorState("error", true)
      && headphones.getAttribute("aria-describedby") === "monitorError", "warning");
    event("monitor-input-ok", true);
    check(monitorState("pending", true) && hidden("monitorError"), "monitor-retry");
    headphones.click();
    event("monitor-active", true);
    event("monitor-input-ok", false);
    await wait();
    check(!last("set_monitor").on && hidden("monitorError") && monitorState("off", false), "direct");
    const requestCount = all("set_monitor").length;
    headphones.click();
    headphones.click();
    headphones.click();
    await wait();
    check(last("set_monitor").on && monitorState("pending", true)
      && all("set_monitor").length === requestCount + 1, "monitor-fast-switch");
    event("monitor-output-ok", false);
    check(monitorState("error", true) && $("monitorError").textContent.includes("Наушники"), "monitor-output-error");
    event("monitor-output-ok", true);
    event("monitor-active", true);
    rejectMonitor = true;
    headphones.click();
    await wait();
    check(monitorState("error", true) && !hidden("monitorError"), "monitor-command-rollback");
    rejectMonitor = false;
    headphones.click();
    await wait();
    check(!last("set_monitor").on && monitorState("off", false) && hidden("monitorError"), "monitor-recovered");
    // The native route remains on. Its only status event arrives between a
    // cancelled off request and a repeated on, before the first IPC resolves.
    for (const available of [true, false]) {
      delayMonitor = true;
      headphones.click();
      await wait();
      const sent = all("set_monitor").length;
      headphones.click();
      event("monitor-input-ok", available);
      if (available) event("monitor-active", true);
      if (!monitorState("off", false) || !hidden("monitorError")) throw Error("stale monitor status");
      headphones.click();
      finishMonitor();
      await wait();
      check(monitorState(available ? "live" : "error", true) && all("set_monitor").slice(sent).every(r => r.on),
        available ? "monitor-delayed-active" : "monitor-delayed-error");
      headphones.click();
      await wait();
    }
    $("lang").value = "en";
    $("lang").dispatchEvent(new Event("change"));
    $("monitorBtn").click();
    await wait();
    check($("monitorBtn").title.includes("Connecting") && $("monitorBtn").getAttribute("aria-label") ===
      "Listen to microphone input", "monitor-en");
    $("monitorBtn").click();
    $("lang").value = "ru";
    $("lang").dispatchEvent(new Event("change"));
    await wait();
    event("default-output", "CABLE-B Input");
    check(!hidden("monitorError"), "conflict");
    event("default-output", "Headphones");
    event("vu", { peak: .25, active: false });
    check($("vubar").style.width === "50%", "vu");

    disconnect();
    await wait(1200);
    check(all("connect").length === 3 && !last("stop_clip") && playingTitle() === track
      && playingLabel().includes("Проверяем") && !$("monitorBtn").disabled, "reconnect");
    check(last("connect").target.expectedKey === key, "pin");
    event("session", { status: "up", attempt: first.attempt, key: "B".repeat(43) + "=" });
    check(JSON.parse(localStorage.lastPhone).key === key, "stale-worker");
    event("session", { status: "up", attempt: last("connect").target.attempt, key });
    report(false);
    await wait();
    check(playingLabel() === status && !last("stop_clip"), "reconnect-keeps-track");
    q("queueNew").click();
    change("queueName", "Next", "input");
    q("saveQueue").click();
    await wait();
    q("clipAdd").click();
    await wait();
    const editing = rows()[0];
    event("clip-ended", { ...p, failed: false });
    await wait();
    check(editing && rows()[0] === editing && order() === "4", "stable-while-advancing");
    const removals = all("remove_track").length;
    await shortcut(editing, "Delete");
    check(!order() && all("remove_track").length === removals + 1 && last("remove_track").id === 4
      && !last("stop_clip"), "delete-by-key");
    const hover = listeners.get("queue").get("file-hover");
    hover({ payload: true });
    check(!q("dropZone").classList.contains("hidden") && q("dropTarget").textContent.includes("Next"), "file-hover");
    hover({ payload: false });
    check(q("dropZone").classList.contains("hidden"), "file-leave");
    event("audio-drop", 73);
    await wait();
    check(last("import_drop")?.token === 73 && order() === "7"
      && rows()[0].querySelector(".track-text").textContent === droppedName && q("queueMessage").textContent
      && savedSelection()?.tracks.join(",") === "7" && !last("stop_clip"), "drop-with-skipped-files");
    q("showPlaying").click();
    await wait();
    const p2 = last("play_clip");
    check(p2.id === 1 && p2.generation > p.generation && order() === "1,3", "auto");
    event("clip-ended", p);
    await wait();
    check(last("play_clip") === p2, "stale");
    event("clip-started", p2);
    event("clip-progress", { ...p2, durationMs: 48000, positionMs: 2500 });
    await wait();
    const seekCount = all("seek_clip").length;
    holdStop = true;
    q("stopTrack").click();
    await wait();
    check(!!deliverStop, "stop-in-transit");
    pointer(q("seekTrack"), "pointerdown");
    change("seekTrack", "15000", "input");
    event("clip-ended", { ...p2, failed: true });
    await wait();
    check(last("play_clip")?.id === 3 && q("queueMessage").textContent.includes("one.wav")
      && playingTitle() === "three.flac" && order() === "3", "skip");
    const p3 = last("play_clip");
    event("clip-started", p3);
    event("clip-progress", { ...p3, durationMs: 32000, positionMs: 200 });
    await wait();
    pointer(q("seekTrack"), "pointerup");
    change("seekTrack", "15000");
    await wait();
    check(all("seek_clip").length === seekCount && q("seekTrack").valueAsNumber === 200,
      "ignore-drag-from-previous-track");
    deliverStop();
    await wait();
    check(all("stop_clip").length === 1 && order() === "3" && !q("transport").disabled
      && q("stopTrack").disabled && q("seekTrack").disabled && transportLabel() === "Воспроизвести", "transport-stop");
    q("transport").click();
    await wait();
    check(last("play_clip").id === 3 && last("play_clip").generation > p3.generation
      && !q("queueMessage").textContent, "transport-restart");
    deliverStop();
    await wait();
    check(all("stop_clip").length === 1 && !q("stopTrack").disabled, "stale-stop-after-manual-selection");
    delayWrite = true;
    q("queueRename").click();
    change("queueName", "Live", "input");
    q("saveQueue").click();
    await wait();
    const waitingQuit = event("queue-quit", 10);
    await wait(600);
    check($("reset").disabled, "reset-disabled-while-quitting");
    check(releaseWrite && $("quitDialog").open && !$("quitConnected").hidden
      && q("queueEditor").inert && !$("quitCancel").hidden, "quit-warns-about-live-connection");
    $("quitCancel").click();
    delayWrite = false;
    releaseWrite();
    releaseWrite = null;
    await waitingQuit;
    await wait();
    check(!last("finish_quit") && !q("queueEditor").inert && last("cancel_quit")?.id === 10
      && !$("quitDialog").open && savedSelection()?.name === "Live", "late-save-cannot-quit-after-cancel");
    const stops = all("stop_clip").length;
    suspend = true;
    disconnect();
    await wait(2300);
    check(!!resume, "pending-connect");
    document.querySelector(".stop-btn").click();
    resume();
    await wait();
    check(all("disconnect").length === 1 && all("stop_clip").length === stops + 1
      && q("transport").disabled, "stop-once");
    event("monitor-active", true);
    check(!$("monitorBtn") && !$("monitorStatus").textContent && hidden("monitorError"), "monitor-disconnected");

    longQueue = true;
    q("queueNew").click();
    change("queueName", "Scroll", "input");
    q("saveQueue").click();
    await wait();
    q("clipAdd").click();
    await wait();
    const scrollList = q("clipQueue"), view = frame.contentWindow;
    const originalFrame = view.requestAnimationFrame, originalCancel = view.cancelAnimationFrame;
    let tick;
    scrollList.setPointerCapture = () => {};
    view.requestAnimationFrame = fn => { tick = fn; return 1; };
    view.cancelAnimationFrame = () => { tick = null; };
    function advanceFrames() {
      for (let i = 0; i < 500 && tick; ++i) {
        const next = tick;
        tick = null;
        next();
      }
    }
    const edge = scrollList.clientHeight / 2 - 3;
    const firstHandle = rows()[0].querySelector(".handle");
    pointer(firstHandle, "pointerdown");
    pointer(scrollList, "pointermove", 0, edge);
    advanceFrames();
    check(!tick && scrollList.scrollTop > 0 && rows().at(-1).dataset.id === "10"
      && Math.abs(firstHandle.getBoundingClientRect().bottom - scrollList.getBoundingClientRect().bottom
        - firstHandle.offsetHeight / 2 + 3) < 2, "autoscroll-down");
    pointer(scrollList, "pointerup", 0, edge);
    await wait();
    check(rows()[0].dataset.id === "11" && rows().at(-1).dataset.id === "10"
      && scrollList.scrollTop > 0 && !scrollList.querySelector(".drag-source"), "drop-at-end");
    pointer(rows().at(-1).querySelector(".handle"), "pointerdown");
    pointer(scrollList, "pointermove", 0, -edge);
    advanceFrames();
    check(!tick && scrollList.scrollTop === 0 && rows()[0].dataset.id === "10", "autoscroll-up");
    pointer(scrollList, "pointercancel");
    check(rows().at(-1).dataset.id === "10" && !scrollList.querySelector(".drag-source"), "pointer-cancel");
    view.requestAnimationFrame = originalFrame;
    view.cancelAnimationFrame = originalCancel;
    delete scrollList.setPointerCapture;
    const finalOrder = order();
    failWrite = true;
    q("queueRename").click();
    change("queueName", "Rescue", "input");
    q("saveQueue").click();
    await wait();
    closeQueue();
    await event("queue-quit", 1);
    check(!last("finish_quit") && $("storageWarning").textContent && $("quitDialog").open &&
      !$("retrySave").hidden && !$("quitDiscard").hidden && last("ack_quit").reveal
      && $("quitConnected").hidden && document.activeElement === $("quitCancel"), "quit-save-error");
    $("quitCancel").click();
    await wait();
    check(last("cancel_quit")?.id === 1 && !$("quitDialog").open && !last("finish_quit"), "cancel-quit");
    check(!$("reset").disabled, "reset-available-after-quit-cancel");
    await event("queue-quit", 2);
    if (reduced) {
      $("quitDiscard").click();
      await wait();
      check(last("finish_quit")?.id === 2 && savedSelection()?.name === "Scroll", "explicit-quit-without-saving");
      document.title = "PASS " + results.length + " " + results.join(", ");
      return;
    }
    failWrite = false;
    delayWrite = true;
    $("retrySave").click();
    await wait(3400);
    check(releaseWrite && !last("finish_quit") && $("quitDialog").open && $("quitDiscard").hidden,
      "slow-quit-save");
    releaseWrite();
    await wait();
    check(all("finish_quit").length === 1 && last("finish_quit").id === 2 && savedSelection()?.name === "Rescue"
      && savedSelection().tracks.join(",") === finalOrder && all("track_durations").every(({ ids }) => ids.length <= 12),
      "persist-order-on-exit");
    if (!document.title.startsWith("ERROR")) document.title = "PASS " + results.length + " " + results.join(", ");
  }
  addEventListener("DOMContentLoaded", () => setTimeout(() => {
    run().catch(e => {
      if (!document.title.startsWith("ERROR")) document.title = "FAIL " + e.message + " after " + results.join(", ");
    });
  }, 150));
}

// Keep Vite's actual modules, modulepreloads, styles and shared chunks. Serve only a
// fixed snapshot of the two entry points and regular build assets, never a request path.
const files = new Map();
for (const [page, script] of [
  ["index.html", "(" + simulate.toString() + ")()"],
  ["queue.html", "parent.installQueue(window)"],
]) {
  const html = readFileSync(join("dist", page), "utf8");
  if (!html.includes("<head>")) throw Error("Missing <head> in " + page);
  files.set("/" + page, ["text/html; charset=utf-8",
    html.replace("<head>", () => "<head><script>" + script + "</script>")]);
}
const mime = new Map([
  [".js", "text/javascript"], [".css", "text/css"], [".svg", "image/svg+xml"],
  [".png", "image/png"], [".woff2", "font/woff2"],
]);
for (const entry of readdirSync(join("dist", "assets"), { withFileTypes: true })) {
  const type = mime.get(extname(entry.name));
  if (entry.isFile() && type) {
    files.set("/assets/" + entry.name, [type, readFileSync(join("dist", "assets", entry.name))]);
  }
}
const server = createServer((request, response) => {
  const file = files.get(request.url.split("?")[0]);
  if (request.method !== "GET" || !file) return response.writeHead(404).end();
  response.writeHead(200, { "Content-Type": file[0], "Cache-Control": "no-store" });
  response.end(file[1]);
});
const browser = process.env.CHROME_BIN || ({
  win32: "C:/Program Files/Google/Chrome/Application/chrome.exe",
  darwin: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
}[process.platform] || "google-chrome");
const dir = mkdtempSync(join(tmpdir(), "micro-check-"));
try {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const reduced = process.env.MICRO_REDUCED_MOTION === "1";
  const page = "http://127.0.0.1:" + server.address().port + "/index.html" + (reduced ? "?reduce" : "");
  const { stdout: dom } = await promisify(execFile)(browser, [
    "--headless", "--disable-gpu", "--disable-background-networking", "--no-first-run",
    ...(reduced ? ["--force-prefers-reduced-motion"] : []),
    "--user-data-dir=" + join(dir, "profile"), "--window-size=500,850", "--dump-dom",
    "--virtual-time-budget=16000", page,
  ], { encoding: "utf8", windowsHide: true, timeout: 30000, maxBuffer: 8 * 1024 * 1024 });
  const title = dom.match(/<title>(.*?)<\/title>/s)?.[1];
  if (!title?.startsWith("PASS ")) throw Error(title || "No smoke test result");
  console.log(title);
} finally {
  server.close();
  rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
}
