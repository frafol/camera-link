//! "Open at startup" setting: off / normal / minimized (to tray).
//!
//! The registration is per-user on every platform and needs no
//! administrator rights:
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
//!   value `Camera Link` = `"<exe>"` or `"<exe>" --minimized`.
//! - macOS: LaunchAgent plist
//!   `~/Library/LaunchAgents/it.frafol.camera-link.plist`.
//! - Linux: XDG autostart entry `~/.config/autostart/camera-link.desktop`
//!   (or `$XDG_CONFIG_HOME/autostart/camera-link.desktop`).
//!
//! Applying a mode writes (or removes) the registration and then reads
//! it back and compares, so a silent failure (policy, permissions)
//! surfaces as an error in Settings instead of a setting that lies.

use std::path::Path;
#[cfg(any(not(target_os = "windows"), test))]
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StartupMode {
    #[default]
    Off,
    Normal,
    Minimized,
}

impl StartupMode {
    pub fn from_config(value: Option<&str>) -> Self {
        match value {
            Some("normal") => Self::Normal,
            Some("minimized") => Self::Minimized,
            _ => Self::Off,
        }
    }

    pub fn as_config(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Normal => "normal",
            Self::Minimized => "minimized",
        }
    }

    /// Extra command-line argument the registration passes, if any.
    pub fn argument(self) -> Option<&'static str> {
        match self {
            Self::Minimized => Some("--minimized"),
            _ => None,
        }
    }
}

/// Windows Run-key command line for `mode`; `None` when off (the value
/// is removed instead). The executable path is always quoted: install
/// paths routinely contain spaces ("Program Files").
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn windows_run_command(exe: &Path, mode: StartupMode) -> Option<String> {
    match mode {
        StartupMode::Off => None,
        _ => {
            let mut command = format!("\"{}\"", exe.display());
            if let Some(argument) = mode.argument() {
                command.push(' ');
                command.push_str(argument);
            }
            Some(command)
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// macOS LaunchAgent plist contents for `mode`; `None` when off (the
/// file is removed instead).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_launch_agent_plist(exe: &Path, mode: StartupMode) -> Option<String> {
    if mode == StartupMode::Off {
        return None;
    }
    let mut arguments = format!(
        "        <string>{}</string>\n",
        xml_escape(&exe.display().to_string())
    );
    if let Some(argument) = mode.argument() {
        arguments.push_str(&format!("        <string>{argument}</string>\n"));
    }
    Some(format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
            "    <key>Label</key>\n",
            "    <string>it.frafol.camera-link</string>\n",
            "    <key>ProgramArguments</key>\n",
            "    <array>\n",
            "{}",
            "    </array>\n",
            "    <key>RunAtLoad</key>\n",
            "    <true/>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        arguments
    ))
}

/// Quotes one argument for a freedesktop `Exec=` line: double quotes
/// around it, with `"`, `` ` ``, `$` and `\` backslash-escaped inside,
/// as the Desktop Entry specification requires.
#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
fn desktop_exec_argument(argument: &str) -> String {
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    for ch in argument.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Linux XDG autostart desktop entry for `mode`; `None` when off (the
/// file is removed instead).
#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
pub fn linux_desktop_entry(exe: &Path, mode: StartupMode) -> Option<String> {
    if mode == StartupMode::Off {
        return None;
    }
    let mut exec = desktop_exec_argument(&exe.display().to_string());
    if let Some(argument) = mode.argument() {
        exec.push(' ');
        exec.push_str(argument);
    }
    Some(format!(
        concat!(
            "[Desktop Entry]\n",
            "Type=Application\n",
            "Name=Camera Link\n",
            "Comment=Phone camera live view for this computer\n",
            "Exec={}\n",
            "Terminal=false\n",
            "Categories=Utility;\n",
            "X-GNOME-Autostart-enabled=true\n",
        ),
        exec
    ))
}

/// Writes `contents` to `path` (or removes the file when `None`), then
/// reads it back and verifies it matches exactly what was requested.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn apply_file(path: &Path, contents: Option<String>) -> Result<(), String> {
    match &contents {
        Some(text) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(path, text).map_err(|e| e.to_string())?;
        }
        None => match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        },
    }
    // Read-back verification: never report success on faith.
    match (&contents, std::fs::read_to_string(path)) {
        (Some(expected), Ok(actual)) if actual == *expected => Ok(()),
        (Some(_), Ok(_)) => Err(format!(
            "startup file {} does not contain what was written",
            path.display()
        )),
        (Some(_), Err(e)) => Err(format!(
            "could not read back startup file {}: {e}",
            path.display()
        )),
        (None, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        (None, Ok(_)) => Err(format!(
            "startup file {} is still present after removal",
            path.display()
        )),
        (None, Err(e)) => Err(e.to_string()),
    }
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/LaunchAgents/it.frafol.camera-link.plist"))
        .ok_or_else(|| "HOME is not set".to_string())
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn autostart_desktop_path() -> Result<PathBuf, String> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_string())?;
    Ok(config_dir.join("autostart").join("camera-link.desktop"))
}

