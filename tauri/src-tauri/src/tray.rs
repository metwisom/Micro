//! The tray icon, its menu, and the rule that the main window must always be reachable.
//!
//! The menu labels come from the webview (it owns the translations), so the menu is rebuilt from
//! the frontend rather than composed here.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use crate::state::LockExt;

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuitPhase {
    Idle,
    Waiting,
    Saving,
    Confirm,
    ConfirmSaving,
    Resetting,
    Closing,
    Closed,
}

struct Quit {
    id: u32,
    phase: QuitPhase,
    requested_at: Option<Instant>,
}

impl Quit {
    const fn new() -> Self {
        Self { id: 0, phase: QuitPhase::Idle, requested_at: None }
    }

    fn begin(&mut self) -> Option<u32> {
        if self.phase != QuitPhase::Idle {
            return None;
        }
        self.id = self.id.wrapping_add(1).max(1);
        self.phase = QuitPhase::Waiting;
        self.requested_at = Some(Instant::now());
        Some(self.id)
    }

    fn change(&mut self, id: u32, from: QuitPhase, to: QuitPhase) -> bool {
        if self.id != id || self.phase != from {
            return false;
        }
        self.phase = to;
        true
    }

    fn saving(&mut self, id: u32, to: QuitPhase) -> bool {
        self.change(id, QuitPhase::Saving, to) || self.change(id, QuitPhase::ConfirmSaving, to)
    }

    fn cancel(&mut self, id: u32) {
        // A reset can already be draining imports when a tray click arrives,
        // before the renderer has even acknowledged that quit request.
        if !self.change(id, QuitPhase::Waiting, QuitPhase::Idle) {
            self.saving(id, QuitPhase::Idle);
        }
    }

    fn retry_prompt(&mut self, now: Instant) -> Option<u32> {
        // A responsive editor may still be importing or waiting for the user.
        // Only a new, explicit click can offer to discard a stalled save.
        if self.phase == QuitPhase::Saving
            && self
                .requested_at
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(30))
        {
            self.phase = QuitPhase::ConfirmSaving;
            Some(self.id)
        } else {
            None
        }
    }

    fn page_changed(&mut self) {
        // Only the old renderer's cancellable request is obsolete. A committed
        // shutdown or a reset must still run to completion.
        if matches!(
            self.phase,
            QuitPhase::Waiting | QuitPhase::Saving | QuitPhase::Confirm | QuitPhase::ConfirmSaving
        ) {
            self.phase = QuitPhase::Idle;
        }
    }

    fn begin_reset(&mut self) -> Result<(), String> {
        if self.phase != QuitPhase::Idle {
            return Err("Shutdown already in progress".into());
        }
        self.phase = QuitPhase::Resetting;
        Ok(())
    }

    fn end_reset(&mut self, success: bool) {
        if self.phase == QuitPhase::Resetting {
            self.phase = if success { QuitPhase::Closed } else { QuitPhase::Idle };
        }
    }
}

static QUIT: Mutex<Quit> = Mutex::new(Quit::new());
static QUIT_WARNING: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn page_changed() {
    QUIT.lock_safe().page_changed();
}

pub(crate) fn begin_reset() -> Result<(), String> {
    QUIT.lock_safe().begin_reset()
}

pub(crate) fn end_reset(success: bool) {
    QUIT.lock_safe().end_reset(success);
}

pub(crate) fn closing() -> bool {
    matches!(QUIT.lock_safe().phase, QuitPhase::Resetting | QuitPhase::Closing | QuitPhase::Closed)
}

pub(crate) fn exit_ready() -> bool {
    QUIT.lock_safe().phase == QuitPhase::Closed
}

fn shutdown(app: AppHandle) {
    // Let the event loop keep handling worker events until all joins complete.
    // No tray lock may be held while waiting for the app lifecycle lock.
    tauri::async_runtime::spawn_blocking(move || {
        crate::commands::shutdown(&app);
        QUIT.lock_safe().phase = QuitPhase::Closed;
        app.exit(0);
    });
}

fn raise_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = show_window(&window) {
            log::warn!("could not show the quit prompt: {error}");
        }
    }
}

