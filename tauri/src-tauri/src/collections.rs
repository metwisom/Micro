//! Persist queue order and file references, never the active player or a playback command.
//! Only Rust knows the paths. The webview sends session-local library handles.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::player::Library;
use crate::state::{AppState, LockExt};
use crate::store;

pub(crate) const AUDIO_EXTENSIONS: &[&str] = &["mp3", "wav", "flac", "m4a", "aac", "ogg", "opus"];
pub(crate) const FILE_NAME: &str = "music-queues.json";
const VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const INVALID: &str = "Invalid saved music queues";
const UNAVAILABLE: &str = "Music queue storage unavailable";

/// Shared by the picker, desktop drops and restore. Missing files must still pass
/// this check so an unplugged drive doesn't silently erase part of a queue.
pub(crate) fn audio_path(path: &Path) -> bool {
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        // Never initiate UNC authentication or open a device path on startup.
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else { return false };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            || parts.any(|part| part.as_os_str().as_encoded_bytes().contains(&b':'))
        {
            return false;
        }
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Snapshot<T> {
    selected_id: u64,
    queues: Vec<Queue<T>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Queue<T> {
    id: u64,
    name: String,
    tracks: Vec<T>,
}

impl<T> Snapshot<T> {
    fn validate(&self) -> Result<(), String> {
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for q in &self.queues {
            if q.id == 0
                || q.id >= (1 << 53) - 1
                || !ids.insert(q.id)
                || !names.insert(q.name.to_lowercase())
                || (q.name.is_empty() && q.id != 1)
                || q.name.trim() != q.name
                || q.name.encode_utf16().count() > 48
                || q.name.chars().any(char::is_control)
            {
                return Err(INVALID.into());
            }
        }
        if !ids.contains(&self.selected_id) {
            return Err(INVALID.into());
        }
        Ok(())
    }

    fn map_tracks<U>(self, mut convert: impl FnMut(T) -> Result<U, String>) -> Result<Snapshot<U>, String> {
        let mut queues = Vec::with_capacity(self.queues.len());
        for Queue { id, name, tracks } in self.queues {
            let tracks = tracks.into_iter().map(&mut convert).collect::<Result<_, _>>()?;
            queues.push(Queue { id, name, tracks });
        }
        Ok(Snapshot { selected_id: self.selected_id, queues })
    }
}

#[derive(Serialize)]
pub(crate) struct RestoredTrack {
    id: u64,
    name: String,
    missing: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    snapshot: Snapshot<SavedPath>,
}

// Keep ordinary JSON readable without losing non-Unicode native filenames.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedPath {
    Text(String),
    Native(OsString),
}

fn read_document(file: &Path) -> Result<Option<Document>, String> {
    let input = match File::open(file) {
        Ok(input) => input,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNAVAILABLE.into()),
    };
    let mut bytes = Vec::new();
    input.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(INVALID.into());
    }
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if doc.version != VERSION {
        return Err(INVALID.into());
    }
    doc.snapshot.validate()?;
    Ok(Some(doc))
}

// Independent of the audio, transport and lifecycle locks. A reset waits for an
// in-flight commit and prevents late commands from recreating a deleted profile.
enum Access {
    Unloaded,
    Ready,
    Reset,
}

struct QueueStore {
    access: Access,
    handles: Vec<u64>,
}

impl QueueStore {
    const fn new() -> Self {
        Self { access: Access::Unloaded, handles: Vec::new() }
    }

    fn load(
        &mut self,
        file: &Path,
        library: &Mutex<Library>,
    ) -> Result<Option<Snapshot<RestoredTrack>>, String> {
        if matches!(self.access, Access::Reset) {
            return Err(UNAVAILABLE.into());
        }
        // Don't allow a default, empty JS snapshot to replace unreadable data.
        self.access = Access::Unloaded;
        let prepared = read_document(file)?
            .map(|doc| {
                doc.snapshot.map_tracks(|saved| {
                    let path = match saved {
                        SavedPath::Text(text) => PathBuf::from(text),
                        SavedPath::Native(os) => PathBuf::from(os),
                    };
                    if !audio_path(&path) {
                        return Err(INVALID.into());
                    }
                    let missing = !path.is_file();
                    Ok((path, missing))
                })
            })
            .transpose()?;

        // All fallible I/O and validation finish before touching the library.
        // On a main-webview reload retire only handles belonging to its old snapshot.
        let mut library = library.lock_safe();
        for id in self.handles.drain(..) {
            library.paths.remove(&id);
        }
        let restored = prepared
            .map(|snapshot| {
                snapshot.map_tracks(|(path, missing)| {
                    let item = library.add(path);
                    self.handles.push(item.id);
                    Ok(RestoredTrack { id: item.id, name: item.name, missing })
                })
            })
            .transpose()?;
        self.access = Access::Ready;
        Ok(restored)
    }

