//! Handle-relative subtree traversal for Unix hosts (`openat` + `O_NOFOLLOW` + same-filesystem check).
use super::*;
use std::ffi::{CStr, CString};
use std::os::fd::IntoRawFd;
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone)]
pub(super) struct SubtreeEntry {
    pub(super) name: String,
    pub(super) is_directory: bool,
    pub(super) is_file: bool,
    pub(super) byte_len: u64,
    pub(super) modified_at: Option<jiff::Timestamp>,
    pub(super) single_link: bool,
}

fn map_open_error(cause: std::io::Error, expecting_dir: bool) -> AgentError {
    match cause.raw_os_error() {
        Some(libc::ELOOP) => error(
            AgentErrorKind::PermissionDenied,
            "symbolic links cannot be traversed or read inside directory scope",
            false,
        ),
        Some(libc::ENOTDIR) if expecting_dir => error(
            AgentErrorKind::InvalidInput,
            "relative_path intermediate segment is not a directory",
            false,
        ),
        Some(libc::EISDIR) if !expecting_dir => error(
            AgentErrorKind::InvalidInput,
            "selected relative_path is a directory, not a regular file",
            false,
        ),
        _ => io_error("open subtree entry", cause),
    }
}

pub(super) fn open_subdirectory_handle(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<File, AgentError> {
    let mut current = root_handle
        .try_clone()
        .map_err(|cause| io_error("duplicate selected directory handle", cause))?;
    for segment in segments {
        let c_name = CString::new(*segment).map_err(|_| {
            error(
                AgentErrorKind::InvalidInput,
                "relative_path contains invalid NUL byte",
                false,
            )
        })?;
        let next = open_relative_unix_with_flags(&current, &c_name, libc::O_DIRECTORY)
            .map_err(|cause| map_open_error(cause, true))?;
        let metadata = next
            .metadata()
            .map_err(|cause| io_error("read subtree directory metadata", cause))?;
        if metadata.dev() != stored.identity.primary {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "cross-filesystem directory traversal is not permitted",
                false,
            ));
        }
        if !metadata.is_dir() {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "relative_path component is not a directory",
                false,
            ));
        }
        current = next;
    }
    Ok(current)
}

pub(super) enum SubtreeTarget {
    Directory(File),
    File(OpenedFile),
}

pub(super) fn open_subtree_target(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<SubtreeTarget, AgentError> {
    let (leaf, parent_segments) = segments.split_last().ok_or_else(|| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path must identify a file or directory inside the root",
            false,
        )
    })?;
    let parent = if parent_segments.is_empty() {
        root_handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?
    } else {
        open_subdirectory_handle(stored, root_handle, parent_segments)?
    };
    let c_leaf = CString::new(*leaf).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path contains invalid NUL byte",
            false,
        )
    })?;
    let handle =
        open_relative_unix(&parent, &c_leaf).map_err(|cause| map_open_error(cause, false))?;
    let metadata = handle
        .metadata()
        .map_err(|cause| io_error("read subtree target metadata", cause))?;
    if metadata.dev() != stored.identity.primary {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "cross-filesystem subtree target is not permitted",
            false,
        ));
    }
    if metadata.is_dir() {
        return Ok(SubtreeTarget::Directory(handle));
    }
    if !metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected relative_path is not a regular file or directory",
            false,
        ));
    }
    if metadata.nlink() != 1 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "hardlinked files cannot be read across directory scope",
            false,
        ));
    }
    let identity = identity_from_metadata(&metadata);
    Ok(SubtreeTarget::File(OpenedFile {
        handle,
        identity,
        metadata,
    }))
}

pub(super) fn open_subtree_file(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<OpenedFile, AgentError> {
    let (leaf, parent_segments) = segments.split_last().ok_or_else(|| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path must identify a file inside the directory",
            false,
        )
    })?;
    let parent = if parent_segments.is_empty() {
        root_handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?
    } else {
        open_subdirectory_handle(stored, root_handle, parent_segments)?
    };
    let c_leaf = CString::new(*leaf).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path contains invalid NUL byte",
            false,
        )
    })?;
    let handle =
        open_relative_unix(&parent, &c_leaf).map_err(|cause| map_open_error(cause, false))?;
    let metadata = handle
        .metadata()
        .map_err(|cause| io_error("read subtree file metadata", cause))?;
    if metadata.dev() != stored.identity.primary {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "cross-filesystem file read is not permitted",
            false,
        ));
    }
    if !metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected relative_path is not a regular file",
            false,
        ));
    }
    if metadata.nlink() != 1 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "hardlinked files cannot be read across directory scope",
            false,
        ));
    }
    let identity = identity_from_metadata(&metadata);
    Ok(OpenedFile {
        handle,
        identity,
        metadata,
    })
}

