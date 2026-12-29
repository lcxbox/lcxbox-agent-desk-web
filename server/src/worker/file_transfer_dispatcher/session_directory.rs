//! Isolated per-conversation upload directory resolution and validation.
//!
//! Resolves `<root>/<session_key>/` for the interactive desktop user without
//! inheriting daemon environment variables. Defaults to
//! `<Downloads>/lcxbox-agent-sessions/<session_key>/` unless overridden by a
//! validated `agent_session_upload_dir` host setting.
use std::{
    io,
    path::{Component, Path, PathBuf},
};

pub(crate) const DEFAULT_SUBDIR: &str = "lcxbox-agent-sessions";
pub(crate) const MAX_CUSTOM_ROOT_BYTES: usize = 4096;

/// Reject UNC and Windows device-namespace prefixes such as `\\?\`, `\\.\`,
/// and `\\server\share`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn is_windows_unc_or_device(raw: &str) -> bool {
    raw.starts_with(r"\\") || raw.starts_with("//")
}

/// Validate a user-configured `agent_session_upload_dir` override.
///
/// Shared by `/api/settings/flags` validation and worker-side upload/resolution
/// paths so both enforce the exact same rules.
pub(crate) fn validate_custom_root(raw: &str) -> io::Result<PathBuf> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidInput, msg);
    if raw.is_empty() || raw.len() > MAX_CUSTOM_ROOT_BYTES {
        return Err(invalid("agent_session_upload_dir must be 1..=4096 bytes"));
    }
    if raw.chars().any(char::is_control) {
        return Err(invalid(
            "agent_session_upload_dir contains control characters",
        ));
    }
    #[cfg(windows)]
    if is_windows_unc_or_device(raw) {
        return Err(invalid(
            "agent_session_upload_dir must not be a UNC or device path",
        ));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(invalid("agent_session_upload_dir must be an absolute path"));
    }
    if path.parent().is_none() {
        return Err(invalid(
            "agent_session_upload_dir must not be a filesystem root",
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid("agent_session_upload_dir must not contain '..'"));
    }
    Ok(path)
}

/// Parse an optional configured root string. Returns an error instead of
/// falling back to the default directory when a manually edited config value
/// is invalid.
pub(crate) fn parse_root_override(raw: Option<&str>) -> io::Result<Option<PathBuf>> {
    match raw {
        None => Ok(None),
        Some(value) => validate_custom_root(value).map(Some),
    }
}

/// Validate a conversation session key using the exact same rules as
/// `desk_diagnose_core::conversation_key::is_valid_client_conversation_id`.
pub(crate) fn validate_session_key(key: &str) -> io::Result<()> {
    if desk_diagnose_core::conversation_key::is_valid_client_conversation_id(key) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid agent session key",
        ))
    }
}

/// Validate a single leaf file name carried by upload or resolve requests.
/// Rejects separators, parent/self references, control characters, and `:`
/// (blocking Windows drive-relative paths like `D:evil.txt` and NTFS ADS names).
pub(crate) fn validate_leaf_file_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid uploaded file name",
        ));
    }
    Ok(())
}

/// Purely compute the base upload root without creating any directories.
pub(crate) fn resolve_base_path(root_override: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(root) = root_override {
        let raw = root.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "agent_session_upload_dir must be valid UTF-8",
            )
        })?;
        return validate_custom_root(raw);
    }
    Ok(super::download_directory::path()?.join(DEFAULT_SUBDIR))
}

/// Purely compute `<root>/<session_key>` without creating any directories.
pub(crate) fn resolve_session_path(
    root_override: Option<&Path>,
    session_key: &str,
) -> io::Result<PathBuf> {
    validate_session_key(session_key)?;
    Ok(resolve_base_path(root_override)?.join(session_key))
}

fn ensure_dir_no_symlink(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(meta) => {
                if missing.is_empty() {
                    if meta.file_type().is_symlink() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "upload directory must not be a symbolic link",
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "upload directory path is not a directory",
                        ));
                    }
                } else if !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "upload directory ancestor is not a directory",
                    ));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(cursor.to_path_buf());
                cursor = cursor.parent().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "upload directory has no existing ancestor",
                    )
                })?;
            }
            Err(error) => return Err(error),
        }
    }
    for dir in missing.into_iter().rev() {
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let meta = std::fs::symlink_metadata(&dir)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "upload directory must not be a symbolic link",
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "upload directory path is not a directory",
            ));
        }
    }
    std::fs::canonicalize(path)
}

fn verify_existing_dir_no_symlink(path: &Path) -> io::Result<PathBuf> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upload directory must not be a symbolic link",
        ));
    }
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "upload directory path is not a directory",
        ));
    }
    std::fs::canonicalize(path)
}

/// Ensure `<root>` and `<root>/<session_key>` exist under the interactive
/// desktop user, rejecting symbolic links and parent escapes.
pub(crate) fn ensure(root_override: Option<&Path>, session_key: &str) -> io::Result<PathBuf> {
    validate_session_key(session_key)?;
    let root = resolve_base_path(root_override)?;
    let canonical_root = ensure_dir_no_symlink(&root)?;
    let child = root.join(session_key);
    let canonical_child = match std::fs::symlink_metadata(&child) {
        Ok(_) => verify_existing_dir_no_symlink(&child)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match std::fs::create_dir(&child) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }
            verify_existing_dir_no_symlink(&child)?
        }
        Err(error) => return Err(error),
    };
    if canonical_child.parent() != Some(canonical_root.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "session upload directory escaped root",
        ));
    }
    Ok(canonical_child)
}

