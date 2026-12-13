//! Connection state Micro keeps between runs: the long-term identity, the pinned server keys, the HELO
//! anti-replay high-water mark and this install's client id.
//!
//! The identity lives in the OS secret store (Credential Manager / Keychain / Secret Service) so it
//! is encrypted at rest by the OS. A fresh Linux install without a Secret Service can fall
//! back to an owner-only file. An existing installation never replaces an inaccessible key.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use x25519_dalek::StaticSecret;
use zeroize::Zeroizing;

use crate::crypto::{b64, unb64_32};

const KEYRING_SERVICE: &str = "ru.metwisom.micro";
const KEYRING_USER: &str = "identity";
const TEMP_PREFIX: &str = ".micro-tmp-";

fn profile_dir() -> Result<PathBuf, String> {
    dirs::config_dir()
        .map(|dir| dir.join("Micro"))
        .ok_or_else(|| "storage: Configuration directory unavailable".to_string())
}

static RESET: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn config_dir() -> Result<PathBuf, String> {
    let dir = profile_dir()?;
    // Only the process owning the single-instance lock may recover an interrupted reset.
    let _guard = RESET.lock().unwrap_or_else(|e| e.into_inner());
    recover_reset(&dir, retire_identity)?;
    Ok(dir)
}

fn storage_error(e: io::Error) -> String {
    format!("storage: {e}")
}

// Only a genuinely absent file represents a fresh install. A failed read must never
// cause the caller to roll a counter back or replace an existing identity.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(storage_error(e)),
    }
}

#[cfg(windows)]
fn replace_file(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    const REPLACE_EXISTING: u32 = 1;
    const WRITE_THROUGH: u32 = 8;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let from = wide(temp);
    let to = wide(path);
    // SAFETY: both owned UTF-16 paths are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), REPLACE_EXISTING | WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(temp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(temp, path)?;
    fs::File::open(path.parent().unwrap())?.sync_all()
}

// Flush the bytes and the directory change before reporting success. A unique
// sibling means a failed write cannot truncate the last successful reservation.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("storage: Invalid configuration path")?;
    fs::create_dir_all(dir).map_err(storage_error)?;
    let temp = dir.join(format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(storage_error)?;
    let flushed = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = flushed.and_then(|_| replace_file(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(storage_error(e));
    }
    Ok(())
}

pub(crate) struct Credentials {
    pub id: String,
    pub identity: Arc<StaticSecret>,
}

fn keyring_entry() -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
}

const LOCKED: &str = "storage: Unlock the system credential store and retry";
const BAD_SECRET: &str = "storage: Cannot read the saved identity";

fn resolve_identity(
    dir: &Path,
    existing: bool,
    stored: keyring::Result<String>,
    save: impl FnOnce(&str) -> keyring::Result<()>,
) -> Result<StaticSecret, String> {
    let missing = match stored {
        Ok(secret) => {
            let encoded = Zeroizing::new(secret);
            let key = Zeroizing::new(unb64_32(&encoded).ok_or(BAD_SECRET)?);
            return Ok(StaticSecret::from(*key));
        }
        Err(keyring::Error::NoEntry) => true,
        Err(keyring::Error::BadEncoding(_) | keyring::Error::Ambiguous(_)) => return Err(BAD_SECRET.into()),
        Err(_) => false,
    };

    let file = dir.join("identity");
    if let Some(bytes) = read_optional(&file)? {
        let bytes = Zeroizing::new(bytes);
        let key = Zeroizing::new(<[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| BAD_SECRET)?);
        // An unavailable vault might still contain a key. Never write into it until
        // a successful lookup confirmed that the entry is genuinely absent.
        // Invalidate file-only provenance *before* writing the vault. Even a crash
        // or a failed unlink after a successful migration cannot revive it.
        if missing && revoke_file_only(dir).is_ok() && save(&Zeroizing::new(b64(key.as_ref()))).is_ok() {
            if let Err(e) = fs::remove_file(&file) {
                log::warn!("Could not retire the legacy identity file: {e}");
            }
        }
        return Ok(StaticSecret::from(*key));
    }

    // Existing client id, pins, or counter are evidence that an identity has
    // already been issued. Losing access to it is never permission to rotate it.
    if existing {
        return Err(if missing { BAD_SECRET } else { LOCKED }.into());
    }
    // A brand new headless Linux install can lack a Secret Service entirely.
    if !missing && !cfg!(target_os = "linux") {
        return Err(LOCKED.into());
    }
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::fill(key.as_mut()).map_err(|_| "storage: Random source unavailable")?;
    if !missing || save(&Zeroizing::new(b64(key.as_ref()))).is_err() {
        if !cfg!(target_os = "linux") {
            return Err(LOCKED.into());
        }
        // Only a new installation with no usable vault has this provenance.
        // Old installations with a leftover file may already have migrated.
        if !missing {
            write_private(&dir.join(FILE_ONLY), FILE_ONLY_MARKER)?;
        }
        write_private(&file, key.as_ref())?;
    }
    Ok(StaticSecret::from(*key))
}

