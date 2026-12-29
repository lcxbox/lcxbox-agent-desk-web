//! Worker-side backup management. Remote operations always retain their frozen Scope.
use desk_agent_protocol::file_recovery::*;
use desk_file_recovery::{ChangeState, LockedVault, MaterialState, Record, RecordKind, Scope};
use std::{io, path::Path};
#[path = "file_recovery_local.rs"]
pub(crate) mod local;
#[path = "file_recovery_local_quota.rs"]
mod local_quota;
#[path = "file_recovery_user.rs"]
pub(crate) mod platform_user;

static SERVICE_LEDGER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Mark this process as the system ServiceDaemon. Called once at its start,
/// before anything opens the device quota.
pub(crate) fn use_service_quota_ledger() {
    SERVICE_LEDGER.store(true, std::sync::atomic::Ordering::Release);
}

/// Whether this process is the system ServiceDaemon.
pub(crate) fn runs_as_service() -> bool {
    SERVICE_LEDGER.load(std::sync::atomic::Ordering::Acquire)
}

/// The device quota ledger of this process's mode. The ServiceDaemon and a
/// daemon running as the user keep separate ledgers, so switching modes never
/// needs one identity to open a private directory the other one owns.
pub(crate) fn open_device_quota(
    data_root: &Path,
) -> io::Result<desk_file_recovery::quota::DeviceQuota> {
    open_device_quota_for(data_root, runs_as_service())
}

fn open_device_quota_for(
    data_root: &Path,
    service: bool,
) -> io::Result<desk_file_recovery::quota::DeviceQuota> {
    use desk_file_recovery::quota::{DeviceQuota, SERVICE_LEDGER, USER_LEDGER};
    DeviceQuota::open_named(
        data_root,
        if service { SERVICE_LEDGER } else { USER_LEDGER },
    )
}

fn change_state(state: ChangeState) -> &'static str {
    match state {
        ChangeState::Preparing => "preparing",
        ChangeState::BackupReady => "backup_ready",
        ChangeState::CommitIntent | ChangeState::OutcomeUnknown => "outcome_unknown",
        ChangeState::SnapshotPending => "snapshot_pending",
        ChangeState::Succeeded | ChangeState::Completed => "succeeded",
        ChangeState::Aborted => "aborted",
    }
}

