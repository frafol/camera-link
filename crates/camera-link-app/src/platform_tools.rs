//! Android platform-tools download into the user's data directory (the
//! temporary directory can be wiped at any time).

use crate::i18n;
use std::io::Read;
use std::path::{Path, PathBuf};

fn data_dir() -> PathBuf {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let dir = if cfg!(target_os = "windows") {
        var("LOCALAPPDATA").map(|d| d.join("CameraLink"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|d| d.join("Library/Application Support/CameraLink"))
    } else {
        var("XDG_DATA_HOME")
            .or_else(|| var("HOME").map(|d| d.join(".local/share")))
            .map(|d| d.join("camera-link"))
    };
    dir.unwrap_or_else(|| std::env::temp_dir().join("camera-link"))
}

fn works(adb: &Path) -> bool {
    let mut command = std::process::Command::new(adb);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .arg("version")
        .output()
        .is_ok_and(|output| output.status.success())
}

pub fn download(i18n: &i18n::I18n) -> Result<std::path::PathBuf, String> {
    let (url, exe) = if cfg!(target_os = "windows") {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-windows.zip",
            "adb.exe",
        )
    } else if cfg!(target_os = "macos") {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-darwin.zip",
            "adb",
        )
    } else {
        (
            "https://dl.google.com/android/repository/platform-tools-latest-linux.zip",
            "adb",
        )
    };
    let dir = data_dir().join("platform-tools-download");
    let adb = dir.join("platform-tools").join(exe);
    if works(&adb) {
        return Ok(adb);
    }
    let mut bytes = Vec::new();
    ureq::get(url)
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .map_err(|e| {
            i18n.t("Platform-tools download failed: {}")
                .replacen("{}", &e.to_string(), 1)
        })?
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    // Extract aside and rename only once adb is known to run, so an
    // interrupted download is never mistaken for an installation.
    let staging = dir.with_extension("partial");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| {
        i18n.t("Platform-tools archive invalid: {}")
            .replacen("{}", &e.to_string(), 1)
    })?;
    archive.extract(&staging).map_err(|e| {
        i18n.t("Platform-tools extract failed: {}")
            .replacen("{}", &e.to_string(), 1)
    })?;
    let staged = staging.join("platform-tools").join(exe);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }
    if !works(&staged) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(i18n.t("ADB not found after platform-tools download").into());
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&staging, &dir).map_err(|e| e.to_string())?;
    Ok(adb)
}
