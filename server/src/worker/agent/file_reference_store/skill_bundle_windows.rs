//! Windows create-new skill bundle materialization under an anchored directory handle.
use super::*;
use desk_agent_protocol::computer_use::SkillBundleEntry;
use desk_file_recovery::windows::FileKind;

fn ensure_dir_no_reparse(path: &Path) -> Result<(), AgentError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "reparse point or non-directory encountered in skill bundle destination",
                    false,
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => match std::fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(path)
                    .map_err(|cause| io_error("inspect skill bundle subdirectory", cause))?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "reparse point encountered in skill bundle destination",
                        false,
                    ));
                }
                Ok(())
            }
            Err(create_err) => Err(io_error("create skill bundle subdirectory", create_err)),
        },
        Err(err) => Err(io_error("inspect skill bundle subdirectory", err)),
    }
}

pub(super) fn materialize_windows(
    directory: &ObjectRef,
    leaf_name: &str,
    entries: &[SkillBundleEntry],
    published: &mut bool,
) -> Result<ObjectRef, AgentError> {
    let stored = resolve(directory)?;
    let (selected, _ancestors, _) =
        windows_path_anchor::open_anchored(&stored.path, FileKind::Directory)?;
    if selected.identity != stored.identity || !selected.metadata.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected directory changed after reference issuance",
            false,
        ));
    }

    let container_path = stored.path.join(".skill-bundles");
    ensure_dir_no_reparse(&container_path)?;
    let (_container, _, _) =
        windows_path_anchor::open_anchored(&container_path, FileKind::Directory)?;

    let bundle_path = container_path.join(leaf_name);
    std::fs::create_dir(&bundle_path)
        .map_err(|cause| io_error("create unique skill bundle directory", cause))?;
    *published = true;

    let (bundle_opened, _, _) =
        windows_path_anchor::open_anchored(&bundle_path, FileKind::Directory)?;

    for entry in entries {
        let segments: Vec<&str> = entry.path.split('/').collect();
        let (leaf_file, parent_segments) = segments.split_last().ok_or_else(|| {
            error(
                AgentErrorKind::InvalidInput,
                "invalid skill bundle entry path",
                false,
            )
        })?;
        let mut dir_path = bundle_path.clone();
        for seg in parent_segments {
            dir_path.push(seg);
            ensure_dir_no_reparse(&dir_path)?;
        }
        let file_path = dir_path.join(leaf_file);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
            .map_err(|cause| io_error("create skill bundle file", cause))?;
        file.write_all(&entry.bytes)
            .and_then(|()| file.sync_all())
            .map_err(|cause| io_error("write skill bundle file", cause))?;
    }

    let (selected_after, _, _) =
        windows_path_anchor::open_anchored(&stored.path, FileKind::Directory)?;
    if selected_after.identity != stored.identity {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "selected directory changed during skill bundle materialization",
            false,
        ));
    }

    issue_opened_with_lifetime(
        &bundle_path,
        bundle_opened,
        DURABLE_ARTIFACT_REF_TTL_SECS,
        true,
    )
}