    fn save(&mut self, file: &Path, library: &Mutex<Library>, snapshot: Snapshot<u64>) -> Result<(), String> {
        if !matches!(self.access, Access::Ready) {
            return Err(UNAVAILABLE.into());
        }
        snapshot.validate()?;
        let mut handles = HashSet::new();
        let library = library.lock_safe();
        let snapshot = snapshot.map_tracks(|id| {
            let path = library.paths.get(&id).ok_or("Unknown track")?;
            if !handles.insert(id) || !audio_path(path) {
                return Err(INVALID.into());
            }
            Ok(match path.to_str() {
                Some(text) => SavedPath::Text(text.to_owned()),
                None => SavedPath::Native(path.as_os_str().to_owned()),
            })
        })?;
        drop(library);
        let bytes = serde_json::to_vec(&Document { version: VERSION, snapshot }).map_err(|_| INVALID)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(INVALID.into());
        }
        store::write_private(file, &bytes)?;
        self.handles = handles.into_iter().collect();
        Ok(())
    }
}

static STORE: Mutex<QueueStore> = Mutex::new(QueueStore::new());

#[tauri::command]
pub(crate) async fn load_queues(app: AppHandle) -> Result<Option<Snapshot<RestoredTrack>>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = store::config_dir()?.join(FILE_NAME);
        STORE.lock_safe().load(&path, &app.state::<AppState>().tracks)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

