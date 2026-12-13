//! The parts that differ per operating system, kept behind one uniform surface so the rest of the
//! backend never has to carry a `#[cfg]`: the machine name, the desktop accent colour, and the
//! Linux-only virtual microphone.

/// The machine name shown on the phone. `gethostname` works in GUI sessions on every OS (the
/// HOSTNAME shell variable is not exported there). '|' is the wire field delimiter → never in a name.
pub(crate) fn hostname() -> String {
    let h = gethostname::gethostname().to_string_lossy().trim().replace('|', " ");
    if h.is_empty() {
        "PC".to_string()
    } else {
        h
    }
}

#[cfg(windows)]
pub(crate) fn read_accent() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let dwm = RegKey::predef(HKEY_CURRENT_USER).open_subkey("Software\\Microsoft\\Windows\\DWM").ok()?;
    let c: u32 = dwm.get_value("ColorizationColor").ok()?;
    Some(format!("#{:06x}", c & 0x00FF_FFFF))
}
#[cfg(not(windows))]
pub(crate) fn read_accent() -> Option<String> {
    None
}

// --- Linux: auto-create a virtual microphone (null-sink + remapped source) ----
// CPAL 0.15 enumerates ALSA PCM hints. Make the two Pulse endpoints visible to
// this process only, with explicit directions and no fallback to the default PCM.
#[cfg(target_os = "linux")]
pub(crate) fn prepare_audio() {
    use std::{env, fs, io::Write, os::unix::fs::OpenOptionsExt};
    const CONFIG: &str = include_str!("micro-pulse.conf");
    let Some(cache) = dirs::cache_dir() else { return };
    let dir = cache.join("Micro");
    let config = dir.join("micro-pulse.conf");
    // ALSA separates configuration paths on colons and spaces.
    if config.as_os_str().as_encoded_bytes().iter().any(|b| matches!(b, b' ' | b':')) {
        return;
    }
    let mut paths = match env::var_os("ALSA_CONFIG_PATH").filter(|p| !p.is_empty()) {
        Some(paths) => paths,
        None => {
            let base = env::var_os("ALSA_CONFIG_DIR").unwrap_or_else(|| "/usr/share/alsa".into());
            let main = std::path::PathBuf::from(base).join("alsa.conf");
            if !main.is_file() {
                return;
            }
            main.into_os_string()
        }
    };
    if fs::read_to_string(&config).ok().as_deref() != Some(CONFIG) {
        let tmp = dir.join(format!("alsa-{}.tmp", uuid::Uuid::new_v4()));
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(&dir)?;
            let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            file.write_all(CONFIG.as_bytes())?;
            fs::rename(&tmp, &config)
        };
        if write().is_err() {
            let _ = fs::remove_file(tmp);
            return;
        }
    }
    paths.push(":");
    paths.push(config);
    // Startup only, before any worker threads. Keep both the user's own ALSA
    // configuration and the system-wide default devices untouched.
    env::set_var("ALSA_CONFIG_PATH", paths);
}

#[cfg(any(target_os = "linux", test))]
fn has_endpoint(list: &str, name: &str) -> bool {
    list.lines().any(|line| line.split_whitespace().nth(1) == Some(name))
}

