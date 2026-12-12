//! Chrome Native Messaging host manifest generation and per-user registration.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const HOST_NAME: &str = "com.lcxbox.agent_desk";
pub const HOST_DESCRIPTION: &str = "LCXBOX Agent Desk Native Messaging Host";
pub const DEFAULT_EXTENSION_ID: &str = "dimambpmpiecbpihjeoglgbbnikbelll";
pub(crate) const MANIFEST_DIR_ENV: &str = "LCXBOX_BROWSER_MANIFEST_DIR";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMessagingManifest {
    pub name: String,
    pub description: String,
    pub path: String,
    #[serde(rename = "type")]
    pub host_type: String,
    pub allowed_origins: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeManifestStatus {
    pub target: String,
    pub installed: bool,
    pub matches_executable: bool,
    pub configured_path: Option<String>,
}

pub fn valid_extension_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| matches!(byte, b'a'..=b'p'))
}

pub fn build_manifest(
    executable: &Path,
    extension_id: &str,
) -> std::io::Result<NativeMessagingManifest> {
    if !executable.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "native messaging host executable path must be absolute",
        ));
    }
    if !valid_extension_id(extension_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid chrome extension id",
        ));
    }
    let path = executable
        .to_str()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "native messaging host path is not valid UTF-8",
            )
        })?
        .to_owned();
    Ok(NativeMessagingManifest {
        name: HOST_NAME.to_owned(),
        description: HOST_DESCRIPTION.to_owned(),
        path,
        host_type: "stdio".to_owned(),
        allowed_origins: vec![format!("chrome-extension://{extension_id}/")],
    })
}

pub(crate) fn write_manifest_file(
    path: &Path,
    manifest: &NativeMessagingManifest,
) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "manifest path has no parent directory",
        )
    })?;
    std::fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec_pretty(manifest).map_err(std::io::Error::other)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write as _;
    temp.write_all(&bytes)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn read_manifest_status(
    manifest_path: &Path,
    target_label: String,
    expected_executable: &Path,
) -> NativeManifestStatus {
    let Ok(bytes) = std::fs::read(manifest_path) else {
        return NativeManifestStatus {
            target: target_label,
            installed: false,
            matches_executable: false,
            configured_path: None,
        };
    };
    let parsed: Result<NativeMessagingManifest, _> = serde_json::from_slice(&bytes);
    match parsed {
        Ok(manifest) => {
            let matches_executable = Path::new(&manifest.path) == expected_executable
                && manifest.name == HOST_NAME
                && manifest.host_type == "stdio";
            NativeManifestStatus {
                target: target_label,
                installed: true,
                matches_executable,
                configured_path: Some(manifest.path),
            }
        }
        Err(_) => NativeManifestStatus {
            target: target_label,
            installed: true,
            matches_executable: false,
            configured_path: None,
        },
    }
}

pub fn current_executable_path() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    exe.canonicalize().or(Ok(exe))
}

fn manifest_dir_override() -> Option<PathBuf> {
    std::env::var_os(MANIFEST_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn register_in_dir(
    dir: &Path,
    executable: &Path,
    extension_id: &str,
) -> std::io::Result<PathBuf> {
    let manifest = build_manifest(executable, extension_id)?;
    let manifest_path = dir.join(format!("{HOST_NAME}.json"));
    write_manifest_file(&manifest_path, &manifest)?;
    Ok(manifest_path)
}

pub fn status_in_dir(dir: &Path, expected_executable: &Path) -> NativeManifestStatus {
    let manifest_path = dir.join(format!("{HOST_NAME}.json"));
    read_manifest_status(
        &manifest_path,
        manifest_path.display().to_string(),
        expected_executable,
    )
}

pub fn uninstall_in_dir(dir: &Path) -> std::io::Result<bool> {
    let manifest_path = dir.join(format!("{HOST_NAME}.json"));
    match std::fs::remove_file(manifest_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn register_current_executable() -> std::io::Result<Vec<PathBuf>> {
    let executable = current_executable_path()?;
    if let Some(dir) = manifest_dir_override() {
        return Ok(vec![register_in_dir(
            &dir,
            &executable,
            DEFAULT_EXTENSION_ID,
        )?]);
    }
    if cfg!(test) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write real native messaging manifest under #[cfg(test)] without LCXBOX_BROWSER_MANIFEST_DIR",
        ));
    }
    let manifest = build_manifest(&executable, DEFAULT_EXTENSION_ID)?;
    register_platform(&manifest)
}

pub fn status() -> std::io::Result<Vec<NativeManifestStatus>> {
    let executable = current_executable_path()?;
    if let Some(dir) = manifest_dir_override() {
        return Ok(vec![status_in_dir(&dir, &executable)]);
    }
    if cfg!(test) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to inspect real native messaging manifest under #[cfg(test)] without LCXBOX_BROWSER_MANIFEST_DIR",
        ));
    }
    status_platform(&executable)
}

