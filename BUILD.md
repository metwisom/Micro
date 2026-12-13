# Build commands

Micro 2.1.0 has two artifacts, the **client** (`tauri/`, desktop) and the **server** (`android/`, APK).
The Tauri client must be built **on the target OS** — there's no reliable cross-compile.
Desktop installers and Android production release builds are unsigned by default.
For local Android testing, see the [debug signing option](#local-testing-of-the-optimized-release).

> **Shortcut:** [`scripts/`](scripts) has one build script per OS that checks the toolchain,
> installs the JS dependencies and produces the installers — and on Linux installs the system
> dependencies too:
>
> ```bash
> ./scripts/build-linux.sh          # deps + .deb/.AppImage
> ./scripts/build-macos.sh          # .app + .dmg  (--universal for Intel + Apple Silicon)
> .\scripts\build-windows.ps1       # NSIS installer + portable .exe
> ```
>
> The rest of this file documents the same steps by hand. See [`scripts/README.md`](scripts/README.md)
> for the flags and the per-distro package lists.

---

## Client — Tauri (Windows / macOS / Linux)

Use stable Rust 1.90 or later, Node.js 22 and **CMake 3.16 or later**. The Rust `opus` 0.4.0 crate uses
`opusic-sys` 0.7.9 to compile and statically link the bundled Opus 1.6.1 source on every
desktop OS. A C compiler and CMake are needed for Rust tests too. You can set `CMAKE` to
the absolute path of the executable if it is outside `PATH`.

To regenerate the icon set after changing `icon.png`, run this from the repository root.
```bash
cd tauri
npm ci
npm run tauri icon ../icon.png
```

### Windows
Install Rust (`x86_64-pc-windows-msvc`), Visual Studio Build Tools with **Desktop development
with C++** and the WebView2 runtime. The [Windows script](scripts/build-windows.ps1) finds
Visual Studio's **C++ CMake tools for Windows** even outside `PATH`. For the manual commands,
put CMake on `PATH` or set `$env:CMAKE` to the full path of `cmake.exe`.

```powershell
$env:Path = "$HOME\.cargo\bin;$env:Path"
cd tauri
npm ci
npm run tauri build -- --bundles nsis
```
Output: `tauri\src-tauri\target\release\micro-client.exe` (portable) and
`...\target\release\bundle\nsis\Micro_<version>_x64-setup.exe` (installer).
For an MSI too: `--bundles nsis,msi` (downloads WiX on first run).

### macOS
Install the Xcode Command Line Tools (`xcode-select --install`) and CMake (`brew install cmake`).

```bash
cd tauri
npm ci
npm run tauri build -- --bundles app,dmg
```
Universal (Intel + Apple Silicon):
```bash
rustup target add x86_64-apple-darwin aarch64-apple-darwin
npm run tauri build -- --target universal-apple-darwin --bundles app,dmg
```
Output: `tauri/src-tauri/target/release/bundle/macos/Micro.app` and `.../dmg/Micro_<version>_*.dmg`.
Virtual mic: install **BlackHole**; pick it as the output device, apps record from it.

### Linux
Prereqs (Debian/Ubuntu):
```bash
sudo apt install -y build-essential pkg-config cmake libwebkit2gtk-4.1-dev \
  libssl-dev libayatana-appindicator3-dev librsvg2-dev libasound2-dev libxdo-dev libfuse2 \
  pulseaudio-utils libasound2-plugins
# Rust via rustup if not present.
```
`pkg-config` locates GTK and ALSA. The client needs no system Opus package at build time or runtime.
`libfuse2` is only needed to *run* the resulting AppImage.
Or just run [`scripts/build-linux.sh`](scripts/build-linux.sh), which handles this per distro.
Build:
```bash
cd tauri
npm ci
npm run tauri build -- --bundles deb,appimage    # add ,rpm on Fedora/openSUSE
```
Output: `tauri/src-tauri/target/release/bundle/{deb,appimage}/...`.
Start PulseAudio or the PipeWire Pulse server before launching Micro. The client uses `pactl`
to create the `Micro` output and the `MicroMic` recording source. Its private ALSA configuration
uses the Pulse plugin. The AppImage also needs these two runtime packages on the host.

### Dev run (any OS)
```bash
cd tauri
npm run tauri dev
```

---

## Server — Android (APK)

Install the Android SDK (API 36), **NDK**, **CMake 3.22.1** and JDK 21. The Android build
downloads Opus 1.6.1, checks the SHA-256 digest and links it statically into the JNI library.
To reuse a local copy, set `MICRO_OPUS_ARCHIVE` to the absolute path of the original
`opus-1.6.1.tar.gz` before configuring CMake. The same checksum applies.
Clang maps native source paths to `opus` and `jni` so assertion messages omit the
local checkout path. The Windows build script also maps Cargo and project paths in
the standard x64 MSVC configuration. If you supply custom Rust flags, provide your
own `--remap-path-prefix` values. When switching path settings, build in a fresh
target directory because Cargo can reuse an existing native Opus archive.

```bash
cd android
./gradlew :app:assembleDebug     # app/build/outputs/apk/debug/app-debug.apk
./gradlew :app:assembleRelease   # app/build/outputs/apk/release/app-release-unsigned.apk
```
On Windows use `.\gradlew.bat` in place of `./gradlew`. The debug APK is installable with
the local debug key. Sign the unsigned release separately with your production key before distribution.

Install on a connected phone:
```bash
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

### Local testing of the optimized release

To test the release build on your own phone with the local debug key, run the following
in `android/`. An in-place update requires the same signing key as the installed app.

```powershell
.\gradlew.bat "-Pmicro.localSigning=true" :app:assembleRelease
adb install -r app/build/outputs/apk/release/app-release.apk
```

On macOS or Linux use `./gradlew -Pmicro.localSigning=true :app:assembleRelease`.
Keep this flag local to the command. Leave it unset for CI and production builds.

---

## All platforms at once (CI)
Tauri can't cross-compile cleanly, so for "all OSes in one go" use a CI matrix
(GitHub Actions `runs-on: [windows-latest, macos-latest, ubuntu-latest]`) running the per-OS
commands above. Android builds on any runner with the SDK/NDK.