/// Called on the blocking connection worker under the process lifecycle lock.
pub(crate) fn load_credentials() -> Result<Credentials, String> {
    let dir = config_dir()?;
    let id_file = dir.join("client-id");
    let client_id = read_optional(&id_file)?;
    let existing = client_id.is_some()
        || !pin_paths(&dir)?.is_empty()
        || dir.join("helo-ctr").try_exists().map_err(storage_error)?;
    let id = match &client_id {
        Some(bytes) => {
            let s = std::str::from_utf8(bytes).map_err(|_| BAD_SECRET)?.trim();
            if s.is_empty() || s.contains('|') {
                return Err("storage: Invalid client ID".into());
            }
            s.to_string()
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let identity = match keyring_entry() {
        Ok(entry) => {
            resolve_identity(&dir, existing, entry.get_password(), |secret| entry.set_password(secret))
        }
        Err(e) => resolve_identity(&dir, existing, Err(e), |_| Err(keyring::Error::NoEntry)),
    }?;
    if client_id.is_none() {
        write_private(&id_file, id.as_bytes())?;
    }
    Ok(Credentials { id, identity: Arc::new(identity) })
}

// Reset only the files we own. Never traverse a symlink, junction or user subfolder.
// Staging takes place on the same filesystem as the profile. A crash before the
// commit marker means rollback, afterwards retirement is retried idempotently.
const STAGE: &str = ".micro-reset-v1";
const PREPARE: &str = "rollback";
const COMMIT: &str = "retire-key";
const MARKER: &[u8] = b"Micro reset v1";
const FILE_ONLY: &str = "identity-local-only";
const FILE_ONLY_MARKER: &[u8] = b"Micro file-only identity v1";
const PROFILE_FILES: [&str; 5] =
    ["client-id", "helo-ctr", "identity", FILE_ONLY, crate::collections::FILE_NAME];

fn revoke_file_only(dir: &Path) -> Result<(), String> {
    let path = dir.join(FILE_ONLY);
    if plain_entry(&path, false)? {
        fs::remove_file(path).map_err(storage_error)?;
        #[cfg(unix)]
        fs::File::open(dir).and_then(|d| d.sync_all()).map_err(storage_error)?;
    }
    Ok(())
}

fn plain_entry(path: &Path, directory: bool) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(storage_error(e)),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE: u32 = 0x400;
        if meta.file_attributes() & REPARSE != 0 {
            return Err("storage: Unexpected profile link".into());
        }
    }
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err("storage: Unexpected profile entry".into());
    }
    Ok(true)
}

