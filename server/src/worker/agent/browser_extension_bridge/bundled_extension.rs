//! Bundled Chrome extension locator and concurrency-safe per-user directory sync.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub const EXTENSION_DIR_NAME: &str = "browser-extension";
const LOCK_FILE_NAME: &str = ".browser-extension.lock";
pub(crate) const SYNC_DIR_ENV: &str = "LCXBOX_BROWSER_EXTENSION_SYNC_DIR";

fn sync_dir_override() -> Option<PathBuf> {
    std::env::var_os(SYNC_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn is_valid_extension_dir(dir: &Path) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return false;
    }
    let manifest_path = dir.join("manifest.json");
    let Ok(manifest_meta) = fs::symlink_metadata(manifest_path) else {
        return false;
    };
    !manifest_meta.file_type().is_symlink() && manifest_meta.is_file()
}

/// Locate the bundled `browser-extension/` directory relative to `executable`.
/// Supports flat portable layouts (`<exe_dir>/browser-extension`) and macOS app
/// bundles (`<App>.app/Contents/MacOS/<exe>` -> `../Resources/browser-extension`).
pub fn locate_bundled_extension_dir_from_exe(executable: &Path) -> Option<PathBuf> {
    let exe_dir = executable.parent()?;
    let sibling = exe_dir.join(EXTENSION_DIR_NAME);
    if is_valid_extension_dir(&sibling) {
        return Some(sibling);
    }
    let is_macos_bundle_bin = exe_dir.file_name().and_then(|name| name.to_str()) == Some("MacOS")
        && exe_dir
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("Contents");
    if is_macos_bundle_bin {
        let resources = exe_dir.parent()?.join("Resources").join(EXTENSION_DIR_NAME);
        if is_valid_extension_dir(&resources) {
            return Some(resources);
        }
    }
    None
}

pub fn locate_bundled_extension_dir() -> Option<PathBuf> {
    let executable = super::native_manifest::current_executable_path().ok()?;
    locate_bundled_extension_dir_from_exe(&executable)
}

#[cfg(target_os = "windows")]
fn platform_target_dir() -> io::Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) }
        .map_err(|error| io::Error::other(format!("SHGetKnownFolderPath failed: {error}")))?;
    let converted = unsafe { raw.to_string() }
        .map_err(|error| io::Error::other(format!("invalid LocalAppData path: {error}")));
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(PathBuf::from(converted?)
        .join("LCXBOX")
        .join("AgentDesk")
        .join(EXTENSION_DIR_NAME))
}

#[cfg(target_os = "macos")]
fn platform_target_dir() -> io::Result<PathBuf> {
    let home = crate::user_home::current().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not resolve current user home directory",
        )
    })?;
    Ok(PathBuf::from(home)
        .join("Library/Application Support/LCXBOX/AgentDesk")
        .join(EXTENSION_DIR_NAME))
}

#[cfg(target_os = "linux")]
fn platform_target_dir() -> io::Result<PathBuf> {
    let home = crate::user_home::current().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not resolve current user home directory",
        )
    })?;
    Ok(PathBuf::from(home)
        .join(".local/share/lcxbox-agent-desk")
        .join(EXTENSION_DIR_NAME))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn platform_target_dir() -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "bundled browser extension directory is not supported on this platform",
    ))
}

pub fn resolve_target_dir() -> io::Result<PathBuf> {
    if let Some(dir) = sync_dir_override() {
        return Ok(dir);
    }
    if cfg!(test) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to access real browser extension directory under #[cfg(test)] without LCXBOX_BROWSER_EXTENSION_SYNC_DIR",
        ));
    }
    platform_target_dir()
}

