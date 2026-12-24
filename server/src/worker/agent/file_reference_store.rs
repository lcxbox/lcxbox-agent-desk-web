//! Worker-lifetime, edge-issued references for explicit file selections.
//!
//! The file manager lists native paths for the human UI, but the Agent is
//! only allowed to carry an opaque `ObjectRef`. File versions and directories
//! remain valid until replaced or reclaimed. Resolution reopens the exact
//! path without following a final reparse point and compares filesystem identity
//! before returning bounded metadata or an explicitly requested bounded read.

use std::collections::HashMap;
#[cfg(target_os = "macos")]
fn validate_macos_leaf(name: &str) -> Result<(), AgentError> {
    if name.is_empty()
        || name.len() > 200
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|character| character.is_control() || character == '/')
    {
        Err(error(
            AgentErrorKind::InvalidInput,
            "artifact name is not one safe macOS leaf component",
            false,
        ))
    } else {
        Ok(())
    }
}

use std::fs::{File, OpenOptions};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use std::io::{Read, Write};
#[cfg(any(windows, target_os = "macos"))]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use desk_agent_protocol::computer_use::{
    DirectoryEntryProjection, FileContentReadOutput, FileContentReadParams,
    FileContentSearchOutput, FileContentSearchParams, FileDirectoryResolveParams,
    FileMetadataInspectOutput, FileMetadataInspectParams, FileMetadataProjection, ObjectKind,
    ObjectRef, VerifiedSessionFile,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use sha2::{Digest, Sha256};

const CREATION_ANCHOR_TTL_SECONDS: i64 = 30 * 60;
const DURABLE_ARTIFACT_REGISTRY_FILE: &str = "agent-artifact-registry-v3.json";
const DURABLE_ARTIFACT_REGISTRY_VERSION: u32 = 3;
const MAX_FILE_REFS: usize = 8_192;
const MAX_SELECTED_ROOTS: usize = 32;
const MAX_DIRECTORY_ENTRIES: usize = 256;
const MAX_DIRECTORY_SCAN_ENTRIES: usize = 100_000;
const MAX_DIRECTORY_PAGE_CURSORS: usize = 512;
const DIRECTORY_PAGE_CURSOR_TTL_SECONDS: i64 = 120;
use desk_agent_protocol::computer_use::{MAX_TEXT_FILE_BYTES, MAX_TEXT_READ_OUTPUT_BYTES};
pub(crate) mod publication;
#[path = "file_reference_store/skill_bundle.rs"]
pub(crate) mod skill_bundle;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "file_reference_store/skill_bundle_unix.rs"]
mod skill_bundle_unix;
#[cfg(windows)]
#[path = "file_reference_store/skill_bundle_windows.rs"]
mod skill_bundle_windows;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix_publish;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[path = "file_reference_store/command_changes.rs"]
pub(crate) mod command_changes;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[path = "file_reference_store/search.rs"]
mod search;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "file_reference_store/subtree_unix.rs"]
mod subtree_unix;
#[cfg(windows)]
#[path = "file_reference_store/subtree_windows.rs"]
mod subtree_windows;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[path = "file_reference_store/text_edit.rs"]
mod text_edit;
#[cfg(target_os = "macos")]
pub(crate) mod text_mutation;
#[cfg(windows)]
#[path = "file_reference_store/windows_text_mutation.rs"]
pub(crate) mod text_mutation;
#[cfg(target_os = "linux")]
#[path = "file_reference_store/linux_text_mutation.rs"]
pub(crate) mod text_mutation;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[path = "file_reference_store/text_read.rs"]
mod text_read;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[path = "file_reference_store/text_recovery_context.rs"]
mod text_recovery_context;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod office_publish;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod office_source;
#[cfg(windows)]
mod windows_directory;
#[cfg(windows)]
mod windows_path_anchor;
#[cfg(windows)]
use windows_directory::enumerate_directory;
#[cfg(windows)]
use windows_directory::enumerate_directory_from;
#[cfg(windows)]
pub mod windows_publish;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    primary: u64,
    secondary: u64,
    content_revision: [u8; 32],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
enum Retention {
    Worker,
    // Restored after restart but recoverable by listing the directory again.
    Listed,
    Durable,
}

#[derive(Clone)]
struct StoredFile {
    snapshot_id: String,
    expires_at: Option<jiff::Timestamp>,
    object_kind: ObjectKind,
    path: PathBuf,
    identity: FileIdentity,
    retention: Retention,
    pin: Option<std::sync::Arc<File>>,
    creation_leaf: Option<String>,
}

struct StoreState {
    incarnation: String,
    sequence: u64,
    objects: HashMap<String, StoredFile>,
    directory_page_cursors: HashMap<String, DirectoryPageCursor>,
    durable_registry_path: Option<PathBuf>,
    durable_registry_error: Option<String>,
}

impl Default for StoreState {
    fn default() -> Self {
        Self {
            incarnation: uuid::Uuid::new_v4().to_string(),
            sequence: 0,
            objects: HashMap::new(),
            directory_page_cursors: HashMap::new(),
            durable_registry_path: None,
            durable_registry_error: None,
        }
    }
}

#[derive(Clone)]
struct DirectoryPageCursor {
    params: FileMetadataInspectParams,
    next_offset: usize,
    pagination_id: String,
    expires_at: jiff::Timestamp,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DurableArtifactRegistry {
    version: u32,
    artifacts: HashMap<String, DurableArtifactRecord>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DurableArtifactRecord {
    snapshot_id: String,
    retention: Retention,
    object_kind: ObjectKind,
    path: PathBuf,
    identity: FileIdentity,
}

impl serde::Serialize for FileIdentity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde::Serialize::serialize(
            &(self.primary, self.secondary, self.content_revision),
            serializer,
        )
    }
}

impl<'de> serde::Deserialize<'de> for FileIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (primary, secondary, content_revision) =
            <(u64, u64, [u8; 32]) as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self {
            primary,
            secondary,
            content_revision,
        })
    }
}

fn store() -> &'static Mutex<StoreState> {
    static STORE: OnceLock<Mutex<StoreState>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(StoreState::default()))
}

/// In-process workers can be recreated without restarting the executable.
/// Resetting here keeps old refs one-way stale across that worker boundary.
pub fn reset_worker_incarnation() {
    if let Ok(mut state) = store().lock() {
        let durable_registry_path = state.durable_registry_path.clone();
        *state = StoreState {
            durable_registry_path,
            ..StoreState::default()
        };
        reload_durable_artifacts(&mut state);
    }
    super::spreadsheet_file::reset_preview_store();
}

/// Configure the device-private registry used to reopen committed artifacts
/// after a worker or process restart. Native paths never leave this edge store.
pub fn configure_durable_artifact_store(data_root: Option<&Path>) {
    if let Ok(mut state) = store().lock() {
        state.durable_registry_path =
            data_root.map(|root| root.join(DURABLE_ARTIFACT_REGISTRY_FILE));
        state.durable_registry_error = None;
        reload_durable_artifacts(&mut state);
    }
}

/// Mint a worker-local reference from the exact filesystem object currently
/// opened at `path`. Failure only removes the Agent affordance from that
/// row; it must not break ordinary file-manager browsing.
pub fn issue(path: &Path) -> Result<ObjectRef, AgentError> {
    issue_path(path, Retention::Worker)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectoryStep {
    ParentReference,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Opened,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Metadata,
    Canonicalized,
    Issue,
}

pub(crate) mod work_directory;

type DirectoryOutput = desk_agent_protocol::computer_use::FileDirectoryResolveOutput;

#[cfg(test)]
pub(super) async fn resolve_directory_request(
    target: FileDirectoryResolveParams,
) -> Result<DirectoryOutput, AgentError> {
    resolve_directory_request_with_root(target, None).await
}

pub(super) async fn resolve_directory_request_with_root(
    target: FileDirectoryResolveParams,
    agent_session_upload_dir: Option<String>,
) -> Result<DirectoryOutput, AgentError> {
    use crate::worker::file_transfer_dispatcher::session_directory;

    let (path, root_override) = match &target {
        FileDirectoryResolveParams::Path { path }
        | FileDirectoryResolveParams::CreationParent { path, .. } => {
            validate_directory_candidate(path)?;
            (PathBuf::from(path), None)
        }
        FileDirectoryResolveParams::Child {
            parent,
            parent_path,
            name,
        } => {
            validate_directory_candidate(parent_path)?;
            if parent.object_kind != ObjectKind::Directory
                || Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name)
                || name.len() > 4096
                || name.chars().any(char::is_control)
            {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "expected a parent directory reference and one direct child name",
                    false,
                ));
            }
            (Path::new(parent_path).join(name), None)
        }
        FileDirectoryResolveParams::AgentSession {
            session_key,
            expected_files,
        } => {
            session_directory::validate_session_key(session_key)
                .map_err(|_| device_upload_unavailable("invalid agent session upload key"))?;
            for name in expected_files {
                session_directory::validate_leaf_file_name(name)
                    .map_err(|_| device_upload_unavailable("invalid uploaded file name"))?;
            }
            let root_override =
                session_directory::parse_root_override(agent_session_upload_dir.as_deref())
                    .map_err(|e| {
                        device_upload_unavailable(format!(
                            "agent session upload directory is invalid: {e}"
                        ))
                    })?;
            let path =
                session_directory::resolve_session_path(root_override.as_deref(), session_key)
                    .map_err(|e| {
                        device_upload_unavailable(format!(
                            "agent session upload directory is unavailable: {e}"
                        ))
                    })?;
            (path, root_override)
        }
    };
    #[cfg(target_os = "macos")]
    if let Some((root, category)) = super::privacy_wait::protected_root(&path) {
        return super::privacy_wait::run(&root, category, move |access| {
            resolve_directory_target_with_root(&target, root_override.as_deref(), &path, &|step| {
                access.checkpoint(step == DirectoryStep::Issue)
            })
        })
        .await;
    }
    super::run_blocking(move || {
        resolve_directory_target_with_root(&target, root_override.as_deref(), &path, &|_| Ok(()))
    })
    .await?
}

#[cfg(test)]
fn resolve_directory_target(
    target: &FileDirectoryResolveParams,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    resolve_directory_target_with_root(target, None, Path::new(""), checkpoint)
}

fn resolve_directory_target_with_root(
    target: &FileDirectoryResolveParams,
    root_override: Option<&Path>,
    hint_path: &Path,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    match target {
        FileDirectoryResolveParams::CreationParent { path, name } => {
            work_directory::anchor(Path::new(path), name, checkpoint)
        }
        FileDirectoryResolveParams::Path { path } => {
            resolve_candidate_path(Path::new(path), checkpoint)
        }
        FileDirectoryResolveParams::Child {
            parent,
            parent_path,
            name,
        } => {
            let stored = self::resolve(parent)?;
            checkpoint(DirectoryStep::ParentReference)?;
            if stored.path != Path::new(parent_path) {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "directory reference no longer matches the parent",
                    false,
                ));
            }
            let selected = open_child_directory(&stored, name, checkpoint)?;
            let path = stored.path.join(name);
            finish_directory(&path, selected, Some(&stored.path), checkpoint)
        }
        FileDirectoryResolveParams::AgentSession {
            session_key,
            expected_files,
        } => resolve_agent_session_target(
            root_override,
            hint_path,
            session_key,
            expected_files,
            checkpoint,
        ),
    }
}

fn resolve_agent_session_target(
    root_override: Option<&Path>,
    hint_path: &Path,
    session_key: &str,
    expected_files: &[String],
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    use crate::worker::file_transfer_dispatcher::session_directory;

    let canonical_dir =
        session_directory::open_existing(root_override, session_key).map_err(|cause| {
            directory_io_error(hint_path, cause, |cause| {
                device_upload_unavailable(format!(
                    "agent session upload directory is unavailable: {cause}"
                ))
            })
        })?;
    let selected = open_directory_candidate(&canonical_dir, checkpoint)?;
    let (canonical, canonical_path, reopened) =
        prepare_directory(&canonical_dir, selected, canonical_dir.parent(), checkpoint)?;
    let mut verified_files = Vec::with_capacity(expected_files.len());
    for file_name in expected_files {
        let size_bytes = stat_regular_file_no_follow(&canonical, &reopened, file_name)?;
        verified_files.push(VerifiedSessionFile {
            file_name: file_name.clone(),
            size_bytes,
        });
    }
    checkpoint(DirectoryStep::Issue)?;
    let directory = issue_opened(&canonical, reopened, Retention::Durable)?;
    Ok(DirectoryOutput {
        canonical_path,
        directory,
        verified_files,
    })
}

fn stat_regular_file_no_follow(
    dir_path: &Path,
    dir_opened: &OpenedFile,
    name: &str,
) -> Result<u64, AgentError> {
    let file_path = dir_path.join(name);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let _ = &file_path;
        let c_name = std::ffi::CString::new(name)
            .map_err(|_| device_upload_unavailable("invalid uploaded file name"))?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let rc = unsafe {
            libc::fstatat(
                dir_opened.handle.as_raw_fd(),
                c_name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let cause = std::io::Error::last_os_error();
            return Err(directory_io_error(&file_path, cause, |cause| {
                device_upload_unavailable(format!("uploaded file is unavailable: {cause}"))
            }));
        }
        let stat = unsafe { stat.assume_init() };
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(device_upload_unavailable(
                "uploaded path is not a regular file",
            ));
        }
        Ok(u64::try_from(stat.st_size).unwrap_or(0))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dir_opened;
        let meta = std::fs::symlink_metadata(&file_path).map_err(|cause| {
            device_upload_unavailable(format!("uploaded file is unavailable: {cause}"))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(device_upload_unavailable(
                "uploaded path is not a regular file",
            ));
        }
        Ok(meta.len())
    }
}

fn device_upload_unavailable(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(desk_utils::error::DeskErrorCode::AI_DEVICE_UPLOAD_UNAVAILABLE.code()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_child_directory(
    stored: &StoredFile,
    name: &str,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<OpenedFile, AgentError> {
    let parent = open_directory_candidate(&stored.path, checkpoint)?;
    if parent.identity != stored.identity {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "parent directory identity changed",
            false,
        ));
    }
    let path = stored.path.join(name);
    let name = std::ffi::CString::new(name).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "invalid directory name",
            false,
        )
    })?;
    let handle = open_relative_unix_with_flags(&parent.handle, &name, libc::O_DIRECTORY);
    checkpoint(DirectoryStep::Opened)?;
    let handle = handle.map_err(|e| {
        directory_io_error(&path, e, |e| io_error("open selected child directory", e))
    })?;
    let metadata = handle.metadata();
    checkpoint(DirectoryStep::Metadata)?;
    let metadata = metadata.map_err(|e| {
        directory_io_error(&path, e, |e| io_error("read child directory metadata", e))
    })?;
    Ok(OpenedFile {
        identity: identity_from_metadata(&metadata),
        handle,
        metadata,
    })
}

#[cfg(windows)]
use windows_directory::open_child_directory;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_child_directory(
    _: &StoredFile,
    _: &str,
    _: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<OpenedFile, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedPlatform,
        "directory children are unsupported",
        false,
    ))
}

#[cfg(test)]
fn resolve_directory(candidate: &str) -> Result<DirectoryOutput, AgentError> {
    validate_directory_candidate(candidate)?;
    resolve_candidate_path(Path::new(candidate), &|_| Ok(()))
}

