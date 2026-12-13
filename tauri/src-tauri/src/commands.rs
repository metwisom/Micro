//! The `invoke` surface the webview calls, plus the orderly shutdown both Quit and Reset go through.
//!
//! Anything that joins a thread or enumerates devices runs inside `spawn_blocking`. Marking such a
//! command `async` is not enough on its own: an `async fn` with no `.await` runs to completion in a
//! single poll, so the join happens *on* one of Tauri's shared async workers and stalls every other
//! command queued behind it. `spawn_blocking` moves it to the blocking pool, which also means the
//! lifecycle `Mutex` below is never held across an await point.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

use crate::audio;
use crate::collections::{audio_path, reset_storage, AUDIO_EXTENSIONS};
use crate::discovery::discovery_loop;
use crate::net::{net_loop, PhoneTarget};
use crate::platform::{read_accent, teardown_virtual_mic};
use crate::state::{AppState, LockExt, Worker};
use crate::store::load_credentials;
use crate::tray::show_window;

pub(crate) const QUEUE_WINDOW: &str = "queue";
static QUEUE_LIFECYCLE: Mutex<()> = Mutex::new(());

// A WebView can navigate without destroying its native window. Retire the old
// page before accepting any commands from its replacement, even if JS fails to load.
#[derive(Default)]
pub(crate) struct MainPage {
    generation: AtomicU32,
    ready: AtomicU32,
}

impl MainPage {
    fn current(&self, id: u32) -> bool {
        id != 0 && self.generation.load(Ordering::Acquire) == id
    }

    fn accepts(&self, id: u32) -> bool {
        self.ready.load(Ordering::Acquire) == id && self.current(id)
    }

    fn check(&self, id: u32) -> Result<(), String> {
        if self.accepts(id) && !crate::tray::closing() {
            Ok(())
        } else {
            Err("Page changed".into())
        }
    }

    fn invalidate(&self) -> u32 {
        let old = self.generation.fetch_add(1, Ordering::AcqRel);
        // A renderer that disappeared while saving can never complete its
        // tray request. Losing the document must not strand the tray in Saving.
        if old != 0 && old == self.ready.load(Ordering::Acquire) {
            crate::tray::page_changed();
        }
        old.wrapping_add(1)
    }
}

pub(crate) fn page_started(app: &AppHandle) {
    let page = app.state::<MainPage>();
    page.invalidate();
    let retired = page.ready.load(Ordering::Acquire);
    if retired == 0 {
        return;
    }
    // Never join the audio/network threads on the UI thread.
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let _lifecycle = state.lifecycle.lock_safe();
        if handle.state::<MainPage>().ready.load(Ordering::Acquire) == retired {
            stop_transport(&state);
        }
    });
}

#[tauri::command]
pub async fn prepare_main(app: AppHandle) -> Result<u32, String> {
    // Always give the replacement document its own token. On some platforms
    // we cannot rely on receiving Started for every local navigation.
    let id = app.state::<MainPage>().invalidate();
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        {
            let state = handle.state::<AppState>();
            let _lifecycle = state.lifecycle.lock_safe();
            if !handle.state::<MainPage>().current(id) || crate::tray::closing() {
                return Err("Page changed".to_owned());
            }
            stop_transport(&state);
        }
        // Drain any queue builder admitted before invalidation. Later opens
        // check the page under this lock, and no new page is ready yet.
        drop(QUEUE_LIFECYCLE.lock_safe());
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;

    // The shortcut plugin dispatches synchronously to the event loop while
    // holding its own lock. Run it there, outside every lifecycle lock.
    let (sender, mut result) = tauri::async_runtime::channel(1);
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = sender.try_send(prepare_windows(&handle, id));
    })
    .map_err(|e| e.to_string())?;
    result.recv().await.ok_or("Window unavailable")?
}