#[tauri::command]
pub fn ack_quit(app: AppHandle, id: u32, reveal: bool) -> bool {
    let from = if reveal { QuitPhase::Saving } else { QuitPhase::Waiting };
    let accepted = QUIT.lock_safe().change(id, from, QuitPhase::Saving);
    if accepted && reveal {
        raise_main(&app);
    }
    accepted
}

#[tauri::command]
pub fn cancel_quit(id: u32) {
    QUIT.lock_safe().cancel(id);
}

#[tauri::command]
pub fn finish_quit(app: AppHandle, id: u32) {
    if QUIT.lock_safe().saving(id, QuitPhase::Closing) {
        shutdown(app);
    }
}

pub(crate) fn request_quit(app: &AppHandle) {
    let request = QUIT.lock_safe().begin();
    let Some(id) = request else {
        let stalled = QUIT.lock_safe().retry_prompt(Instant::now());
        if let Some(id) = stalled {
            let app = app.clone();
            std::thread::spawn(move || confirm_discard(app, id, QuitPhase::ConfirmSaving));
        } else if !closing() {
            raise_main(app);
        }
        return;
    };
    let delivered = app.emit_to("main", "queue-quit", id).is_ok();
    let app = app.clone();
    std::thread::spawn(move || {
        if delivered {
            std::thread::sleep(Duration::from_secs(5));
        }
        // Only a missing acknowledgement invokes the native fallback. A responsive
        // webview may take arbitrarily long to finish a picker, import or disk write.
        if QUIT.lock_safe().change(id, QuitPhase::Waiting, QuitPhase::Confirm) {
            confirm_discard(app, id, QuitPhase::Confirm);
        }
    });
}

fn confirm_discard(app: AppHandle, id: u32, phase: QuitPhase) {
    let warning = QUIT_WARNING
        .lock_safe()
        .clone()
        .unwrap_or_else(|| "Micro is not responding. Quit and lose unsaved queue changes?".to_owned());
    let answer = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Micro")
        .set_description(warning)
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    let next = if answer == rfd::MessageDialogResult::Yes {
        QuitPhase::Closing
    } else if phase == QuitPhase::ConfirmSaving {
        QuitPhase::Saving
    } else {
        QuitPhase::Idle
    };
    if QUIT.lock_safe().change(id, phase, next) && next == QuitPhase::Closing {
        shutdown(app);
    }
}

/// The app icon decoded to RGBA8 once (embedded at compile time).
fn app_icon_rgba() -> &'static (Vec<u8>, u32, u32) {
    static ICON: std::sync::OnceLock<(Vec<u8>, u32, u32)> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        let bytes: &[u8] = include_bytes!("../icons/64x64.png");
        // EXPAND turns an indexed PNG into RGB(A) and widens sub-8-bit samples; it does NOT turn
        // 8-bit grayscale into RGB, so every colour type the decoder can still hand back is
        // converted explicitly below. Rebranding is a normal thing to do with a public repo, and
        // both GIMP and ImageMagick write grayscale by default for a monochrome source.
        let mut decoder = png::Decoder::new(bytes);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().expect("tray icon png");
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("tray icon frame");
        let (w, h) = (info.width, info.height);
        let n = info.buffer_size();
        let px_count = (w as usize) * (h as usize);
        let expand = |src: &[u8], stride: usize, to_rgba: fn(&[u8]) -> [u8; 4]| {
            let mut o = Vec::with_capacity(px_count * 4);
            for px in src.chunks_exact(stride) {
                o.extend_from_slice(&to_rgba(px));
            }
            o
        };
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf[..n].to_vec(),
            png::ColorType::Rgb => expand(&buf[..n], 3, |p| [p[0], p[1], p[2], 255]),
            png::ColorType::Grayscale => expand(&buf[..n], 1, |p| [p[0], p[0], p[0], 255]),
            png::ColorType::GrayscaleAlpha => expand(&buf[..n], 2, |p| [p[0], p[0], p[0], p[1]]),
            // Indexed is expanded away by EXPAND above, so this is unreachable in practice. Return
            // a correctly sized opaque block rather than a buffer of the wrong length: the caller
            // indexes it by pixel, and a short one would abort the app at the first tray update.
            other => {
                log::warn!("tray icon has an unsupported colour type ({other:?}); drawing it blank");
                vec![0u8; px_count * 4]
            }
        };
        // Not a debug_assert: release is the profile where a short buffer would index out of
        // bounds in `tray_image`, so the check has to exist there too.
        let rgba = if rgba.len() == px_count * 4 {
            rgba
        } else {
            log::error!("tray icon decoded to {} bytes, expected {}", rgba.len(), px_count * 4);
            vec![0u8; px_count * 4]
        };
        (rgba, w, h)
    })
}