fn validate_directory_candidate(candidate: &str) -> Result<(), AgentError> {
    let path = Path::new(candidate);
    if candidate.is_empty()
        || candidate.len() > 4096
        || candidate.chars().any(char::is_control)
        || !path.is_absolute()
        || path.parent().is_none()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "directory candidate must be one bounded absolute non-root path",
            false,
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn text_version_conflict() -> AgentError {
    error(
        AgentErrorKind::VersionConflict,
        "The file identity or content changed. Read the file again before requesting a change.",
        false,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn recheck_text_source_error(cause: std::io::Error) -> AgentError {
    if cause.kind() == std::io::ErrorKind::NotFound {
        text_version_conflict()
    } else {
        io_error("reopen the selected text file", cause)
    }
}

fn directory_io_error(
    path: &Path,
    cause: std::io::Error,
    fallback: impl FnOnce(std::io::Error) -> AgentError,
) -> AgentError {
    #[cfg(target_os = "macos")]
    if let Some(error) = super::privacy_wait::denied(path, &cause) {
        return error;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    fallback(cause)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_directory_candidate(
    path: &Path,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<OpenedFile, AgentError> {
    let opened = unix_open(path, libc::O_DIRECTORY);
    checkpoint(DirectoryStep::Opened)?;
    let handle = opened.map_err(|cause| {
        directory_io_error(path, cause, |cause| {
            if cause.raw_os_error() == Some(libc::ENOTDIR) {
                error(
                    AgentErrorKind::InvalidInput,
                    "directory candidate is not a directory",
                    false,
                )
            } else {
                io_error("open selected filesystem object", cause)
            }
        })
    })?;
    let stat = handle.metadata();
    checkpoint(DirectoryStep::Metadata)?;
    let metadata = stat.map_err(|cause| {
        directory_io_error(path, cause, |cause| {
            io_error("read selected filesystem metadata", cause)
        })
    })?;
    let identity = identity_from_metadata(&metadata);
    Ok(OpenedFile {
        handle,
        metadata,
        identity,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_directory_candidate(
    path: &Path,
    _checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<OpenedFile, AgentError> {
    open_verified(path)
}

fn resolve_candidate_path(
    path: &Path,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    let selected = open_directory_candidate(path, checkpoint)?;
    finish_directory(path, selected, None, checkpoint)
}

fn finish_directory(
    path: &Path,
    selected: OpenedFile,
    parent: Option<&Path>,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    let result = prepare_directory(path, selected, parent, checkpoint);
    checkpoint(DirectoryStep::Issue)?;
    let (canonical, canonical_path, reopened) = result?;
    let directory = issue_opened(&canonical, reopened, Retention::Durable)?;
    Ok(DirectoryOutput {
        canonical_path,
        directory,
        verified_files: Vec::new(),
    })
}

fn prepare_directory(
    path: &Path,
    selected: OpenedFile,
    parent: Option<&Path>,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<(PathBuf, String, OpenedFile), AgentError> {
    if !selected.metadata.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "directory candidate is not a directory",
            false,
        ));
    }
    let canonical = std::fs::canonicalize(path);
    checkpoint(DirectoryStep::Canonicalized)?;
    let canonical = canonical.map_err(|cause| {
        directory_io_error(path, cause, |_| {
            error(
                AgentErrorKind::InvalidInput,
                "directory candidate cannot be resolved",
                false,
            )
        })
    })?;
    let reopened = open_directory_candidate(&canonical, checkpoint)?;
    if !reopened.metadata.is_dir()
        || reopened.identity != selected.identity
        || canonical.parent().is_none()
        || parent.is_some_and(|p| Some(p) != canonical.parent())
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "directory candidate changed during resolution",
            false,
        ));
    }
    let canonical_path = canonical
        .to_str()
        .filter(|path| path.len() <= 4096 && !path.chars().any(char::is_control))
        .ok_or_else(|| {
            error(
                AgentErrorKind::InvalidInput,
                "directory path is not bounded UTF-8",
                false,
            )
        })?
        .to_string();
    Ok((canonical, canonical_path, reopened))
}

fn issue_path(path: &Path, retention: Retention) -> Result<ObjectRef, AgentError> {
    let opened = open_verified(path)?;
    issue_opened(path, opened, retention)
}

fn issue_opened(
    path: &Path,
    opened: OpenedFile,
    retention: Retention,
) -> Result<ObjectRef, AgentError> {
    issue_reference(path, opened, retention, false, None)
}
fn is_artifact_stage(name: &str) -> bool {
    const PREFIX: &str = ".lad-artifact-";
    name.len() == PREFIX.len() + 36
        && name
            .get(..PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(PREFIX))
        && uuid::Uuid::try_parse(&name[PREFIX.len()..]).is_ok()
}

fn issue_reference(
    path: &Path,
    opened: OpenedFile,
    retention: Retention,
    pin: bool,
    creation_leaf: Option<String>,
) -> Result<ObjectRef, AgentError> {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_artifact_stage)
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "private publication staging file",
            false,
        ));
    }
    let object_kind = if opened.metadata.is_dir() {
        ObjectKind::Directory
    } else if opened.metadata.is_file() {
        ObjectKind::File
    } else {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected filesystem object is not a regular file or directory",
            false,
        ));
    };
    let expires_at = creation_leaf.as_ref().map(|_| {
        jiff::Timestamp::now() + jiff::SignedDuration::from_secs(CREATION_ANCHOR_TTL_SECONDS)
    });
    let mut state = store().lock().map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "file reference store is unavailable",
            true,
        )
    })?;
    let now = jiff::Timestamp::now();
    state
        .objects
        .retain(|_, object| object.expires_at.is_none_or(|expiry| expiry > now));
    if !pin {
        // Never turn a temporary selection into a persistent receipt or share a
        // handle pinned for a one-shot operation. A changed file gets a new ID.
        if let Some((token, stored)) = state.objects.iter().find(|(_, stored)| {
            stored.pin.is_none()
                && stored.retention == retention
                && stored.object_kind == object_kind
                && stored.path == path
                && stored.identity == opened.identity
        }) {
            return Ok(ObjectRef {
                token: token.clone(),
                snapshot_id: stored.snapshot_id.clone(),
                object_kind,
                expires_at: String::new(),
            });
        }
        state.objects.retain(|_, stored| {
            stored.pin.is_some() || stored.path != path || stored.retention != retention
        });
    }
    let token = uuid::Uuid::new_v4().to_string();
    if pin {
        let pins = state.objects.iter().filter(|(_, o)| {
            o.pin.is_some() && o.creation_leaf.is_some() == creation_leaf.is_some()
        });
        if pins.clone().count() >= 128
            && let Some(old) = pins
                .min_by_key(|(_, o)| {
                    o.snapshot_id
                        .rsplit(':')
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                })
                .map(|(key, _)| key.clone())
        {
            state.objects.remove(&old);
        }
    }
    if state.objects.len() >= MAX_FILE_REFS
        && let Some(evict_token) = state
            .objects
            .iter()
            .filter(|(_, object)| {
                object.retention != Retention::Durable
                    && object.pin.is_none()
                    && object.object_kind == ObjectKind::File
            })
            .min_by_key(|(_, object)| {
                object
                    .snapshot_id
                    .rsplit_once(':')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
            })
            .map(|(token, _)| token.clone())
    {
        state.objects.remove(&evict_token);
    }
    if state.objects.len() >= MAX_FILE_REFS {
        // Only reclaim persisted selections that are demonstrably stale.
        // An unavailable volume or a transient access failure is not proof.
        state.objects.retain(|_, stored| {
            stored.retention == Retention::Worker
                || match std::fs::symlink_metadata(&stored.path) {
                    Err(cause) => cause.kind() != std::io::ErrorKind::NotFound,
                    Ok(metadata) => {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        {
                            identity_from_metadata(&metadata) == stored.identity
                        }
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        {
                            metadata.is_dir() == (stored.object_kind == ObjectKind::Directory)
                        }
                    }
                }
        });
    }
    if state.objects.len() >= MAX_FILE_REFS {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "file reference store reached its bounded capacity",
            true,
        ));
    }
    state.sequence = state.sequence.saturating_add(1);
    let snapshot_id = format!("{}:{}", state.incarnation, state.sequence);
    let object_ref = ObjectRef {
        token: token.clone(),
        snapshot_id: snapshot_id.clone(),
        object_kind,
        expires_at: expires_at
            .map(desk_utils::datetime::rfc3339)
            .unwrap_or_default(),
    };
    state.objects.insert(
        token.clone(),
        StoredFile {
            snapshot_id,
            expires_at,
            object_kind,
            path: path.to_path_buf(),
            identity: opened.identity,
            pin: pin.then(|| std::sync::Arc::new(opened.handle)),
            creation_leaf,
            retention,
        },
    );
    if retention != Retention::Worker {
        #[cfg(test)]
        if state.durable_registry_path.is_none() {
            return Ok(object_ref);
        }
        if let Err(cause) = persist_durable_artifacts(&state) {
            state.objects.remove(&token);
            return Err(error(
                AgentErrorKind::Internal,
                format!("persist committed artifact identity: {cause}"),
                false,
            ));
        }
    }
    Ok(object_ref)
}

fn reload_durable_artifacts(state: &mut StoreState) {
    let Some(path) = state.durable_registry_path.as_ref() else {
        return;
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            state.durable_registry_error = Some(error.to_string());
            return;
        }
    };
    let registry = match serde_json::from_slice::<DurableArtifactRegistry>(&bytes) {
        Ok(registry) if registry.version == DURABLE_ARTIFACT_REGISTRY_VERSION => registry,
        Ok(_) => {
            state.durable_registry_error = Some("unsupported artifact registry version".into());
            return;
        }
        Err(error) => {
            state.durable_registry_error = Some(error.to_string());
            return;
        }
    };
    for (token, record) in registry.artifacts {
        if !matches!(record.object_kind, ObjectKind::File | ObjectKind::Directory) {
            continue;
        }
        if let Some(sequence) = record
            .snapshot_id
            .rsplit_once(':')
            .and_then(|(_, n)| n.parse::<u64>().ok())
        {
            state.sequence = state.sequence.max(sequence);
        }
        state.objects.insert(
            token,
            StoredFile {
                snapshot_id: record.snapshot_id,
                expires_at: None,
                object_kind: record.object_kind,
                path: record.path,
                identity: record.identity,
                pin: None,
                creation_leaf: None,
                retention: record.retention,
            },
        );
    }
}

fn persist_durable_artifacts(state: &StoreState) -> std::io::Result<()> {
    let Some(path) = state.durable_registry_path.as_ref() else {
        return Err(std::io::Error::other(
            "device data directory is unavailable for durable artifact recovery",
        ));
    };
    if let Some(cause) = state.durable_registry_error.as_ref() {
        return Err(std::io::Error::other(format!(
            "artifact registry is unreadable: {cause}"
        )));
    }
    let artifacts = state
        .objects
        .iter()
        .filter(|(_, stored)| stored.retention != Retention::Worker)
        .map(|(token, stored)| {
            (
                token.clone(),
                DurableArtifactRecord {
                    snapshot_id: stored.snapshot_id.clone(),
                    retention: stored.retention,
                    object_kind: stored.object_kind,
                    path: stored.path.clone(),
                    identity: stored.identity.clone(),
                },
            )
        })
        .collect();
    let contents = serde_json::to_vec(&DurableArtifactRegistry {
        version: DURABLE_ARTIFACT_REGISTRY_VERSION,
        artifacts,
    })
    .map_err(std::io::Error::other)?;
    crate::durable_file::durable_atomic_write(
        path,
        &contents,
        crate::durable_file::FileMode::OwnerOnly,
    )
}

pub fn inspect(
    params: &FileMetadataInspectParams,
) -> Result<FileMetadataInspectOutput, AgentError> {
    if params.roots.is_empty()
        || params.roots.len() > MAX_SELECTED_ROOTS
        || params.max_entries == 0
        || params.max_entries > MAX_DIRECTORY_ENTRIES as u32
        || params.max_bytes < 512
        || params.max_bytes > 256 * 1024
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "file metadata bounds exceed the selected-root ceiling",
            false,
        ));
    }
    let directory_filter = ValidatedDirectoryFilter::from_params(params)?;
    let effective_depth = params.max_depth.unwrap_or(1);
    if !(1..=desk_agent_protocol::computer_use::MAX_INSPECT_FILES_DEPTH).contains(&effective_depth)
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "inspect_files max_depth exceeds the allowed tree depth",
            false,
        ));
    }
    if let Some(rel) = params.relative_path.as_deref() {
        desk_agent_protocol::computer_use::validate_relative_path(rel)
            .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
    }
    if params.relative_path.is_some() || effective_depth > 1 {
        if !params.enumerate_directories
            || params.roots.len() != 1
            || params.roots[0].object_kind != ObjectKind::Directory
            || params.paginate
            || params.cursor.is_some()
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "recursive or relative directory browse requires one directory root without pagination",
                false,
            ));
        }
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            let stored = resolve(&params.roots[0])?;
            let opened = open_verified_for_read(&stored.path)?;
            if opened.identity != stored.identity || !opened.metadata.is_dir() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "selected directory changed before browse",
                    false,
                ));
            }
            return search::inspect_subtree(
                &params.roots[0],
                &stored,
                &opened,
                params,
                &directory_filter,
            );
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        return Err(error(
            AgentErrorKind::UnsupportedCapability,
            "subtree inspection is unavailable on this platform",
            false,
        ));
    }
    if params.paginate || params.cursor.is_some() {
        return inspect_paginated(params, &directory_filter);
    }

    let mut entries = Vec::new();
    let mut directory_entries = Vec::new();
    let mut truncated = false;
    for object_ref in &params.roots {
        if entries.len() >= params.max_entries as usize {
            truncated = true;
            break;
        }
        let stored = resolve(object_ref)?;
        let opened =
            if params.enumerate_directories && object_ref.object_kind == ObjectKind::Directory {
                open_verified_for_read(&stored.path)?
            } else {
                open_verified(&stored.path)?
            };
        if opened.identity != stored.identity {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "selected filesystem object changed after reference issuance",
                false,
            ));
        }
        let projection = FileMetadataProjection {
            object_ref: object_ref.clone(),
            display_name: stored
                .path
                .file_name()
                .map(|name| name.to_string_lossy().chars().take(512).collect())
                .unwrap_or_else(|| stored.path.to_string_lossy().chars().take(512).collect()),
            is_directory: opened.metadata.is_dir(),
            byte_len: opened.metadata.is_file().then_some(opened.metadata.len()),
            modified_at: opened
                .metadata
                .modified()
                .ok()
                .and_then(|time| jiff::Timestamp::try_from(time).ok())
                .map(desk_utils::datetime::rfc3339),
        };
        let mut candidate = entries.clone();
        candidate.push(projection.clone());
        if search::encoded_inspect_len(&candidate, &directory_entries)? > params.max_bytes as usize
        {
            truncated = true;
            break;
        }
        entries.push(projection);
        if params.enumerate_directories && opened.metadata.is_dir() {
            let remaining = params
                .max_entries
                .saturating_sub((entries.len() + directory_entries.len()) as u32)
                as usize;
            if remaining == 0 {
                truncated = true;
                break;
            }
            let (mut listed, listed_truncated) =
                enumerate_directory(&stored, &opened, remaining, &directory_filter)?;
            directory_entries.append(&mut listed);
            truncated |= listed_truncated;
        }

        if search::encoded_inspect_len(&entries, &directory_entries)? > params.max_bytes as usize {
            while !directory_entries.is_empty()
                && search::encoded_inspect_len(&entries, &directory_entries)
                    .is_ok_and(|len| len > params.max_bytes as usize)
            {
                directory_entries.pop();
            }
            truncated = true;
        }
    }
    Ok(FileMetadataInspectOutput {
        snapshot_id: format!("file-selection-{}", uuid::Uuid::new_v4()),
        entries,
        directory_entries,
        truncated,
        pagination_id: None,
        pagination_consistency: None,
        next_cursor: None,
    })
}