pub fn uninstall() -> std::io::Result<usize> {
    if let Some(dir) = manifest_dir_override() {
        return Ok(usize::from(uninstall_in_dir(&dir)?));
    }
    if cfg!(test) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to remove real native messaging manifest under #[cfg(test)] without LCXBOX_BROWSER_MANIFEST_DIR",
        ));
    }
    uninstall_platform()
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::{register_platform, status_platform, uninstall_platform};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::{register_platform, status_platform, uninstall_platform};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use self::windows::{register_platform, status_platform, uninstall_platform};

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn register_platform(_manifest: &NativeMessagingManifest) -> std::io::Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn status_platform(_expected_executable: &Path) -> std::io::Result<Vec<NativeManifestStatus>> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn uninstall_platform() -> std::io::Result<usize> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    fn derive_chrome_extension_id(spki_der: &[u8]) -> String {
        let digest = Sha256::digest(spki_der);
        let mut id = String::with_capacity(32);
        for byte in &digest[..16] {
            id.push((b'a' + (byte >> 4)) as char);
            id.push((b'a' + (byte & 0x0f)) as char);
        }
        id
    }

    #[test]
    fn default_extension_id_matches_manifest_public_key_spki_digest() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../browser-extension/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path).unwrap()).unwrap();
        let key_b64 = manifest["key"]
            .as_str()
            .expect("browser extension manifest.json must pin a public key");
        let der = base64::engine::general_purpose::STANDARD
            .decode(key_b64)
            .expect("manifest.json key must be valid base64");
        assert_eq!(derive_chrome_extension_id(&der), DEFAULT_EXTENSION_ID);
    }

    #[test]
    fn register_status_and_uninstall_round_trip_in_isolated_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("NativeMessagingHosts");
        let exe = temp.path().join("lcxbox-agent-desk-server");

        let written = register_in_dir(&dir, &exe, DEFAULT_EXTENSION_ID).unwrap();
        assert_eq!(written, dir.join(format!("{HOST_NAME}.json")));

        let status = status_in_dir(&dir, &exe);
        assert!(status.installed);
        assert!(status.matches_executable);
        assert_eq!(status.configured_path.as_deref(), exe.to_str());

        let parsed: NativeMessagingManifest =
            serde_json::from_slice(&std::fs::read(&written).unwrap()).unwrap();
        assert_eq!(parsed.name, HOST_NAME);
        assert_eq!(parsed.host_type, "stdio");
        assert_eq!(
            parsed.allowed_origins,
            vec![format!("chrome-extension://{DEFAULT_EXTENSION_ID}/")]
        );

        assert!(uninstall_in_dir(&dir).unwrap());
        assert!(!uninstall_in_dir(&dir).unwrap());
        assert!(!status_in_dir(&dir, &exe).installed);
    }

    #[test]
    fn cfg_test_refuses_real_registration_without_env_override() {
        if manifest_dir_override().is_none() {
            assert!(register_current_executable().is_err());
            assert!(status().is_err());
            assert!(uninstall().is_err());
        }
    }
}
