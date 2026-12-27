//! USB (ADB) pairing with the phone companion server.
//!
//! The companion WebSocket handshake (`GET /companion`) carries:
//!  - `X-Camera-Link-Code: 123456` on first pairing (the 6-digit code
//!    shown on the phone in LIVE USB mode), or
//!    `X-Camera-Link-Token: <base64url token>` once this computer is
//!    trusted, never both;
//!  - `X-Camera-Link-Device: <stable uuid persisted locally>`;
//!  - `X-Camera-Link-Device-Name: <hostname>`.
//!
//! No `Origin` header is ever sent: the phone rejects browser-origin
//! handshakes with 403 so a web page cannot drive the companion server
//! through the ADB forward. Missing/wrong auth is HTTP 401 with a
//! `pairing_required` / `pairing_wrong_code` reason in the body, and
//! repeated wrong codes lock pairing with HTTP 429 `pairing_locked`.
//! On successful code auth the phone sends a pairing-token packet
//! (type 22) as its first binary packet; the token is stored locally
//! and used from then on, including silent auto-connect.
//!
//! Older phones ignore these headers entirely and connect with no
//! code, exactly as before. The pairing code and the token are never
//! logged.

/// User-facing message (also the English i18n key) when the phone
/// requires pairing or no longer trusts the stored token.
pub const PAIRING_REQUIRED_MESSAGE: &str = "Pairing required: enter the 6-digit code shown on the phone in LIVE USB (ADB) mode, then connect again.";
/// User-facing message (also the English i18n key) for a wrong code.
pub const PAIRING_WRONG_CODE_MESSAGE: &str = "Wrong pairing code: check the 6-digit code shown on the phone in LIVE USB (ADB) mode and try again.";
/// User-facing message (also the English i18n key) when pairing is
/// locked after too many wrong codes.
pub const PAIRING_LOCKED_MESSAGE: &str = "Pairing is temporarily locked after too many wrong codes. Wait a moment, then try again with the code shown on the phone.";
/// User-facing message (also the English i18n key) for a malformed
/// code typed in the desktop UI, rejected before any connection.
pub const PAIRING_INVALID_CODE_MESSAGE: &str =
    "Enter the 6-digit pairing code shown on the phone in LIVE USB (ADB) mode, or leave it empty if this computer is already paired.";

/// True for the pairing auth rejection messages above. The silent
/// auto-connect supervisor uses this to stop retrying (and surface
/// the notice when the window is opened) instead of hammering the
/// phone every 15 seconds with credentials it already rejected.
pub fn is_pairing_error(message: &str) -> bool {
    matches!(
        message,
        PAIRING_REQUIRED_MESSAGE | PAIRING_WRONG_CODE_MESSAGE | PAIRING_LOCKED_MESSAGE
    )
}

/// How this handshake authenticates. `None` is the compatibility
/// path: no code typed and no trusted token stored, so an older
/// phone connects as before and a newer phone answers 401
/// `pairing_required`, which the UI turns into "enter the code".
#[derive(Clone, PartialEq, Eq)]
pub enum PairingAuth {
    None,
    Code(String),
    Token(String),
}

// Manual Debug: the code and the token must never reach a log line
// through a stray `{:?}`.
impl std::fmt::Debug for PairingAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("PairingAuth::None"),
            Self::Code(_) => f.write_str("PairingAuth::Code(<redacted>)"),
            Self::Token(_) => f.write_str("PairingAuth::Token(<redacted>)"),
        }
    }
}

/// Everything the handshake needs to identify this computer.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingIdentity {
    /// Stable UUID persisted in the local config; regenerated after
    /// "forget pairing" so the next pairing is a new device.
    pub device_id: String,
    /// This computer's hostname, shown on the phone.
    pub device_name: String,
    pub auth: PairingAuth,
}

impl std::fmt::Debug for PairingIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingIdentity")
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("auth", &self.auth)
            .finish()
    }
}

impl PairingIdentity {
    /// Identity with this computer's hostname as the device name.
    pub fn new(device_id: String, auth: PairingAuth) -> Self {
        Self {
            device_id,
            device_name: device_name(),
            auth,
        }
    }

    pub fn is_trusted(&self) -> bool {
        matches!(self.auth, PairingAuth::Token(_))
    }
}