/// Verify and canonicalize an existing `<root>/<session_key>` without creating
/// any directories.
pub(crate) fn open_existing(
    root_override: Option<&Path>,
    session_key: &str,
) -> io::Result<PathBuf> {
    validate_session_key(session_key)?;
    let root = resolve_base_path(root_override)?;
    let canonical_root = verify_existing_dir_no_symlink(&root)?;
    let child = root.join(session_key);
    let canonical_child = verify_existing_dir_no_symlink(&child)?;
    if canonical_child.parent() != Some(canonical_root.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "session upload directory escaped root",
        ));
    }
    Ok(canonical_child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_matches_client_conversation_id_rules() {
        let chat_key = format!("chat-{}", "a".repeat(64));
        assert_eq!(chat_key.len(), 69);
        assert!(validate_session_key(&chat_key).is_ok());
        assert!(validate_session_key("cv-1_AB").is_ok());
        assert!(validate_session_key(&"x".repeat(128)).is_ok());

        for bad in [
            "",
            ".",
            "..",
            "a/b",
            r"a\b",
            "dots.not.allowed",
            "has space",
            "ctrl\0char",
            &"x".repeat(129),
        ] {
            assert!(
                validate_session_key(bad).is_err(),
                "expected invalid session key: {bad:?}"
            );
            assert!(
                !desk_diagnose_core::conversation_key::is_valid_client_conversation_id(bad),
                "parity mismatch for {bad:?}"
            );
        }
    }

    #[test]
    fn leaf_file_name_rejects_traversal_and_separators() {
        assert!(validate_leaf_file_name("report.csv").is_ok());
        assert!(validate_leaf_file_name("archive (1).tar.gz").is_ok());
        for bad in ["", ".", "..", "a/b", r"a\b", "bad\0name", "line\nfeed"] {
            assert!(
                validate_leaf_file_name(bad).is_err(),
                "expected err for {bad:?}"
            );
        }
        assert!(validate_leaf_file_name(&"a".repeat(256)).is_err());
    }

    #[test]
    fn custom_root_validation_enforces_absolute_non_root_and_no_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let valid = tmp.path().join("agent-uploads");
        assert_eq!(
            validate_custom_root(valid.to_str().unwrap()).unwrap(),
            valid
        );

        let too_long = format!("/{}", "a".repeat(MAX_CUSTOM_ROOT_BYTES));
        assert!(validate_custom_root(&too_long).is_err());
        assert!(validate_custom_root("").is_err());
        assert!(validate_custom_root("relative/dir").is_err());
        assert!(validate_custom_root("/").is_err());
        assert!(validate_custom_root("/tmp/../escape").is_err());
        assert!(validate_custom_root("/tmp/bad\0dir").is_err());
        assert!(parse_root_override(None).unwrap().is_none());
        assert!(parse_root_override(Some("relative")).is_err());

        for unc in [
            r"\\?\C:\data",
            r"\\.\pipe\x",
            r"\\server\share\dir",
            "//server/share",
        ] {
            assert!(is_windows_unc_or_device(unc), "expected UNC/device: {unc}");
        }
        assert!(!is_windows_unc_or_device("/var/data"));
        assert!(!is_windows_unc_or_device(r"C:\data"));

        #[cfg(windows)]
        {
            assert!(validate_custom_root(r"C:\").is_err());
            assert!(validate_custom_root(r"\\?\C:\data").is_err());
            assert!(validate_custom_root(r"\\.\pipe\x").is_err());
            assert!(validate_custom_root(r"\\server\share\dir").is_err());
        }
    }

    #[test]
    fn ensure_creates_missing_dirs_and_open_existing_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("nested").join("uploads");
        let key = "chat-0123456789abcdef";

        assert!(open_existing(Some(&root), key).is_err());
        assert!(!root.exists());

        let ensured = ensure(Some(&root), key).unwrap();
        let expected_root = std::fs::canonicalize(&root).unwrap();
        assert_eq!(ensured.parent(), Some(expected_root.as_path()));
        assert_eq!(ensured.file_name().and_then(|n| n.to_str()), Some(key));

        let opened = open_existing(Some(&root), key).unwrap();
        assert_eq!(opened, ensured);

        let missing_key = "chat-missing";
        assert!(open_existing(Some(&root), missing_key).is_err());
        assert!(!root.join(missing_key).exists());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_and_open_existing_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("outside");
        std::fs::create_dir(&target).unwrap();

        let root_link = tmp.path().join("root-link");
        symlink(&target, &root_link).unwrap();
        assert_eq!(
            ensure(Some(&root_link), "session-1").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            open_existing(Some(&root_link), "session-1")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let real_root = tmp.path().join("real-root");
        std::fs::create_dir(&real_root).unwrap();
        symlink(&target, real_root.join("session-link")).unwrap();
        assert_eq!(
            ensure(Some(&real_root), "session-link").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            open_existing(Some(&real_root), "session-link")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
