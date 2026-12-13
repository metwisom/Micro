# Build scripts — desktop client

One script per host OS. Each one verifies the toolchain, installs the JS dependencies and
produces the installer(s) for that platform. The Tauri client **cannot be cross-compiled**, so
run the script on the OS you are building for.

| Script | Host | Default output |
|--------|------|----------------|
| [`build-linux.sh`](build-linux.sh) | Linux | `.deb` + `.AppImage` |
| [`build-macos.sh`](build-macos.sh) | macOS | `Micro.app` + `.dmg` |
| [`build-windows.ps1`](build-windows.ps1) | Windows | NSIS installer + portable `.exe` |

`common.sh` holds the helpers shared by the two shell scripts — it is sourced, not run.

All three scripts need **CMake 3.16 or later** and a C compiler. Micro 2.1.0 uses
`opus` 0.4.0 with `opusic-sys` 0.7.9 to compile and statically link the bundled
Opus 1.6.1 source. To select a specific CMake executable, set `CMAKE` to its absolute path.

See [BUILD.md](../BUILD.md) to build the Android APK or sign a local test release.

## Linux

Installs the system dependencies too (the only platform where that is scripted), asking for
confirmation before touching anything with `sudo`.

```bash
./scripts/build-linux.sh                # install deps (prompts), then build
./scripts/build-linux.sh --yes          # no prompts, for CI
./scripts/build-linux.sh --skip-deps    # build only
./scripts/build-linux.sh --deps-only    # prepare the machine, build later
./scripts/build-linux.sh --bundles deb  # deb | appimage | rpm | none
```

Package managers: **apt** (Debian/Ubuntu/Mint/Pop), **dnf** (Fedora/RHEL), **pacman** (Arch/Manjaro),
**zypper** (openSUSE). An unknown distribution prints the dependency list and stops instead of
guessing. If one package name does not exist on your release, the script falls back to installing
them one by one and reports what it skipped rather than aborting.

What gets installed and why:

| Package | Needed for |
|---------|-----------|
| C toolchain (`build-essential` / `gcc`) | RNNoise and Opus |
| `cmake` | building the bundled Opus source |
| `pkg-config` | locating the GTK and ALSA libraries |
| `webkit2gtk-4.1`, `libsoup3`, `javascriptcoregtk-4.1`, `gtk3`, `librsvg2` | the Tauri v2 webview (4.0 is the v1 series and will not work) |
| `libayatana-appindicator3` | the tray icon |
| `libxdo` | global shortcut handling |
| `alsa` (`libasound2-dev`) | audio output via cpal |
| `openssl` | transitive dependency of the keyring / Secret Service stack |
| `libfuse2` | required at runtime to *launch* the AppImage |

The installed client needs no system Opus package. It uses `pactl` on `PATH` to create
the PulseAudio/PipeWire sink `Micro` and recording source `MicroMic`. The ALSA Pulse
plugin routes audio to the sink.

## macOS

```bash
./scripts/build-macos.sh              # native architecture
./scripts/build-macos.sh --universal  # Intel + Apple Silicon in one binary
./scripts/build-macos.sh --bundles app
```

The script offers to install the Xcode command line tools (`xcode-select --install`)
and CMake (`brew install cmake`) when missing.

Virtual mic: install [BlackHole](https://github.com/ExistentialAudio/BlackHole) and select it as
the output device. Builds are unsigned, so Gatekeeper warns on first launch — right-click → Open,
or `xattr -dr com.apple.quarantine /Applications/Micro.app`.

## Windows

```powershell
.\scripts\build-windows.ps1
.\scripts\build-windows.ps1 -Bundles "nsis,msi"
.\scripts\build-windows.ps1 -Bundles none   # portable .exe only
```

The script checks MSVC C++ build tools, CMake, Rust, Node and the WebView2 runtime.
It uses `$env:CMAKE` if set. Otherwise it searches `PATH` and then Visual Studio installations
via `vswhere.exe`. Install **C++ CMake tools for Windows** in Visual Studio or run
`winget install --id Kitware.CMake` and open a new terminal.

It also copes with **Micro already running**: a live process holds an exclusive handle on
`micro-client.exe`, so the linker cannot replace it and cargo would otherwise fail after several
minutes with a bare `os error 5`. Windows still allows *renaming* a running image, so the script
moves the old build aside (`micro-client.locked1.exe`) and links over the free path. You do not have
to quit Micro to build — but the instance you have open keeps running the old build until you quit
and relaunch it. Leftovers are swept on the next build.

Virtual mic: install [VB-CABLE](https://vb-audio.com/Cable/) — the client auto-selects
`CABLE Input`.

## Release dependency audit

Manual CI runs check the Rust dependencies of the Windows build and the Android release
runtime against [OSV](https://osv.dev/). To reproduce with Node 22, run the first command
on Windows in Git Bash and the second from any host with the Android SDK. Start at the
repository root.

```bash
set -o pipefail
cargo tree --locked --manifest-path tauri/src-tauri/Cargo.toml --color never --prefix none --format '{p}' -e normal,build |
  node scripts/audit-deps.mjs rust
(cd android && ./gradlew --console=plain :app:dependencies --configuration releaseRuntimeClasspath) |
  node scripts/audit-deps.mjs android
```

Only public package names, ecosystems and resolved versions go to OSV. The script checks
crates against the crates.io entries in `Cargo.lock` and allows known public Maven groups.
Review the group list in [audit-deps.mjs](audit-deps.mjs) when adding a new Android provider.
The check fails on an advisory match or invalid input. A warning with exit code 2 means
the service was unavailable or its report was incomplete. Repeat the check before release.

## Common notes

- **First build is slow** (several minutes): the release profile uses fat LTO with a single
  codegen unit, and RNNoise is compiled from C. Later builds reuse `tauri/src-tauri/target`.
- **Requirements** include stable Rust (MSVC toolchain on Windows), CMake and Node ≥ 18. `npm test` needs
  **Node 22+**, because the test script hands a glob to `node --test` and the runner only expands
  globs itself from Node 22 on — which is what CI pins.
- **Always build through these scripts (or `npm run tauri build`), never with a bare
  `cargo build --release`.** The Tauri CLI runs the frontend build first (`beforeBuildCommand`);
  plain cargo does not, so it can produce a binary with no embedded UI that falls back to the dev
  URL and greets you with `ERR_CONNECTION_REFUSED` on `localhost:1420` — observed on Windows.
- **Dev run** instead of a release build: `cd tauri && npm run tauri dev`.
- **Tests:** `cd tauri/src-tauri && cargo test` (Rust) and `cd tauri && npm test` (front-end).
- **Extra flags** are forwarded to the Tauri CLI after `--`, e.g.
  `./scripts/build-linux.sh --skip-deps -- --verbose`.
- **Executable bit** is tracked in git (`build-linux.sh`, `build-macos.sh` and `android/gradlew`
  are mode 100755), so a fresh clone can run them directly. `common.sh` is sourced, not executed,
  and stays non-executable. Add any new script with `git add --chmod=+x`.
