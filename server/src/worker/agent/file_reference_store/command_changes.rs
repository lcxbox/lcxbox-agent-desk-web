//! Directories of command snapshots and the restore of command changes.
//!
//! A snapshot root is opened without following its final component: a granted
//! directory through its device-issued reference (whose identity must still
//! match), a working directory by its canonical path, which is then issued as
//! a durable directory reference so that a later restore can target it.
//!
//! A batch restore runs under one held vault lock:
//! 1. the record's protected targets under the dispatched roots are matched
//!    with the action's entries and the current content of each file is
//!    compared with the state the change produced (a mismatch is a conflict);
//! 2. the matching files are backed up into a new `CommandRestore` record,
//!    which moves to `CommitIntent` before the first write;
//! 3. each file is written through the platform module, which checks the
//!    expected state again right before its change;
//! 4. the per-file results finish the record, and quota is settled.
use super::text_recovery_context::{RecoveryContext, digest, directory_identity, now_ms};
use super::*;
use desk_agent_protocol::computer_use::FilePatchAction;
use desk_agent_protocol::exec::{
    CommandChangeRestoreOutcome as Outcome, ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot,
    ExecFileChanges, ExecSnapshotOutcome, ExecSnapshotRoot, ExecSnapshotSkipReason,
    RestoreChangeEntry, RestoreChangeResult, RestoreChangesOutput,
};
use desk_file_recovery::{
    ChangeKind, ChangeState, RestoreFile, RestoreRequest, RestoreSettlement, RestoreTarget,
};

#[cfg(unix)]
#[path = "command_changes_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "command_changes_windows.rs"]
mod platform;

/// Compare parent and descendant grants without persisting their paths.
pub(crate) fn ancestor_ids(path: &Path) -> Option<Vec<String>> {
    path.ancestors()
        .skip(1)
        .map(|path| {
            platform::open_directory(path)
                .ok()
                .map(|d| directory_identity(&d.identity))
        })
        .collect()
}

/// A snapshot root opened without following its final component.
pub(crate) struct CommandDirectory {
    pub handle: File,
    /// Canonical path, for the protected-root check.
    pub path: PathBuf,
    /// The identity a snapshot records and a restore compares.
    pub identity: String,
    /// The device-issued reference a restore of this root targets.
    pub reference: ObjectRef,
}

fn unavailable(message: &str) -> AgentError {
    error(AgentErrorKind::InvalidInput, message, false)
}

/// Open the directory a sealed snapshot root names.
pub(crate) fn open_snapshot_root(root: &ExecSnapshotRoot) -> Result<CommandDirectory, AgentError> {
    match root {
        ExecSnapshotRoot::Grant { directory, .. } => open_reference(directory),
        ExecSnapshotRoot::Cwd { path } => open_working_directory(path),
    }
}

/// Reopen a device-issued directory reference and check that the directory
/// still has the identity it was issued for.
pub(crate) fn open_reference(reference: &ObjectRef) -> Result<CommandDirectory, AgentError> {
    if reference.object_kind != ObjectKind::Directory {
        return Err(unavailable("command changes require a directory reference"));
    }
    let stored = resolve(reference)?;
    let opened = platform::open_directory(&stored.path)?;
    if !opened.metadata.is_dir() || opened.identity != stored.identity {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "the directory was replaced after it was selected",
            false,
        ));
    }
    Ok(CommandDirectory {
        handle: opened.handle,
        path: stored.path,
        identity: directory_identity(&opened.identity),
        reference: reference.clone(),
    })
}