fn inspect_paginated(
    params: &FileMetadataInspectParams,
    filter: &ValidatedDirectoryFilter,
) -> Result<FileMetadataInspectOutput, AgentError> {
    if !params.paginate
        || !params.enumerate_directories
        || params.roots.len() != 1
        || params.roots[0].object_kind != ObjectKind::Directory
        || params.max_entries < 2
        || params
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_empty() || cursor.len() > 128 || !cursor.is_ascii())
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "directory pagination requires one selected directory, room for a child, and an opaque cursor",
            false,
        ));
    }
    let mut binding = params.clone();
    binding.cursor = None;
    let prior = if let Some(cursor) = &params.cursor {
        let state = store().lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "file reference store is unavailable",
                true,
            )
        })?;
        Some(
            state
                .directory_page_cursors
                .get(cursor)
                .filter(|saved| {
                    saved.expires_at > jiff::Timestamp::now() && saved.params == binding
                })
                .cloned()
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::InvalidInput,
                        "directory page cursor is stale or mismatched",
                        false,
                    )
                })?,
        )
    } else {
        None
    };
    let stored = resolve(&params.roots[0])?;
    let opened = open_verified_for_read(&stored.path)?;
    if opened.identity != stored.identity || !opened.metadata.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected directory changed before pagination",
            false,
        ));
    }
    let offset = prior.as_ref().map_or(0, |saved| saved.next_offset);
    let (listed, has_more, scan_limit_reached) = enumerate_directory_from(
        &stored,
        &opened,
        offset,
        params.max_entries as usize - 1,
        filter,
    )?;
    if scan_limit_reached {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "directory exceeds the bounded pagination scan limit; narrow the file filters or use an exact name",
            false,
        ));
    }
    let root = FileMetadataProjection {
        object_ref: params.roots[0].clone(),
        display_name: stored
            .path
            .file_name()
            .map(|name| name.to_string_lossy().chars().take(512).collect())
            .unwrap_or_else(|| stored.path.to_string_lossy().chars().take(512).collect()),
        is_directory: true,
        byte_len: None,
        modified_at: opened
            .metadata
            .modified()
            .ok()
            .and_then(|time| jiff::Timestamp::try_from(time).ok())
            .map(desk_utils::datetime::rfc3339),
    };
    let pagination_id = prior.as_ref().map_or_else(
        || format!("file-page-{}", uuid::Uuid::new_v4()),
        |saved| saved.pagination_id.clone(),
    );
    let listed_len = listed.len();
    let mut output = FileMetadataInspectOutput {
        snapshot_id: format!("file-selection-{}", uuid::Uuid::new_v4()),
        entries: vec![root],
        directory_entries: listed,
        truncated: false,
        pagination_id: Some(pagination_id.clone()),
        pagination_consistency: Some("best_effort".into()),
        next_cursor: None,
    };
    let next_token = format!("file-page-cursor-{}", uuid::Uuid::new_v4());
    loop {
        output.truncated = has_more || output.directory_entries.len() < listed_len;
        output.next_cursor = output.truncated.then(|| next_token.clone());
        let encoded = serde_json::to_vec(&output).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "cannot encode directory page",
                false,
            )
        })?;
        if encoded.len() <= params.max_bytes.saturating_sub(256) as usize {
            break;
        }
        if output.directory_entries.pop().is_none() {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "directory page cannot fit the requested byte budget",
                false,
            ));
        }
    }
    if output.truncated && output.directory_entries.is_empty() {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "directory page cannot fit one child in the requested byte budget",
            false,
        ));
    }
    let mut state = store().lock().map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "file reference store is unavailable",
            true,
        )
    })?;
    if let Some(cursor) = &params.cursor
        && state.directory_page_cursors.remove(cursor).is_none()
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "directory page cursor was already consumed",
            false,
        ));
    }
    if output.truncated {
        state
            .directory_page_cursors
            .retain(|_, saved| saved.expires_at > jiff::Timestamp::now());
        if state.directory_page_cursors.len() >= MAX_DIRECTORY_PAGE_CURSORS {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "directory pagination cursor store is full",
                true,
            ));
        }
        state.directory_page_cursors.insert(
            next_token,
            DirectoryPageCursor {
                params: binding,
                next_offset: offset + output.directory_entries.len(),
                pagination_id,
                expires_at: prior.as_ref().map_or_else(
                    || {
                        jiff::Timestamp::now()
                            + jiff::SignedDuration::from_secs(DIRECTORY_PAGE_CURSOR_TTL_SECONDS)
                    },
                    |saved| saved.expires_at,
                ),
            },
        );
    }
    Ok(output)
}

#[derive(Debug, Default)]
struct ValidatedDirectoryFilter {
    file_extensions: Vec<String>,
    matcher: Option<desk_diagnose_core::search_matcher::DirectoryMatcher>,
    min_file_bytes: Option<u64>,
    max_file_bytes: Option<u64>,
    modified_after: Option<jiff::Timestamp>,
    modified_before: Option<jiff::Timestamp>,
}

impl ValidatedDirectoryFilter {
    fn from_params(params: &FileMetadataInspectParams) -> Result<Self, AgentError> {
        if params.file_extensions.len() > 16 {
            return Err(invalid_file_filter());
        }
        let mut file_extensions = Vec::with_capacity(params.file_extensions.len());
        for extension in &params.file_extensions {
            let bytes = extension.as_bytes();
            if !(2..=17).contains(&bytes.len())
                || bytes[0] != b'.'
                || !bytes[1].is_ascii_alphanumeric()
                || !bytes[1..].iter().all(|value| {
                    value.is_ascii_alphanumeric() || matches!(value, b'.' | b'_' | b'-')
                })
            {
                return Err(invalid_file_filter());
            }
            let normalized = extension.to_ascii_lowercase();
            if !file_extensions.contains(&normalized) {
                file_extensions.push(normalized);
            }
        }
        let modified_after = parse_filter_time(params.modified_after.as_deref())?;
        let modified_before = parse_filter_time(params.modified_before.as_deref())?;
        if params
            .min_file_bytes
            .zip(params.max_file_bytes)
            .is_some_and(|(minimum, maximum)| minimum > maximum)
            || modified_after
                .zip(modified_before)
                .is_some_and(|(minimum, maximum)| minimum > maximum)
        {
            return Err(invalid_file_filter());
        }
        Ok(Self {
            file_extensions,
            matcher: params
                .query
                .as_ref()
                .map(desk_diagnose_core::search_matcher::DirectoryMatcher::build)
                .transpose()?,
            min_file_bytes: params.min_file_bytes,
            max_file_bytes: params.max_file_bytes,
            modified_after,
            modified_before,
        })
    }

    fn is_active(&self) -> bool {
        !self.file_extensions.is_empty()
            || self.min_file_bytes.is_some()
            || self.max_file_bytes.is_some()
            || self.modified_after.is_some()
            || self.modified_before.is_some()
    }

    fn matches_file(
        &self,
        display_name: &str,
        byte_len: u64,
        modified_at: Option<jiff::Timestamp>,
    ) -> bool {
        if !self.file_extensions.is_empty()
            && !self.file_extensions.iter().any(|extension| {
                display_name
                    .get(display_name.len().saturating_sub(extension.len())..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(extension))
            })
        {
            return false;
        }
        if self
            .min_file_bytes
            .is_some_and(|minimum| byte_len < minimum)
            || self
                .max_file_bytes
                .is_some_and(|maximum| byte_len > maximum)
        {
            return false;
        }
        if self.modified_after.is_some() || self.modified_before.is_some() {
            let Some(modified_at) = modified_at else {
                return false;
            };
            if self
                .modified_after
                .is_some_and(|minimum| modified_at < minimum)
                || self
                    .modified_before
                    .is_some_and(|maximum| modified_at > maximum)
            {
                return false;
            }
        }
        true
    }
}

fn parse_filter_time(value: Option<&str>) -> Result<Option<jiff::Timestamp>, AgentError> {
    value
        .map(|value| desk_utils::datetime::parse_rfc3339(value).map_err(|_| invalid_file_filter()))
        .transpose()
}

fn invalid_file_filter() -> AgentError {
    error(
        AgentErrorKind::InvalidInput,
        "file metadata filter is outside the name, extension, size, or RFC3339 time bounds",
        false,
    )
}

#[cfg(windows)]
fn windows_file_time_value(value: i64) -> Option<jiff::Timestamp> {
    const WINDOWS_TO_UNIX_100NS: i64 = 116_444_736_000_000_000;
    let unix_100ns = value.checked_sub(WINDOWS_TO_UNIX_100NS)?;
    let seconds = unix_100ns.div_euclid(10_000_000);
    let nanos = unix_100ns.rem_euclid(10_000_000) as u32 * 100;
    jiff::Timestamp::new(seconds, nanos as i32).ok()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn enumerate_directory(
    stored: &StoredFile,
    opened: &OpenedFile,
    max_entries: usize,
    filter: &ValidatedDirectoryFilter,
) -> Result<(Vec<DirectoryEntryProjection>, bool), AgentError> {
    let (rows, more, limit_reached) =
        enumerate_directory_from(stored, opened, 0, max_entries, filter)?;
    Ok((rows, more || limit_reached))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn enumerate_directory_from(
    stored: &StoredFile,
    opened: &OpenedFile,
    skip_matches: usize,
    max_entries: usize,
    filter: &ValidatedDirectoryFilter,
) -> Result<(Vec<DirectoryEntryProjection>, bool, bool), AgentError> {
    use std::ffi::CStr;
    use std::os::fd::IntoRawFd;

    struct DirectoryStream(*mut libc::DIR);

    impl Drop for DirectoryStream {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    let duplicate = opened
        .handle
        .try_clone()
        .map_err(|cause| io_error("duplicate selected directory handle", cause))?;
    let raw_fd = duplicate.into_raw_fd();
    let stream = unsafe { libc::fdopendir(raw_fd) };
    if stream.is_null() {
        let cause = std::io::Error::last_os_error();
        unsafe {
            libc::close(raw_fd);
        }
        return Err(io_error("enumerate selected directory handle", cause));
    }
    let stream = DirectoryStream(stream);
    let mut rows = Vec::new();
    let mut scanned = 0;
    let mut matched = 0;
    loop {
        clear_unix_errno();
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let cause = std::io::Error::last_os_error();
            if cause.raw_os_error().is_some_and(|code| code != 0) {
                return Err(io_error("enumerate selected directory handle", cause));
            }
            return Ok((rows, false, false));
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"."
            || name.to_bytes() == b".."
            || name.to_str().is_ok_and(is_artifact_stage)
        {
            continue;
        }
        if scanned >= MAX_DIRECTORY_SCAN_ENTRIES {
            return Ok((rows, true, true));
        }
        scanned += 1;
        if filter
            .matcher
            .as_ref()
            .is_some_and(|m| name.to_str().map_or(true, |path| !m.matches(path)))
        {
            continue;
        }
        let stat = match stat_relative_unix(&opened.handle, name) {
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
            Err(cause) => return Err(io_error("inspect selected directory child", cause)),
        };
        let file_type = stat.st_mode & libc::S_IFMT;
        let is_file = file_type == libc::S_IFREG;
        let is_directory = file_type == libc::S_IFDIR;
        if !is_file && !is_directory {
            continue;
        }
        let display_name = String::from_utf8_lossy(name.to_bytes()).into_owned();
        if crate::credential_paths::credential_kind(&stored.path.join(&display_name)).is_some() {
            continue;
        }
        let (stat_bytes, mut modified_at) = stat_entry_metadata(&stat);
        let mut byte_len = is_file.then_some(stat_bytes);
        let matches = if is_directory {
            !filter.is_active()
        } else {
            filter.matches_file(&display_name, byte_len.unwrap_or(0), modified_at)
        };
        if !matches {
            continue;
        }
        if matched < skip_matches {
            matched += 1;
            continue;
        }
        if rows.len() >= max_entries {
            return Ok((rows, true, false));
        }
        // Only regular files need an open fd to mint a child reference.
        // Opening subdirectories (e.g. ~/Desktop or ~/Documents on macOS)
        // would trigger privacy prompts or block the blocking pool.
        let object_ref = if is_file && let Ok(file_name) = name.to_str() {
            match open_relative_unix(&opened.handle, name) {
                Ok(child) => {
                    let metadata = child.metadata().map_err(|cause| {
                        io_error("read selected directory child metadata", cause)
                    })?;
                    if !metadata.is_file() {
                        continue;
                    }
                    byte_len = Some(metadata.len());
                    modified_at = metadata
                        .modified()
                        .ok()
                        .and_then(|time| jiff::Timestamp::try_from(time).ok());
                    let identity = unix_file_identity(&child)
                        .map_err(|cause| io_error("read child identity", cause))?;
                    Some(issue_opened(
                        &stored.path.join(file_name),
                        OpenedFile {
                            handle: child,
                            identity,
                            metadata,
                        },
                        Retention::Listed,
                    )?)
                }
                Err(cause)
                    if matches!(
                        cause.raw_os_error(),
                        Some(libc::ENOENT | libc::ELOOP | libc::ENXIO | libc::EOPNOTSUPP)
                    ) =>
                {
                    continue;
                }
                Err(cause) if matches!(cause.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                    None
                }
                Err(cause) => return Err(io_error("open selected directory child", cause)),
            }
        } else {
            None
        };
        matched += 1;
        rows.push(DirectoryEntryProjection {
            exact_name: name.to_str().ok().map(str::to_owned),
            relative_path: None,
            object_ref,
            parent_snapshot_id: stored.snapshot_id.clone(),
            display_name: display_name.chars().take(512).collect(),
            is_directory,
            byte_len,
            modified_at: modified_at.map(desk_utils::datetime::rfc3339),
        });
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clear_unix_errno() {
    unsafe {
        #[cfg(target_os = "linux")]
        {
            *libc::__errno_location() = 0;
        }
        #[cfg(target_os = "macos")]
        {
            *libc::__error() = 0;
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn enumerate_directory(
    _stored: &StoredFile,
    _opened: &OpenedFile,
    _max_entries: usize,
    _filter: &ValidatedDirectoryFilter,
) -> Result<(Vec<DirectoryEntryProjection>, bool), AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-relative directory enumeration is unavailable on this platform",
        false,
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn enumerate_directory_from(
    _stored: &StoredFile,
    _opened: &OpenedFile,
    _skip_matches: usize,
    _max_entries: usize,
    _filter: &ValidatedDirectoryFilter,
) -> Result<(Vec<DirectoryEntryProjection>, bool, bool), AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-relative directory enumeration is unavailable on this platform",
        false,
    ))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn search_text(
    params: &FileContentSearchParams,
) -> Result<FileContentSearchOutput, AgentError> {
    search::search_directory_text(params)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn search_text(
    _params: &FileContentSearchParams,
) -> Result<FileContentSearchOutput, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "directory text search is unavailable on this platform",
        false,
    ))
}

/// Reads a window of a UTF-8 text file of at most 16 MiB. Every read reports
/// the whole file's size, line count and SHA-256, so a later edit binds to the
/// full version even when only a window was returned.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn read_text(params: &FileContentReadParams) -> Result<FileContentReadOutput, AgentError> {
    if params.max_bytes == 0 || params.max_bytes > MAX_TEXT_READ_OUTPUT_BYTES {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected text read exceeds the 32 KiB output ceiling",
            false,
        ));
    }
    enum TargetSource {
        File {
            file_ref: ObjectRef,
            stored: StoredFile,
        },
        DirectoryRelative {
            stored_dir: StoredFile,
            relative_path: String,
            full_path: PathBuf,
        },
    }
    let source = match (&params.file, &params.directory, &params.relative_path) {
        (Some(file_ref), None, None) => {
            if file_ref.object_kind != ObjectKind::File {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "selected text read requires a regular file reference",
                    false,
                ));
            }
            let stored = resolve(file_ref)?;
            if let Some(kind) = crate::credential_paths::credential_kind(&stored.path) {
                return Err(credential_refusal(kind));
            }
            TargetSource::File {
                file_ref: file_ref.clone(),
                stored,
            }
        }
        (None, Some(dir_ref), Some(rel)) => {
            if dir_ref.object_kind != ObjectKind::Directory {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "directory-relative text read requires a directory reference",
                    false,
                ));
            }
            let segments = desk_agent_protocol::computer_use::validate_relative_path(rel)
                .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
            let stored_dir = resolve(dir_ref)?;
            search::check_relative_dir_credentials(&stored_dir.path, rel)?;
            let mut full_path = stored_dir.path.clone();
            for segment in &segments {
                full_path.push(segment);
            }
            TargetSource::DirectoryRelative {
                stored_dir,
                relative_path: rel.clone(),
                full_path,
            }
        }
        _ => {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "selected text read requires either file or directory + relative_path",
                false,
            ));
        }
    };

    #[cfg(windows)]
    let _win_ancestors: Vec<File>;
    let (mut opened, expected_identity, target_file, target_rel, target_display) = match &source {
        TargetSource::File { file_ref, stored } => {
            #[cfg(windows)]
            let (opened, ancestors) = windows_path_anchor::open_text(&stored.path)?;
            #[cfg(windows)]
            {
                _win_ancestors = ancestors;
            }
            #[cfg(not(windows))]
            let opened = open_verified_for_read(&stored.path)?;
            let display_name = stored
                .path
                .file_name()
                .map(|name| name.to_string_lossy().chars().take(512).collect())
                .unwrap_or_else(|| "selected-file".into());
            (
                opened,
                stored.identity.clone(),
                Some(file_ref.clone()),
                None,
                display_name,
            )
        }
        TargetSource::DirectoryRelative {
            stored_dir,
            relative_path,
            full_path,
        } => {
            let dir_opened = open_verified_for_read(&stored_dir.path)?;
            if dir_opened.identity != stored_dir.identity || !dir_opened.metadata.is_dir() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "selected directory changed after reference issuance",
                    false,
                ));
            }
            let segments = desk_agent_protocol::computer_use::validate_relative_path(relative_path)
                .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let opened =
                subtree_unix::open_subtree_file(stored_dir, &dir_opened.handle, &segments)?;
            #[cfg(windows)]
            let opened = {
                _win_ancestors = Vec::new();
                subtree_windows::open_subtree_file(stored_dir, &dir_opened.handle, &segments)?
            };
            let display_name = full_path
                .file_name()
                .map(|name| name.to_string_lossy().chars().take(512).collect())
                .unwrap_or_else(|| "selected-file".into());
            let identity = opened.identity.clone();
            (
                opened,
                identity,
                None,
                Some(relative_path.clone()),
                display_name,
            )
        }
    };
    if opened.identity != expected_identity || !opened.metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file changed after reference issuance",
            false,
        ));
    }
    if opened.metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err(error(
            AgentErrorKind::InvalidInput,
            format!(
                "selected file is {} bytes; text files are limited to {MAX_TEXT_FILE_BYTES} bytes",
                opened.metadata.len(),
            ),
            false,
        ));
    }
    let mut bytes = Vec::with_capacity(opened.metadata.len() as usize);
    Read::by_ref(&mut opened.handle)
        .take(MAX_TEXT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|cause| io_error("read selected file handle", cause))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if unix_file_identity(&opened.handle)
        .map_err(|cause| io_error("revalidate selected file identity", cause))?
        != opened.identity
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file changed while it was being read",
            false,
        ));
    }
    if bytes.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file grew beyond the text file limit while it was being read",
            false,
        ));
    }
    if bytes.contains(&0) {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file contains NUL bytes and is not treated as text",
            false,
        ));
    }
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let byte_len = bytes.len() as u64;
    let text = String::from_utf8(bytes).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "selected file is not valid UTF-8 text",
            false,
        )
    })?;
    // Checked over the whole file so that a line or byte window cannot return
    // the middle of a private key either.
    if crate::credential_paths::contains_private_key_block(&text) {
        return Err(credential_refusal("private_key"));
    }
    let window = text_read::select(&text, &params.selection, params.max_bytes as usize)?;
    let returned_file = match (target_file, &source) {
        (Some(file_ref), _) => file_ref,
        (None, TargetSource::DirectoryRelative { full_path, .. }) => {
            let cloned = opened
                .handle
                .try_clone()
                .map_err(|cause| io_error("duplicate subtree file handle", cause))?;
            issue_opened(
                full_path,
                OpenedFile {
                    handle: cloned,
                    identity: opened.identity,
                    metadata: opened.metadata,
                },
                Retention::Worker,
            )?
        }
        (None, TargetSource::File { .. }) => unreachable!(),
    };
    Ok(FileContentReadOutput {
        segments: window.segments,
        file: returned_file,
        display_name: target_display,
        relative_path: target_rel,
        content_utf8: window.content,
        byte_len,
        sha256,
        total_lines: text_read::total_lines(&text),
        start_line: window.start_line,
        end_line: window.end_line,
        truncated: window.truncated,
        next_start_byte: window.next_start_byte,
        matches: window.matches,
    })
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn credential_refusal(kind: &str) -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        format!("content of credential files is not provided to the AI ({kind})"),
        false,
    )
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn read_text(_params: &FileContentReadParams) -> Result<FileContentReadOutput, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-bound text reading is unavailable on this platform",
        false,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedTextArtifact {
    pub file: ObjectRef,
    pub file_name: String,
    pub byte_len: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedFileBytes {
    pub display_name: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn read_verified_bytes(
    file: &ObjectRef,
    max_bytes: u64,
) -> Result<VerifiedFileBytes, AgentError> {
    read_verified_bytes_with_ceiling(file, max_bytes, 16 * 1024 * 1024)
}

/// Read a document selected through the ordinary opaque file-reference path.
/// The larger ceiling is intentionally confined to in-process document
/// conversion and does not relax the generic file-reading contract.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn read_verified_document_bytes(
    file: &ObjectRef,
    max_bytes: u64,
) -> Result<VerifiedFileBytes, AgentError> {
    read_verified_bytes_with_ceiling(file, max_bytes, 32 * 1024 * 1024)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn read_verified_bytes_with_ceiling(
    file: &ObjectRef,
    max_bytes: u64,
    allowed_ceiling: u64,
) -> Result<VerifiedFileBytes, AgentError> {
    if max_bytes == 0 || max_bytes > allowed_ceiling || file.object_kind != ObjectKind::File {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file byte read exceeds its object or size ceiling",
            false,
        ));
    }
    let stored = resolve(file)?;
    let mut opened = open_verified_for_read(&stored.path)?;
    if opened.identity != stored.identity || !opened.metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file changed after reference issuance",
            false,
        ));
    }
    if opened.metadata.len() > max_bytes {
        return Err(error(
            AgentErrorKind::InvalidInput,
            format!(
                "selected file is {} bytes; maximum is {max_bytes} bytes",
                opened.metadata.len()
            ),
            false,
        ));
    }
    let mut bytes = Vec::with_capacity(opened.metadata.len() as usize);
    Read::by_ref(&mut opened.handle)
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|cause| io_error("read selected file handle", cause))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if unix_file_identity(&opened.handle)
        .map_err(|cause| io_error("revalidate selected file identity", cause))?
        != opened.identity
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file changed while it was being read",
            false,
        ));
    }
    if bytes.len() as u64 > max_bytes {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected file grew beyond the byte read ceiling while it was being read",
            false,
        ));
    }
    Ok(VerifiedFileBytes {
        display_name: stored
            .path
            .file_name()
            .map(|name| name.to_string_lossy().chars().take(512).collect())
            .unwrap_or_else(|| "selected-file".into()),
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes,
    })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn read_verified_bytes(
    _file: &ObjectRef,
    _max_bytes: u64,
) -> Result<VerifiedFileBytes, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-bound file reading is unavailable on this platform",
        false,
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn read_verified_document_bytes(
    _file: &ObjectRef,
    _max_bytes: u64,
) -> Result<VerifiedFileBytes, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-bound document reading is unavailable on this platform",
        false,
    ))
}