/// Tray icon = the app icon with a colored status dot (active / muted / idle) in the corner.
fn tray_image(rgb: [u8; 3]) -> tauri::image::Image<'static> {
    let (base, w, h) = app_icon_rgba();
    let mut rgba = base.clone();
    let (w, h) = (*w, *h);
    let radius = w as f32 * 0.17;
    let cx = w as f32 - radius - 2.0;
    let cy = h as f32 - radius - 2.0;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let i = ((y * w + x) * 4) as usize;
            if dist <= radius {
                rgba[i] = rgb[0];
                rgba[i + 1] = rgb[1];
                rgba[i + 2] = rgb[2];
                rgba[i + 3] = 255;
            } else if dist <= radius + 1.3 {
                // white ring for contrast against the icon
                rgba[i] = 255;
                rgba[i + 1] = 255;
                rgba[i + 2] = 255;
                rgba[i + 3] = 255;
            }
        }
    }
    tauri::image::Image::new_owned(rgba, w, h)
}

#[tauri::command]
pub fn set_tray_icon(app: AppHandle, state: String) {
    let rgb = match state.as_str() {
        "active" => [0x3e, 0xcf, 0x8e],
        "muted" => [0xc4, 0x2b, 0x1c],
        _ => [0x9a, 0xa0, 0xa6],
    };
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_icon(Some(tray_image(rgb)));
    }
}

#[tauri::command]
pub fn update_tray(
    app: AppHandle,
    show: String,
    quit: String,
    quit_warning: String,
    disconnect: Option<String>,
    status: Option<String>,
) -> tauri::Result<()> {
    *QUIT_WARNING.lock_safe() = Some(quit_warning);
    rebuild_tray_menu(&app, &show, &quit, disconnect.as_deref(), status.as_deref())
}

fn rebuild_tray_menu(
    app: &AppHandle,
    show: &str,
    quit: &str,
    disconnect: Option<&str>,
    status: Option<&str>,
) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};

    let mut b = MenuBuilder::new(app);
    if let Some(s) = status {
        let item = MenuItemBuilder::with_id("status", s).enabled(false).build(app)?;
        b = b.item(&item).separator();
    }
    let show_i = MenuItemBuilder::with_id("show", show).build(app)?;
    b = b.item(&show_i);
    if let Some(d) = disconnect {
        let di = MenuItemBuilder::with_id("disconnect", d).build(app)?;
        b = b.item(&di);
    }
    let quit_i = MenuItemBuilder::with_id("quit", quit).build(app)?;
    b = b.separator().item(&quit_i);

    let menu = b.build()?;
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(menu))?;
    }
    Ok(())
}

/// Show the window and guarantee it is reachable. A window can end up outside every monitor without
/// the webview ever getting a say — the screen it lived on was unplugged, or the OS parked it while
/// minimized — and then "Show" would helpfully raise something nobody can see. Re-centre in that case.
pub(crate) fn show_window(w: &tauri::WebviewWindow) -> tauri::Result<()> {
    // On Windows a minimized window can have a temporary off-screen position.
    let restored = w.unminimize();
    let on_screen = (|| -> tauri::Result<bool> {
        let pos = w.outer_position()?;
        let size = w.outer_size()?;
        Ok(w.available_monitors()?.iter().any(|m| {
            let (mp, ms) = (m.position(), m.size());
            // Require the title bar to be on the monitor and enough width to grab it by.
            let margin = (size.width as i32 / 2).min(80);
            pos.x >= mp.x - margin
                && pos.x <= mp.x + ms.width as i32 - margin
                && pos.y >= mp.y
                && pos.y <= mp.y + ms.height as i32 - 40
        }))
    })()
    .unwrap_or(true); // can't tell (no monitor info) → leave the window where it is

    if !on_screen {
        log::warn!("window was off-screen — re-centering it");
        let _ = w.center();
    }
    // Always try all three operations, even when the window manager refused one of them.
    restored.and(w.show()).and(w.set_focus())
}