/// Picks the auth for one connect attempt. A code typed by the user
/// always wins (explicit re-pairing, e.g. after the phone revoked
/// this computer); otherwise the stored trusted token; otherwise
/// none (older phone, or first pairing still to do). A malformed
/// typed code is an error before any connection is attempted; a
/// malformed stored token is ignored rather than sent.
pub fn select_auth(
    typed_code: Option<&str>,
    stored_token: Option<&str>,
) -> Result<PairingAuth, String> {
    if let Some(code) = typed_code.map(str::trim).filter(|code| !code.is_empty()) {
        if !is_valid_code(code) {
            return Err(PAIRING_INVALID_CODE_MESSAGE.into());
        }
        return Ok(PairingAuth::Code(code.to_string()));
    }
    if let Some(token) = stored_token.filter(|token| is_valid_token(token)) {
        return Ok(PairingAuth::Token(token.to_string()));
    }
    Ok(PairingAuth::None)
}

pub fn is_valid_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
}

/// Tokens are base64url (padding optional). Anything else - in
/// particular whitespace or CR/LF - is never put in a header.
pub fn is_valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 512
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
        && token.trim_end_matches('=').len() >= 8
}

pub fn is_valid_device_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Builds the pairing handshake headers, each CRLF-terminated, ready
/// to splice into the HTTP request. `legacy_wifi_code` additionally
/// emits the pre-pairing Wi-Fi header (`X-Pairing-Code`) so the Wi-Fi
/// transport keeps working with phones that only know that header;
/// the new headers ride along so a phone that unified auth on the
/// companion server accepts the same handshake. No `Origin` header
/// is ever produced.
pub fn handshake_headers(identity: &PairingIdentity, legacy_wifi_code: Option<&str>) -> String {
    let mut headers = String::new();
    if let Some(code) = legacy_wifi_code.filter(|code| is_valid_code(code)) {
        headers.push_str(&format!("X-Pairing-Code: {code}\r\n"));
    }
    match &identity.auth {
        PairingAuth::Code(code) if is_valid_code(code) => {
            headers.push_str(&format!("X-Camera-Link-Code: {code}\r\n"));
        }
        PairingAuth::Token(token) if is_valid_token(token) => {
            headers.push_str(&format!("X-Camera-Link-Token: {token}\r\n"));
        }
        // Invalid credentials are dropped, never sent: the phone
        // then answers pairing_required instead of seeing garbage.
        _ => {}
    }
    if is_valid_device_id(&identity.device_id) {
        headers.push_str(&format!("X-Camera-Link-Device: {}\r\n", identity.device_id));
    }
    headers.push_str(&format!(
        "X-Camera-Link-Device-Name: {}\r\n",
        sanitize_device_name(&identity.device_name)
    ));
    headers
}

/// Header-safe device name: printable ASCII only (hostnames with
/// non-ASCII or control characters become dashes), capped, never
/// empty. This is what stops a crafted hostname from injecting
/// extra handshake headers.
pub fn sanitize_device_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != ':' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let cleaned = cleaned.trim_matches([' ', '-']).to_string();
    if cleaned.is_empty() {
        "Camera Link".into()
    } else {
        cleaned
    }
}

/// Maps a rejected handshake to a clear user-facing message, or
/// `None` when it is not a pairing rejection (the caller then falls
/// back to its generic handshake error). `body` is the HTTP response
/// body, plain text or JSON; only the known reason strings are
/// looked for, the body itself is never shown or logged.
pub fn handshake_rejection_message(status: u16, body: &str) -> Option<&'static str> {
    match status {
        429 => Some(PAIRING_LOCKED_MESSAGE),
        401 if body.contains("pairing_locked") => Some(PAIRING_LOCKED_MESSAGE),
        401 if body.contains("pairing_wrong_code") => Some(PAIRING_WRONG_CODE_MESSAGE),
        // pairing_required, an unknown reason, or no body at all:
        // either first pairing or a token the phone no longer
        // trusts. Both are fixed the same way: enter the code.
        401 => Some(PAIRING_REQUIRED_MESSAGE),
        _ => None,
    }
}

/// A fresh random UUID (version 4) for the persisted device id.
pub fn new_device_id() -> String {
    let mut bytes = random_bytes();
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn random_bytes() -> [u8; 16] {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut bytes = [0u8; 16];
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            if file.read_exact(&mut bytes).is_ok() {
                return bytes;
            }
        }
    }
    #[cfg(windows)]
    {
        // BCryptGenRandom with the system-preferred RNG: no handle
        // to open, available since Windows Vista.
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                algorithm: *mut std::ffi::c_void,
                buffer: *mut u8,
                len: u32,
                flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        let mut bytes = [0u8; 16];
        // SAFETY: buffer is valid for 16 bytes; a null algorithm
        // handle is required with the system-preferred-RNG flag.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            return bytes;
        }
    }
    // Fallback (device ids are identifiers, not secrets): time/pid
    // xorshift, same entropy approach as the WebSocket key.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) ^ 0xA076_1D64_78BD_642F;
    let mut bytes = [0u8; 16];
    for byte in &mut bytes {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        *byte = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
    }
    bytes
}

