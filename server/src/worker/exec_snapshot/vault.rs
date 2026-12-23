//! The recovery-storage side of a command snapshot: opening and checking the
//! roots, `begin_snapshot` before the spawn and `finish_snapshot` (or
//! `abandon_snapshot`) after it. Every path that does not end in a completed
//! record clears the operation's quota reservation under the vault lock.
use std::io;
use std::path::PathBuf;

use desk_agent_protocol::exec::{ExecFileChangeRoot, ExecPlan, ExecSnapshotSkipReason};
use desk_file_recovery::{
    Executor, PendingSnapshot, Record, ScanLimits, Scope, SnapshotBegin, SnapshotFinish,
    SnapshotRequest, SnapshotRoot, Vault,
};
use desk_ipc_protocol::message::ExecFileRecoveryBinding;

use super::{
    ProtectedRoots, command_display, now_ms, root_display_path, skip_reason, skipped, taken,
};
use crate::worker::agent::file_reference_store::command_changes::{
    CommandDirectory, open_snapshot_root,
};
use crate::worker::agent::file_reference_store::text_mutation::RecoveryContext;
use crate::worker::session::QuotaClient;

pub(super) struct Enabled {
    pub(super) data_root: PathBuf,
    /// Always present outside unit tests.
    pub(super) quota: Option<QuotaClient>,
    pub(super) executor: Executor,
    protected: ProtectedRoots,
    pub(super) limits: ScanLimits,
    pub(super) inputs: super::interval::Intervals,
}

/// A snapshot taken before the spawn, waiting for the command to end.
pub(crate) struct Pending {
    vault: Vault,
    context: RecoveryContext,
    pending: PendingSnapshot,
    roots: Vec<ExecFileChangeRoot>,
}

/// A fresh operation key per independently durable publication. A delayed
/// settlement can only clear its own reservation, never a later batch.
struct StageQuota<'a> {
    client: Option<&'a QuotaClient>,
    stage: Option<Record>,
}
impl<'a> StageQuota<'a> {
    fn new(client: Option<&'a QuotaClient>) -> Self {
        Self {
            client,
            stage: None,
        }
    }
}
impl desk_file_recovery::SnapshotQuota for StageQuota<'_> {
    fn reserve(&mut self, record: &Record, bytes: u64) -> io::Result<()> {
        let Some(client) = self.client else {
            if cfg!(test) {
                return Ok(());
            }
            return Err(io::Error::other("device backup quota is unavailable"));
        };
        let stage = self.stage.get_or_insert_with(|| {
            let mut stage = record.clone();
            stage.operation = format!("snapshot-{}-{}", record.id, record.revision);
            stage
        });
        client.reserve(stage, bytes)
    }
    fn published(&mut self, vault: &mut desk_file_recovery::LockedVault) -> io::Result<bool> {
        if let Some(client) = self.client {
            let usage = vault.usage_report();
            if !client.settle(self.stage.as_ref(), &usage)? {
                return Err(io::Error::other("snapshot quota revision not accepted"));
            }
            vault.acknowledge_settlement(&usage)?;
        }
        self.stage = None;
        Ok(true)
    }
}

/// Clear the operation's reservation after a run that left no completed
/// record.
fn clear(context: &RecoveryContext) {
    match Vault::open(&context.data_root).and_then(|vault| vault.lock()) {
        Ok(mut locked) => context.settle_operation(&mut locked),
        Err(cause) => log::warn!(
            "command snapshot reservation not cleared; reconciliation will clear it: kind={:?}",
            cause.kind()
        ),
    }
}

