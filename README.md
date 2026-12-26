# Camera Link

[![CI](https://github.com/frafol/camera-link/actions/workflows/ci.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/ci.yml)
[![Release](https://github.com/frafol/camera-link/actions/workflows/release.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/frafol/camera-link)](https://github.com/frafol/camera-link/releases/latest)

**Plug the phone in. See its camera — and hear its microphone — on your
computer.**

Camera Link is the desktop companion for the [Camera](https://github.com/frafol/camera)
Android app. Connect the phone with a USB data cable and watch its live view
(with phone microphone audio) in the desktop preview or OBS. The transport is
ADB only: no tethering, Wi-Fi, or cloud, and nothing extra to install on the
computer — if ADB is missing, Camera Link downloads Google's Android
platform-tools automatically.

## Quick start

1. Install Camera Link for Windows, macOS, or Linux from the
   [latest release](https://github.com/frafol/camera-link/releases/latest).
2. On Android, enable **USB debugging** in developer options, connect the
   phone with a USB data cable, unlock it, and accept the debugging prompt.
3. On Android, open **Camera → LIVE → USB (ADB)** and press
   **Start transmission**.
4. In Camera Link, press **Connect via ADB**. The desktop preview opens
   automatically; for OBS, install the plugin from the **OBS** tab and add
   **Sources → + → Camera Link**.

### First open on macOS

Camera Link is ad-hoc signed but not notarized (notarization needs a paid
Apple Developer ID), so macOS Gatekeeper blocks the first launch with
"Apple cannot verify that Camera Link is free of malware". This is expected
for an unnotarized app, not a sign the download is corrupt — every release
asset is still verified against `SHA256SUMS.txt` by the in-app updater.
To open it the first time: drag **Camera Link** to Applications, then either
right-click it and choose **Open** (confirm **Open** in the dialog), or go to
**System Settings → Privacy & Security** and click **Open Anyway** next to
the Camera Link message. After that first approval it opens normally. The
same applies to updates installed from a fresh DMG download.

Keep the desktop app running while OBS uses the Camera Link source.
Closing the window keeps Camera Link running in the system tray (the small
icon near the clock/Wi-Fi) so the stream, OBS feed and audio continue in the
background; right-click the tray icon to reopen it or quit for real. This
can be turned off in **Settings**. On Linux the tray needs a panel that
hosts StatusNotifier items (KDE, GNOME with an extension, most others);
without one, closing the window quits the app.

## Transport and audio

- **USB / ADB:** Camera Link runs `adb forward` to the phone's loopback
  companion server (the forward is removed when the session ends). It
  requires Android USB debugging and an accepted debugging prompt. Camera
  Link can download Google's Android platform-tools when ADB is not
  installed.
- **Audio:** the phone sends raw PCM audio (48 kHz, mono or stereo as
  announced by the phone). It plays on the computer's default output device
  and is forwarded to the OBS source. Audio is **on by default**; the
  **Audio: on/off** toggle in the app tells the phone to start/stop sending
  it (so turning it off also silences OBS). If no audio output device is
  available, video keeps working and the app shows a notice.

Connection operations run asynchronously so slow ADB startup does not freeze
the window.

## Troubleshooting

- **No phone found / unauthorized:** unlock Android, confirm the cable
  supports data, enable USB debugging, accept the debugging prompt on the
  phone, then connect again.
- **Connected, but the preview is black:** confirm that transmission was
  started on the phone in USB (ADB) mode. The desktop requests a keyframe
  after connection.
- **No sound:** check the **Audio: on/off** toggle and the computer's
  default output device. In OBS, check the Camera Link source volume/mute in
  the audio mixer.
- **OBS cannot see the source:** install the matching plugin from the OBS tab,
  close and restart OBS, then add the source again. Keep Camera Link connected.

## OBS

Camera Link owns the ADB connection and republishes the same packet stream
(video and audio) to `127.0.0.1:8766`. The OBS plugin is a lightweight
receiver/decoder and does not talk to the phone itself, avoiding conflicts
between the desktop app and OBS. The plugin exposes both video and audio, so
the phone microphone appears in the OBS audio mixer.

The plugin is installed from a GitHub Release only after its SHA-256 checksum
matches the release's `SHA256SUMS.txt`. On Windows it is placed in
`%ProgramData%\obs-studio\plugins\camera-link\bin\64bit\camera-link.dll`,
the folder OBS actually loads third-party plugins from.

## Updates and security

The desktop app checks stable GitHub Releases in the background. The in-app
updater verifies installer SHA-256 against the published `SHA256SUMS.txt`
before making the file available to open. This detects download corruption or
asset substitution relative to the published checksum file; the checksum and
asset are served by the same GitHub release channel.

## Build from source

Linux also needs `libasound2-dev` (audio playback via cpal), `libxkbcommon-dev`,
`libwayland-dev`, and `libgl1-mesa-dev`.

```bash
cargo fmt --all --check
cargo test -p link-protocol -p link-core
cargo check -p camera-link-app
cargo check --manifest-path crates/obs-plugin/Cargo.toml
cargo run -p camera-link-app
```

## Project layout

| Path | Purpose |
| --- | --- |
| `crates/link-protocol` | USB packet protocol shared with the Android app |
| `crates/link-core` | ADB transport, update checks and verified downloads |
| `crates/camera-link-app` | Desktop UI, camera preview, audio playback, settings and updater |
| `crates/obs-plugin` | OBS source receiver, H.264 decoder and audio output |
| `.github/workflows/` | CI and release packaging |

## Known limitations

- USB (ADB) mode requires USB debugging enabled on the phone.
- Audio is raw PCM over the same connection; the phone decides mono/stereo.
  Local playback uses the default output device only (no device picker yet).
- The OBS plugin must match the installed OBS/libobs ABI.
- Hardware testing is still required across Android device vendors, USB
  controllers, macOS, and Linux distributions.

## License

GPL-3.0-only.