fn prepare_windows(app: &AppHandle, id: u32) -> Result<u32, String> {
    let page = app.state::<MainPage>();
    if !page.current(id) || crate::tray::closing() {
        return Err("Page changed".into());
    }
    if page.ready.load(Ordering::Acquire) != 0 {
        app.global_shortcut().unregister_all().map_err(|e| e.to_string())?;
    }
    if let Some(window) = app.get_webview_window(QUEUE_WINDOW) {
        window.destroy().map_err(|e| e.to_string())?;
    }
    page.ready.store(id, Ordering::Release);
    page.check(id)?;
    Ok(id)
}

#[tauri::command]
pub fn get_accent() -> Option<String> {
    read_accent()
}

#[tauri::command]
pub fn set_denoise(state: State<'_, AppState>, on: bool) {
    state.shared.denoise.store(on, Ordering::Relaxed);
}

#[tauri::command]
pub fn set_vad(state: State<'_, AppState>, gate: f32) {
    state.shared.vad_bits.store(gate.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

#[tauri::command]
pub fn set_mute(
    state: State<'_, AppState>,
    on: bool,
    attempt: u32,
    revision: u32,
) -> crate::state::MuteStatus {
    let status = state.shared.request_mute(on, attempt, revision);
    if status.muted {
        if let Some(output) = state.output.lock_safe().as_ref() {
            output.sink().reset_voice();
        }
    }
    status
}

#[tauri::command]
pub fn set_code(state: State<'_, AppState>, code: String) {
    *state.shared.code.lock_safe() = code.trim().to_string();
}

#[tauri::command]
pub async fn list_inputs() -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(audio::list_inputs).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn default_output() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(audio::default_output).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_outputs() -> Result<Vec<String>, String> {
    // Device enumeration talks to the OS audio stack and can take hundreds of milliseconds.
    tauri::async_runtime::spawn_blocking(audio::list_outputs).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_gain(state: State<'_, AppState>, gain: f32) {
    if let Some(o) = state.output.lock_safe().as_ref() {
        o.set_gain(gain.max(0.0));
    }
}

#[tauri::command]
pub fn set_output_device(state: State<'_, AppState>, device: Option<String>) {
    if let Some(o) = state.output.lock_safe().as_ref() {
        o.set_device(device);
    }
}

#[tauri::command]
pub async fn open_queue(app: AppHandle, page_id: u32, title: String) -> tauri::Result<()> {
    // WebView2 can deadlock if built from the Windows event loop. Keep lookup and construction
    // together on the blocking pool so a double click cannot start two builds for the same label.
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = QUEUE_LIFECYCLE.lock_safe();
        if app.state::<MainPage>().check(page_id).is_err() {
            return Err(tauri::Error::WebviewNotFound);
        }
        if let Some(queue) = app.get_webview_window(QUEUE_WINDOW) {
            queue.set_title(&title)?;
            return show_window(&queue);
        }
        WebviewWindowBuilder::new(&app, QUEUE_WINDOW, WebviewUrl::App("queue.html".into()))
            .title(title)
            .inner_size(570.0, 640.0)
            .min_inner_size(420.0, 400.0)
            .resizable(true)
            .decorations(true)
            .prevent_overflow()
            .center()
            .focused(true)
            .build()?;
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn pick_tracks(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Vec<crate::player::Selection>, String> {
    // Bind the dialog to the live native parent on the UI thread (AppKit resolves its NSView
    // here). Only pass the future back to the async worker, never wait on the UI thread.
    let (sender, mut dialog) = tauri::async_runtime::channel(1);
    app.run_on_main_thread(move || {
        let parent = window.get_webview_window(QUEUE_WINDOW).unwrap_or(window);
        if parent.label() == QUEUE_WINDOW {
            if let Err(e) = show_window(&parent) {
                log::warn!("could not restore the queue before file selection: {e}");
            }
        }
        let picker = rfd::AsyncFileDialog::new()
            .set_parent(&parent)
            .add_filter("Audio", AUDIO_EXTENSIONS)
            .pick_files();
        let _ = sender.try_send(picker);
    })
    .map_err(|e| e.to_string())?;
    let picker = dialog.recv().await.ok_or("File dialog unavailable")?;
    let files = picker.await.unwrap_or_default();
    if files.iter().any(|file| !audio_path(file.path())) {
        return Err("Select supported local audio files".into());
    }
    let mut tracks = state.tracks.lock_safe();
    Ok(files.into_iter().map(|file| tracks.add(file.path().to_owned())).collect())
}

#[tauri::command]
pub fn remove_track(state: State<'_, AppState>, id: u64) {
    state.tracks.lock_safe().paths.remove(&id);
}

#[tauri::command]
pub fn play_clip(state: State<'_, AppState>, id: u64, generation: u64) -> Result<(), String> {
    let path = state.tracks.lock_safe().paths.get(&id).cloned().ok_or("Unknown track")?;
    let output = state.output.lock_safe();
    if !state.shared.mix_ready() {
        return Err("Waiting for phone".into());
    }
    output.as_ref().ok_or("Disconnected")?.music().play(id, generation, path)
}

#[tauri::command]
pub fn pause_clip(state: State<'_, AppState>, id: u64, generation: u64, paused: bool) -> Result<(), String> {
    let output = state.output.lock_safe();
    output.as_ref().ok_or("Disconnected")?.music().set_paused(id, generation, paused)
}

#[tauri::command]
pub fn seek_clip(
    state: State<'_, AppState>,
    id: u64,
    generation: u64,
    next_generation: u64,
    position_ms: u64,
    paused: bool,
) -> Result<(), String> {
    let path = state.tracks.lock_safe().paths.get(&id).cloned().ok_or("Unknown track")?;
    let output = state.output.lock_safe();
    output.as_ref().ok_or("Disconnected")?.music().seek(
        id,
        generation,
        next_generation,
        position_ms,
        path,
        paused,
    )
}

#[tauri::command]
pub fn set_clip_volume(state: State<'_, AppState>, percent: u32) {
    state.shared.clip_volume.store(percent.min(100), Ordering::Relaxed);
}

#[tauri::command]
pub fn stop_clip(state: State<'_, AppState>) {
    if let Some(output) = state.output.lock_safe().as_ref() {
        output.music().stop();
    }
}

#[tauri::command]
pub fn set_monitor(state: State<'_, AppState>, on: bool, device: Option<String>, input: Option<String>) {
    if let Some(o) = state.output.lock_safe().as_ref() {
        o.set_monitor(on, device, input);
    }
}

/// Start the LAN discovery broadcast loop. It stays up for the life of the app (also while
/// connected: that is how the UI notices the phone moving to another IP). Idempotent.
#[tauri::command]
pub fn start_discovery(app: AppHandle, state: State<'_, AppState>, page_id: u32) -> Result<(), String> {
    let mut guard = state.discovery.lock_safe();
    app.state::<MainPage>().check(page_id)?;
    if guard.is_some() {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || discovery_loop(app, stop2));
    *guard = Some(Worker { stop, handle: Some(handle) });
    Ok(())
}

#[tauri::command]
pub async fn connect(
    app: AppHandle,
    page_id: u32,
    target: PhoneTarget,
    device: String,
    monitor_device: Option<String>,
    buffer: Option<usize>,
    gain: Option<f32>,
) -> Result<(), String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        connect_blocking(handle, page_id, target, device, monitor_device, buffer, gain)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The blocking half of [`connect`]: joins the previous worker and opens the output device.
fn connect_blocking(
    app: AppHandle,
    page_id: u32,
    target: PhoneTarget,
    device: String,
    monitor_device: Option<String>,
    buffer: Option<usize>,
    gain: Option<f32>,
) -> Result<(), String> {
    if device.trim().is_empty() {
        return Err("Missing audio output".into());
    }
    let state = app.state::<AppState>();
    let _lifecycle = state.lifecycle.lock_safe();
    let page = app.state::<MainPage>();
    page.check(page_id)?;
    // Take the old worker out, then join it *after* dropping the net lock.
    let old = state.net.lock_safe().take();
    if let Some(mut w) = old {
        w.stop();
    }
    // A code is valid only for the previous worker's commit and reveal.
    state.shared.code.lock_safe().clear();
    // Access the key store on the blocking worker, before opening any output devices.
    // Leave the cache empty on error so that a later connection retries the read.
    let (cid, identity) = {
        let mut credentials = state.credentials.lock_safe();
        let loaded = match credentials.as_ref() {
            Some(loaded) => loaded,
            None => credentials.insert(load_credentials()?),
        };
        (loaded.id.clone(), loaded.identity.clone())
    };
    // A vault prompt may have outlived its document.
    page.check(page_id)?;
    // A network retry replaces only the phone worker. Manual disconnect drops the output.
    let sink = state
        .output
        .lock_safe()
        .get_or_insert_with(|| {
            state.shared.reset_mute();
            audio::Output::start(
                app.clone(),
                buffer.unwrap_or(3).clamp(1, 40),
                Some(device),
                monitor_device,
                gain.unwrap_or(1.5),
                state.shared.clone(),
            )
        })
        .sink();

    let shared = state.shared.clone();
    let cname = state.client_name.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    // `state` borrows `app`, so the net thread gets its own handle rather than moving this one.
    let net_app = app.clone();
    let handle = std::thread::spawn(move || {
        if let Err(e) = net_loop(&net_app, &target, &cid, &cname, &identity, &shared, &stop2, &sink) {
            sink.reset_voice();
            log::warn!("net_loop ended: {e}");
            let _ = net_app.emit(
                "net-error",
                crate::events::NetError { attempt: target.attempt, storage: e.starts_with("storage:") },
            );
        }
    });
    *state.net.lock_safe() = Some(Worker { stop, handle: Some(handle) });
    Ok(())
}

#[tauri::command]
pub async fn disconnect(app: AppHandle, page_id: u32) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _lifecycle = state.lifecycle.lock_safe();
        app.state::<MainPage>().check(page_id)?;
        stop_transport(&state);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

// The caller holds the lifecycle lock. Join outside the worker and output locks.
fn stop_transport(state: &AppState) {
    let old = state.net.lock_safe().take();
    let out = state.output.lock_safe().take();
    // Shut the local gate and signal both workers before waiting for either
    // one. No worker mutex is held while a destructor joins its thread.
    state.shared.muted.store(true, Ordering::Release);
    if let Some(w) = &old {
        w.stop.store(true, Ordering::Relaxed);
    }
    drop(out);
    if let Some(mut w) = old {
        w.stop();
    }
    state.shared.reset_mute();
    state.shared.code.lock_safe().clear();
}

fn stop_platform(state: &AppState) {
    let disc = state.discovery.lock_safe().take();
    if let Some(mut w) = disc {
        w.stop();
    }
    let ids = std::mem::take(&mut *state.pulse_modules.lock_safe());
    teardown_virtual_mic(&ids);
}

pub(crate) fn shutdown(app: &AppHandle) {
    let state = app.state::<AppState>();
    let _lifecycle = state.lifecycle.lock_safe();
    stop_transport(&state);
    stop_platform(&state);
}

#[tauri::command]
pub async fn reset(app: AppHandle, page_id: u32) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _lifecycle = state.lifecycle.lock_safe();
        app.state::<MainPage>().check(page_id)?;
        crate::tray::begin_reset()?;
        stop_transport(&state);
        state.credentials.lock_safe().take();
        // A locked vault aborts the reset. Discovery and the virtual mic must
        // remain available to the user in that case.
        if let Err(error) = reset_storage() {
            crate::tray::end_reset(false);
            return Err(error);
        }
        stop_platform(&state);
        drop(_lifecycle);
        crate::tray::end_reset(true);
        app.request_restart();
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_webview_cannot_restart_a_retired_transport() {
        let page = MainPage::default();
        assert!(!page.accepts(0));
        page.generation.store(1, Ordering::Release);
        assert!(!page.accepts(1));
        page.ready.store(1, Ordering::Release);
        assert!(page.accepts(1));
        page.generation.store(2, Ordering::Release);
        assert!(!page.accepts(1) && !page.accepts(2));
        page.ready.store(2, Ordering::Release);
        assert!(!page.accepts(1) && page.accepts(2));
    }
}