/// Open a command's working directory by its canonical path and issue (or
/// reuse) a durable reference for it.
fn open_working_directory(candidate: &str) -> Result<CommandDirectory, AgentError> {
    let path = Path::new(candidate);
    if candidate.is_empty()
        || candidate.len() > 4096
        || candidate.chars().any(char::is_control)
        || !path.is_absolute()
    {
        return Err(unavailable(
            "the working directory must be a bounded absolute path",
        ));
    }
    // The command itself resolves links in its working directory; the
    // snapshot covers the directory it actually runs in.
    let canonical = std::fs::canonicalize(path)
        .map_err(|cause| io_error("resolve the working directory", cause))?;
    let opened = platform::open_directory(&canonical)?;
    if !opened.metadata.is_dir() {
        return Err(unavailable("the working directory is not a directory"));
    }
    let reference = issue_command_directory(&canonical, &opened.identity)?;
    Ok(CommandDirectory {
        handle: opened.handle,
        path: canonical,
        identity: directory_identity(&opened.identity),
        reference,
    })
}

/// A durable reference to `path`, reusing one already issued for the same
/// directory so that repeated commands in one directory do not grow the store.
fn issue_command_directory(path: &Path, identity: &FileIdentity) -> Result<ObjectRef, AgentError> {
    {
        let state = store().lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "file reference store is unavailable",
                true,
            )
        })?;
        if let Some((token, stored)) = state.objects.iter().find(|(_, stored)| {
            stored.durable_artifact
                && stored.object_kind == ObjectKind::Directory
                && stored.path == path
                && stored.identity == *identity
        }) {
            return Ok(ObjectRef {
                token: token.clone(),
                snapshot_id: stored.snapshot_id.clone(),
                object_kind: ObjectKind::Directory,
                expires_at: String::new(),
            });
        }
    }
    let reference = issue_with_lifetime(path, DURABLE_ARTIFACT_REF_TTL_SECS, true)?;
    if resolve(&reference)?.identity != *identity {
        return Err(unavailable(
            "the working directory changed while it was opened",
        ));
    }
    Ok(reference)
}

/// Outcome of one file write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Applied {
    Done,
    /// The file is no longer in the state the change produced.
    Conflict,
    /// Nothing was changed.
    NotStarted,
    /// The change may or may not have happened.
    #[cfg_attr(
        not(windows),
        allow(
            dead_code,
            reason = "only the two-step Windows replacement can stop in between"
        )
    )]
    Unknown,
}

/// One entry that matched its recorded target.
struct Matched<'a> {
    position: usize,
    root: usize,
    entry: &'a RestoreChangeEntry,
    target: RestoreTarget,
    identity: Option<FileIdentity>,
    metadata_digest: Option<String>,
    inverse_recreation: Option<desk_agent_protocol::exec::Recreation>,
    size_bytes: u64,
}

impl Matched<'_> {
    fn reopen(&self, root: &platform::Root) -> std::io::Result<Option<ObservedFile>> {
        let current = platform::read(root, &self.entry.rel_path)?;
        if current.as_ref().map(|f| &f.identity) != self.identity.as_ref()
            || current.as_ref().map(|f| digest(&f.bytes)).as_deref() != self.entry.expected_sha256()
            || current
                .as_ref()
                .and_then(|f| f.metadata.as_deref())
                .map(digest)
                != self.metadata_digest
        {
            return Err(std::io::Error::other(
                "restore target changed during preparation",
            ));
        }
        Ok(current)
    }
}

struct Publication<'a> {
    stage: &'a str,
    vault: &'a mut desk_file_recovery::LockedVault,
    scope: &'a desk_file_recovery::Scope,
    id: &'a str,
    member: usize,
    authorize: &'a dyn Fn() -> Result<(), AgentError>,
}
struct ObservedFile {
    bytes: Vec<u8>,
    identity: FileIdentity,
    metadata: Option<Vec<u8>>,
}

fn recreation_for(metadata: Option<&[u8]>) -> desk_agent_protocol::exec::Recreation {
    metadata
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .as_ref()
        .map(crate::worker::exec_snapshot::recreation)
        .unwrap_or(desk_agent_protocol::exec::Recreation::MissingAttributes)
}

fn change_kind(kind: ExecFileChangeKind) -> ChangeKind {
    match kind {
        ExecFileChangeKind::Added => ChangeKind::Added,
        ExecFileChangeKind::Modified => ChangeKind::Modified,
        ExecFileChangeKind::Deleted => ChangeKind::Deleted,
    }
}