pub(crate) fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    use tauri::tray::TrayIconBuilder;

    let show = MenuItemBuilder::with_id("show", "Show").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
    let menu = MenuBuilder::new(app).items(&[&show, &quit]).build()?;

    let mut builder =
        TrayIconBuilder::with_id("main").menu(&menu).on_menu_event(|app, event| match event.id().as_ref() {
            "show" => {
                if let Some(w) = app.get_webview_window("main") {
                    if let Err(e) = show_window(&w) {
                        log::warn!("could not restore the main window: {e}");
                    }
                }
            }
            "disconnect" => {
                let _ = app.emit("tray-action", "disconnect");
            }
            "quit" => request_quit(app),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_write_and_a_second_click_never_force_quit() {
        let mut quit = Quit::new();
        let id = quit.begin().unwrap();
        assert!(quit.change(id, QuitPhase::Waiting, QuitPhase::Saving));
        assert!(quit.begin().is_none());
        assert!(!quit.change(id, QuitPhase::Waiting, QuitPhase::Confirm));
        assert!(quit.change(id, QuitPhase::Saving, QuitPhase::Idle));
        let next = quit.begin().unwrap();
        assert!(quit.change(next, QuitPhase::Waiting, QuitPhase::Saving));
        assert!(!quit.change(id, QuitPhase::Saving, QuitPhase::Idle));
    }

    #[test]
    fn native_fallback_rejects_late_acknowledgement() {
        let mut quit = Quit::new();
        let id = quit.begin().unwrap();
        assert!(quit.change(id, QuitPhase::Waiting, QuitPhase::Confirm));
        assert!(!quit.change(id, QuitPhase::Waiting, QuitPhase::Saving));
        assert!(quit.change(id, QuitPhase::Confirm, QuitPhase::Idle));
    }

    #[test]
    fn reload_abandons_a_dead_renderer_but_cannot_cancel_accepted_exit() {
        let mut quit = Quit::new();
        let old = quit.begin().unwrap();
        assert!(quit.change(old, QuitPhase::Waiting, QuitPhase::Saving));
        quit.page_changed();
        let current = quit.begin().unwrap();
        assert!(quit.change(current, QuitPhase::Waiting, QuitPhase::Saving));
        assert!(!quit.saving(old, QuitPhase::Closing));
        assert!(quit.saving(current, QuitPhase::Closing));
        quit.page_changed();
        assert!(quit.begin().is_none());
        assert!(quit.begin_reset().is_err());
    }

    #[test]
    fn an_interrupted_reset_allows_quit_but_a_successful_reset_owns_restart() {
        let mut quit = Quit::new();
        let early = quit.begin().unwrap();
        quit.cancel(early);
        quit.begin_reset().unwrap();
        quit.page_changed();
        assert!(quit.begin().is_none());
        quit.end_reset(false);
        let id = quit.begin().unwrap();
        quit.cancel(early);
        assert!(quit.begin_reset().is_err());
        assert!(quit.change(id, QuitPhase::Waiting, QuitPhase::Saving));
        assert!(quit.saving(id, QuitPhase::Idle));
        quit.begin_reset().unwrap();
        quit.end_reset(true);
        quit.page_changed();
        assert!(quit.begin().is_none());
    }

    #[test]
    fn saving_can_finish_or_be_cancelled_during_a_stalled_renderer_prompt() {
        for outcome in [QuitPhase::Closing, QuitPhase::Idle] {
            let mut quit = Quit::new();
            let id = quit.begin().unwrap();
            assert!(quit.change(id, QuitPhase::Waiting, QuitPhase::Saving));
            let requested = quit.requested_at.unwrap();
            assert!(quit.retry_prompt(requested + Duration::from_secs(29)).is_none());
            assert_eq!(quit.retry_prompt(requested + Duration::from_secs(30)), Some(id));
            assert!(quit.saving(id, outcome));
            assert!(!quit.change(id, QuitPhase::ConfirmSaving, QuitPhase::Closing));
        }
    }
}