fn ensure_not_symlink_if_exists(path: &Path, expect_dir: Option<bool>) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to follow symlink at {}", path.display()),
                ));
            }
            if let Some(want_dir) = expect_dir
                && meta.is_dir() != want_dir
            {
                let kind = if want_dir {
                    "directory"
                } else {
                    "regular file"
                };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("expected {kind} at {}", path.display()),
                ));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn create_dir_checked(dir: &Path) -> io::Result<()> {
    if ensure_not_symlink_if_exists(dir, Some(true))? {
        return Ok(());
    }
    match fs::create_dir(dir) {
        Ok(()) => set_mode(dir, 0o755),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure_not_symlink_if_exists(dir, Some(true))?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn create_dir_all_checked(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor {
        if ensure_not_symlink_if_exists(path, Some(true))? {
            break;
        }
        missing.push(path);
        cursor = path.parent();
    }
    for path in missing.into_iter().rev() {
        create_dir_checked(path)?;
    }
    Ok(())
}

fn collect_source_tree(
    root: &Path,
    rel_dir: &Path,
    dirs: &mut BTreeSet<PathBuf>,
    files: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    let current = if rel_dir.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let meta = fs::symlink_metadata(&current)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "extension source contains non-directory or symlink at {}",
                current.display()
            ),
        ));
    }
    for entry in fs::read_dir(&current)? {
        let entry = entry?;
        let path = entry.path();
        let entry_meta = fs::symlink_metadata(&path)?;
        if entry_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("extension source contains symlink at {}", path.display()),
            ));
        }
        let rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(entry.file_name())
        } else {
            rel_dir.join(entry.file_name())
        };
        if entry_meta.is_dir() {
            dirs.insert(rel.clone());
            collect_source_tree(root, &rel, dirs, files)?;
        } else if entry_meta.is_file() {
            files.insert(rel);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "extension source contains special file at {}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn file_matches_bytes(path: &Path, expected: &[u8]) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to overwrite non-regular file at {}",
                path.display()
            ),
        ));
    }
    if meta.len() != expected.len() as u64 {
        return Ok(false);
    }
    Ok(fs::read(path)? == expected)
}

fn write_file_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "extension target file has no parent directory",
        )
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write as _;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    set_mode(temp.path(), 0o644)?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn prune_stale_entries(
    target_root: &Path,
    rel_dir: &Path,
    expected_dirs: &BTreeSet<PathBuf>,
    expected_files: &BTreeSet<PathBuf>,
) {
    let current = if rel_dir.as_os_str().is_empty() {
        target_root.to_path_buf()
    } else {
        target_root.join(rel_dir)
    };
    let entries = match fs::read_dir(&current) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "Could not scan {} while pruning stale extension files: {error}",
                current.display()
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::warn!("Could not read extension directory entry: {error}");
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                log::warn!(
                    "Could not inspect stale extension entry {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        let rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(entry.file_name())
        } else {
            rel_dir.join(entry.file_name())
        };
        if meta.file_type().is_symlink() {
            if !expected_files.contains(&rel)
                && !expected_dirs.contains(&rel)
                && let Err(error) = fs::remove_file(&path)
            {
                log::warn!("Could not remove stale symlink {}: {error}", path.display());
            }
            continue;
        }
        if meta.is_dir() {
            prune_stale_entries(target_root, &rel, expected_dirs, expected_files);
            if !expected_dirs.contains(&rel)
                && let Err(error) = fs::remove_dir(&path)
            {
                log::warn!(
                    "Could not remove stale extension directory {}: {error}",
                    path.display()
                );
            }
        } else if !expected_files.contains(&rel)
            && let Err(error) = fs::remove_file(&path)
        {
            log::warn!(
                "Could not remove stale extension file {}: {error}",
                path.display()
            );
        }
    }
}

