# Camera Link architecture

## Goal

Plug-and-play USB live view from the Camera Android app to a computer and to
OBS, without USB debugging (the current ADB transport) and without USB
tethering (which can steal the computer's internet connection).

## Transport choice

| Option | Verdict |
| --- | --- |
| **Android Open Accessory (AOA)** | Chosen. No debugging, no network, dedicated bulk channel. Windows needs a one-time WinUSB binding for the accessory interface. The app's driver button downloads Zadig 2.9 from the official libwdi release, verifies it against a SHA-256 pinned in the source (GitHub publishes no digest for that asset), and opens it elevated; the user selects the phone/accessory and WinUSB in Zadig. This is not yet a fully automated one-click install; macOS/Linux need no driver (Linux: udev rule). |
| ADB forward | Fallback only. Reliable, but requires developer options + USB debugging. |
| USB tethering + WebRTC | Rejected: changes the computer's routing. |
| Native UVC webcam mode | Not available to third-party apps; OEM/system only. |
| WebUSB | Same Windows driver problem as AOA, plus a browser in the loop. |

## Data flow

```
Camera app (Android)                Camera Link (desktop)              OBS
┌───────────────────┐  AOA bulk    ┌──────────────────────┐  local   ┌────────────┐
│ GL pipeline →     │ ───────────► │ decode → preview     │  socket  │ Camera     │
│ MediaCodec H.264  │  packets     │ republish packets ───┼─────────►│ Link source│
└───────────────────┘              └──────────────────────┘          └────────────┘
        ▲ ADB fallback: adb forward → phone loopback WebSocket /companion (forward removed at session end)
```

Packets are identical to the phone's existing USB WebSocket payloads
(config / key / delta, Annex B), length-prefixed on the bulk stream, plus
desktop→phone control packets (hello, request keyframe, set bitrate).
See `crates/link-protocol`.

The desktop app owns USB so the app and OBS never contend for the accessory
interface; the OBS plugin is a thin receiver/decoder.

## Phone side (Camera repo)

- `LiveConnectionMode.USB_AOA` next to Wi-Fi and USB (ADB).
- Accessory filter (`res/xml/accessory_filter.xml`) matching manufacturer
  `frafol` / model `Camera Link`, so Android offers to open Camera when the
  desktop switches the phone into accessory mode.
- Same MediaCodec encoder; packets written to the accessory stream instead
  of the WebSocket.
- Animated tutorial when USB is selected: install Camera Link → connect
  cable → allow accessory → watch/OBS.

## Phases

1. **Protocol + transports + desktop preview** (this repo, compiling,
   unit-tested) and phone AOA transport + tutorial.
2. **Installers + updates**: cargo-packager (NSIS/MSI, dmg/pkg, AppImage/deb),
   Windows WinUSB helper, Linux udev rule, GitHub Releases update check,
   code signing/notarization notes.
3. **OBS plugin**: libobs registration built in CI per platform, source
   properties (companion address), frame output in I420.
4. **Hardware matrix**: Edge 60 Pro + a Pixel + a Samsung on
   Windows/macOS/Linux; latency and 4K60 throughput measurements.

## Known limits

- Windows first connection needs the one-time WinUSB binding (admin prompt + Zadig step above). Replacing the whole composite phone driver can break MTP file transfer; bind only the accessory interface when possible and restore via Device Manager if needed.
- AOA bulk throughput depends on the phone's USB speed (USB 2.0 phones cap
  around 30–40 MB/s, enough for the current bitrate ladder).
- Video only for now, like the existing USB mode; audio stays Wi-Fi/WebRTC.


## Reliability and UI notes

- USB enumeration and transport startup run on worker threads. The egui thread
  only polls their result channels, so device probing and AOA re-enumeration do
  not block navigation or repaint.
- Dropping a transport session closes its control channel; the AOA and ADB
  workers exit instead of polling forever after a disconnect.
- The ADB WebSocket reader validates server frame shape and size, handles
  continuation frames and ping/close control frames, and rejects malformed
  protocol messages before decoding H.264 packets.
- Installer downloads are size-limited, checksum-verified before writing, and
  finalized via a temporary file so an interrupted download cannot appear as
  a completed installer.
- Preview, OBS, Updates, and Settings are separate views; the app adapts the
  connection cards to narrow windows.