fn unchanged(results: Vec<RestoreChangeResult>, started: u64) -> RestoreChangesOutput {
    RestoreChangesOutput {
        results,
        file_changes: ExecFileChanges {
            snapshot: ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable),
            recovery_id: None,
            started_at_unix_ms: started,
            finished_at_unix_ms: now_ms().max(started),
            roots: Vec::new(),
            changes: Vec::new(),
            truncated: false,
        },
    }
}

/// An inline text record uses its platform's native ACL-preserving transaction and crash cleanup.
fn restore_text(
    context: &RecoveryContext,
    recovery_id: &str,
    entry: &RestoreChangeEntry,
    directory: &Path,
    started: u64,
    commit_guard: impl Fn() -> Result<(), AgentError>,
) -> RestoreChangesOutput {
    use super::text_recovery_context::{TextIntent, TextMutation, TextTarget};
    let result = |outcome| RestoreChangeResult {
        root: entry.root.clone(),
        authorization_source: entry.authorization_source,
        rel_path: entry.rel_path.clone(),
        outcome,
    };
    let target = match &entry.overwrite {
        Some(read) => {
            if !resolve(&read.file)
                .is_ok_and(|stored| stored.path == directory.join(&entry.rel_path))
            {
                return unchanged(vec![result(Outcome::Conflict)], started);
            }
            TextTarget::Reference(&read.file)
        }
        None => TextTarget::Name(&entry.rel_path),
    };
    let mutation = TextMutation {
        directory: &entry.target,
        target,
        expected_sha256: entry.expected_sha256(),
        intent: TextIntent::Restore { recovery_id },
    };
    let receipt = match super::text_mutation::mutate(mutation, context, &commit_guard) {
        Ok(receipt) => receipt,
        Err(error) => {
            let outcome = if error.kind == AgentErrorKind::VersionConflict {
                Outcome::Conflict
            } else {
                Outcome::Failed
            };
            return unchanged(vec![result(outcome)], started);
        }
    };
    let (outcome, changes) = if receipt.verified {
        (
            Outcome::Restored,
            vec![ExecFileChange {
                recreation: None,
                root: 0,
                path: entry.rel_path.clone(),
                kind: entry.inverse_kind(),
                before_sha256: receipt.original_sha256,
                after_sha256: receipt.updated_sha256,
                size_bytes: receipt
                    .updated_size_bytes
                    .unwrap_or(receipt.original_size_bytes),
                protected: true,
            }],
        )
    } else {
        (Outcome::OutcomeUnknown, Vec::new())
    };
    RestoreChangesOutput {
        results: vec![result(outcome)],
        file_changes: ExecFileChanges {
            snapshot: ExecSnapshotOutcome::Taken,
            recovery_id: Some(receipt.recovery.recovery_id),
            started_at_unix_ms: started,
            finished_at_unix_ms: now_ms().max(started),
            roots: vec![ExecFileChangeRoot {
                root: entry.root.clone(),
                directory: entry.target.clone(),
            }],
            changes,
            truncated: false,
        },
    }
}

