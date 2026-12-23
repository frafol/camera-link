# Camera Link

[![CI](https://github.com/frafol/camera-link/actions/workflows/ci.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/ci.yml)
[![Release](https://github.com/frafol/camera-link/actions/workflows/release.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/frafol/camera-link)](https://github.com/frafol/camera-link/releases/latest)

**Plug the phone in. See its camera on your computer.**

Camera Link is the desktop companion for the [Camera](https://github.com/frafol/camera)
Android app. Connect the phone with a USB data cable and watch its live view
in the desktop preview or OBS — no USB debugging, tethering, Wi-Fi, or cloud
required when using the native AOA transport.

## Quick start

1. Install Camera Link for Windows, macOS, or Linux from the
   [latest release](https://github.com/frafol/camera-link/releases/latest).
2. On Android, open **Camera → LIVE → USB (Camera Link)**.
3. Connect the phone with a USB data cable, unlock it, and press **Scan for phone**.
4. Choose the detected phone and approve the Android accessory prompt.
5. Press **Start transmission** on the phone. The desktop preview opens
   automatically; for OBS, install the plugin from the **OBS** tab and add
   **Sources → + → Camera Link**.

Keep the desktop app running while OBS uses the Camera Link source.

## Transports

- **USB / Android Open Accessory (recommended):** plug-and-play USB streaming.
  USB debugging stays off and the computer's network connection is untouched.
- **USB / ADB fallback:** only use this when AOA cannot be claimed. It requires
  Android USB debugging and an accepted debugging prompt. Camera Link can
  download Google's Android platform-tools when ADB is not installed.

The app presents USB scan and connection operations asynchronously so slow USB
enumeration or driver prompts do not freeze the window.

## Troubleshooting

- **No phone found:** unlock Android, confirm the cable supports data, try a
  different USB port, then scan again.
- **Windows lists the phone but cannot start AOA:** use **Install Windows
  driver** on the device card. Camera Link downloads Zadig from the official
  libwdi release, verifies its pinned SHA-256, and opens it with an admin
  prompt; select the phone/accessory, choose WinUSB, install, then reconnect
  and scan again. Prefer binding only the accessory interface: replacing the
  whole phone driver can break MTP file transfer (restore in Device Manager
  by uninstalling the device and deleting its driver). The ADB fallback
  (`adb forward`, removed when the session ends) is available when driver
  setup is not possible.
- **Android does not show the accessory prompt:** open Camera → LIVE → USB
  (Camera Link) on the phone and reconnect the cable.
- **Connected, but the preview is black:** confirm that transmission was
  started on the phone. The desktop requests a keyframe after connection.
- **OBS cannot see the source:** install the matching plugin from the OBS tab,
  close and restart OBS, then add the source again. Keep Camera Link connected.

## OBS

Camera Link owns the USB device and republishes the same packet stream to
`127.0.0.1:8766`. The OBS plugin is a lightweight receiver/decoder and does not
try to claim USB, avoiding conflicts between the desktop app and OBS.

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

Linux also needs `libusb-1.0-0-dev`, `libxkbcommon-dev`, `libwayland-dev`,
and `libgl1-mesa-dev`.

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
| `crates/link-core` | AOA transport, ADB fallback, update checks and verified downloads |
| `crates/camera-link-app` | Desktop UI, camera preview, settings and updater |
| `crates/obs-plugin` | OBS source receiver and H.264 decoder |
| `packaging/` | Linux udev rule and installer metadata |
| `.github/workflows/` | CI and release packaging |

## Known limitations

- USB mode currently carries video only; microphone audio remains part of the
  Wi-Fi/WebRTC transport.
- The OBS plugin must match the installed OBS/libobs ABI.
- Hardware testing is still required across Android device vendors, USB
  controllers, Windows driver bindings, macOS, and Linux distributions.

## License

GPL-3.0-only.