impl Enabled {
    pub(super) fn start(
        data_root: PathBuf,
        quota: Option<QuotaClient>,
        protected: ProtectedRoots,
    ) -> io::Result<Self> {
        let executor = Vault::open(&data_root)?.start_executor()?;
        Ok(Self {
            data_root,
            quota,
            executor,
            protected,
            limits: ScanLimits::default(),
            inputs: Default::default(),
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn for_test(
        data_root: PathBuf,
        protected: ProtectedRoots,
        limits: ScanLimits,
    ) -> io::Result<Self> {
        let mut enabled = Self::start(data_root, None, protected)?;
        enabled.limits = limits;
        Ok(enabled)
    }

    /// Open the plan's roots (unless a sandboxed launch already opened them,
    /// in plan order) and scan them. Blocking.
    pub(super) fn prepare(
        &self,
        plan: &ExecPlan,
        binding: Option<ExecFileRecoveryBinding>,
        opened: Option<Vec<CommandDirectory>>,
    ) -> Result<Pending, ExecSnapshotSkipReason> {
        self.prepare_limited(plan, binding, opened, self.limits)
    }

    pub(super) fn prepare_limited(
        &self,
        plan: &ExecPlan,
        binding: Option<ExecFileRecoveryBinding>,
        opened: Option<Vec<CommandDirectory>>,
        limits: ScanLimits,
    ) -> Result<Pending, ExecSnapshotSkipReason> {
        let binding = binding.ok_or(ExecSnapshotSkipReason::StorageUnavailable)?;
        let os_user = crate::file_recovery_service::platform_user::current()
            .map_err(|_| ExecSnapshotSkipReason::StorageUnavailable)?;
        if binding.recovery.os_user != os_user {
            return Err(ExecSnapshotSkipReason::StorageUnavailable);
        }
        let opened = match opened {
            Some(opened) => opened,
            None => plan
                .snapshot_roots
                .iter()
                .map(open_snapshot_root)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ExecSnapshotSkipReason::RootUnavailable)?,
        };
        let mut directories = Vec::with_capacity(opened.len());
        for directory in opened {
            if self.protected.refuses(&directory.path) {
                return Err(ExecSnapshotSkipReason::ProtectedRoot);
            }
            if directories
                .iter()
                .any(|other: &CommandDirectory| other.identity == directory.identity)
            {
                return Err(ExecSnapshotSkipReason::RootUnavailable);
            }
            directories.push(directory);
        }
        let input = binding.recovery.snapshot_input;
        let context = RecoveryContext {
            input_seq: input.as_ref().map(|i| i.seq),
            #[cfg(test)]
            _test_data: None,
            execution_epoch: binding.recovery.execution_epoch,
            data_root: self.data_root.clone(),
            quota: self.quota.clone(),
            scope: Scope {
                authority: binding.recovery.authority,
                device: binding.device,
                owner: binding.owner,
                os_user,
            },
            conversation_id: binding.recovery.conversation_id,
            operation_id: input
                .as_ref()
                .and_then(|i| i.operations.first())
                .cloned()
                .unwrap_or_else(|| plan.execution_generation.clone()),
            generation: plan.execution_generation.clone(),
        };
        // Clock, policy and resumable epoch maintenance, under its own guard.
        drop(
            context
                .open_vault()
                .map_err(|_| ExecSnapshotSkipReason::StorageUnavailable)?,
        );
        let vault =
            Vault::open(&self.data_root).map_err(|_| ExecSnapshotSkipReason::StorageUnavailable)?;
        let command = command_display(plan);
        let display_paths: Vec<Option<String>> = directories
            .iter()
            .map(|directory| root_display_path(&directory.path))
            .collect();
        let roots: Vec<_> = plan
            .snapshot_roots
            .iter()
            .cloned()
            .zip(&directories)
            .map(|(root, directory)| ExecFileChangeRoot {
                root,
                directory: directory.reference.clone(),
            })
            .collect();
        let request = SnapshotRequest {
            report_roots: input
                .as_ref()
                .map(|_| serde_json::to_string(&roots).expect("command roots")),
            ancestors: directories.iter().try_fold(Vec::new(), |mut ids, dir| {
                ids.extend(
                    crate::worker::agent::file_reference_store::command_changes::ancestor_ids(
                        &dir.path,
                    )?,
                );
                Some(ids)
            }),
            input_seq: input.as_ref().map(|i| i.seq),
            scope: context.scope.clone(),
            conversation: &context.conversation_id,
            operation: &context.operation_id,
            generation: &context.generation,
            command: Some(&command),
            executor: &self.executor,
            roots: directories
                .iter()
                .zip(&display_paths)
                .map(|(directory, display_path)| SnapshotRoot {
                    directory: &directory.handle,
                    directory_identity: &directory.identity,
                    display_path: display_path.as_deref(),
                })
                .collect(),
            expected_epoch: context.execution_epoch,
            now_ms: now_ms(),
            limits,
        };
        let begun =
            vault.begin_snapshot_accounted(request, &mut StageQuota::new(self.quota.as_ref()));
        match begun {
            Ok(SnapshotBegin::Taken(pending)) => Ok(Pending {
                roots,
                vault,
                context,
                pending,
            }),
            Ok(SnapshotBegin::Skipped(reason)) => {
                clear(&context);
                Err(skip_reason(reason))
            }
            Err(cause) => {
                log::warn!(
                    "command snapshot not taken: recovery storage error kind={:?}",
                    cause.kind()
                );
                clear(&context);
                Err(ExecSnapshotSkipReason::StorageUnavailable)
            }
        }
    }
}

impl Pending {
    pub(super) fn file_count(&self) -> usize {
        self.pending.files().into_iter().sum::<u64>() as usize
    }

    pub(super) fn recovery_id(&self) -> &str {
        self.pending.record_id()
    }

    /// Rescan after the command ended (`ran`) and build its report, or
    /// abandon the snapshot of a command that never started. Blocking.
    pub(super) fn finish(self, ran: bool) -> Option<desk_agent_protocol::exec::ExecFileChanges> {
        self.settle(ran, &mut desk_file_recovery::WorkspaceDelta::Unknown)
    }

    pub(super) fn settle(
        self,
        ran: bool,
        delta: &mut desk_file_recovery::WorkspaceDelta,
    ) -> Option<desk_agent_protocol::exec::ExecFileChanges> {
        let Self {
            vault,
            context,
            pending,
            roots,
        } = self;
        let started_at = pending.started_at_ms();
        if !ran {
            match vault.abandon_snapshot(pending, false, now_ms()) {
                Ok(mut locked) => context.settle_operation(&mut locked),
                Err(_) => clear(&context),
            }
            return None;
        }
        let quota = context.quota.clone();
        match vault.finish_snapshot_accounted(
            pending,
            now_ms(),
            &mut StageQuota::new(quota.as_ref()),
        ) {
            Ok((mut locked, finish)) => {
                context.settle_operation(&mut locked);
                Some(match finish {
                    SnapshotFinish::Taken {
                        record,
                        changes,
                        net,
                    } => {
                        *delta = net;
                        let (started, finished) =
                            record
                                .snapshot
                                .as_ref()
                                .map_or((started_at, now_ms()), |state| {
                                    (
                                        state.started_at_ms,
                                        state.finished_at_ms.unwrap_or_else(now_ms),
                                    )
                                });
                        taken(record.id, started, finished, roots, changes)
                    }
                    SnapshotFinish::Unchanged {
                        net,
                        id,
                        started_at_ms,
                        finished_at_ms,
                    } => {
                        *delta = net;
                        taken(id, started_at_ms, finished_at_ms, roots, Vec::new())
                    }
                    SnapshotFinish::Skipped(reason) => skipped(skip_reason(reason), started_at),
                    SnapshotFinish::Discarded => {
                        skipped(ExecSnapshotSkipReason::StorageUnavailable, started_at)
                    }
                })
            }
            Err(cause) => {
                // The record is already an unknown outcome: exportable, not
                // restorable.
                log::warn!(
                    "command snapshot not finished: recovery storage error kind={:?}",
                    cause.kind()
                );
                clear(&context);
                Some(skipped(
                    ExecSnapshotSkipReason::StorageUnavailable,
                    started_at,
                ))
            }
        }
    }
}