/// Restore exactly the dispatched entries, under one vault lock.
// Keep the synchronous restore frame measurable independently of the writer closure.
#[inline(never)]
pub(crate) fn restore(
    target: &ObjectRef,
    action: &FilePatchAction,
    context: &RecoveryContext,
    commit_guard: impl Fn() -> Result<(), AgentError>,
) -> Result<RestoreChangesOutput, AgentError> {
    action
        .validate_restore_changes()
        .map_err(|_| unavailable("invalid restore entries"))?;
    let FilePatchAction::RestoreChanges {
        recovery_id,
        entries,
    } = action
    else {
        return Err(unavailable("restore action required"));
    };
    if &entries[0].target != target {
        return Err(unavailable("incorrect restore dispatch target"));
    }
    let started_at = now_ms();
    let mut vault = context.open_vault()?;
    let targets = vault
        .restore_targets(
            &context.scope,
            &context.conversation_id,
            recovery_id,
            None,
            started_at,
        )
        .map_err(|cause| io_error("read protected restore targets", cause))?;
    let mut results: Vec<_> = entries
        .iter()
        .map(|entry| RestoreChangeResult {
            root: entry.root.clone(),
            authorization_source: entry.authorization_source,
            rel_path: entry.rel_path.clone(),
            outcome: Outcome::Failed,
        })
        .collect();
    let text_record = vault
        .record(&context.scope, recovery_id)
        .is_some_and(|record| record.snapshot.is_none());
    if text_record && entries.len() != 1 {
        return Err(unavailable("a text record contains one target"));
    }
    let mut roots: Vec<ExecFileChangeRoot> = Vec::new();
    let mut opened = Vec::new();
    let mut matched = Vec::new();
    let mut selections = Vec::new();
    for (position, entry) in entries.iter().enumerate() {
        let root = roots
            .iter()
            .position(|r| r.root == entry.root)
            .unwrap_or_else(|| {
                roots.push(ExecFileChangeRoot {
                    root: entry.root.clone(),
                    directory: entry.target.clone(),
                });
                opened.push(
                    open_reference(&entry.target)
                        .and_then(|dir| Ok((platform::open_root(&dir)?, dir)))
                        .ok(),
                );
                roots.len() - 1
            });
        let Some((handle, directory)) = &opened[root] else {
            continue;
        };
        let Some(target) = targets
            .iter()
            .find(|target| {
                target.directory_identity == directory.identity
                    && target.path == entry.rel_path
                    && target.kind == change_kind(entry.kind)
                    && (target.expected_sha256 == entry.after_sha256
                        || target.requires_overwrite && entry.after_sha256.is_none())
                    && target.restored_sha256 == entry.before_sha256
                    && (!target.requires_overwrite
                        || entry.overwrite.is_some()
                        || target.kind == ChangeKind::Deleted)
            })
            .cloned()
        else {
            continue;
        };
        if text_record {
            // The native writer acquires the vault lock for its own metadata-preserving transaction.
            drop(vault);
            return Ok(restore_text(
                context,
                recovery_id,
                entry,
                &directory.path,
                started_at,
                commit_guard,
            ));
        }
        let current = match platform::read(handle, &entry.rel_path) {
            Ok(value) => value,
            Err(_) => {
                results[position].outcome = Outcome::Conflict;
                continue;
            }
        };
        if current.as_ref().map(|v| digest(&v.bytes)).as_deref() != entry.expected_sha256() {
            results[position].outcome = Outcome::Conflict;
            continue;
        }
        if let Some(overwrite) = &entry.overwrite {
            let reference = resolve(&overwrite.file).ok().filter(|stored| {
                stored.path == directory.path.join(&entry.rel_path)
                    && current
                        .as_ref()
                        .is_some_and(|file| file.identity == stored.identity)
            });
            let Some(_) = reference else {
                results[position].outcome = Outcome::Conflict;
                continue;
            };
        }
        let material = match vault.entry_material(
            &context.scope,
            &context.conversation_id,
            recovery_id,
            target.index,
            started_at,
        ) {
            Ok(material) => material,
            Err(_) => continue,
        };
        if entry.inverse_kind() == ExecFileChangeKind::Added {
            let action = recreation_for(material.metadata.as_deref());
            if !action.available() || entry.recreation != Some(action) {
                results[position].outcome = Outcome::Conflict;
                continue;
            }
        }
        let metadata = current.as_ref().and_then(|v| v.metadata.as_deref());
        let before = current.as_ref().map(|v| v.bytes.as_slice());
        let restored = material.before.as_deref();
        let selection = RestoreFile {
            metadata,
            index: target.index,
            current: before,
            restored,
        }
        .select()
        .map_err(|e| io_error("prepare restore member", e))?;
        selections.push(selection);
        matched.push(Matched {
            position,
            root,
            entry,
            target,
            identity: current.as_ref().map(|v| v.identity.clone()),
            metadata_digest: metadata.map(digest),
            inverse_recreation: (entry.inverse_kind() == ExecFileChangeKind::Deleted)
                .then(|| recreation_for(metadata)),
            size_bytes: restored.or(before).map_or(0, |b| b.len() as u64),
        });
    }
    if matched.is_empty() {
        return Ok(unchanged(results, started_at));
    }
    let ranges = opened
        .iter()
        .flatten()
        .map(|(_, directory)| (directory.identity.clone(), ancestor_ids(&directory.path)))
        .collect::<Vec<_>>();
    let _writer = crate::worker::session::NativeWriter(
        crate::worker::session::DeviceWriter::enter(context.quota.as_ref(), ranges.clone(), true)
            .map_err(|e| io_error("coordinate device restore", e))?,
    );
    for (directory, ancestors) in &ranges {
        vault
            .native_writer(
                &context.scope,
                &context.conversation_id,
                context.input_seq,
                directory,
                ancestors.as_deref(),
                true,
            )
            .map_err(|e| io_error("coordinate directory restore", e))?;
    }
    let request = RestoreRequest {
        scope: context.scope.clone(),
        conversation: &context.conversation_id,
        operation: &context.operation_id,
        generation: &context.generation,
        source: recovery_id,
        files: selections,
        now_ms: now_ms(),
    };
    let begun = vault.begin_restore_streamed(
        request,
        context.execution_epoch,
        |record, bytes| match &context.quota {
            Some(quota) => quota.reserve(record, bytes),
            None if cfg!(test) => Ok(()),
            None => Err(std::io::Error::other("device backup quota is unavailable")),
        },
        |index| {
            let file = &matched[index];
            let (root, _) = opened[file.root].as_ref().expect("matched restore root");
            let (current, metadata) = match file.reopen(root)? {
                Some(observed) => (Some(observed.bytes), observed.metadata),
                None => (None, None),
            };
            Ok(desk_file_recovery::RestoreContents { current, metadata })
        },
    );
    let record = match begun {
        Ok(record) => record,
        Err(cause) => {
            context.settle_operation(&mut vault);
            tracing::warn!(error_kind = ?cause.kind(), "restore backup could not be saved before writing");
            return Ok(unchanged(results, started_at));
        }
    };
    let committed = commit_guard().and_then(|()| {
        vault
            .transition(&context.scope, &record.id, ChangeState::CommitIntent)
            .map_err(|e| io_error("save file commit intent", e))
    });
    if let Err(cause) = committed {
        if let Err(e) = vault.finish(&context.scope, &record.id, ChangeState::Aborted) {
            tracing::warn!(error_kind = ?e.kind(), "aborted command restore needs journal recovery");
        }
        context.settle(&mut vault, &record);
        tracing::warn!(error_kind = ?cause.kind, "restore stopped before its first write");
        return Ok(unchanged(results, started_at));
    }
    let mut applied = Vec::with_capacity(matched.len());
    let mut stopped = false;
    for (index, file) in matched.iter().enumerate() {
        let stage = format!(".agent-transaction-{}", record.id);
        let (root, _) = opened[file.root].as_ref().expect("matched restore root");
        let outcome = (|| {
            if stopped {
                return Applied::NotStarted;
            }
            let Ok(current) = file.reopen(root) else {
                return Applied::Conflict;
            };
            let Ok(material) = vault.entry_material(
                &context.scope,
                &context.conversation_id,
                recovery_id,
                file.target.index,
                now_ms(),
            ) else {
                stopped = true;
                return Applied::NotStarted;
            };
            if commit_guard().is_err()
                || vault
                    .record_restore_step(&context.scope, &record.id, index, None)
                    .is_err()
            {
                stopped = true;
                return Applied::NotStarted;
            }
            let outcome = platform::apply(
                root,
                &file.entry.rel_path,
                file.entry.expected_sha256(),
                current.as_ref(),
                material.before.as_deref(),
                material.metadata.as_deref(),
                Publication {
                    stage: &stage,
                    vault: &mut vault,
                    scope: &context.scope,
                    id: &record.id,
                    member: index,
                    authorize: &commit_guard,
                },
            );
            let result = match outcome {
                Applied::Done => RestoreSettlement::Restored,
                Applied::Conflict | Applied::NotStarted => RestoreSettlement::Unchanged,
                Applied::Unknown => RestoreSettlement::Unknown,
            };
            if vault
                .record_restore_step(&context.scope, &record.id, index, Some(result))
                .is_err()
            {
                stopped = true;
                return Applied::Unknown;
            }
            let clean = vault
                .settle_transaction(&context.scope, &record.id)
                .unwrap_or(false);
            stopped = !clean || outcome == Applied::Unknown;
            outcome
        })();
        let (reported, settlement) = match outcome {
            Applied::Done => (Outcome::Restored, RestoreSettlement::Restored),
            Applied::Conflict => (Outcome::Conflict, RestoreSettlement::Unchanged),
            Applied::NotStarted => (Outcome::Failed, RestoreSettlement::Unchanged),
            Applied::Unknown => (Outcome::OutcomeUnknown, RestoreSettlement::Unknown),
        };
        results[file.position].outcome = reported;
        applied.push(settlement);
    }
    let finished = vault.finish_restore(&context.scope, &record.id, &applied, now_ms());
    context.settle(&mut vault, &record);
    let finished = match finished {
        Ok(record) => record,
        Err(cause) => {
            // The record stays in CommitIntent and recovers as an unknown
            // outcome; no write is reported as verified.
            tracing::warn!(error_kind = ?cause.kind(), "command restore outcome needs journal recovery");
            for outcome in &mut results {
                if outcome.outcome == Outcome::Restored {
                    outcome.outcome = Outcome::OutcomeUnknown;
                }
            }
            record
        }
    };
    if !results
        .iter()
        .any(|result| matches!(result.outcome, Outcome::Restored | Outcome::OutcomeUnknown))
    {
        return Ok(unchanged(results, started_at));
    }
    let changes = matched
        .iter()
        .filter(|file| results[file.position].outcome == Outcome::Restored)
        .map(|file| ExecFileChange {
            recreation: file.inverse_recreation,
            path: file.entry.rel_path.clone(),
            root: file.root as u16,
            kind: file.entry.inverse_kind(),
            before_sha256: file.entry.expected_sha256().map(str::to_owned),
            after_sha256: file.entry.before_sha256.clone(),
            size_bytes: file.size_bytes,
            protected: true,
        })
        .collect();
    let snapshot = finished.snapshot.as_ref();
    let started = snapshot.map_or(started_at, |state| state.started_at_ms);
    Ok(RestoreChangesOutput {
        results,
        file_changes: ExecFileChanges {
            snapshot: ExecSnapshotOutcome::Taken,
            recovery_id: Some(finished.id.clone()),
            started_at_unix_ms: started,
            finished_at_unix_ms: snapshot
                .and_then(|state| state.finished_at_ms)
                .unwrap_or_else(now_ms)
                .max(started),
            roots,
            changes,
            truncated: false,
        },
    })
}

