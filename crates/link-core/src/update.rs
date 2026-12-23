//! Update check and verified download against GitHub Releases.
//!
//! The release workflow publishes one installer per platform plus
//! `SHA256SUMS.txt`. The checker only considers the latest stable release,
//! picks the installer for this platform, and the downloader refuses to hand
//! back a file whose SHA-256 does not match the published sums. The sums and
//! the installer travel over the same TLS channel, so this protects against
//! corrupted or swapped downloads, not against a compromised release itself.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub tag: String,
    pub url: String,
    pub notes: String,
    /// Installer asset for this platform, when the release ships one.
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub checksums_url: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    body: Option<String>,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Installer suffixes the release workflow publishes, best first.
fn platform_asset_suffixes() -> &'static [&'static str] {
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        &["camera-link-windows-arm64-setup.exe"]
    }
    #[cfg(all(target_os = "windows", not(target_arch = "aarch64")))]
    {
        &["camera-link-windows-x64-setup.exe"]
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        &["camera-link-macos-arm64.dmg"]
    }
    #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
    {
        &["camera-link-macos-x64.dmg"]
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        &[
            "camera-link-linux-x64.AppImage",
            "camera-link-linux-x64.deb",
        ]
    }
}

fn pick_asset<'a>(assets: &'a [Asset], suffixes: &[&str]) -> Option<&'a Asset> {
    suffixes
        .iter()
        .find_map(|suffix| assets.iter().find(|asset| asset.name == *suffix))
}

/// Returns the newest stable release when it is newer than `current_version`.
pub fn check_for_update(current_version: &str) -> Result<Option<UpdateInfo>, String> {
    let release: Release =
        ureq::get("https://api.github.com/repos/frafol/camera-link/releases/latest")
            .set("Accept", "application/vnd.github+json")
            .set("User-Agent", "Camera-Link-UpdateChecker")
            .timeout(std::time::Duration::from_secs(20))
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    if compare_versions(&release.tag_name, current_version) != std::cmp::Ordering::Greater {
        return Ok(None);
    }
    let installer = pick_asset(&release.assets, platform_asset_suffixes());
    let checksums = release
        .assets
        .iter()
        .find(|asset| asset.name == "SHA256SUMS.txt");
    Ok(Some(UpdateInfo {
        tag: release.tag_name,
        url: release.html_url,
        notes: release.body.unwrap_or_default().chars().take(700).collect(),
        asset_name: installer.map(|a| a.name.clone()),
        asset_url: installer.map(|a| a.browser_download_url.clone()),
        checksums_url: checksums.map(|a| a.browser_download_url.clone()),
    }))
}

/// Downloads the installer for `update` into the system temp directory and
/// verifies its SHA-256 against the release's `SHA256SUMS.txt`. Returns the
/// verified file path; a mismatch deletes the download and errors out.
pub fn download_and_verify(update: &UpdateInfo) -> Result<PathBuf, String> {
    let asset_name = update
        .asset_name
        .as_deref()
        .ok_or("this release has no installer for your platform")?;
    let asset_url = update.asset_url.as_deref().ok_or("missing installer URL")?;
    let checksums_url = update
        .checksums_url
        .as_deref()
        .ok_or("this release publishes no SHA256SUMS.txt; refusing unverified download")?;

    let sums = ureq::get(checksums_url)
        .set("User-Agent", "Camera-Link-UpdateChecker")
        .timeout(std::time::Duration::from_secs(60))
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    let expected = expected_checksum(&sums, asset_name)
        .ok_or_else(|| format!("SHA256SUMS.txt has no entry for {asset_name}"))?;

    let response = ureq::get(asset_url)
        .set("User-Agent", "Camera-Link-UpdateChecker")
        .timeout(std::time::Duration::from_secs(60))
        .call()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(1024 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 1024 * 1024 * 1024 {
        return Err("installer exceeds the 1 GiB download limit".into());
    }

    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "SHA-256 mismatch for {asset_name}: expected {expected}, got {actual}. \
             The download was discarded."
        ));
    }

    // Write to a sibling temporary file and rename only after the complete
    // verified contents are on disk; never leave a partial installer that
    // could be mistaken for a successful download after interruption.
    let path = std::env::temp_dir().join(asset_name);
    let temporary = path.with_extension(format!(
        "{}.download",
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("bin")
    ));
    std::fs::write(&temporary, &bytes).map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    if path.exists() {
        std::fs::remove_file(&path)
            .map_err(|error| format!("could not replace previous installer: {error}"))?;
    }
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("could not finalize verified installer: {error}"));
    }
    Ok(path)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Parses `sha256sum` output lines: `<hex>  <name>` (a leading `*` marks
/// binary mode and paths may be present).
pub fn expected_checksum(sums: &str, asset_name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hex = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        let base = name.rsplit('/').next().unwrap_or(name);
        (base == asset_name && hex.len() == 64).then(|| hex.to_ascii_lowercase())
    })
}

fn parse_version(value: &str) -> Vec<u32> {
    value
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let (a, b) = (parse_version(left), parse_version(right));
    for i in 0..a.len().max(b.len()) {
        let order = a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0));
        if order != std::cmp::Ordering::Equal {
            return order;
        }
    }
    std::cmp::Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn version_ordering() {
        assert_eq!(compare_versions("v0.2.0", "0.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("v1.0.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("v0.1.0", "0.2.0"), Ordering::Less);
    }

    #[test]
    fn checksum_parsing() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  camera-link-windows-x64-setup.exe\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *installers/camera-link-linux-x64.AppImage\n";
        assert_eq!(
            expected_checksum(sums, "camera-link-windows-x64-setup.exe").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            expected_checksum(sums, "camera-link-linux-x64.AppImage").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(expected_checksum(sums, "missing.dmg"), None);
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