#[tauri::command]
pub(crate) async fn save_queues(app: AppHandle, snapshot: Snapshot<u64>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = store::config_dir()?.join(FILE_NAME);
        STORE.lock_safe().save(&path, &app.state::<AppState>().tracks, snapshot)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

pub(crate) fn reset_storage() -> Result<(), String> {
    let mut store = STORE.lock_safe();
    store::reset_storage()?;
    store.access = Access::Reset;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp(ext: &str) -> PathBuf {
        std::env::temp_dir().join(format!("micro-очередь-{}.{ext}", uuid::Uuid::new_v4()))
    }

    fn snapshot(ids: Vec<u64>) -> Snapshot<u64> {
        Snapshot {
            selected_id: 7,
            queues: vec![
                Queue { id: 1, name: String::new(), tracks: vec![] },
                Queue { id: 7, name: "Эфир 🎵".into(), tracks: ids },
            ],
        }
    }

    #[test]
    fn restart_preserves_order_selection_duplicates_and_missing_files_without_leaking_paths() {
        let file = temp("json");
        let song = temp("WAV");
        let absent = temp("mp3");
        fs::write(&song, b"present").unwrap();
        {
            let library = Mutex::new(Library::default());
            let mut store = QueueStore::new();
            assert!(store.load(&file, &library).unwrap().is_none());
            let a = library.lock_safe().add(song.clone());
            let b = library.lock_safe().add(absent.clone());
            let c = library.lock_safe().add(song.clone());
            store.save(&file, &library, snapshot(vec![c.id, a.id, b.id])).unwrap();
        }
        let library = Mutex::new(Library::default());
        let unrelated = library.lock_safe().add(temp("flac")).id;
        let mut store = QueueStore::new();
        let restored = store.load(&file, &library).unwrap().unwrap();
        assert_eq!(restored.selected_id, 7);
        assert!(restored.queues[0].tracks.is_empty());
        assert_eq!(restored.queues[1].name, "Эфир 🎵");
        let tracks = &restored.queues[1].tracks;
        assert_eq!(tracks.len(), 3);
        assert_ne!(tracks[0].id, tracks[1].id);
        assert_eq!(tracks[0].name, song.file_name().unwrap().to_string_lossy());
        assert!(!tracks[0].missing && !tracks[1].missing && tracks[2].missing);
        let response = serde_json::to_value(&restored).unwrap();
        assert_eq!(response["selectedId"], 7);
        let item = &response["queues"][1]["tracks"][2];
        assert_eq!(item.as_object().unwrap().len(), 3);
        assert_eq!(item["name"], absent.file_name().unwrap().to_str().unwrap());
        assert_eq!(item["missing"], true);
        assert_eq!(item["id"], tracks[2].id);

        // Even a reorder while the drive is disconnected must preserve its path.
        store.save(&file, &library, snapshot(vec![tracks[2].id, tracks[1].id, tracks[0].id])).unwrap();
        fs::write(&absent, b"back online").unwrap();
        let reloaded = store.load(&file, &library).unwrap().unwrap();
        let first = &reloaded.queues[1].tracks[0];
        assert!(!first.missing);
        let lib = library.lock_safe();
        assert_eq!(lib.paths[&first.id], absent);
        assert_eq!(lib.paths.len(), 4);
        assert!(lib.paths.contains_key(&unrelated));
        assert!(!lib.paths.contains_key(&tracks[0].id));
        fs::remove_file(file).unwrap();
        fs::remove_file(song).unwrap();
        fs::remove_file(absent).unwrap();
    }

    #[test]
    fn invalid_or_stale_snapshot_cannot_overwrite_the_last_commit() {
        let library = Mutex::new(Library::default());
        let file = temp("json");
        let mut store = QueueStore::new();
        assert!(store.save(&file, &library, snapshot(vec![])).is_err());
        store.load(&file, &library).unwrap();
        let id = library.lock_safe().add(temp("flac")).id;
        store.save(&file, &library, snapshot(vec![id])).unwrap();
        let before = fs::read(&file).unwrap();
        assert!(store.save(&file, &library, snapshot(vec![id, id])).is_err());
        assert!(store.save(&file, &library, snapshot(vec![id + 1])).is_err());
        let mut duplicate = snapshot(vec![id]);
        duplicate.queues[0].id = 7;
        assert!(store.save(&file, &library, duplicate).is_err());
        let mut orphan = snapshot(vec![]);
        orphan.selected_id = 42;
        assert!(store.save(&file, &library, orphan).is_err());
        assert!(serde_json::from_str::<Snapshot<u64>>(
            r#"{"selectedId":1,"queues":[{"id":1,"name":"","tracks":["/tmp/file.wav"]}]}"#
        )
        .is_err());
        store.access = Access::Reset;
        assert!(store.save(&file, &library, snapshot(vec![])).is_err());
        assert!(store.load(&file, &library).is_err());
        assert_eq!(before, fs::read(&file).unwrap());
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn corrupt_or_unknown_document_disables_writes_and_leaves_existing_handles_intact() {
        let file = temp("json");
        let library = Mutex::new(Library::default());
        let mut store = QueueStore::new();
        store.load(&file, &library).unwrap();
        let id = library.lock_safe().add(temp("ogg")).id;
        store.save(&file, &library, snapshot(vec![id])).unwrap();
        for damaged in [
            "{",
            r#"{"version":2,"snapshot":{"selectedId":1,"queues":[{"id":1,"name":"","tracks":[]}]}}"#,
            r#"{"version":1,"snapshot":{"selectedId":1,"queues":[{"id":1,"name":"","tracks":["../a.mp3"]}]}}"#,
        ] {
            fs::write(&file, damaged).unwrap();
            assert!(store.load(&file, &library).is_err());
            assert!(store.save(&file, &library, snapshot(vec![])).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), damaged);
            assert!(library.lock_safe().paths.contains_key(&id));
        }
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn only_absolute_audio_paths_are_accepted() {
        assert!(audio_path(&temp("Mp3")));
        assert!(audio_path(&temp("opus")));
        assert!(!audio_path(&temp("mp3.exe")));
        assert!(!audio_path(Path::new("relative.wav")));
        #[cfg(windows)]
        {
            assert!(audio_path(Path::new(r"\\?\C:\Music\café.mp3")));
            assert!(!audio_path(Path::new(r"\\host\share\music.wav")));
            assert!(!audio_path(Path::new(r"\\?\UNC\host\share\music.wav")));
            assert!(!audio_path(Path::new(r"\\.\pipe\music.wav")));
            assert!(!audio_path(Path::new(r"C:\music\track.txt:stream.mp3")));
        }
    }
}