pub(super) fn list_subdirectory_entries(
    stored: &StoredFile,
    dir_handle: &File,
) -> Result<Vec<SubtreeEntry>, AgentError> {
    struct DirectoryStream(*mut libc::DIR);

    impl Drop for DirectoryStream {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    let duplicate = dir_handle
        .try_clone()
        .map_err(|cause| io_error("duplicate subtree directory handle", cause))?;
    let raw_fd = duplicate.into_raw_fd();
    let stream = unsafe { libc::fdopendir(raw_fd) };
    if stream.is_null() {
        let cause = std::io::Error::last_os_error();
        unsafe {
            libc::close(raw_fd);
        }
        return Err(io_error("enumerate subtree directory handle", cause));
    }
    let stream = DirectoryStream(stream);
    let mut entries = Vec::new();
    loop {
        clear_unix_errno();
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let cause = std::io::Error::last_os_error();
            if cause.raw_os_error().is_some_and(|code| code != 0) {
                return Err(io_error("enumerate subtree directory handle", cause));
            }
            break;
        }
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if c_name.to_bytes() == b"." || c_name.to_bytes() == b".." {
            continue;
        }
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        if is_artifact_stage(name)
            || name.is_empty()
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
            || name.ends_with(['.', ' '])
        {
            continue;
        }
        let stat = match stat_relative_unix(dir_handle, c_name) {
            Ok(stat) => stat,
            Err(cause)
                if matches!(
                    cause.raw_os_error(),
                    Some(
                        libc::ENOENT
                            | libc::ELOOP
                            | libc::ENXIO
                            | libc::EOPNOTSUPP
                            | libc::EACCES
                            | libc::EPERM
                    )
                ) =>
            {
                continue;
            }
            Err(cause) => return Err(io_error("inspect subtree child", cause)),
        };
        #[allow(
            clippy::unnecessary_cast,
            reason = "dev_t and st_nlink widths differ across Unix targets"
        )]
        let same_dev = (stat.st_dev as u64) == stored.identity.primary;
        if !same_dev {
            continue;
        }
        let file_type = stat.st_mode & libc::S_IFMT;
        let is_file = file_type == libc::S_IFREG;
        let is_directory = file_type == libc::S_IFDIR;
        if !is_file && !is_directory {
            continue;
        }
        let (byte_len, modified_at) = stat_entry_metadata(&stat);
        #[allow(
            clippy::unnecessary_cast,
            reason = "nlink_t width differs across Unix targets"
        )]
        let single_link = (stat.st_nlink as u64) == 1;
        entries.push(SubtreeEntry {
            name: name.to_owned(),
            is_directory,
            is_file,
            byte_len,
            modified_at,
            single_link,
        });
    }
    Ok(entries)
}

pub(super) fn open_child_directory_for_walk(
    stored: &StoredFile,
    parent_handle: &File,
    segment: &str,
) -> Result<Option<File>, AgentError> {
    let Ok(c_name) = CString::new(segment) else {
        return Ok(None);
    };
    let child = match open_relative_unix_with_flags(parent_handle, &c_name, libc::O_DIRECTORY) {
        Ok(file) => file,
        Err(cause)
            if matches!(
                cause.raw_os_error(),
                Some(
                    libc::ENOENT
                        | libc::ELOOP
                        | libc::ENOTDIR
                        | libc::EACCES
                        | libc::EPERM
                        | libc::ENXIO
                        | libc::EOPNOTSUPP
                )
            ) =>
        {
            return Ok(None);
        }
        Err(cause) => return Err(io_error("open subtree directory for traversal", cause)),
    };
    let metadata = child
        .metadata()
        .map_err(|cause| io_error("read subtree child directory metadata", cause))?;
    if metadata.dev() != stored.identity.primary || !metadata.is_dir() {
        return Ok(None);
    }
    Ok(Some(child))
}

pub(super) fn open_child_file_for_search(
    stored: &StoredFile,
    parent_handle: &File,
    segment: &str,
) -> Result<Option<OpenedFile>, AgentError> {
    let Ok(c_name) = CString::new(segment) else {
        return Ok(None);
    };
    let handle = match open_relative_unix(parent_handle, &c_name) {
        Ok(file) => file,
        Err(cause)
            if matches!(
                cause.raw_os_error(),
                Some(
                    libc::ENOENT
                        | libc::ELOOP
                        | libc::EISDIR
                        | libc::EACCES
                        | libc::EPERM
                        | libc::ENXIO
                        | libc::EOPNOTSUPP
                )
            ) =>
        {
            return Ok(None);
        }
        Err(cause) => return Err(io_error("open subtree file for search", cause)),
    };
    let metadata = handle
        .metadata()
        .map_err(|cause| io_error("read subtree file metadata", cause))?;
    if metadata.dev() != stored.identity.primary || !metadata.is_file() || metadata.nlink() != 1 {
        return Ok(None);
    }
    let identity = identity_from_metadata(&metadata);
    Ok(Some(OpenedFile {
        handle,
        identity,
        metadata,
    }))
}