pub(crate) fn project_record(vault: &LockedVault, r: Record, now: u64) -> FileRecoveryRecordDto {
    FileRecoveryRecordDto {
        kind: match r.kind {
            RecordKind::TextEdit => "text_edit",
            RecordKind::TextDelete => "text_delete",
            RecordKind::TextRestore => "text_restore",
            RecordKind::TextCreate => "text_create",
            RecordKind::CommandSnapshot => "command_snapshot",
            RecordKind::CommandRestore => "command_restore",
        }
        .into(),
        command: r.command.clone(),
        conversation_title: None,
        cleanup_reason: if r.transaction.is_some() && r.cleanup_error.is_some() {
            Some("temporary_file_pending".into())
        } else if r.cleanup_error.is_some() {
            Some("storage_unavailable".into())
        } else {
            None
        },
        cleanup_pending: r.cleanup_error.is_some()
            || r.transaction.is_some()
            || vault.is_deleted(&r.scope, &r.conversation),
        export_available: r.material == MaterialState::Saved
            && (r.expires_at_ms > now || r.change == ChangeState::OutcomeUnknown)
            && !r.discard_requested
            && !vault.is_deleted(&r.scope, &r.conversation),
        file_name: r.file_name().unwrap_or_default().to_owned(),
        entry_count: u32::try_from(r.entry_count()).unwrap_or(u32::MAX),
        recovery_id: r.id,
        conversation_id: r.conversation,
        created_at_unix_ms: r.created_at_ms,
        expires_at_unix_ms: r.expires_at_ms,
        size_bytes: r.published_bytes,
        change_state: change_state(r.change).into(),
        material_state: match r.material {
            MaterialState::Saved => "saved",
            MaterialState::Purged => "purged",
        }
        .into(),
    }
}
/// One package cache per worker process; it bounds concurrent export
/// streams.
fn export_cache() -> &'static std::sync::Mutex<desk_file_recovery::ExportCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<desk_file_recovery::ExportCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}
pub(crate) fn export_chunk(
    vault: &LockedVault,
    produce: impl FnOnce(
        &LockedVault,
        &mut desk_file_recovery::ExportCache,
    ) -> io::Result<desk_file_recovery::ExportChunk>,
) -> io::Result<desk_file_recovery::ExportChunk> {
    let mut cache = export_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    produce(vault, &mut cache)
}
fn policy(vault: &LockedVault) -> FileRecoveryPolicyDto {
    FileRecoveryPolicyDto {
        retention_days: vault.policy().retention_days,
        max_bytes: vault.policy().max_bytes,
    }
}
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn execute(
    root: Option<&Path>,
    payload: &desk_ipc_protocol::message::FileRecoveryRequestPayload,
    quota: Option<&crate::worker::session::QuotaClient>,
) -> FileRecoveryReply {
    let os_user = match platform_user::current() {
        Ok(user) => user,
        Err(_) => {
            return FileRecoveryReply {
                authority: payload.authority.clone(),
                os_user: String::new(),
                outcome: FileRecoveryOutcome::Unavailable {
                    reason: FileRecoveryFailure::IdentityChanged,
                },
            };
        }
    };
    let result = (|| {
        payload
            .request
            .command
            .validate()
            .map_err(|_| FileRecoveryFailure::InvalidRequest)?;
        if payload
            .request
            .expected_authority
            .as_deref()
            .is_some_and(|id| id != payload.authority)
        {
            return Err(FileRecoveryFailure::IdentityChanged);
        }
        if payload
            .request
            .expected_os_user
            .as_deref()
            .is_some_and(|id| id != os_user)
        {
            return Err(FileRecoveryFailure::IdentityChanged);
        }
        let quota = quota.ok_or(FileRecoveryFailure::StorageUnavailable)?;
        if let FileRecoveryCommand::SetPolicy {
            retention_days,
            max_bytes,
        } = &payload.request.command
        {
            let (policy, _, _) = quota
                .set_policy(desk_file_recovery::Policy {
                    retention_days: *retention_days,
                    max_bytes: *max_bytes,
                })
                .map_err(storage_failure)?;
            return Ok(FileRecoveryOutcome::Policy {
                policy: FileRecoveryPolicyDto {
                    retention_days: policy.retention_days,
                    max_bytes: policy.max_bytes,
                },
            });
        }
        let root = root.ok_or(FileRecoveryFailure::StorageUnavailable)?;
        let vault = desk_file_recovery::Vault::open(root).map_err(storage_failure)?;
        let mut locked = vault
            .try_lock()
            .map_err(storage_failure)?
            .ok_or(FileRecoveryFailure::Busy)?;
        locked.observe_system_clock().map_err(storage_failure)?;
        let scope = Scope {
            authority: payload.authority.clone(),
            device: payload.device_id.clone(),
            os_user: os_user.clone(),
            owner: payload.actor_id.clone(),
        };
        locked
            .maintain_epoch_indexes(
                &os_user,
                &mut quota.clone(),
                if matches!(payload.request.command, FileRecoveryCommand::Query { .. }) {
                    64
                } else {
                    usize::MAX
                },
            )
            .map_err(storage_failure)?;
        let usage = if matches!(
            payload.request.command,
            FileRecoveryCommand::DeleteConversation { .. }
        ) {
            None
        } else {
            let (policy, used, reserved) = quota.policy().map_err(storage_failure)?;
            if locked.policy() != &policy {
                locked.set_policy(policy).map_err(storage_failure)?;
            }
            Some((used, reserved))
        };
        let now = jiff::Timestamp::now().as_millisecond().max(1) as u64;
        let outcome = execute_locked(&mut locked, &scope, &payload.request.command, now);
        let command_settled_vault = matches!(
            &payload.request.command,
            FileRecoveryCommand::DeleteConversation { .. } | FileRecoveryCommand::Discard { .. }
        );
        if command_settled_vault
            && (outcome.is_ok() || matches!(outcome, Err(FileRecoveryFailure::IdentityChanged)))
            && let Err(error) = quota.settle_vault(&mut locked, None)
        {
            tracing::warn!(error_kind = ?error.kind(), "File recovery quota settlement unconfirmed; deletion stays pending");
        }
        let mut outcome = outcome?;
        if matches!(&payload.request.command, FileRecoveryCommand::RetryCleanup) {
            locked
                .reconcile(&os_user, &mut quota.clone())
                .map_err(storage_failure)?;
            locked
                .maintain_epoch_indexes(&os_user, &mut quota.clone(), 1)
                .map_err(storage_failure)?;
        }
        match &mut outcome {
            FileRecoveryOutcome::Page { page } => {
                if let Some((used, reserved)) = usage {
                    page.used_bytes = used;
                    page.reserved_bytes = reserved;
                }
            }
            FileRecoveryOutcome::Deleted { complete } => {
                if let FileRecoveryCommand::DeleteConversation { conversation_id } =
                    &payload.request.command
                {
                    *complete = locked.cleanup_complete(&scope, conversation_id);
                }
            }
            FileRecoveryOutcome::Cleanup { report } => {
                report.pending_files = locked.pending_cleanup_count()
            }
            _ => (),
        }
        Ok(outcome)
    })();
    FileRecoveryReply {
        authority: payload.authority.clone(),
        os_user,
        outcome: result.unwrap_or_else(|reason| FileRecoveryOutcome::Unavailable { reason }),
    }
}
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn execute(
    _: Option<&Path>,
    payload: &desk_ipc_protocol::message::FileRecoveryRequestPayload,
    _: Option<&crate::worker::session::QuotaClient>,
) -> FileRecoveryReply {
    FileRecoveryReply {
        authority: payload.authority.clone(),
        os_user: String::new(),
        outcome: FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::Unsupported,
        },
    }
}
pub(crate) fn storage_failure(error: io::Error) -> FileRecoveryFailure {
    let reason = if let Some(reason) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<desk_file_recovery::ExportError>())
    {
        match reason {
            desk_file_recovery::ExportError::Unavailable => {
                FileRecoveryFailure::MaterialUnavailable
            }
            desk_file_recovery::ExportError::Expired => FileRecoveryFailure::MaterialExpired,
            desk_file_recovery::ExportError::Cleaning => FileRecoveryFailure::MaterialCleaning,
            desk_file_recovery::ExportError::Cleaned => FileRecoveryFailure::MaterialCleaned,
            desk_file_recovery::ExportError::Preparing => FileRecoveryFailure::Busy,
        }
    } else if error
        .get_ref()
        .is_some_and(|error| error.is::<desk_file_recovery::CleanupClockError>())
    {
        FileRecoveryFailure::ClockChanged
    } else if error.kind() == io::ErrorKind::WouldBlock {
        FileRecoveryFailure::Busy
    } else {
        match error.kind() {
            io::ErrorKind::InvalidInput => FileRecoveryFailure::InvalidRequest,
            io::ErrorKind::NotFound => FileRecoveryFailure::MaterialUnavailable,
            io::ErrorKind::Unsupported => FileRecoveryFailure::Unsupported,
            _ => FileRecoveryFailure::StorageUnavailable,
        }
    };
    tracing::warn!(error_kind = ?error.kind(), ?reason, "File recovery management storage operation failed");
    reason
}
/// Vault-only part of a management command. Quota settlement and
/// reconciliation follow in `execute` under the same lock.
fn execute_locked(
    vault: &mut LockedVault,
    scope: &Scope,
    command: &FileRecoveryCommand,
    now: u64,
) -> Result<FileRecoveryOutcome, FileRecoveryFailure> {
    match command {
        FileRecoveryCommand::InputSnapshot { .. } => Err(FileRecoveryFailure::InvalidRequest),
        FileRecoveryCommand::ConfirmClock {
            displayed_time_unix_ms,
            confirmed,
        } => {
            if !confirmed {
                return Err(FileRecoveryFailure::InvalidRequest);
            }
            vault
                .acknowledge_clock(*displayed_time_unix_ms)
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::InvalidInput {
                        FileRecoveryFailure::InvalidRequest
                    } else {
                        storage_failure(error)
                    }
                })?;
            Ok(FileRecoveryOutcome::Cleanup {
                report: FileRecoveryCleanupDto {
                    pending_files: vault.pending_cleanup_count(),
                    unknown_outcomes: vault.unknown_outcome_count(Some(scope)),
                },
            })
        }
        FileRecoveryCommand::Discard {
            recovery_id,
            conversation_id,
            confirmed,
        } => {
            if !confirmed {
                return Err(FileRecoveryFailure::InvalidRequest);
            }
            vault
                .discard(scope, conversation_id, recovery_id, now)
                .map_err(storage_failure)?;
            Ok(FileRecoveryOutcome::Cleanup {
                report: FileRecoveryCleanupDto {
                    pending_files: vault.pending_cleanup_count(),
                    unknown_outcomes: vault
                        .list(scope, None)
                        .iter()
                        .filter(|record| {
                            record.change == ChangeState::OutcomeUnknown
                                && record.material != MaterialState::Purged
                        })
                        .count() as u64,
                },
            })
        }
        FileRecoveryCommand::Query {
            conversation_id,
            after,
        } => {
            let oldest = vault.oldest_pending_record(Some(scope), conversation_id.as_deref());
            let mut records: Vec<_> = vault
                .list(scope, conversation_id.as_deref())
                .into_iter()
                .filter(|r| {
                    r.material != MaterialState::Purged
                        && after.as_deref().is_none_or(|id| r.id.as_str() > id)
                })
                .take(101)
                .collect();
            let more = records.len() > 100;
            records.truncate(100);
            Ok(FileRecoveryOutcome::Page {
                page: FileRecoveryPageDto {
                    execution_epoch: vault.execution_epoch(),
                    cleanup_warning: vault
                        .cleanup_clock_paused()
                        .then_some(FileRecoveryFailure::ClockChanged),
                    clock_confirmation_time_unix_ms: vault.cleanup_clock_paused().then_some(now),
                    oldest_pending_at_unix_ms: oldest.as_ref().map(|record| record.created_at_ms),
                    oldest_pending_record: oldest.map(|record| project_record(vault, record, now)),
                    policy: policy(vault),
                    used_bytes: vault.used_bytes(),
                    reserved_bytes: 0,
                    next_cursor: more.then(|| records.last().unwrap().id.clone()),
                    records: records
                        .into_iter()
                        .map(|r| project_record(vault, r, now))
                        .collect(),
                },
            })
        }
        FileRecoveryCommand::SetPolicy {
            retention_days,
            max_bytes,
        } => {
            vault
                .set_policy(desk_file_recovery::Policy {
                    retention_days: *retention_days,
                    max_bytes: *max_bytes,
                })
                .map_err(storage_failure)?;
            Ok(FileRecoveryOutcome::Policy {
                policy: policy(vault),
            })
        }
        FileRecoveryCommand::DeleteConversation { conversation_id } => {
            let foreign = vault.has_foreign_conversation(scope, conversation_id);
            vault
                .delete_conversation(scope, conversation_id, now)
                .map_err(storage_failure)?;
            if foreign {
                return Err(FileRecoveryFailure::IdentityChanged);
            }
            Ok(FileRecoveryOutcome::Deleted {
                complete: vault.cleanup_complete(scope, conversation_id),
            })
        }
        FileRecoveryCommand::RetryCleanup => {
            vault.recover_interrupted(now).map_err(storage_failure)?;
            vault.sweep(now).map_err(storage_failure)?;
            let records = vault.list(scope, None);
            Ok(FileRecoveryOutcome::Cleanup {
                report: FileRecoveryCleanupDto {
                    pending_files: records
                        .iter()
                        .filter(|r| r.transaction.is_some() || r.cleanup_error.is_some())
                        .count() as u64,
                    unknown_outcomes: records
                        .iter()
                        .filter(|r| {
                            matches!(
                                r.change,
                                ChangeState::CommitIntent | ChangeState::OutcomeUnknown
                            ) && r.material != MaterialState::Purged
                        })
                        .count() as u64,
                },
            })
        }
        FileRecoveryCommand::Export {
            recovery_id,
            conversation_id,
            entry,
            offset,
        } => {
            use base64::Engine;
            let chunk = export_chunk(vault, |vault, cache| {
                vault.export_chunk(
                    cache,
                    scope,
                    conversation_id,
                    recovery_id,
                    u64::from(*entry),
                    *offset,
                    now,
                )
            })
            .map_err(storage_failure)?;
            Ok(FileRecoveryOutcome::ExportChunk {
                package_revision: chunk.package_revision,
                total_size: chunk.total_size,
                offset: chunk.offset,
                data_base64: base64::engine::general_purpose::STANDARD.encode(chunk.data),
            })
        }
        FileRecoveryCommand::QueryEntries {
            recovery_id,
            conversation_id,
            offset,
        } => {
            let page = vault
                .query_entries(scope, conversation_id, recovery_id, u64::from(*offset), now)
                .map_err(storage_failure)?;
            let page = entry_page(page, u64::from(*offset));
            vault
                .ensure_unexpired(recovery_id, delivery_now())
                .map_err(storage_failure)?;
            Ok(FileRecoveryOutcome::Entries { page })
        }
        FileRecoveryCommand::DiffEntry {
            recovery_id,
            conversation_id,
            entry,
        } => {
            let versions = vault
                .entry_versions(scope, conversation_id, recovery_id, u64::from(*entry), now)
                .map_err(storage_failure)?;
            let diff = entry_diff(versions);
            vault
                .ensure_unexpired(recovery_id, delivery_now())
                .map_err(storage_failure)?;
            Ok(FileRecoveryOutcome::EntryDiff { diff })
        }
    }
}

