# Camera Link virtual webcam (Windows)

Status: **scaffold, not yet shipped in releases.** The desktop app already
publishes decoded I420 frames to the named shared memory
`Local\CameraLinkVirtualWebcam` (header `CLVC`, width, height, sequence,
then packed I420, max 3840x2160) when the Virtual webcam toggle is on.

What remains for a selectable "Camera Link" webcam on Windows:

1. A DirectShow source filter DLL (`camera_link_vcam.dll`, C++/COM,
   `IBaseFilter` + `IPin` outputting `MEDIASUBTYPE_I420`/`NV12`) reading
   the shared-memory ring above. Media Foundation virtual cameras
   (`MFCreateVirtualCamera`, Windows 11) are the alternative and also
   need a COM component.
2. Build with MSVC in CI and ship the DLL in the installer.
3. One-time registration. Per-user registration
   (`HKCU\Software\Classes\CLSID\...` + DirectShow category) avoids admin
   rights for most apps; some apps only enumerate machine-registered
   devices.
4. Code signing strongly recommended: unsigned COM DLLs are blocked by
   some hardened apps.

Until the filter ships and is registered, Windows apps cannot select the
phone as a webcam from Camera Link alone. OBS Virtual Camera with the
Camera Link source is the working fallback.
