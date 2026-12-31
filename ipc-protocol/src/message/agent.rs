//! Agent capability and sealed execution IPC payloads.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wincode::{SchemaRead, SchemaWrite};

#[cfg(doc)]
use super::{ServiceToWorker, WorkerToService};
// ================= AI agent IPC payloads =================

/// Device-local limits for supplementary UI context, resolved once per read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct UiAncestorTuning {
    pub max_ancestor_depth: u32,
    pub max_ancestor_labels: u32,
    pub max_context_ancestors: u32,
}

impl Default for UiAncestorTuning {
    fn default() -> Self {
        Self {
            max_ancestor_depth: 16,
            max_ancestor_labels: 4,
            max_context_ancestors: 2,
        }
    }
}

/// Payload for [`ServiceToWorker::InvokeAgentCapability`]. Embeds the full
/// [`desk_agent_protocol::AgentEnvelope`] (already server-stamped) so the
/// IPC layer does not re-spell any of its fields — `desk-agent-protocol`
/// derives the same `wincode` schema this transport uses. `connection_id`
/// is `Option` for the same reason as the manager-plane payloads: an
/// orchestrator-initiated call may carry no originating control-end
/// connection and is correlated by `request_id` alone.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct AgentRequestPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub envelope: desk_agent_protocol::ReadonlyAgentEnvelope,
    pub ui_ancestors: UiAncestorTuning,
}

/// Payload for [`ServiceToWorker::InvokeRemoteRead`]. A central read carries no
/// browser connection; the daemon correlates the reply by `request_id`.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct RemoteReadRequestPayload {
    pub request_id: String,
    pub envelope: desk_agent_protocol::ReadonlyAgentEnvelope,
    pub ui_ancestors: UiAncestorTuning,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_upload_dir: Option<String>,
}

/// What a session worker's remote read produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum RemoteReadResult {
    /// JSON of the redacted [`desk_agent_protocol::remote_tool::RemoteToolOutput`],
    /// within the remote tool result limit.
    Output(Vec<u8>),
    Error(desk_agent_protocol::AgentError),
}

/// Payload for [`WorkerToService::RemoteReadCompleted`].
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct RemoteReadCompletedPayload {
    pub request_id: String,
    pub result: RemoteReadResult,
}

/// Device-resolved namespace and central conversation correlation. Never accepted
/// directly from a controller or a model argument.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryExecutionContext {
    pub snapshot_input: Option<desk_agent_protocol::authz::SnapshotInput>,
    pub execution_epoch: u64,
    pub os_user: String,
    pub authority: String,
    pub conversation_id: String,
}

/// Effective device-local timing for semantic UI checks, frozen at dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct UiReadbackTuning {
    pub initial_delay_ms: u32,
    pub retries: u32,
    pub batch_budget_ms: u32,
}

/// A sealed Computer Use mutation. It is deliberately separate from
/// [`AgentRequestPayload`], whose envelope can only represent read operations.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionPlanPayload {
    pub ui_readback: UiReadbackTuning,
    pub request_id: String,
    pub connection_id: Option<String>,
    pub plan: desk_agent_protocol::computer_use::SealedComputerActionPlan,
    pub file_recovery: Option<FileRecoveryExecutionContext>,
    /// Device-derived upstream namespace; never copied from the sealed wire plan.
    #[serde(default)]
    pub turn_authority: Option<String>,
}

