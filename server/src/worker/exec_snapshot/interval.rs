//! One live baseline per opened directory and input. Only the owner of the
//! open directory and frozen ignore rules is allowed to perform the post-scan.
use super::vault::{Enabled, Pending};
use super::{OpenedRoot, now_ms};
use crate::worker::agent::file_reference_store::command_changes::open_snapshot_root;
use crate::worker::session::DeviceWriter;
use desk_agent_protocol::exec::{
    ExecPlan, ExecSnapshotOutcome, InputSnapshotStatus as Status, WorkspaceDelta,
};
use desk_file_recovery::{ScanLimits, Scope, Vault};
use desk_ipc_protocol::message::ExecFileRecoveryBinding;
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};

#[derive(Hash, PartialEq, Eq, Clone)]
struct Key {
    namespace: String,
    conversation: String,
    epoch: u64,
    seq: u64,
    operation: String,
}
type Slot = Arc<OpenedInterval>;
struct OpenedInterval {
    identity: String,
    operation: String,
    budget: Arc<Mutex<ScanLimits>>,
    state: Mutex<Root>,
}
impl Key {
    fn same_input(&self, other: &Self) -> bool {
        self.seq == other.seq
            && self.epoch == other.epoch
            && self.namespace == other.namespace
            && self.conversation == other.conversation
    }
}
struct Root {
    writer: Option<DeviceWriter>,
    pending: Option<Pending>,
    status: Status,
    expires: u64,
}
#[derive(Default)]
pub(super) struct Intervals(Mutex<HashMap<Key, Slot>>);

pub(super) struct Membership {
    owner: Arc<Enabled>,
    scope: Scope,
    generation: String,
    roots: Vec<Slot>,
    unprotected: Option<Unprotected>,
}

fn changed() -> io::Error {
    io::Error::other("command snapshot no longer current")
}

