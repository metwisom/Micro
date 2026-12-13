//! Accept file paths from the OS only. Webviews can redeem a drop once by ID,
//! but cannot supply arbitrary paths to the decoder or metadata reader.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{DragDropEvent, Emitter, Manager, State, Window};

use crate::collections::audio_path;
use crate::commands::QUEUE_WINDOW;
use crate::player::Selection;
use crate::state::{AppState, LockExt};

#[derive(Default)]
pub(crate) struct DropInbox(Mutex<Pending>);

#[derive(Default)]
struct Pending {
    next: u64,
    files: BTreeMap<u64, Vec<PathBuf>>,
}

impl Pending {
    fn insert(&mut self, paths: Vec<PathBuf>) -> u64 {
        // Bound unclaimed drops even if the main webview stops responding.
        if self.files.len() >= 16 {
            self.files.pop_first();
        }
        self.next += 1;
        self.files.insert(self.next, paths);
        self.next
    }
}

pub(crate) fn handle_drop(window: &Window, event: &DragDropEvent) {
    let entered = match event {
        DragDropEvent::Enter { .. } => true,
        DragDropEvent::Leave | DragDropEvent::Drop { .. } => false,
        _ => return,
    };
    if let Err(e) = window.emit_to(QUEUE_WINDOW, "file-hover", entered) {
        log::warn!("drop indicator unavailable: {e}");
    }
    if let DragDropEvent::Drop { paths, .. } = event {
        let inbox = window.state::<DropInbox>();
        let token = inbox.0.lock_safe().insert(paths.clone());
        if let Err(e) = window.emit_to("main", "audio-drop", token) {
            inbox.0.lock_safe().files.remove(&token);
            log::warn!("drop delivery failed: {e}");
        }
    }
}

#[derive(serde::Serialize)]
pub(crate) struct Imported {
    tracks: Vec<Selection>,
    skipped: usize,
}

fn accepted(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.into_iter().filter(|path| audio_path(path) && path.is_file()).collect()
}

#[tauri::command]
pub(crate) async fn import_drop(
    state: State<'_, AppState>,
    inbox: State<'_, DropInbox>,
    token: u64,
) -> Result<Imported, String> {
    let paths = inbox.0.lock_safe().files.remove(&token).ok_or("Unknown drop")?;
    let total = paths.len();
    let files =
        tauri::async_runtime::spawn_blocking(move || accepted(paths)).await.map_err(|e| e.to_string())?;
    let skipped = total - files.len();
    let mut library = state.tracks.lock_safe();
    let tracks = files.into_iter().map(|path| library.add(path)).collect();
    Ok(Imported { tracks, skipped })
}

#[tauri::command]
pub(crate) async fn track_durations(
    state: State<'_, AppState>,
    ids: Vec<u64>,
) -> Result<Vec<(u64, Option<u64>)>, String> {
    if ids.len() > 32 {
        return Err("Metadata batch too large".into());
    }
    let files = {
        let library = state.tracks.lock_safe();
        ids.into_iter()
            .filter_map(|id| library.paths.get(&id).cloned().map(|path| (id, path)))
            .collect::<Vec<_>>()
    };
    tauri::async_runtime::spawn_blocking(move || {
        files.into_iter().map(|(id, path)| (id, crate::decoder::duration_ms(&path))).collect()
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dropped_audio_files_are_accepted_in_original_order() {
        let dir = std::env::temp_dir().join(format!("micro-drop-{}.wav", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("a.wav");
        let b = dir.join("b.MP3");
        let c = dir.join("c.exe");
        for file in [&a, &b, &c] {
            std::fs::write(file, b"").unwrap();
        }
        let paths = vec![b.clone(), dir.clone(), c, dir.join("missing.mp3"), a.clone()];
        assert_eq!(accepted(paths), [b, a]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tokens_are_distinct_and_unclaimed_drops_are_bounded() {
        let mut inbox = Pending::default();
        for _ in 0..20 {
            inbox.insert(Vec::new());
        }
        assert_eq!(inbox.files.len(), 16);
        assert!(inbox.files.remove(&1).is_none());
        assert!(inbox.files.remove(&20).is_some());
        assert!(inbox.files.remove(&20).is_none());
    }
}
