# Camera Link virtual webcam (Windows)

DirectShow source filter DLL (`camera_link_vcam.dll`) that exposes the
phone stream as a selectable **"Camera Link"** webcam in Windows apps
that enumerate DirectShow video input devices.

This directory is not a Cargo crate: it holds the C++ sources that
`crates/camera-link-app/build.rs` compiles with MSVC during the normal
`cargo build` on Windows and embeds into the app executable
(`CAMERA_LINK_VCAM_DLL`, via `include_bytes!`). On other platforms the
build script points that variable at an empty placeholder file. No
separate build step or workflow change is needed.

## Provenance

Vendored and adapted from [softcam](https://github.com/tshino/softcam)
by tshino (MIT), which in turn bundles the Microsoft DirectShow Base
Classes (MIT). See [LICENSE](LICENSE). Camera Link changes versus
upstream:

- Filter name is `Camera Link` (upstream: `DirectShow Softcam`).
- New CLSID `{3249368C-F3F3-432A-B32F-454EFDC94FF4}` (upstream:
  `{AEF3B972-5FA5-4647-9571-358EB472BC9E}`), so both DLLs can be
  registered side by side.
- Shared-memory/mutex names are `CameraLinkVirtualWebcam/...`
  (upstream: `DirectShow Softcam/...`), so the two never cross-talk.
- DLL file name is `camera_link_vcam.dll`.

Layout mirrors upstream: `src/camera_link_vcam.cpp` (filter
registration + sender exports), `src/softcamcore/` (filter, frame
buffer, sender implementation) and `src/baseclasses/` (Microsoft Base
Classes, unmodified).

## How it works

The DLL plays both roles:

1. **Sender API** (exported, softcam-compatible `sc*` names, declared
   in `src/camera_link_vcam.h`): the desktop app loads the DLL, calls
   `scCreateCamera(width, height, framerate)`, then `scSendFrame` per
   frame. Frames are packed **BGR24** (blue first), top row first,
   `width * height * 3` bytes; width and height must be positive
   multiples of four. `scWaitForConnection` / `scIsConnected` report
   whether a consumer app is attached, `scDeleteCamera` tears the
   instance down. Only one sender instance can exist at a time.
2. **DirectShow filter**: `DllRegisterServer` registers the filter
   under the video input device category
   (`CLSID_VideoInputDeviceCategory`) with merit `MERIT_DO_NOT_USE`;
   `DllUnregisterServer` removes it. When a consumer instantiates the
   filter it opens the shared frame buffer the sender created and
   outputs `MEDIASUBTYPE_RGB24` at the sender's dimensions/framerate.
   The sender must therefore be created (and kept alive) before the
   consumer connects; if no sender is active the filter instance is
   created but invalid and produces no frames.

Sender and filter communicate through session-local named shared
memory (`CameraLinkVirtualWebcam/SharedMemory`) guarded by a named
mutex, with watchdog heartbeats on both sides so a crashed sender or
consumer is detected. Because the names have no `Global\` prefix, the
app and the consuming process must run in the same Windows session
(the normal desktop case).

## Registration and signing

The app is responsible for extracting the embedded DLL and registering
it **system-wide**, like upstream softcam's elevated installer: the
DirectShow system device enumerator Meet/OBS use does not list
devices registered only per-user under `HKCU` (the 0.3.1 behaviour,
which never appeared in other apps). The app relaunches itself
elevated once (UAC) to extract the DLL to
`%ProgramData%\Camera Link\vcam\` and call its `DllRegisterServer`,
which writes `HKLM\Software\Classes\CLSID\...` plus the video input
device category instance; a per-user registration remains only as a
fallback when elevation is declined, with a warning in the UI. The
DLL is **unsigned** (no paid code
signing): most DirectShow consumers load it fine, but hardened apps
that only load signed COM DLLs will not see the camera. OBS Virtual
Camera with the Camera Link source remains the fallback there.

Note the DLL architecture must match the consumer: an x64 DLL serves
64-bit apps, an ARM64 DLL serves ARM64 apps; 32-bit consumers would
need a separate Win32 build, which is not shipped.