impl Enabled {
    pub(super) fn enter(
        self: &Arc<Self>,
        plan: &ExecPlan,
        binding: ExecFileRecoveryBinding,
        opened: Option<Vec<OpenedRoot>>,
    ) -> io::Result<Membership> {
        let ctx = &binding.recovery;
        let input = ctx.snapshot_input.as_ref().ok_or_else(changed)?;
        if input.operations.len() != plan.snapshot_roots.len()
            || ctx.os_user != crate::file_recovery_service::platform_user::current()?
        {
            return Err(changed());
        }
        let scope = Scope {
            authority: ctx.authority.clone(),
            device: binding.device.clone(),
            os_user: ctx.os_user.clone(),
            owner: binding.owner.clone(),
        };
        let mut membership = Membership {
            owner: self.clone(),
            scope: scope.clone(),
            generation: plan.execution_generation.clone(),
            roots: vec![],
            unprotected: None,
        };
        let vault = Vault::open(&self.data_root)?;
        let directories = match opened {
            Some(d) => d,
            None => plan
                .snapshot_roots
                .iter()
                .map(|root| open_snapshot_root(root).map_err(|_| changed()))
                .collect::<io::Result<Vec<_>>>()?,
        };
        let result = (|| {
            for ((root, dir), op) in plan
                .snapshot_roots
                .iter()
                .zip(directories)
                .zip(&input.operations)
            {
                let key = Key {
                    namespace: scope.namespace(),
                    conversation: ctx.conversation_id.clone(),
                    epoch: ctx.execution_epoch,
                    seq: input.seq,
                    operation: op.clone(),
                };
                let slot = {
                    let mut all = self.inputs.0.lock().map_err(|_| changed())?;
                    let now = now_ms();
                    all.retain(|_, slot| slot.state.try_lock().map_or(true, |s| s.expires > now));
                    if let Some(slot) = all.get(&key) {
                        slot.clone()
                    } else {
                        let mut budget = None;
                        let mut alias = None;
                        for (existing, slot) in all.iter().filter(|(k, _)| k.same_input(&key)) {
                            budget = Some(slot.budget.clone());
                            // A later explicit cwd may consume the original baseline.
                            // A new grant never takes over an older grant's material.
                            if matches!(
                                root,
                                desk_agent_protocol::exec::ExecSnapshotRoot::Cwd { .. }
                            ) && existing.operation == slot.operation
                                && slot.identity == dir.identity
                                && slot.state.try_lock().is_ok_and(|r| r.pending.is_some())
                            {
                                alias = Some(slot.clone());
                                break;
                            }
                        }
                        let slot = alias.unwrap_or_else(|| {
                            Arc::new(OpenedInterval {
                                identity: dir.identity.clone(),
                                operation: op.clone(),
                                budget: budget.unwrap_or_else(|| Arc::new(Mutex::new(self.limits))),
                                state: Mutex::new(Root {
                                    writer: None,
                                    pending: None,
                                    status: Status::Pending,
                                    expires: u64::MAX,
                                }),
                            })
                        });
                        all.insert(key, slot.clone());
                        slot
                    }
                };
                let mut state = slot.state.lock().map_err(|_| changed())?;
                if slot.identity != dir.identity {
                    return Err(changed());
                }
                vault
                    .lock()?
                    .require_open_input(&scope, &ctx.conversation_id, input.seq)?;
                if state.pending.is_none() && matches!(state.status, Status::Pending) {
                    let parents =
                        crate::worker::agent::file_reference_store::command_changes::ancestor_ids(
                            &dir.path,
                        );
                    let writer = DeviceWriter::enter(
                        self.quota.as_ref(),
                        vec![(dir.identity.clone(), parents)],
                        false,
                    )?;
                    let mut single = binding.clone();
                    single.recovery.snapshot_input.as_mut().unwrap().operations = vec![op.clone()];
                    let mut first = plan.clone();
                    first.snapshot_roots = vec![root.clone()];
                    let mut budget = slot.budget.lock().map_err(|_| changed())?;
                    let start = std::time::Instant::now();
                    let prepared =
                        self.prepare_limited(&first, Some(single), Some(vec![dir]), *budget);
                    budget.max_duration = budget.max_duration.saturating_sub(start.elapsed());
                    match prepared {
                        Ok(pending) => {
                            budget.max_files =
                                budget.max_files.saturating_sub(pending.file_count());
                            state.expires = vault
                                .lock()?
                                .record(&scope, pending.recovery_id())
                                .ok_or_else(changed)?
                                .expires_at_ms;
                            state.pending = Some(pending);
                            state.writer = writer;
                        }
                        Err(reason) => {
                            if let Some(writer) = writer {
                                writer.finish()?;
                            }
                            state.status = Status::Skipped { reason };
                            state.expires = now_ms().saturating_add(86_400_000);
                        }
                    }
                }
                if let Some(pending) = state.pending.as_ref() {
                    if !vault.lock()?.join_input(
                        &scope,
                        pending.recovery_id(),
                        &self.executor,
                        &plan.execution_generation,
                        now_ms(),
                    )? {
                        return Err(changed());
                    }
                    membership.roots.push(slot.clone());
                } else if !matches!(state.status, Status::Skipped { .. }) {
                    return Err(changed());
                }
            }
            let mut skipped = Vec::new();
            for (root, op) in plan.snapshot_roots.iter().zip(&input.operations) {
                let current = open_snapshot_root(root).map_err(|_| changed())?;
                let key = Key {
                    namespace: scope.namespace(),
                    conversation: ctx.conversation_id.clone(),
                    epoch: ctx.execution_epoch,
                    seq: input.seq,
                    operation: op.clone(),
                };
                let slot = self
                    .inputs
                    .0
                    .lock()
                    .map_err(|_| changed())?
                    .get(&key)
                    .cloned()
                    .ok_or_else(changed)?;
                let state = slot.state.lock().map_err(|_| changed())?;
                if slot.identity != current.identity {
                    return Err(changed());
                }
                if matches!(state.status, Status::Skipped { .. }) {
                    let parents =
                        crate::worker::agent::file_reference_store::command_changes::ancestor_ids(
                            &current.path,
                        );
                    skipped.push((current.identity, parents));
                }
            }
            if !skipped.is_empty() {
                membership.unprotected = Some(Unprotected::begin(self, skipped)?);
            }
            Ok(())
        })();
        if let Err(e) = result {
            membership.exit(false);
            return Err(e);
        }
        Ok(membership)
    }