/// Worker-local correlation plus the device-derived upstream namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerTurnQueryPayload {
    pub request_id: String,
    pub authority: String,
    pub control_generation: u64,
    pub query: desk_agent_protocol::computer_turn::ComputerActionTurnQuery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerTurnStatusPayload {
    pub request: ComputerTurnQueryPayload,
    pub state: desk_agent_protocol::computer_turn::ComputerActionTurnState,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionCancelPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    /// Validated central actor; the worker compares it with the original lease.
    pub approved_actor_id: String,
    pub cancel: desk_agent_protocol::computer_use::ComputerActionCancel,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionStateQueryPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub query: desk_agent_protocol::computer_use::ComputerActionStateQuery,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionStartedPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub started: desk_agent_protocol::computer_use::ComputerActionStarted,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionCompletedPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub completed: desk_agent_protocol::computer_use::ComputerActionCompleted,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionStateReportedPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub state: desk_agent_protocol::computer_use::ComputerActionStateReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct StageComputerActionPayloadIpc {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub payload: desk_agent_protocol::computer_use::StageComputerActionPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerActionPayloadStagedIpc {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub staged: Option<desk_agent_protocol::computer_use::ComputerActionPayloadStaged>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ComputerUseReadinessPayload {
    pub readiness: desk_agent_protocol::computer_use::ComputerUseReadiness,
}

/// Payload for [`WorkerToService::AgentCapabilityCompleted`]. Reuses
/// [`desk_agent_protocol::AgentOutcome`] verbatim — the same shape the
/// daemon then ships to the control end as `AgentCapabilityCompleted`
/// signaling_data, so there is no daemon-side re-mapping. Mirrors the
/// `VirtualDisplayModeOutcome` Applied/Failed precedent.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct AgentResponsePayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub outcome: desk_agent_protocol::AgentOutcome,
}

/// Payload for [`ServiceToWorker::ExecPlan`]. Carries the sealed
/// [`desk_agent_protocol::exec::ExecPlan`] plus the signaling correlation
/// (`request_id`) and originating control-end `connection_id`, which the worker
/// echoes back in [`ExecResultIpcPayload`] so the daemon can route the outbound
/// `ExecutionCompleted` without keeping its own in-flight map.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecPlanPayload {
    /// Authenticated upstream namespace supplied by the daemon, never by the wire plan.
    pub desktop_authority: Option<String>,
    pub request_id: String,
    pub connection_id: Option<String>,
    pub plan: desk_agent_protocol::exec::ExecPlan,
    /// Originating ConfirmExec frame `request_id` (the manager's authorization
    /// ledger key). The worker echoes it back in [`ExecResultIpcPayload`] so the
    /// `command_completed` audit event can be attributed to the real operator.
    /// `None` on the single-machine / non-manager path.
    pub audit_source_request_id: Option<String>,
    /// Recovery namespace for the snapshot of a plan with snapshot roots;
    /// derived by the daemon from the authorized frame, never from the plan.
    #[serde(default)]
    pub file_recovery: Option<ExecFileRecoveryBinding>,
    /// Values of the owner secrets the plan's script references, released by
    /// the central host for this dispatch; empty for a direct ConfirmExec.
    #[serde(default)]
    pub secrets: desk_agent_protocol::edge_exec::SecretValues,
}

/// Backup scope of an AI command's snapshot. Together with the device-resolved
/// recovery context it names the same scope a later `RestoreCommandChanges`
/// action resolves from its sealed plan (device id and approving actor).
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecFileRecoveryBinding {
    pub recovery: FileRecoveryExecutionContext,
    pub device: String,
    pub owner: String,
}

/// Start one sealed, one-shot PTY execution. This is deliberately distinct
/// from [`ExecPlanPayload`]: a worker must never infer an interactive stream or
/// accept later input for a plan that was approved as non-interactive.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecPtyStartPayload {
    /// Authenticated upstream namespace supplied by the daemon, never by the wire plan.
    pub desktop_authority: Option<String>,
    pub request_id: String,
    pub connection_id: Option<String>,
    /// Authoritative machine-wide capability snapshot taken by the daemon at
    /// dispatch. The worker must not consult its startup-time settings copy.
    pub exec_pty: bool,
    /// Whether this exact dispatch may use the root-contained sudo/doas path.
    pub exec_pty_elevation: bool,
    pub stream_id: String,
    pub session_target_id: String,
    pub registration_generation: u64,
    pub worker_incarnation: u64,
    pub plan: desk_agent_protocol::exec::ExecPlan,
    pub audit_source_request_id: Option<String>,
    /// As [`ExecPlanPayload::file_recovery`]; always `None` for a
    /// daemon-owned root PTY, which never snapshots.
    #[serde(default)]
    pub file_recovery: Option<ExecFileRecoveryBinding>,
}