#[cfg(test)]
pub(super) fn restore_one(
    context: &RecoveryContext,
    directory: &ObjectRef,
    recovery_id: &str,
    expected: Option<String>,
) -> Result<RestoreChangesOutput, AgentError> {
    use desk_agent_protocol::exec::{RestoreAuthorizationSource, RestoreOverwrite};
    let target = context
        .open_vault()?
        .restore_targets(
            &context.scope,
            &context.conversation_id,
            recovery_id,
            None,
            now_ms(),
        )
        .map_err(|cause| io_error("read restore target", cause))?
        .into_iter()
        .next()
        .ok_or_else(|| unavailable("missing target"))?;
    let overwrite = match expected {
        Some(sha) if target.expected_sha256.as_ref() != Some(&sha) || target.requires_overwrite => {
            let path = resolve(directory)?.path.join(&target.path);
            Some(RestoreOverwrite {
                file: issue(&path)?,
                read_call_id: "read-file".into(),
                sha256: sha,
            })
        }
        _ => None,
    };
    let entry = RestoreChangeEntry {
        recreation: None,
        root: ExecSnapshotRoot::Grant {
            directory_request_id: "grant".into(),
            directory: directory.clone(),
        },
        authorization_source: RestoreAuthorizationSource::DirectoryGrant,
        target: directory.clone(),
        rel_path: target.path,
        kind: match target.kind {
            ChangeKind::Modified => ExecFileChangeKind::Modified,
            ChangeKind::Added => ExecFileChangeKind::Added,
            ChangeKind::Deleted => ExecFileChangeKind::Deleted,
        },
        before_sha256: target.restored_sha256,
        after_sha256: target.expected_sha256,
        overwrite,
    };
    let action = FilePatchAction::RestoreChanges {
        recovery_id: recovery_id.into(),
        entries: vec![entry],
    };
    let output = restore(directory, &action, context, || Ok(()))?;
    let FilePatchAction::RestoreChanges { entries, .. } = action else {
        unreachable!()
    };
    output
        .validate_for(&entries)
        .expect("restore receipt must match the approved entry");
    if output.results[0].outcome != Outcome::Restored {
        return Err(unavailable("file not restored"));
    }
    Ok(output)
}

