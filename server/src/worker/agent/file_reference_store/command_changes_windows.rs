//! Command restore writes on Windows. The root and every directory on the
//! way to a file are held open without delete sharing, so no component can be
//! renamed or replaced during a write; reparse points are rejected component
//! by component. Content is staged beside the target and moved into place by
//! handle without replacing anything; a replaced file is first moved aside by
//! its own verified handle and then deleted.
use super::super::text_recovery_context::directory_identity;
use super::Applied;
use super::*;
use desk_file_recovery::windows::{
    FileKind, MUTATION_DIRECTORY_ACCESS, MoveOutcome, file_identity, move_no_replace,
};
use desk_file_recovery::{
    SnapshotAttributes,
    windows::{PrivateDirectory, SourceSnapshot, inherit_from_sibling, remove_empty_stage},
};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, FileDispositionInfo, SetFileInformationByHandle,
};

pub(super) struct Root {
    path: PathBuf,
    /// Keeps the root and its ancestors in place while the restore runs.
    _pinned: (OpenedFile, Vec<File>),
}

pub(super) fn open_directory(path: &Path) -> Result<OpenedFile, AgentError> {
    open_verified_with_access(
        path,
        (FILE_GENERIC_READ | FILE_TRAVERSE).0,
        (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0,
    )
}

pub(super) fn open_root(directory: &super::CommandDirectory) -> Result<Root, AgentError> {
    let (pinned, ancestors, _) =
        windows_path_anchor::open_anchored(&directory.path, FileKind::Directory)?;
    if directory_identity(&pinned.identity) != directory.identity {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "the directory was replaced after it was selected",
            false,
        ));
    }
    Ok(Root {
        path: directory.path.clone(),
        _pinned: (pinned, ancestors),
    })
}

fn invalid() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid restore path")
}

/// The native path of the parent of `path` and its leaf name.
fn locate<'a>(root: &Root, path: &'a str) -> std::io::Result<(PathBuf, Option<&'a str>, &'a str)> {
    let (directory, leaf) = match path.rsplit_once('/') {
        Some((directory, leaf)) => (Some(directory), leaf),
        None => (None, path),
    };
    let mut parent = root.path.clone();
    for part in directory
        .into_iter()
        .flat_map(|directory| directory.split('/'))
    {
        parent.push(checked(part)?);
    }
    Ok((parent, directory, checked(leaf)?))
}

fn checked(part: &str) -> std::io::Result<&str> {
    if part.is_empty()
        || part.len() > 255
        || matches!(part, "." | "..")
        || part.ends_with(['.', ' '])
        || part
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
    {
        return Err(invalid());
    }
    Ok(part)
}

fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(ref cause) if cause.kind() == std::io::ErrorKind::NotFound)
}

