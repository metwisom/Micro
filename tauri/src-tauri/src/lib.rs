// Micro — Tauri client backend.
// Rust handles UDP networking, discovery and native audio decode (Opus + RNNoise) with
// packet-loss concealment, and plays the result through cpal; the webview only renders the UI.
//
// Module map, roughly outermost-in:
//
//   commands  the `invoke` surface the webview calls, plus the orderly shutdown
//   tray      tray icon/menu and the "window must stay reachable" rule
//   net       the connection: pairing, key exchange, control channel, audio receive
//   discovery LAN broadcast/reply loop
//   audio     native cpal output, monitoring and device switching
//   player    track selection, bounded audio buffer and playback events
//   decoder   streaming file decoding and conversion to mono 48 kHz
//   jitter    reorder buffer with Opus FEC/PLC
//   link      the connected UDP socket and the sealed control send
//   crypto    key derivation, auth tags, the small wire encodings
//   proto     wire constants, nonce layouts, counter and mute rules  (mirrored on the phone)
//   store     identity, pinned keys and counters that survive restarts
//   state     what the threads share; Tauri's managed state
//   events    the payload structs emitted to the webview
//   platform  the per-OS bits (hostname, accent colour, Linux virtual mic)
//   rnnoise   safe wrapper over the vendored C denoiser
//
// `proto`, `crypto` and `jitter` are deliberately free of I/O and app state: the invariants the two
// implementations must agree on are unit-tested there, next to the code they constrain.

use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, Mutex};

use tauri::{Emitter, Manager};

mod audio;
mod collections;
mod commands;
mod crypto;
mod decoder;
mod discovery;
mod events;
mod imports;
mod jitter;
mod link;
mod memory_profile;
mod net;
mod platform;
mod player;
mod proto;
mod rnnoise;
mod state;
mod store;
mod tray;

use state::{AppState, LockExt, Shared};

// Fast small-allocation allocator (the audio path allocates a couple of tiny buffers per frame).
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Tauri checks plugin permissions separately, but without an app ACL manifest every local
// webview could also invoke our own commands. The queue only needs the event and window plugins.
fn main_only(handler: impl Fn(tauri::ipc::Invoke) -> bool) -> impl Fn(tauri::ipc::Invoke) -> bool {
    move |invoke| invoke.message.webview_ref().label() == "main" && handler(invoke)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Install our process-local ALSA aliases before Tauri or an audio worker starts.
    #[cfg(target_os = "linux")]
    platform::prepare_audio();

    let state = AppState {
        client_name: platform::hostname(),
        credentials: Mutex::new(None),
        shared: Arc::new(Shared {
            clip_volume: AtomicU32::new(100),
            denoise: AtomicBool::new(true),
            vad_bits: AtomicU32::new(0.0f32.to_bits()),
            muted: AtomicBool::new(true),
            mute: Mutex::default(),
            code: Mutex::new(String::new()),
        }),
        lifecycle: Mutex::new(()),
        net: Mutex::new(None),
        discovery: Mutex::new(None),
        output: Mutex::new(None),
        tracks: Mutex::default(),
        pulse_modules: Mutex::new(Vec::new()),
    };

    tauri::Builder::default()
        // Launching a second copy raises the running one instead (and rescues it if it drifted
        // off-screen), which is also the user's way out of an unreachable window.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                if let Err(e) = tray::show_window(&w) {
                    log::warn!("could not restore the main window: {e}");
                }
            }
        }))
        .plugin(tauri_plugin_log::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .manage(state)
        .manage(imports::DropInbox::default())
        .manage(commands::MainPage::default())
        .on_page_load(|view, payload| {
            if view.label() == "main" && payload.event() == tauri::webview::PageLoadEvent::Started {
                commands::page_started(view.app_handle());
            }
        })
        .setup(move |app| {
            // Recover only after winning single-instance ownership.
            let migrated_pins = store::migrate_legacy_pins();
            if migrated_pins > 0 {
                log::info!("migrated {migrated_pins} pin(s) from the 1.0.0 layout");
            }
            tray::build_tray(app.handle())?;
            // Linux: spin up a virtual mic (null-sink + remap source). No-op elsewhere.
            let ids = platform::setup_virtual_mic();
            *app.state::<AppState>().pulse_modules.lock_safe() = ids;
            Ok(())
        })
        .on_window_event(|window, event| match (window.label(), event) {
            ("main", tauri::WindowEvent::CloseRequested { api, .. }) => {
                api.prevent_close();
                let _ = window.hide();
            }
            (commands::QUEUE_WINDOW, tauri::WindowEvent::DragDrop(event)) => {
                imports::handle_drop(window, event)
            }
            (commands::QUEUE_WINDOW, tauri::WindowEvent::Destroyed) => {
                if let Err(e) = window.emit_to("main", "queue-closed", ()) {
                    log::warn!("could not notify the main window of queue closure: {e}");
                }
            }
            _ => {}
        })
        .invoke_handler(main_only(tauri::generate_handler![
            commands::prepare_main,
            commands::get_accent,
            commands::set_denoise,
            commands::set_vad,
            commands::set_mute,
            commands::set_code,
            commands::list_outputs,
            commands::list_inputs,
            commands::default_output,
            commands::set_gain,
            commands::open_queue,
            collections::load_queues,
            collections::save_queues,
            imports::import_drop,
            imports::track_durations,
            commands::pick_tracks,
            commands::remove_track,
            commands::play_clip,
            commands::pause_clip,
            commands::seek_clip,
            commands::set_clip_volume,
            commands::stop_clip,
            commands::set_output_device,
            commands::set_monitor,
            commands::start_discovery,
            commands::connect,
            commands::disconnect,
            memory_profile::memory_profile,
            commands::reset,
            tray::ack_quit,
            tray::cancel_quit,
            tray::finish_quit,
            tray::update_tray,
            tray::set_tray_icon,
        ]))
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Route platform quit requests through the same queue flush as
            // the tray. Only the completed teardown may release the event
            // loop. In particular, never join an audio or UI worker here.
            if let tauri::RunEvent::ExitRequested { api, .. } = event {
                if !tray::exit_ready() {
                    api.prevent_exit();
                    tray::request_quit(app_handle);
                }
            }
        });
}