/// Resolve explicit spreadsheet files and direct spreadsheet children of an
/// explicitly selected directory. Directory children are never minted as
/// reusable references: they are enumerated and opened relative to the same
/// retained directory handle within this call.
#[cfg(windows)]
pub fn read_verified_spreadsheet_inputs(
    roots: &[ObjectRef],
    max_files: usize,
    max_file_bytes: u64,
) -> Result<(Vec<VerifiedFileBytes>, bool), AgentError> {
    use anyhow::{Context, anyhow, bail};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows::Wdk::Storage::FileSystem::{
        FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
        NtCreateFile,
    };
    use windows::Win32::Foundation::{
        HANDLE, OBJ_CASE_INSENSITIVE, STATUS_SUCCESS, UNICODE_STRING,
    };
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, GetFileInformationByHandle,
        SYNCHRONIZE,
    };
    use windows::Win32::System::IO::IO_STATUS_BLOCK;
    use windows::core::PWSTR;

    fn read_relative(
        directory: &File,
        display_name: &str,
        max_file_bytes: u64,
    ) -> anyhow::Result<VerifiedFileBytes> {
        if display_name.is_empty()
            || display_name.len() > 512
            || matches!(display_name, "." | "..")
            || display_name
                .chars()
                .any(|character| character.is_control() || "\\/:*?\"<>|".contains(character))
        {
            bail!("enumerated spreadsheet name is not one safe Windows leaf component");
        }
        let mut utf16 = display_name.encode_utf16().collect::<Vec<_>>();
        let byte_len = utf16
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|length| u16::try_from(length).ok())
            .ok_or_else(|| anyhow!("spreadsheet name exceeds UNICODE_STRING bounds"))?;
        let unicode_name = UNICODE_STRING {
            Length: byte_len,
            MaximumLength: byte_len,
            Buffer: PWSTR(utf16.as_mut_ptr()),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: HANDLE(directory.as_raw_handle()),
            ObjectName: &unicode_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let mut handle = HANDLE::default();
        let mut io_status = IO_STATUS_BLOCK::default();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_GENERIC_READ | SYNCHRONIZE,
                &attributes,
                &mut io_status,
                None,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                FILE_OPEN,
                FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                None,
                0,
            )
        };
        if status != STATUS_SUCCESS {
            bail!(
                "open directory spreadsheet failed closed with NTSTATUS {:#x}",
                status.0 as u32
            );
        }
        let mut file = unsafe { File::from_raw_handle(handle.0) };
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut information)
                .context("read directory spreadsheet attributes")?;
        }
        if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            bail!("directory spreadsheet child is a reparse point");
        }
        let metadata = file
            .metadata()
            .context("read directory spreadsheet metadata")?;
        if !metadata.is_file() || metadata.len() > max_file_bytes {
            bail!("directory spreadsheet child exceeds its type or size ceiling");
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        Read::by_ref(&mut file)
            .take(max_file_bytes + 1)
            .read_to_end(&mut bytes)
            .context("read directory spreadsheet handle")?;
        if bytes.len() as u64 > max_file_bytes {
            bail!("directory spreadsheet child grew beyond its size ceiling");
        }
        Ok(VerifiedFileBytes {
            display_name: display_name.to_string(),
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        })
    }

    if roots.is_empty() || max_files == 0 || max_files > 8 || max_file_bytes == 0 {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "spreadsheet directory expansion exceeds its frozen ceiling",
            false,
        ));
    }
    let filter = ValidatedDirectoryFilter {
        file_extensions: vec![".xlsx".into(), ".csv".into(), ".tsv".into()],
        ..Default::default()
    };
    let mut files = Vec::new();
    let mut truncated = false;
    for root in roots {
        if files.len() >= max_files {
            truncated = true;
            break;
        }
        match root.object_kind {
            ObjectKind::File => files.push(read_verified_bytes(root, max_file_bytes)?),
            ObjectKind::Directory => {
                let stored = resolve(root)?;
                let opened = open_verified_for_read(&stored.path)?;
                if opened.identity != stored.identity || !opened.metadata.is_dir() {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "selected spreadsheet directory changed after reference issuance",
                        false,
                    ));
                }
                let (mut entries, directory_truncated) =
                    enumerate_directory(&stored, &opened, MAX_DIRECTORY_ENTRIES, &filter)?;
                entries.sort_by(|left, right| {
                    left.display_name
                        .to_ascii_lowercase()
                        .cmp(&right.display_name.to_ascii_lowercase())
                        .then_with(|| left.display_name.cmp(&right.display_name))
                });
                let remaining = max_files - files.len();
                truncated |= directory_truncated || entries.len() > remaining;
                for entry in entries.into_iter().take(remaining) {
                    files.push(
                        read_relative(&opened.handle, &entry.display_name, max_file_bytes)
                            .map_err(|cause| {
                                error(
                                    AgentErrorKind::InvalidInput,
                                    format!("read selected directory spreadsheet: {cause}"),
                                    false,
                                )
                            })?,
                    );
                }
            }
            _ => {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "spreadsheet input requires file or directory references",
                    false,
                ));
            }
        }
    }
    Ok((files, truncated))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn read_verified_spreadsheet_inputs(
    roots: &[ObjectRef],
    max_files: usize,
    max_file_bytes: u64,
) -> Result<(Vec<VerifiedFileBytes>, bool), AgentError> {
    use std::ffi::CString;

    fn read_relative(
        directory: &File,
        display_name: &str,
        max_file_bytes: u64,
    ) -> Result<VerifiedFileBytes, AgentError> {
        if display_name.is_empty()
            || display_name.len() > 512
            || matches!(display_name, "." | "..")
            || display_name
                .chars()
                .any(|character| character.is_control() || character == '/')
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "enumerated spreadsheet name is not one safe Unix leaf component",
                false,
            ));
        }
        let name = CString::new(display_name).map_err(|_| {
            error(
                AgentErrorKind::InvalidInput,
                "enumerated spreadsheet name contains an invalid NUL byte",
                false,
            )
        })?;
        let mut file = open_relative_unix(directory, &name)
            .map_err(|cause| io_error("open selected directory spreadsheet", cause))?;
        let metadata = file
            .metadata()
            .map_err(|cause| io_error("read directory spreadsheet metadata", cause))?;
        if !metadata.is_file() || metadata.len() > max_file_bytes {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "directory spreadsheet child exceeds its type or size ceiling",
                false,
            ));
        }
        let identity = unix_file_identity(&file)
            .map_err(|cause| io_error("read directory spreadsheet identity", cause))?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        Read::by_ref(&mut file)
            .take(max_file_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|cause| io_error("read directory spreadsheet handle", cause))?;
        if unix_file_identity(&file)
            .map_err(|cause| io_error("revalidate directory spreadsheet identity", cause))?
            != identity
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "directory spreadsheet child changed while it was being read",
                false,
            ));
        }
        if bytes.len() as u64 > max_file_bytes {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "directory spreadsheet child grew beyond its size ceiling",
                false,
            ));
        }
        Ok(VerifiedFileBytes {
            display_name: display_name.to_string(),
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        })
    }

    if roots.is_empty() || max_files == 0 || max_files > 8 || max_file_bytes == 0 {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "spreadsheet directory expansion exceeds its frozen ceiling",
            false,
        ));
    }
    let filter = ValidatedDirectoryFilter {
        file_extensions: vec![".xlsx".into(), ".csv".into(), ".tsv".into()],
        ..Default::default()
    };
    let mut files = Vec::new();
    let mut truncated = false;
    for root in roots {
        if files.len() >= max_files {
            truncated = true;
            break;
        }
        match root.object_kind {
            ObjectKind::File => files.push(read_verified_bytes(root, max_file_bytes)?),
            ObjectKind::Directory => {
                let stored = resolve(root)?;
                let opened = open_verified_for_read(&stored.path)?;
                if opened.identity != stored.identity || !opened.metadata.is_dir() {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "selected spreadsheet directory changed after reference issuance",
                        false,
                    ));
                }
                let (mut entries, directory_truncated) =
                    enumerate_directory(&stored, &opened, MAX_DIRECTORY_ENTRIES, &filter)?;
                entries.sort_by(|left, right| {
                    left.display_name
                        .to_ascii_lowercase()
                        .cmp(&right.display_name.to_ascii_lowercase())
                        .then_with(|| left.display_name.cmp(&right.display_name))
                });
                let remaining = max_files - files.len();
                truncated |= directory_truncated || entries.len() > remaining;
                for entry in entries.into_iter().take(remaining) {
                    files.push(read_relative(
                        &opened.handle,
                        &entry.display_name,
                        max_file_bytes,
                    )?);
                }
            }
            _ => {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "spreadsheet input requires file or directory references",
                    false,
                ));
            }
        }
    }
    Ok((files, truncated))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn read_verified_spreadsheet_inputs(
    _roots: &[ObjectRef],
    _max_files: usize,
    _max_file_bytes: u64,
) -> Result<(Vec<VerifiedFileBytes>, bool), AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "handle-bound spreadsheet directory expansion is unavailable on this platform",
        false,
    ))
}

