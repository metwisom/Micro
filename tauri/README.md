# Micro — desktop client (Tauri)

Native Tauri v2 client. **Rust** does everything on the audio path — UDP networking, phone
discovery, decryption, Opus decode, RNNoise denoise, jitter buffering and native playback (cpal).
The **webview** only renders the UI and a VU meter. Much smaller binary than Electron, no bundled
Chromium, and no audio ever crosses the JS boundary.

```
[Android: Opus/UDP]  ──Wi-Fi──▶  [Rust: UDP + decrypt + Opus + RNNoise + cpal]  ──▶  output device
                                            │
                                            └──events (vu/stats/…)──▶  [webview: UI only]
```

- `src-tauri/` — Rust backend, one concern per module; `src/lib.rs` is just the module map and
  the Tauri builder. Vendored C RNNoise lives in `rnnoise/` (built by `build.rs`).
- `src/`, `index.html`, `queue.html` — connection controls, device selection, the level meter
  and the music player. The main window manages queue changes and the native command channel.
  The music window exchanges events and opaque track IDs with it.

## Prerequisites (Windows)
- Stable Rust 1.90 or later (`rustup`, MSVC target) and **VS Build Tools** with CMake.
- A C compiler toolchain for the vendored RNNoise (`cc`, comes with the MSVC tools).
- Node 18+ to build, **22+ to run `npm test`** (the test runner only expands the glob in
  `node --test "tests/**/*.test.mjs"` from 22 on), and the WebView2 runtime (preinstalled on Win10/11).

CMake builds the Opus 1.6.1 source bundled with `opusic-sys` on all desktop platforms.
The build script can locate CMake in Visual Studio. See [the build guide](../BUILD.md).

## Run / build
```powershell
cd tauri
npm install
npm run tauri dev      # dev with hot reload
npm run tauri build    # produces an NSIS installer in src-tauri/target/release/bundle
```

`npm run tauri icon ..\icon.png` regenerates the icon set in `src-tauri/icons/`. It also emits
iOS and Android sets; those are gitignored — Micro is desktop-only here, and the phone app is a
separate native project.

## How it works
- `prepare_main` issues a page ID. Rust checks it on connect, disconnect, discovery,
  queue opening and reset. Navigation retires the previous transport. Commands that
  join threads or enumerate devices run on the blocking pool.
- The phone confirms mute operations. The native output gate starts closed and
  requires a fresh authenticated report. The output status tracks driver callbacks.
  Network traffic and recorder activity are reported separately.
- Rust emits UI events to the webview: `device-found`, `vu`, `stats`, `audio-output`, `session`
  (`"up"` / `"lost"`), `sas-needed`, `sas-bad`, `auth` (`AUTH:PENDING` / `AUTH:APPROVED` /
  `AUTH:BUSY` / `AUTH:DENIED`), `remote-mute`, `net-error`, `tray-action`. **No PCM is sent to JS** — playback
  is entirely native (`audio.rs`: lock-free SPSC ring → cpal callback → adaptive jitter buffer →
  Catmull-Rom resampler → gain → soft-knee limiter). The player mixes music into the
  virtual microphone and feeds headphones directly until recording-device monitoring is live.
- Output device is selected by name (`list_outputs` / `connect{device}`); the UI auto-picks
  VB-Cable's `CABLE Input` (Windows) or the `Micro` sink (Linux) when present.
- Long-term identity is stored in the **OS secret store** (Windows Credential Manager / macOS
  Keychain / Linux Secret Service), with an owner-only fallback for fresh Linux installations.
  The stable client UUID is in
  `%APPDATA%\Micro\client-id`; server pins under `%APPDATA%\Micro\pins\`. UI settings live in the
  webview's localStorage.
- Window closes to the **tray** (localized Show / Disconnect / Quit, with a status line and a
  colored status dot). Fixed width 500; height follows content and can be resized up to the current
  monitor's work area, with scrolling when content does not fit.

## Linux memory diagnostics

Quit Micro completely via the tray, then start it with `MICRO_MEMORY_PROFILE=1 micro-client`.
Every 30 seconds the app records its and its WebKit child processes' RSS, PSS, anonymous memory
and swap, plus UI event/layout counters and DOM node count. Logs are private to the user, in
`~/.cache/Micro/memory-<pid>-<start-time>.log` (or `$XDG_CACHE_HOME/Micro`), and capped at 2 MiB
per run. Stop and restart to begin another log; delete old logs when no longer needed. No audio,
IP addresses, device names, or credentials are recorded. This tracks memory growth and activity,
not allocation call stacks or JavaScript heap contents.

## Protocol
Same wire format as the server — see the root [`PROTOCOL.md`](../PROTOCOL.md).