/// Incrementally synchronize `source_dir` into `target_dir` without removing or
/// renaming the top-level `target_dir`, so browsers holding directory handles on
/// Windows do not lose the loaded unpacked extension.
pub fn sync_extension_dir(source_dir: &Path, target_dir: &Path) -> io::Result<()> {
    if !is_valid_extension_dir(source_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "bundled extension directory is missing or invalid: {}",
                source_dir.display()
            ),
        ));
    }

    let mut dirs = BTreeSet::new();
    let mut files = BTreeSet::new();
    collect_source_tree(source_dir, Path::new(""), &mut dirs, &mut files)?;

    let parent = target_dir.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "extension target directory has no parent",
        )
    })?;
    create_dir_all_checked(parent)?;

    let lock_path = parent.join(LOCK_FILE_NAME);
    ensure_not_symlink_if_exists(&lock_path, Some(false))?;
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    lock_file.lock()?;

    create_dir_checked(target_dir)?;

    for rel_dir in &dirs {
        create_dir_checked(&target_dir.join(rel_dir))?;
    }

    for rel_file in &files {
        let src_path = source_dir.join(rel_file);
        let dst_path = target_dir.join(rel_file);
        let bytes = fs::read(&src_path)?;
        let needs_write = match ensure_not_symlink_if_exists(&dst_path, Some(false))? {
            true => !file_matches_bytes(&dst_path, &bytes)?,
            false => true,
        };
        if needs_write {
            write_file_atomically(&dst_path, &bytes)?;
        }
    }

    prune_stale_entries(target_dir, Path::new(""), &dirs, &files);
    Ok(())
}

/// Sync the bundled extension into the current user's stable directory if a
/// bundled extension directory exists alongside the executable (or inside
/// `Contents/Resources/` on macOS).
pub fn sync_for_current_user() -> io::Result<Option<PathBuf>> {
    let Some(source_dir) = locate_bundled_extension_dir() else {
        return Ok(None);
    };
    let target_dir = resolve_target_dir()?;
    sync_extension_dir(&source_dir, &target_dir)?;
    Ok(Some(target_dir))
}