// Reset and migration must agree on every host-keyed 1.0 pin. Never read a
// large unrelated file or follow a reparse point while looking for an old key.
fn legacy_pin(path: &Path) -> Result<Option<[u8; 32]>, String> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return Ok(None) };
    if name.starts_with(TEMP_PREFIX) || is_current_pin_name(name) {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path).map_err(storage_error)?;
    if !metadata.is_file() || !(44..=46).contains(&metadata.len()) || !plain_entry(path, false)? {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(storage_error)?;
    Ok(std::str::from_utf8(&bytes).ok().and_then(unb64_32))
}

fn pin_paths(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let pins = root.join("pins");
    if plain_entry(&pins, true)? {
        for entry in fs::read_dir(pins).map_err(storage_error)? {
            let item = entry.map_err(storage_error)?;
            let name = item.file_name();
            if (name.to_str().is_some_and(is_current_pin_name) && plain_entry(&item.path(), false)?)
                || legacy_pin(&item.path())?.is_some()
            {
                paths.push(Path::new("pins").join(name));
            }
        }
    }
    Ok(paths)
}

fn owned_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = pin_paths(root)?;
    for name in PROFILE_FILES {
        if plain_entry(&root.join(name), false)? {
            paths.push(PathBuf::from(name));
        }
    }
    Ok(paths)
}

fn file_only_identity(stage: &Path) -> Result<bool, String> {
    Ok(plain_entry(&stage.join("identity"), false)?
        && plain_entry(&stage.join(FILE_ONLY), false)?
        && fs::read(stage.join(FILE_ONLY)).map_err(storage_error)? == FILE_ONLY_MARKER)
}

fn retire_identity(stage: &Path) -> Result<(), String> {
    match keyring_entry().and_then(|entry| entry.delete_credential()) {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) if cfg!(target_os = "linux") && file_only_identity(stage)? => Ok(()),
        Err(_) => Err(LOCKED.into()),
    }
}

fn finish_reset(root: &Path, stage: &Path, committed: bool) -> Result<(), String> {
    let paths = owned_files(stage)?;
    if !committed {
        // Original parent directories are never moved. A foreign file created
        // during recovery must not be overwritten even on Unix.
        plain_entry(&root.join("pins"), true)?;
        for name in &paths {
            if plain_entry(&root.join(name), false)? {
                return Err("storage: Reset recovery conflict".into());
            }
        }
    }
    for name in paths {
        let staged = stage.join(&name);
        if committed {
            fs::remove_file(staged).map_err(storage_error)?;
        } else {
            fs::rename(staged, root.join(name)).map_err(storage_error)?;
        }
    }
    if plain_entry(&stage.join("pins"), true)? {
        fs::remove_dir(stage.join("pins")).map_err(storage_error)?;
    }
    let marker = stage.join(if committed { COMMIT } else { PREPARE });
    if plain_entry(&marker, false)? {
        fs::remove_file(marker).map_err(storage_error)?;
    }
    fs::remove_dir(stage).map_err(storage_error)
}

fn recover_reset(root: &Path, retire: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let stage = root.join(STAGE);
    if !plain_entry(&stage, true)? {
        return Ok(());
    }
    plain_entry(root, true)?;
    let committed = plain_entry(&stage.join(COMMIT), false)?;
    let marker = stage.join(if committed { COMMIT } else { PREPARE });
    if !plain_entry(&marker, false)? {
        // write_private can die between create_new and publication. Only
        // discard its own UUID-shaped marker temp files, never user data.
        for entry in fs::read_dir(&stage).map_err(storage_error)? {
            let item = entry.map_err(storage_error)?;
            let name = item.file_name();
            if name
                .to_str()
                .and_then(|s| s.strip_prefix(TEMP_PREFIX))
                .is_some_and(|s| uuid::Uuid::try_parse(s).is_ok_and(|id| id.to_string() == s))
                && plain_entry(&item.path(), false)?
            {
                fs::remove_file(item.path()).map_err(storage_error)?;
            }
        }
        return fs::remove_dir(stage).map_err(storage_error);
    }
    if fs::read(marker).map_err(storage_error)? != MARKER {
        return Err("storage: Unknown reset marker".into());
    }
    if committed {
        retire(&stage)?;
    }
    finish_reset(root, &stage, committed)
}