#[cfg(all(test, unix))]
thread_local! {
    /// The delivery time `delivery_now` reports on this test thread.
    static DELIVERY_NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Set the delivery time `delivery_now` reports on this test thread.
#[cfg(all(test, unix))]
pub(crate) fn set_delivery_now(now: Option<u64>) {
    DELIVERY_NOW.with(|cell| cell.set(now));
}

/// A fresh clock reading taken after entries or a diff were computed under
/// the vault lock; their record must still be unexpired at this time.
pub(crate) fn delivery_now() -> u64 {
    #[cfg(all(test, unix))]
    if let Some(now) = DELIVERY_NOW.with(std::cell::Cell::get) {
        return now;
    }
    jiff::Timestamp::now().as_millisecond().max(1) as u64
}

fn change_kind(kind: desk_file_recovery::ChangeKind) -> FileRecoveryChangeKind {
    match kind {
        desk_file_recovery::ChangeKind::Added => FileRecoveryChangeKind::Added,
        desk_file_recovery::ChangeKind::Modified => FileRecoveryChangeKind::Modified,
        desk_file_recovery::ChangeKind::Deleted => FileRecoveryChangeKind::Deleted,
    }
}

fn encoded_len(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Project entries read from `offset` under the vault lock into one page of
/// at most `MAX_ENTRY_PAGE_BYTES` encoded bytes (at least one entry). Only
/// the roots this page's entries use carry their path.
pub(crate) fn entry_page(
    page: desk_file_recovery::EntriesPage,
    offset: u64,
) -> FileRecoveryEntryPageDto {
    let mut dto = FileRecoveryEntryPageDto {
        entries: Vec::with_capacity(page.entries.len()),
        // The longest value the final cursor can take.
        next_offset: Some(u32::MAX),
        root_paths: vec![None; page.root_paths.len()],
        record_state: change_state(page.record_state).into(),
    };
    let mut used = encoded_len(&dto);
    for entry in page.entries {
        let entry = FileRecoveryEntryDto {
            entry: u32::try_from(entry.index).unwrap_or(u32::MAX),
            root: entry.root,
            path: entry.rel_path,
            change: entry.change.map(change_kind),
            protected: entry.protected,
            size_bytes: entry.size,
            diff_available: entry.diff_available,
            export_available: entry.export_available,
        };
        let root = entry.root as usize;
        let path = page
            .root_paths
            .get(root)
            .and_then(Option::as_ref)
            .filter(|_| dto.root_paths[root].is_none());
        // A separator before every entry but the first; a newly set path
        // replaces its `null`.
        let size = encoded_len(&entry)
            + usize::from(!dto.entries.is_empty())
            + path.map_or(0, |path| encoded_len(path) - "null".len());
        if !dto.entries.is_empty() && used + size > MAX_ENTRY_PAGE_BYTES {
            break;
        }
        used += size;
        if let Some(path) = path {
            dto.root_paths[root] = Some(path.clone());
        }
        dto.entries.push(entry);
    }
    let next = offset + dto.entries.len() as u64;
    dto.next_offset = (next < page.total).then(|| u32::try_from(next).unwrap_or(u32::MAX));
    dto
}

/// The complete diff of one entry, or `too_large` when it exceeds the
/// comparison bounds or `MAX_ENTRY_DIFF_BYTES` encoded together with its
/// entry fields. Computed under the vault lock that read both versions.
pub(crate) fn entry_diff(versions: desk_file_recovery::EntryVersions) -> FileRecoveryEntryDiffDto {
    let desk_file_recovery::EntryVersions {
        index,
        root,
        rel_path,
        change,
        before,
        after,
    } = versions;
    use desk_utils::line_diff::{DiffOp, LineEnding, bounded_text_diff};
    let mut dto = FileRecoveryEntryDiffDto {
        entry: u32::try_from(index).unwrap_or(u32::MAX),
        root,
        path: rel_path,
        change: change_kind(change),
        result: FileRecoveryDiffResult::Hunks { hunks: Vec::new() },
    };
    dto.result = match bounded_text_diff(
        before.as_deref(),
        after.as_deref(),
        encoded_len(&dto),
        MAX_ENTRY_DIFF_BYTES,
    ) {
        Ok(hunks) => FileRecoveryDiffResult::Hunks {
            hunks: hunks
                .into_iter()
                .map(|hunk| FileRecoveryDiffHunk {
                    old_start: hunk.old_start,
                    new_start: hunk.new_start,
                    lines: hunk
                        .lines
                        .into_iter()
                        .map(|line| FileRecoveryDiffLine {
                            op: match line.op {
                                DiffOp::Context => FileRecoveryDiffOp::Context,
                                DiffOp::Add => FileRecoveryDiffOp::Add,
                                DiffOp::Remove => FileRecoveryDiffOp::Remove,
                            },
                            text: line.text.to_owned(),
                            ending: match line.ending {
                                LineEnding::Lf => FileRecoveryLineEnding::Lf,
                                LineEnding::Crlf => FileRecoveryLineEnding::Crlf,
                                LineEnding::None => FileRecoveryLineEnding::None,
                            },
                        })
                        .collect(),
                })
                .collect(),
        },
        Err(_) => FileRecoveryDiffResult::TooLarge,
    };
    dto
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use desk_file_recovery::{
        BackupRequest, ChangeState, EntryInput, LockedVault, Record, RecordKind, Scope,
    };
    /// A deletion backup of `before` left at BackupReady, as an in-flight change.
    pub(crate) fn prepare(
        vault: &mut LockedVault,
        scope: &Scope,
        conversation: &str,
        operation: &str,
        before: &[u8],
        now_ms: u64,
    ) -> Record {
        vault
            .backup(
                BackupRequest {
                    scope: scope.clone(),
                    conversation,
                    operation,
                    generation: "generation",
                    kind: RecordKind::TextDelete,
                    directory_identity: "1:2",
                    entries: vec![EntryInput {
                        rel_path: "notes.txt",
                        before: Some(before),
                        after: None,
                        metadata: Some(b"{}"),
                    }],
                    transaction: None,
                    now_ms,
                },
                vault.execution_epoch(),
                |_, _| Ok(()),
            )
            .unwrap()
    }
    /// A settled single-file backup of `before`, as a completed deletion.
    pub(crate) fn backup(
        vault: &mut LockedVault,
        scope: &Scope,
        conversation: &str,
        operation: &str,
        before: &[u8],
    ) -> Record {
        let now = jiff::Timestamp::now().as_millisecond().max(1) as u64;
        let record = prepare(vault, scope, conversation, operation, before, now);
        vault
            .transition(scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        vault
            .finish(scope, &record.id, ChangeState::Succeeded)
            .unwrap();
        vault.record(scope, &record.id).unwrap().clone()
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::test_support::{backup, prepare};
    use super::*;
    use desk_ipc_protocol::message::*;
    fn payload(scope: &Scope, command: FileRecoveryCommand) -> FileRecoveryRequestPayload {
        FileRecoveryRequestPayload {
            request_id: "request".into(),
            connection_id: None,
            authority: scope.authority.clone(),
            actor_id: scope.owner.clone(),
            device_id: scope.device.clone(),
            request: FileRecoveryRequest {
                expected_authority: None,
                expected_os_user: Some(scope.os_user.clone()),
                command,
            },
        }
    }
    fn local_scope() -> Scope {
        Scope {
            os_user: unsafe { libc::geteuid() }.to_string(),
            ..scope()
        }
    }
    #[test]
    fn management_rejects_changed_os_user_before_opening_storage() {
        let mut changed = scope();
        changed.os_user = "different-user".into();
        assert!(matches!(
            execute(
                None,
                &payload(
                    &changed,
                    FileRecoveryCommand::SetPolicy {
                        retention_days: 7,
                        max_bytes: 1_048_576,
                    }
                ),
                None
            )
            .outcome,
            FileRecoveryOutcome::Unavailable {
                reason: FileRecoveryFailure::IdentityChanged
            }
        ));
    }
    #[test]
    fn remote_query_uses_shared_policy_and_usage_without_exposing_other_user_records() {
        let root = tempfile::tempdir().unwrap();
        let scope = local_scope();
        let record = backup(
            &mut desk_file_recovery::Vault::open(root.path())
                .unwrap()
                .lock()
                .unwrap(),
            &scope,
            "conversation",
            "operation",
            b"before",
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = crate::worker::session::QuotaClient::new(tx);
        let responder = client.clone();
        let path = root.path().to_owned();
        let worker = std::thread::spawn(move || {
            execute(
                Some(&path),
                &payload(
                    &scope,
                    FileRecoveryCommand::Query {
                        conversation_id: Some("conversation".into()),
                        after: None,
                    },
                ),
                Some(&client),
            )
        });
        let WorkerToService::FileRecoveryQuotaRequested(request) = next_quota_request(&mut rx)
        else {
            panic!("quota read expected")
        };
        assert!(matches!(request.command, FileRecoveryQuotaCommand::Read));
        responder.complete(FileRecoveryQuotaReply {
            request_id: request.request_id,
            outcome: FileRecoveryQuotaOutcome::Applied {
                retention_days: 12,
                max_bytes: 1048576,
                used_bytes: 999999,
                reserved_bytes: 123456,
            },
        });
        let FileRecoveryOutcome::Page { page } = worker.join().unwrap().outcome else {
            panic!("page expected")
        };
        assert_eq!(page.policy.retention_days, 12);
        assert_eq!(page.used_bytes, 999999);
        assert_eq!(page.reserved_bytes, 123456);
        assert_eq!(page.records.len(), 1);
        let projected = &page.records[0];
        assert_eq!(projected.conversation_id, "conversation");
        assert_eq!(
            projected.expires_at_unix_ms,
            record.created_at_ms + 12 * 86_400_000
        );
        assert_eq!(projected.file_name, "notes.txt");
        assert_eq!(projected.entry_count, 1);
        assert_eq!(projected.size_bytes, record.published_bytes);
        assert!(projected.size_bytes > 0 && projected.size_bytes % 4096 == 0);
    }
    #[test]
    fn deletion_settles_absolute_usage_before_reporting_completion() {
        let root = tempfile::tempdir().unwrap();
        let scope = local_scope();
        for applied in [false, true] {
            let conversation = format!("conversation-{applied}");
            let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
            backup(
                &mut vault.lock().unwrap(),
                &scope,
                &conversation,
                "operation",
                b"before",
            );
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let client = crate::worker::session::QuotaClient::new(tx);
            let responder = client.clone();
            let path = root.path().to_owned();
            let payload_scope = scope.clone();
            let deleted = conversation.clone();
            let worker = std::thread::spawn(move || {
                execute(
                    Some(&path),
                    &payload(
                        &payload_scope,
                        FileRecoveryCommand::DeleteConversation {
                            conversation_id: deleted,
                        },
                    ),
                    Some(&client),
                )
            });
            let WorkerToService::FileRecoveryQuotaRequested(request) = next_quota_request(&mut rx)
            else {
                panic!("quota settlement expected")
            };
            let FileRecoveryQuotaCommand::Settle { identity, usage } = request.command else {
                panic!("settlement expected")
            };
            assert!(identity.is_none());
            assert!(usage.namespaces.is_empty(), "deleted objects were swept");
            responder.complete(FileRecoveryQuotaReply {
                request_id: request.request_id,
                outcome: FileRecoveryQuotaOutcome::Settled { applied },
            });
            assert!(matches!(
                worker.join().unwrap().outcome,
                FileRecoveryOutcome::Deleted { complete } if complete == applied
            ));
            assert_eq!(
                vault
                    .lock()
                    .unwrap()
                    .cleanup_complete(&scope, &conversation),
                applied
            );
        }
    }
    fn next_quota_request(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerToService>,
    ) -> WorkerToService {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .expect("worker quota request timed out")
                    .expect("worker quota channel closed")
            })
    }
    fn scope() -> Scope {
        Scope {
            authority: "a".repeat(64),
            device: "device".into(),
            os_user: "501".into(),
            owner: "1".into(),
        }
    }
    #[test]
    fn clock_confirmation_rejects_missing_approval_and_stale_time_before_resuming() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut locked = vault.lock().unwrap();
        locked.cleanup(1000).unwrap();
        assert!(locked.cleanup(999).is_err());
        let scope = scope();
        assert!(matches!(
            execute_locked(
                &mut locked,
                &scope,
                &FileRecoveryCommand::ConfirmClock {
                    displayed_time_unix_ms: 1000,
                    confirmed: false
                },
                1000
            ),
            Err(FileRecoveryFailure::InvalidRequest)
        ));
        assert!(matches!(
            execute_locked(
                &mut locked,
                &scope,
                &FileRecoveryCommand::ConfirmClock {
                    displayed_time_unix_ms: 1000,
                    confirmed: true
                },
                1000
            ),
            Err(FileRecoveryFailure::InvalidRequest)
        ));
        assert!(locked.cleanup_clock_paused());
        let now = jiff::Timestamp::now().as_millisecond() as u64;
        assert!(matches!(
            execute_locked(
                &mut locked,
                &scope,
                &FileRecoveryCommand::ConfirmClock {
                    displayed_time_unix_ms: now,
                    confirmed: true
                },
                now
            ),
            Ok(FileRecoveryOutcome::Cleanup { .. })
        ));
        assert!(!locked.cleanup_clock_paused());
    }
    #[test]
    fn clock_failure_is_readable_and_query_keeps_the_warning_and_oldest_record() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut locked = vault.lock().unwrap();
        let scope = scope();
        let record = prepare(
            &mut locked,
            &scope,
            "conversation",
            "operation",
            b"before",
            1000,
        );
        locked
            .transition(&scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        locked.recover_interrupted(1001).unwrap();
        assert!(matches!(
            execute_locked(&mut locked, &scope, &FileRecoveryCommand::RetryCleanup, 999),
            Err(FileRecoveryFailure::ClockChanged)
        ));
        let FileRecoveryOutcome::Page { page } = execute_locked(
            &mut locked,
            &scope,
            &FileRecoveryCommand::Query {
                conversation_id: None,
                after: None,
            },
            1000,
        )
        .unwrap() else {
            panic!("page expected")
        };
        assert_eq!(
            page.cleanup_warning,
            Some(FileRecoveryFailure::ClockChanged)
        );
        assert_eq!(page.oldest_pending_at_unix_ms, Some(1000));
        assert_eq!(
            page.oldest_pending_record.as_ref().unwrap().recovery_id,
            record.id
        );
        let FileRecoveryOutcome::Page { page: beyond } = execute_locked(
            &mut locked,
            &scope,
            &FileRecoveryCommand::Query {
                conversation_id: Some("conversation".into()),
                after: Some("z".into()),
            },
            1000,
        )
        .unwrap() else {
            panic!("page expected")
        };
        assert!(beyond.records.is_empty());
        assert_eq!(beyond.oldest_pending_record.unwrap().recovery_id, record.id);
        let FileRecoveryOutcome::Page { page: unrelated } = execute_locked(
            &mut locked,
            &scope,
            &FileRecoveryCommand::Query {
                conversation_id: Some("other-conversation".into()),
                after: None,
            },
            1000,
        )
        .unwrap() else {
            panic!("page expected")
        };
        assert!(unrelated.oldest_pending_record.is_none());
        assert!(unrelated.oldest_pending_at_unix_ms.is_none());

        assert!(page.records[0].export_available);
        let mut other = scope.clone();
        other.owner = "other".into();
        assert_eq!(locked.oldest_pending_created_at(Some(&other)), None);
        assert_eq!(
            storage_failure(io::Error::from(io::ErrorKind::WouldBlock)),
            FileRecoveryFailure::Busy
        );
    }
    #[test]
    fn discard_requires_confirmation_and_preserves_unknown_result() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut locked = vault.lock().unwrap();
        let scope = scope();
        let record = prepare(
            &mut locked,
            &scope,
            "conversation",
            "operation",
            b"before",
            1000,
        );
        locked
            .transition(&scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        let later = record.expires_at_ms + 1;
        locked.recover_interrupted(later).unwrap();
        assert!(
            project_record(&locked, locked.list(&scope, None)[0].clone(), later).export_available
        );
        let mut command = FileRecoveryCommand::Discard {
            recovery_id: record.id.clone(),
            conversation_id: "conversation".into(),
            confirmed: false,
        };
        assert!(matches!(
            execute_locked(&mut locked, &scope, &command, later),
            Err(FileRecoveryFailure::InvalidRequest)
        ));
        assert!(
            locked
                .entry_material(&scope, "conversation", &record.id, 0, later)
                .is_ok()
        );
        if let FileRecoveryCommand::Discard { confirmed, .. } = &mut command {
            *confirmed = true;
        }
        assert!(matches!(
            execute_locked(&mut locked, &scope, &command, later),
            Ok(FileRecoveryOutcome::Cleanup { .. })
        ));
        let retained = locked.list(&scope, None)[0].clone();
        assert_eq!(retained.change, ChangeState::OutcomeUnknown);
        assert_eq!(retained.material, MaterialState::Purged);
        assert!(!project_record(&locked, retained, later).export_available);
    }
    #[test]
    fn export_failures_keep_material_categories() {
        for (source, expected) in [
            (
                desk_file_recovery::ExportError::Expired,
                FileRecoveryFailure::MaterialExpired,
            ),
            (
                desk_file_recovery::ExportError::Cleaning,
                FileRecoveryFailure::MaterialCleaning,
            ),
            (
                desk_file_recovery::ExportError::Cleaned,
                FileRecoveryFailure::MaterialCleaned,
            ),
            (
                desk_file_recovery::ExportError::Preparing,
                FileRecoveryFailure::Busy,
            ),
            (
                desk_file_recovery::ExportError::Unavailable,
                FileRecoveryFailure::MaterialUnavailable,
            ),
        ] {
            assert_eq!(
                storage_failure(io::Error::new(io::ErrorKind::NotFound, source)),
                expected
            );
        }
    }
    fn export(
        vault: &mut LockedVault,
        scope: &Scope,
        conversation: &str,
        id: &str,
        offset: u64,
        now: u64,
    ) -> Result<(u64, u64, u64, Vec<u8>), FileRecoveryFailure> {
        use base64::Engine;
        match execute_locked(
            vault,
            scope,
            &FileRecoveryCommand::Export {
                recovery_id: id.into(),
                conversation_id: conversation.into(),
                entry: 0,
                offset,
            },
            now,
        )? {
            FileRecoveryOutcome::ExportChunk {
                package_revision,
                total_size,
                offset,
                data_base64,
            } => Ok((
                package_revision,
                total_size,
                offset,
                base64::engine::general_purpose::STANDARD
                    .decode(data_base64)
                    .unwrap(),
            )),
            _ => panic!("export chunk expected"),
        }
    }
    /// Pull every chunk; a finished stream frees its export slot.
    fn download(vault: &mut LockedVault, scope: &Scope, id: &str, now: u64) -> (u64, Vec<u8>) {
        let mut package = Vec::new();
        let mut first = None;
        loop {
            let (revision, total, offset, data) =
                export(vault, scope, "conversation", id, package.len() as u64, now).unwrap();
            assert_eq!(offset, package.len() as u64);
            assert!(data.len() <= MAX_EXPORT_CHUNK_BYTES);
            assert_eq!(*first.get_or_insert((revision, total)), (revision, total));
            package.extend(data);
            if package.len() as u64 == total {
                return (revision, package);
            }
        }
    }
    #[test]
    fn chunked_export_reassembles_one_revision_and_lists_entries() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut v = vault.lock().unwrap();
        let s = scope();
        // Incompressible text forces a package larger than one chunk.
        let mut state = 0x9e37_79b9_u32;
        let content: Vec<u8> = (0..1_200_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                b'a' + (state % 26) as u8
            })
            .collect();
        let saved = backup(&mut v, &s, "conversation", "op", &content);
        let now = saved.created_at_ms + 1;
        let (revision, package) = download(&mut v, &s, &saved.id, now);
        assert!(package.len() > MAX_EXPORT_CHUNK_BYTES);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(package)).unwrap();
        let mut before = Vec::new();
        archive
            .by_name("before.txt")
            .unwrap()
            .read_to_end(&mut before)
            .unwrap();
        assert_eq!(before, content);
        let FileRecoveryOutcome::Entries { page } = execute_locked(
            &mut v,
            &s,
            &FileRecoveryCommand::QueryEntries {
                recovery_id: saved.id.clone(),
                conversation_id: "conversation".into(),
                offset: 0,
            },
            now,
        )
        .unwrap() else {
            panic!("entries expected")
        };
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].path, "notes.txt");
        assert!(page.entries[0].export_available);
        assert!(page.next_offset.is_none());
        // A retention change bumps the package revision between chunks.
        v.set_policy(desk_file_recovery::Policy {
            retention_days: 30,
            max_bytes: desk_file_recovery::Policy::default().max_bytes,
        })
        .unwrap();
        assert_ne!(download(&mut v, &s, &saved.id, now).0, revision);
    }
    #[test]
    fn remote_recovery_keeps_old_authorities_and_binds_exports_to_conversations() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut v = vault.lock().unwrap();
        let s = scope();
        let saved = backup(&mut v, &s, "conversation", "op", b"before");
        let now = saved.created_at_ms;
        assert!(matches!(
            export(&mut v, &s, "other", &saved.id, 0, now + 1),
            Err(FileRecoveryFailure::MaterialUnavailable)
        ));
        let mut changed = s.clone();
        changed.authority = "b".repeat(64);
        assert!(matches!(
            execute_locked(
                &mut v,
                &changed,
                &FileRecoveryCommand::DeleteConversation {
                    conversation_id: "conversation".into()
                },
                now + 1
            ),
            Err(FileRecoveryFailure::IdentityChanged)
        ));
        assert!(export(&mut v, &s, "conversation", &saved.id, 0, now + 2).is_ok());
        assert!(matches!(
            execute_locked(
                &mut v,
                &s,
                &FileRecoveryCommand::DeleteConversation {
                    conversation_id: "conversation".into()
                },
                now + 3
            ),
            Ok(FileRecoveryOutcome::Deleted { complete: false })
        ));
        // Completion waits for the device quota to accept the swept usage.
        let usage = v.usage_report();
        v.acknowledge_settlement(&usage).unwrap();
        assert!(v.cleanup_complete(&s, "conversation"));
        assert!(matches!(
            export(&mut v, &s, "conversation", &saved.id, 0, now + 4),
            Err(FileRecoveryFailure::MaterialUnavailable)
        ));
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod entry_tests {
    use super::test_support::{backup, prepare};
    use super::*;
    use desk_file_recovery::{BackupRequest, EntriesPage, EntryInput, EntrySummary};

    fn scope() -> Scope {
        Scope {
            authority: "a".repeat(64),
            device: "device".into(),
            os_user: "501".into(),
            owner: "1".into(),
        }
    }
    fn now() -> u64 {
        jiff::Timestamp::now().as_millisecond().max(1) as u64
    }
    /// A succeeded text edit of `notes.txt` from `before` to `after`.
    fn edit(
        v: &mut LockedVault,
        scope: &Scope,
        operation: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Record {
        let epoch = v.execution_epoch();
        let record = v
            .backup(
                BackupRequest {
                    scope: scope.clone(),
                    conversation: "conversation",
                    operation,
                    generation: "generation",
                    kind: RecordKind::TextEdit,
                    directory_identity: "1:2",
                    entries: vec![EntryInput {
                        rel_path: "notes.txt",
                        before,
                        after,
                        metadata: Some(b"{}"),
                    }],
                    transaction: None,
                    now_ms: now(),
                },
                epoch,
                |_, _| Ok(()),
            )
            .unwrap();
        v.transition(scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        v.finish(scope, &record.id, ChangeState::Succeeded).unwrap();
        v.record(scope, &record.id).unwrap().clone()
    }
    fn entries(
        v: &mut LockedVault,
        scope: &Scope,
        id: &str,
        now: u64,
    ) -> Result<FileRecoveryEntryPageDto, FileRecoveryFailure> {
        match execute_locked(
            v,
            scope,
            &FileRecoveryCommand::QueryEntries {
                recovery_id: id.into(),
                conversation_id: "conversation".into(),
                offset: 0,
            },
            now,
        )? {
            FileRecoveryOutcome::Entries { page } => Ok(page),
            _ => panic!("entries expected"),
        }
    }
    fn diff(
        v: &mut LockedVault,
        scope: &Scope,
        id: &str,
        now: u64,
    ) -> Result<FileRecoveryEntryDiffDto, FileRecoveryFailure> {
        match execute_locked(
            v,
            scope,
            &FileRecoveryCommand::DiffEntry {
                recovery_id: id.into(),
                conversation_id: "conversation".into(),
                entry: 0,
            },
            now,
        )? {
            FileRecoveryOutcome::EntryDiff { diff } => Ok(diff),
            _ => panic!("entry diff expected"),
        }
    }
    fn hunks(
        diff: &FileRecoveryEntryDiffDto,
    ) -> Vec<(FileRecoveryDiffOp, &str, FileRecoveryLineEnding)> {
        let FileRecoveryDiffResult::Hunks { hunks } = &diff.result else {
            panic!("hunks expected")
        };
        hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .map(|line| (line.op, line.text.as_str(), line.ending))
            .collect()
    }

    /// A path of `len` bytes made of characters JSON doubles when escaping.
    fn quoted(prefix: &str, len: usize) -> String {
        format!("{prefix}{}", "\"".repeat(len - prefix.len()))
    }
    fn summary(index: u64, root: u32) -> EntrySummary {
        EntrySummary {
            index,
            root,
            rel_path: quoted(&format!("{index:03}"), 4096),
            change: Some(desk_file_recovery::ChangeKind::Modified),
            protected: true,
            size: Some(u64::MAX),
            diff_available: true,
            export_available: true,
        }
    }
    /// The largest page a vault read can give: 100 entries with 4096-byte
    /// quoted paths across 32 roots with 4096-byte quoted paths.
    fn largest_read(offset: u64) -> EntriesPage {
        EntriesPage {
            total: offset + 250,
            entries: (0..100)
                .map(|i| summary(offset + i, (i % 32) as u32))
                .collect(),
            next_offset: Some(offset + 100),
            record_state: ChangeState::Completed,
            root_paths: (0..32)
                .map(|root| Some(quoted(&format!("/{root:02}"), 4096)))
                .collect(),
        }
    }

    #[test]
    fn entry_pages_end_before_the_entry_that_exceeds_the_encoded_bound() {
        let read = largest_read(100);
        let page = entry_page(read.clone(), 100);
        let encoded = serde_json::to_vec(&page).unwrap().len();
        assert!(encoded <= MAX_ENTRY_PAGE_BYTES, "{encoded}");
        let returned = page.entries.len();
        assert!((1..100).contains(&returned));
        assert_eq!(page.next_offset, Some(100 + returned as u32));
        assert_eq!(page.record_state, "succeeded");
        for (root, path) in page.root_paths.iter().enumerate() {
            let used = page.entries.iter().any(|entry| entry.root == root as u32);
            assert_eq!(
                path.as_ref(),
                used.then(|| read.root_paths[root].as_ref().unwrap())
            );
        }
        // One more entry, with the path of its root, is over the bound.
        let next = &read.entries[returned];
        let mut longer = page.clone();
        longer.entries.push(FileRecoveryEntryDto {
            entry: next.index as u32,
            root: next.root,
            path: next.rel_path.clone(),
            change: Some(FileRecoveryChangeKind::Modified),
            protected: true,
            size_bytes: next.size,
            diff_available: true,
            export_available: true,
        });
        longer.root_paths[next.root as usize] = read.root_paths[next.root as usize].clone();
        assert!(serde_json::to_vec(&longer).unwrap().len() > MAX_ENTRY_PAGE_BYTES);

        // The full device reply in its signaling envelope fits one frame.
        let reply = FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "S-1-5-21-0000000000-0000000000-0000000000-1000".into(),
            outcome: FileRecoveryOutcome::Entries { page },
        };
        let frame = desk_signal_facade::model::signal::SignalingModel::new(
            &uuid::Uuid::new_v4().to_string(),
            desk_signal_facade::model::signal::SignalingType::FileRecoveryManaged,
            None,
            Some(uuid::Uuid::new_v4().to_string()),
            Some(serde_json::to_value(&reply).unwrap()),
            None,
        );
        let frame = serde_json::to_string(&frame).unwrap();
        assert!(frame.len() < desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT);
    }

    #[test]
    fn later_pages_carry_only_the_root_paths_they_use() {
        let read = |offset: u64, root: u32| EntriesPage {
            total: 2,
            entries: vec![EntrySummary {
                rel_path: format!("file-{offset}"),
                ..summary(offset, root)
            }],
            next_offset: None,
            record_state: ChangeState::Completed,
            root_paths: vec![Some("/a".into()), Some("/b".into()), None],
        };
        let first = entry_page(read(0, 0), 0);
        assert_eq!(first.next_offset, Some(1));
        assert_eq!(first.root_paths, [Some("/a".into()), None, None]);
        let second = entry_page(read(1, 1), 1);
        assert_eq!(second.next_offset, None);
        assert_eq!(second.root_paths, [None, Some("/b".into()), None]);
        // A root without a stored path, or a record without paths.
        let third = entry_page(read(1, 2), 1);
        assert_eq!(third.root_paths, [None, None, None]);
        let bare = entry_page(
            EntriesPage {
                root_paths: Vec::new(),
                ..read(0, 1)
            },
            0,
        );
        assert!(bare.root_paths.is_empty());
        assert_eq!(bare.entries.len(), 1);
    }

    #[test]
    fn entry_diffs_are_complete_or_too_large_and_fit_one_frame() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut v = vault.lock().unwrap();
        let s = scope();
        let at = now();
        let modified = edit(&mut v, &s, "edit", Some(b"a\nb\nc\n"), Some(b"a\nB\nc\n"));
        let page = entries(&mut v, &s, &modified.id, at).unwrap();
        assert_eq!(
            page.entries[0].change,
            Some(FileRecoveryChangeKind::Modified)
        );
        assert!(page.entries[0].diff_available);
        let shown = diff(&mut v, &s, &modified.id, at).unwrap();
        assert_eq!(
            (shown.entry, shown.root, shown.path.as_str()),
            (0, 0, "notes.txt")
        );
        let FileRecoveryDiffResult::Hunks { hunks: ref all } = shown.result else {
            panic!("hunks expected")
        };
        assert_eq!((all.len(), all[0].old_start, all[0].new_start), (1, 1, 1));
        use FileRecoveryDiffOp::{Add, Context, Remove};
        use FileRecoveryLineEnding::{Crlf, Lf};
        assert_eq!(
            hunks(&shown),
            [
                (Context, "a", Lf),
                (Remove, "b", Lf),
                (Add, "B", Lf),
                (Context, "c", Lf)
            ]
        );
        // A deletion removes every line.
        let deleted = backup(&mut v, &s, "conversation", "delete", b"one\ntwo\n");
        let shown = diff(&mut v, &s, &deleted.id, at).unwrap();
        assert_eq!(shown.change, FileRecoveryChangeKind::Deleted);
        assert_eq!(hunks(&shown), [(Remove, "one", Lf), (Remove, "two", Lf)]);
        // Only the line ending changed.
        let endings = edit(&mut v, &s, "endings", Some(b"x\n"), Some(b"x\r\n"));
        assert_eq!(
            hunks(&diff(&mut v, &s, &endings.id, at).unwrap()),
            [(Remove, "x", Lf), (Add, "x", Crlf)]
        );
        // A changed region above the comparison bound is too large; its
        // previous version can still be exported.
        let big_before = "x".repeat(70 * 1024);
        let big = edit(&mut v, &s, "big", Some(big_before.as_bytes()), Some(b"y"));
        assert_eq!(
            diff(&mut v, &s, &big.id, at).unwrap().result,
            FileRecoveryDiffResult::TooLarge
        );
        assert!(entries(&mut v, &s, &big.id, at).unwrap().entries[0].export_available);
        // A diff close to its byte bound, with escaped text and the longest
        // path, fits one signaling frame with its envelope.
        let line = "\"\\\u{1}".repeat(30);
        let before: String = (0..350).map(|i| format!("{line}{i}\n")).collect();
        let near = edit(&mut v, &s, "near", Some(before.as_bytes()), Some(b""));
        let mut shown = diff(&mut v, &s, &near.id, at).unwrap();
        let encoded = serde_json::to_vec(&shown).unwrap().len();
        assert!(
            matches!(shown.result, FileRecoveryDiffResult::Hunks { .. })
                && encoded > MAX_ENTRY_DIFF_BYTES * 3 / 4
                && encoded <= MAX_ENTRY_DIFF_BYTES,
            "{encoded}"
        );
        shown.path = quoted("dir/", 4096);
        let frame = desk_signal_facade::model::signal::SignalingModel::new(
            &uuid::Uuid::new_v4().to_string(),
            desk_signal_facade::model::signal::SignalingType::FileRecoveryManaged,
            None,
            Some(uuid::Uuid::new_v4().to_string()),
            Some(
                serde_json::to_value(FileRecoveryReply {
                    authority: "a".repeat(64),
                    os_user: "501".into(),
                    outcome: FileRecoveryOutcome::EntryDiff { diff: shown },
                })
                .unwrap(),
            ),
            None,
        );
        assert!(
            serde_json::to_string(&frame).unwrap().len()
                < desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT
        );
    }

    #[test]
    fn a_record_that_expires_while_it_is_read_is_not_delivered() {
        let root = tempfile::tempdir().unwrap();
        let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
        let mut v = vault.lock().unwrap();
        let s = scope();
        let record = edit(&mut v, &s, "edit", Some(b"secret-marker\n"), Some(b"b\n"));
        let at = record.created_at_ms + 1;
        // Read before the deadline, delivered at it.
        set_delivery_now(Some(record.expires_at_ms));
        let page = entries(&mut v, &s, &record.id, at);
        let shown = diff(&mut v, &s, &record.id, at);
        set_delivery_now(None);
        assert!(matches!(page, Err(FileRecoveryFailure::MaterialExpired)));
        assert!(matches!(shown, Err(FileRecoveryFailure::MaterialExpired)));
        assert!(entries(&mut v, &s, &record.id, at).is_ok());
        assert!(diff(&mut v, &s, &record.id, at).is_ok());
        // An unknown outcome keeps its material past the deadline.
        let unknown = prepare(&mut v, &s, "conversation", "unknown", b"before", at);
        v.transition(&s, &unknown.id, ChangeState::CommitIntent)
            .unwrap();
        v.recover_interrupted(at).unwrap();
        set_delivery_now(Some(unknown.expires_at_ms + 1));
        let page = entries(&mut v, &s, &unknown.id, at);
        set_delivery_now(None);
        let page = page.unwrap();
        assert_eq!(page.record_state, "outcome_unknown");
        assert!(page.entries[0].export_available && page.entries[0].change.is_none());
    }

    #[test]
    fn another_credential_domain_is_only_visible_locally() {
        let root = tempfile::tempdir().unwrap();
        let s = scope();
        let other = Scope {
            authority: "b".repeat(64),
            ..scope()
        };
        let (record, at) = {
            let vault = desk_file_recovery::Vault::open(root.path()).unwrap();
            let mut v = vault.lock().unwrap();
            let record = edit(&mut v, &other, "edit", Some(b"a\n"), Some(b"b\n"));
            let at = record.created_at_ms + 1;
            let FileRecoveryOutcome::Page { page } = execute_locked(
                &mut v,
                &s,
                &FileRecoveryCommand::Query {
                    conversation_id: None,
                    after: None,
                },
                at,
            )
            .unwrap() else {
                panic!("page expected")
            };
            assert!(page.records.is_empty());
            assert!(matches!(
                entries(&mut v, &s, &record.id, at),
                Err(FileRecoveryFailure::MaterialUnavailable)
            ));
            assert!(matches!(
                diff(&mut v, &s, &record.id, at),
                Err(FileRecoveryFailure::MaterialUnavailable)
            ));
            (record, at)
        };
        let _ = at;
        let quota = || open_device_quota(root.path())?.lock();
        use desk_ipc_protocol::local_file_recovery::{
            LocalFileRecoveryCommand as Command, LocalFileRecoveryOutcome as Outcome,
        };
        let Outcome::Entries(page) = local::execute(
            root.path(),
            quota,
            Command::QueryEntries {
                recovery_id: record.id.clone(),
                offset: 0,
            },
        )
        .unwrap() else {
            panic!("entries expected")
        };
        assert_eq!(page.entries[0].path, "notes.txt");
        let Outcome::EntryDiff(shown) = local::execute(
            root.path(),
            quota,
            Command::DiffEntry {
                recovery_id: record.id.clone(),
                entry: 0,
            },
        )
        .unwrap() else {
            panic!("diff expected")
        };
        assert_eq!(
            hunks(&shown),
            [
                (FileRecoveryDiffOp::Remove, "a", FileRecoveryLineEnding::Lf),
                (FileRecoveryDiffOp::Add, "b", FileRecoveryLineEnding::Lf)
            ]
        );
        // The local view rechecks the deadline at delivery as well.
        set_delivery_now(Some(u64::MAX / 2));
        let late = [
            Command::QueryEntries {
                recovery_id: record.id.clone(),
                offset: 0,
            },
            Command::DiffEntry {
                recovery_id: record.id.clone(),
                entry: 0,
            },
        ]
        .map(|command| local::execute(root.path(), quota, command).map(|_| ()));
        set_delivery_now(None);
        for result in late {
            assert_eq!(
                storage_failure(result.unwrap_err()),
                FileRecoveryFailure::MaterialExpired
            );
        }
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::open_device_quota_for;

    #[test]
    fn the_service_and_a_portable_run_keep_separate_quota_ledgers() {
        let root = tempfile::tempdir().unwrap();
        let mut portable = open_device_quota_for(root.path(), false)
            .unwrap()
            .lock()
            .unwrap();
        portable
            .set_policy(desk_file_recovery::Policy {
                retention_days: 3,
                max_bytes: 64 * 1024 * 1024,
            })
            .unwrap();
        drop(portable);
        // The service never reads the portable ledger, and its own starts fresh.
        let service = open_device_quota_for(root.path(), true)
            .unwrap()
            .lock()
            .unwrap();
        assert_ne!(service.policy().retention_days, 3);
        drop(service);
        assert!(root.path().join("file-recovery-quota").is_dir());
        assert!(root.path().join("file-recovery-quota-service").is_dir());
        assert!(
            desk_file_recovery::quota::DeviceQuota::open_named(root.path(), "elsewhere").is_err()
        );
    }
}