/// Resolve the user-local extension directory. When `print_only` is false, sync
/// from the bundled extension if available, or succeed if a valid extension is
/// already present in the target directory.
pub fn resolve_or_sync_extension_path(print_only: bool) -> io::Result<PathBuf> {
    let target_dir = resolve_target_dir()?;
    if print_only {
        return Ok(target_dir);
    }
    if let Some(source_dir) = locate_bundled_extension_dir() {
        sync_extension_dir(&source_dir, &target_dir)?;
        return Ok(target_dir);
    }
    if is_valid_extension_dir(&target_dir) {
        return Ok(target_dir);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "no bundled browser extension found and no extension is synced at {}",
            target_dir.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn write_sample_extension(root: &Path, version: &str) {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("icons")).unwrap();
        fs::write(
            root.join("manifest.json"),
            format!("{{\"manifest_version\":3,\"version\":\"{version}\"}}"),
        )
        .unwrap();
        fs::write(root.join("src/service-worker.js"), b"console.log('sw');").unwrap();
        fs::write(root.join("icons/icon-16.png"), b"png16").unwrap();
    }

    #[test]
    fn locates_portable_and_macos_bundle_layouts_and_rejects_symlink_root() {
        let temp = tempfile::tempdir().unwrap();

        let portable_exe = temp.path().join("portable/lcxbox-agent-desk-server");
        fs::create_dir_all(portable_exe.parent().unwrap()).unwrap();
        let portable_ext = temp.path().join("portable/browser-extension");
        write_sample_extension(&portable_ext, "0.1.0");
        assert_eq!(
            locate_bundled_extension_dir_from_exe(&portable_exe),
            Some(portable_ext)
        );

        let mac_exe = temp
            .path()
            .join("LCXBOX.app/Contents/MacOS/lcxbox-agent-desk-server");
        fs::create_dir_all(mac_exe.parent().unwrap()).unwrap();
        let mac_ext = temp
            .path()
            .join("LCXBOX.app/Contents/Resources/browser-extension");
        write_sample_extension(&mac_ext, "0.1.0");
        assert_eq!(
            locate_bundled_extension_dir_from_exe(&mac_exe),
            Some(mac_ext)
        );

        #[cfg(unix)]
        {
            let real_dir = temp.path().join("real-ext");
            write_sample_extension(&real_dir, "0.1.0");
            let linked_exe = temp.path().join("linked/lcxbox-agent-desk-server");
            fs::create_dir_all(linked_exe.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&real_dir, temp.path().join("linked/browser-extension"))
                .unwrap();
            assert_eq!(locate_bundled_extension_dir_from_exe(&linked_exe), None);
        }
    }

    #[test]
    fn sync_is_idempotent_updates_in_place_and_prunes_stale_entries() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src-ext");
        let target = temp.path().join("user-data/browser-extension");
        write_sample_extension(&source, "0.1.0");
        fs::write(source.join("src/obsolete.js"), b"old").unwrap();
        fs::create_dir_all(source.join("old-dir")).unwrap();
        fs::write(source.join("old-dir/file.txt"), b"bye").unwrap();

        sync_extension_dir(&source, &target).unwrap();
        assert!(target.join("manifest.json").is_file());
        assert!(target.join("src/obsolete.js").is_file());
        assert!(target.join("old-dir/file.txt").is_file());

        #[cfg(unix)]
        let top_inode = {
            use std::os::unix::fs::MetadataExt as _;
            fs::metadata(&target).unwrap().ino()
        };
        #[cfg(unix)]
        let unchanged_inode = {
            use std::os::unix::fs::MetadataExt as _;
            fs::metadata(target.join("icons/icon-16.png"))
                .unwrap()
                .ino()
        };

        // Re-sync unchanged content: files should be skipped rather than rewritten.
        sync_extension_dir(&source, &target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(
                fs::metadata(target.join("icons/icon-16.png"))
                    .unwrap()
                    .ino(),
                unchanged_inode
            );
        }

        // Update manifest and remove obsolete files/dirs.
        fs::write(
            source.join("manifest.json"),
            b"{\"manifest_version\":3,\"version\":\"0.2.0\"}",
        )
        .unwrap();
        fs::remove_file(source.join("src/obsolete.js")).unwrap();
        fs::remove_dir_all(source.join("old-dir")).unwrap();

        sync_extension_dir(&source, &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("manifest.json")).unwrap(),
            "{\"manifest_version\":3,\"version\":\"0.2.0\"}"
        );
        assert!(!target.join("src/obsolete.js").exists());
        assert!(!target.join("old-dir").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(fs::metadata(&target).unwrap().ino(), top_inode);
            assert_eq!(
                fs::metadata(target.join("icons/icon-16.png"))
                    .unwrap()
                    .ino(),
                unchanged_inode
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_rejects_symlinks_in_source_and_target() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src-ext");
        let target = temp.path().join("user-data/browser-extension");
        write_sample_extension(&source, "0.1.0");
        let secret = temp.path().join("secret.txt");
        fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, source.join("src/leak.txt")).unwrap();
        assert!(sync_extension_dir(&source, &target).is_err());

        fs::remove_file(source.join("src/leak.txt")).unwrap();
        fs::create_dir_all(target.join("src")).unwrap();
        std::os::unix::fs::symlink(&secret, target.join("src/service-worker.js")).unwrap();
        assert!(sync_extension_dir(&source, &target).is_err());
    }

    #[test]
    fn concurrent_sync_calls_serialize_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(temp.path().join("src-ext"));
        let target = Arc::new(temp.path().join("user-data/browser-extension"));
        write_sample_extension(&source, "0.3.0");

        let handles: Vec<_> = (0..6)
            .map(|_| {
                let source = Arc::clone(&source);
                let target = Arc::clone(&target);
                thread::spawn(move || sync_extension_dir(&source, &target))
            })
            .collect();

        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        assert!(target.join("manifest.json").is_file());
        assert!(target.join("src/service-worker.js").is_file());
    }

    #[test]
    fn cfg_test_refuses_real_target_dir_without_env_override() {
        if sync_dir_override().is_none() {
            assert!(resolve_target_dir().is_err());
        }
    }
}