fn reset_in(root: &Path, retire: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    fs::create_dir_all(root).map_err(storage_error)?;
    plain_entry(root, true)?;
    let paths = owned_files(root)?;
    // Windows allows a read-only file to be renamed but not unlinked. Detect
    // this before staging, while rollback still needs no vault access.
    #[cfg(windows)]
    for name in &paths {
        if fs::metadata(root.join(name)).map_err(storage_error)?.permissions().readonly() {
            return Err("storage: Read-only Micro configuration file".into());
        }
    }
    let stage = root.join(STAGE);
    fs::create_dir(&stage).map_err(storage_error)?;
    let marker = stage.join(COMMIT);
    let prepare = || -> Result<(), String> {
        write_private(&stage.join(PREPARE), MARKER)?;
        fs::create_dir(stage.join("pins")).map_err(storage_error)?;
        for name in paths {
            fs::rename(root.join(&name), stage.join(name)).map_err(storage_error)?;
        }
        replace_file(&stage.join(PREPARE), &marker).map_err(storage_error)?;
        retire(&stage)
    };
    if let Err(failure) = prepare() {
        if plain_entry(&marker, false)? {
            replace_file(&marker, &stage.join(PREPARE)).map_err(storage_error)?;
        }
        finish_reset(root, &stage, false)?;
        return Err(failure);
    }
    finish_reset(root, &stage, true)
}

pub(crate) fn reset_storage() -> Result<(), String> {
    let dir = profile_dir()?;
    let _guard = RESET.lock().unwrap_or_else(|e| e.into_inner());
    recover_reset(&dir, retire_identity)?;
    reset_in(&dir, retire_identity)
}

// Pins are keyed by identity, not IP. Verify the contents too in case a write
// by an older version left an empty or truncated file behind.
fn pin_file_id(pubkey: &[u8; 32]) -> Result<PathBuf, String> {
    let name: String = pubkey.iter().map(|b| format!("{b:02x}")).collect();
    Ok(config_dir()?.join("pins").join(name))
}

fn verify_pin(path: &Path, pubkey: &[u8; 32]) -> Result<bool, String> {
    let Some(bytes) = read_optional(path)? else { return Ok(false) };
    if std::str::from_utf8(&bytes).ok().and_then(unb64_32).as_ref() != Some(pubkey) {
        return Err("storage: Invalid pinned phone key".into());
    }
    Ok(true)
}

pub(crate) fn is_pinned(pubkey: &[u8; 32]) -> Result<bool, String> {
    verify_pin(&pin_file_id(pubkey)?, pubkey)
}

pub(crate) fn save_pin_id(pubkey: &[u8; 32]) -> Result<(), String> {
    write_private(&pin_file_id(pubkey)?, b64(pubkey).as_bytes())
}

/// Carry pins written by 1.0.0 over to the current layout, once.
///
/// 1.0.0 keyed the phone's pin by the *host* it was reached at (`pins/<host>`); since 2.0.0 a pin is
/// keyed by the identity it pins (`pins/<hex of the public key>`), so a phone is recognised on any
/// address. The file content is the same in both — the base64 public key — so an old file carries
/// everything needed. Without this, every desktop upgraded from 1.0.0 silently lost its pairing and
/// met an unexpected code prompt on first launch, which is exactly the kind of surprise that teaches
/// people to click through prompts.
/// Returns how many were moved, for the caller to log once a logger exists — this has to run
/// before anything reads a pin, which is before the log plugin is up.
pub(crate) fn migrate_legacy_pins() -> usize {
    config_dir().map(|dir| migrate_legacy_pins_in(&dir.join("pins"))).unwrap_or_default()
}

