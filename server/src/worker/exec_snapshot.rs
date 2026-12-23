//! Best-effort directory snapshots around a mutating AI command.
//!
//! The trusted central seals snapshot roots into the plan of a mutating AI
//! command. Around the spawn the worker:
//! 1. opens every root without following its final component (a granted
//!    directory through its device-issued reference, the working directory by
//!    its canonical path) and refuses protected roots; a sandboxed plan's
//!    roots are already opened and checked as its write roots and are reused;
//! 2. scans the roots and stores their text files before the command is
//!    spawned (`begin_snapshot`); the scan is not part of `timeout_ms`;
//! 3. after the command exited, timed out or was cancelled, rescans the roots
//!    against the pre-run scan (`finish_snapshot`) and reports the differences
//!    as [`ExecFileChanges`], bounded to [`MAX_EXEC_FILE_CHANGES_BYTES`].
//!
//! A command that never started abandons its snapshot and reports nothing. A
//! worker that dies mid-run leaves a pending record whose executor lock is
//! released; maintenance marks it as an unknown outcome, which can be
//! exported but not restored. No snapshot is taken when the worker runs as the
//! system identity, and none for a daemon-owned root PTY.
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use desk_agent_protocol::exec::{
    ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot, ExecFileChanges, ExecPlan,
    ExecSandboxMode, ExecSnapshotOutcome, ExecSnapshotSkipReason, MAX_EXEC_FILE_CHANGES_BYTES,
    is_snapshot_relative_path,
};
use desk_agent_protocol::{AgentOutcome, OperationOutput};
use desk_ipc_protocol::message::ExecFileRecoveryBinding;

use crate::worker::exec_sandbox::{ExecLaunch, ExecSandbox, SandboxError};

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod interval;
mod protected;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod vault;

pub(crate) use protected::ProtectedRoots;

/// Snapshot facilities of one worker instance.
#[derive(Clone)]
pub(crate) struct ExecSnapshots(Availability);

#[derive(Clone)]
enum Availability {
    /// The worker has no private data directory or recovery storage.
    Unavailable,
    /// The worker runs as the system identity.
    SystemIdentity,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    Enabled(Arc<vault::Enabled>),
}

impl ExecSnapshots {
    pub(crate) fn control(
        &self,
        payload: &desk_ipc_protocol::message::FileRecoveryRequestPayload,
    ) -> desk_agent_protocol::file_recovery::FileRecoveryReply {
        use desk_agent_protocol::file_recovery::*;
        let authority = payload.authority.clone();
        let os_user = crate::file_recovery_service::platform_user::current().unwrap_or_default();
        let request = &payload.request;
        let outcome = (|| {
            let FileRecoveryCommand::InputSnapshot {
                conversation_id,
                seq,
                epoch,
                operation_id,
                native_operations,
                phase,
            } = &request.command
            else {
                return Err(FileRecoveryFailure::InvalidRequest);
            };
            if os_user.is_empty()
                || request.expected_os_user.as_ref() != Some(&os_user)
                || request.expected_authority.as_ref() != Some(&authority)
            {
                return Err(FileRecoveryFailure::IdentityChanged);
            }
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            if let Availability::Enabled(owner) = &self.0 {
                let scope = desk_file_recovery::Scope {
                    authority: authority.clone(),
                    device: payload.device_id.clone(),
                    owner: payload.actor_id.clone(),
                    os_user: os_user.clone(),
                };
                let status = if !native_operations.is_empty() {
                    owner.native_status(
                        &scope,
                        conversation_id,
                        *epoch,
                        *seq,
                        native_operations,
                        *phase == SnapshotPhase::Seal,
                    )
                } else {
                    owner.status(
                        &scope,
                        conversation_id,
                        *epoch,
                        *seq,
                        operation_id,
                        *phase == SnapshotPhase::Seal,
                    )
                }
                .map_err(crate::file_recovery_service::storage_failure)?;
                return Ok(FileRecoveryOutcome::InputSnapshot {
                    operation_id: operation_id.clone(),
                    status: Box::new(status),
                });
            }
            Err(FileRecoveryFailure::StorageUnavailable)
        })()
        .unwrap_or_else(|reason| FileRecoveryOutcome::Unavailable { reason });
        FileRecoveryReply {
            authority,
            os_user,
            outcome,
        }
    }