/// This computer's hostname for `X-Camera-Link-Device-Name`.
pub fn device_name() -> String {
    if let Some(name) = os_hostname() {
        let name = sanitize_device_name(&name);
        if name != "Camera Link" {
            return name;
        }
    }
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(name) = std::env::var(var) {
            let name = sanitize_device_name(&name);
            if name != "Camera Link" {
                return name;
            }
        }
    }
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let name = sanitize_device_name(&name);
        if name != "Camera Link" {
            return name;
        }
    }
    "Camera Link".into()
}

#[cfg(unix)]
fn os_hostname() -> Option<String> {
    extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> i32;
    }
    let mut buffer = [0u8; 256];
    // SAFETY: buffer is valid for 256 bytes; gethostname writes at
    // most that many and NUL-terminates when the name fits.
    let result = unsafe { gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    String::from_utf8(buffer[..end].to_vec()).ok()
}

#[cfg(windows)]
fn os_hostname() -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetComputerNameW(buffer: *mut u16, size: *mut u32) -> i32;
    }
    let mut buffer = [0u16; 256];
    let mut size = buffer.len() as u32;
    // SAFETY: buffer is valid for `size` u16s; on success `size` is
    // the name length without the NUL terminator.
    let result = unsafe { GetComputerNameW(buffer.as_mut_ptr(), &mut size) };
    if result == 0 {
        return None;
    }
    String::from_utf16(&buffer[..size as usize]).ok()
}

