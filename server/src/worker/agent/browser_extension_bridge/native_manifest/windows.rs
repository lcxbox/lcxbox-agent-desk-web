use super::{
    HOST_NAME, NativeManifestStatus, NativeMessagingManifest, read_manifest_status,
    write_manifest_file,
};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegCreateKeyExW, RegDeleteKeyW, RegOpenCurrentUser, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows_core::PCWSTR;

const REGISTRY_SUBKEYS: &[&str] = &[
    "Software\\Google\\Chrome\\NativeMessagingHosts\\com.lcxbox.agent_desk",
    "Software\\Chromium\\NativeMessagingHosts\\com.lcxbox.agent_desk",
    "Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\com.lcxbox.agent_desk",
    "Software\\Microsoft\\Edge\\NativeMessagingHosts\\com.lcxbox.agent_desk",
];

fn to_wide_null(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(Some(0)).collect()
}

fn manifest_file_path() -> std::io::Result<PathBuf> {
    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) }
        .map_err(|error| std::io::Error::other(format!("SHGetKnownFolderPath failed: {error}")))?;
    let converted = unsafe { raw.to_string() }
        .map_err(|error| std::io::Error::other(format!("invalid LocalAppData path: {error}")));
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    let base = PathBuf::from(converted?);
    Ok(base
        .join("LCXBOX")
        .join("AgentDesk")
        .join(format!("{HOST_NAME}.json")))
}

fn open_current_user_root(
    sam: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> std::io::Result<HKEY> {
    let mut root = HKEY::default();
    let status = unsafe { RegOpenCurrentUser(sam.0, &mut root) };
    if status != WIN32_ERROR(0) {
        return Err(std::io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok(root)
}

fn write_registry_default_string(root: HKEY, subkey: &str, value: &str) -> std::io::Result<()> {
    let subkey_wide = to_wide_null(subkey);
    let mut handle = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_wide.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut handle,
            None,
        )
    };
    if status != WIN32_ERROR(0) {
        return Err(std::io::Error::from_raw_os_error(status.0 as i32));
    }
    let value_wide = to_wide_null(value);
    let bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            value_wide.as_ptr().cast::<u8>(),
            value_wide.len() * std::mem::size_of::<u16>(),
        )
    };
    let set_status =
        unsafe { RegSetValueExW(handle, PCWSTR::null(), Some(0), REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(handle);
    }
    if set_status != WIN32_ERROR(0) {
        return Err(std::io::Error::from_raw_os_error(set_status.0 as i32));
    }
    Ok(())
}

fn read_registry_default_string(root: HKEY, subkey: &str) -> std::io::Result<Option<String>> {
    let subkey_wide = to_wide_null(subkey);
    let mut handle = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut handle,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != WIN32_ERROR(0) {
        return Err(std::io::Error::from_raw_os_error(status.0 as i32));
    }
    let result = (|| {
        let mut reg_type = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        let query_len = unsafe {
            RegQueryValueExW(
                handle,
                PCWSTR::null(),
                None,
                Some(&mut reg_type),
                None,
                Some(&mut len),
            )
        };
        if query_len == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if query_len != WIN32_ERROR(0) {
            return Err(std::io::Error::from_raw_os_error(query_len.0 as i32));
        }
        if reg_type != REG_SZ || len == 0 || len > 8192 {
            return Ok(None);
        }
        let mut buf = vec![0u8; len as usize];
        let query_data = unsafe {
            RegQueryValueExW(
                handle,
                PCWSTR::null(),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if query_data != WIN32_ERROR(0) {
            return Err(std::io::Error::from_raw_os_error(query_data.0 as i32));
        }
        let wide: Vec<u16> = buf[..len as usize]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&ch| ch != 0)
            .collect();
        Ok(Some(String::from_utf16_lossy(&wide)))
    })();
    unsafe {
        let _ = RegCloseKey(handle);
    }
    result
}

pub(super) fn register_platform(
    manifest: &NativeMessagingManifest,
) -> std::io::Result<Vec<PathBuf>> {
    let manifest_path = manifest_file_path()?;
    write_manifest_file(&manifest_path, manifest)?;
    let manifest_str = manifest_path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "native manifest path is not valid UTF-8",
        )
    })?;
    let root = open_current_user_root(KEY_READ | KEY_WRITE)?;
    let write_res = REGISTRY_SUBKEYS
        .iter()
        .try_for_each(|subkey| write_registry_default_string(root, subkey, manifest_str));
    unsafe {
        let _ = RegCloseKey(root);
    }
    write_res?;
    Ok(vec![manifest_path])
}

pub(super) fn status_platform(
    expected_executable: &Path,
) -> std::io::Result<Vec<NativeManifestStatus>> {
    let expected_manifest_path = manifest_file_path()?;
    let root = open_current_user_root(KEY_READ)?;
    let mut results = Vec::with_capacity(REGISTRY_SUBKEYS.len());
    for subkey in REGISTRY_SUBKEYS {
        let target = format!("HKCU\\{subkey}");
        match read_registry_default_string(root, subkey) {
            Ok(Some(registered_path)) => {
                let path = PathBuf::from(&registered_path);
                let mut status = read_manifest_status(&path, target, expected_executable);
                if path != expected_manifest_path {
                    status.matches_executable = false;
                }
                results.push(status);
            }
            Ok(None) => results.push(NativeManifestStatus {
                target,
                installed: false,
                matches_executable: false,
                configured_path: None,
            }),
            Err(error) => {
                unsafe {
                    let _ = RegCloseKey(root);
                }
                return Err(error);
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(root);
    }
    Ok(results)
}

pub(super) fn uninstall_platform() -> std::io::Result<usize> {
    let mut removed = 0;
    let root = open_current_user_root(KEY_READ | KEY_WRITE)?;
    for subkey in REGISTRY_SUBKEYS {
        let subkey_wide = to_wide_null(subkey);
        let status = unsafe { RegDeleteKeyW(root, PCWSTR(subkey_wide.as_ptr())) };
        if status == WIN32_ERROR(0) {
            removed += 1;
        } else if status != ERROR_FILE_NOT_FOUND {
            unsafe {
                let _ = RegCloseKey(root);
            }
            return Err(std::io::Error::from_raw_os_error(status.0 as i32));
        }
    }
    unsafe {
        let _ = RegCloseKey(root);
    }
    if let Ok(manifest_path) = manifest_file_path() {
        match std::fs::remove_file(manifest_path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

#[test]
fn registry_default_string_round_trips_a_unicode_manifest_path() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    let subkey = format!(r"Software\LcxboxManifestTest-{}", uuid::Uuid::new_v4());
    let path = r"C:\测试\Native Messaging\host.json";
    write_registry_default_string(HKEY_CURRENT_USER, &subkey, path).unwrap();
    let result = read_registry_default_string(HKEY_CURRENT_USER, &subkey);
    let wide = to_wide_null(&subkey);
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr())) }
        .ok()
        .unwrap();
    assert_eq!(result.unwrap().as_deref(), Some(path));
}
