<div align="center">

<img src="icon.png" width="120" alt="Micro" />

# Micro

**Turn your Android phone into a wireless, end-to-end encrypted microphone for your PC.**

![Platforms](https://img.shields.io/badge/client-Windows%20%7C%20macOS%20%7C%20Linux-blue)
![Server](https://img.shields.io/badge/server-Android%208.0%2B-green)
![License](https://img.shields.io/badge/license-MIT-lightgrey)

</div>

---

The phone captures the mic, encodes it with **native Opus** and streams it over Wi-Fi. A small
desktop app decodes it (with **RNNoise** noise suppression), and feeds it into a **virtual
microphone** so any app — Discord, Zoom, OBS, Teams — sees the phone as a real mic.

```
┌──────────────────────────┐          Wi-Fi (UDP)         ┌────────────────────────────────┐
│  Android (server)        │     encrypted Opus frames    │  Desktop client (Tauri)        │
│  mic → Opus → ChaCha20   │ ───────────────────────────> ⁠⁠│  decrypt → Opus → RNNoise →    │
│  (X25519 + FEC)          │ <───── pairing/keepalive ─── │  cpal (native) → virtual mic   │
└──────────────────────────┘                              └────────────────────────────────┘
                                                                          │
                                                          Discord / Zoom / OBS see a microphone
```

## Screenshots

| Phone — the server | Desktop — the client |
|:---:|:---:|
| <img src="assets/phone.png" width="210" alt="Micro on Android: the paired computer connected, microphone live, and the mute button" /> | <img src="assets/client.png" width="430" alt="Micro desktop client: the phone discovered on the LAN, streaming at 49 kbps with 0% loss and 22 ms round-trip" /> |

## Features

- 🔊 **Native audio** — libopus encode (NDK) on the phone, libopus decode + RNNoise on the PC. 10 ms frames, low latency.
- 🔐 **End-to-end encryption** — X25519 ECDH + ChaCha20-Poly1305, **forward secrecy** (ephemeral keys), authenticated by **pinned identities**.
- 🤝 **SAS pairing, authorized on both ends** — a 4-digit code shown on the phone (with a commitment step → real MITM protection) is typed on the PC, then the phone's user taps **Allow**. Nobody on the LAN can pair silently.
- 🛡️ **Resilience** — Opus in-band **FEC** (always coded, not only after loss), packet-loss concealment, **adaptive bitrate**, adaptive jitter buffer, automatic session recovery after a Wi-Fi blip, phone restart or IP change.
- 📡 **Auto-discovery** — the client finds the phone on the LAN (no typing IPs); manual IP also supported.
- 🎚️ **Controls** — volume, RNNoise toggle, VAD gate, buffer/latency, monitor-to-headphones test, configurable global mute hotkey.
- 🎵 **Audio queue** — mix local tracks into the virtual microphone, adjust music and voice independently, and start any queued track with a click.
- 🔋 **Battery-aware** — the meter slows down in quiet rooms. The phone releases the microphone on mute or a clean disconnect. After a network timeout, the automatic input allows up to five seconds for reconnection.
- 📶 **Voice traffic** — the phone requests DSCP EF for outgoing packets on networks that support Wi-Fi voice queues.
- 🖥️ **Native desktop app** — Tauri (Rust + webview), tray, system theme + accent, i18n (EN/RU), tiny binary.
- 🐧 **Virtual mic, per OS** — auto-created on Linux; VB-Cable on Windows; BlackHole on macOS.

## Repository layout

| Path | What |
|------|------|
| [`android/`](android) | **Server** — Android app (Kotlin + NDK libopus). Captures the mic, encrypts, streams. |
| [`tauri/`](tauri) | **Client** — desktop app (Tauri/Rust). Decodes, denoises, feeds the virtual mic. |
| [`scripts/`](scripts) | One build script per OS (installs the system dependencies on Linux). |
| [`PROTOCOL.md`](PROTOCOL.md) | UDP wire format: discovery, SAS pairing, encryption, audio. |
| [`BUILD.md`](BUILD.md) | Build commands for every platform. |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | How to build, test and propose changes. |
| [`SECURITY.md`](SECURITY.md) | Threat model and how to report a vulnerability. |
| [`CHANGELOG.md`](CHANGELOG.md) | What changed in each release, and whether it breaks the wire format. |

## Quick start

1. **Phone:** install the APK from the [latest release](https://github.com/metwisom/Micro/releases/latest)
   — or build it yourself, see [BUILD.md](BUILD.md). Open Micro; the server auto-starts.
2. **PC:** install the client from the same [release page](https://github.com/metwisom/Micro/releases/latest)
   (Windows `.exe`, Linux `.deb`/`.AppImage`); on macOS build it with [`scripts/build-macos.sh`](scripts).
   To hack on it instead: `cd tauri && npm install && npm run tauri dev`.

> Update both ends to **2.1.0** for confirmed mute controls. A 2.0 peer can connect,
> but only the phone can unmute that pair. Version 1.x cannot connect to 2.x.
> If you selected a specific microphone in 2.0, select it again in Android Settings
> so Micro can check the device identity. Automatic input selection carries over.

3. Check the **output device** in Micro. If no known virtual cable is detected, choose an output explicitly before connecting. Select the corresponding recording device as the microphone in your calling app.
4. Click the phone, enter the **4-digit code** shown on the phone, then tap **Allow** on the phone.

Automatic reconnection checks the phone's saved identity key. If a previous version saved only
an IP address, select the phone manually once. If you intentionally reset the phone's identity,
disconnect and select it again to verify its new code.

Virtual microphone:

| OS | Virtual mic |
|----|-------------|
| **Linux** | Micro creates the `Micro` output and `MicroMic` recording source using PulseAudio or the PipeWire Pulse server. Debian and Ubuntu need `pulseaudio-utils` and `libasound2-plugins`. |
| **Windows** | Install [VB-CABLE](https://vb-audio.com/Cable/); the client auto-selects `CABLE Input`. |
| **macOS** | Install [BlackHole](https://github.com/ExistentialAudio/BlackHole); select it as output. |

Full build instructions → [BUILD.md](BUILD.md).

### Playing music during a call

1. On Windows, select **CABLE Input** in Micro and **CABLE Output** as the microphone in your calling app. For a lettered cable, use the same letter on both ends. Select your headphones or speakers as the separate local output.
2. Click **Music** to open the player. Drop files from Explorer onto the window or click **Add tracks**. The selected queue accepts MP3, WAV, FLAC, M4A, AAC, Ogg Vorbis and Ogg Opus files. On Windows, use a drive path. Network shares using UNC paths are skipped. You can prepare queues before connecting your phone.
3. Connect the phone and wait for its mute status. Click any track to play it immediately. The interrupted track stays in its queue. Finished tracks leave the queue automatically.
4. **Pause** pauses the music while the microphone stays live. Drag the playhead to seek, even while paused. **Stop** returns to the start and keeps the track in the queue.
5. Adjust **Track volume** at the bottom of the Music window and **Microphone volume** in Settings. **Mute** silences both in the call while playback continues.
6. With monitoring off, you hear the music directly. Click the headphones button to listen to the recording device selected under **Microphone to monitor**. Choose the same microphone as in the calling app to check the mix.

Music continues to play directly while the headphones button shows a loading ring.
The button turns green when the selected input reaches your headphones. If the
input stops delivering audio, Micro returns to direct playback and retries the input.
An error message tells you which device to check. A muted microphone keeps both
outputs silent. On Windows, **CABLE Input** and **CABLE In 16ch** share one cable,
so choose a separate local output.

Click **New** to create a named queue. Selecting a different queue or closing the Music window
leaves playback running. Click the playing queue's name at the bottom to return to it.
Micro saves queue names, track order, file paths and the selected queue in `music-queues.json`
in its configuration directory. After restarting, open **Music** to restore the queues.
Playback starts only when you choose to play. Unavailable files stay marked in the queue
and are skipped. Reconnect a missing drive and restart Micro to check the paths again.
If a write fails when quitting, you can retry it, cancel quitting or explicitly discard
the unsaved changes. Your connection stays live until Micro exits or you disconnect.
Resetting the app removes the saved queues and leaves your audio files on disk.

Drag a track by its handle. The other tracks move aside to show where it will land.
Release to confirm or press **Esc** to cancel.
Use **Move to another queue** to transfer a track or **Delete** to remove it from the list.
Stop the current track before moving or removing it. You can rename any queue and delete
an empty queue as long as one queue remains.

The phone remembers **Mute** across restarts. On 2.1, either device can request **Unmute**.
A repeated command cannot override a newer decision on the phone. The desktop silences
the mix during startup, while a change is pending and if the phone stops reporting its
state for 2.5 seconds. A failed read or write blocks transmission and shows an error.
A new installation starts unmuted. Reloading the main desktop window stops its streams
before the replacement window can connect.

## Security

Confidentiality + mutual authorization on the LAN: ECDH gives confidentiality, the pinned long-term
keys authenticate every session (HELO and KEYS carry tags only the paired pair can compute), and the
ephemeral keys give forward secrecy. Pairing needs both the 4-digit SAS (with a commitment step that
defeats an active man-in-the-middle, ≈ 1 in 10000 per attempt) **and** an explicit Allow on the
phone. All control traffic is sealed and replay-protected; nothing sent in plaintext can move, mute,
re-key or end a live session. Details in [PROTOCOL.md](PROTOCOL.md). Note: this is a hobby project,
not an audited security product.

Found a vulnerability? Please report it privately — see [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © metwisom

Third-party components keep their own licences — RNNoise (BSD 3-Clause, vendored in
[`tauri/src-tauri/rnnoise/`](tauri/src-tauri/rnnoise)) and Opus (BSD 3-Clause, fetched at build
time). See [NOTICE](NOTICE) for the full attribution.