#[cfg(windows)]
pub use windows_publish::create_binary_artifact;

#[cfg(windows)]
pub fn create_text_artifact(
    directory: &ObjectRef,
    file_name: &str,
    content_utf8: &str,
) -> Result<CreatedTextArtifact, AgentError> {
    if content_utf8.len() > 64 * 1024 {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "artifact content exceeds the 64 KiB text artifact ceiling",
            false,
        ));
    }
    create_binary_artifact(directory, file_name, content_utf8.as_bytes())
}

#[cfg(target_os = "macos")]
pub fn create_binary_artifact(
    directory: &ObjectRef,
    file_name: &str,
    content_bytes: &[u8],
) -> Result<CreatedTextArtifact, AgentError> {
    unix_publish::publish(directory, file_name, content_bytes, &mut false)
}
#[cfg(target_os = "macos")]
pub fn create_text_artifact(
    directory: &ObjectRef,
    file_name: &str,
    content_utf8: &str,
) -> Result<CreatedTextArtifact, AgentError> {
    if content_utf8.len() > 64 * 1024 {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "artifact content exceeds the 64 KiB text artifact ceiling",
            false,
        ));
    }
    create_binary_artifact(directory, file_name, content_utf8.as_bytes())
}

#[cfg(target_os = "linux")]
pub fn create_binary_artifact(
    directory: &ObjectRef,
    file_name: &str,
    content_bytes: &[u8],
) -> Result<CreatedTextArtifact, AgentError> {
    create_binary_artifact_with_limit(directory, file_name, content_bytes, 4 * 1024 * 1024)
}

#[cfg(target_os = "linux")]
fn create_binary_artifact_with_limit(
    directory: &ObjectRef,
    file_name: &str,
    content_bytes: &[u8],
    max_bytes: usize,
) -> Result<CreatedTextArtifact, AgentError> {
    unix_publish::publish_with_limit(directory, file_name, content_bytes, max_bytes, &mut false)
}

#[cfg(target_os = "linux")]
pub fn create_text_artifact(
    directory: &ObjectRef,
    file_name: &str,
    content_utf8: &str,
) -> Result<CreatedTextArtifact, AgentError> {
    if content_utf8.len() > 64 * 1024 {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "artifact content exceeds the 64 KiB text artifact ceiling",
            false,
        ));
    }
    create_binary_artifact(directory, file_name, content_utf8.as_bytes())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn create_binary_artifact(
    _directory: &ObjectRef,
    _file_name: &str,
    _content_bytes: &[u8],
) -> Result<CreatedTextArtifact, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "verified artifact creation is currently Windows-only",
        false,
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn create_text_artifact(
    _directory: &ObjectRef,
    _file_name: &str,
    _content_utf8: &str,
) -> Result<CreatedTextArtifact, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedCapability,
        "verified artifact creation is currently Windows-only",
        false,
    ))
}

fn resolve(object_ref: &ObjectRef) -> Result<StoredFile, AgentError> {
    resolve_with_leaf(object_ref, None)
}
fn resolve_with_leaf(object_ref: &ObjectRef, leaf: Option<&str>) -> Result<StoredFile, AgentError> {
    if !matches!(
        object_ref.object_kind,
        ObjectKind::File | ObjectKind::Directory
    ) {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "file metadata inspection requires file or directory references",
            false,
        ));
    }
    let mut state = store().lock().map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "file reference store is unavailable",
            true,
        )
    })?;
    let now = jiff::Timestamp::now();
    state
        .objects
        .retain(|_, object| object.expires_at.is_none_or(|expiry| expiry > now));
    let stored = state.objects.get(&object_ref.token).ok_or_else(|| {
        error(
            AgentErrorKind::InvalidInput,
            "file reference is stale or unknown",
            false,
        )
    })?;
    if stored.creation_leaf.as_deref() != leaf
        || stored.snapshot_id != object_ref.snapshot_id
        || stored.object_kind != object_ref.object_kind
        || stored
            .expires_at
            .map(desk_utils::datetime::rfc3339)
            .unwrap_or_default()
            != object_ref.expires_at
        || (stored.retention == Retention::Worker
            && !object_ref.snapshot_id.starts_with(&state.incarnation))
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "file reference does not belong to this worker incarnation",
            false,
        ));
    }
    let resolved = stored.clone();
    if leaf.is_some() {
        state.objects.remove(&object_ref.token);
    }
    Ok(resolved)
}

struct OpenedFile {
    #[allow(dead_code)]
    handle: File,
    metadata: std::fs::Metadata,
    identity: FileIdentity,
}

#[cfg(windows)]
fn open_verified(path: &Path) -> Result<OpenedFile, AgentError> {
    use windows::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    open_verified_with_access(
        path,
        FILE_READ_ATTRIBUTES.0,
        (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0,
    )
}

#[cfg(windows)]
fn open_verified_for_read(path: &Path) -> Result<OpenedFile, AgentError> {
    use windows::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    // Excluding FILE_SHARE_WRITE turns the retained read handle into a stable
    // snapshot boundary: a concurrent writer must finish before this open or
    // wait until the bounded read/enumeration closes the handle. Rename/delete
    // remains allowed, but the handle continues to name the same identity.
    open_verified_with_access(
        path,
        FILE_GENERIC_READ.0,
        (FILE_SHARE_READ | FILE_SHARE_DELETE).0,
    )
}

#[cfg(windows)]
fn open_verified_with_access(
    path: &Path,
    access_mode: u32,
    share_mode: u32,
) -> Result<OpenedFile, AgentError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let file = OpenOptions::new()
        .access_mode(access_mode)
        .share_mode(share_mode)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(path)
        .map_err(|cause| io_error("open selected filesystem object", cause))?;
    windows_opened(file)
}