    pub(crate) fn native_status(
        &self,
        scope: &Scope,
        conversation: &str,
        epoch: u64,
        seq: u64,
        operations: &[String],
        seal: bool,
    ) -> io::Result<Status> {
        let vault = Vault::open(&self.data_root)?;
        let mut guard = vault.lock()?;
        if guard.is_deleted(scope, conversation) {
            return Err(changed());
        }
        guard.require_execution_epoch(epoch)?;
        if seal {
            guard.seal_input(scope, conversation, seq, epoch)?;
        }
        Ok(
            match guard.native_delta(scope, conversation, seq, operations)? {
                None => Status::Pending,
                Some(net) => Status::Observed {
                    delta: workspace_delta(net),
                },
            },
        )
    }

    pub(crate) fn status(
        &self,
        scope: &Scope,
        conversation: &str,
        epoch: u64,
        seq: u64,
        operation: &str,
        seal: bool,
    ) -> io::Result<Status> {
        let vault = Vault::open(&self.data_root)?;
        {
            let mut guard = vault.lock()?;
            if guard.is_deleted(scope, conversation) {
                return Err(changed());
            }
            guard.require_execution_epoch(epoch)?;
            if seal {
                guard.seal_input(scope, conversation, seq, epoch)?;
            }
        }
        let key = Key {
            namespace: scope.namespace(),
            conversation: conversation.into(),
            epoch,
            seq,
            operation: operation.into(),
        };
        let Some(slot) = self
            .inputs
            .0
            .lock()
            .map_err(|_| changed())?
            .get(&key)
            .cloned()
        else {
            // A worker restart loses open handles, but a committed change table
            // needs neither a new scan nor a new directory authorization.
            let guard = vault.lock()?;
            let Some(record) = guard
                .operation_record(scope, conversation, operation)?
                .filter(|r| {
                    r.storage_epoch == epoch
                        && r.change == desk_file_recovery::ChangeState::Completed
                        && r.material == desk_file_recovery::MaterialState::Saved
                        && !r.discard_requested
                        && r.expires_at_ms > now_ms()
                })
            else {
                return Ok(Status::Missing);
            };
            let Some(input) = record.participation().filter(|i| i.seq == seq) else {
                return Ok(Status::Missing);
            };
            let snapshot = record.snapshot.as_ref().ok_or_else(changed)?;
            let roots = serde_json::from_str(input.report_roots.as_deref().ok_or_else(changed)?)?;
            let report = super::taken(
                record.id.clone(),
                snapshot.started_at_ms,
                snapshot.finished_at_ms.ok_or_else(changed)?,
                roots,
                guard.snapshot_changes(record)?,
            );
            return Ok(Status::Finished {
                delta: workspace_delta(input.net.ok_or_else(changed)?),
                overlap: input.overlap || input.device_pending,
                report: Box::new(report),
            });
        };
        let mut state = slot.state.lock().map_err(|_| changed())?;
        if state.expires <= now_ms() {
            return Ok(Status::Missing);
        }
        if state.pending.is_some() {
            state.finish_if_ready(&vault, scope)?;
        }
        if operation != slot.operation && !matches!(state.status, Status::Pending) {
            // Only the original root may issue a report and restore handles.
            return Ok(Status::Abandoned);
        }
        Ok(state.status.clone())
    }
}