// Audio-server discovery must not hang startup or shutdown. Drain stdout
// concurrently so even a long list of devices cannot block pactl on a full pipe.
#[cfg(any(target_os = "linux", test))]
fn bounded_output(cmd: &mut std::process::Command, timeout: std::time::Duration) -> Option<String> {
    use std::{io::Read, process::Stdio, sync::mpsc, thread, time::Instant};
    let mut child = cmd.stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let deadline = Instant::now() + timeout;
    thread::spawn(move || {
        let mut bytes = Vec::new();
        const LIMIT: u64 = 1024 * 1024;
        if stdout.take(LIMIT + 1).read_to_end(&mut bytes).is_ok() && bytes.len() <= LIMIT as usize {
            let _ = tx.send(bytes);
        }
    });
    let text = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return text
                    .filter(|_| status.success())
                    .map(|b| String::from_utf8_lossy(&b).trim().to_owned());
            }
            Ok(None) if text.is_some() && Instant::now() < deadline => {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn pactl(args: &[&str]) -> Option<String> {
    bounded_output(std::process::Command::new("pactl").args(args), std::time::Duration::from_secs(2))
}

#[cfg(target_os = "linux")]
pub(crate) fn virtual_mic_ready() -> bool {
    pactl(&["list", "short", "sinks"]).is_some_and(|s| has_endpoint(&s, "Micro"))
        && pactl(&["list", "short", "sources"]).is_some_and(|s| has_endpoint(&s, "MicroMic"))
}

#[cfg(any(target_os = "linux", test))]
fn create_missing_endpoints(mut run: impl FnMut(&[&str]) -> Option<String>) -> Vec<String> {
    let mut ids = Vec::new();
    let Some(sinks) = run(&["list", "short", "sinks"]) else { return ids };
    if !has_endpoint(&sinks, "Micro") {
        let Some(id) = run(&[
            "load-module",
            "module-null-sink",
            "sink_name=Micro",
            "sink_properties=device.description=Micro",
        ]) else {
            return ids;
        };
        ids.push(id);
    }
    // A previous launch may have created only the sink. Check the source
    // separately, and never unload a module which belonged to another process.
    let Some(sources) = run(&["list", "short", "sources"]) else { return ids };
    if has_endpoint(&sources, "MicroMic") || !has_endpoint(&sources, "Micro.monitor") {
        return ids;
    }
    if let Some(id) = run(&[
        "load-module",
        "module-remap-source",
        "master=Micro.monitor",
        "source_name=MicroMic",
        "source_properties=device.description=Micro",
    ]) {
        ids.push(id);
    }
    ids
}

#[cfg(target_os = "linux")]
pub(crate) fn setup_virtual_mic() -> Vec<String> {
    let mut ids = create_missing_endpoints(pactl);
    if !virtual_mic_ready() {
        log::warn!("Micro virtual microphone unavailable, check PulseAudio/PipeWire");
        teardown_virtual_mic(&ids);
        ids.clear();
    }
    ids
}

#[cfg(target_os = "linux")]
pub(crate) fn teardown_virtual_mic(ids: &[String]) {
    for id in ids.iter().rev() {
        let _ = pactl(&["unload-module", id]);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn setup_virtual_mic() -> Vec<String> {
    Vec::new()
}
#[cfg(not(target_os = "linux"))]
pub(crate) fn teardown_virtual_mic(_ids: &[String]) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_audio_helper_cannot_block_shutdown() {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };
        if std::env::var_os("MICRO_TEST_HELPER").is_some() {
            std::thread::sleep(Duration::from_secs(20));
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.args(["--exact", "platform::tests::stalled_audio_helper_cannot_block_shutdown"]);
        cmd.env("MICRO_TEST_HELPER", "1");
        let start = Instant::now();
        assert_eq!(bounded_output(&mut cmd, Duration::from_millis(150)), None);
        assert!(start.elapsed() < Duration::from_secs(5));
        cmd.env_remove("MICRO_TEST_HELPER").arg("--list");
        let output = bounded_output(&mut cmd, Duration::from_secs(5)).unwrap();
        assert!(output.contains("stalled_audio_helper_cannot_block_shutdown"));
    }

    #[test]
    fn pulse_endpoints_are_matched_by_exact_name_and_direction() {
        let sinks = "0\tMicrophone\tPulseAudio\n2\tOther\tdriver Micro";
        assert!(!has_endpoint(sinks, "Micro"));
        let sources = "1\tMicro.monitor\tPipeWire\tfloat32le 2ch 48000Hz\tIDLE";
        assert!(has_endpoint(sources, "Micro.monitor"));
        assert!(!has_endpoint(sources, "MicroMic"));
        assert!(has_endpoint("4  MicroMic  PipeWire", "MicroMic"));
    }

    #[test]
    fn existing_sink_repairs_only_the_missing_source_and_preserves_ownership() {
        let ids = create_missing_endpoints(|args| match args {
            ["list", "short", "sinks"] => Some("7 Micro PipeWire".into()),
            ["list", "short", "sources"] => Some("8 Micro.monitor PipeWire".into()),
            ["load-module", "module-remap-source", "master=Micro.monitor", "source_name=MicroMic", ..] => {
                Some("9".into())
            }
            _ => panic!("unexpected pactl call: {args:?}"),
        });
        assert_eq!(ids, ["9"]);
        let existing = create_missing_endpoints(|args| match args {
            ["list", "short", "sinks"] => Some("7 Micro PipeWire".into()),
            ["list", "short", "sources"] => Some("8 Micro.monitor PipeWire\n9 MicroMic PipeWire".into()),
            _ => panic!("existing endpoints must be reused"),
        });
        assert!(existing.is_empty());
    }
}