/// Registers (or removes) Camera Link in the per-user startup list for
/// `mode`, verifying by reading the registration back. The caller only
/// persists the setting when this returns `Ok`.
pub fn apply(mode: StartupMode) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not locate the Camera Link executable: {e}"))?;
    #[cfg(target_os = "windows")]
    {
        windows::apply(&exe, mode)
    }
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path()?;
        apply_file(&path, macos_launch_agent_plist(&exe, mode))
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let path = autostart_desktop_path()?;
        apply_file(&path, linux_desktop_entry(&exe, mode))
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{windows_run_command, StartupMode};
    use std::path::Path;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Camera Link";

    type Hkey = *mut std::ffi::c_void;
    // HKEY_CURRENT_USER is a predefined handle value, not a real pointer.
    const HKEY_CURRENT_USER: usize = 0x8000_0001;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            access: u32,
            security: *mut std::ffi::c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            key: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_len: u32,
        ) -> i32;
        fn RegQueryValueExW(
            key: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegDeleteValueW(key: Hkey, value_name: *const u16) -> i32;
        fn RegCloseKey(key: Hkey) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct RunKey(Hkey);

    impl Drop for RunKey {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegCreateKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open_run_key() -> Result<RunKey, String> {
        let sub_key = wide(RUN_KEY);
        let mut handle: Hkey = std::ptr::null_mut();
        // SAFETY: all pointers are valid for the call; the predefined
        // HKCU handle is passed as its documented constant value.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER as Hkey,
                sub_key.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                std::ptr::null_mut(),
                &mut handle,
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "could not open HKCU\\{RUN_KEY} (Windows error {status})"
            ));
        }
        Ok(RunKey(handle))
    }

    /// Current value of the Run entry, `None` when absent.
    fn read_value(key: &RunKey) -> Result<Option<String>, String> {
        let name = wide(VALUE_NAME);
        let mut value_type = 0u32;
        let mut byte_len = 0u32;
        // SAFETY: first call only asks for the size; pointers are valid.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "could not read the startup value (Windows error {status})"
            ));
        }
        let mut buffer = vec![0u16; (byte_len as usize).div_ceil(2)];
        // SAFETY: buffer holds byte_len bytes, as the first call reported.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                buffer.as_mut_ptr().cast::<u8>(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "could not read the startup value (Windows error {status})"
            ));
        }
        buffer.truncate((byte_len as usize) / 2);
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        Ok(Some(String::from_utf16_lossy(&buffer)))
    }

    pub fn apply(exe: &Path, mode: StartupMode) -> Result<(), String> {
        let key = open_run_key()?;
        let expected = windows_run_command(exe, mode);
        let name = wide(VALUE_NAME);
        let status = match &expected {
            Some(command) => {
                let data = wide(command);
                // SAFETY: data is a NUL-terminated UTF-16 string and
                // data_len counts its bytes, terminator included.
                unsafe {
                    RegSetValueExW(
                        key.0,
                        name.as_ptr(),
                        0,
                        REG_SZ,
                        data.as_ptr().cast::<u8>(),
                        (data.len() * 2) as u32,
                    )
                }
            }
            // SAFETY: name is a valid NUL-terminated UTF-16 string.
            None => unsafe { RegDeleteValueW(key.0, name.as_ptr()) },
        };
        if status != ERROR_SUCCESS && !(expected.is_none() && status == ERROR_FILE_NOT_FOUND) {
            return Err(format!(
                "could not update HKCU\\{RUN_KEY} value \"{VALUE_NAME}\" (Windows error {status})"
            ));
        }
        // Read-back verification: never report success on faith.
        let actual = read_value(&key)?;
        if actual != expected {
            return Err(format!(
                "startup value read back as {actual:?}, expected {expected:?}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Program Files\Camera Link\camera-link.exe")
    }

    #[test]
    fn mode_config_round_trip_defaults_off() {
        assert_eq!(StartupMode::from_config(None), StartupMode::Off);
        assert_eq!(StartupMode::from_config(Some("bogus")), StartupMode::Off);
        for mode in [
            StartupMode::Off,
            StartupMode::Normal,
            StartupMode::Minimized,
        ] {
            assert_eq!(StartupMode::from_config(Some(mode.as_config())), mode);
        }
    }

    #[test]
    fn windows_command_is_quoted_with_minimized_argument() {
        assert_eq!(windows_run_command(&exe(), StartupMode::Off), None);
        assert_eq!(
            windows_run_command(&exe(), StartupMode::Normal).as_deref(),
            Some(r#""C:\Program Files\Camera Link\camera-link.exe""#)
        );
        assert_eq!(
            windows_run_command(&exe(), StartupMode::Minimized).as_deref(),
            Some(r#""C:\Program Files\Camera Link\camera-link.exe" --minimized"#)
        );
    }

    #[test]
    fn macos_plist_has_label_program_and_run_at_load() {
        let exe = PathBuf::from("/Applications/Camera Link.app/Contents/MacOS/camera-link");
        assert_eq!(macos_launch_agent_plist(&exe, StartupMode::Off), None);
        let normal = macos_launch_agent_plist(&exe, StartupMode::Normal).unwrap();
        assert!(normal.contains("<string>it.frafol.camera-link</string>"));
        assert!(normal
            .contains("<string>/Applications/Camera Link.app/Contents/MacOS/camera-link</string>"));
        assert!(normal.contains("<key>RunAtLoad</key>"));
        assert!(!normal.contains("--minimized"));
        let minimized = macos_launch_agent_plist(&exe, StartupMode::Minimized).unwrap();
        assert!(minimized.contains("<string>--minimized</string>"));
        // Paths with XML metacharacters must stay well-formed.
        let odd = PathBuf::from("/Users/a&b/<camera-link>");
        let plist = macos_launch_agent_plist(&odd, StartupMode::Normal).unwrap();
        assert!(plist.contains("/Users/a&amp;b/&lt;camera-link&gt;"));
    }

    #[test]
    fn linux_desktop_entry_quotes_exec() {
        let exe = PathBuf::from("/home/user/My Apps/camera-link");
        assert_eq!(linux_desktop_entry(&exe, StartupMode::Off), None);
        let normal = linux_desktop_entry(&exe, StartupMode::Normal).unwrap();
        assert!(normal.contains("[Desktop Entry]"));
        assert!(normal.contains("Exec=\"/home/user/My Apps/camera-link\"\n"));
        assert!(!normal.contains("--minimized"));
        let minimized = linux_desktop_entry(&exe, StartupMode::Minimized).unwrap();
        assert!(minimized.contains("Exec=\"/home/user/My Apps/camera-link\" --minimized\n"));
        // Desktop Entry escaping for $, `, " and \ inside the quotes.
        let odd = PathBuf::from("/opt/$HOME/`x`/camera-link");
        let entry = linux_desktop_entry(&odd, StartupMode::Normal).unwrap();
        assert!(entry.contains(r#"Exec="/opt/\$HOME/\`x\`/camera-link""#));
    }

    #[test]
    fn apply_file_writes_verifies_and_removes() {
        let dir = std::env::temp_dir().join(format!("camera-link-startup-{}", std::process::id()));
        let path = dir.join("autostart").join("camera-link.desktop");
        // Removing a file that was never written is success (off).
        apply_file(&path, None).unwrap();
        apply_file(&path, Some("entry".into())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "entry");
        apply_file(&path, Some("entry v2".into())).unwrap();
        apply_file(&path, None).unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