/// Payload for [`ServiceToWorker::ExecCancel`].
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecCancelPayload {
    /// The one dispatch to stop. Keyed on the generation rather than the task so
    /// a cancel aimed at an earlier attempt can never kill its retry.
    pub execution_generation: String,
}

/// Payload for [`ServiceToWorker::ReadExecOutput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ReadExecOutputRequest {
    /// Correlates the reply; unique per read, so concurrent reads of one
    /// generation never answer each other.
    pub request_id: String,
    pub execution_generation: String,
    /// Tail bytes wanted per stream, at most
    /// [`desk_agent_protocol::exec_lifecycle::MAX_READ_OUTPUT_BYTES`].
    pub max_bytes: u32,
}

/// Payload for [`WorkerToService::ExecOutputRead`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecOutputReadPayload {
    pub request_id: String,
    pub execution_generation: String,
    /// `None` when the worker runs no background execution under the
    /// generation (it never ran here, or it has already finished).
    pub tail: Option<desk_agent_protocol::exec_lifecycle::ExecOutputTail>,
}

/// Payload for [`WorkerToService::ExecutionCompleted`]. Embeds the
/// [`desk_agent_protocol::exec::ExecResultPayload`] (tagged with
/// `exec_request_id`) the daemon ships to the control end verbatim, plus the
/// echoed `request_id` / `connection_id` for routing.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecResultIpcPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub result: desk_agent_protocol::exec::ExecResultPayload,
    /// Echoed `audit_source_request_id` from the [`ExecPlanPayload`] so the
    /// daemon can attribute the `command_completed` audit event to the
    /// originating ConfirmExec frame (the manager's ledger key). `None` on the
    /// single-machine / non-manager path.
    pub audit_source_request_id: Option<String>,
}

/// Payload for [`WorkerToService::ExecSpawnReport`].
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecSpawnReportPayload {
    /// The dispatch this reports on: the `request_id` the plan was sent under,
    /// which is also the execution generation the daemon's ledger keys on.
    pub request_id: String,
    /// Echoed from the [`ExecPlanPayload`] so the daemon can route the outbound
    /// lifecycle frame to whoever asked for the execution, exactly as it routes
    /// the result.
    pub connection_id: Option<String>,
    pub report: ExecSpawnReport,
}

/// Payload for [`WorkerToService::ExecHeartbeat`].
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ExecHeartbeatPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    /// Milliseconds since the worker began this execution. The worker's own
    /// elapsed time, not a wall clock, so nothing downstream has to reconcile two
    /// machines' clocks to decide whether progress is being made.
    pub running_ms: u64,
}

/// What became of a spawn attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum ExecSpawnReport {
    /// The process is running and contained.
    Started {
        /// How to find and reclaim its process tree — a job name on Windows, a
        /// process group on Unix. `None` if the platform could not name the
        /// container even after the spawn.
        containment_identity: Option<String>,
    },
    /// The command never started, so it provably did not run. Worth distinguishing
    /// from an unknown outcome: a caller may safely retry this one.
    Failed {
        /// Operator-facing reason (missing program, containment refused, …).
        reason: String,
    },
}

/// Trusted fields are set by the daemon after checking the central authorization.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryRequestPayload {
    pub request_id: String,
    pub connection_id: Option<String>,
    pub authority: String,
    pub actor_id: String,
    pub device_id: String,
    pub request: desk_agent_protocol::file_recovery::FileRecoveryRequest,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryReplyPayload {
    pub snapshot_phase: Option<desk_agent_protocol::file_recovery::SnapshotPhase>,
    pub request_id: String,
    pub connection_id: Option<String>,
    pub reply: desk_agent_protocol::file_recovery::FileRecoveryReply,
}