#[cfg(windows)]
fn windows_opened(file: File) -> Result<OpenedFile, AgentError> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let metadata = file
        .metadata()
        .map_err(|cause| io_error("read selected filesystem metadata", cause))?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut information).map_err(
            |cause| {
                error(
                    AgentErrorKind::InvalidInput,
                    format!("read selected filesystem identity: {cause}"),
                    false,
                )
            },
        )?;
    }
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "reparse-point file selections are not supported",
            false,
        ));
    }
    Ok(OpenedFile {
        handle: file,
        metadata,
        identity: subtree_windows::identity_from_info(&information),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_open(path: &Path, extra_flags: i32) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC | extra_flags)
        .open(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_verified(path: &Path) -> Result<OpenedFile, AgentError> {
    let file =
        unix_open(path, 0).map_err(|cause| io_error("open selected filesystem object", cause))?;
    let metadata = file
        .metadata()
        .map_err(|cause| io_error("read selected filesystem metadata", cause))?;
    let identity = unix_file_identity(&file)
        .map_err(|cause| io_error("read selected filesystem identity", cause))?;
    Ok(OpenedFile {
        handle: file,
        identity,
        metadata,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_verified_for_read(path: &Path) -> Result<OpenedFile, AgentError> {
    open_verified(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_file_identity(file: &File) -> std::io::Result<FileIdentity> {
    file.metadata()
        .map(|metadata| identity_from_metadata(&metadata))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn identity_from_metadata(metadata: &std::fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    let content_revision = if metadata.is_file() {
        let mut digest = Sha256::new();
        digest.update(metadata.dev().to_le_bytes());
        digest.update(metadata.ino().to_le_bytes());
        digest.update(metadata.len().to_le_bytes());
        digest.update(metadata.ctime().to_le_bytes());
        digest.update(metadata.ctime_nsec().to_le_bytes());
        digest.finalize().into()
    } else {
        [0; 32]
    };
    FileIdentity {
        primary: metadata.dev(),
        secondary: metadata.ino(),
        content_revision,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stat_relative_unix(directory: &File, name: &std::ffi::CStr) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let rc = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { stat.assume_init() })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(
    clippy::unnecessary_cast,
    reason = "stat field widths differ by platform"
)]
fn stat_entry_metadata(stat: &libc::stat) -> (u64, Option<jiff::Timestamp>) {
    let byte_len = stat.st_size.max(0) as u64;
    let modified_at = i32::try_from(stat.st_mtime_nsec)
        .ok()
        .and_then(|nanos| jiff::Timestamp::new(stat.st_mtime as i64, nanos).ok());
    (byte_len, modified_at)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_relative_unix(directory: &File, name: &std::ffi::CStr) -> std::io::Result<File> {
    open_relative_unix_with_flags(directory, name, 0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_relative_unix_with_flags(
    directory: &File,
    name: &std::ffi::CStr,
    flags: i32,
) -> std::io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let raw = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if raw < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(raw) })
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn open_verified(path: &Path) -> Result<OpenedFile, AgentError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|cause| io_error("inspect selected filesystem object", cause))?;
    if metadata.file_type().is_symlink() {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "symbolic-link file selections are not supported",
            false,
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|cause| io_error("open selected filesystem object", cause))?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    Ok(OpenedFile {
        handle: file,
        identity: FileIdentity {
            primary: metadata.len(),
            secondary: modified,
            content_revision: [0; 32],
        },
        metadata,
    })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn open_verified_for_read(path: &Path) -> Result<OpenedFile, AgentError> {
    open_verified(path)
}

fn io_error(operation: &str, cause: std::io::Error) -> AgentError {
    error(
        AgentErrorKind::InvalidInput,
        format!("{operation}: {cause}"),
        false,
    )
}

fn error(kind: AgentErrorKind, message: impl Into<String>, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
pub(crate) fn file_store_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
type ArtifactAfterCloseHook = Box<dyn FnOnce() + Send>;

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
fn artifact_after_close_hook() -> &'static Mutex<Option<ArtifactAfterCloseHook>> {
    static HOOK: OnceLock<Mutex<Option<ArtifactAfterCloseHook>>> = OnceLock::new();
    HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
fn set_artifact_after_close_hook(hook: ArtifactAfterCloseHook) {
    *artifact_after_close_hook()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
fn run_artifact_after_close_hook() {
    if let Some(hook) = artifact_after_close_hook()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::TextReadSelection;

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn conversation_directory_reference_survives_restart_without_changing_identity() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let selected = temp.path().join("selected");
        std::fs::create_dir(&selected).unwrap();
        let reference = resolve_directory(selected.to_str().unwrap())
            .unwrap()
            .directory;
        let mut persisted = StoreState {
            durable_registry_path: Some(temp.path().join("registry.json")),
            ..StoreState::default()
        };
        persisted
            .objects
            .insert(reference.token.clone(), resolve(&reference).unwrap());
        persist_durable_artifacts(&persisted).unwrap();
        let mut restarted = StoreState {
            durable_registry_path: persisted.durable_registry_path.clone(),
            ..StoreState::default()
        };
        reload_durable_artifacts(&mut restarted);
        let restored = restarted.objects.get(&reference.token).unwrap();
        assert_eq!(restored.snapshot_id, reference.snapshot_id);
        assert_eq!(
            restored.identity,
            open_verified(&selected).unwrap().identity
        );
        std::fs::rename(&selected, temp.path().join("old")).unwrap();
        std::fs::create_dir(&selected).unwrap();
        assert_ne!(
            restored.identity,
            open_verified(&selected).unwrap().identity
        );
        assert!(reference.expires_at.is_empty());
        assert!(restored.expires_at.is_none());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn child_directory_request_freezes_the_object_resolved_after_listing() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let parent_path = temp.path().join("parent");
        let child_path = parent_path.join("child");
        std::fs::create_dir_all(&child_path).unwrap();
        let parent = resolve_directory(parent_path.to_str().unwrap()).unwrap();
        let inspect_directory = |root| {
            inspect(&FileMetadataInspectParams {
                roots: vec![root],
                max_entries: 8,
                max_bytes: 8192,
                enumerate_directories: true,
                file_extensions: vec![],
                query: None,
                paginate: false,
                cursor: None,
                min_file_bytes: None,
                max_file_bytes: None,
                modified_after: None,
                modified_before: None,
                relative_path: None,
                max_depth: None,
                include_ignored_dirs: false,
            })
        };
        let listing = inspect_directory(parent.directory.clone()).unwrap();
        let entry = &listing.directory_entries[0];
        assert!(entry.is_directory && entry.object_ref.is_none());
        let target = FileDirectoryResolveParams::Child {
            parent: parent.directory,
            parent_path: parent.canonical_path,
            name: entry.exact_name.clone().unwrap(),
        };
        std::fs::rename(&child_path, temp.path().join("first")).unwrap();
        assert!(resolve_directory_target(&target, &|_| Ok(())).is_err());
        std::fs::create_dir(&child_path).unwrap();
        let resolved = resolve_directory_target(&target, &|_| Ok(())).unwrap();
        assert_eq!(
            Path::new(&resolved.canonical_path),
            child_path.canonicalize().unwrap()
        );
        inspect_directory(resolved.directory.clone()).unwrap();
        std::fs::rename(&child_path, temp.path().join("second")).unwrap();
        std::fs::create_dir(&child_path).unwrap();
        assert!(inspect_directory(resolved.directory).is_err());
        std::fs::rename(&parent_path, temp.path().join("old-parent")).unwrap();
        std::fs::create_dir_all(&child_path).unwrap();
        assert!(resolve_directory_target(&target, &|_| Ok(())).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn child_directory_deadline_covers_parent_child_and_final_issue() {
        use DirectoryStep::*;
        use std::cell::Cell;
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let registry = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry.path()));
        let parent = resolve_directory(temp.path().to_str().unwrap()).unwrap();
        let child = Path::new(&parent.canonical_path).join("child");
        std::fs::create_dir(&child).unwrap();
        let target = FileDirectoryResolveParams::Child {
            parent: parent.directory,
            parent_path: parent.canonical_path,
            name: "child".into(),
        };
        let registry_file = registry.path().join(DURABLE_ARTIFACT_REGISTRY_FILE);
        let registry_before = std::fs::read(&registry_file).unwrap();
        let visits = [
            ParentReference,
            Opened,
            Metadata,
            Opened,
            Metadata,
            Canonicalized,
            Opened,
            Metadata,
            Issue,
        ];
        for stop in 0..visits.len() {
            let observed = Cell::new(0);
            let result = resolve_directory_target(&target, &|step| {
                let i = observed.get();
                if i > stop {
                    return Err(error(AgentErrorKind::Timeout, "expired", false));
                }
                assert_eq!(step, visits[i]);
                observed.set(i + 1);
                if i == stop {
                    return Err(error(AgentErrorKind::Timeout, "expired", false));
                }
                Ok(())
            });
            assert_eq!(result.unwrap_err().kind, AgentErrorKind::Timeout);
            assert_eq!(observed.get(), stop + 1);
            assert!(
                !store()
                    .lock()
                    .unwrap()
                    .objects
                    .values()
                    .any(|object| object.path == child)
            );
            assert_eq!(std::fs::read(&registry_file).unwrap(), registry_before);
        }
        configure_durable_artifact_store(None);
    }

    #[cfg(unix)]
    #[test]
    fn directory_resolution_rejects_fifo_without_a_writer_and_keeps_late_references_unissued() {
        use DirectoryStep::*;
        use std::cell::RefCell;
        use std::os::unix::ffi::OsStrExt;
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        let native = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(native.as_ptr(), 0o600) }, 0);
        assert_eq!(
            resolve_directory(fifo.to_str().unwrap())
                .unwrap_err()
                .message,
            "directory candidate is not a directory"
        );
        let before = store().lock().unwrap().objects.len();
        let expected = [Opened, Metadata, Canonicalized, Opened, Metadata, Issue];
        for stop in 0..expected.len() {
            let steps = RefCell::new(Vec::new());
            let result = resolve_candidate_path(temp.path(), &|step| {
                let mut seen = steps.borrow_mut();
                seen.push(step);
                if seen.len() > stop {
                    return Err(error(AgentErrorKind::Timeout, "late directory", false));
                }
                Ok(())
            });
            assert_eq!(result.unwrap_err().kind, AgentErrorKind::Timeout);
            let access_steps: Vec<_> = steps
                .into_inner()
                .into_iter()
                .filter(|step| *step != Issue)
                .collect();
            assert_eq!(access_steps, expected[..(stop + 1).min(5)]);
            assert_eq!(store().lock().unwrap().objects.len(), before);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn directory_resolution_returns_only_canonical_identity_without_contents() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("private-child-name.txt"),
            b"private content",
        )
        .unwrap();
        reset_worker_incarnation();
        let output = resolve_directory(temp.path().to_str().unwrap()).unwrap();
        assert_eq!(
            output.canonical_path,
            temp.path().canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(output.directory.object_kind, ObjectKind::Directory);
        assert!(resolve(&output.directory).is_ok());
        let encoded = serde_json::to_string(&output).unwrap();
        assert!(!encoded.contains("private-child-name"));
        assert!(!encoded.contains("private content"));
        for path in ["/", "relative", "", "/private/tmp/../tmp"] {
            assert!(resolve_directory(path).is_err());
        }
        assert!(
            resolve_directory(temp.path().join("private-child-name.txt").to_str().unwrap())
                .is_err()
        );
        let link = temp.path().join("directory-link");
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        assert!(resolve_directory(link.to_str().unwrap()).is_err());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn full_listing_store_reclaims_oldest_observation_but_not_directory_or_publication() {
        let _guard = file_store_test_lock();
        let registry = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry.path()));
        reset_worker_incarnation();
        let directory = issue_path(files.path(), Retention::Durable).unwrap();
        let artifact = create_text_artifact(&directory, "report.txt", "published").unwrap();
        let entries = inspect(&FileMetadataInspectParams {
            roots: vec![directory.clone()],
            max_entries: 256,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        let listed = entries.directory_entries[0].object_ref.as_ref().unwrap();
        assert_ne!(listed, &artifact.file);
        reset_worker_incarnation();
        assert_eq!(resolve(listed).unwrap().retention, Retention::Listed);
        // Fill the rest of the registry without serializing it once per entry.
        {
            let mut state = store().lock().unwrap();
            let mut row = state.objects[&listed.token].clone();
            for n in state.objects.len()..MAX_FILE_REFS {
                state.sequence += 1;
                row.snapshot_id = format!("{}:{}", state.incarnation, state.sequence);
                row.path = files.path().join(format!("observed-{n}.txt"));
                state.objects.insert(format!("item-{n}"), row.clone());
            }
        }
        let fresh = create_text_artifact(&directory, "next.txt", "next").unwrap();
        assert_eq!(store().lock().unwrap().objects.len(), MAX_FILE_REFS);
        reset_worker_incarnation();
        assert!(resolve(listed).is_err());
        assert!(resolve(&directory).is_ok());
        assert_eq!(
            read_verified_bytes(&artifact.file, 32).unwrap().bytes,
            b"published"
        );
        assert_eq!(read_verified_bytes(&fresh.file, 32).unwrap().bytes, b"next");
        configure_durable_artifact_store(None);
        reset_worker_incarnation();
    }

    #[test]
    fn immutable_versions_are_reused_per_persistence_class_and_stale_entries_are_reclaimed() {
        let _guard = file_store_test_lock();
        let registry = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry.path()));
        reset_worker_incarnation();
        let path = temp.path().join("book.txt");
        std::fs::write(&path, b"before").unwrap();
        let runtime = issue(&path).unwrap();
        let persistent = issue_path(&path, Retention::Durable).unwrap();
        for _ in 0..128 {
            assert_eq!(issue_path(&path, Retention::Durable).unwrap(), persistent);
            assert_eq!(issue(&path).unwrap(), runtime);
        }
        assert_ne!(runtime.token, persistent.token);
        assert!(persistent.expires_at.is_empty());
        assert_eq!(store().lock().unwrap().objects.len(), 2);
        reset_worker_incarnation();
        assert!(resolve(&runtime).is_err());
        assert_eq!(issue_path(&path, Retention::Durable).unwrap(), persistent);
        {
            let mut objects = store().lock().unwrap();
            let mut stale = objects.objects[&persistent.token].clone();
            stale.path = temp.path().join("deleted.txt");
            for n in 1..MAX_FILE_REFS {
                objects.objects.insert(format!("stale-{n}"), stale.clone());
            }
        }
        let another = temp.path().join("other.txt");
        std::fs::write(&another, b"other").unwrap();
        let new_file = issue_path(&another, Retention::Durable).unwrap();
        assert_eq!(store().lock().unwrap().objects.len(), 2);
        reset_worker_incarnation();
        assert_eq!(
            read_verified_bytes(&persistent, 32).unwrap().bytes,
            b"before"
        );
        assert_eq!(read_verified_bytes(&new_file, 32).unwrap().bytes, b"other");
        configure_durable_artifact_store(None);
        reset_worker_incarnation();
    }

    #[test]
    fn selected_reference_survives_a_model_permission_round_trip() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        let file = temp.path().join("selected.txt");
        std::fs::write(&file, b"selected").unwrap();
        let object_ref = issue(&file).unwrap();
        assert!(object_ref.expires_at.is_empty());
        assert_eq!(issue(&file).unwrap(), object_ref);
        assert!(resolve(&object_ref).unwrap().expires_at.is_none());
        let mut forged = object_ref.clone();
        forged.expires_at = "2099-01-01T00:00:00Z".into();
        assert!(resolve(&forged).is_err());
        std::fs::write(&file, b"modified").unwrap();
        assert!(read_verified_bytes(&object_ref, 32).is_err());
        let current = issue(&file).unwrap();
        assert_ne!(current, object_ref);
        assert!(resolve(&object_ref).is_err());
        assert_eq!(
            read_verified_bytes(&current, 32).unwrap().bytes,
            b"modified"
        );
        reset_worker_incarnation();
        assert!(resolve(&current).is_err());
    }

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) {
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("launch mklink junction fixture");
        assert!(
            output.status.success(),
            "junction fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn issued_reference_reads_metadata_and_tampering_fails_closed() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selected.txt");
        std::fs::write(&path, b"metadata only").unwrap();
        reset_worker_incarnation();
        let object_ref = issue(&path).unwrap();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![object_ref.clone()],
            max_entries: 1,
            max_bytes: 4096,
            enumerate_directories: false,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(output.entries.len(), 1);
        assert_eq!(output.entries[0].display_name, "selected.txt");
        assert_eq!(output.entries[0].byte_len, Some(13));

        let mut tampered = object_ref;
        tampered.snapshot_id.push_str("-tampered");
        let error = inspect(&FileMetadataInspectParams {
            roots: vec![tampered],
            max_entries: 1,
            max_bytes: 4096,
            enumerate_directories: false,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[test]
    fn worker_reset_makes_old_file_reference_stale() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selected.txt");
        std::fs::write(&path, b"metadata only").unwrap();
        reset_worker_incarnation();
        let object_ref = issue(&path).unwrap();
        reset_worker_incarnation();
        assert!(
            inspect(&FileMetadataInspectParams {
                roots: vec![object_ref],
                max_entries: 1,
                max_bytes: 4096,
                enumerate_directories: false,
                file_extensions: vec![],
                query: None,
                paginate: false,
                cursor: None,
                min_file_bytes: None,
                max_file_bytes: None,
                modified_after: None,
                modified_before: None,
                relative_path: None,
                max_depth: None,
                include_ignored_dirs: false,
            })
            .is_err()
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn selected_exact_directory_creates_new_and_reads_back() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        let directory = issue(temp.path()).unwrap();
        let created =
            create_text_artifact(&directory, "stage3-r2.txt", "verified artifact").unwrap();
        assert_eq!(created.byte_len, 17);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("stage3-r2.txt")).unwrap(),
            "verified artifact"
        );
        assert!(
            create_text_artifact(&directory, "stage3-r2.txt", "overwrite").is_err(),
            "FILE_CREATE must never overwrite an existing artifact"
        );
        let empty = create_text_artifact(&directory, "empty.txt", "").unwrap();
        assert_eq!(empty.byte_len, 0);
        assert_eq!(empty.sha256, format!("{:x}", Sha256::digest(b"")));
        assert!(
            std::fs::read(temp.path().join("empty.txt"))
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn committed_artifact_reopens_after_worker_respawn_from_private_registry() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(data.path()));
        reset_worker_incarnation();
        let directory = issue(temp.path()).unwrap();
        let created =
            create_text_artifact(&directory, "restart-safe.txt", "durable exact bytes").unwrap();

        reset_worker_incarnation();
        let reopened = read_verified_bytes(&created.file, created.byte_len).unwrap();
        assert_eq!(reopened.bytes, b"durable exact bytes");
        assert_eq!(reopened.sha256, created.sha256);
        assert!(data.path().join(DURABLE_ARTIFACT_REGISTRY_FILE).is_file());

        std::fs::rename(
            temp.path().join("restart-safe.txt"),
            temp.path().join("restart-safe-original.txt"),
        )
        .unwrap();
        std::fs::write(temp.path().join("restart-safe.txt"), b"durable exact bytes").unwrap();
        assert!(read_verified_bytes(&created.file, created.byte_len).is_err());
        configure_durable_artifact_store(None);
        reset_worker_incarnation();
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn artifact_target_rename_competition_fails_identity_verification() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        let directory = issue(temp.path()).unwrap();
        let target = temp.path().join("raced.txt");
        let displaced = temp.path().join("raced-original.txt");
        set_artifact_after_close_hook(Box::new(move || {
            std::fs::rename(&target, &displaced).unwrap();
            std::fs::write(&target, b"same bytes").unwrap();
        }));

        let error = create_text_artifact(&directory, "raced.txt", "same bytes")
            .expect_err("a same-byte replacement must not pass identity verification");
        assert!(error.message.contains("artifact identity changed"));
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn selected_directory_enumeration_is_bounded_and_non_recursive() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"alpha").unwrap();
        std::fs::write(temp.path().join("b.csv"), b"x,y").unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        std::fs::write(temp.path().join("nested").join("hidden.txt"), b"hidden").unwrap();
        reset_worker_incarnation();
        let directory = issue(temp.path()).unwrap();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![directory],
            max_entries: 256,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        let names = output
            .directory_entries
            .iter()
            .map(|entry| entry.display_name.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            names,
            std::collections::BTreeSet::from(["a.txt", "b.csv", "nested"])
        );
        assert!(!names.contains("hidden.txt"));
        assert!(!output.truncated);

        #[cfg(target_os = "macos")]
        {
            let entry = output
                .directory_entries
                .iter()
                .find(|entry| entry.display_name == "a.txt")
                .unwrap();
            let reference = entry
                .object_ref
                .as_ref()
                .expect("native regular child reference");
            assert_eq!(
                read_text(&FileContentReadParams::for_file(
                    reference.clone(),
                    1024,
                    TextReadSelection::Whole,
                ))
                .unwrap()
                .content_utf8,
                "alpha"
            );
            assert!(
                output
                    .directory_entries
                    .iter()
                    .find(|entry| entry.display_name == "nested")
                    .unwrap()
                    .object_ref
                    .is_none()
            );
            std::fs::write(temp.path().join("a.txt"), b"external replacement").unwrap();
            assert!(
                read_text(&FileContentReadParams::for_file(
                    reference.clone(),
                    1024,
                    TextReadSelection::Whole,
                ))
                .is_err()
            );
        }

        #[cfg(windows)]
        {
            let reference = output
                .directory_entries
                .iter()
                .find(|entry| entry.display_name == "a.txt")
                .unwrap()
                .object_ref
                .clone()
                .expect("native regular child reference");
            assert_eq!(
                read_text(&FileContentReadParams::for_file(
                    reference.clone(),
                    1024,
                    TextReadSelection::Whole,
                ))
                .unwrap()
                .content_utf8,
                "alpha"
            );
            assert!(
                output
                    .directory_entries
                    .iter()
                    .find(|entry| entry.display_name == "nested")
                    .unwrap()
                    .object_ref
                    .is_none()
            );
            // Retain the original inode so the replacement cannot reuse its ID.
            std::fs::rename(temp.path().join("a.txt"), temp.path().join("old.txt")).unwrap();
            std::fs::write(temp.path().join("a.txt"), b"alpha").unwrap();
            assert!(
                read_text(&FileContentReadParams::for_file(
                    reference,
                    1024,
                    TextReadSelection::Whole,
                ))
                .is_err()
            );
            std::fs::remove_file(temp.path().join("old.txt")).unwrap();
        }

        let bounded = inspect(&FileMetadataInspectParams {
            roots: vec![issue(temp.path()).unwrap()],
            max_entries: 2,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(bounded.directory_entries.len(), 1);
        assert!(bounded.truncated);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn large_directory_enumeration_stops_at_the_shared_entry_ceiling() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        for index in 0..600 {
            std::fs::write(temp.path().join(format!("entry-{index:04}.txt")), b"x").unwrap();
        }
        reset_worker_incarnation();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![issue(temp.path()).unwrap()],
            max_entries: MAX_DIRECTORY_ENTRIES as u32,
            max_bytes: 256 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();

        assert_eq!(output.entries.len(), 1);
        assert_eq!(output.directory_entries.len(), MAX_DIRECTORY_ENTRIES - 1);
        assert!(output.truncated);
        assert!(
            output
                .directory_entries
                .iter()
                .all(|entry| entry.display_name.starts_with("entry-"))
        );
        let targeted = inspect(&FileMetadataInspectParams {
            roots: vec![issue(temp.path()).unwrap()],
            max_entries: 2,
            max_bytes: 4096,
            enumerate_directories: true,
            file_extensions: vec![],
            query: Some(desk_agent_protocol::computer_use::DirectoryQuery {
                query: "^entry-0599[.]txt$".into(),
                regex: true,
                case_sensitive: true,
                query_target: Default::default(),
            }),
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(targeted.directory_entries.len(), 1);
        assert_eq!(targeted.directory_entries[0].display_name, "entry-0599.txt");
        assert!(!targeted.truncated);
        assert!(targeted.directory_entries[0].object_ref.is_some());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn directory_pagination_is_bounded_and_cursor_is_scope_bound() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        for index in 0..310 {
            std::fs::write(temp.path().join(format!("page-{index:04}.txt")), b"x").unwrap();
        }
        reset_worker_incarnation();
        let mut params = FileMetadataInspectParams {
            roots: vec![issue(temp.path()).unwrap()],
            max_entries: 24,
            max_bytes: 32 * 1024,
            enumerate_directories: true,
            file_extensions: vec![".txt".into()],
            query: None,
            paginate: true,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        };
        let first = inspect(&params).unwrap();
        assert_eq!(first.pagination_consistency.as_deref(), Some("best_effort"));
        assert_eq!(first.directory_entries.len(), 23);
        assert!(first.truncated);
        let mut seen = std::collections::HashSet::new();
        for entry in &first.directory_entries {
            assert!(seen.insert(entry.display_name.clone()));
            #[cfg(windows)]
            assert!(entry.object_ref.is_some());
        }
        let initial_cursor = first.next_cursor.clone().unwrap();
        params.cursor = Some(initial_cursor.clone());
        params.max_entries = 25;
        assert_eq!(
            inspect(&params).unwrap_err().kind,
            AgentErrorKind::InvalidInput
        );
        params.max_entries = 24;
        let mut next = first.next_cursor;
        let mut pages = 1;
        while let Some(cursor) = next {
            params.cursor = Some(cursor.clone());
            let page = inspect(&params).unwrap();
            assert_eq!(page.pagination_id, first.pagination_id);
            assert_eq!(page.pagination_consistency.as_deref(), Some("best_effort"));
            assert!(serde_json::to_vec(&page).unwrap().len() <= params.max_bytes as usize);
            for entry in &page.directory_entries {
                assert!(seen.insert(entry.display_name.clone()));
            }
            assert_eq!(page.truncated, page.next_cursor.is_some());
            next = page.next_cursor;
            pages += 1;
            assert!(pages < 30);
        }
        assert_eq!(seen.len(), 310);
        params.cursor = None;
        params.max_bytes = 2048;
        let small_first = inspect(&params).unwrap();
        assert!(small_first.directory_entries.len() < 23);
        assert!(small_first.next_cursor.is_some());
        let first_names = small_first
            .directory_entries
            .iter()
            .map(|entry| entry.display_name.clone())
            .collect::<std::collections::HashSet<_>>();
        params.cursor = small_first.next_cursor;
        let small_second = inspect(&params).unwrap();
        assert!(
            small_second
                .directory_entries
                .iter()
                .all(|entry| !first_names.contains(&entry.display_name))
        );
        assert_eq!(small_second.pagination_id, small_first.pagination_id);
        params.max_bytes = 32 * 1024;
        params.cursor = Some(initial_cursor);
        assert_eq!(
            inspect(&params).unwrap_err().kind,
            AgentErrorKind::InvalidInput
        );
        params.cursor = None;
        let new_first = inspect(&params).unwrap();
        params.cursor = new_first.next_cursor;
        reset_worker_incarnation();
        assert_eq!(
            inspect(&params).unwrap_err().kind,
            AgentErrorKind::InvalidInput
        );
    }

    #[cfg(windows)]
    #[test]
    fn parent_junction_replacement_cannot_rebind_a_selected_file() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let parent = temp.path().join("selected-parent");
        let retained = temp.path().join("retained-parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("selected.txt"), b"approved bytes").unwrap();
        std::fs::write(outside.path().join("selected.txt"), b"outside bytes").unwrap();
        reset_worker_incarnation();
        let selected = issue(&parent.join("selected.txt")).unwrap();

        std::fs::rename(&parent, &retained).unwrap();
        create_junction(&parent, outside.path());
        let error = read_text(&FileContentReadParams::for_file(
            selected,
            MAX_TEXT_READ_OUTPUT_BYTES,
            TextReadSelection::Whole,
        ))
        .expect_err("the stored path must not rebind through a replacement junction");
        assert!(matches!(
            error.kind,
            AgentErrorKind::InvalidInput | AgentErrorKind::PermissionDenied
        ));
        assert!(!error.message.contains("outside bytes"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_parent_replacement_cannot_rebind_a_selected_file() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("selected-parent");
        let retained = temp.path().join("retained-parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("selected.txt"), b"approved bytes").unwrap();
        reset_worker_incarnation();
        let selected = issue(&parent.join("selected.txt")).unwrap();

        std::fs::rename(&parent, &retained).unwrap();
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("selected.txt"), b"replacement bytes").unwrap();
        let error = read_text(&FileContentReadParams::for_file(
            selected,
            MAX_TEXT_READ_OUTPUT_BYTES,
            TextReadSelection::Whole,
        ))
        .expect_err("the stored path must not rebind through a replacement parent");
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        assert!(!error.message.contains("replacement bytes"));
    }

    #[cfg(windows)]
    #[test]
    fn retained_read_handle_excludes_concurrent_writers() {
        use std::os::windows::fs::OpenOptionsExt;

        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selected.txt");
        std::fs::write(&path, b"stable bytes").unwrap();
        let opened = open_verified_for_read(&path).unwrap();
        let concurrent_write = OpenOptions::new()
            .write(true)
            .share_mode(
                (windows::Win32::Storage::FileSystem::FILE_SHARE_READ
                    | windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE
                    | windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE)
                    .0,
            )
            .open(&path);
        assert!(
            concurrent_write.is_err(),
            "a bounded read handle must prevent in-place mutation during the snapshot"
        );
        drop(opened);
        assert!(OpenOptions::new().write(true).open(&path).is_ok());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn selected_directory_filters_extensions_sizes_and_times_at_the_edge() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"alpha").unwrap();
        std::fs::write(temp.path().join("B.CSV"), b"x,y").unwrap();
        std::fs::write(temp.path().join("c.csv"), b"0123456789").unwrap();
        std::fs::create_dir(temp.path().join("nested.csv")).unwrap();
        reset_worker_incarnation();
        let directory = issue(temp.path()).unwrap();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![directory.clone()],
            max_entries: 256,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![".csv".into()],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: Some(4),
            max_file_bytes: Some(16),
            modified_after: Some(desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24),
            )),
            modified_before: Some(desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24),
            )),
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(output.directory_entries.len(), 1);
        assert_eq!(output.directory_entries[0].display_name, "c.csv");
        assert!(!output.directory_entries[0].is_directory);
        assert_eq!(output.directory_entries[0].byte_len, Some(10));
        assert!(!output.truncated);

        for (extensions, minimum, maximum, after) in [
            (vec!["csv".into()], None, None, None),
            (vec![], Some(2), Some(1), None),
            (vec![], None, None, Some("not-a-time".into())),
        ] {
            let error = inspect(&FileMetadataInspectParams {
                roots: vec![directory.clone()],
                max_entries: 256,
                max_bytes: 64 * 1024,
                enumerate_directories: true,
                file_extensions: extensions,
                query: None,
                paginate: false,
                cursor: None,
                min_file_bytes: minimum,
                max_file_bytes: maximum,
                modified_after: after,
                modified_before: None,
                relative_path: None,
                max_depth: None,
                include_ignored_dirs: false,
            })
            .unwrap_err();
            assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        }
        for name in ["", "[", "bad\nname", "bad\rname", "bad\0name"] {
            let error = inspect(&FileMetadataInspectParams {
                roots: vec![directory.clone()],
                max_entries: 256,
                max_bytes: 64 * 1024,
                enumerate_directories: true,
                file_extensions: vec![],
                query: Some(desk_agent_protocol::computer_use::DirectoryQuery {
                    query: name.into(),
                    regex: true,
                    case_sensitive: true,
                    query_target: Default::default(),
                }),
                paginate: false,
                cursor: None,
                min_file_bytes: None,
                max_file_bytes: None,
                modified_after: None,
                modified_before: None,
                relative_path: None,
                max_depth: None,
                include_ignored_dirs: false,
            })
            .unwrap_err();
            assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn text_reads_refuse_credential_files_and_private_key_content() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        let write = |relative: &str, content: &str| {
            let path = temp.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            issue(&path).unwrap()
        };
        let read = |file: &ObjectRef, selection: TextReadSelection| {
            read_text(&FileContentReadParams::for_file(
                file.clone(),
                32 * 1024,
                selection,
            ))
        };
        let selections = || {
            [
                TextReadSelection::Whole,
                TextReadSelection::Lines {
                    start_line: 2,
                    max_lines: Some(1),
                },
                TextReadSelection::Bytes { start_byte: 4 },
                TextReadSelection::Search {
                    query: "a".into(),
                    regex: true,
                    case_sensitive: false,
                    context_lines: 0,
                    max_matches: 4,
                },
            ]
        };
        let pem = "notes\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n";
        for (file, kind) in [
            (
                write(".ssh/id_ed25519", "a key\nanother line\n"),
                "ssh_private_key",
            ),
            (
                write(
                    ".aws/credentials",
                    "[default]\naws_secret_access_key = abc\n",
                ),
                "aws_credentials",
            ),
            (write("app/.env", "API_TOKEN=abc\nNAME=app\n"), "env_file"),
            (write("app/.env.notes.txt", "a note\nanother\n"), "env_file"),
            (write("notes.txt", pem), "private_key"),
        ] {
            for selection in selections() {
                let error = read(&file, selection).unwrap_err();
                assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
                assert!(!error.retryable);
                assert_eq!(
                    error.message,
                    format!("content of credential files is not provided to the AI ({kind})")
                );
            }
        }
        for (file, content) in [
            (
                write(".ssh/id_ed25519.pub", "ssh-ed25519 AAAA alice\n"),
                "ssh-ed25519 AAAA alice\n",
            ),
            (write("app/.env.example", "API_TOKEN=\n"), "API_TOKEN=\n"),
            (write("plain.txt", "plain text\n"), "plain text\n"),
        ] {
            assert_eq!(
                read(&file, TextReadSelection::Whole).unwrap().content_utf8,
                content
            );
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn selected_text_read_uses_verified_handle_and_rejects_non_text_or_replacement() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("selected.txt");
        std::fs::write(&path, "hello, 世界").unwrap();
        reset_worker_incarnation();
        let selected = issue(&path).unwrap();
        let output = read_text(&FileContentReadParams::for_file(
            selected.clone(),
            32 * 1024,
            TextReadSelection::Whole,
        ))
        .unwrap();
        assert_eq!(output.display_name, "selected.txt");
        assert_eq!(output.content_utf8, "hello, 世界");
        assert_eq!(output.byte_len, 13);
        assert_eq!(
            output.sha256,
            format!("{:x}", Sha256::digest("hello, 世界"))
        );

        #[cfg(windows)]
        {
            let alias = temp.path().join("alias.txt");
            std::fs::hard_link(&path, &alias).unwrap();
            assert!(
                read_text(&FileContentReadParams::for_file(
                    selected.clone(),
                    32 * 1024,
                    TextReadSelection::Whole,
                ))
                .is_err()
            );
            std::fs::remove_file(alias).unwrap();
            assert!(
                read_text(&FileContentReadParams::for_file(
                    selected.clone(),
                    32 * 1024,
                    TextReadSelection::Whole,
                ))
                .is_ok()
            );
        }

        let binary_path = temp.path().join("binary.bin");
        std::fs::write(&binary_path, [0xff, 0xfe, 0x00]).unwrap();
        let binary = issue(&binary_path).unwrap();
        assert!(
            read_text(&FileContentReadParams::for_file(
                binary,
                32 * 1024,
                TextReadSelection::Whole,
            ))
            .is_err()
        );

        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        let error = read_text(&FileContentReadParams::for_file(
            selected,
            32 * 1024,
            TextReadSelection::Whole,
        ))
        .unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn replaced_directory_identity_is_rejected() {
        let _guard = file_store_test_lock();
        let selected = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        let directory = issue(selected.path()).unwrap();
        std::fs::rename(selected.path(), other.path().join("moved")).unwrap();
        std::fs::create_dir(selected.path()).unwrap();
        let error = create_text_artifact(&directory, "denied.txt", "no").unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        assert!(!selected.path().join("denied.txt").exists());
        assert!(!other.path().join("moved/denied.txt").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_file_references_and_directory_enumeration_reject_symbolic_links() {
        use std::os::unix::fs::symlink;

        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"outside").unwrap();
        symlink(
            outside.path().join("secret.txt"),
            temp.path().join("linked.txt"),
        )
        .unwrap();
        reset_worker_incarnation();
        assert!(issue(&temp.path().join("linked.txt")).is_err());

        let output = inspect(&FileMetadataInspectParams {
            roots: vec![issue(temp.path()).unwrap()],
            max_entries: 256,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert!(output.directory_entries.is_empty());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn spreadsheet_directory_expansion_reads_only_supported_direct_children() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.csv"), b"a,b\n1,2\n").unwrap();
        std::fs::write(temp.path().join("b.tsv"), b"a\tb\n3\t4\n").unwrap();
        std::fs::write(temp.path().join("ignored.txt"), b"ignore").unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        std::fs::write(temp.path().join("nested").join("hidden.csv"), b"hidden").unwrap();
        reset_worker_incarnation();

        let (files, truncated) =
            read_verified_spreadsheet_inputs(&[issue(temp.path()).unwrap()], 8, 64 * 1024).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.display_name.as_str())
                .collect::<Vec<_>>(),
            ["a.csv", "b.tsv"]
        );
        assert!(!truncated);
        assert_eq!(files[0].bytes, b"a,b\n1,2\n");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_directory_enumeration_skips_fifo_without_blocking() {
        use std::ffi::CString;
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("pipe.fifo");
        let fifo_c = CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        std::fs::write(temp.path().join("regular.txt"), b"ok").unwrap();
        reset_worker_incarnation();
        let dir = issue(temp.path()).unwrap();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![dir],
            max_entries: 16,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(output.directory_entries.len(), 1);
        assert_eq!(output.directory_entries[0].display_name, "regular.txt");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_directory_enumeration_lists_unreadable_subdir_and_file_without_opening_dir() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let blocked_dir = temp.path().join("protected_dir");
        let blocked_file = temp.path().join("unreadable.txt");
        let ok_file = temp.path().join("ok.txt");
        std::fs::create_dir(&blocked_dir).unwrap();
        std::fs::write(&blocked_file, b"secret").unwrap();
        std::fs::write(&ok_file, b"ok").unwrap();

        struct ResetModes(Vec<std::path::PathBuf>);
        impl Drop for ResetModes {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let _reset = ResetModes(vec![blocked_dir.clone(), blocked_file.clone()]);
        std::fs::set_permissions(&blocked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&blocked_file, std::fs::Permissions::from_mode(0o000)).unwrap();

        reset_worker_incarnation();
        let dir = issue(temp.path()).unwrap();
        let output = inspect(&FileMetadataInspectParams {
            roots: vec![dir],
            max_entries: 16,
            max_bytes: 64 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: None,
            include_ignored_dirs: false,
        })
        .unwrap();

        let by_name: std::collections::HashMap<_, _> = output
            .directory_entries
            .iter()
            .map(|entry| (entry.display_name.as_str(), entry))
            .collect();
        assert_eq!(by_name.len(), 3, "{output:?}");

        let dir_entry = by_name["protected_dir"];
        assert!(dir_entry.is_directory);
        assert!(dir_entry.object_ref.is_none());

        let ok_entry = by_name["ok.txt"];
        assert!(!ok_entry.is_directory);
        assert!(ok_entry.object_ref.is_some());

        let unreadable_entry = by_name["unreadable.txt"];
        assert!(!unreadable_entry.is_directory);
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                unreadable_entry.object_ref.is_none(),
                "unreadable file should still be listed without object_ref: {unreadable_entry:?}"
            );
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn programmatic_file_selection_measures_single_query_before_search_then_ranges() {
        use desk_agent_protocol::computer_use::TextLineRange;
        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        let registry = tempfile::tempdir().unwrap();
        reset_worker_incarnation();
        configure_durable_artifact_store(Some(registry.path()));
        let path = "one.rs";
        let source = (1..=160)
            .map(|n| match n {
                30 | 120 => "fn target() {}\n".to_string(),
                10 | 100 => format!("caller {n}\n"),
                _ => format!("line {n}\n"),
            })
            .collect::<String>();
        let file = root.path().join(path);
        std::fs::write(&file, &source).unwrap();
        let directory = resolve_directory(root.path().to_str().unwrap())
            .unwrap()
            .directory;
        let read = |selection| {
            read_text(&FileContentReadParams::for_directory_relative(
                directory.clone(),
                path.into(),
                8192,
                selection,
            ))
            .unwrap()
        };
        let query = "^fn target";
        let single = read(TextReadSelection::Search {
            query: query.into(),
            regex: true,
            case_sensitive: true,
            context_lines: 10,
            max_matches: 3,
        });
        assert!(!single.truncated);
        assert_eq!(single.matches.len(), 2);
        assert!(
            single
                .matches
                .iter()
                .all(|m| m.text.contains("fn target") && !m.text.contains("caller"))
        );
        assert!(file.is_file());
        let found = search_text(&FileContentSearchParams {
            directory: directory.clone(),
            relative_path: Some(path.into()),
            query: query.into(),
            regex: true,
            case_sensitive: true,
            file_extensions: vec![],
            max_depth: 1,
            context_lines: 0,
            max_matches: 3,
            max_bytes: 8192,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert!(!found.truncated);
        assert_eq!(found.files.len(), 1);
        let one = &found.files[0];
        assert_eq!(one.relative_path, path);
        assert_eq!(
            one.matches.iter().map(|m| m.line).collect::<Vec<_>>(),
            [30, 120]
        );
        let selection = TextReadSelection::Ranges {
            ranges: one
                .matches
                .iter()
                .map(|m| TextLineRange {
                    start_line: m.line - 20,
                    end_line: m.line + 10,
                })
                .collect(),
        };
        let selected = read(selection.clone());
        assert_eq!(selected.sha256, single.sha256);
        assert_eq!(selected.segments.len(), 2);
        for (s, caller) in selected.segments.iter().zip(["caller 10", "caller 100"]) {
            assert_eq!(s.returned, Some(s.requested));
            assert!(s.text.contains(caller) && s.text.contains("fn target"));
            assert!(!s.text.contains("line 80\n"));
        }
        let bytes = |v: &FileContentReadOutput| serde_json::to_vec(v).unwrap().len();
        eprintln!(
            "programmatic_file_selection device JSON single={} search={} ranges={}",
            bytes(&single),
            serde_json::to_vec(&found).unwrap().len(),
            bytes(&selected)
        );
        std::fs::write(&file, source.replace("fn target", "fn changed")).unwrap();
        let changed = read(selection);
        assert_ne!(changed.sha256, selected.sha256);
        assert!(
            changed
                .segments
                .iter()
                .all(|s| !s.text.contains("fn target"))
        );
        configure_durable_artifact_store(None);
        reset_worker_incarnation();
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn subtree_inspect_search_and_relative_read_cover_depth_filters_credentials_and_symlinks() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("escape.txt"), b"NEEDLE outside\n").unwrap();
        std::fs::write(outside.path().join("hard.txt"), b"NEEDLE hardlink\n").unwrap();

        let root = temp.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn needle_fn() {}\nline2\n").unwrap();
        std::fs::write(root.join("src/nested/mod.rs"), "let NEEDLE_CASE = 1;\n").unwrap();
        std::fs::write(root.join("target/debug/out.txt"), "needle_in_ignored\n").unwrap();
        std::fs::write(root.join("src/.env"), "API_KEY=needle_secret\n").unwrap();
        std::fs::write(root.join(".ssh/id_ed25519"), "needle_ssh\n").unwrap();
        std::fs::write(
            root.join("src/cert.txt"),
            "-----BEGIN RSA PRIVATE KEY-----\nneedle_pem\n-----END RSA PRIVATE KEY-----\n",
        )
        .unwrap();
        std::fs::write(root.join("src/bin.dat"), b"needle\0binary").unwrap();
        let _ = std::fs::hard_link(
            outside.path().join("hard.txt"),
            root.join("src/hardlinked.txt"),
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _ = std::os::unix::fs::symlink(
                outside.path().join("escape.txt"),
                root.join("src/link.txt"),
            );
            let _ = std::os::unix::fs::symlink(outside.path(), root.join("src/link_dir"));
        }

        reset_worker_incarnation();
        let registry_dir = tempfile::tempdir().unwrap();
        let registry_file = registry_dir.path().join(DURABLE_ARTIFACT_REGISTRY_FILE);
        configure_durable_artifact_store(Some(registry_dir.path()));
        let dir_ref = resolve_directory(root.to_str().unwrap()).unwrap().directory;
        assert!(registry_file.exists());
        let reg_before = std::fs::read(&registry_file).unwrap();

        // Recursive inspect skips ignored dirs and credential files/dirs, and does not allocate object_refs.
        let tree = inspect(&FileMetadataInspectParams {
            roots: vec![dir_ref.clone()],
            max_entries: 64,
            max_bytes: 32 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: None,
            max_depth: Some(4),
            include_ignored_dirs: false,
        })
        .unwrap();
        let rel_paths: std::collections::BTreeSet<&str> = tree
            .directory_entries
            .iter()
            .filter_map(|e| e.relative_path.as_deref())
            .collect();
        assert!(rel_paths.contains("src/lib.rs"));
        assert!(rel_paths.contains("src/nested/mod.rs"));
        assert!(!rel_paths.contains("target"));
        assert!(!rel_paths.contains("target/debug/out.txt"));
        assert!(!rel_paths.contains("src/.env"));
        assert!(!rel_paths.contains(".ssh/id_ed25519"));
        assert!(
            tree.directory_entries
                .iter()
                .all(|e| e.object_ref.is_none() && e.exact_name.is_none())
        );

        // include_ignored_dirs = true surfaces target/debug/out.txt.
        let with_ignored = inspect(&FileMetadataInspectParams {
            roots: vec![dir_ref.clone()],
            max_entries: 64,
            max_bytes: 32 * 1024,
            enumerate_directories: true,
            file_extensions: vec![],
            query: None,
            paginate: false,
            cursor: None,
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            relative_path: Some("target".into()),
            max_depth: Some(3),
            include_ignored_dirs: true,
        })
        .unwrap();
        assert!(
            with_ignored
                .directory_entries
                .iter()
                .any(|e| e.relative_path.as_deref() == Some("target/debug/out.txt"))
        );

        // search_text finds code matches while skipping credentials, private keys, binary, symlinks, hardlinks.
        let search_out = search_text(&FileContentSearchParams {
            directory: dir_ref.clone(),
            relative_path: Some("src".into()),
            query: "needle".into(),
            regex: false,
            case_sensitive: false,
            file_extensions: vec![],
            max_depth: 4,
            context_lines: 0,
            max_matches: 50,
            max_bytes: 32 * 1024,
            include_ignored_dirs: false,
        })
        .unwrap();
        let match_paths: std::collections::BTreeSet<&str> = search_out
            .files
            .iter()
            .map(|group| group.relative_path.as_str())
            .collect();
        assert_eq!(
            match_paths,
            std::collections::BTreeSet::from(["src/lib.rs", "src/nested/mod.rs"])
        );
        assert!(search_out.skipped_credential_files >= 2);
        assert!(search_out.skipped_binary_or_large_files >= 1);

        // Single-file search_text_files groups multiple hits from one file into a single group,
        // rejects staging files, and returns PermissionDenied for explicit multi-hardlink targets.
        std::fs::write(
            root.join("src/nested/multi.rs"),
            "let needle_one = 1;\nlet ok = 2;\nlet needle_two = 3;\n",
        )
        .unwrap();
        let single_out = search_text(&FileContentSearchParams {
            directory: dir_ref.clone(),
            relative_path: Some("src/nested/multi.rs".into()),
            query: "needle".into(),
            regex: false,
            case_sensitive: false,
            file_extensions: vec![],
            max_depth: 1,
            context_lines: 0,
            max_matches: 10,
            max_bytes: 32 * 1024,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert_eq!(single_out.files.len(), 1);
        assert_eq!(single_out.files[0].relative_path, "src/nested/multi.rs");
        assert_eq!(single_out.files[0].matches.len(), 2);
        assert_eq!(single_out.files_matched, 1);

        let stage_name = ".lad-artifact-00000000-0000-0000-0000-000000000001";
        std::fs::write(root.join("src").join(stage_name), "needle").unwrap();
        assert_eq!(
            search_text(&FileContentSearchParams {
                directory: dir_ref.clone(),
                relative_path: Some(format!("src/{stage_name}")),
                query: "needle".into(),
                regex: false,
                case_sensitive: false,
                file_extensions: vec![],
                max_depth: 1,
                context_lines: 0,
                max_matches: 10,
                max_bytes: 32 * 1024,
                include_ignored_dirs: false,
            })
            .unwrap_err()
            .kind,
            AgentErrorKind::InvalidInput
        );
        assert_eq!(
            search_text(&FileContentSearchParams {
                directory: dir_ref.clone(),
                relative_path: Some("src/hardlinked.txt".into()),
                query: "needle".into(),
                regex: false,
                case_sensitive: false,
                file_extensions: vec![],
                max_depth: 1,
                context_lines: 0,
                max_matches: 10,
                max_bytes: 32 * 1024,
                include_ignored_dirs: false,
            })
            .unwrap_err()
            .kind,
            AgentErrorKind::PermissionDenied
        );

        // read_text via { directory, relative_path } works and returns ephemeral handle without altering durable registry.
        let read_out = read_text(&FileContentReadParams::for_directory_relative(
            dir_ref.clone(),
            "src/nested/mod.rs".into(),
            MAX_TEXT_READ_OUTPUT_BYTES,
            TextReadSelection::Whole,
        ))
        .unwrap();
        assert_eq!(read_out.relative_path.as_deref(), Some("src/nested/mod.rs"));
        assert!(read_out.content_utf8.contains("NEEDLE_CASE"));
        let reg_after = std::fs::read(&registry_file).unwrap();
        assert_eq!(
            reg_before, reg_after,
            "ephemeral read must not rewrite durable registry"
        );

        // Follow-up paging using returned ephemeral handle works.
        let paged = read_text(&FileContentReadParams::for_file(
            read_out.file,
            MAX_TEXT_READ_OUTPUT_BYTES,
            TextReadSelection::Lines {
                start_line: 1,
                max_lines: Some(1),
            },
        ))
        .unwrap();
        assert!(paged.content_utf8.contains("NEEDLE_CASE"));

        // Direct credential, PEM key, symlink, hardlink, and .. traversal are denied.
        for blocked in [
            "src/.env",
            ".ssh/id_ed25519",
            "src/cert.txt",
            "src/hardlinked.txt",
            "../outside",
        ] {
            let err = read_text(&FileContentReadParams::for_directory_relative(
                dir_ref.clone(),
                blocked.into(),
                MAX_TEXT_READ_OUTPUT_BYTES,
                TextReadSelection::Whole,
            ))
            .unwrap_err();
            assert!(
                !err.message.contains("output ceiling"),
                "{blocked} should be rejected for security, not budget: {err:?}"
            );
        }
        assert!(
            read_text(&FileContentReadParams::for_directory_relative(
                dir_ref.clone(),
                "src/nested/mod.rs".into(),
                MAX_TEXT_READ_OUTPUT_BYTES + 1,
                TextReadSelection::Whole,
            ))
            .unwrap_err()
            .message
            .contains("32 KiB output ceiling")
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        for sym in ["src/link.txt", "src/link_dir"] {
            let err = read_text(&FileContentReadParams::for_directory_relative(
                dir_ref.clone(),
                sym.into(),
                MAX_TEXT_READ_OUTPUT_BYTES,
                TextReadSelection::Whole,
            ))
            .unwrap_err();
            assert!(
                !err.message.contains("output ceiling"),
                "{sym} symlink should be rejected for security, not budget: {err:?}"
            );
        }
        configure_durable_artifact_store(None);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn inspect_and_search_byte_caps_include_outer_operation_wrapper() {
        let _guard = file_store_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested_subdir");
        std::fs::create_dir_all(&nested).unwrap();
        for idx in 0..160 {
            let name = format!(
                "file_{idx:03}_{}.txt",
                "segment_padding_for_byte_budget".repeat(2)
            );
            std::fs::write(
                nested.join(&name),
                format!("match_needle_line_{}\n", "x".repeat(220)),
            )
            .unwrap();
        }
        reset_worker_incarnation();
        let registry_dir = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry_dir.path()));
        let dir_ref = resolve_directory(dir.path().to_str().unwrap())
            .unwrap()
            .directory;

        let flat = inspect(&FileMetadataInspectParams {
            roots: vec![dir_ref.clone()],
            enumerate_directories: true,
            query: None,
            max_entries: 256,
            max_bytes: 32 * 1024,
            paginate: false,
            cursor: None,
            file_extensions: vec![],
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            max_depth: None,
            relative_path: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        let flat_wire = serde_json::to_vec(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(flat.clone()),
        ))
        .unwrap();
        assert!(
            flat_wire.len() <= 32 * 1024,
            "flat wire={}",
            flat_wire.len()
        );

        let subtree = inspect(&FileMetadataInspectParams {
            roots: vec![dir_ref.clone()],
            enumerate_directories: true,
            query: None,
            max_entries: 256,
            max_bytes: 32 * 1024,
            paginate: false,
            cursor: None,
            file_extensions: vec![],
            min_file_bytes: None,
            max_file_bytes: None,
            modified_after: None,
            modified_before: None,
            max_depth: Some(2),
            relative_path: None,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert!(subtree.truncated);
        let subtree_wire = serde_json::to_vec(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(subtree.clone()),
        ))
        .unwrap();
        assert!(
            subtree_wire.len() <= 32 * 1024,
            "subtree wire={}",
            subtree_wire.len()
        );
        assert!(
            subtree_wire.len()
                <= search::encoded_inspect_len(&subtree.entries, &subtree.directory_entries)
                    .unwrap()
        );

        let search_out = search_text(&FileContentSearchParams {
            directory: dir_ref,
            relative_path: None,
            query: "match_needle".into(),
            regex: false,
            case_sensitive: false,
            file_extensions: vec![],
            max_depth: 3,
            context_lines: 0,
            max_matches: 200,
            max_bytes: 32 * 1024,
            include_ignored_dirs: false,
        })
        .unwrap();
        assert!(search_out.truncated);
        assert_eq!(search_out.truncation_reason.as_deref(), Some("max_bytes"));
        let search_wire = serde_json::to_vec(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileContentSearch(search_out),
        ))
        .unwrap();
        assert!(
            search_wire.len() <= 32 * 1024,
            "search wire={}",
            search_wire.len()
        );
        configure_durable_artifact_store(None);
    }

    #[tokio::test]
    // Serializes the process-global artifact store root across parallel test threads.
    #[allow(clippy::await_holding_lock)]
    async fn agent_session_resolve_verifies_existing_regular_files_without_creating_dirs() {
        let _guard = file_store_test_lock();
        let registry = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry.path()));
        let root_tmp = tempfile::tempdir().unwrap();
        let root_str = root_tmp.path().to_string_lossy().into_owned();
        let session_key = "chat-fedcba9876543210";
        let unavailable = desk_utils::error::DeskErrorCode::AI_DEVICE_UPLOAD_UNAVAILABLE.code();

        // Missing session directory fails without creating anything.
        let missing = resolve_directory_request_with_root(
            FileDirectoryResolveParams::AgentSession {
                session_key: session_key.into(),
                expected_files: vec!["report.csv".into()],
            },
            Some(root_str.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(missing.error_code, Some(unavailable));
        assert!(!root_tmp.path().join(session_key).exists());

        // Populate session directory with a regular file, a subdirectory, and (on Unix) a symlink.
        let session_dir = root_tmp.path().join(session_key);
        std::fs::create_dir(&session_dir).unwrap();
        std::fs::write(session_dir.join("report.csv"), b"hello world").unwrap();
        std::fs::create_dir(session_dir.join("subdir")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(session_dir.join("report.csv"), session_dir.join("link.csv"))
            .unwrap();

        let resolved = resolve_directory_request_with_root(
            FileDirectoryResolveParams::AgentSession {
                session_key: session_key.into(),
                expected_files: vec!["report.csv".into()],
            },
            Some(root_str.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            PathBuf::from(&resolved.canonical_path),
            std::fs::canonicalize(&session_dir).unwrap()
        );
        assert_eq!(
            resolved.verified_files,
            vec![VerifiedSessionFile {
                file_name: "report.csv".into(),
                size_bytes: 11,
            }]
        );

        let mut bad_files = vec!["missing.bin", "subdir", "../escape"];
        #[cfg(unix)]
        bad_files.push("link.csv");
        for bad in bad_files {
            let err = resolve_directory_request_with_root(
                FileDirectoryResolveParams::AgentSession {
                    session_key: session_key.into(),
                    expected_files: vec![bad.into()],
                },
                Some(root_str.clone()),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.error_code,
                Some(unavailable),
                "expected AI_DEVICE_UPLOAD_UNAVAILABLE for {bad}"
            );
        }
        configure_durable_artifact_store(None);
    }
}