fn is_current_pin_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn migrate_legacy_pins_in(dir: &std::path::Path) -> usize {
    if !matches!(plain_entry(dir, true), Ok(true)) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut moved = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(Some(pk)) = legacy_pin(&path) else { continue };
        let hex: String = pk.iter().map(|b| format!("{b:02x}")).collect();
        let target = dir.join(hex);
        if fs::read_to_string(&target).ok().and_then(|s| unb64_32(&s)) != Some(pk)
            && write_private(&target, b64(&pk).as_bytes()).is_err()
        {
            continue; // keep the old file: better an ignored leftover than a lost pairing
        }
        if std::fs::remove_file(&path).is_ok() {
            moved += 1;
        }
    }
    moved
}

// The existing eight-byte big-endian file is shared with older desktop clients.
fn load_counter(path: &Path) -> Result<u64, String> {
    let Some(bytes) = read_optional(path)? else { return Ok(0) };
    let raw = <[u8; 8]>::try_from(bytes.as_slice()).map_err(|_| "storage: Corrupt HELO counter")?;
    let value = u64::from_be_bytes(raw);
    if value > i64::MAX as u64 {
        return Err("storage: Invalid HELO counter".into());
    }
    Ok(value)
}

fn reserve_counter(path: &Path, value: u64) -> Result<(), String> {
    if value > i64::MAX as u64 || value <= load_counter(path)? {
        return Err("storage: HELO counter cannot advance".into());
    }
    write_private(path, &value.to_be_bytes())
}

pub(crate) fn load_helo_ctr() -> Result<u64, String> {
    load_counter(&config_dir()?.join("helo-ctr"))
}