    pub(crate) fn unavailable() -> Self {
        Self(Availability::Unavailable)
    }

    /// Register this worker as a snapshot executor for its lifetime. Blocks on
    /// the recovery storage lock.
    pub(crate) fn start(
        user_session: bool,
        data_root: Option<PathBuf>,
        quota: crate::worker::session::QuotaClient,
        protected: ProtectedRoots,
    ) -> Self {
        if !user_session || runs_as_system_identity() {
            return Self(Availability::SystemIdentity);
        }
        let Some(data_root) = data_root else {
            return Self::unavailable();
        };
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        match vault::Enabled::start(data_root, Some(quota), protected) {
            Ok(enabled) => Self(Availability::Enabled(Arc::new(enabled))),
            Err(cause) => {
                log::warn!(
                    "command snapshots unavailable: recovery storage error kind={:?}",
                    cause.kind()
                );
                Self::unavailable()
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = (data_root, quota, protected);
            Self::unavailable()
        }
    }

    async fn run_unprotected<F, Fut>(
        &self,
        plan: &ExecPlan,
        started: Arc<AtomicBool>,
        launch: ExecLaunch,
        execute: F,
    ) -> AgentOutcome
    where
        F: FnOnce(Arc<AtomicBool>, ExecLaunch) -> Fut,
        Fut: Future<Output = AgentOutcome>,
    {
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        let writer = if let Availability::Enabled(enabled) = &self.0 {
            let owner = Arc::clone(enabled);
            let plan = plan.clone();
            match tokio::task::spawn_blocking(move || interval::Unprotected::track(&owner, &plan))
                .await
            {
                Ok(Ok(writer)) => Some(writer),
                _ => {
                    return execute(
                        started,
                        ExecLaunch::Refused(SandboxError::Restriction(
                            "cannot coordinate command with file restore".into(),
                        )),
                    )
                    .await;
                }
            }
        } else {
            None
        };
        let outcome = execute(Arc::clone(&started), launch).await;
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if let Some(writer) = writer
            && (!started.load(Ordering::Acquire)
                || matches!(&outcome,AgentOutcome::Ok(OperationOutput::Exec(output)) if !output.outcome_unknown()))
        {
            let _ = tokio::task::spawn_blocking(move || writer.finish()).await;
        }
        outcome
    }

    /// Run `execute` around the plan's sandbox and snapshot and attach the
    /// change report to its output. `execute` receives how to launch the
    /// command and sets the flag it receives once the command was spawned.
    ///
    /// A sandboxed plan opens and checks its write roots first, independently
    /// of the recovery binding; a failure there is handed to `execute` as a
    /// refusal and no snapshot is taken. The snapshot then reuses the opened
    /// directories, so its roots are the write roots by identity; its own
    /// problems only skip it.
    pub(crate) async fn run<F, Fut>(
        &self,
        plan: &ExecPlan,
        binding: Option<ExecFileRecoveryBinding>,
        sandbox: &Arc<ExecSandbox>,
        execute: F,
    ) -> AgentOutcome
    where
        F: FnOnce(Arc<AtomicBool>, ExecLaunch) -> Fut,
        Fut: Future<Output = AgentOutcome>,
    {
        let started = Arc::new(AtomicBool::new(false));
        let (launch, opened) = match plan.sandbox_mode {
            ExecSandboxMode::Unrestricted => (ExecLaunch::Unrestricted, None),
            ExecSandboxMode::Sandboxed => match launch_sandboxed(sandbox, plan).await {
                Ok((launch, opened)) => (launch, Some(opened)),
                Err(error) => {
                    log::warn!(
                        "sandboxed command refused: template={} error={error}",
                        plan.template_id
                    );
                    return execute(started, ExecLaunch::Refused(error)).await;
                }
            },
        };
        if plan.snapshot_roots.is_empty() {
            if plan.sandbox_mode == ExecSandboxMode::Unrestricted {
                return self.run_unprotected(plan, started, launch, execute).await;
            }
            return execute(started, launch).await;
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        let (launch, opened) = if let Some(root) =
            desk_agent_protocol::exec::implicit_working_directory(
                plan.cwd.as_deref(),
                &plan.snapshot_roots,
            ) {
            let root = root.clone();
            match tokio::task::spawn_blocking(move || {
                let roots = match opened {
                    Some(roots) => roots,
                    None => vec![crate::worker::agent::file_reference_store::command_changes::open_snapshot_root(&root)
                        .map_err(|e| SandboxError::RootUnavailable(e.message))?],
                };
                let directory = crate::worker::exec_sandbox::LaunchDirectory {
                    path: roots[0].path.clone(),
                    _handle: roots[0].handle.try_clone().map_err(|e| SandboxError::RootUnavailable(e.to_string()))?,
                };
                Ok((ExecLaunch::InDirectory(Box::new(launch), Box::new(directory)), Some(roots)))
            })
            .await
            .unwrap_or_else(|e| Err(SandboxError::Restriction(e.to_string())))
            {
                Ok(result) => result,
                Err(error) => return execute(started, ExecLaunch::Refused(error)).await,
            }
        } else {
            (launch, opened)
        };
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if let (Availability::Enabled(enabled), Some(scope)) = (&self.0, binding.as_ref())
            && scope.recovery.snapshot_input.is_some()
        {
            let owner = Arc::clone(enabled);
            let scope = scope.clone();
            let frozen = plan.clone();
            let timer = std::time::Instant::now();
            let admitted =
                tokio::task::spawn_blocking(move || owner.enter(&frozen, scope, opened)).await;
            log::debug!(
                "input snapshot generation={} prepare_ms={}",
                plan.execution_generation,
                timer.elapsed().as_millis()
            );
            let Ok(Ok(membership)) = admitted else {
                return execute(
                    started,
                    ExecLaunch::Refused(SandboxError::RootUnavailable(
                        "input closed or command directory changed".into(),
                    )),
                )
                .await;
            };
            let outcome = execute(Arc::clone(&started), launch).await;
            let ran = started.load(Ordering::Acquire);
            if !ran
                || matches!(&outcome,AgentOutcome::Ok(OperationOutput::Exec(output)) if !output.outcome_unknown())
            {
                let _ = tokio::task::spawn_blocking(move || membership.exit(ran)).await;
            }
            return outcome;
        }
        let begun_at = now_ms();
        let timer = std::time::Instant::now();
        let prepared = self.prepare(plan, binding, opened).await;
        log::debug!(
            "command snapshot generation={} prepare_ms={} prepared={}",
            plan.execution_generation,
            timer.elapsed().as_millis(),
            prepared.is_ok()
        );
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        let launch = if matches!(launch, ExecLaunch::InDirectory(..)) {
            let root = plan.snapshot_roots[0].clone();
            match tokio::task::spawn_blocking(move || {
                crate::worker::agent::file_reference_store::command_changes::open_snapshot_root(
                    &root,
                )
            })
            .await
            {
                Ok(Ok(_)) => launch,
                _ => ExecLaunch::Refused(SandboxError::RootUnavailable(
                    "working directory changed before launch".into(),
                )),
            }
        } else {
            launch
        };
        match prepared {
            Err(reason) => {
                let outcome = self.run_unprotected(plan, started, launch, execute).await;
                attach(outcome, Some(skipped(reason, begun_at)))
            }
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Ok(pending) => {
                let outcome = execute(Arc::clone(&started), launch).await;
                let ran = started.load(Ordering::Acquire);
                let finish = std::time::Instant::now();
                let report = tokio::task::spawn_blocking(move || pending.finish(ran))
                    .await
                    .unwrap_or_else(|_| {
                        Some(skipped(
                            ExecSnapshotSkipReason::StorageUnavailable,
                            begun_at,
                        ))
                    });
                log::debug!(
                    "command snapshot generation={} finish_ms={}",
                    plan.execution_generation,
                    finish.elapsed().as_millis()
                );
                attach(outcome, report)
            }
        }
    }

    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    async fn prepare(
        &self,
        plan: &ExecPlan,
        binding: Option<ExecFileRecoveryBinding>,
        opened: Option<Vec<OpenedRoot>>,
    ) -> Result<vault::Pending, ExecSnapshotSkipReason> {
        let enabled = match &self.0 {
            Availability::Unavailable => return Err(ExecSnapshotSkipReason::StorageUnavailable),
            Availability::SystemIdentity => return Err(ExecSnapshotSkipReason::SystemIdentity),
            Availability::Enabled(enabled) => Arc::clone(enabled),
        };
        let plan = plan.clone();
        tokio::task::spawn_blocking(move || enabled.prepare(&plan, binding, opened))
            .await
            .unwrap_or(Err(ExecSnapshotSkipReason::StorageUnavailable))
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    async fn prepare(
        &self,
        _plan: &ExecPlan,
        _binding: Option<ExecFileRecoveryBinding>,
        _opened: Option<Vec<OpenedRoot>>,
    ) -> Result<std::convert::Infallible, ExecSnapshotSkipReason> {
        Err(match self.0 {
            Availability::SystemIdentity => ExecSnapshotSkipReason::SystemIdentity,
            Availability::Unavailable => ExecSnapshotSkipReason::StorageUnavailable,
        })
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
type OpenedRoot = crate::worker::agent::file_reference_store::command_changes::CommandDirectory;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
type OpenedRoot = std::convert::Infallible;

/// Open, check and prepare the write roots of a sandboxed plan.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
async fn launch_sandboxed(
    sandbox: &Arc<ExecSandbox>,
    plan: &ExecPlan,
) -> Result<(ExecLaunch, Vec<OpenedRoot>), SandboxError> {
    let sandbox = Arc::clone(sandbox);
    let plan = plan.clone();
    tokio::task::spawn_blocking(move || sandbox.launch(&plan))
        .await
        .unwrap_or_else(|error| Err(SandboxError::Restriction(error.to_string())))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
async fn launch_sandboxed(
    _sandbox: &Arc<ExecSandbox>,
    _plan: &ExecPlan,
) -> Result<(ExecLaunch, Vec<OpenedRoot>), SandboxError> {
    Err(SandboxError::Unsupported(
        desk_agent_protocol::exec::ExecSandboxUnsupportedReason::NotImplemented,
    ))
}

#[cfg(unix)]
fn runs_as_system_identity() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(windows)]
fn runs_as_system_identity() -> bool {
    desk_file_recovery::windows::current_user_sid().is_ok_and(|sid| sid == "S-1-5-18")
}

#[cfg(not(any(unix, windows)))]
fn runs_as_system_identity() -> bool {
    false
}

pub(crate) fn now_ms() -> u64 {
    jiff::Timestamp::now().as_millisecond().max(1) as u64
}

/// The report of a plan with roots whose snapshot was not taken.
pub(crate) fn skipped(reason: ExecSnapshotSkipReason, started_at_ms: u64) -> ExecFileChanges {
    ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Skipped(reason),
        recovery_id: None,
        started_at_unix_ms: started_at_ms,
        finished_at_unix_ms: now_ms().max(started_at_ms),
        roots: Vec::new(),
        changes: Vec::new(),
        truncated: false,
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
/// The report of a daemon-owned root PTY, which never snapshots: the
/// worker could neither read nor restore the files of the root identity.
pub(crate) fn root_pty_report(plan: &ExecPlan, started_at_ms: u64) -> Option<ExecFileChanges> {
    (!plan.snapshot_roots.is_empty())
        .then(|| skipped(ExecSnapshotSkipReason::SystemIdentity, started_at_ms))
}

/// Attach a report to the output of a command that started.
fn attach(mut outcome: AgentOutcome, report: Option<ExecFileChanges>) -> AgentOutcome {
    if let AgentOutcome::Ok(OperationOutput::Exec(output)) = &mut outcome
        && output.started
    {
        output.file_changes = report;
    }
    outcome
}

fn skip_reason(reason: desk_file_recovery::SkipReason) -> ExecSnapshotSkipReason {
    match reason {
        desk_file_recovery::SkipReason::TooManyFiles
        | desk_file_recovery::SkipReason::ManifestTooLarge => ExecSnapshotSkipReason::FileLimit,
        desk_file_recovery::SkipReason::TimeLimit => ExecSnapshotSkipReason::TimeLimit,
        desk_file_recovery::SkipReason::StorageFull => ExecSnapshotSkipReason::StorageUnavailable,
    }
}

/// The command a snapshot record shows its owner, derived from the frozen
/// plan before any secret is expanded, so a managed secret appears only as
/// its placeholder. A shell plan shows its script (the last argument); a
/// native plan its program and arguments, quoting those with whitespace or
/// quotes. Cut at a character boundary to at most
/// [`desk_file_recovery::MAX_COMMAND_BYTES`] including the ellipsis.
pub(crate) fn command_display(plan: &ExecPlan) -> String {
    use desk_agent_protocol::exec::ExecShellKind;
    let text = match plan.shell {
        ExecShellKind::Bash | ExecShellKind::Sh | ExecShellKind::Powershell => {
            plan.argv.last().cloned().unwrap_or_default()
        }
        ExecShellKind::Native => std::iter::once(&plan.program)
            .chain(&plan.argv)
            .map(|word| {
                if word.is_empty()
                    || word.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                {
                    format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
                } else {
                    word.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    };
    const ELLIPSIS: &str = "…";
    let max = desk_file_recovery::MAX_COMMAND_BYTES;
    if text.len() <= max {
        return text;
    }
    let mut end = max - ELLIPSIS.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &text[..end])
}

/// The device path a snapshot root shows its owner: the opened directory's
/// path, lossily as UTF-8; none when it is too long or has control
/// characters.
pub(crate) fn root_display_path(path: &std::path::Path) -> Option<String> {
    let path = path.to_string_lossy();
    (!path.is_empty()
        && path.len() <= desk_file_recovery::MAX_ROOT_PATH_BYTES
        && !path.chars().any(char::is_control))
    .then(|| path.into_owned())
}

pub(crate) fn recreation(
    attrs: &desk_file_recovery::SnapshotAttributes,
) -> desk_agent_protocol::exec::Recreation {
    use desk_agent_protocol::exec::Recreation;
    #[cfg(unix)]
    {
        if attrs.extended_acl != Some(false) || attrs.mode & 0o7000 != 0 {
            Recreation::RestrictedAccess
        } else if attrs.mode & 0o111 != 0 {
            Recreation::Executable
        } else {
            Recreation::BasicPermissions
        }
    }
    #[cfg(windows)]
    {
        if attrs.attributes & !(0x1 | 0x2 | 0x4 | 0x20 | 0x80 | 0x2000) != 0 {
            Recreation::RestrictedAccess
        } else {
            Recreation::InheritParent
        }
    }
}

fn change_kind(kind: desk_file_recovery::ChangeKind) -> ExecFileChangeKind {
    match kind {
        desk_file_recovery::ChangeKind::Added => ExecFileChangeKind::Added,
        desk_file_recovery::ChangeKind::Modified => ExecFileChangeKind::Modified,
        desk_file_recovery::ChangeKind::Deleted => ExecFileChangeKind::Deleted,
    }
}

/// The report of a taken snapshot. Changes are kept in order until the
/// serialized report would exceed its size bound; the rest are dropped and
/// `truncated` is set. Paths the protocol cannot carry are dropped the same
/// way.
pub(crate) fn taken(
    recovery_id: String,
    started_at_ms: u64,
    finished_at_ms: u64,
    roots: Vec<ExecFileChangeRoot>,
    changes: Vec<desk_file_recovery::FileChange>,
) -> ExecFileChanges {
    let mut report = ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Taken,
        recovery_id: Some(recovery_id),
        started_at_unix_ms: started_at_ms,
        finished_at_unix_ms: finished_at_ms.max(started_at_ms),
        roots,
        changes: Vec::new(),
        truncated: true,
    };
    // `false` is one byte longer than `true`; every kept change but the
    // first also takes a separator.
    let budget = MAX_EXEC_FILE_CHANGES_BYTES
        .saturating_sub(serde_json::to_vec(&report).map_or(usize::MAX, |bytes| bytes.len()) + 1);
    let mut used = 0;
    let mut truncated = false;
    for change in changes {
        let Ok(root) = u16::try_from(change.root) else {
            truncated = true;
            continue;
        };
        if usize::from(root) >= report.roots.len() || !is_snapshot_relative_path(&change.path) {
            truncated = true;
            continue;
        }
        let change = ExecFileChange {
            recreation: change.attributes.as_ref().map_or_else(
                || {
                    if change.kind == desk_file_recovery::ChangeKind::Deleted {
                        Some(desk_agent_protocol::exec::Recreation::MissingAttributes)
                    } else {
                        None
                    }
                },
                |attrs| {
                    (change.kind == desk_file_recovery::ChangeKind::Deleted)
                        .then(|| recreation(attrs))
                },
            ),
            path: change.path,
            root,
            kind: change_kind(change.kind),
            before_sha256: change.before_sha256,
            after_sha256: change.after_sha256,
            size_bytes: change.size,
            protected: change.protected,
        };
        let size = serde_json::to_vec(&change).map_or(usize::MAX, |bytes| bytes.len()) + 1;
        if used + size > budget {
            truncated = true;
            break;
        }
        used += size;
        report.changes.push(change);
    }
    report.truncated = truncated;
    report
}

/// The trusted backup binding of one dispatched Computer Action.
pub(crate) struct ActionRecovery {
    pub binding: Option<desk_ipc_protocol::message::FileRecoveryExecutionContext>,
    pub data_root: Option<PathBuf>,
    pub quota: crate::worker::session::QuotaClient,
    pub device: String,
    pub owner: String,
    pub operation_id: String,
    pub generation: String,
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
impl ActionRecovery {
    pub(crate) fn context(
        self,
    ) -> Result<
        crate::worker::agent::file_reference_store::text_mutation::RecoveryContext,
        desk_agent_protocol::AgentError,
    > {
        let denied = |message: &str| desk_agent_protocol::AgentError {
            kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
            message: message.into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        };
        let (Some(binding), Some(data_root)) = (self.binding, self.data_root) else {
            return Err(denied("Trusted conversation backup context is unavailable"));
        };
        let os_user = crate::file_recovery_service::platform_user::current()
            .map_err(|_| denied("Backup execution user is unavailable"))?;
        if binding.os_user != os_user {
            return Err(denied("Backup execution user changed after registration"));
        }
        Ok(
            crate::worker::agent::file_reference_store::text_mutation::RecoveryContext {
                input_seq: binding.snapshot_input.as_ref().map(|input| input.seq),
                #[cfg(test)]
                _test_data: None,
                execution_epoch: binding.execution_epoch,
                data_root,
                quota: Some(self.quota),
                scope: desk_file_recovery::Scope {
                    authority: binding.authority,
                    device: self.device,
                    owner: self.owner,
                    os_user,
                },
                conversation_id: binding.conversation_id,
                operation_id: self.operation_id,
                generation: self.generation,
            },
        )
    }
}

pub(crate) fn restore_changes(
    recovery: ActionRecovery,
    target: &desk_agent_protocol::computer_use::ObjectRef,
    action: &desk_agent_protocol::computer_use::FilePatchAction,
    commit_guard: impl Fn() -> Result<(), desk_agent_protocol::AgentError>,
) -> Result<desk_agent_protocol::exec::RestoreChangesOutput, desk_agent_protocol::AgentError> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        crate::worker::agent::file_reference_store::command_changes::restore(
            target,
            action,
            &recovery.context()?,
            commit_guard,
        )
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (recovery, target, action, commit_guard);
        Err(desk_agent_protocol::AgentError {
            kind: desk_agent_protocol::AgentErrorKind::UnsupportedCapability,
            message: "Restoring changes is not implemented on this platform".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }
}

/// One-line summary of the per-file restore outcomes.
pub(crate) fn restore_summary(output: &desk_agent_protocol::exec::RestoreChangesOutput) -> String {
    use desk_agent_protocol::exec::CommandChangeRestoreOutcome as Outcome;
    let count = |outcome: Outcome| {
        output
            .results
            .iter()
            .filter(|result| result.outcome == outcome)
            .count()
    };
    let restored = count(Outcome::Restored);
    let mut summary = format!("{restored} of {} files restored.", output.results.len());
    if restored > 0 {
        summary.push_str(" Displaced content is saved in device-private backup storage.");
    }
    for (outcome, label) in [
        (Outcome::Conflict, "skipped after a version conflict"),
        (Outcome::Failed, "failed before writing"),
        (
            Outcome::OutcomeUnknown,
            "with an unknown outcome. Check these files before retrying",
        ),
    ] {
        let files = count(outcome);
        if files > 0 {
            summary.push_str(&format!(" {files} {label}."));
        }
    }
    summary
}

#[cfg(all(test, unix))]
mod tests;
