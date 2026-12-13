import { emitTo, listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { setAccent } from "./accent.js";
import { validQueueName } from "./queue.js";
import { queueLabels } from "./queue-labels.js";

const $ = id => document.getElementById(id);
const list = $("clipQueue");
const win = getCurrentWindow();
let state = null;
const t = key => queueLabels[state?.lang || "en"][key];
const displayName = queue => queue.name || t("mainQueue");
const selected = () => state.queues.find(q => q.id === state.selectedId);
const playing = () => state.queues.find(q => q.id === state.playingId);

const paths = {
  plus: "M12 5v14M5 12h14",
  edit: "m15 5 4 4M4 20l5-1L21 7a2 2 0 0 0 0-3l-1-1a2 2 0 0 0-3 0L5 15z",
  trash: "M3 6h18M9 6V3h6v3M5 6l1 14h12l1-14M10 10v6m4-6v6",
  transfer: "M3 7h17m-5-5 5 5-5 5M21 17H4m5 5-5-5 5-5",
  drag: "M9 6v.2M15 6v.2M9 12v.2M15 12v.2M9 18v.2M15 18v.2",
  notes: "M9 17V6l12-3v11M9 10l12-3M9 17a3.5 3 0 1 1-7 0 3.5 3 0 1 1 7 0M21 14a3.5 3 0 1 1-7 0 3.5 3 0 1 1 7 0",
  sound: "M4 10v4m4-9v14m4-12v10m4-14v18m4-12v6",
  play: "M6 4v16l13-8z",
  stop: "M5 5h14v14H5z",
  pause: "M6 4h4v16H6zM14 4h4v16h-4z",
  import: "M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5",
};

// All paths are constants. File and queue names only ever go through textContent.
function icon(key) {
  const fill = ["play", "pause", "stop"].includes(key) ? "currentColor" : "none";
  return `<svg width="18" height="18" viewBox="0 0 24 24" fill="${fill}" stroke="currentColor"
    stroke-width="${key === "drag" ? 3.2 : 1.7}" stroke-linecap="round" stroke-linejoin="round"
    aria-hidden="true"><path d="${paths[key]}"/></svg>`;
}
for (const root of [document, $("trackRow").content]) {
  for (const el of root.querySelectorAll("[data-icon]")) el.innerHTML = icon(el.dataset.icon);
}

function label(el, text, title = text) {
  el.title = title;
  el.setAttribute("aria-label", text);
}

function unavailable(error) {
  console.error(error);
  $(state ? "queueMessage" : "startup").textContent = t("queueUnavailable");
}

function send(action, args = {}, rollback) {
  return emitTo("main", "queue-command", { action, queueId: state?.selectedId, ...args }).catch(error => {
    rollback?.();
    unavailable(error);
  });
}

function localize() {
  document.documentElement.lang = state.lang;
  document.title = t("music");
  win.setTitle(t("music")).catch(console.error);
  for (const el of document.querySelectorAll("[data-text]")) el.textContent = t(el.dataset.text);
  for (const el of document.querySelectorAll("[data-label]")) label(el, t(el.dataset.label));
}

function fillQueues(el, queues, id) {
  el.replaceChildren(...queues.map(queue => new Option(displayName(queue), String(queue.id))));
  el.value = String(id);
  el.title = el.selectedOptions[0]?.textContent || "";
}

const volume = $("clipVolume");
let displayedVolume;
function displayVolume(percent) {
  displayedVolume = percent;
  volume.value = String(percent);
  $("clipVolumeValue").value = percent + "%";
  volume.setAttribute("aria-valuetext", percent + "%");
}

volume.addEventListener("input", () => {
  const percent = volume.valueAsNumber;
  const previous = displayedVolume;
  displayVolume(percent);
  send("volume", { percent }, () => {
    if (percent === displayedVolume) displayVolume(previous);
  });
});

const seek = $("seekTrack");
let scrubbing = false;
let pointerGeneration = null;
// A drag may outlive its song. Keep it tied to the original playhead even if
// the browser delivers change after pointerup.
seek.addEventListener("pointerdown", () => { pointerGeneration = state.generation; });
window.addEventListener("pointerup", () => {
  if (pointerGeneration !== null) {
    const generation = pointerGeneration;
    setTimeout(() => {
      if (pointerGeneration === generation) pointerGeneration = null;
    }, 0);
  }
}, true);
function staleSeek() {
  return pointerGeneration !== null && pointerGeneration !== state.generation;
}
function clockTime(ms) {
  const seconds = Math.floor(ms / 1000);
  const two = n => String(n).padStart(2, "0");
  const hours = Math.floor(seconds / 3600);
  return (hours ? hours + ":" + two(Math.floor(seconds / 60) % 60) : Math.floor(seconds / 60)) + ":" + two(seconds % 60);
}

function showPosition(ms) {
  const text = clockTime(ms);
  $("positionTime").textContent = text;
  seek.setAttribute("aria-valuetext", text);
  const ratio = Number(seek.max) ? ms / Number(seek.max) : 0;
  seek.style.setProperty("--progress", Math.min(100, ratio * 100) + "%");
}

function renderTimeline() {
  const target = state.current || state.tracks.find(track => !track.missing);
  $("timeline").classList.toggle("hidden", !target);
  const duration = state.current ? state.durationMs || target.durationMs : target?.durationMs;
  seek.disabled = !state.current || !duration || state.adjusting || (state.status === "clipLoading" && !state.paused);
  if (scrubbing && !seek.disabled) return;
  scrubbing = false;
  seek.max = String(duration || 0);
  seek.value = String(state.positionMs);
  $("durationTime").textContent = duration ? clockTime(duration) : "–:––";
  showPosition(state.positionMs);
}

function commitSeek() {
  if (seek.disabled || staleSeek()) return renderTimeline();
  scrubbing = false;
  send("seek", { generation: state.generation, positionMs: seek.valueAsNumber }, renderTimeline);
}
seek.addEventListener("input", () => {
  if (staleSeek()) return renderTimeline();
  scrubbing = true;
  showPosition(seek.valueAsNumber);
});
seek.addEventListener("change", commitSeek);
function cancelScrub() {
  if (scrubbing) {
    scrubbing = false;
    renderTimeline();
  }
}
function releaseScrub() {
  pointerGeneration = null;
  cancelScrub();
}
seek.addEventListener("pointercancel", releaseScrub);
seek.addEventListener("blur", releaseScrub);
seek.addEventListener("keydown", event => {
  if (event.key === "Escape" && scrubbing) {
    event.preventDefault();
    event.stopPropagation();
    return cancelScrub();
  }
  const step = { ArrowLeft: -5000, ArrowDown: -5000, ArrowRight: 5000, ArrowUp: 5000 }[event.key];
  if (!step) return;
  event.preventDefault();
  seek.valueAsNumber += step;
  showPosition(seek.valueAsNumber);
  commitSeek();
});

function renderTransport() {
  const { current, tracks, playingId, selectedId, playBlock, audioOutOk, status, muted, paused, adjusting } = state;
  const target = current || tracks.find(track => !track.missing);
  const control = $("transport");
  const canPause = current && !paused;
  control.disabled = (!canPause && !!playBlock) || !target || adjusting;
  $("stopTrack").disabled = !current;
  const action = !current ? "clipPlay" : paused ? "resume" : "pause";
  label(control, t(action), !canPause && playBlock ? t(playBlock) : t(action));
  control.firstElementChild.innerHTML = icon(current && !paused ? "pause" : "play");
  control.lastElementChild.textContent = t(action);
  $("nowPlaying").classList.toggle("hidden", !target);
  let caption = playBlock || (muted ? "muted" : "next");
  if (current && !playBlock) {
    caption = paused ? "paused" : muted ? "muted" : !audioOutOk ? "clipWaiting" : status === "clipLoading" ? status : "playingNow";
  }
  $("transportLabel").textContent = target ? t(caption) : "";
  $("transportLabel").title = $("transportLabel").textContent;
  $("transportTitle").textContent = target?.name || "";
  $("transportTitle").title = target?.name || "";
  const jump = $("showPlaying");
  jump.classList.toggle("hidden", !current || playingId === selectedId);
  if (current) jump.lastElementChild.textContent = displayName(playing());
  const indicator = list.querySelector('[aria-current] .track-number');
  if (indicator) indicator.innerHTML = icon(paused ? "pause" : "sound");
  renderTimeline();
}

// Progress updates never rebuild track rows or interrupt the pointer's preview.
function updateProgress({ payload }) {
  if (!state?.current || payload.generation !== state.generation) return;
  state.positionMs = payload.positionMs;
  if (payload.durationMs && state.durationMs !== payload.durationMs) {
    state.durationMs = payload.durationMs;
    state.current.durationMs = payload.durationMs;
    updateTimes({ payload: [[state.current.id, payload.durationMs]] });
  } else renderTimeline();
}

const timeLabels = new Map();
let visibleTracks = new Map();
function updateTimes({ payload }) {
  if (!state) return;
  for (const [id, ms] of payload) {
    if (!ms) continue;
    const track = visibleTracks.get(id);
    if (!track) continue;
    track.durationMs = ms;
    if (state.current?.id === id) state.durationMs = ms;
    const time = timeLabels.get(id);
    if (time) time.textContent = clockTime(ms);
  }
  renderTimeline();
}

function renderRows(resetScroll) {
  const active = document.activeElement;
  const old = active?.closest("#clipQueue li");
  const oldIndex = old ? Array.prototype.indexOf.call(list.children, old) : -1;
  const previous = list.scrollTop;
  const { tracks, current, playBlock, queues, selectedId, playingId } = state;
  const firstFree = playingId === selectedId ? 1 : 0;
  const rows = document.createDocumentFragment();
  timeLabels.clear();
  for (const track of tracks) {
    const row = $("trackRow").content.firstElementChild.cloneNode(true);
    row.dataset.id = track.id;
    const locked = track.id === current?.id;
    if (locked) row.setAttribute("aria-current", "true");
    const play = row.querySelector(".clip-track");
    play.disabled = !!playBlock || !!track.missing;
    const hint = t(track.missing ? "missing" : playBlock || (locked ? "playAgain" : "clipPlay"));
    label(play, hint + " — " + track.name);
    row.classList.toggle("missing", !!track.missing);
    const time = row.querySelector(".track-time");
    timeLabels.set(track.id, time);
    time.textContent = track.missing ? t("missing")
      : track.durationMs ? clockTime(track.durationMs) : "–:––";
    row.querySelector(".track-text").textContent = track.name;
    const handle = row.querySelector(".handle");
    handle.title = t("drag");
    handle.classList.toggle("unavailable", locked || tracks.length - firstFree < 2);
    row.querySelector(".track-number").innerHTML = icon(locked ? "sound" : "play");
    for (const btn of row.querySelectorAll(".track-actions button")) {
      const action = btn.dataset.action;
      const name = t(action === "remove" ? "clipRemove" : action);
      const onlyList = action === "transfer" && queues.length === 1;
      btn.disabled = locked || onlyList;
      const shortcut = btn.getAttribute("aria-keyshortcuts");
      const hint = shortcut ? name + " (" + shortcut + ")" : name;
      label(btn, name + " — " + track.name, locked ? t("stopFirst") : onlyList ? t("createFirst") : hint);
    }
    rows.append(row);
  }
  list.replaceChildren(rows);
  list.scrollTop = resetScroll ? 0 : previous;
  if (oldIndex < 0 || resetScroll) return;
  const row = list.querySelector('[data-id="' + old.dataset.id + '"]') || list.children[Math.min(oldIndex, tracks.length - 1)];
  const next = row?.querySelector('[data-action="' + active.dataset.action + '"]:enabled') || row?.querySelector("button:enabled");
  (next || $("clipAdd")).focus({ preventScroll: true });
  next?.scrollIntoView({ block: "nearest" });
}

function update({ payload }) {
  if (state && payload.revision <= state.revision) return;
  const previous = state;
  state = payload;
  $("queueEditor").inert = state.quitting;
  if (previous?.generation !== state.generation) scrubbing = false;
  const changedList = previous?.selectedId !== state.selectedId;
  const changedLanguage = previous?.lang !== state.lang;
  // A delayed selection can arrive after a dialog was opened for the old list.
  if (changedList && previous) document.querySelector("dialog[open]")?.close();
  if (changedLanguage) localize();
  if (!previous || state.volumeError || previous.volumeError) displayVolume(state.clipVolume);
  if (state.accent && state.accent !== previous?.accent) setAccent(state.accent);
  $("startup").hidden = true;
  $("queueEditor").classList.remove("hidden");
  const { queues, tracks, selectedId, playingId, failedTrack, pickError, pickerOpen, issue } = state;
  visibleTracks = new Map(tracks.map(track => [track.id, track]));
  if (changedList || changedLanguage || queues.length !== previous.queues.length ||
      queues.some((q, i) => q.name !== previous.queues[i].name)) {
    fillQueues($("queueSelect"), queues, selectedId);
  }
  $("clipAdd").disabled = pickerOpen;
  $("queueDelete").disabled = pickerOpen || !!tracks.length || queues.length === 1;
  $("queueDelete").title = t(queues.length === 1 ? "keepOne" : tracks.length ? "emptyFirst" : "queueDelete");
  $("trackCount").textContent = tracks.length;
  $("dropTarget").textContent = displayName(selected());
  $("emptyState").classList.toggle("hidden", !!tracks.length);
  // Keep the native select, keyboard focus and a drag intact on playback-only updates.
  if (changedList || changedLanguage || issue === "queueChanged" ||
      (playingId === selectedId) !== (previous.playingId === selectedId) ||
      state.playBlock !== previous.playBlock || queues.length !== previous.queues.length ||
      tracks.length !== previous.tracks.length || tracks.some((track, i) => previous.tracks[i].id !== track.id
        && list.children[i]?.dataset.id !== String(track.id))) {
    cancelDrag();
    renderRows(changedList);
  }
  $("queueMessage").textContent = state.storageIssue ? t(state.storageIssue)
    : state.quitting ? t("savingQueues") : issue ? t(issue)
    : state.volumeError ? t("volumeError") : pickError ? t("clipPickError")
    : failedTrack ? failedTrack.name + " — " + t("clipError") : "";
  renderTransport();
}

$("queueSelect").addEventListener("change", e => send("select", { queueId: Number(e.target.value) }));
$("clipAdd").addEventListener("click", () => send("add"));
$("showPlaying").addEventListener("click", () => send("select", { queueId: state.playingId }));
$("transport").addEventListener("click", () => {
  if (state.current) send("pause", { generation: state.generation, runId: state.runId, paused: !state.paused });
  else {
    const target = state.tracks.find(track => !track.missing);
    if (target) send("play", { id: target.id });
  }
});

$("stopTrack").addEventListener("click", () => send("stop", { runId: state.runId }));

function editName(rename) {
  const input = $("queueName");
  $("nameTitle").textContent = t(rename ? "queueRename" : "queueCreate");
  $("saveQueue").textContent = t(rename ? "save" : "create");
  $("nameDialog").dataset.edit = rename ? selected().id : "";
  input.value = rename ? displayName(selected()) : "";
  $("nameError").textContent = "";
  $("nameDialog").showModal();
  input.select();
}
$("queueNew").addEventListener("click", () => editName(false));
$("queueRename").addEventListener("click", () => editName(true));
$("queueName").addEventListener("input", () => { $("nameError").textContent = ""; });
$("nameDialog").addEventListener("submit", e => {
  e.preventDefault();
  const id = Number($("nameDialog").dataset.edit) || null;
  const name = $("queueName").value.trim();
  if (!validQueueName(state.queues, name, id)) {
    $("nameError").textContent = t("duplicate");
    $("queueName").focus();
    return;
  }
  $("nameDialog").close();
  if (id && name === displayName(selected())) return;
  send(id ? "rename" : "create", { name });
});
$("queueDelete").addEventListener("click", () => {
  $("deleteName").textContent = displayName(selected());
  $("deleteDialog").showModal();
});
$("deleteDialog").addEventListener("submit", e => {
  e.preventDefault();
  $("deleteDialog").close();
  send("delete");
});
function chooseDestination(track) {
  const choices = state.queues.filter(q => q.id !== state.selectedId);
  if (!choices.length) return;
  fillQueues($("transferSelect"), choices, choices[0].id);
  $("transferTrack").textContent = track.name;
  $("transferDialog").dataset.track = track.id;
  $("transferDialog").showModal();
}
$("transferDialog").addEventListener("submit", e => {
  e.preventDefault();
  $("transferDialog").close();
  send("transfer", { id: Number($("transferDialog").dataset.track), destination: Number($("transferSelect").value) });
});
for (const button of document.querySelectorAll("[data-cancel]")) {
  button.addEventListener("click", () => button.closest("dialog").close());
}

list.addEventListener("click", e => {
  const button = e.target.closest("button:enabled");
  if (!button) return;
  const id = Number(button.closest("li").dataset.id);
  const action = button.dataset.action;
  if (action === "transfer") {
    const track = state.tracks.find(item => item.id === id);
    if (track) chooseDestination(track);
  } else send(action, { id });
});
list.addEventListener("keydown", e => {
  if (e.key !== "Delete") return;
  const remove = e.target.closest("li")?.querySelector('[data-action="remove"]:enabled');
  if (!remove) return;
  e.preventDefault();
  remove.click();
});

// The list keeps pointer capture. The actual row content floats at the grab
// point while its empty <li> previews the insertion slot among the other rows.
let drag = null;
const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");

function settle(body, from) {
  for (const animation of body.getAnimations()) animation.cancel();
  const to = body.getBoundingClientRect();
  const dx = from.left - to.left, dy = from.top - to.top;
  if (!dx && !dy) return;
  body.animate([
    { transform: `translate(${dx}px, ${dy}px)` },
    { transform: "translate(0, 0)" },
  ], { duration: 145, easing: "cubic-bezier(.2, .8, .2, 1)" });
}

function placeSlot(index) {
  if (drag.index === index) return;
  // Measure only the displaced neighbours. Keep transforms off the <li>
  // elements themselves so hit testing always sees the final layout.
  const moving = [];
  if (!reducedMotion.matches) {
    const box = list.getBoundingClientRect();
    const top = list.firstElementChild.getBoundingClientRect().top;
    const first = Math.max(Math.min(index, drag.index), Math.floor((box.top - top) / drag.spacing));
    const last = Math.min(Math.max(index, drag.index), Math.ceil((box.bottom - top) / drag.spacing));
    for (let i = first; i <= last; i++) {
      if (i === drag.index) continue;
      const body = list.children[i].firstElementChild;
      moving.push([body, body.getBoundingClientRect()]);
    }
  }
  const before = list.children[index > drag.index ? index + 1 : index];
  list.insertBefore(drag.row, before || null);
  drag.index = index;
  for (const [body, start] of moving) settle(body, start);
}

function endDrag(commit) {
  const { body, row, pointerId, frame, origin, index } = drag;
  const from = body.getBoundingClientRect();
  if (!commit) placeSlot(origin);
  drag = null;
  cancelAnimationFrame(frame);
  body.style.removeProperty("width");
  body.style.removeProperty("transform");
  row.classList.remove("drag-source");
  list.classList.remove("dragging");
  if (!reducedMotion.matches && commit) settle(body, from);
  if (list.hasPointerCapture(pointerId)) list.releasePointerCapture(pointerId);
  if (commit && origin !== index) {
    // The main window still has the original order until it accepts this move.
    send("move", { id: Number(row.dataset.id), destination: state.tracks[index].id }, () => {
      cancelDrag();
      renderRows(false);
    });
  }
}

function cancelDrag() {
  if (drag) endDrag(false);
}

function dropIndex(y) {
  const firstFree = state.playingId === state.selectedId ? 1 : 0;
  const top = list.firstElementChild.getBoundingClientRect().top;
  const center = y - drag.grabY + drag.height / 2;
  const index = Math.floor((center - top) / drag.spacing);
  return Math.max(firstFree, Math.min(list.children.length - 1, index));
}

function scrollDrag() {
  drag.frame = 0;
  const box = list.getBoundingClientRect();
  const speed = drag.y < box.top + 22 ? -8 : drag.y > box.bottom - 22 ? 8 : 0;
  if (!speed) return;
  const before = list.scrollTop;
  list.scrollTop += speed;
  if (list.scrollTop !== before) {
    placeSlot(dropIndex(drag.y));
    drag.frame = requestAnimationFrame(scrollDrag);
  }
}

list.addEventListener("pointerdown", e => {
  const row = e.target.closest(".handle:not(.unavailable)")?.closest("li");
  if (!row || drag || !e.isPrimary || e.button !== 0) return;
  e.preventDefault();
  if (list.contains(document.activeElement)) document.activeElement.blur();
  list.setPointerCapture(e.pointerId);
  const body = row.querySelector(".track-body");
  const rect = body.getBoundingClientRect();
  for (const animation of body.getAnimations()) animation.cancel();
  const origin = Array.prototype.indexOf.call(list.children, row);
  const spacing = list.children[1].getBoundingClientRect().top - list.firstElementChild.getBoundingClientRect().top;
  drag = {
    row, body, pointerId: e.pointerId, origin, index: origin, spacing, height: rect.height,
    grabX: e.clientX - rect.left, grabY: e.clientY - rect.top, y: e.clientY, frame: 0,
  };
  body.style.width = rect.width + "px";
  body.style.transform = `translate3d(${rect.left}px, ${rect.top}px, 0)`;
  row.classList.add("drag-source");
  list.classList.add("dragging");
});
list.addEventListener("pointermove", e => {
  if (drag?.pointerId !== e.pointerId) return;
  drag.y = e.clientY;
  placeSlot(dropIndex(e.clientY));
  drag.body.style.transform = `translate3d(${e.clientX - drag.grabX}px, ${e.clientY - drag.grabY}px, 0)`;
  if (!drag.frame) drag.frame = requestAnimationFrame(scrollDrag);
});
list.addEventListener("pointerup", e => {
  if (drag?.pointerId !== e.pointerId) return;
  // A fast drop can arrive before the first animation frame.
  placeSlot(dropIndex(e.clientY));
  endDrag(true);
});
for (const type of ["lostpointercapture", "pointercancel"]) {
  list.addEventListener(type, e => {
    if (drag?.pointerId === e.pointerId) cancelDrag();
  });
}
window.addEventListener("blur", cancelDrag);
window.addEventListener("resize", () => {
  if (drag) drag.body.style.width = drag.row.getBoundingClientRect().width + "px";
});

document.addEventListener("keydown", event => {
  if (event.key !== "Escape" || document.querySelector("dialog[open]")) return;
  event.preventDefault();
  if (drag) cancelDrag();
  else win.close().catch(unavailable);
});

// Subscribe before requesting the first snapshot, including on every reopen.
Promise.all([
  listen("queue-state", update, { target: "queue" }),
  listen("queue-progress", updateProgress, { target: "queue" }),
  listen("queue-times", updateTimes, { target: "queue" }),
  listen("file-hover", ({ payload }) => {
    $("dropZone").classList.toggle("hidden", !payload);
  }, { target: "queue" }),
]).then(() => send("ready")).catch(unavailable);