pub(crate) fn save_helo_ctr(value: u64) -> Result<(), String> {
    reserve_counter(&config_dir()?.join("helo-ctr"), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_pins() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("micro-pins-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reset_keeps_user_files_and_rolls_back_if_vault_is_locked() {
        let root = temp_pins();
        let pins = root.join("pins");
        fs::create_dir(&pins).unwrap();
        let pin = pins.join("aa".repeat(32));
        fs::write(&pin, b64(&[0xaa; 32])).unwrap();
        fs::write(pins.join("notes.txt"), "preserve").unwrap();
        fs::create_dir(root.join("tracks")).unwrap();
        fs::write(root.join("tracks/keep.wav"), "preserve").unwrap();
        for name in PROFILE_FILES {
            fs::write(root.join(name), name).unwrap();
        }
        assert_eq!(reset_in(&root, |_| Err(LOCKED.into())), Err(LOCKED.into()));
        for name in PROFILE_FILES {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), name);
        }
        assert!(pin.exists());
        reset_in(&root, |_| Ok(())).unwrap();
        assert!(!root.join(STAGE).exists());
        assert!(!pin.exists() && pin_paths(&root).unwrap().is_empty());
        assert_eq!(fs::read(pins.join("notes.txt")).unwrap(), b"preserve");
        assert_eq!(fs::read(root.join("tracks/keep.wav")).unwrap(), b"preserve");
        assert!(owned_files(&root).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_marker_creation_cannot_block_a_profile() {
        let root = temp_pins();
        let stage = root.join(STAGE);
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4())), b"Mic").unwrap();
        fs::write(root.join("client-id"), "old").unwrap();
        recover_reset(&root, |_| panic!("no commit")).unwrap();
        assert_eq!(fs::read(root.join("client-id")).unwrap(), b"old");
        assert!(!stage.exists());
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(".micro-tmp-kept"), "notes").unwrap();
        assert!(recover_reset(&root, |_| panic!("no commit")).is_err());
        assert_eq!(fs::read(stage.join(".micro-tmp-kept")).unwrap(), b"notes");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reset_retires_both_generations_of_the_same_pin() {
        let root = temp_pins();
        let pins = root.join("pins");
        fs::create_dir(&pins).unwrap();
        let old = pins.join("192.168.10.11");
        let current = pins.join("ab".repeat(32));
        for file in [&old, &current] {
            fs::write(file, b64(&[0xab; 32])).unwrap();
        }
        assert!(reset_in(&root, |_| Err(LOCKED.into())).is_err());
        assert!(old.exists() && current.exists());
        reset_in(&root, |_| Ok(())).unwrap();
        assert!(!old.exists() && !current.exists());
        assert_eq!(migrate_legacy_pins_in(&pins), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_revokes_file_only_provenance_before_touching_the_vault() {
        let root = temp_pins();
        fs::write(root.join("identity"), [7; 32]).unwrap();
        assert!(!file_only_identity(&root).unwrap());
        fs::write(root.join(FILE_ONLY), FILE_ONLY_MARKER).unwrap();
        assert!(file_only_identity(&root).unwrap());
        resolve_identity(&root, true, Err(keyring::Error::NoEntry), |_| {
            assert!(!file_only_identity(&root).unwrap());
            Ok(())
        })
        .unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_reset_has_an_unambiguous_recovery_point() {
        for committed in [false, true] {
            let root = temp_pins();
            let stage = root.join(STAGE);
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join("client-id"), b"user").unwrap();
            fs::write(stage.join(if committed { COMMIT } else { PREPARE }), MARKER).unwrap();
            if committed {
                assert!(recover_reset(&root, |_| Err(LOCKED.into())).is_err());
                assert!(stage.join("client-id").exists());
            }
            let mut retired = false;
            recover_reset(&root, |_| {
                retired = true;
                Ok(())
            })
            .unwrap();
            assert_eq!(committed, retired);
            assert_eq!(root.join("client-id").exists(), !committed);
            assert!(!stage.exists());
            recover_reset(&root, |_| panic!("already recovered")).unwrap();
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn unexpected_directories_cannot_be_removed_as_application_files() {
        let root = temp_pins();
        fs::create_dir(root.join("client-id")).unwrap();
        fs::write(root.join("client-id/keep.txt"), b"user").unwrap();
        assert!(reset_in(&root, |_| panic!("cannot retire a partial profile")).is_err());
        assert!(root.join("client-id/keep.txt").is_file());
        assert!(!root.join(STAGE).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_damaged_or_unreadable_pin_never_starts_pairing() {
        let dir = temp_pins();
        let path = dir.join("phone");
        let key = [12; 32];
        assert!(!verify_pin(&path, &key).unwrap());
        assert!(verify_pin(&dir, &key).is_err());
        fs::write(&path, b"broken").unwrap();
        assert!(verify_pin(&path, &key).is_err());
        write_private(&path, b64(&key).as_bytes()).unwrap();
        assert!(verify_pin(&path, &key).unwrap());
        assert!(verify_pin(&path, &[13; 32]).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_linux_fallback_is_private_and_survives_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_pins();
        let offline = || Err(keyring::Error::PlatformFailure(Box::new(io::Error::other("no bus"))));
        let first = resolve_identity(&dir, false, offline(), |_| panic!("no Secret Service")).unwrap();
        let mode = fs::metadata(dir.join("identity")).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
        let second = resolve_identity(&dir, true, offline(), |_| panic!("no Secret Service")).unwrap();
        assert_eq!(first.to_bytes(), second.to_bytes());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn counter_is_durable_monotonic_and_corruption_does_not_reset_it() {
        let dir = temp_pins();
        let path = dir.join("helo-ctr");
        assert_eq!(load_counter(&path).unwrap(), 0);
        reserve_counter(&path, 500).unwrap();
        reserve_counter(&path, 700).unwrap();
        assert_eq!(load_counter(&path).unwrap(), 700);
        assert!(reserve_counter(&path, 699).is_err());
        assert!(reserve_counter(&path, 700).is_err());
        assert!(reserve_counter(&path, u64::MAX).is_err());
        assert_eq!(load_counter(&path).unwrap(), 700);
        fs::write(&path, [1, 2, 3]).unwrap();
        assert!(load_counter(&path).is_err());
        assert!(reserve_counter(&path, 1000).is_err());
        assert_eq!(fs::read(&path).unwrap(), [1, 2, 3]);
        assert!(load_counter(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_replacement_returns_an_error_and_leaves_existing_data() {
        let dir = temp_pins();
        let target = dir.join("occupied");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"keep").unwrap();
        assert!(write_private(&target, b"cannot replace a directory").is_err());
        assert_eq!(fs::read(target.join("old")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_identity_never_rotates_an_existing_installation() {
        let dir = temp_pins();
        for state in [
            Err(keyring::Error::NoStorageAccess(Box::new(io::Error::other("locked")))),
            Err(keyring::Error::NoEntry),
            Ok("broken".to_string()),
        ] {
            assert!(resolve_identity(&dir, true, state, |_| panic!("unexpected write")).is_err());
            assert!(!dir.join("identity").exists());
        }
        let restored = resolve_identity(&dir, true, Ok(b64(&[5; 32])), |_| panic!()).unwrap();
        assert_eq!(restored.to_bytes(), [5; 32]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fallback_migration_requires_confirmed_keyring_absence_and_successful_write() {
        let dir = temp_pins();
        let file = dir.join("identity");
        fs::write(&file, [7; 32]).unwrap();
        let locked = || keyring::Error::NoStorageAccess(Box::new(io::Error::other("locked")));
        let key = resolve_identity(&dir, true, Err(locked()), |_| panic!("locked store")).unwrap();
        assert_eq!(key.to_bytes(), [7; 32]);
        let key = resolve_identity(&dir, true, Err(keyring::Error::NoEntry), |_| Err(locked())).unwrap();
        assert_eq!(key.to_bytes(), [7; 32]);
        assert!(file.exists());
        let key = resolve_identity(&dir, true, Err(keyring::Error::NoEntry), |s| {
            assert_eq!(s, b64(&[7; 32]));
            Ok(())
        })
        .unwrap();
        assert_eq!(key.to_bytes(), [7; 32]);
        assert!(!file.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pin_written_by_1_0_0_is_carried_over_to_the_identity_keyed_layout() {
        let dir = temp_pins();
        let pk = [0x5au8; 32];
        // 1.0.0 layout: file named after the host, content = base64 public key.
        std::fs::write(dir.join("192.168.1.50"), b64(&pk)).unwrap();

        assert_eq!(migrate_legacy_pins_in(&dir), 1);

        let hex: String = pk.iter().map(|b| format!("{b:02x}")).collect();
        let migrated = std::fs::read_to_string(dir.join(&hex)).expect("identity-keyed pin exists");
        assert_eq!(unb64_32(&migrated), Some(pk), "content survives unchanged");
        assert!(!dir.join("192.168.1.50").exists(), "the host-keyed file is gone");

        // Idempotent: a second launch finds nothing to do and breaks nothing.
        assert_eq!(migrate_legacy_pins_in(&dir), 0);
        assert!(dir.join(&hex).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_touches_nothing_that_is_not_a_legacy_pin() {
        let dir = temp_pins();
        let current = "ab".repeat(32); // already in the identity-keyed layout
        std::fs::write(dir.join(&current), b64(&[1u8; 32])).unwrap();
        std::fs::write(dir.join("notes.txt"), "not a key").unwrap();
        std::fs::write(dir.join("short"), b64(&[2u8; 16])).unwrap(); // decodes, wrong length

        assert_eq!(migrate_legacy_pins_in(&dir), 0);
        assert!(dir.join(&current).exists());
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join("short").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_pins_directory_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!("micro-absent-{}", uuid::Uuid::new_v4()));
        assert_eq!(migrate_legacy_pins_in(&dir), 0);
    }
}