#[cfg(test)]
#[test]
fn uncertain_text_edit_requires_explicit_fresh_file_reference_even_when_hashes_match() {
    use super::text_recovery_context::test_context;
    use desk_agent_protocol::exec::{RestoreAuthorizationSource, RestoreOverwrite};
    let _guard = file_store_test_lock();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, b"B").unwrap();
    let directory = issue(dir.path()).unwrap();
    let mut context = test_context();
    let record = {
        let mut vault = context.open_vault().unwrap();
        let record = context
            .backup(
                &mut vault,
                desk_file_recovery::RecordKind::TextEdit,
                &open_reference(&directory).unwrap().identity,
                "notes.txt",
                Some(b"A"),
                Some(b"B"),
                None,
                None,
            )
            .unwrap();
        vault
            .transition(&context.scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        vault
            .finish(&context.scope, &record.id, ChangeState::OutcomeUnknown)
            .unwrap();
        record
    };
    let entry = RestoreChangeEntry {
        recreation: None,
        root: ExecSnapshotRoot::Grant {
            directory_request_id: "grant".into(),
            directory: directory.clone(),
        },
        authorization_source: RestoreAuthorizationSource::DirectoryGrant,
        target: directory.clone(),
        rel_path: "notes.txt".into(),
        kind: ExecFileChangeKind::Modified,
        before_sha256: Some(digest(b"A")),
        after_sha256: None,
        overwrite: Some(RestoreOverwrite {
            read_call_id: "read-after-unknown".into(),
            file: issue(&path).unwrap(),
            sha256: digest(b"B"),
        }),
    };
    let action = |entry| FilePatchAction::RestoreChanges {
        recovery_id: record.id.clone(),
        entries: vec![entry],
    };
    let mut unsupported = entry.clone();
    unsupported.after_sha256 = Some(digest(b"B"));
    unsupported.overwrite = None;
    context.operation_id = "no-fresh-reference".into();
    let skipped = restore(&directory, &action(unsupported), &context, || Ok(())).unwrap();
    assert_eq!(skipped.results[0].outcome, Outcome::Failed);
    assert_eq!(std::fs::read(&path).unwrap(), b"B");
    context.operation_id = "with-fresh-reference".into();
    let restored = restore(&directory, &action(entry), &context, || Ok(())).unwrap();
    assert_eq!(restored.results[0].outcome, Outcome::Restored);
    assert_eq!(std::fs::read(path).unwrap(), b"A");
}