/// Private worker/daemon quota RPC. These fields never become model arguments.
/// The daemon derives the quota key from its authenticated OS user and these
/// scope fields; `operation` is the vault operation id, not a record id.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryQuotaIdentity {
    pub execution_epoch: u64,
    pub authority: String,
    pub device: String,
    pub owner: String,
    pub conversation: String,
    pub operation: String,
}
/// Absolute usage of one OS user's vault at `(vault_instance_id, revision)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryUsage {
    pub vault_instance_id: String,
    pub revision: u64,
    pub ledger_bytes: u64,
    /// Namespace -> block-rounded object bytes plus record bytes.
    pub namespaces: BTreeMap<String, u64>,
}
/// Quota requests are sent while the worker holds its vault lock; the worker
/// waits for the reply before releasing it.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum FileRecoveryQuotaCommand {
    EnterWriter {
        id: String,
        roots: Vec<(String, Option<Vec<String>>)>,
        restoring: bool,
    },
    FinishWriter {
        id: String,
    },
    /// Idempotent cumulative reservation of one operation; only grows.
    Reserve {
        identity: FileRecoveryQuotaIdentity,
        bytes: u64,
    },
    /// Clearing the reservation always applies; the usage applies only when
    /// it is newer than the stored report.
    Settle {
        identity: Option<FileRecoveryQuotaIdentity>,
        usage: FileRecoveryUsage,
    },
    /// Replace the user's usage and clear reservations not listed as live.
    Reconcile {
        execution_epoch: u64,
        usage: FileRecoveryUsage,
        /// Record ids of operations still in flight.
        live_operations: Vec<String>,
    },
    BeginEpochCleanup {
        expected_epoch: u64,
    },
    /// Completes once a reconciliation at or after this vault revision applied.
    FinishEpochCleanup {
        epoch: u64,
        vault_instance_id: String,
        revision: u64,
    },
    Read,
    SetPolicy {
        retention_days: u32,
        max_bytes: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryQuotaRequest {
    pub request_id: String,
    pub os_user: String,
    pub command: FileRecoveryQuotaCommand,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum FileRecoveryQuotaOutcome {
    WriterFinished {
        overlap: bool,
    },
    Epoch {
        execution_epoch: u64,
        cleanup_pending: bool,
    },
    /// Reply to `Settle`: whether the absolute usage was applied.
    Settled {
        applied: bool,
    },
    Applied {
        retention_days: u32,
        max_bytes: u64,
        used_bytes: u64,
        reserved_bytes: u64,
    },
    CapacityExceeded,
    IdentityChanged,
    InvalidRequest,
    StorageUnavailable,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct FileRecoveryQuotaReply {
    pub request_id: String,
    pub outcome: FileRecoveryQuotaOutcome,
}

/// Start the ordinary-user application host listening on `pipe_name`, which
/// must be `\\.\pipe\lad-application-host-<uuid>`. Session, user and the
/// host's parent PID argument are the daemon's own facts about the requesting
/// worker, never fields of this request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ApplicationHostStart {
    pub request_id: String,
    pub pipe_name: String,
}

/// The only pipe names an application host listens on.
pub const APPLICATION_HOST_PIPE_PREFIX: &str = r"\\.\pipe\lad-application-host-";

impl ApplicationHostStart {
    /// `pipe_name` is the fixed prefix and a lowercase hyphenated UUID, so it
    /// can be placed on a command line as one argument without quoting.
    pub fn valid_pipe_name(pipe_name: &str) -> bool {
        let Some(id) = pipe_name.strip_prefix(APPLICATION_HOST_PIPE_PREFIX) else {
            return false;
        };
        id.len() == 36
            && id.char_indices().all(|(index, c)| match index {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum ApplicationHostStartRefusal {
    /// Not a current Windows session-user resident worker.
    NotResidentUser,
    InvalidPipe,
    SessionUnavailable,
    /// The session's user token is not the worker's user, or is elevated.
    UserMismatch,
    TooManyHosts,
    Unsupported,
    NativeFailure {
        code: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub enum ApplicationHostStartResult {
    Started { process_id: u32 },
    Refused { reason: ApplicationHostStartRefusal },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead)]
pub struct ApplicationHostStartOutcome {
    pub request_id: String,
    pub outcome: ApplicationHostStartResult,
}
