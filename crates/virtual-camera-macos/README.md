# Camera Link virtual webcam (macOS)

Status: **scaffold, blocked on signing.** macOS virtual cameras require a
CoreMediaIO **system extension** (`CMIOExtension`) bundled inside the app,
with the `com.apple.developer.system-extension.install` entitlement. That
entitlement, signing and notarization require a paid Apple Developer ID;
an ad-hoc signed build cannot install the extension, so no fake device is
claimed here.

Planned design once a Developer ID is available:

1. `CameraLinkCameraExtension` (Swift, `CMIOExtensionProvider` +
   `CMIOExtensionStream`) advertising one stream, I420/NV12.
2. Frames arrive from the desktop app over a local socket / shared
   memory (same packed-I420 layout as the Windows ring).
3. The app requests extension activation on first toggle
   (`OSSystemExtensionRequest`), the user approves in System Settings.

Until then: use OBS Virtual Camera with the Camera Link source, which
works today on macOS.
