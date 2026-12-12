//! Unix create-new skill bundle materialization under an approved directory handle.
use super::*;
use desk_agent_protocol::computer_use::SkillBundleEntry;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

fn cstr_segment(segment: &str) -> Result<CString, AgentError> {
    CString::new(segment).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "skill bundle path contains an invalid NUL byte",
            false,
        )
    })
}

fn ensure_subdir_handle(
    parent: &File,
    segment: &str,
    expected_dev: u64,
) -> Result<File, AgentError> {
    let name = cstr_segment(segment)?;
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(io_error("create skill bundle subdirectory", err));
        }
    }
    let dir = open_relative_unix_with_flags(parent, &name, libc::O_DIRECTORY).map_err(|cause| {
        if cause.raw_os_error() == Some(libc::ELOOP) {
            error(
                AgentErrorKind::PermissionDenied,
                "symbolic links cannot be traversed during skill bundle materialization",
                false,
            )
        } else {
            io_error("open skill bundle subdirectory", cause)
        }
    })?;
    let meta = dir
        .metadata()
        .map_err(|cause| io_error("inspect skill bundle subdirectory", cause))?;
    if meta.dev() != expected_dev || !meta.is_dir() {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "skill bundle destination crossed filesystems or is not a directory",
            false,
        ));
    }
    Ok(dir)
}

pub(super) fn materialize_unix(
    directory: &ObjectRef,
    leaf_name: &str,
    entries: &[SkillBundleEntry],
    published: &mut bool,
) -> Result<ObjectRef, AgentError> {
    let stored = resolve(directory)?;
    let selected_handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&stored.path)
        .map_err(|cause| io_error("open selected materialization directory", cause))?;
    let selected_meta = selected_handle
        .metadata()
        .map_err(|cause| io_error("inspect selected materialization directory", cause))?;
    let selected_id = unix_file_identity(&selected_handle)
        .map_err(|cause| io_error("identify selected materialization directory", cause))?;
    if selected_id != stored.identity || !selected_meta.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected directory changed after reference issuance",
            false,
        ));
    }

    let container =
        ensure_subdir_handle(&selected_handle, ".skill-bundles", stored.identity.primary)?;
    let leaf_c = cstr_segment(leaf_name)?;
    let rc = unsafe { libc::mkdirat(container.as_raw_fd(), leaf_c.as_ptr(), 0o700) };
    if rc < 0 {
        return Err(io_error(
            "create unique skill bundle directory",
            std::io::Error::last_os_error(),
        ));
    }
    *published = true;

    let bundle_dir = open_relative_unix_with_flags(&container, &leaf_c, libc::O_DIRECTORY)
        .map_err(|cause| io_error("open created skill bundle directory", cause))?;
    let bundle_meta = bundle_dir
        .metadata()
        .map_err(|cause| io_error("inspect created skill bundle directory", cause))?;
    if bundle_meta.dev() != stored.identity.primary || !bundle_meta.is_dir() {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "created skill bundle directory crossed filesystems",
            false,
        ));
    }
    let bundle_identity = unix_file_identity(&bundle_dir)
        .map_err(|cause| io_error("identify created skill bundle directory", cause))?;

    for entry in entries {
        let segments: Vec<&str> = entry.path.split('/').collect();
        let (leaf_file, parent_segments) = segments.split_last().ok_or_else(|| {
            error(
                AgentErrorKind::InvalidInput,
                "invalid skill bundle entry path",
                false,
            )
        })?;
        let mut parent = bundle_dir
            .try_clone()
            .map_err(|cause| io_error("duplicate skill bundle directory handle", cause))?;
        for seg in parent_segments {
            parent = ensure_subdir_handle(&parent, seg, stored.identity.primary)?;
        }
        let leaf_file_c = cstr_segment(leaf_file)?;
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf_file_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if raw < 0 {
            return Err(io_error(
                "create skill bundle file",
                std::io::Error::last_os_error(),
            ));
        }
        let mut file = unsafe { File::from_raw_fd(raw) };
        file.write_all(&entry.bytes)
            .and_then(|()| file.sync_all())
            .map_err(|cause| io_error("write skill bundle file", cause))?;
    }

    bundle_dir
        .sync_all()
        .and_then(|()| container.sync_all())
        .and_then(|()| selected_handle.sync_all())
        .map_err(|cause| io_error("sync skill bundle directory", cause))?;

    let current_parent_id = unix_file_identity(&selected_handle)
        .map_err(|cause| io_error("re-verify selected directory identity", cause))?;
    if current_parent_id != stored.identity {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "selected directory changed during skill bundle materialization",
            false,
        ));
    }

    issue_opened_with_lifetime(
        &stored.path.join(".skill-bundles").join(leaf_name),
        OpenedFile {
            handle: bundle_dir,
            metadata: bundle_meta,
            identity: bundle_identity,
        },
        DURABLE_ARTIFACT_REF_TTL_SECS,
        true,
    )
}