impl Membership {
    pub(super) fn exit(self, ran: bool) {
        if let Some(writer) = self.unprotected {
            writer.finish();
        }
        for slot in self.roots {
            let result = (|| -> io::Result<()> {
                let mut state = slot.state.lock().map_err(|_| changed())?;
                let pending = state.pending.as_ref().ok_or_else(changed)?;
                let vault = Vault::open(&self.owner.data_root)?;
                let ready = vault.lock()?.leave_input(
                    &self.scope,
                    pending.recovery_id(),
                    &self.owner.executor,
                    &self.generation,
                    ran,
                )?;
                if ready {
                    state.finish_if_ready(&vault, &self.scope)?
                }
                Ok(())
            })();
            if let Err(error) = result {
                log::warn!(
                    "input snapshot exit could not be settled: {:?}",
                    error.kind()
                )
            }
        }
    }
}

impl Root {
    fn finish_if_ready(&mut self, vault: &Vault, scope: &Scope) -> io::Result<()> {
        let id = self.pending.as_ref().ok_or_else(changed)?.recovery_id();
        let ran = {
            let guard = vault.lock()?;
            let input = guard
                .record(scope, id)
                .and_then(|r| r.participation())
                .ok_or_else(changed)?;
            if !input.ready() {
                return Ok(());
            }
            input.ran
        };
        let mut net = desk_file_recovery::WorkspaceDelta::Unknown;
        let result = self.pending.take().unwrap().settle(ran, &mut net);
        let external = self
            .writer
            .take()
            .is_some_and(|writer| writer.finish().unwrap_or(true));
        self.status = match result {
            None => Status::Abandoned,
            Some(report) => match report.snapshot {
                ExecSnapshotOutcome::Skipped(reason) => Status::Skipped { reason },
                ExecSnapshotOutcome::Taken => {
                    // Concurrent membership can still change while the scanner runs.
                    let overlap = vault.lock()?.confirm_device_writers(
                        scope,
                        report.recovery_id.as_deref().ok_or_else(changed)?,
                        external,
                    )?;
                    let delta = workspace_delta(net);
                    Status::Finished {
                        delta,
                        overlap,
                        report: Box::new(report),
                    }
                }
            },
        };
        Ok(())
    }
}

fn workspace_delta(net: desk_file_recovery::WorkspaceDelta) -> WorkspaceDelta {
    match net {
        desk_file_recovery::WorkspaceDelta::Changed => WorkspaceDelta::Changed,
        desk_file_recovery::WorkspaceDelta::Unchanged => WorkspaceDelta::Unchanged,
        desk_file_recovery::WorkspaceDelta::Unknown => WorkspaceDelta::Unknown,
    }
}

pub(super) struct Unprotected {
    device: Option<DeviceWriter>,
    vault: Vault,
    id: String,
}
impl Unprotected {
    fn begin(owner: &Enabled, roots: Vec<(String, Option<Vec<String>>)>) -> io::Result<Self> {
        let vault = Vault::open(&owner.data_root)?;
        let user = crate::file_recovery_service::platform_user::current()?;
        let device = DeviceWriter::enter(owner.quota.as_ref(), roots.clone(), false)?;
        match vault
            .lock()
            .and_then(|mut v| v.enter_unprotected(&user, roots))
        {
            Ok(id) => Ok(Self { device, vault, id }),
            Err(e) => {
                if let Some(writer) = device {
                    let _ = writer.finish();
                }
                Err(e)
            }
        }
    }
    pub(super) fn track(owner: &Enabled, plan: &ExecPlan) -> io::Result<Self> {
        let roots = plan
            .snapshot_roots
            .iter()
            .map(|root| {
                let dir = open_snapshot_root(root).ok()?;
                let parents =
                    crate::worker::agent::file_reference_store::command_changes::ancestor_ids(
                        &dir.path,
                    );
                Some((dir.identity, parents))
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        Self::begin(owner, roots)
    }
    pub(super) fn finish(self) {
        if let Some(writer) = self.device
            && let Err(e) = writer.finish()
        {
            log::warn!("device writer settlement failed: {:?}", e.kind());
        }
        if let Err(err) = self
            .vault
            .lock()
            .and_then(|mut v| v.exit_unprotected(&self.id))
        {
            log::warn!("unable to settle unprotected writer: {:?}", err.kind());
        }
    }
}