/// The single-link regular file at `path` opened for reading and deletion with
/// only read sharing, so it cannot change while it is held; `None` when nothing is there.
fn open_current(path: &Path) -> std::io::Result<Option<OpenedFile>> {
    let file = match OpenOptions::new()
        .access_mode((FILE_GENERIC_READ | DELETE).0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(path)
    {
        Ok(file) => file,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(cause),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    windows_opened(file)
        .map(Some)
        .map_err(|cause| std::io::Error::other(cause.message))
}

fn capture(
    parent: &File,
    path: &Path,
    leaf: &str,
) -> std::io::Result<Option<(SourceSnapshot, ObservedFile)>> {
    let Some(current) = open_current(&path.join(leaf))? else {
        return Ok(None);
    };
    let native = file_identity(&current.handle, FileKind::File)?;
    let identity = current.identity;
    drop(current.handle);
    let source = SourceSnapshot::capture(parent, leaf, native, None)?;
    let mut metadata = serde_json::to_value(SnapshotAttributes::capture(parent, source.handle())?)?;
    metadata["native"] = serde_json::from_slice(&source.metadata()?)?;
    let observed = ObservedFile {
        bytes: source.content().to_vec(),
        identity,
        metadata: Some(serde_json::to_vec(&metadata)?),
    };
    Ok(Some((source, observed)))
}

pub(super) fn read(root: &Root, path: &str) -> std::io::Result<Option<ObservedFile>> {
    let (parent, _, leaf) = locate(root, path)?;
    if absent(&parent) {
        return Ok(None);
    }
    let (anchor, _ancestors, _) = windows_path_anchor::open_anchored(&parent, FileKind::Directory)
        .map_err(|e| std::io::Error::other(e.message))?;
    Ok(capture(&anchor.handle, &parent, leaf)?.map(|(_, file)| file))
}

/// Mark an open file for deletion; it disappears when its last handle closes.
fn delete_on_close(file: &File) -> std::io::Result<()> {
    let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&delete as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|cause| std::io::Error::other(cause.to_string()))
}

fn moved(result: Result<(), desk_file_recovery::windows::MoveError>) -> Result<(), Applied> {
    result.map_err(|cause| match cause.outcome {
        MoveOutcome::NotStarted if cause.is_already_exists() => Applied::Conflict,
        MoveOutcome::NotStarted => Applied::NotStarted,
        MoveOutcome::OutcomeUnknown => Applied::Unknown,
    })
}

/// Restore one file: replace (`expected` and `content`), remove (`expected`
/// only) or recreate (`content` only). The expected state is checked again
/// right before the change.
pub(super) fn apply(
    root: &Root,
    path: &str,
    expected: Option<&str>,
    observed: Option<&ObservedFile>,
    content: Option<&[u8]>,
    metadata: Option<&[u8]>,
    publication: super::Publication<'_>,
) -> Applied {
    let stage_name = publication.stage;
    let Ok((parent_path, _, leaf)) = locate(root, path) else {
        return Applied::Conflict;
    };
    if absent(&parent_path) {
        return Applied::Conflict;
    }
    let Ok((_anchor, _ancestors, parent_id)) =
        windows_path_anchor::open_anchored(&parent_path, FileKind::Directory)
    else {
        return Applied::NotStarted;
    };
    let Ok(parent) = open_verified_with_access(
        &parent_path,
        MUTATION_DIRECTORY_ACCESS.0,
        (FILE_SHARE_READ | FILE_SHARE_WRITE).0,
    ) else {
        return Applied::NotStarted;
    };
    if file_identity(&parent.handle, FileKind::Directory).ok() != Some(parent_id) {
        return Applied::Conflict;
    }
    let Ok(current) = capture(&parent.handle, &parent_path, leaf) else {
        return Applied::Conflict;
    };
    let source = match (current, observed) {
        (Some((source, file)), Some(previous))
            if file.identity == previous.identity
                && file.metadata == previous.metadata
                && Some(source.content_sha256().as_str()) == expected =>
        {
            Some(source)
        }
        (None, None)
            if expected.is_none()
                && metadata
                    .and_then(|bytes| serde_json::from_slice::<SnapshotAttributes>(bytes).ok())
                    .is_some_and(|a| a.same_parent(&parent.handle)) =>
        {
            None
        }
        _ => return Applied::Conflict,
    };
    let Some(content) = content else {
        let Some(source) = source else {
            return Applied::Conflict;
        };
        if source.revalidate().is_err() {
            return Applied::Conflict;
        }
        if (publication.authorize)().is_err() {
            return Applied::NotStarted;
        }
        return if delete_on_close(source.handle()).is_ok() {
            Applied::Done
        } else {
            Applied::NotStarted
        };
    };
    let plan = if let Some(source) = source.as_ref() {
        desk_file_recovery::TransactionPlan::windows(&parent_path, &parent.handle, source.handle())
    } else {
        desk_file_recovery::TransactionPlan::windows_recreation(&parent_path, &parent.handle)
    };
    if plan
        .and_then(|plan| {
            publication.vault.plan_restore_stage(
                publication.scope,
                publication.id,
                publication.member,
                plan,
            )
        })
        .is_err()
    {
        return Applied::NotStarted;
    }
    let Ok(stage) = PrivateDirectory::create_new(&parent.handle, stage_name) else {
        return Applied::NotStarted;
    };
    let mut register = |file: Option<&File>| {
        publication.vault.register_windows_transaction(
            publication.scope,
            publication.id,
            &parent.handle,
            stage.handle(),
            file,
        )
    };
    let result = (|| -> Result<(), Applied> {
        register(None).map_err(|_| Applied::NotStarted)?;
        if let Some(source) = source.as_ref() {
            let staged = source
                .prepare_replacement(&stage, content, |file| register(Some(file)))
                .map_err(|_| Applied::NotStarted)?;
            let stage_id = file_identity(stage.handle(), FileKind::Directory)
                .map_err(|_| Applied::NotStarted)?;
            source.revalidate().map_err(|_| Applied::Conflict)?;
            staged
                .verify_for_source(source)
                .map_err(|_| Applied::Conflict)?;
            (publication.authorize)().map_err(|_| Applied::NotStarted)?;
            moved(move_no_replace(
                source.handle(),
                source.identity(),
                stage.handle(),
                stage_id,
                "original",
            ))?;
            let publish = (publication.authorize)()
                .map_err(|_| Applied::NotStarted)
                .and_then(|_| {
                    moved(move_no_replace(
                        staged.handle(),
                        staged.identity(),
                        &parent.handle,
                        parent_id,
                        leaf,
                    ))
                });
            if let Err(error) = publish {
                if error == Applied::Unknown {
                    return Err(error);
                }
                let _ = delete_on_close(staged.handle());
                moved(move_no_replace(
                    source.handle(),
                    source.identity(),
                    &parent.handle,
                    parent_id,
                    leaf,
                ))
                .map_err(|_| Applied::Unknown)?;
                return Err(error);
            }
            source
                .finish_replacement_metadata(&staged)
                .map_err(|_| Applied::Unknown)?;
            delete_on_close(source.handle()).map_err(|_| Applied::Unknown)?;
        } else {
            let mut staged = stage
                .create_replacement()
                .map_err(|_| Applied::NotStarted)?;
            register(Some(&staged)).map_err(|_| Applied::NotStarted)?;
            let staged_id =
                file_identity(&staged, FileKind::File).map_err(|_| Applied::NotStarted)?;
            staged
                .write_all(content)
                .and_then(|_| staged.sync_all())
                .map_err(|_| Applied::NotStarted)?;
            // Obtain the actual inherited descriptor on a zero-length sibling.
            let sibling = OpenOptions::new()
                .create_new(true)
                .write(true)
                .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE).0)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(parent_path.join(format!(
                    ".agent-restore-{}-0",
                    &uuid::Uuid::new_v4().simple().to_string()[..16]
                )))
                .map_err(|_| Applied::NotStarted)?;
            delete_on_close(&sibling).map_err(|_| Applied::NotStarted)?;
            (publication.authorize)().map_err(|_| Applied::NotStarted)?;
            if let Err(error) = moved(move_no_replace(
                &staged,
                staged_id,
                &parent.handle,
                parent_id,
                leaf,
            )) {
                if error != Applied::Unknown {
                    let _ = delete_on_close(&staged);
                }
                return Err(error);
            }
            inherit_from_sibling(&staged, &sibling)
                .and_then(|_| staged.sync_all())
                .map_err(|_| Applied::Unknown)?;
        }
        Ok(())
    })();
    drop(source);
    if result != Err(Applied::Unknown) {
        let _ = remove_empty_stage(&parent.handle, stage_name, stage);
    }
    match result {
        Ok(()) if parent.handle.sync_all().is_ok() => Applied::Done,
        Ok(()) => Applied::Unknown,
        Err(outcome) => outcome,
    }
}
