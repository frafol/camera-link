# Camera Link architecture

## Goal

USB live view (video + phone microphone audio) from the Camera Android app to
a computer and to OBS, without USB tethering (which can steal the computer's
internet connection) and without anything extra to install on the computer.

## Transport choice

| Option | Verdict |
| --- | --- |
| **ADB forward** | Chosen (only transport). Reliable on every desktop OS, nothing extra to install on the computer: the app downloads Google's Android platform-tools automatically when ADB is missing. Cost: the phone needs developer options + USB debugging enabled and the debugging prompt accepted. |
| USB tethering + WebRTC | Rejected: changes the computer's routing. |
| Native UVC webcam mode | Not available to third-party apps; OEM/system only. |

## Data flow

```
Camera app (Android)                Camera Link (desktop)              OBS
┌───────────────────┐  adb forward ┌──────────────────────┐  local   ┌────────────┐
│ GL pipeline →     │ ───────────► │ decode → preview     │  socket  │ Camera     │
│ MediaCodec H.264  │  WebSocket   │ PCM → speakers (cpal)│ ───────► │ Link source│
│ mic → PCM 48 kHz  │  /companion  │ republish packets ───┼─────────►│ video+audio│
└───────────────────┘              └──────────────────────┘          └────────────┘
```

Packets (see `crates/link-protocol`):

- Video config `[1]`, key/delta frames `[2]`/`[3]` (Annex B H.264).
- Audio config `[19][sample_rate u32 BE][channels u8]` and audio frames
  `[20][pts us i64 BE][PCM s16le interleaved]`: raw PCM at 48 kHz, the phone
  decides mono/stereo.
- Desktop→phone control: hello `[16]`, request keyframe `[17]`, set bitrate
  `[18]`, set audio enabled `[21][0|1]`.
- Pairing token `[22][token UTF-8 base64url]`: phone→desktop only, first
  packet after a successful pairing-code handshake (below). Never
  republished towards OBS and never logged.

USB pairing: the `/companion` handshake carries `X-Camera-Link-Code`
(first pairing, the 6-digit code shown on the phone in LIVE USB mode) or
`X-Camera-Link-Token` (trusted computer), plus `X-Camera-Link-Device`
(stable persisted UUID) and `X-Camera-Link-Device-Name` (hostname). No
`Origin` header is ever sent (the phone rejects browser origins with
403). Missing/wrong auth is 401 (`pairing_required` /
`pairing_wrong_code`), repeated wrong codes lock pairing with 429
(`pairing_locked`). The issued token is stored in the local config
(owner-only permissions where the platform allows) and used by manual
connect and silent auto-connect; a pairing rejection stops auto-connect
retries and is surfaced when the window opens. Settings → Forget pairing
deletes token and device id. Older phones ignore the headers and connect
with no code.

Audio is **on by default** in the desktop app. The UI toggle sends
`SetAudioEnabled` on connect and on every change; turning it off stops the
phone from sending audio, which also silences the OBS source. Local playback
uses cpal on the default output device, resampling/channel-mapping as needed;
a missing audio device degrades to video-only with a notice, never a crash.

The desktop app owns the ADB connection so the app and OBS never contend for
the phone; the OBS plugin is a thin receiver/decoder that outputs video via
`obs_source_output_video` and audio via `obs_source_output_audio`
(`OBS_SOURCE_AUDIO`, interleaved s16; libobs resamples/remixes).

## Phone side (Camera repo)

- `LiveConnectionMode.USB_ADB` next to Wi-Fi: loopback WebSocket companion
  server reachable through `adb forward`.
- Same MediaCodec encoder; microphone PCM packets on the same socket,
  honoring `SetAudioEnabled`.
- Animated tutorial when USB is selected: enable USB debugging → connect
  cable → accept prompt → watch/OBS.

## Phases

1. **Protocol + ADB transport + desktop preview** (this repo, compiling,
   unit-tested) and phone companion server + tutorial.
2. **Installers + updates**: cargo-packager (NSIS/MSI, dmg/pkg, AppImage/deb),
   GitHub Releases update check with SHA-256 verification, code
   signing/notarization notes.
3. **OBS plugin**: libobs registration built in CI per platform, source
   properties (companion address), frame output in I420, audio output.
4. **Hardware matrix**: Edge 60 Pro + a Pixel + a Samsung on
   Windows/macOS/Linux; latency and 4K60 throughput measurements.

## Known limits

- USB debugging must stay enabled on the phone; some managed/work-profile
  devices block it.
- Throughput depends on the phone's USB speed (USB 2.0 phones cap around
  30–40 MB/s, enough for the current bitrate ladder). Raw PCM audio adds
  ~1.5 Mbps stereo.
- Local audio playback uses the default output device only; no device
  picker or volume control in the app yet (OBS has its own mixer).

## Reliability and UI notes

- ADB startup and transport run on worker threads. The egui thread only
  polls their result channels, so connection setup does not block navigation
  or repaint.
- A dedicated stream worker thread owns each session: OBS republishing
  first (shared `Arc` messages, encoding skipped with no OBS client),
  audio playback, and preview decode only while a preview surface is
  visible. The preview uploads the Y/U/V planes to three
  textures and converts them with a BT.709 shader (CPU conversion only as
  a fallback), through a one-slot mailbox with reused buffers. The ADB event queue is bounded (90 packets);
  excess delta/audio frames drop and resync on the next keyframe instead
  of growing RAM and latency. Repaints are event-driven while streaming.
- Closing the window hides to the system tray by default (Settings
  toggle, persisted): stream/OBS/audio continue, preview decode pauses.
  Right-click the tray icon for Open/Quit; left click restores. Linux
  uses the StatusNotifierItem (KSNI) backend, no GTK system libraries;
  without a StatusNotifier host, closing quits as before.
- Dropping a transport session closes its control channel; the ADB worker
  exits and removes the `adb forward` instead of polling forever after a
  disconnect.
- The ADB WebSocket reader validates server frame shape and size, handles
  continuation frames and ping/close control frames, and rejects malformed
  protocol messages before decoding H.264 packets.
- Installer downloads are size-limited, checksum-verified before writing, and
  finalized via a temporary file so an interrupted download cannot appear as
  a completed installer.
- Preview, OBS, Updates, and Settings are separate views; the app adapts the
  connection cards to narrow windows.

## Settings and local files

- Settings are read once, kept in memory and saved atomically.
- Downloaded platform-tools live in the user data directory and are only
  installed after `adb version` succeeds.
- All locales are built into the app; downloaded files override them.
- Local audio queues at most 120 ms.