#[cfg(not(any(unix, windows)))]
fn os_hostname() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(auth: PairingAuth) -> PairingIdentity {
        PairingIdentity {
            device_id: "123e4567-e89b-42d3-a456-426614174000".into(),
            device_name: "Francesco-PC".into(),
            auth,
        }
    }

    #[test]
    fn code_handshake_headers_match_the_protocol() {
        let headers = handshake_headers(&identity(PairingAuth::Code("123456".into())), None);
        assert_eq!(
            headers,
            "X-Camera-Link-Code: 123456\r\n\
             X-Camera-Link-Device: 123e4567-e89b-42d3-a456-426614174000\r\n\
             X-Camera-Link-Device-Name: Francesco-PC\r\n"
        );
        assert!(!headers.to_ascii_lowercase().contains("origin"));
        assert!(!headers.contains("X-Camera-Link-Token"));
    }

    #[test]
    fn token_handshake_headers_match_the_protocol() {
        let token = "AbC-123_xYzAbC-123_xYz";
        let headers = handshake_headers(&identity(PairingAuth::Token(token.into())), None);
        assert!(headers.contains(&format!("X-Camera-Link-Token: {token}\r\n")));
        assert!(!headers.contains("X-Camera-Link-Code"));
        assert!(!headers.to_ascii_lowercase().contains("origin"));
    }

    #[test]
    fn no_auth_still_identifies_the_device_for_old_phones() {
        // Compatibility: an older phone ignores these headers and
        // connects with no code, exactly as before.
        let headers = handshake_headers(&identity(PairingAuth::None), None);
        assert!(!headers.contains("X-Camera-Link-Code"));
        assert!(!headers.contains("X-Camera-Link-Token"));
        assert!(headers.contains("X-Camera-Link-Device: "));
        assert!(headers.contains("X-Camera-Link-Device-Name: Francesco-PC\r\n"));
    }

    #[test]
    fn wifi_keeps_the_legacy_header_alongside_the_new_ones() {
        let headers = handshake_headers(
            &identity(PairingAuth::Code("654321".into())),
            Some("654321"),
        );
        assert!(headers.starts_with("X-Pairing-Code: 654321\r\n"));
        assert!(headers.contains("X-Camera-Link-Code: 654321\r\n"));
    }

    #[test]
    fn invalid_credentials_are_never_sent() {
        for auth in [
            PairingAuth::Code("12345".into()),
            PairingAuth::Code("123456\r\nOrigin: https://evil.example".into()),
            PairingAuth::Token("short".into()),
            PairingAuth::Token("has spaces and\r\ninjection".into()),
        ] {
            let headers = handshake_headers(&identity(auth), None);
            assert!(!headers.contains("X-Camera-Link-Code"), "{headers}");
            assert!(!headers.contains("X-Camera-Link-Token"), "{headers}");
            assert!(
                !headers.to_ascii_lowercase().contains("origin"),
                "{headers}"
            );
        }
        // A crafted hostname cannot inject headers either.
        let mut crafted = identity(PairingAuth::None);
        crafted.device_name = "pc\r\nOrigin: https://evil.example".into();
        let headers = handshake_headers(&crafted, None);
        assert_eq!(headers.matches("\r\n").count(), 2, "{headers}");
        assert!(!headers.contains("\r\nOrigin"), "{headers}");
    }

    #[test]
    fn auth_selection_prefers_typed_code_then_token_then_none() {
        let token = "AbC-123_xYzAbC-123_xYz";
        // Explicit code wins over the stored token (re-pairing).
        assert_eq!(
            select_auth(Some("123456"), Some(token)).unwrap(),
            PairingAuth::Code("123456".into())
        );
        // Empty/whitespace field: trusted token (auto-connect path).
        assert_eq!(
            select_auth(Some("  "), Some(token)).unwrap(),
            PairingAuth::Token(token.into())
        );
        assert_eq!(
            select_auth(None, Some(token)).unwrap(),
            PairingAuth::Token(token.into())
        );
        // Nothing stored, nothing typed: old-phone compatibility.
        assert_eq!(select_auth(None, None).unwrap(), PairingAuth::None);
        assert_eq!(select_auth(Some(""), None).unwrap(), PairingAuth::None);
        // Malformed typed code fails before connecting.
        assert!(select_auth(Some("12345"), Some(token)).is_err());
        assert!(select_auth(Some("abcdef"), None).is_err());
        // Malformed stored token is ignored, never sent.
        assert_eq!(
            select_auth(None, Some("not a token!!")).unwrap(),
            PairingAuth::None
        );
    }

    #[test]
    fn rejection_status_and_body_map_to_clear_messages() {
        assert_eq!(
            handshake_rejection_message(401, "pairing_required"),
            Some(PAIRING_REQUIRED_MESSAGE)
        );
        assert_eq!(
            handshake_rejection_message(401, "{\"reason\":\"pairing_wrong_code\"}"),
            Some(PAIRING_WRONG_CODE_MESSAGE)
        );
        assert_eq!(
            handshake_rejection_message(429, "pairing_locked"),
            Some(PAIRING_LOCKED_MESSAGE)
        );
        assert_eq!(
            handshake_rejection_message(429, ""),
            Some(PAIRING_LOCKED_MESSAGE)
        );
        // Unknown 401 body: still "enter the code", never raw body.
        assert_eq!(
            handshake_rejection_message(401, "whatever"),
            Some(PAIRING_REQUIRED_MESSAGE)
        );
        assert_eq!(
            handshake_rejection_message(401, ""),
            Some(PAIRING_REQUIRED_MESSAGE)
        );
        // Not a pairing rejection: caller uses its generic error.
        assert_eq!(handshake_rejection_message(403, "origin"), None);
        assert_eq!(handshake_rejection_message(500, "pairing_required"), None);
        for message in [
            PAIRING_REQUIRED_MESSAGE,
            PAIRING_WRONG_CODE_MESSAGE,
            PAIRING_LOCKED_MESSAGE,
        ] {
            assert!(is_pairing_error(message));
        }
        assert!(!is_pairing_error(
            "companion handshake rejected: HTTP/1.1 500"
        ));
    }

    #[test]
    fn device_ids_are_uuid_v4_and_unique() {
        let a = new_device_id();
        let b = new_device_id();
        assert!(is_valid_device_id(&a), "{a}");
        assert!(is_valid_device_id(&b), "{b}");
        assert_ne!(a, b);
        assert_eq!(a.as_bytes()[14], b'4', "version nibble: {a}");
        assert!(matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert!(!is_valid_device_id("not-a-uuid"));
        assert!(!is_valid_device_id(""));
    }

    #[test]
    fn debug_never_shows_code_or_token() {
        let code = format!("{:?}", identity(PairingAuth::Code("123456".into())));
        assert!(!code.contains("123456"), "{code}");
        let token = "AbC-123_xYzAbC-123_xYz";
        let shown = format!("{:?}", identity(PairingAuth::Token(token.into())));
        assert!(!shown.contains(token), "{shown}");
    }

    #[test]
    fn device_name_sanitizing() {
        assert_eq!(sanitize_device_name("  Francesco-PC  "), "Francesco-PC");
        assert_eq!(sanitize_device_name(""), "Camera Link");
        assert_eq!(sanitize_device_name("pc di Francesco"), "pc di Francesco");
        assert!(!sanitize_device_name(&"x".repeat(200)).contains('\n'));
        assert_eq!(sanitize_device_name(&"x".repeat(200)).len(), 64);
    }
}
