# Camera Link

[![CI](https://github.com/frafol/camera-link/actions/workflows/ci.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/ci.yml)
[![Release](https://github.com/frafol/camera-link/actions/workflows/release.yml/badge.svg)](https://github.com/frafol/camera-link/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/frafol/camera-link)](https://github.com/frafol/camera-link/releases/latest)

**Plug the phone in. See its camera on your computer.**

Camera Link is the desktop companion for the [Camera](https://github.com/frafol/camera)
Android app. Connect the phone with a USB cable and watch its live view in the
app or in OBS — **no USB debugging, no tethering, no network, no cloud**.

![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-blue)
![Rust](https://img.shields.io/badge/built%20with-Rust-orange)

## Why

Streaming a phone camera over USB usually means one of three bad options:

| Approach | Problem |
| --- | --- |
| USB tethering | Can steal the computer's internet connection and default route |
| ADB (`adb reverse`) | Needs developer options and USB debugging — not plug and play |
| Wi-Fi / WebRTC | Great, until the network is crowded, captive, or absent |

Camera Link uses **Android Open Accessory (AOA)** instead — the protocol
Android Auto uses. The computer asks the phone to re-enumerate as a USB
accessory, Android hands the Camera app a dedicated bulk channel, and the
H.264 stream travels over the cable. Your computer's network is untouched and
USB debugging stays off. If AOA cannot be claimed on some device/driver
combination, Camera Link falls back to ADB automatically.

## Install

Download the installer for your platform from the
[latest release](https://github.com/frafol/camera-link/releases/latest):

| Platform | Asset | Notes |
| --- | --- | --- |
| Windows 10/11 x64 | `camera-link-windows-x64-setup.exe` | First AOA connection may ask for administrator approval once, to bind the accessory interface to Microsoft's WinUSB driver. After that: plug and play. |
| macOS (Apple silicon) | `camera-link-macos-arm64.dmg` | No driver needed. |
| Linux x64 | `camera-link-linux-x64.AppImage` or `camera-link-linux-x64.deb` | The deb ships a udev rule so the accessory interface is claimable without root. |

Every release also publishes **`SHA256SUMS.txt`**. Verify a manual download
with `sha256sum -c SHA256SUMS.txt` (Linux), `shasum -a 256 -c SHA256SUMS.txt`
(macOS), or `Get-FileHash` (Windows). The in-app updater does this for you:
it downloads the installer for your platform and refuses to open it unless
its SHA-256 matches the published sums.

## Use

1. On the phone, open **Camera → LIVE → USB (Camera Link)** and follow the
   short tutorial.
2. Connect the phone to the computer with a data cable.
3. Open Camera Link, press **Scan for phone**, then **Connect**. Allow the
   USB accessory when Android asks.
4. Press **Start transmission** on the phone. Watch the preview in Camera
   Link, or add the **Camera Link** source in OBS.

Video only for now, like the existing USB mode; microphone audio stays on
the Wi-Fi/WebRTC transport. Start with the phone already in the orientation
you want to stream.

## How it works

```
Camera app (Android)                Camera Link (desktop)              OBS
┌───────────────────┐  AOA bulk    ┌──────────────────────┐  local   ┌────────────┐
│ GL pipeline →     │ ───────────► │ decode → preview     │  socket  │ Camera     │
│ MediaCodec H.264  │  packets     │ republish packets ───┼─────────►│ Link source│
└───────────────────┘              └──────────────────────┘          └────────────┘
        ▲ ADB fallback: adb reverse → loopback WebSocket /companion
```

- The desktop app owns the USB connection, so the app and OBS never fight
  over the accessory interface; the OBS plugin is a thin receiver/decoder.
- Packets are the phone's existing USB payloads (config / key / delta,
  Annex B H.264), length-prefixed on the bulk stream, plus small control
  packets back to the phone (request keyframe, set bitrate).
- The interface is Material You styled: tonal surfaces, large radii,
  animated connection states.

Design details and phases: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## Updates

Camera Link checks GitHub Releases at startup. When a newer stable release
exists it offers **Download & verify SHA-256**: the installer for your
platform is downloaded, its digest is checked against the release's
`SHA256SUMS.txt`, and only a verified file can be opened from the app. A
mismatch discards the download and says so.

## Repository layout

| Path | What |
| --- | --- |
| `crates/link-protocol` | Wire protocol shared with the phone |
| `crates/link-core` | AOA host, ADB fallback, update check + verified download |
| `crates/camera-link-app` | Material You desktop app (egui): scan, connect, preview, stats, updater |
| `crates/obs-plugin` | OBS source plugin (receiver/decoder core; libobs registration built in CI) |
| `packaging/` | udev rule and installer metadata |
| `.github/workflows/` | CI on every push; installers + `SHA256SUMS.txt` on every `v*` tag |

## Build from source

```bash
# Linux also needs: libusb-1.0-0-dev libxkbcommon-dev libwayland-dev libgl1-mesa-dev
cargo test -p link-protocol -p link-core
cargo run -p camera-link-app
```

## Status

Phase 1 (protocol, transports, desktop preview, updater, installers) is in
place and CI-verified. Still ahead: OBS libobs registration in CI, the
Windows WinUSB helper in the installer, and a hardware matrix (Pixel,
Samsung, Motorola) across Windows/macOS/Linux. Known limits are tracked in
[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## License

GPL-3.0-only.
