//! Agentic-loop session state: the two orthogonal state machines, the persisted
//! session, the authorization scope helpers, and the per-turn / lifetime counts.
//!
//! Two machines move independently (§5):
//! - [`TurnState`] tracks the conversational turn (idle → running → …). Only the
//!   turn machine gates whether a new turn may start.
//! - [`ExecutionState`] tracks an in-flight mutating execution and its
//!   reconciliation. A turn can finish while an execution is still unknown, and a
//!   late result resolves the execution without touching the turn machine.
//!
//! [`PersistedAgentSession`] is the whole thing serialized: the manager stores it
//! in Redis/DB and replays it across instances and restarts, so it is `serde` and
//! carries a `version` for optimistic concurrency. The Direct runtime keeps the
//! same struct in memory. The persistent **subject** (actor / device /
//! policy revision / scope) is validated on every follow-up turn and never
//! rebound on reconnect; the **turn routing** fields (connection / request /
//! turn id) are transient and rebind each turn.

mod cold_archive;
#[cfg(test)]
mod command_exemption_tests;
#[cfg(test)]
mod continuation_tests;
mod envelope_probe;
mod executions;
pub mod management;
pub mod steering;
pub mod stop;
pub mod task_control_recovery;
mod wire;
pub use cold_archive::{
    ArchivedChunkRef, ArchivedEvidenceSummary, ArchivedHistoryChunk, COLD_CHUNK_TARGET_MESSAGES,
    ColdArchiveChunk,
};
pub use executions::{BackgroundExecution, UnknownExecution};
pub use wire::{decode_history_chunk, encode_history_chunk};

use std::collections::HashSet;

use desk_agent_protocol::{AgentError, AgentErrorKind, AgentScope};
use serde::{Deserialize, Serialize};

use crate::chat::{ChatMessage, ChatRole, TokenUsage};
use crate::context_attachment::{
    AttachmentStaleReason, AttachmentState, ContextAttachment, ContextAttachmentError,
    validate_attachment_set, validate_attachment_subject,
};
use crate::model_context::{ContextNotice, MAX_CONTEXT_NOTICES, ModelContextState};
use crate::replay::{ReplayDisposition, ReplayUnavailableReason};

pub const CONVERSATION_SCHEMA_VERSION: u16 = 75;
/// Opaque replay is bounded independently from visible transcript text.
pub const MAX_REPLAY_ENVELOPE_BYTES: usize = 256 * 1024;
pub const MAX_SESSION_REPLAY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PENDING_AUTO_TRIGGERS: usize = 64;
pub const MAX_PENDING_MODEL_EVENTS: usize = 64;

/// Durable mutation families sharing the same approval, dispatch-generation and
/// completion semantics. This discriminator is persisted with every action
/// identity so a completion can never be routed through an exec-only field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    #[default]
    AgentExec,
    ComputerAction,
    OfficePatch,
    FilePatch,
    CapabilityProvider,
}

impl WorkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentExec => "agent_exec",
            Self::ComputerAction => "computer_action",
            Self::OfficePatch => "office_patch",
            Self::FilePatch => "file_patch",
            Self::CapabilityProvider => "capability_provider",
        }
    }

    pub fn from_persisted(value: &str) -> Option<Self> {
        match value {
            "agent_exec" => Some(Self::AgentExec),
            "computer_action" => Some(Self::ComputerAction),
            "office_patch" => Some(Self::OfficePatch),
            "file_patch" => Some(Self::FilePatch),
            "capability_provider" => Some(Self::CapabilityProvider),
            _ => None,
        }
    }
}

/// Generic identity of one dispatched durable action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionIdentity {
    pub work_id: i64,
    pub action_request_id: String,
    pub execution_id: String,
    pub kind: WorkKind,
}

impl ActionIdentity {
    pub fn new(
        work_id: i64,
        action_request_id: impl Into<String>,
        execution_id: impl Into<String>,
        kind: WorkKind,
    ) -> Self {
        Self {
            work_id,
            action_request_id: action_request_id.into(),
            execution_id: execution_id.into(),
            kind,
        }
    }

    pub fn agent_exec(
        work_id: i64,
        exec_request_id: impl Into<String>,
        execution_id: impl Into<String>,
    ) -> Self {
        Self::new(work_id, exec_request_id, execution_id, WorkKind::AgentExec)
    }
}

#[derive(Serialize)]
struct ActionIdentityRef<'a> {
    work_id: i64,
    action_request_id: &'a str,
    execution_id: &'a str,
    work_kind: WorkKind,
}

#[derive(Deserialize)]
struct ActionIdentityOwned {
    work_id: i64,
    action_request_id: String,
    execution_id: String,
    work_kind: WorkKind,
}

impl Serialize for ActionIdentity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ActionIdentityRef {
            work_id: self.work_id,
            action_request_id: &self.action_request_id,
            execution_id: &self.execution_id,
            work_kind: self.kind,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ActionIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ActionIdentityOwned::deserialize(deserializer)?;
        Ok(Self {
            work_id: wire.work_id,
            action_request_id: wire.action_request_id,
            execution_id: wire.execution_id,
            kind: wire.work_kind,
        })
    }
}

#[derive(Debug)]
pub enum SessionDecodeError {
    Json(serde_json::Error),
    UnsupportedVersion(u64),
    InvalidModelContext(String),
    MissingReplayDisposition(String),
    PersistedContextSummary(String),
    InvalidContextAttachment(String),
    InvalidDataEnvelope { message_id: String, error: String },
    InvalidDynamicRun(String),
    InvalidExecutionState(String),
}

impl std::fmt::Display for SessionDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidExecutionState(error) => write!(f, "invalid execution state: {error}"),
            Self::Json(error) => write!(f, "invalid agent session JSON: {error}"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported conversation schema version {version}")
            }
            Self::InvalidModelContext(error) => {
                write!(f, "invalid model context state: {error}")
            }
            Self::MissingReplayDisposition(message_id) => write!(
                f,
                "agent tool-call message {message_id} has no replay disposition"
            ),
            Self::PersistedContextSummary(message_id) => write!(
                f,
                "synthetic context summary {message_id} must not be persisted in conversation"
            ),
            Self::InvalidContextAttachment(error) => {
                write!(f, "invalid context attachment: {error}")
            }
            Self::InvalidDataEnvelope { message_id, error } => {
                write!(f, "invalid DataEnvelope on message {message_id}: {error}")
            }
            Self::InvalidDynamicRun(error) => {
                write!(f, "invalid dynamic run state: {error}")
            }
        }
    }
}

impl std::error::Error for SessionDecodeError {}

impl From<serde_json::Error> for SessionDecodeError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// The conversational turn machine. A new turn may be claimed only from
/// [`TurnState::Idle`]; `claim_turn` is the only `Idle → Running` transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    /// No turn running; a new turn may be claimed.
    #[default]
    Idle,
    /// A turn is executing the agent loop.
    Running,
    /// A mutating tool is waiting for user approval (set in the mutating path).
    AwaitingApproval,
    /// The current turn was cancelled by the operator.
    Cancelled,
    /// The current turn ended in an error.
    Failed,
}

impl TurnState {
    /// The stored column value, matching the serde name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Whether the turn has reached a settled (terminal) state, so a fresh
    /// follow-up turn may be claimed while reusing the accumulated conversation
    /// history. [`Idle`] (a completed turn), [`Failed`] (an errored turn), and
    /// [`Cancelled`] are all settled.
    ///
    /// [`Idle`]: TurnState::Idle
    /// [`Failed`]: TurnState::Failed
    /// [`Cancelled`]: TurnState::Cancelled
    pub fn is_settled(self) -> bool {
        matches!(
            self,
            TurnState::Idle | TurnState::Failed | TurnState::Cancelled
        )
    }

    /// Whether a turn is in flight ([`Running`] or [`AwaitingApproval`]). An
    /// active turn is **not** directly claimable — it must first be safely
    /// settled (e.g. by lease recovery) before a follow-up turn can begin.
    ///
    /// [`Running`]: TurnState::Running
    /// [`AwaitingApproval`]: TurnState::AwaitingApproval
    pub fn is_active(self) -> bool {
        matches!(self, TurnState::Running | TurnState::AwaitingApproval)
    }

    /// Whether a fresh turn may be claimed from this state. A turn is claimable
    /// from any settled state (so follow-up questions continue the same session);
    /// an active turn ([`is_active`]) is not.
    ///
    /// [`is_active`]: TurnState::is_active
    pub fn can_claim(self) -> bool {
        self.is_settled()
    }
}

/// The execution-reconciliation machine, orthogonal to [`TurnState`].
///
/// Only the mutating path drives the non-`None` variants; a read-only turn leaves
/// this at [`ExecutionState::None`]. The `work_id` / `execution_id` /
/// [`ActionIdentity`] identifies the durable work item, its typed correlation and
/// the immutable dispatch generation used for late-result fencing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ExecutionState {
    /// No execution in flight.
    #[default]
    None,
    /// A mutating tool was dispatched and its real result is awaited.
    Executing {
        #[serde(flatten)]
        action: ActionIdentity,
        /// A background command is a resident service: its result is still
        /// delivered, but nothing waits for it (see
        /// [`ExecutionState::awaited_tasks`]).
        #[serde(
            default,
            skip_serializing_if = "desk_agent_protocol::exec::ExecRunMode::is_foreground"
        )]
        run_mode: desk_agent_protocol::exec::ExecRunMode,
    },
    /// The execution may have run but its outcome is unknown (cancel / timeout /
    /// crash after dispatch). `placeholder_message_id` anchors the placeholder
    /// tool result that keeps the conversation well-formed; a late real result
    /// replaces it in place (CAS by id) rather than appending.
    OutcomeUnknown {
        #[serde(flatten)]
        action: ActionIdentity,
        placeholder_message_id: String,
        since: String,
    },
    /// A turn was interrupted (crash / lease takeover) while a mutating tool was
    /// outstanding, but with **no recoverable execution identity** — the runtime
    /// could not prove whether the command ran or even reached dispatch. Unlike
    /// [`OutcomeUnknown`], no late result will ever reconcile this, so the
    /// original receipt remains unavailable. The model must inspect the target
    /// state before choosing its next action.
    ///
    /// [`OutcomeUnknown`]: ExecutionState::OutcomeUnknown
    Interrupted { since: String },
    /// Multiple independently correlated tasks; an unbound interruption remains
    /// an informational recovery fact without discarding tracked work.
    Concurrent {
        tasks: Vec<BackgroundExecution>,
        interrupted_since: Option<String>,
    },
}

/// Server-owned evidence of an owner's manual disposition, never a provider receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualOutcomeDisposition {
    pub action: ActionIdentity,
    pub placeholder_message_id: String,
    pub disposed_at: String,
}

const MANUALLY_DISPOSED_OUTCOME_UNKNOWN: &str = "The user manually disposed this unresolved action after checking the target. The actual provider outcome remains unknown. Do not infer success, restore the consumed grant, or automatically retry the action.";

impl ExecutionState {
    /// The in-flight task a `wait_for_task` call could wait on, as
    /// `(work_id, execution_id, exec_request_id)`. A dispatched background task
    /// ([`Executing`]) or a recoverable unknown outcome ([`OutcomeUnknown`]) both
    /// have a durable identity whose result may still arrive; an [`Interrupted`]
    /// turn (no recoverable identity) and a clean [`None`] have nothing to wait on.
    ///
    /// [`Executing`]: ExecutionState::Executing
    /// [`OutcomeUnknown`]: ExecutionState::OutcomeUnknown
    /// [`Interrupted`]: ExecutionState::Interrupted
    /// [`None`]: ExecutionState::None
    pub fn waitable_task(&self) -> Option<&ActionIdentity> {
        match self {
            ExecutionState::Executing { action, .. }
            | ExecutionState::OutcomeUnknown { action, .. } => Some(action),
            _ => None,
        }
    }
}

/// What caused a turn to be claimed.
///
/// `User` is a control-end request (a browser / app follow-up). `ExecCompletion`
/// is an automation turn the manager fires by itself after a background command
/// finishes, so the model reacts to the result without a human prompt.
/// `PermissionDecision` resumes the same owner-directed requirement after the
/// owner records a grant decision; the runtime may append a trusted protocol
/// bridge, but it is not a new owner-authored requirement.
///
/// The origin is adopted at the turn boundary (part of the claim) and pins one
/// security-relevant invariant for the whole turn: an automation turn must not be
/// able to start **new** mutations. Otherwise a completion could trigger a turn
/// that dispatches another command whose completion triggers another turn — an
/// unbounded self-driving chain with no human in the loop. `allows_new_mutation`
/// is the gate; the loop both hides mutating tools from an automation turn and
/// refuses one defensively if it is somehow still requested.
/// [`TriggerOrigin::WorkContinuation`] is the bounded exception: it spends the same
/// automation budget and every mutation still needs an exact grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerOrigin {
    /// A control-end (browser / app) request. The default for any turn.
    #[default]
    User,
    /// A new native request admitted by a configured issue subscription.
    IssueSubscription,
    /// An owner decision resumes the existing requirement. It may consume a
    /// matching grant, but does not reset the task's automation chain.
    PermissionDecision,
    /// An AI or owner decision on a proposal or directory request the model
    /// made resumes the existing requirement. Like `PermissionDecision` it
    /// continues the chain and grants nothing; it has no paused device call to
    /// replay, so no permission continuation checkpoint applies.
    ProposalDecision,
    /// An explicitly confirmed one-shot continuation, claimed together with its
    /// durable occurrence. Preserves the input epoch; origin alone grants nothing.
    ScheduledContinuation,
    /// A fresh occurrence of an explicitly published task. Current task authority
    /// and per-call grants remain mandatory; this origin is not a user decision.
    ScheduledTask,
    /// A server-claimed slice of a persisted long-running goal. The coordinator
    /// must claim the goal and session together before this origin is adopted.
    GoalContinuation,
    /// A subagent turn started by the main agent's tasks and messages, which
    /// the claim appended as the subagent's input. Each one renews the
    /// subagent's activation quota and starts a new automation chain.
    SubAgentMailbox,
    /// A main conversation turn started by subagent updates, which the claim
    /// appended as data. It spends the chain's automation budget.
    SubAgentCompletion,
    /// A server-fired continuation of the existing owner requirement after a durable
    /// work result arrived. It uses the ordinary tool and grant path, adds no
    /// permission, and spends the chain's bounded automation budget.
    WorkContinuation,
    /// A manager-fired automation turn reacting to a completed background command.
    /// Retained only to deserialize sessions written before generic work origins.
    ExecCompletion,
    /// A manager-fired automation turn reacting to a completed durable action.
    WorkCompletion { kind: WorkKind },
}

/// User-facing surface that owns an agent session.
///
/// `Unknown` exists only as the short-lived default before a newly constructed
/// session is assigned its owning surface; persisted rows must be explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionSurface {
    #[default]
    Unknown,
    AiAgent,
}

impl TriggerOrigin {
    /// Source family only. The consuming host supplies the durable occurrence
    /// or decision id. A goal slice alone is not a new input.
    pub fn snapshot_trigger_kind(self) -> Option<&'static str> {
        Some(match self {
            Self::User => "user",
            Self::IssueSubscription => "issue",
            Self::PermissionDecision => "permission",
            Self::ProposalDecision => "proposal",
            Self::ScheduledContinuation => "scheduled_continuation",
            Self::ScheduledTask => "scheduled_task",
            Self::GoalContinuation => return None,
            Self::SubAgentMailbox => "mailbox",
            Self::SubAgentCompletion => "subagent_update",
            Self::WorkContinuation | Self::ExecCompletion | Self::WorkCompletion { .. } => {
                "work_notification"
            }
        })
    }

    pub fn is_request_input(self) -> bool {
        matches!(self, Self::User | Self::IssueSubscription)
    }

    /// Whether a turn may request an interactive (PTY) command: the owner's
    /// own input, or an owner decision resuming a requirement, where the owner
    /// is at hand to open the terminal. Approving one always needs the owner's
    /// live terminal, so other origins would only raise cards no one can
    /// approve.
    pub fn admits_interactive_requests(self) -> bool {
        matches!(
            self,
            Self::User | Self::PermissionDecision | Self::ProposalDecision
        )
    }
    /// A permission decision can lead to another legitimate request under the
    /// same owner task, as can a continuation of that task after its background
    /// result. Scheduled runs may use AI review for each action but never the
    /// owner's no-review mode. Interpretation-only origins never inherit the
    /// session's AI-review delegation for new requests.
    pub fn allows_delegated_review(self) -> bool {
        matches!(
            self,
            TriggerOrigin::User
                | TriggerOrigin::IssueSubscription
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
                | TriggerOrigin::WorkContinuation
                | TriggerOrigin::ScheduledContinuation
                | TriggerOrigin::ScheduledTask
                | TriggerOrigin::GoalContinuation
                | TriggerOrigin::SubAgentMailbox
                | TriggerOrigin::SubAgentCompletion
        )
    }

    /// Whether this origin may enter the ordinary mutation authorization path.
    /// User input, explicit permission decisions and confirmed continuations
    /// still require current policy and exact grants. Interpretation-only completions
    /// cannot start executions, and work continuations stay under the automation
    /// Direct tool calls without a matching grant become permission proposals.
    /// Scheduled tasks instead pause their run for a single-call approval.
    pub fn uses_call_time_approval(self) -> bool {
        self != TriggerOrigin::ScheduledTask
    }

    /// budget so a chain of results remains bounded.
    pub fn allows_new_mutation(self) -> bool {
        matches!(
            self,
            TriggerOrigin::User
                | TriggerOrigin::IssueSubscription
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
                | TriggerOrigin::WorkContinuation
                | TriggerOrigin::ScheduledContinuation
                | TriggerOrigin::ScheduledTask
                | TriggerOrigin::GoalContinuation
                | TriggerOrigin::SubAgentMailbox
                | TriggerOrigin::SubAgentCompletion
        )
    }
}

/// A completed background command whose result is in the conversation but which
/// the model has not yet reacted to — a candidate for firing an automation turn.
///
/// The set of these on a session is the durable work-list the automation executor
/// sweeps. An entry is added when a result is delivered (only while the automation
/// gate is on) and removed once the model has seen it in a request it then reacted
/// to (see [`PersistedAgentSession::clear_reacted_auto_triggers`]).
///
/// `event_id` is the `message_id` of the completion message in the conversation —
/// the identity the reacted-check matches on and the dedup key. `chain_id` ties
/// the entry to the automation chain that was current when the command was
/// dispatched, so a later user turn that starts a fresh chain can be told this
/// entry is stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWorkTrigger {
    pub work_id: i64,
    #[serde(default)]
    pub kind: WorkKind,
    pub execution_id: String,
    pub tool_call_id: String,
    pub event_id: String,
    pub chain_id: String,
    /// When the entry was enqueued (RFC3339 UTC). The earliest `since` across the
    /// set is denormalized into an indexed column so the executor can find sessions
    /// with pending work without scanning every session's JSON.
    pub since: String,
    /// The request a personal main conversation's command continuation runs
    /// for, bound once when the result is written. Other triggers carry none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<TriggerBinding>,
}

/// The input and control revisions a command continuation was bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerBinding {
    pub input_revision: u64,
    pub control_revision: u64,
}

impl TriggerBinding {
    /// Only a personal main conversation's command continuation is bound: it
    /// continues the current request, whose revisions are taken here once.
    pub fn for_session(session: &PersistedAgentSession, kind: WorkKind) -> Option<Self> {
        bound_continuation(session, kind).then_some(Self {
            input_revision: session.input_revision,
            control_revision: session.control_revision,
        })
    }
}

fn bound_continuation(session: &PersistedAgentSession, kind: WorkKind) -> bool {
    kind == WorkKind::AgentExec
        && session.agent_role.is_main()
        && session.has_admitted_personal_input()
}

impl PendingWorkTrigger {
    /// Whether this trigger still continues the session's current request. A
    /// personal main conversation's command continuation needs its binding to
    /// match the current input and control revisions with no owner stop since;
    /// every other trigger follows its chain only.
    pub fn is_current(&self, session: &PersistedAgentSession) -> bool {
        self.chain_id == session.chain_id
            && ((self.binding.is_none() && !bound_continuation(session, self.kind))
                || (session.stopped_at.is_none()
                    && self.binding
                        == Some(TriggerBinding {
                            input_revision: session.input_revision,
                            control_revision: session.control_revision,
                        })))
    }
}

/// Source compatibility for callers while the persisted concept migrates from an
/// exec-only automatic trigger to a generic work-completion trigger.
pub type PendingAutoTrigger = PendingWorkTrigger;

/// A bounded model coordination call uses the conversation's lease token while
/// leaving the native turn and its history untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MainCoordinationLease {
    pub batch_id: String,
    pub expires_at_ms: i64,
}

/// Owner-uploaded conversation attachment tracked across turns and
/// context compactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerUploadRef {
    pub attachment_id: String,
    pub message_id: String,
    pub file_name: String,
    pub kind: crate::conversation_attachment::ContentKind,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Short reference to an owner-uploaded image awaiting first-turn delivery on
/// the request view. Pixels are stored outside session JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingOwnerImage {
    pub message_id: String,
    pub attachment_id: String,
}

/// Short reference to a file streamed directly to the target device's
/// authorized session directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceUploadRef {
    pub upload_id: String,
    pub message_id: String,
    pub device_ref: String,
    pub directory_request_id: String,
    pub file_name: String,
    pub canonical_path: String,
    pub size_bytes: u64,
}

/// Kind of server-delivered event recorded in [`PersistedAgentSession::pending_model_events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingModelEventKind {
    SubagentNotification,
    GoalReadyEvent,
    SubagentWaitResolved,
}

impl PendingModelEventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubagentNotification => "subagent_notification",
            Self::GoalReadyEvent => "goal_ready_event",
            Self::SubagentWaitResolved => "subagent_wait_resolved",
        }
    }
}

/// Bounded record of an event the model must still be alerted to (even after
/// whole-replacement compaction) until it is delivered directly, surfaced line
/// by line in `work_state`, or recalled via `load_conversation_history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingModelEvent {
    pub message_id: String,
    pub kind: PendingModelEventKind,
}

/// Persisted metadata marking a conversation as a live desktop collaboration root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollaborationRootMeta {
    pub device_id: String,
    pub execution_scope: desk_agent_protocol::desktop_assistance::CollaborationExecutionScope,
    pub mode_revision: i64,
    pub start_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_no_review_id: Option<String>,
}

/// One agent conversation + session, in the shape the manager persists (and the
/// Direct runtime keeps in memory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedAgentSession {
    /// Trusted identity retained independently of model-visible history.
    pub agent_role: crate::subagent::AgentRole,
    /// Present only when this root conversation hosts a live desktop collaboration session.
    pub collaboration_root: Option<CollaborationRootMeta>,
    /// Trusted input provenance survives the first queue claim and decision resumes.
    pub desktop: Option<desk_agent_protocol::desktop_assistance::DesktopInput>,
    /// Persistent execution ceiling, independent of the current remote connection.
    pub desktop_scope: Option<desk_agent_protocol::desktop_assistance::DesktopScope>,
    /// Owner controls fence main waits without changing a subagent's input.
    pub control_revision: u64,
    /// Explicit owner stop blocks automatic claims until a new owner input or
    /// an explicit goal resume.
    pub main_stopped: bool,
    /// The control revision of the last owner stop of the main conversation,
    /// kept until an owner input, goal start or goal reply is admitted. A
    /// queue or goal resume keeps it, so a service exiting after the stop
    /// continues only a request the owner made after it.
    pub stopped_at: Option<u64>,
    pub main_coordination: Option<MainCoordinationLease>,
    pub steering: Option<Box<steering::SteeringRound>>,
    pub steering_phase: i64,
    /// Keep the approval group as the steering anchor until its resume turn ends.
    steering_permission_id: Option<String>,
    pub adjustment_budget_group_id: Option<String>,
    /// The work occupying a workbench's coordination slot. The work's native
    /// turn owns the lease and releases the slot as soon as it settles.
    pub coordinating_work: Option<String>,
    /// A main conversation's source context: the delegation group whose
    /// budget pays for its calls and under which it assigns tasks.
    pub delegation_group_id: Option<String>,
    /// The turn ended waiting for subagent updates or, in a subagent, for
    /// one of its devices.
    pub subagent_wait: Option<crate::subagent::wait::SubAgentWait>,
    /// Presentation preference only; never used as execution authority.
    pub response_locale: Option<String>,
    pub conversation_id: String,
    /// Validated client continuation intent. The storage key remains the
    /// subject-namespaced `conversation_id`; this value exists so an authorized
    /// history viewer can resume a selected conversation.
    pub client_conversation_id: Option<String>,
    /// User-facing surface that created this session.
    pub surface: AgentSessionSurface,
    /// Version of persisted conversation/replay/context semantics. Fresh
    /// sessions always write the current schema version. Older versions are
    /// not executed, so raise this only for an incompatible semantic change:
    /// an added `#[serde(default)]` field or a removed field stays compatible.
    pub conversation_schema_version: u16,
    pub conversation: Vec<crate::chat::ChatMessage>,
    /// Number of immutable historical messages archived in `agent_session_history_chunk`.
    pub archived_message_count: u32,
    /// Directory of append-only cold history chunks ordered by `chunk_seq`.
    pub archived_chunks: Vec<ArchivedChunkRef>,
    /// Immutable summary of the first accepted user question for zero-cold-read listings.
    pub first_question_summary: Option<String>,
    /// Cumulative metadata-only evidence counts for archived messages.
    pub archived_evidence_summary: ArchivedEvidenceSummary,
    /// Monotonic counter used by `unique_message_id` to prevent collisions across cold/hot history.
    pub next_unique_message_seq: u64,
    /// Owner-uploaded text and image attachments bound to user messages in this session.
    pub owner_uploads: Vec<OwnerUploadRef>,
    /// Owner-uploaded image IDs awaiting first-turn delivery into the request view.
    pub pending_owner_images: Vec<PendingOwnerImage>,
    /// Files streamed directly to the target device's authorized session directory.
    pub device_uploads: Vec<DeviceUploadRef>,
    /// Personal agent data state, frozen only when its first input commits.
    pub agent_data: Option<Box<crate::ai_agent::data_control::AgentDataSession>>,
    /// Session-local model aliases; deleted with this session.
    pub ui_references: crate::ui_references::UiReferenceState,
    /// Bounded per-handle delivery evidence from the latest model request,
    /// persisted across approval pause and resume.
    pub(crate) delivered_handles: crate::result_candidates::DeliveredHandles,
    /// Calls from the last tool batch whose names were absent from its request.
    /// Approval can change current authority but cannot make those calls eligible.
    pub(crate) unadvertised_call_ids: Vec<String>,
    pub(crate) tool_views: Vec<crate::native_tools::ToolView>,
    pub thinking_prefix: crate::thinking_context::ThinkingPrefixState,
    pub latest_model_context: Option<crate::thinking_context::ProviderContextObservation>,
    /// Bounded state owned by the current AI Agent user-input epoch.
    /// Permission, dispatch, work and receipt facts remain independent durable
    /// state and are not deleted when this state resets.
    pub focus_epoch: crate::focus_epoch::FocusEpochState,
    /// Bounded, names-only working set for the current AI Agent input
    /// revision. Descriptors and authority are deliberately not persisted here.
    pub capability_disclosure: crate::capability_disclosure::CapabilityDisclosureState,
    pub model_context_state: ModelContextState,
    pub context_usage_basis: Option<crate::context_usage::ContextUsageBasis>,
    pub cache_projection: Option<crate::prompt_cache::WireObservation>,
    pub context_notices: Vec<ContextNotice>,
    /// User-selected context metadata and opaque ContentRefs. Raw file,
    /// terminal, Office, UI and screen bytes never enter session JSON.
    pub context_attachments: Vec<ContextAttachment>,
    /// First-party packages captured by the native load_skill tool, outside history.
    pub skills: crate::skills::SkillState,
    /// Owner directory consent is durable security state, never model context.
    pub file_scope: crate::file_scope::SessionFileScope,
    pub work_directory: Option<Box<crate::work_directory::Intent>>,
    /// Bounded metadata for screen pixels shown to the model/owner. Live preview
    /// bytes are stripped from every storage projection.
    pub visual_evidence: Vec<desk_agent_protocol::visual_evidence::VisualEvidenceFrame>,
    /// Present after the model receives a screenshot and cleared only by a
    /// later agent step's fresh semantic/screen observation.
    pub pending_visual_verification: Option<crate::visual_evidence::VisualVerificationFence>,

    // ---- Persistent security subject (validated each follow-up; never rebinds) ----
    pub actor_id: String,
    pub device_id: String,
    /// Device references admitted with the current agent input. These are
    /// a ceiling on device selection, independent of the turn's policy scope.
    agent_request_targets: Option<Box<AgentRequestTargets>>,
    pub scheduled_request:
        Option<Box<crate::ai_agent::scheduled_retrieval::ScheduledRequestBinding>>,
    pub scheduled_owner_retrieval:
        Option<Box<crate::ai_agent::scheduled_retrieval::OwnerRetrievalState>>,
    pub scheduled_owner_group_id: Option<String>,
    /// Whether the conversation served the owner's own request before a
    /// scheduled run's first claim; the binding's release restores it.
    pub scheduled_owner_request: bool,
    /// Authorization anchor. A change is detected at turn boundaries (recompute)
    /// and mid-turn (narrow-only intersection); see [`Self::begin_turn`].
    pub policy_revision: i64,
    /// Scope snapshot captured at the start of the current turn — the baseline for
    /// the narrow-only mid-turn intersection (§5.3).
    pub turn_start_scope: AgentScope,
    /// Currently effective scope: at a turn boundary it equals the freshly
    /// computed PDP scope (may expand or narrow vs the last turn); during a turn
    /// it is `turn_start_scope ∩ latest` (narrow only).
    pub scope_snapshot: AgentScope,

    // ---- Transient turn routing (rebinds each turn / on reconnect) ----
    /// What caused the current turn to be claimed. Adopted from the claim at each
    /// turn boundary, so it always reflects the in-progress turn (never a stale
    /// carry-over). Gates whether the turn may start new mutations.
    pub trigger_origin: TriggerOrigin,
    /// The current request is the owner's own input. Its continuations keep
    /// it; a scheduled, goal, issue or delegated request clears it.
    owner_request: bool,
    /// Whether this conversation may use the no-review approval mode, fixed
    /// when the conversation is created: a run of a scheduled task the
    /// approval AI approved cannot, and a child takes its main conversation's.
    no_review_eligible: bool,
    /// The automation chain the current turn belongs to: the id of the user turn
    /// that began it. Reset to the claiming turn's id on a `User` claim; preserved
    /// on an `ExecCompletion` claim, so one chain keeps one id. A pending entry
    /// whose `chain_id` no longer equals this has been superseded by a newer user
    /// turn and is stale.
    pub chain_id: String,
    /// Automation turns already spent on the current chain, reset with the chain on
    /// a `User` claim. Bounds a self-driving chain together with the configured
    /// per-chain cap.
    pub automation_turns_used: u32,
    /// The demand that owns repeated-review accounting, stable over automatic resumes.
    pub review_request_turn_id: String,
    /// A direct call paused for its own approval. It has no result yet and is
    /// not reported as unclosed: nothing is running for it.
    pub awaiting_permission: Option<Box<AwaitingPermission>>,
    /// The paused call released by its approval resume; the loop dispatches it
    /// before calling the model. From release on it is an ordinary open call.
    pub released_permission_call: Option<Box<AwaitingPermission>>,
    /// Set by a resume claim's release and consumed by the `begin_turn` of the
    /// same claim, so that `begin_turn` settles only a release left over from
    /// an earlier turn. Never persisted.
    pub released_in_claim: bool,
    pub active_control_connection_id: Option<String>,
    pub current_request_id: Option<String>,
    pub current_turn_id: Option<String>,

    // ---- The two orthogonal machines ----
    pub turn_state: TurnState,
    /// Owner-visible terminal failure, never part of provider conversation input.
    pub terminal_error: Option<desk_agent_protocol::AgentError>,
    /// Exact permission pause returned by this turn, never an authorization.
    pub terminal_permission_request_id: Option<String>,
    /// Request the last turn paused on until an AI or owner decision; not a
    /// permission grant. See [`crate::proposal_review::DecisionPause`].
    pub decision_pause: Option<crate::proposal_review::DecisionPause>,
    pub owner_question: Option<Box<crate::owner_question::OwnerQuestionWait>>,
    pub execution_state: ExecutionState,
    /// The most recent manual disposition. It is not execution authority and is
    /// retained separately from the provider outcome and model-visible transcript.
    pub manual_outcome_disposition: Option<ManualOutcomeDisposition>,

    /// Completed background results the model has not yet reacted to — the
    /// automation executor's durable work-list. Empty unless the automation gate
    /// added an entry on delivery; drained as the model reacts, so a session with
    /// automation off never accumulates any. See [`PendingAutoTrigger`].
    pub pending_auto_triggers: Vec<PendingAutoTrigger>,
    /// Delivered subagent notifications, goal wake events, and wait resolutions
    /// that have not yet been delivered to or acknowledged by the model.
    pub pending_model_events: Vec<PendingModelEvent>,

    // ---- Dynamic run input ledger projection (Stage 2) ----
    /// Latest durably accepted input sequence for this run, including the initial
    /// delegated requirement and explicit child-task adjustments.
    pub latest_input_seq: u64,
    /// Revision fence advanced whenever a user follow-up is durably committed.
    pub input_revision: u64,
    /// Highest input sequence included in a successfully persisted model
    /// result. It may never exceed `latest_input_seq`.
    pub handled_input_seq: u64,
    /// Highest append-only run event sequence allocated for this run.
    pub last_event_seq: u64,
    /// Model-maintained, user-correctable UX projection. This is intentionally
    /// absent from authorization and execution-state decisions.
    pub task_status_projection: Option<crate::dynamic_run::TaskStatusProjection>,
    /// Bounded user-facing permission requests proposed by the model. These are
    /// not grants and are never consulted by tool dispatch. A newer user input
    /// moves unresolved requests to NeedsRevalidation before it is committed.
    pub permission_requests: Vec<crate::dynamic_run::PermissionRequest>,
    /// Per-item decision metadata; the immutable event holds the detailed
    /// rationale. This projection lets the loop distinguish a partial denial
    /// from an unrelated approval in the same batch.
    pub permission_decisions: Vec<crate::dynamic_run::PermissionDecisionProjection>,
    /// Exemption decisions of command calls that run without approval. Each
    /// is written before its call's dispatch save and belongs to a still
    /// unclosed call; storage drops it in the save that records the result.
    pub command_exemptions: Vec<crate::command_confirmation::CommandExemption>,

    /// Lease fencing token. Rotated on every claim (and on lease takeover during
    /// recovery), it identifies the *current* turn owner. A [`SessionSeam::save`]
    /// CAS matches on this token **and** the `version`: the version blocks a stale
    /// snapshot from the same owner, while the token blocks a *revived* old owner
    /// whose lease already expired and was taken over — its save fails because the
    /// token has since rotated, so it can never overwrite the new owner's work.
    ///
    /// [`SessionSeam::save`]: crate::seam::SessionSeam::save
    pub lease_token: u64,

    // ---- Counting: turn-level (circuit breaker) + lifetime (audit / budget) ----
    pub current_turn_steps: u32,
    pub current_turn_tokens: TokenUsage,
    pub lifetime_steps: u32,
    pub lifetime_tokens: TokenUsage,

    pub created_at: String,
    pub updated_at: String,
    /// Optimistic-concurrency version (DB CAS on the manager).
    pub version: i64,
}

/// A request with a broader scope cannot identify the exact operation to resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedAction {
    pub call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_generation: Option<u64>,
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_digest: Option<String>,
}

/// One direct call and the approval request it is waiting for, together with
/// the rest of its model step. The same marker records the release that
/// continues that step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingPermission {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PausedAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalent_item_id: Option<String>,
    pub tool_call_id: String,
    pub request_id: String,
    /// The agent message that issued the step.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub issuing_message_id: String,
    /// Later calls of that step, in call order, without a result yet. A call
    /// leaves this list only once it has a result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_call_ids: Vec<String>,
    /// The marker call currently being dispatched (released marker only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatching: Option<String>,
    /// The approval group the run waits for: every request of it must be
    /// settled before the step continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Pending calls whose own approval request was created up front, keyed by
    /// call id. Carried across re-pauses until the call has a result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_requested: Vec<PreRequested>,
    /// Authoritative UI write states collected prior to or across pause/resume
    /// within the issuing step, keyed by call id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_ui_writes: Vec<PriorUiWriteState>,
}

/// Target device identity recorded for an earlier UI write in the step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorUiWriteTarget {
    Resolved(String),
    Unknown,
}

/// Authoritative execution and pause state of an earlier UI write in the same step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorUiWriteState {
    pub call_id: String,
    pub target: PriorUiWriteTarget,
    pub executed: bool,
    pub paused_for_permission: bool,
    /// Later writes of this issuing step must wait for a new model decision.
    pub needs_replan: bool,
}

/// Insert or update an earlier UI write state without downgrading an already
/// resolved target device back to [`PriorUiWriteTarget::Unknown`].
pub fn upsert_prior_ui_write(
    list: &mut Vec<PriorUiWriteState>,
    call_id: &str,
    target: PriorUiWriteTarget,
    executed: bool,
    paused_for_permission: bool,
    needs_replan: bool,
) {
    if let Some(entry) = list.iter_mut().find(|entry| entry.call_id == call_id) {
        if matches!(target, PriorUiWriteTarget::Resolved(_)) {
            entry.target = target;
        }
        entry.executed = executed;
        entry.paused_for_permission |= paused_for_permission;
        entry.needs_replan |= needs_replan;
    } else {
        list.push(PriorUiWriteState {
            call_id: call_id.to_owned(),
            target,
            executed,
            paused_for_permission,
            needs_replan,
        });
    }
}

/// A pending call of a paused step and the request created for it up front.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreRequested {
    pub call_id: String,
    pub request_id: String,
}

impl AwaitingPermission {
    /// Whether this marker names `request_id`: its own request or a request
    /// created up front for one of its pending calls.
    pub fn references_request(&self, request_id: &str) -> bool {
        self.request_id == request_id
            || self
                .pre_requested
                .iter()
                .any(|entry| entry.request_id == request_id)
    }

    /// The request created up front for pending call `call_id`.
    pub fn pre_requested_for(&self, call_id: &str) -> Option<&str> {
        self.pre_requested
            .iter()
            .find(|entry| entry.call_id == call_id)
            .map(|entry| entry.request_id.as_str())
    }
}

/// Which step of an approval resume claim failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeClaimError {
    /// The paused call could not be released or closed.
    Release,
    /// Another request of the paused step's approval group is still pending.
    /// The resume is not ready yet; nothing is consumed.
    GroupPending,
    /// The session cannot begin a turn now.
    Busy,
}

/// Why a turn could not be claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnClaimError {
    /// A turn is already running (turn state is not `Idle`).
    Busy,
}

/// Why a follow-up turn was refused at the subject check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubjectMismatch {
    Actor,
    Device,
    Surface,
    /// A surface restricted to the personal device owner was claimed from an
    /// organization context or by a non-owner actor.
    PersonalContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentRequestTargets {
    input_revision: u64,
    targets: Vec<crate::dynamic_run::AgentInputTarget>,
}

impl AgentRequestTargets {
    fn matches_fixed_target(&self, device_id: &str) -> bool {
        device_id.is_empty()
            || matches!(self.targets.as_slice(), [target]
                if target.device_id == device_id && target.reference == device_id
                    && target.member_generation.is_none())
    }

    fn valid_membership(&self) -> bool {
        crate::dynamic_run::AgentInputTarget::validate_all(&self.targets).is_ok()
    }
}

/// The device ids of a stored conversation's current request, read without
/// decoding the whole session.
pub fn stored_request_device_ids(state_json: &str) -> Result<Vec<String>, &'static str> {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        agent_request_targets: Option<AgentRequestTargets>,
    }
    let stored: Stored =
        serde_json::from_str(state_json).map_err(|_| "invalid stored conversation")?;
    Ok(stored
        .agent_request_targets
        .map(|targets| {
            targets
                .targets
                .into_iter()
                .map(|target| target.device_id)
                .collect()
        })
        .unwrap_or_default())
}

impl PersistedAgentSession {
    /// Own a complete rollback snapshot without copying it through the caller's frame.
    #[inline(never)]
    pub fn clone_boxed(&self) -> Box<Self> {
        Box::new(self.clone())
    }

    /// Strict predicate: whether `turn_id` has an Assistant message explicitly
    /// committed with `final_answer == true` (whose own tool calls are all closed).
    /// Classic plain-text answers are excluded because `save_response` does not
    /// atomically advance `handled_input_seq` for them.
    pub fn has_explicit_final_answer_in_turn(&self, turn_id: &str) -> bool {
        let open = self.unclosed_tool_call_ids();
        self.conversation.iter().rev().any(|message| {
            message.role == ChatRole::Assistant
                && message.turn_id.as_deref() == Some(turn_id)
                && message.final_answer
                && message
                    .tool_calls
                    .iter()
                    .all(|call| !open.contains(&call.id))
        })
    }

    /// Broad predicate for steering closure: matches either a classic trailing
    /// plain-text Assistant answer or an explicit `final_answer == true` message.
    pub fn has_committed_final_answer_in_turn(&self, turn_id: &str) -> bool {
        if self.conversation.last().is_some_and(|message| {
            message.turn_id.as_deref() == Some(turn_id)
                && message.role == ChatRole::Assistant
                && message.tool_calls.is_empty()
        }) {
            return true;
        }
        self.has_explicit_final_answer_in_turn(turn_id)
    }

    /// Recovery predicate shared by Manager `orphan.rs`, OSS `claim.rs`, and
    /// OSS `expiry.rs`: allows settling an active lapsed turn as `Idle` only
    /// when an explicit `final_answer == true` commit succeeded and no tool call
    /// remains unclosed.
    pub fn can_settle_committed_final_answer_on_recovery(&self) -> bool {
        let Some(turn_id) = self.current_turn_id.as_deref() else {
            return false;
        };
        self.has_explicit_final_answer_in_turn(turn_id) && self.unclosed_tool_call_ids().is_empty()
    }

    /// Simulate the exact durable projection before allowing an output to
    /// start a tool batch. A checkpoint may release old, unprotected groups.
    pub(crate) fn protocol_replay_fits(
        &self,
        replay: Option<&ReplayDisposition>,
        sent: &HashSet<String>,
        native: bool,
    ) -> bool {
        let Some(ReplayDisposition::Present { envelope }) = replay else {
            return true;
        };
        if !native
            && envelope.codec != crate::replay::ReplayCodec::OpenAiResponsesItems
            && self.tool_views.is_empty()
        {
            return true;
        }
        let cost = envelope.encoded_cost();
        if cost > MAX_REPLAY_ENVELOPE_BYTES {
            return false;
        }
        let evicted = self.replay_evictions(cost);
        if evicted.is_empty() {
            return true;
        }
        let protected = crate::thinking_context::protected_replay_ids(self);
        evicted.iter().all(|index| {
            let id = &self.conversation[*index].message_id;
            !sent.contains(id)
                && !protected.contains(id)
                && !crate::native_tools::replay_needed(self, *index)
        })
    }

    /// Reserve the newest records first. An individually oversized record is
    /// tombstoned separately and cannot force out any smaller record.
    fn replay_evictions(&self, mut total: usize) -> Vec<usize> {
        let mut evicted = Vec::new();
        for (index, message) in self.conversation.iter().enumerate().rev() {
            let Some(ReplayDisposition::Present { envelope }) = &message.replay_disposition else {
                continue;
            };
            let cost = envelope.encoded_cost();
            if cost <= MAX_REPLAY_ENVELOPE_BYTES {
                total = total.saturating_add(cost);
                if total <= MAX_SESSION_REPLAY_BYTES {
                    continue;
                }
            }
            evicted.push(index);
        }
        evicted
    }

    /// Replace oversized/old opaque replay payloads with fail-closed tombstones.
    /// Visible transcript fields and tool grouping are never removed.
    pub fn enforce_replay_storage_limits(&mut self) {
        for index in self.replay_evictions(0) {
            let message = &mut self.conversation[index];
            let source_context_key = message
                .replay_disposition
                .as_ref()
                .and_then(ReplayDisposition::source_context_key)
                .cloned();
            message.replay_disposition = Some(ReplayDisposition::Unavailable {
                source_context_key,
                reason: ReplayUnavailableReason::EvictedByStorageLimit,
            });
        }
    }

    /// Actively tombstone opaque replay payloads that are covered by every
    /// persisted policy checkpoint and fall outside every hard protection set.
    ///
    /// This is deliberately separate from `replay_evictions` so `protocol_replay_fits`
    /// only evaluates the 2 MiB storage ceiling. Call only at rollback-protected
    /// commit boundaries (`apply_checkpoint`, `phases::save_response`).
    #[inline(never)]
    pub fn prune_redundant_replay_dispositions(&mut self) -> usize {
        if self.surface != AgentSessionSurface::AiAgent {
            return 0;
        }
        let entries = &self.model_context_state.entries;
        if entries.is_empty() || entries.len() >= crate::model_context::MAX_CONTEXT_POLICY_ENTRIES {
            return 0;
        }
        // Fail closed unless EVERY tracked policy entry has a checkpoint with preserve_history.
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(entries.len());
        let mut active_source_keys: HashSet<&crate::replay::SourceContextKey> = HashSet::new();
        let mut unconsumed_ids: HashSet<&str> = HashSet::new();
        for entry in entries {
            let Some(cp) = entry
                .checkpoint
                .as_ref()
                .map(crate::model_context::ContextCheckpoint::v1)
            else {
                return 0;
            };
            if !cp.creation_policy.preserve_history {
                return 0;
            }
            let from_idx = match self
                .conversation
                .iter()
                .position(|m| m.message_id == cp.covered_from_message_id)
            {
                Some(idx) => idx,
                None if self.archived_message_count > 0
                    && (cp.covered_start_index as usize) < self.archived_message_count as usize =>
                {
                    0
                }
                None => return 0,
            };
            let Some(through_idx) = self
                .conversation
                .iter()
                .position(|m| m.message_id == cp.covered_through_message_id)
            else {
                return 0;
            };
            if from_idx > through_idx {
                return 0;
            }
            ranges.push((from_idx, through_idx));
            active_source_keys.insert(&cp.creation_policy.source_context_key);
            for id in &cp.unconsumed_tool_result_ids {
                unconsumed_ids.insert(id.as_str());
            }
        }
        // Intersection of all checkpoint coverage ranges.
        let mut common_start = 0usize;
        let mut common_end = usize::MAX;
        for (start, end) in ranges {
            common_start = common_start.max(start);
            common_end = common_end.min(end);
        }
        if common_start > common_end {
            return 0;
        }
        // Any `tool_view` protects its response message, baseline anchor, and entire suffix.
        let mut protected_ids: HashSet<String> = HashSet::new();
        for view in &self.tool_views {
            active_source_keys.insert(view.source());
            protected_ids.insert(view.baseline().to_owned());
            if let Some(view_idx) = self
                .conversation
                .iter()
                .position(|m| m.message_id == view.response_id())
                && view_idx <= common_end
            {
                if view_idx == 0 {
                    return 0;
                }
                common_end = view_idx - 1;
            }
        }
        if common_start > common_end {
            return 0;
        }

        // Collect hard-protected message IDs.
        let protected = crate::thinking_context::protected_replay_ids(self);
        let open_calls = unclosed_tool_call_ids(&self.conversation);
        for id in &open_calls {
            if let Some(issuer) = self.issuing_message_id(id) {
                protected_ids.insert(issuer.to_owned());
            }
        }
        if let Some(paused) = &self.awaiting_permission
            && !paused.issuing_message_id.is_empty()
        {
            protected_ids.insert(paused.issuing_message_id.clone());
        }
        if let Some(released) = &self.released_permission_call
            && !released.issuing_message_id.is_empty()
        {
            protected_ids.insert(released.issuing_message_id.clone());
        }
        for id in unconsumed_ids {
            protected_ids.insert(id.to_owned());
            if let Some(tool_msg) = self.conversation.iter().find(|m| m.message_id == id)
                && let Some(call_id) = tool_msg.tool_call_id.as_deref()
                && let Some(issuer) = self.issuing_message_id(call_id)
            {
                protected_ids.insert(issuer.to_owned());
            }
        }

        // Check Anthropic protected signed thinking predecessor chain.
        let mut chain_protected = std::collections::BTreeSet::new();
        for id in &protected {
            chain_protected.insert(id.clone());
        }
        for id in &protected_ids {
            chain_protected.insert(id.clone());
        }
        let protection = crate::model_context::ContextProtectionSet {
            protected_message_ids: chain_protected,
            protected_tool_call_ids: open_calls.into_iter().collect(),
        };
        if crate::thinking_context::thinking_chain_blocks_release(self, &protection, None) {
            return 0;
        }

        let mut pruned_indices = Vec::new();
        for index in common_start..=common_end.min(self.conversation.len().saturating_sub(1)) {
            let message = &self.conversation[index];
            let Some(ReplayDisposition::Present { envelope }) = &message.replay_disposition else {
                continue;
            };
            // Never evict DeepSeek / OpenAI Chat reasoning_content replays.
            if envelope.codec == crate::replay::ReplayCodec::OpenAiReasoningContent {
                continue;
            }
            // Fail closed if the replay's source_context_key is not tracked by an active policy.
            if !active_source_keys.contains(&envelope.source_context_key) {
                continue;
            }
            if protected.contains(&message.message_id)
                || protected_ids.contains(&message.message_id)
                || crate::native_tools::replay_needed(self, index)
            {
                continue;
            }
            pruned_indices.push(index);
        }

        let mut pruned_count = 0usize;
        for index in pruned_indices {
            let message = &mut self.conversation[index];
            let source_context_key = message
                .replay_disposition
                .as_ref()
                .and_then(ReplayDisposition::source_context_key)
                .cloned();
            message.replay_disposition = Some(ReplayDisposition::Unavailable {
                source_context_key,
                reason: ReplayUnavailableReason::EvictedByStorageLimit,
            });
            self.thinking_prefix.bindings.remove(&message.message_id);
            self.thinking_prefix.invalidated.remove(&message.message_id);
            pruned_count += 1;
        }
        pruned_count
    }

    /// Aliases that must survive pruning: those named by recorded calls and
    /// those of the current memory facts shown to the model.
    /// Registers aliases for the history and the stored checkpoint facts.
    /// Returns whether the alias table changed.
    pub(crate) fn observe_references(&mut self) -> Result<bool, desk_agent_protocol::AgentError> {
        let files = self.ui_references.observe_file_history_with_archive(
            &self.conversation,
            &self.file_scope,
            self.archived_message_count > 0,
        )?;
        let evidence = self.agent_role.subagent().is_some()
            && self.ui_references.observe_evidence(&self.conversation)?;
        let history = self.ui_references.observe(&self.conversation)?;
        let deliveries = self
            .ui_references
            .register_message_ids(self.model_context_state.result_aliases())?;
        let checkpoints = self
            .ui_references
            .register_message_ids(self.model_context_state.checkpoint_message_ids())?;
        let boundaries = self
            .ui_references
            .register_message_ids(self.model_context_state.checkpoint_boundary_message_ids())?;
        let pending_events = self.ui_references.register_message_ids(
            self.pending_model_events
                .iter()
                .map(|event| event.message_id.as_str())
                .chain(
                    self.pending_auto_triggers
                        .iter()
                        .map(|trigger| trigger.event_id.as_str()),
                ),
        )?;
        Ok(files
            || evidence
            || history
            || checkpoints
            || boundaries
            || pending_events
            || deliveries)
    }

    pub fn admit_owner_uploads(
        &mut self,
        message_id: &str,
        uploads: Vec<OwnerUploadRef>,
    ) -> Result<(), desk_agent_protocol::AgentError> {
        for upload in &uploads {
            self.ui_references
                .register_attachment(&upload.attachment_id, message_id)?;
        }
        for upload in &uploads {
            if upload.kind == crate::conversation_attachment::ContentKind::Image {
                self.pending_owner_images.push(PendingOwnerImage {
                    message_id: message_id.to_owned(),
                    attachment_id: upload.attachment_id.clone(),
                });
            }
        }
        // When stacked steer/follow-up messages add more images before the prior
        // response commits, retain the newest entries within the request limit.
        // Older entries remain in `owner_uploads` for on-demand attachment reads.
        if self.pending_owner_images.len() > crate::image_input::MAX_IMAGES_PER_REQUEST {
            let overflow =
                self.pending_owner_images.len() - crate::image_input::MAX_IMAGES_PER_REQUEST;
            self.pending_owner_images.drain(..overflow);
        }
        self.owner_uploads.extend(uploads);
        Ok(())
    }

    pub fn clear_pending_owner_images(&mut self, attachment_ids: &[String]) -> bool {
        if attachment_ids.is_empty() || self.pending_owner_images.is_empty() {
            return false;
        }
        let before = self.pending_owner_images.len();
        self.pending_owner_images
            .retain(|entry| !attachment_ids.contains(&entry.attachment_id));
        self.pending_owner_images.len() != before
    }

    pub fn admit_device_uploads(&mut self, uploads: Vec<DeviceUploadRef>) {
        self.device_uploads.extend(uploads);
    }

    pub fn matches_message_uploads(&self, message_id: &str, requested_ids: &[String]) -> bool {
        let mut bound = self
            .owner_uploads
            .iter()
            .filter(|upload| upload.message_id == message_id)
            .map(|upload| upload.attachment_id.as_str());
        for requested in requested_ids {
            if bound.next() != Some(requested.as_str()) {
                return false;
            }
        }
        bound.next().is_none()
    }

    pub(crate) fn protected_references(&self) -> std::collections::BTreeSet<String> {
        self.protected_references_with_ui(&self.ui_references)
    }

    pub(crate) fn protected_references_with_ui(
        &self,
        ui_references: &crate::ui_references::UiReferenceState,
    ) -> std::collections::BTreeSet<String> {
        let mut protected =
            ui_references.retained_call_aliases(&self.conversation, &self.permission_requests);
        protected.extend(ui_references.message_aliases(self.model_context_state.result_aliases()));
        protected.extend(
            ui_references.message_aliases(self.model_context_state.checkpoint_message_ids()),
        );
        protected.extend(
            ui_references
                .message_aliases(self.model_context_state.checkpoint_boundary_message_ids()),
        );
        protected.extend(
            ui_references.message_aliases(
                self.conversation
                    .iter()
                    .filter(|m| crate::permission_resume::is_anchor_candidate(m))
                    .map(|m| m.message_id.as_str()),
            ),
        );
        if !self.owner_uploads.is_empty() {
            protected.extend(
                ui_references.attachment_aliases(
                    self.owner_uploads
                        .iter()
                        .map(|upload| upload.attachment_id.as_str()),
                ),
            );
        }
        if !self.pending_owner_images.is_empty() {
            protected.extend(
                ui_references.attachment_aliases(
                    self.pending_owner_images
                        .iter()
                        .map(|entry| entry.attachment_id.as_str()),
                ),
            );
            protected.extend(
                ui_references.message_aliases(
                    self.pending_owner_images
                        .iter()
                        .map(|entry| entry.message_id.as_str()),
                ),
            );
        }
        if !self.pending_model_events.is_empty() || !self.pending_auto_triggers.is_empty() {
            protected.extend(
                ui_references.message_aliases(
                    self.pending_model_events
                        .iter()
                        .map(|event| event.message_id.as_str())
                        .chain(
                            self.pending_auto_triggers
                                .iter()
                                .map(|trigger| trigger.event_id.as_str()),
                        ),
                ),
            );
        }
        if let Some(data) = &self.agent_data {
            protected.extend(
                ui_references.record_aliases(
                    "memory_id",
                    data.current_memories
                        .iter()
                        .map(|memory| memory.memory_id.as_str()),
                ),
            );
        }
        protected
    }

    /// Build a non-destructive durable projection. Provider image data is kept
    /// in the live in-memory turn for the next model call, but never enters the
    /// database/SQLite JSON at an intermediate save or crash boundary.
    #[inline(never)]
    pub fn encode_json_for_storage(&self) -> Result<String, serde_json::Error> {
        self.encode_json_for_storage_with_version(self.version)
    }

    /// Same zero-clone durable projection as [`Self::encode_json_for_storage`],
    /// substituting `version` without cloning the session in host save paths.
    #[inline(never)]
    pub fn encode_json_for_storage_with_version(
        &self,
        version: i64,
    ) -> Result<String, serde_json::Error> {
        wire::encode_storage(self, version)
    }

    /// Decode the persisted envelope. Unknown versions fail closed instead of
    /// being partially interpreted by serde.
    pub fn decode_json(input: &str) -> Result<Self, SessionDecodeError> {
        let session = Self::decode_boxed_json(input)?;
        Ok(*session)
    }

    /// Validate the complete stored envelope while retaining one heap owner.
    #[inline(never)]
    pub fn decode_boxed_json(input: &str) -> Result<Box<Self>, SessionDecodeError> {
        let envelope: envelope_probe::EnvelopeProbe = serde_json::from_str(input)?;
        let version = envelope.version;
        if version != u64::from(CONVERSATION_SCHEMA_VERSION) {
            return Err(SessionDecodeError::UnsupportedVersion(version));
        }
        let envelope_probe::EnvelopeProbe {
            has_disclosure,
            has_focus_epoch,
            has_visual_evidence,
            has_visual_verification,
            ..
        } = envelope;
        // Decode the typed session in two non-inlined phases so serde's visitor
        // frame is popped before `PersistedAgentSession` is constructed/hydrated.
        let session = wire::decode_boxed_json_wire(input)?;
        if session.main_coordination.as_ref().is_some_and(|lease| {
            session.surface != AgentSessionSurface::AiAgent
                || !session.agent_role.is_main()
                || session.main_stopped
                || session.turn_state.is_active()
                || lease.expires_at_ms <= 0
                || !crate::native_ids::is(
                    crate::native_ids::Kind::AgentMainRequest,
                    &lease.batch_id,
                )
        }) {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "invalid main coordination lease".into(),
            ));
        }
        if session
            .agent_request_targets
            .as_ref()
            .is_some_and(|targets| {
                !targets.valid_membership() || !targets.matches_fixed_target(&session.device_id)
            })
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "invalid agent device membership snapshot".into(),
            ));
        }
        if session.surface == AgentSessionSurface::AiAgent
            && (!has_disclosure
                || !has_focus_epoch
                || !has_visual_evidence
                || !has_visual_verification)
        {
            return Err(SessionDecodeError::InvalidExecutionState(
                "current AI Agent snapshot is missing required execution fields".into(),
            ));
        }
        if let Some(binding) = &session.scheduled_request {
            binding
                .validate(&session)
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
        }
        if session
            .scheduled_owner_group_id
            .as_ref()
            .is_some_and(|id| !crate::subagent::valid_id(id) || session.scheduled_request.is_none())
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "scheduled owner group lost its native claim".into(),
            ));
        }
        if let Some(owner) = &session.scheduled_owner_retrieval {
            if session.scheduled_request.is_none() {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "scheduled retrieval lost its claim".into(),
                ));
            }
            let mut data = session.agent_data.clone().ok_or_else(|| {
                SessionDecodeError::InvalidDynamicRun("scheduled owner data is missing".into())
            })?;
            owner
                .apply(&mut data)
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
        }
        if let Some(data) = &session.agent_data {
            if session.surface != AgentSessionSurface::AiAgent
                || (data.source_device_ref.is_empty() != session.device_id.is_empty()
                    && session.trigger_origin != TriggerOrigin::ScheduledTask)
                || (data.source_device_ref.is_empty()
                    && !session.has_admitted_personal_input()
                    && session.trigger_origin != TriggerOrigin::ScheduledTask)
                || (data.instructions.accepted_input_seq == 0
                    && !session.conversation_id.starts_with("schedule-run-"))
                || (data.current_actor_input_seq == 0
                    && data.retrieval_task_id.as_deref() != Some(session.conversation_id.as_str()))
            {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "agent data outside a personal main session".into(),
                ));
            }
            data.validate()
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
            if data.history_access_scope.as_ref().is_some_and(|scope| {
                scope.actor_id != session.actor_id
                    || scope.root_conversation_id != session.conversation_id
            }) {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "agent history scope subject changed".into(),
                ));
            }
        }
        if session.control_revision == 0
            || session
                .delegation_group_id
                .as_ref()
                .is_some_and(|id| !crate::subagent::valid_id(id))
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "invalid delegation control state".into(),
            ));
        }
        if let crate::subagent::AgentRole::Coordinator {
            issue_source: Some(source),
            workbench_id,
            request_id,
        } = &session.agent_role
        {
            source
                .validate()
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
            if source.workbench_id != *workbench_id
                || request_id.as_deref() != Some(source.request_id.as_str())
            {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "invalid subscribed coordinator source".into(),
                ));
            }
        }
        // A workbench coordinator and its works; a work's subagent carries the
        // workbench id only to find its devices.
        if session.agent_role.subagent().is_none()
            && session.agent_role.workbench_id().is_some_and(|id| {
                !crate::subagent::valid_id(id)
                    || session.surface != AgentSessionSurface::AiAgent
                    || !session.device_id.is_empty()
                    || match session.agent_role.workbench_request_id() {
                        Some(request) => {
                            !crate::native_ids::is(
                                crate::native_ids::Kind::AgentMainRequest,
                                request,
                            ) || crate::native_ids::workbench_work_conversation(
                                &session.actor_id,
                                id,
                                request,
                            ) != session.conversation_id
                                || session.input_revision > 1
                        }
                        None => id != session.conversation_id || session.input_revision != 0,
                    }
                    || session.permission_requests.iter().any(|request| {
                        request.items.iter().any(|item| {
                            !session.agent_role.allows_effect(
                                crate::registry::ToolEffect::from_capability_effect(
                                    item.expected_effect,
                                ),
                            )
                        })
                    })
            })
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "invalid workbench coordination session".into(),
            ));
        }
        if session.coordinating_work.as_ref().is_some_and(|request| {
            session.agent_role.workbench_id() != Some(session.conversation_id.as_str())
                || session.agent_role.workbench_request_id().is_some()
                || !crate::native_ids::is(crate::native_ids::Kind::AgentMainRequest, request)
        }) {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "invalid workbench coordination slot".into(),
            ));
        }
        if let Some(identity) = session.agent_role.subagent() {
            identity
                .validate(&session.conversation_id)
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
            if session.surface != AgentSessionSurface::AiAgent
                || session.client_conversation_id.is_some()
                || session.delegation_group_id.is_some()
                || session.main_stopped
            {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "invalid subagent session".into(),
                ));
            }
        }
        if let Some(wait) = &session.subagent_wait {
            wait.validate()
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
            // The main agent waits for updates; a subagent waits for devices.
            // The wait tool commits the wait while its turn is still running.
            let device = matches!(
                wait.target,
                crate::subagent::wait::WaitTarget::Device { .. }
            );
            if device != session.agent_role.subagent().is_some() {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "invalid subagent wait".into(),
                ));
            }
        }
        session
            .execution_state
            .validate()
            .map_err(SessionDecodeError::InvalidExecutionState)?;
        validate_attachment_set(&session.context_attachments)
            .map_err(|error| SessionDecodeError::InvalidContextAttachment(error.to_string()))?;
        for attachment in &session.context_attachments {
            session
                .validate_context_subject(attachment)
                .map_err(|error| SessionDecodeError::InvalidContextAttachment(error.to_string()))?;
        }
        crate::visual_evidence::validate_set(&session.visual_evidence)
            .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
        if session.visual_evidence.iter().any(|frame| {
            frame.conversation_id != session.conversation_id
                || (!session.device_id.is_empty() && frame.device_id != session.device_id)
                || frame.focus_input_revision > session.input_revision
        }) {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "visual evidence subject or epoch mismatch".into(),
            ));
        }
        if let Some(fence) = &session.pending_visual_verification
            && (fence.focus_input_revision != session.input_revision
                || fence.source_tool_call_id.is_empty()
                || fence.source_agent_message_id.is_empty()
                || !session.visual_evidence.iter().any(|frame| {
                    frame.focus_input_revision == fence.focus_input_revision
                        && frame.tool_call_id == fence.source_tool_call_id
                })
                || !session.conversation.iter().any(|message| {
                    message.role == ChatRole::Assistant
                        && message.message_id == fence.source_agent_message_id
                        && message
                            .tool_calls
                            .iter()
                            .any(|call| call.id == fence.source_tool_call_id)
                }))
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "visual verification fence is not bound to retained evidence".into(),
            ));
        }
        if let Some(message) = session
            .conversation
            .iter()
            .find(|message| message.role == ChatRole::ContextSummary)
        {
            return Err(SessionDecodeError::PersistedContextSummary(
                message.message_id.clone(),
            ));
        }
        for message in &session.conversation {
            if let Some(envelope) = &message.data_envelope {
                envelope
                    .validate()
                    .map_err(|error| SessionDecodeError::InvalidDataEnvelope {
                        message_id: message.message_id.clone(),
                        error: error.to_string(),
                    })?;
            }
        }
        if session.handled_input_seq > session.latest_input_seq {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "handled_input_seq exceeds latest_input_seq".into(),
            ));
        }
        // A subagent keeps its first input revision; each activation
        // advances latest_input_seq instead.
        if session.agent_role.subagent().is_none()
            && session.input_revision < session.latest_input_seq
        {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "input_revision is behind latest_input_seq".into(),
            ));
        }
        session
            .capability_disclosure
            .validate(session.input_revision)
            .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
        if session.surface == AgentSessionSurface::AiAgent {
            session
                .focus_epoch
                .validate(
                    session.input_revision,
                    session.task_status_projection.is_some(),
                )
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.into()))?;
            if session.capability_disclosure.focus_input_revision != session.input_revision {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "capability disclosure is not bound to the current focus epoch".into(),
                ));
            }
            if session
                .focus_epoch
                .selected_attachment_ids
                .iter()
                .any(|id| {
                    !session.context_attachments.iter().any(|attachment| {
                        attachment.attachment_id == *id
                            && matches!(attachment.state, AttachmentState::Active)
                    })
                })
            {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "focus epoch references a missing or stale attachment".into(),
                ));
            }
        }
        if let Some(projection) = &session.task_status_projection {
            projection
                .validate()
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.to_string()))?;
        }
        if session.permission_requests.len() > crate::dynamic_run::MAX_PERMISSION_REQUESTS {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "too many permission requests".into(),
            ));
        }
        let mut permission_ids = std::collections::BTreeSet::new();
        for request in &session.permission_requests {
            request
                .validate()
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.to_string()))?;
            if request.input_revision > session.input_revision {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "permission request is ahead of input revision".into(),
                ));
            }
            if !permission_ids.insert(request.request_id.as_str()) {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "duplicate permission request id".into(),
                ));
            }
        }
        if session.permission_decisions.len() > session.permission_requests.len() {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "too many permission decision projections".into(),
            ));
        }
        let mut decided_ids = std::collections::BTreeSet::new();
        for decision in &session.permission_decisions {
            let request = session
                .permission_requests
                .iter()
                .find(|request| request.request_id == decision.request_id)
                .ok_or_else(|| {
                    SessionDecodeError::InvalidDynamicRun(
                        "permission decision references a missing request".into(),
                    )
                })?;
            decision
                .validate_for(request)
                .map_err(|error| SessionDecodeError::InvalidDynamicRun(error.to_string()))?;
            if !decided_ids.insert(decision.request_id.as_str()) {
                return Err(SessionDecodeError::InvalidDynamicRun(
                    "duplicate permission decision projection".into(),
                ));
            }
        }
        if session.pending_auto_triggers.len() > MAX_PENDING_AUTO_TRIGGERS {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "too many pending auto triggers".into(),
            ));
        }
        if session.pending_model_events.len() > MAX_PENDING_MODEL_EVENTS {
            return Err(SessionDecodeError::InvalidDynamicRun(
                "too many pending model events".into(),
            ));
        }
        if !session.command_exemptions.is_empty() {
            let open = unclosed_tool_call_ids(&session.conversation);
            let mut keys = std::collections::BTreeSet::new();
            for record in &session.command_exemptions {
                if !keys.insert((
                    record.issuing_message_id.as_str(),
                    record.tool_call_id.as_str(),
                )) || !session.exemption_is_open(record, &open)
                {
                    return Err(SessionDecodeError::InvalidDynamicRun(
                        "command exemption is duplicated or has no open call".into(),
                    ));
                }
            }
        }
        session
            .model_context_state
            .validate()
            .map_err(|error| SessionDecodeError::InvalidModelContext(error.to_string()))?;
        for message in &session.conversation {
            if message.role == crate::chat::ChatRole::Assistant
                && !message.tool_calls.is_empty()
                && message.replay_disposition.is_none()
            {
                return Err(SessionDecodeError::MissingReplayDisposition(
                    message.message_id.clone(),
                ));
            }
        }
        Ok(session)
    }

    /// The coordinator owns shared control. Each admitted work has a different
    /// native session so new work cannot replace its input or pending recovery.
    pub fn new_workbench_coordinator(
        actor_id: &str,
        workbench_id: &str,
        request_id: Option<&str>,
        policy_revision: i64,
        scope: AgentScope,
        now: &str,
    ) -> Result<Self, &'static str> {
        if !crate::subagent::valid_id(workbench_id)
            || request_id.is_some_and(|id| {
                !crate::native_ids::is(crate::native_ids::Kind::AgentMainRequest, id)
            })
        {
            return Err("invalid workbench identity");
        }
        let conversation_id = request_id.map_or_else(
            || workbench_id.into(),
            |id| crate::native_ids::workbench_work_conversation(actor_id, workbench_id, id),
        );
        let mut session = Self::new(conversation_id, actor_id, "", policy_revision, scope, now);
        session.surface = AgentSessionSurface::AiAgent;
        session.agent_role = crate::subagent::AgentRole::Coordinator {
            workbench_id: workbench_id.into(),
            issue_source: None,
            request_id: request_id.map(str::to_owned),
        };
        Ok(session)
    }

    /// Bind an authenticated subscription before accepting its first input.
    pub fn bind_issue_work_source(
        &mut self,
        admission: &crate::issue_authority::IssueAdmission,
    ) -> Result<bool, &'static str> {
        let source = crate::issue_authority::IssueWorkSource::from_admission(admission)?;
        if self.actor_id != admission.subscription.actor_id
            || self.conversation_id != admission.execution_root_id
        {
            return Err("subscribed work subject differs");
        }
        let crate::subagent::AgentRole::Coordinator {
            workbench_id,
            request_id,
            issue_source,
        } = &mut self.agent_role
        else {
            return Err("subscribed work requires its queued coordinator");
        };
        if *workbench_id != source.workbench_id
            || request_id.as_deref() != Some(source.request_id.as_str())
        {
            return Err("subscribed work request differs");
        }
        if let Some(existing) = issue_source {
            return if **existing == source {
                Ok(false)
            } else {
                Err("subscribed work source changed")
            };
        }
        if self.input_revision != 0 {
            return Err("subscribed work source must precede native input");
        }
        *issue_source = Some(Box::new(source));
        Ok(true)
    }

    /// Start a brand-new session bound to a subject, with a turn-boundary scope.
    pub fn new(
        conversation_id: impl Into<String>,
        actor_id: impl Into<String>,
        device_id: impl Into<String>,
        policy_revision: i64,
        scope: AgentScope,
        now: impl Into<String> + Clone,
    ) -> Self {
        let conversation_id = conversation_id.into();
        let actor_id = actor_id.into();
        let device_id = device_id.into();
        let now: String = now.into();
        Self {
            agent_role: crate::subagent::AgentRole::Main,
            collaboration_root: None,
            desktop: None,
            desktop_scope: None,
            control_revision: 1,
            main_stopped: false,
            stopped_at: None,
            main_coordination: None,
            steering: None,
            steering_phase: 0,
            steering_permission_id: None,
            adjustment_budget_group_id: None,
            coordinating_work: None,
            delegation_group_id: None,
            subagent_wait: None,
            conversation_id,
            response_locale: None,
            client_conversation_id: None,
            surface: AgentSessionSurface::Unknown,
            conversation_schema_version: CONVERSATION_SCHEMA_VERSION,
            conversation: Vec::new(),
            archived_message_count: 0,
            archived_chunks: Vec::new(),
            first_question_summary: None,
            archived_evidence_summary: ArchivedEvidenceSummary::default(),
            next_unique_message_seq: 0,
            owner_uploads: Vec::new(),
            pending_owner_images: Vec::new(),
            device_uploads: Vec::new(),
            agent_data: None,
            focus_epoch: crate::focus_epoch::FocusEpochState::default(),
            capability_disclosure: crate::capability_disclosure::CapabilityDisclosureState::default(
            ),
            ui_references: Default::default(),
            delivered_handles: Default::default(),
            unadvertised_call_ids: Vec::new(),
            tool_views: Vec::new(),
            thinking_prefix: Default::default(),
            latest_model_context: None,
            model_context_state: ModelContextState::default(),
            context_usage_basis: None,
            cache_projection: None,
            context_notices: Vec::new(),
            context_attachments: Vec::new(),
            skills: Default::default(),
            file_scope: crate::file_scope::SessionFileScope::default(),
            work_directory: None,
            visual_evidence: Vec::new(),
            pending_visual_verification: None,
            actor_id,
            device_id,
            agent_request_targets: None,
            scheduled_request: None,
            scheduled_owner_retrieval: None,
            scheduled_owner_group_id: None,
            scheduled_owner_request: false,
            policy_revision,
            turn_start_scope: clone_initial_scope(&scope),
            scope_snapshot: scope,
            trigger_origin: TriggerOrigin::User,
            owner_request: false,
            no_review_eligible: true,
            chain_id: String::new(),
            automation_turns_used: 0,
            review_request_turn_id: String::new(),
            awaiting_permission: None,
            released_permission_call: None,
            released_in_claim: false,
            active_control_connection_id: None,
            current_request_id: None,
            current_turn_id: None,
            turn_state: TurnState::Idle,
            terminal_error: None,
            terminal_permission_request_id: None,
            decision_pause: None,
            owner_question: None,
            execution_state: ExecutionState::None,
            manual_outcome_disposition: None,
            pending_auto_triggers: Vec::new(),
            pending_model_events: Vec::new(),
            latest_input_seq: 0,
            input_revision: 0,
            handled_input_seq: 0,
            last_event_seq: 0,
            task_status_projection: None,
            permission_requests: Vec::new(),
            permission_decisions: Vec::new(),
            command_exemptions: Vec::new(),
            lease_token: 0,
            current_turn_steps: 0,
            current_turn_tokens: TokenUsage::default(),
            lifetime_steps: 0,
            lifetime_tokens: TokenUsage::default(),
            created_at: now.clone(),
            updated_at: now,
            version: 0,
        }
    }

    /// Construct a subagent's conversation. No conversation, grant, directory
    /// scope, pending approval, background action or lease is copied from its
    /// main conversation; it inherits only the no-review eligibility, which
    /// is fixed for the main conversation. Its input revision stays at one:
    /// the main agent's messages add to its input without superseding work
    /// awaiting approval.
    pub fn new_subagent(
        conversation_id: impl Into<String>,
        root: &Self,
        identity: crate::subagent::SubAgentIdentity,
        targets: &[crate::dynamic_run::AgentInputTarget],
        now: impl Into<String> + Clone,
    ) -> Result<Self, &'static str> {
        let mut session = Self::new(
            conversation_id,
            root.actor_id.clone(),
            root.device_id.clone(),
            root.policy_revision,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: Some("subagent-independent".into()),
            },
            now,
        );
        identity.validate(&session.conversation_id)?;
        if identity.root_conversation_id != root.conversation_id
            || !root.agent_role.can_create_subagents()
        {
            return Err("a subagent belongs to its main conversation");
        }
        session.surface = AgentSessionSurface::AiAgent;
        session.no_review_eligible = root.no_review_eligible;
        session.response_locale = root.response_locale.clone();
        session.input_revision = 1;
        session.bind_agent_input_targets(targets)?;
        session.agent_role = crate::subagent::AgentRole::SubAgent {
            identity: Box::new(identity),
        };
        session.begin_focus_epoch(1, Vec::new())?;
        Ok(session)
    }

    /// A subagent of a main conversation `root_conversation_id` of the same
    /// actor and device, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn subagent_for_test(
        conversation_id: &str,
        actor_id: &str,
        device_id: &str,
        root_conversation_id: &str,
        targets: &[crate::dynamic_run::AgentInputTarget],
    ) -> Self {
        let now = "2026-11-26T00:00:00Z";
        let mut root = Self::new(
            root_conversation_id,
            actor_id,
            device_id,
            1,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            now,
        );
        root.surface = AgentSessionSurface::AiAgent;
        let identity = crate::subagent::SubAgentIdentity::of_root("subagent", &root)
            .expect("test root creates subagents");
        Self::new_subagent(conversation_id, &root, identity, targets, now)
            .expect("valid test subagent")
    }

    pub fn can_join_desktop_input(
        &self,
        input: Option<&desk_agent_protocol::desktop_assistance::DesktopInput>,
    ) -> bool {
        match (&self.desktop, input) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.frame_ref_id.is_none()
                    && b.frame_ref_id.is_none()
                    && a.controller_connection_id == b.controller_connection_id
                    && a.connection_epoch == b.connection_epoch
                    && a.mode_revision == b.mode_revision
                    && a.control_revision == b.control_revision
                    && a.execution_scope == b.execution_scope
            }
            _ => false,
        }
    }

    pub fn is_collaboration_root(&self) -> bool {
        self.collaboration_root.is_some()
    }

    pub fn collaboration_execution_scope(
        &self,
    ) -> Option<desk_agent_protocol::desktop_assistance::CollaborationExecutionScope> {
        use desk_agent_protocol::desktop_assistance::CollaborationExecutionScope::ExplainOnly;
        if let Some(current) = self.desktop_scope
            && (current.execution_scope == ExplainOnly
                || self
                    .desktop
                    .as_ref()
                    .is_some_and(|d| d.mode_revision != current.mode_revision))
        {
            return Some(ExplainOnly);
        }
        self.desktop
            .as_ref()
            .map(|d| d.execution_scope)
            .or_else(|| {
                self.collaboration_root
                    .as_ref()
                    .map(|meta| meta.execution_scope)
            })
    }

    pub fn allows_new_mutation(&self) -> bool {
        self.trigger_origin.allows_new_mutation()
    }

    /// AI review follows the turn origin; a subagent of an analysis-only issue
    /// work keeps that work's manual review.
    pub fn allows_delegated_review(&self) -> bool {
        self.trigger_origin.allows_delegated_review()
            && self.agent_role.issue_source().is_none_or(|source| {
                source.work_kind == crate::issue_authority::IssueWorkKind::DeviceInvestigation
            })
    }

    /// Whether this conversation may use the no-review approval mode. It is
    /// decided per conversation, not per turn: an issue work and its children
    /// never may, and neither may a conversation created without the owner.
    /// The shared approval switch and the host and device policies are still
    /// checked for each action.
    pub fn has_direct_approval_origin(&self) -> bool {
        self.no_review_eligible
            && self.surface == AgentSessionSurface::AiAgent
            && self.allows_new_mutation()
            && self.agent_role.issue_source().is_none()
    }

    /// A conversation created without the owner, such as the run of a
    /// scheduled task the approval AI approved.
    pub fn forbid_no_review(&mut self) {
        self.no_review_eligible = false;
    }

    /// The work an action must serve: the owner's latest input, or in a
    /// subagent the main agent's latest assignment. A resume bridge is never
    /// treated as either.
    pub fn authorization_requirement(&self) -> Option<&ChatMessage> {
        crate::permission_resume::latest_user_requirement(&self.conversation)
    }

    pub fn validate_request_origin(&self, origin: TriggerOrigin) -> Result<(), &'static str> {
        if !origin.is_request_input() {
            return Ok(());
        }
        let subscribed = self.agent_role.issue_source().is_some();
        if (origin == TriggerOrigin::IssueSubscription) != subscribed
            || (subscribed && !self.agent_role.is_main())
        {
            return Err("request input origin changed");
        }
        Ok(())
    }

    /// The owner switch belongs to the root; requests and grants stay local.
    pub fn approval_delegation_conversation_id(&self) -> &str {
        self.device_roster_conversation_id()
    }

    /// The conversation holding the device roster and approval switch: the
    /// workbench for its works and their subagents, otherwise the main
    /// conversation.
    pub fn device_roster_conversation_id(&self) -> &str {
        match self.agent_role.subagent() {
            Some(identity) => identity
                .workbench_id
                .as_deref()
                .unwrap_or(&identity.root_conversation_id),
            None => self
                .agent_role
                .workbench_id()
                .unwrap_or(&self.conversation_id),
        }
    }

    pub fn queue_conversation_id(&self) -> &str {
        self.agent_role
            .workbench_id()
            .unwrap_or(&self.conversation_id)
    }

    /// Freeze targets at native agent input admission, before committing
    /// the new input revision. Existing bindings for that revision are immutable.
    pub fn bind_agent_request_targets(
        &mut self,
        device_ids: Vec<String>,
    ) -> Result<(), &'static str> {
        self.bind_request_targets(
            device_ids
                .into_iter()
                .map(|device_id| crate::dynamic_run::AgentInputTarget {
                    reference: device_id.clone(),
                    device_id,
                    member_generation: None,
                })
                .collect(),
        )
    }

    pub fn bind_agent_input_targets(
        &mut self,
        targets: &[crate::dynamic_run::AgentInputTarget],
    ) -> Result<(), &'static str> {
        if !self.device_id.is_empty() {
            if !targets.is_empty()
                && targets
                    != [crate::dynamic_run::AgentInputTarget::fixed(
                        self.device_id.clone(),
                    )]
            {
                return Err("a fixed agent request cannot select other targets");
            }
            return self.bind_agent_request_targets(vec![self.device_id.clone()]);
        }
        self.bind_request_targets(targets.to_vec())
    }

    fn bind_request_targets(
        &mut self,
        targets: Vec<crate::dynamic_run::AgentInputTarget>,
    ) -> Result<(), &'static str> {
        if self.surface != AgentSessionSurface::AiAgent || self.input_revision == 0 {
            return Err("device targets require an admitted agent input");
        }
        let targets = AgentRequestTargets {
            input_revision: self.input_revision,
            targets,
        };
        if !targets.valid_membership() || !targets.matches_fixed_target(&self.device_id) {
            return Err("invalid agent device membership snapshot");
        }
        if let Some(current) = &self.agent_request_targets
            && current.input_revision >= targets.input_revision
        {
            return if **current == targets {
                Ok(())
            } else {
                Err("agent request device targets already frozen")
            };
        }
        self.agent_request_targets = Some(Box::new(targets));
        Ok(())
    }

    /// A subagent uses its devices among its main conversation's current
    /// ones: the host passes that intersection each turn, so devices the main
    /// conversation removes stop being usable at once. Returns whether the
    /// subagent's devices changed.
    pub fn refresh_subagent_targets(
        &mut self,
        owner_targets: &[crate::dynamic_run::AgentInputTarget],
    ) -> Result<bool, &'static str> {
        if !self.device_id.is_empty() || self.agent_role.subagent().is_none() {
            return Ok(false);
        }
        if self.admitted_agent_request_targets() == Some(owner_targets) {
            return Ok(false);
        }
        let targets = AgentRequestTargets {
            input_revision: self.input_revision,
            targets: owner_targets.to_vec(),
        };
        if !targets.valid_membership() {
            return Err("invalid agent device membership snapshot");
        }
        self.agent_request_targets = Some(Box::new(targets));
        Ok(true)
    }

    /// Both agent entries freeze their device ceiling at input admission.
    pub fn has_admitted_agent_input(&self) -> bool {
        self.surface == AgentSessionSurface::AiAgent
            && self.input_revision > 0
            && self.agent_request_targets().is_some()
    }

    /// Published automations retain their sealed task-contract executor.
    /// Owner inputs and their continuations share per-request device tools.
    pub fn uses_request_device_tools(&self) -> bool {
        self.has_admitted_agent_input() && self.trigger_origin != TriggerOrigin::ScheduledTask
    }

    /// A personal input retains the account subject even when it selects devices.
    /// A turn that acts for an owner's direct request: the owner's own turn in a
    /// main conversation, or a child request the owner delegated directly.
    /// Whether the last turn paused for a permission request or for a
    /// proposal or directory decision. Paths that hold back interpretation or
    /// notification while an owner or AI decision is pending use this.
    pub fn paused_for_decision(&self) -> bool {
        self.terminal_permission_request_id.is_some() || self.decision_pause.is_some()
    }

    /// Whether the conversation waits natively for a decision or for its
    /// subagents: a decision pause, a call waiting for approval or released
    /// to run, a pending permission request of the current input, or a main
    /// conversation waiting for subagent updates. A late result written now
    /// would split the waiting call group or overtake the awaited wake.
    pub fn has_native_wait(&self) -> bool {
        self.paused_for_decision()
            || self.awaiting_permission.is_some()
            || self
                .released_permission_call
                .as_ref()
                .is_some_and(|released| {
                    let open = self.unclosed_tool_call_ids();
                    open.contains(&released.tool_call_id)
                        || released.pending_call_ids.iter().any(|id| open.contains(id))
                })
            || self.permission_requests.iter().any(|permission| {
                permission.input_revision == self.input_revision
                    && permission.state == crate::dynamic_run::PermissionRequestState::Pending
            })
            || (self.agent_role.is_main() && self.subagent_wait.is_some())
    }

    /// An owner-sourced input was admitted: a later service result may
    /// continue it again.
    pub fn clear_stop_mark(&mut self) {
        self.stopped_at = None;
    }

    /// A main conversation turn serving the owner's own current request: the
    /// owner's input turn, or a turn continuing that request after a
    /// permission decision, a work result, subagent updates or the owner's
    /// answer to a question card. Such a turn plans and asks the owner as the
    /// input turn does. Issue work, a workbench without a current request and
    /// a stopped conversation never continue as one.
    pub fn owner_request_turn(&self) -> bool {
        if !self.agent_role.is_main() {
            return false;
        }
        if self.trigger_origin == TriggerOrigin::User {
            return true;
        }
        self.owner_request
            && self.agent_role.issue_source().is_none()
            && (self.agent_role.workbench_id().is_none()
                || self.agent_role.workbench_request_id().is_some())
            && !self.main_stopped
            && (matches!(
                self.trigger_origin,
                TriggerOrigin::PermissionDecision
                    | TriggerOrigin::WorkContinuation
                    | TriggerOrigin::SubAgentCompletion
            ) || crate::owner_question::owner_answer_turn(self))
    }

    pub(crate) fn owner_proposal_resume(&self) -> bool {
        self.owner_request
            && self.trigger_origin == TriggerOrigin::ProposalDecision
            && !self.main_stopped
    }

    /// Keeps the owner request identity across a scheduled run, whose claim
    /// clears it, until the binding's release restores it.
    pub fn suspend_owner_request(&mut self) {
        self.scheduled_owner_request = self.owner_request;
    }

    /// Restores the owner request identity a scheduled run suspended.
    pub(crate) fn restore_owner_request(&mut self) {
        self.owner_request = std::mem::take(&mut self.scheduled_owner_request);
    }

    /// A turn acting on the owner's work: a turn of the owner's own request,
    /// or the main agent's assignment to a subagent outside an issue work.
    pub fn owner_direct_planning(&self) -> bool {
        match self.agent_role.subagent() {
            None => self.owner_request_turn(),
            Some(identity) => {
                self.trigger_origin == TriggerOrigin::SubAgentMailbox
                    && identity.issue_source.is_none()
            }
        }
    }

    /// A scheduled conversation run's main turn: it may list and end only
    /// the task it runs for, and never schedules a new one.
    pub fn scheduled_self_management(&self) -> bool {
        self.agent_role.is_main()
            && self.trigger_origin == TriggerOrigin::ScheduledContinuation
            && self.scheduled_request.is_some()
    }

    /// The main conversation, or a subagent with the owner data it was given.
    pub fn uses_owner_agent_data(&self) -> bool {
        self.agent_role.is_main() || self.agent_data.is_some()
    }

    pub fn has_admitted_personal_input(&self) -> bool {
        self.surface == AgentSessionSurface::AiAgent
            && self.device_id.is_empty()
            && self.input_revision > 0
            && self.agent_request_targets().is_some()
    }

    pub fn has_admitted_targetless_input(&self) -> bool {
        self.has_admitted_personal_input()
            && self.agent_request_targets().is_some_and(<[_]>::is_empty)
    }

    pub fn agent_request_targets(&self) -> Option<&[crate::dynamic_run::AgentInputTarget]> {
        if let Some(binding) = &self.scheduled_request {
            return Some(std::slice::from_ref(&binding.execution_target));
        }
        self.admitted_agent_request_targets()
    }

    pub fn admitted_agent_request_targets(
        &self,
    ) -> Option<&[crate::dynamic_run::AgentInputTarget]> {
        self.agent_request_targets
            .as_ref()
            .filter(|targets| targets.input_revision == self.input_revision)
            .map(|targets| targets.targets.as_slice())
    }

    pub fn single_agent_request_target(
        &self,
    ) -> Result<&crate::dynamic_run::AgentInputTarget, &'static str> {
        match self.agent_request_targets() {
            Some([target]) => Ok(target),
            _ => Err("Select exactly one device for this task"),
        }
    }

    pub fn agent_request_device(
        &self,
        reference: &str,
    ) -> Option<&crate::dynamic_run::AgentInputTarget> {
        self.agent_request_targets()?
            .iter()
            .find(|target| target.reference == reference)
    }

    pub fn agent_request_device_generation(&self, device_id: &str) -> Option<u64> {
        self.agent_request_targets()?
            .iter()
            .find(|target| target.device_id == device_id)?
            .member_generation
    }

    /// Resolve one action from the held input. Selectors must already be mapped
    /// to device identities; resource provenance must come from the host.
    pub fn resolve_agent_action_device(
        &self,
        explicit: Option<&str>,
        resource_device: Option<&str>,
    ) -> Result<&str, &'static str> {
        if matches!((explicit, resource_device), (Some(a), Some(b)) if a != b) {
            return Err("agent device differs from the resource device");
        }
        let devices = self
            .agent_request_targets()
            .ok_or("agent request targets are no longer current")?;
        match explicit.or(resource_device) {
            Some(device) => devices
                .iter()
                .find(|target| target.device_id == device)
                .map(|target| target.device_id.as_str())
                .ok_or("agent device is outside the original request"),
            None => match devices {
                [device] => Ok(&device.device_id),
                [] => Err("the agent request has no device"),
                _ => Err("select a device for this agent action"),
            },
        }
    }

    /// A subagent's history may hold actions on any device it may use; every
    /// other session acts only on its own device.
    pub fn owns_action_device(&self, device_id: &str) -> bool {
        if self.agent_role.subagent().is_some() {
            self.admits_agent_device(device_id)
        } else {
            self.device_id == device_id
        }
    }

    /// The pending work result an automation turn handles first.
    pub fn earliest_pending_trigger(&self) -> Option<&PendingAutoTrigger> {
        self.pending_auto_triggers.iter().min_by(|left, right| {
            left.since
                .cmp(&right.since)
                .then_with(|| left.event_id.cmp(&right.event_id))
        })
    }

    /// Check the admitted target ceiling. Native device-bound entry points
    /// without independent target selection still use their fixed binding.
    pub fn admits_agent_device(&self, device_id: &str) -> bool {
        !device_id.is_empty()
            && if self.agent_request_targets.is_some() {
                self.resolve_agent_action_device(Some(device_id), None)
                    .is_ok()
            } else {
                self.device_id == device_id
            }
    }

    /// A new activation of a subagent: the entries the main agent sent renew
    /// its step allowance. Its conversation, task progress and pending
    /// approvals stay; retries and resumes of an activation keep its count.
    pub fn begin_subagent_activation(&mut self) -> Result<(), &'static str> {
        if self.agent_role.subagent().is_none() {
            return Err("only a subagent starts an activation");
        }
        self.latest_input_seq = self
            .latest_input_seq
            .checked_add(1)
            .ok_or("subagent input sequence exhausted")?;
        self.focus_epoch.steps_used = 0;
        Ok(())
    }

    /// Attach validated client-facing metadata to a new session, or upgrade a
    /// legacy row when it is next claimed from a known surface.
    pub fn adopt_client_metadata(
        &mut self,
        client_conversation_id: Option<&str>,
        surface: AgentSessionSurface,
    ) {
        if !self.agent_role.is_main() {
            return;
        }
        if self.client_conversation_id.is_none() {
            self.client_conversation_id = client_conversation_id.map(str::to_string);
        }
        if self.surface == AgentSessionSurface::Unknown {
            self.surface = surface;
        }
    }

    /// Fence unresolved permission UI against a newly accepted user revision.
    /// This mutates only request state; it never creates, revokes, or matches a
    /// grant. The durable append transaction persists it together with the new
    /// user message so a stale panel can never remain approvable after ACK.
    pub fn begin_focus_epoch(
        &mut self,
        next_input_revision: u64,
        selected_attachment_ids: impl IntoIterator<Item = String>,
    ) -> Result<(usize, Vec<String>), &'static str> {
        if self.agent_role.subagent().is_some() && next_input_revision != 1 {
            return Err("a subagent's input arrives through its mailbox");
        }
        let closed_wait_ids = self
            .close_awaiting_permission(
                "not executed: a new owner message superseded this operation. Follow the updated request.",
            )
            .map_err(|_| "paused permission call is missing")?;
        if self.surface == AgentSessionSurface::AiAgent {
            // Durable input stores advance input_revision before resetting the
            // focus. Compare the previous focus epoch so old parent waits and
            // observations cannot survive with a stale input fence.
            let input_changed = self.focus_epoch.input_revision != next_input_revision;
            if input_changed {
                crate::ai_agent::scheduled_retrieval::restore_owner_retrieval(self)?;
            }
            let selected_attachment_ids = selected_attachment_ids.into_iter().collect::<Vec<_>>();
            if selected_attachment_ids.iter().any(|id| {
                !self.context_attachments.iter().any(|attachment| {
                    attachment.attachment_id == *id
                        && matches!(attachment.state, AttachmentState::Active)
                })
            }) {
                return Err("focus epoch references a missing or stale attachment");
            }
            let previous_input_revision = self.focus_epoch.input_revision;
            self.focus_epoch
                .reset(next_input_revision, selected_attachment_ids)?;
            if self.agent_role.is_main() && next_input_revision > previous_input_revision {
                self.main_stopped = false;
            }
            self.capability_disclosure
                .reset_for_input(next_input_revision);
            self.task_status_projection = None;
            self.pending_visual_verification = None;
            if input_changed {
                self.subagent_wait = None;
            }
        }
        Ok((
            self.permission_requests
                .iter_mut()
                .map(|request| usize::from(request.require_revalidation(next_input_revision)))
                .sum(),
            closed_wait_ids,
        ))
    }

    /// Rebuild only bounded working state when a persisted goal starts a new
    /// segment under the same owner-authored input revision.
    pub fn begin_goal_segment(
        &mut self,
        goal_id: &str,
        source_message_id: &str,
        segment_seq: u32,
        goal_revision: u64,
        lease_epoch: u64,
    ) -> Result<(), &'static str> {
        if !self.agent_role.is_main()
            || self.surface != AgentSessionSurface::AiAgent
            || self.input_revision == 0
            || self.focus_epoch.input_revision != self.input_revision
            || self.focus_epoch.selected_attachment_ids.iter().any(|id| {
                !self.context_attachments.iter().any(|attachment| {
                    attachment.attachment_id == *id
                        && matches!(attachment.state, AttachmentState::Active)
                })
            })
        {
            return Err("goal segment session context is unavailable");
        }
        self.focus_epoch.begin_goal_segment(
            self.input_revision,
            goal_id,
            source_message_id,
            segment_seq,
            goal_revision,
            lease_epoch,
        )?;
        if self.capability_disclosure.focus_input_revision != self.input_revision {
            self.capability_disclosure
                .reset_for_input(self.input_revision);
        }
        self.pending_visual_verification = None;
        Ok(())
    }

    pub fn add_permission_request(
        &mut self,
        request: crate::dynamic_run::PermissionRequest,
    ) -> Result<(), crate::dynamic_run::DynamicRunContractError> {
        request.validate()?;
        if request.input_revision != self.input_revision {
            return Err(crate::dynamic_run::DynamicRunContractError::InvalidRevision);
        }
        if self
            .permission_requests
            .iter()
            .any(|existing| existing.request_id == request.request_id)
        {
            return Err(crate::dynamic_run::DynamicRunContractError::PermissionEventMismatch);
        }
        if self.permission_requests.len() >= crate::dynamic_run::MAX_PERMISSION_REQUESTS {
            // This vector is a bounded UI projection, not the audit ledger. A
            // long-running agentic task can legitimately need more than the
            // projection limit over its lifetime, so retain every request the
            // owner can still decide and evict only the oldest settled or
            // revalidation-required entry. The append-only run events and any
            // grants minted from older decisions remain durable elsewhere.
            // A request a paused or continuing step still reads is kept with
            // its decision: the step needs the decision of each of its calls.
            let Some(index) = self.permission_requests.iter().position(|existing| {
                !existing.state.can_user_decide()
                    && !self.marker_referenced_request(&existing.request_id)
            }) else {
                return Err(
                    crate::dynamic_run::DynamicRunContractError::InvalidPermissionItemCount,
                );
            };
            let removed = self.permission_requests.remove(index);
            self.permission_decisions
                .retain(|decision| decision.request_id != removed.request_id);
        }
        self.permission_requests.push(request);
        Ok(())
    }

    pub fn record_permission_decision(
        &mut self,
        event: &crate::dynamic_run::PermissionDecidedEvent,
    ) -> Result<(), crate::dynamic_run::DynamicRunContractError> {
        let projection = crate::dynamic_run::PermissionDecisionProjection::from_event(event)?;
        let request = self
            .permission_requests
            .iter()
            .find(|request| request.request_id == projection.request_id)
            .ok_or(crate::dynamic_run::DynamicRunContractError::PermissionEventMismatch)?;
        projection.validate_for(request)?;
        if self
            .permission_decisions
            .iter()
            .any(|existing| existing.request_id == projection.request_id)
        {
            return Err(crate::dynamic_run::DynamicRunContractError::PermissionEventMismatch);
        }
        crate::work_directory::decide(&mut self.work_directory, request, event);
        self.permission_decisions.push(projection);
        Ok(())
    }

    /// Add a deterministic per-turn context notice without exposing omitted
    /// content. The bounded list is transcript metadata, not model history.
    pub fn add_context_notice(&mut self, notice: ContextNotice) -> bool {
        if self.context_notices.iter().any(|item| item.id == notice.id) {
            return false;
        }
        self.context_notices.push(notice);
        if self.context_notices.len() > MAX_CONTEXT_NOTICES {
            let excess = self.context_notices.len() - MAX_CONTEXT_NOTICES;
            self.context_notices.drain(..excess);
        }
        true
    }

    /// Whether a follow-up of `chain_id` dropped at `limit` should tell the owner.
    /// A subagent is driven by its main agent, so the owner cannot continue it
    /// directly.
    pub fn automation_limit_reached(&self, chain_id: &str, limit: u32) -> bool {
        self.agent_role.is_main()
            && self.chain_id == chain_id
            && self.automation_turns_used >= limit
    }

    /// Tell the owner that automatic follow-ups of this chain stopped after the
    /// result `after_message_id`; one notice per chain.
    pub fn record_automation_limit(&mut self, after_message_id: &str, created_at: String) -> bool {
        let mut notice = ContextNotice::adjusted(
            self.chain_id.clone(),
            crate::model_context::ContextNoticeKind::AutomationLimit,
        );
        notice.created_at = Some(created_at);
        notice.after_message_id = Some(after_message_id.into());
        self.add_context_notice(notice)
    }

    /// Tell the owner that the continuation after `permission_id` was rejected
    /// and will not run. A child is driven by its parent, so only a main
    /// conversation records it; one notice per decision.
    pub fn record_resume_stopped(&mut self, permission_id: &str, created_at: String) -> bool {
        self.agent_role.is_main()
            && self.record_context_notice(
                ContextNotice::adjusted(
                    permission_id,
                    crate::model_context::ContextNoticeKind::ResumeStopped,
                ),
                created_at,
            )
    }

    /// Bind an event to the persisted visible history boundary, never to UI refresh
    /// time or internal resume control events hidden from transcript snapshots.
    pub fn record_context_notice(&mut self, mut notice: ContextNotice, created_at: String) -> bool {
        notice.created_at = Some(created_at);
        notice.after_message_id = self
            .conversation
            .iter()
            .rev()
            .find(|message| !crate::permission_resume::is_internal_resume_message(message))
            .map(|message| message.message_id.clone());
        self.add_context_notice(notice)
    }

    /// Idempotently attach immutable context metadata. Reusing a client request
    /// id with different bytes is rejected; refreshing must use a new request and
    /// attachment identity.
    pub fn attach_context(
        &mut self,
        attachment: ContextAttachment,
    ) -> Result<bool, ContextAttachmentError> {
        self.validate_context_subject(&attachment)?;
        if let Some(existing) = self
            .context_attachments
            .iter()
            .find(|existing| existing.client_request_id == attachment.client_request_id)
        {
            if existing == &attachment {
                return Ok(false);
            }
            return Err(ContextAttachmentError::DuplicateClientRequestId);
        }
        let mut projected = self.context_attachments.clone();
        projected.push(attachment);
        validate_attachment_set(&projected)?;
        self.context_attachments = projected;
        Ok(true)
    }

    /// Storage checks the conversation owner and surface. A selectable
    /// conversation stores resource provenance separately from its subject.
    /// Its host must authorize the source device before inserting a resource.
    pub fn validate_context_subject(
        &self,
        attachment: &ContextAttachment,
    ) -> Result<(), ContextAttachmentError> {
        let device_id = if self.surface == AgentSessionSurface::AiAgent && self.device_id.is_empty()
        {
            &attachment.device_id
        } else {
            &self.device_id
        };
        validate_attachment_subject(attachment, &self.actor_id, device_id, self.surface)
    }

    pub fn detach_context(&mut self, attachment_id: &str) -> bool {
        let Some(attachment) = self
            .context_attachments
            .iter_mut()
            .find(|attachment| attachment.attachment_id == attachment_id)
        else {
            return false;
        };
        if matches!(
            attachment.state,
            AttachmentState::Stale {
                reason: AttachmentStaleReason::Detached
            }
        ) {
            return false;
        }
        attachment.mark_stale(AttachmentStaleReason::Detached);
        self.retain_active_focus_attachments();
        true
    }

    /// Atomically stale one immutable live ref and attach its replacement. A
    /// refresh never mutates/rebinds the old opaque token in place.
    pub fn refresh_context(
        &mut self,
        stale_attachment_id: &str,
        reason: AttachmentStaleReason,
        replacement: ContextAttachment,
    ) -> Result<bool, ContextAttachmentError> {
        self.validate_context_subject(&replacement)?;
        let Some(stale_index) = self
            .context_attachments
            .iter()
            .position(|attachment| attachment.attachment_id == stale_attachment_id)
        else {
            return Err(ContextAttachmentError::AttachmentNotFound);
        };
        let stale = &self.context_attachments[stale_index];
        if stale.device_id != replacement.device_id {
            return Err(ContextAttachmentError::SubjectMismatch);
        }
        if replacement.attachment_id == stale.attachment_id
            || replacement.client_request_id == stale.client_request_id
        {
            return Err(ContextAttachmentError::RefreshIdentityReused);
        }
        if let Some(existing) = self
            .context_attachments
            .iter()
            .find(|attachment| attachment.client_request_id == replacement.client_request_id)
        {
            if existing == &replacement
                && matches!(
                    self.context_attachments[stale_index].state,
                    crate::context_attachment::AttachmentState::Stale { .. }
                )
            {
                return Ok(false);
            }
            return Err(ContextAttachmentError::DuplicateClientRequestId);
        }
        if self
            .context_attachments
            .iter()
            .any(|attachment| attachment.attachment_id == replacement.attachment_id)
        {
            return Err(ContextAttachmentError::DuplicateAttachmentId);
        }

        let mut projected = self.context_attachments.clone();
        projected[stale_index].mark_stale(reason);
        let replacement_id = replacement.attachment_id.clone();
        projected.push(replacement);
        validate_attachment_set(&projected)?;
        self.context_attachments = projected;
        for selected_id in &mut self.focus_epoch.selected_attachment_ids {
            if selected_id == stale_attachment_id {
                *selected_id = replacement_id.clone();
            }
        }
        Ok(true)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn active_context(&self, now_unix_ms: u64) -> Vec<&ContextAttachment> {
        self.context_attachments
            .iter()
            .filter(|attachment| attachment.is_active_at(now_unix_ms))
            .collect()
    }

    fn retain_active_focus_attachments(&mut self) {
        let active = self
            .context_attachments
            .iter()
            .filter(|attachment| matches!(attachment.state, AttachmentState::Active))
            .map(|attachment| attachment.attachment_id.as_str())
            .collect::<HashSet<_>>();
        self.focus_epoch
            .selected_attachment_ids
            .retain(|id| active.contains(id.as_str()));
    }

    /// Validate that a follow-up turn comes from the same subject. The connection
    /// id is **not** part of the subject (a reconnect must be able to continue).
    pub fn check_subject(&self, actor_id: &str, device_id: &str) -> Result<(), SubjectMismatch> {
        if self.actor_id != actor_id {
            return Err(SubjectMismatch::Actor);
        }
        if self.device_id != device_id {
            return Err(SubjectMismatch::Device);
        }
        Ok(())
    }

    /// Enforce conversation-domain separation. Persisted sessions with no
    /// explicit surface fail closed; this system has no legacy adoption path.
    pub fn check_surface(&self, requested: AgentSessionSurface) -> Result<(), SubjectMismatch> {
        if self.surface != requested {
            return Err(SubjectMismatch::Surface);
        }
        Ok(())
    }

    /// Claim the conversation for a new turn (a `settled → Running` transition).
    /// A turn may be claimed from any settled state ([`TurnState::can_claim`]), so
    /// a follow-up question continues the same conversation even after the prior
    /// turn finished or failed; the accumulated `conversation` history is left
    /// untouched. `execution_state` is also left as-is, so an unresolved
    /// `OutcomeUnknown` retains correlation for a possible late receipt. On success: bind the turn
    /// routing, recompute the scope at the turn boundary (`current_pdp` may expand
    /// or narrow vs the last turn), and reset the turn-level counters. The caller's
    /// [`SessionSeam`] is responsible for doing this atomically (DB CAS / in-memory
    /// lock).
    ///
    /// [`SessionSeam`]: crate::seam::SessionSeam
    pub fn begin_turn(
        &mut self,
        turn_id: impl Into<String>,
        request_id: Option<String>,
        connection_id: Option<String>,
        policy_revision: i64,
        current_pdp_scope: AgentScope,
        now: impl Into<String>,
    ) -> Result<Vec<String>, TurnClaimError> {
        if self.main_stopped || !self.turn_state.can_claim() {
            return Err(TurnClaimError::Busy);
        }
        // A release left over from an earlier turn (a yielded or source-paused
        // child) is settled first; a release made by this claim is kept.
        let mut closed_ids = Vec::new();
        if !std::mem::take(&mut self.released_in_claim) && self.released_permission_call.is_some() {
            closed_ids.extend(
                self.close_released_unstarted(RELEASED_TURN_ENDED, RELEASED_TURN_ENDED)
                    .map_err(|_| TurnClaimError::Busy)?,
            );
            self.released_permission_call = None;
        }
        // Any claim other than its own approval resume (which released it
        // first) ends the wait: the call did not run and may be called again.
        closed_ids.extend(
            self.close_awaiting_permission(AWAITING_PERMISSION_INTERRUPTED)
                .map_err(|_| TurnClaimError::Busy)?,
        );
        let now = now.into();
        if self.main_coordination.is_some() {
            let now_ms = desk_utils::datetime::parse_rfc3339(&now)
                .map(desk_utils::datetime::unix_millis)
                .map_err(|_| TurnClaimError::Busy)?;
            if self.has_live_main_coordination(now_ms) {
                return Err(TurnClaimError::Busy);
            }
            self.main_coordination = None;
        }
        // Rotate the fencing token: this claim becomes the sole owner, and any
        // prior owner whose lease was taken over now holds a stale token.
        self.lease_token = self.lease_token.wrapping_add(1);
        self.turn_state = TurnState::Running;
        self.terminal_error = None;
        self.terminal_permission_request_id = None;
        self.steering_phase = self.version;
        self.steering_permission_id = self
            .released_permission_call
            .as_ref()
            .map(|call| call.request_id.clone());
        self.current_turn_id = Some(turn_id.into());
        self.current_request_id = request_id;
        self.active_control_connection_id = connection_id;
        // Turn boundary: adopt the freshly computed PDP scope (expand or narrow).
        self.policy_revision = policy_revision;
        self.turn_start_scope = current_pdp_scope.clone();
        self.scope_snapshot = current_pdp_scope;
        // Reset the turn-level circuit-breaker counters.
        self.current_turn_steps = 0;
        self.current_turn_tokens = TokenUsage::default();
        self.updated_at = now;
        Ok(closed_ids)
    }

    pub fn has_live_main_coordination(&self, now_ms: i64) -> bool {
        self.main_coordination
            .as_ref()
            .is_some_and(|lease| now_ms < lease.expires_at_ms)
    }

    #[cfg(test)]
    /// Apply a mid-turn policy change: narrow the effective scope to
    /// `turn_start_scope ∩ latest` (a running turn may only lose authority, never
    /// gain it). Updates `policy_revision` to the observed latest.
    pub fn narrow_for_revision(&mut self, latest_revision: i64, latest_scope: &AgentScope) {
        self.scope_snapshot = narrow_scope(&self.turn_start_scope, latest_scope);
        self.policy_revision = latest_revision;
    }

    /// Record one model→tool step and its token usage against both the turn-level
    /// counters (circuit breaker) and the lifetime counters (audit / budget).
    pub fn record_step(&mut self, usage: TokenUsage) {
        // Persist consumption with the first model result. A resumed approval
        // must never try to read the original image or dictate the input again.
        if let Some(input) = self.desktop.as_mut() {
            input.frame_ref_id = None;
            input.utterance_id = None;
        }
        self.current_turn_steps = self.current_turn_steps.saturating_add(1);
        self.lifetime_steps = self.lifetime_steps.saturating_add(1);
        add_usage(&mut self.current_turn_tokens, usage);
        add_usage(&mut self.lifetime_tokens, usage);
        if self.surface == AgentSessionSurface::AiAgent
            && self.focus_epoch.input_revision == self.input_revision
        {
            self.focus_epoch.record_step(usage);
        }
    }

    /// Record a provider-backed auxiliary call without consuming one
    /// model→tool iteration. Auxiliary usage is still part of the authoritative
    /// turn/lifetime token totals and billing surfaces.
    pub fn record_auxiliary_usage(&mut self, usage: TokenUsage) {
        add_usage(&mut self.current_turn_tokens, usage);
        add_usage(&mut self.lifetime_tokens, usage);
        if self.surface == AgentSessionSurface::AiAgent
            && self.focus_epoch.input_revision == self.input_revision
        {
            self.focus_epoch.record_tokens(usage);
        }
    }

    /// Build the authoritative raw-history protection snapshot used by context
    /// planning. A checkpoint source id is never a substitute for one of these
    /// live message/tool ids.
    pub fn model_conversation(&self) -> std::borrow::Cow<'_, [ChatMessage]> {
        std::borrow::Cow::Borrowed(&self.conversation)
    }

    pub fn context_protection_set(&self) -> crate::model_context::ContextProtectionSet {
        self.context_protection_since(None)
    }

    pub(crate) fn context_protection_since(
        &self,
        floor: Option<(&str, bool)>,
    ) -> crate::model_context::ContextProtectionSet {
        let mut protection = self.native_context_protection_set();
        let display = crate::goal_projection::display_summary_ids(&self.conversation);
        // The latest tool batch stays intact until a model consumes its results.
        let mut assistants = self
            .conversation
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| message.role == crate::chat::ChatRole::Assistant);
        let latest = assistants.next().and_then(|(_, latest)| {
            if !display.contains(&latest.message_id) {
                return Some((latest, false));
            }
            // An old checkpoint may already cover the issuing batch. Never
            // reintroduce that batch through a presentation-only record.
            let floor = floor
                .and_then(|(id, after)| {
                    self.conversation
                        .iter()
                        .position(|m| m.message_id == id)
                        .map(|index| index + usize::from(after))
                })
                .unwrap_or(0);
            assistants
                .find(|(index, message)| *index >= floor && !display.contains(&message.message_id))
                .map(|(_, message)| (message, true))
        });
        match latest {
            Some((message, true)) if !message.tool_calls.is_empty() => {
                // A provider may reuse a call id in a different, older batch.
                protection.protect_message(message.message_id.clone());
            }
            Some((message, false)) => {
                for call in &message.tool_calls {
                    protection.protect_tool_call(call.id.clone());
                }
            }
            _ => {}
        }
        protection
    }

    /// Native work remains protected independently of a model tool-group proof.
    pub fn native_context_protection_set(&self) -> crate::model_context::ContextProtectionSet {
        let mut protection = crate::model_context::ContextProtectionSet::default();
        // A closed question keeps its prompt beside the answer only until a model
        // step consumes it; afterwards the stored wait must not pin later history.
        if let Some(wait) = self.owner_question.as_deref().filter(|wait| {
            wait.open
                || self
                    .conversation
                    .iter()
                    .skip_while(|m| m.message_id != wait.issuing_message_id)
                    .skip(1)
                    .all(|m| m.role != crate::chat::ChatRole::Assistant)
        }) {
            protection.protect_message(wait.issuing_message_id.clone());
        }
        if let Some(wait) = &self.subagent_wait {
            protection.protect_message(wait.result_message_id.clone());
        }
        for pending in &self.pending_auto_triggers {
            protection.protect_message(pending.event_id.clone());
            protection.protect_tool_call(pending.tool_call_id.clone());
        }
        for state in self.execution_state.states() {
            if let ExecutionState::OutcomeUnknown {
                placeholder_message_id,
                ..
            } = state
            {
                protection.protect_message(placeholder_message_id);
            }
        }
        let active_task_ids: std::collections::HashSet<&str> = self
            .execution_state
            .tasks()
            .into_iter()
            .map(|action| action.action_request_id.as_str())
            .collect();
        if !active_task_ids.is_empty() {
            for message in &self.conversation {
                if let Some(task_id) = message.background_task_id.as_deref()
                    && active_task_ids.contains(task_id)
                {
                    protection.protect_message(message.message_id.clone());
                    if let Some(tool_call_id) = &message.tool_call_id {
                        protection.protect_tool_call(tool_call_id.clone());
                    }
                }
            }
        }
        protection
    }

    /// Whether the per-turn step budget is exhausted (circuit breaker). The bound
    /// is supplied by the caller (via `LoopDeps`) from its configured limit,
    /// which defaults to [`crate::MAX_STEPS_PER_TURN`].
    pub fn turn_step_budget_exhausted(&self, max_steps_per_turn: u32) -> bool {
        self.current_turn_steps >= max_steps_per_turn
    }

    /// Settle the turn machine at the end of a turn. Only the turn machine is
    /// touched — an in-flight [`ExecutionState`] is left for its own
    /// reconciliation. `now` updates the modified timestamp.
    ///
    /// Deliberately does **not** touch [`Self::pending_auto_triggers`]: a turn that
    /// ended without reacting (a circuit break, a truncated turn) must leave its
    /// pending entries queued. Draining happens only where the model actually
    /// reacts — see [`Self::clear_reacted_auto_triggers`].
    pub fn finish_turn(&mut self, terminal: TurnState, now: impl Into<String>) {
        // A released call belongs to the turn that claimed it. Whatever ended the
        // turn, it no longer holds the conversation's input slot.
        self.released_permission_call = None;
        self.steering_permission_id = None;
        self.turn_state = terminal;
        self.terminal_error = None;
        self.terminal_permission_request_id = None;
        self.updated_at = now.into();
    }

    /// Adopt the claim's trigger origin at the turn boundary, called by every claim
    /// path right after [`begin_turn`](Self::begin_turn). A `User` claim starts a
    /// fresh automation chain — its id becomes `turn_id` and the per-chain budget
    /// resets — while an `ExecCompletion` claim continues the existing chain (so a
    /// self-driving chain keeps one id) and **spends** one of its automation-turn
    /// budget.
    ///
    /// The spend happens here, inside the claim, so it is atomic with the
    /// `Idle → Running` CAS: two instances racing to fire the same chain's next
    /// automation turn both attempt the claim, but only one's CAS lands, so the
    /// budget advances exactly once per turn actually started. Counting at claim
    /// (not on success) is deliberately fail-safe — a crashed automation turn still
    /// consumes budget, so a turn that dies mid-run cannot be retried without bound.
    pub fn adopt_trigger(&mut self, origin: TriggerOrigin, turn_id: &str) {
        self.trigger_origin = origin;

        if origin == TriggerOrigin::User {
            if self.owner_question.as_ref().is_some_and(|wait| !wait.open) {
                self.owner_question = None;
            }
            self.scheduled_request = None;
        }
        match origin {
            TriggerOrigin::User => self.owner_request = true,
            TriggerOrigin::IssueSubscription
            | TriggerOrigin::ScheduledTask
            | TriggerOrigin::ScheduledContinuation
            | TriggerOrigin::GoalContinuation
            | TriggerOrigin::SubAgentMailbox => self.owner_request = false,
            TriggerOrigin::PermissionDecision
            | TriggerOrigin::ProposalDecision
            | TriggerOrigin::WorkContinuation
            | TriggerOrigin::SubAgentCompletion
            | TriggerOrigin::ExecCompletion
            | TriggerOrigin::WorkCompletion { .. } => {}
        }
        match origin {
            TriggerOrigin::User | TriggerOrigin::ScheduledTask | TriggerOrigin::SubAgentMailbox => {
                self.chain_id = turn_id.to_string();
                if origin == TriggerOrigin::User
                    && self.steering.as_ref().is_some_and(|s| s.turn_id.is_none())
                {
                    return;
                }
                self.automation_turns_used = 0;
                self.review_request_turn_id = turn_id.to_owned();
            }
            TriggerOrigin::PermissionDecision
            | TriggerOrigin::ProposalDecision
            | TriggerOrigin::ScheduledContinuation
            | TriggerOrigin::GoalContinuation => {}
            TriggerOrigin::IssueSubscription => {
                if self.chain_id.is_empty() {
                    self.chain_id = turn_id.to_string();
                }
            }
            TriggerOrigin::SubAgentCompletion => {
                if self.chain_id.is_empty() {
                    self.chain_id = turn_id.to_string();
                }
                self.automation_turns_used = self.automation_turns_used.saturating_add(1);
            }
            TriggerOrigin::WorkContinuation
            | TriggerOrigin::ExecCompletion
            | TriggerOrigin::WorkCompletion { .. } => {
                self.automation_turns_used = self.automation_turns_used.saturating_add(1);
            }
        }
    }

    /// Enqueue a completed result as a pending auto-trigger, deduped by `event_id`.
    /// Returns whether it was newly added (`false` if an entry with the same
    /// `event_id` is already queued). Pure: the caller persists under its own CAS
    /// and syncs the denormalized index column from [`Self::earliest_pending_at`].
    pub fn add_pending_auto_trigger(&mut self, trigger: PendingAutoTrigger) -> bool {
        if self
            .pending_auto_triggers
            .iter()
            .any(|p| p.event_id == trigger.event_id)
        {
            return false;
        }
        if self.pending_auto_triggers.len() >= MAX_PENDING_AUTO_TRIGGERS {
            return false;
        }
        self.pending_auto_triggers.push(trigger);
        true
    }

    /// Drop every pending auto-trigger the model has now seen and reacted to — one
    /// whose `event_id` (the completion message's `message_id`) is among the
    /// `message_id`s of the request the model just answered. Returns how many were
    /// dropped.
    ///
    /// Called only where the model actually reacts (the agent answer /
    /// tool-call save), never on the generic turn-settle path — otherwise a turn
    /// that circuit-broke before reacting (e.g. a one-step budget) would wrongly
    /// drop a completion the model never saw. Pure.
    pub fn clear_reacted_auto_triggers(&mut self, request_message_ids: &HashSet<String>) -> usize {
        let before = self.pending_auto_triggers.len();
        self.pending_auto_triggers
            .retain(|p| !request_message_ids.contains(&p.event_id));
        before - self.pending_auto_triggers.len()
    }

    /// Record a server event the model still needs to see, deduped by
    /// `message_id` and bounded by [`MAX_PENDING_MODEL_EVENTS`].
    pub fn record_pending_model_event(
        &mut self,
        message_id: impl Into<String>,
        kind: PendingModelEventKind,
    ) -> bool {
        let message_id = message_id.into();
        if self
            .pending_model_events
            .iter()
            .any(|event| event.message_id == message_id)
        {
            return false;
        }
        if self.pending_model_events.len() >= MAX_PENDING_MODEL_EVENTS {
            return false;
        }
        self.pending_model_events
            .push(PendingModelEvent { message_id, kind });
        true
    }

    /// Append a subagent main-conversation notification and record its message
    /// id as pending until the model sees or recalls it.
    pub fn append_subagent_notification(&mut self, message: ChatMessage) {
        self.record_pending_model_event(
            message.message_id.clone(),
            PendingModelEventKind::SubagentNotification,
        );
        self.conversation.push(message);
    }

    /// Drop pending model events whose native ids are among `seen_ids`.
    pub fn clear_pending_model_events(&mut self, seen_ids: &HashSet<String>) -> usize {
        let before = self.pending_model_events.len();
        self.pending_model_events
            .retain(|event| !seen_ids.contains(&event.message_id));
        before - self.pending_model_events.len()
    }

    /// Remove one pending auto-trigger by `event_id` (the executor settled or
    /// skipped it). Returns whether one was removed. Pure.
    pub fn remove_pending_auto_trigger(&mut self, event_id: &str) -> bool {
        let before = self.pending_auto_triggers.len();
        self.pending_auto_triggers
            .retain(|p| p.event_id != event_id);
        before != self.pending_auto_triggers.len()
    }

    /// The earliest `since` across the pending set, or `None` when empty — the
    /// value denormalized into the indexed `pending_auto_trigger_at` column so the
    /// executor can find sessions with pending work without scanning every
    /// session's JSON. Timestamps are RFC3339 UTC, so the lexical minimum is the
    /// chronological minimum.
    pub fn earliest_pending_at(&self) -> Option<&str> {
        self.pending_auto_triggers
            .iter()
            .map(|p| p.since.as_str())
            .min()
    }

    /// Run a task-specific reconciliation without changing sibling tasks. Preserve
    /// the original collection on a no-op, including its presentation order.
    fn with_execution<R>(&mut self, execution_id: &str, update: impl FnOnce(&mut Self) -> R) -> R {
        let mut original = std::mem::take(&mut self.execution_state);
        let selected = original.execution(execution_id).unwrap_or_default();
        self.execution_state = selected.clone();
        let result = update(self);
        let updated = std::mem::take(&mut self.execution_state);
        if updated != selected {
            if let Some(action) = selected.waitable_task() {
                original.remove(action);
            }
            original.insert(updated);
        }
        self.execution_state = original;
        result
    }

    /// Explicitly dispose one recoverable unknown outcome after the owner has
    /// checked the target. The exact durable action identity must match; this
    /// never claims success/failure and never authorizes a retry. A later result
    /// is no longer allowed to replace the placeholder, but may still be appended
    /// by the completion path as fenced untrusted audit evidence.
    pub fn manually_dispose_unknown(
        &mut self,
        work_id: i64,
        execution_id: &str,
        now: impl Into<String>,
    ) -> bool {
        let now = now.into();
        self.with_execution(execution_id, |session| {
            session.manually_dispose_unknown_single(work_id, execution_id, now)
        })
    }

    /// Whether `message_id` falls within the covered range of any retained
    /// checkpoint across all policy entries. Covered messages must never be
    /// rewritten in place.
    pub fn is_checkpoint_covered(&self, message_id: &str) -> bool {
        let Some(target_pos) = self
            .conversation
            .iter()
            .position(|message| message.message_id == message_id)
        else {
            return false;
        };
        let archived = self.archived_message_count as usize;
        let logical_target = archived.saturating_add(target_pos);
        self.model_context_state.entries.iter().any(|entry| {
            let Some(checkpoint) = entry.checkpoint.as_ref() else {
                return false;
            };
            let v1 = checkpoint.v1();
            let Some(through_pos) = self
                .conversation
                .iter()
                .position(|message| message.message_id == v1.covered_through_message_id)
            else {
                return false;
            };
            let logical_through = archived.saturating_add(through_pos);
            let logical_from = match self
                .conversation
                .iter()
                .position(|message| message.message_id == v1.covered_from_message_id)
            {
                Some(from_pos) => archived.saturating_add(from_pos),
                None if archived > 0 && (v1.covered_start_index as usize) < archived => {
                    v1.covered_start_index as usize
                }
                None => return false,
            };
            logical_target >= logical_from && logical_target <= logical_through
        })
    }

    fn unique_message_id(&mut self, base: &str) -> String {
        if self.archived_message_count == 0
            && self.conversation.iter().all(|m| m.message_id != base)
        {
            return base.to_string();
        }
        loop {
            self.next_unique_message_seq = self.next_unique_message_seq.saturating_add(1);
            let candidate = if self.archived_message_count == 0 && self.next_unique_message_seq == 1
            {
                format!("{base}:2")
            } else {
                format!("{base}:{}", self.next_unique_message_seq)
            };
            if self.conversation.iter().all(|m| m.message_id != candidate) {
                return candidate;
            }
        }
    }

    fn manually_dispose_unknown_single(
        &mut self,
        work_id: i64,
        execution_id: &str,
        now: impl Into<String>,
    ) -> bool {
        let (action, placeholder_id) = match &self.execution_state {
            ExecutionState::OutcomeUnknown {
                action,
                placeholder_message_id,
                ..
            } if action.work_id == work_id && action.execution_id == execution_id => {
                (action.clone(), placeholder_message_id.clone())
            }
            _ => return false,
        };
        let anchors: Vec<_> = self
            .conversation
            .iter()
            .enumerate()
            .filter(|(_, message)| message.message_id == placeholder_id)
            .map(|(index, _)| index)
            .collect();
        let [index] = anchors.as_slice() else {
            return false;
        };
        let index = *index;
        let message = &mut self.conversation[index];
        if !matches!(
            message.role,
            crate::chat::ChatRole::Tool | crate::chat::ChatRole::UntrustedOutput
        ) || message.tool_call_id.is_none()
            || message
                .background_task_id
                .as_deref()
                .is_some_and(|id| id != action.action_request_id)
        {
            return false;
        }
        // This is a new runtime receipt, not the original Provider result.
        // Derive a new identity/digest while preserving the original authority
        // and lineage. Never leave the old envelope attached to changed bytes.
        let call_id = message.tool_call_id.clone().unwrap();
        if self.is_checkpoint_covered(&placeholder_id) {
            let Ok(labelled) = crate::model_message_labels::rewritten_result(
                &self.conversation,
                index,
                &call_id,
                &crate::model_content::ModelContent::constant(MANUALLY_DISPOSED_OUTCOME_UNKNOWN),
                crate::model_message_labels::ServerResultSource::ManualOutcomeDisposition,
            ) else {
                return false;
            };
            let event_id =
                self.unique_message_id(&format!("manual-dispose:{}", action.execution_id));
            let mut event =
                crate::chat::ChatMessage::system_event(event_id, MANUALLY_DISPOSED_OUTCOME_UNKNOWN);
            event.background_task_id = Some(action.action_request_id.clone());
            event.set_label(labelled.data_envelope);
            self.conversation.push(event);
        } else {
            if crate::model_message_labels::rewrite_result(
                &mut self.conversation,
                index,
                &call_id,
                &crate::model_content::ModelContent::constant(MANUALLY_DISPOSED_OUTCOME_UNKNOWN),
                crate::model_message_labels::ServerResultSource::ManualOutcomeDisposition,
            )
            .is_err()
            {
                return false;
            }
            self.conversation[index].set_image(None);
        }
        let now = now.into();
        self.manual_outcome_disposition = Some(ManualOutcomeDisposition {
            action,
            placeholder_message_id: placeholder_id,
            disposed_at: now.clone(),
        });
        self.execution_state = ExecutionState::None;
        self.updated_at = now;
        true
    }

    /// The index of the result of `action`'s call `call_id`: the start
    /// receipt or placeholder its later results land on.
    pub fn action_anchor(&self, action: &ActionIdentity, call_id: &str) -> Option<usize> {
        if !self.execution_state.contains(action) {
            return None;
        }
        let expected_placeholder = match self.execution_state.execution(&action.execution_id) {
            Some(ExecutionState::OutcomeUnknown {
                placeholder_message_id,
                ..
            }) => Some(placeholder_message_id),
            _ => None,
        };
        let mut matches = self.conversation.iter().enumerate().filter(|(_, message)| {
            if let Some(placeholder_id) = expected_placeholder.as_deref() {
                message.message_id == placeholder_id
                    && message.tool_call_id.as_deref() == Some(call_id)
            } else {
                message.tool_call_id.as_deref() == Some(call_id)
            }
        });
        let (index, message) = matches.next()?;
        if matches.next().is_some()
            || !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
            || message
                .background_task_id
                .as_ref()
                .is_some_and(|id| id != &action.action_request_id)
        {
            return None;
        }
        Some(index)
    }

    /// Transition an outstanding [`ExecutionState::Executing`] to
    /// [`ExecutionState::OutcomeUnknown`] when a dispatched work item was recovered
    /// with no result (its owner crashed before finalizing and the host is not known
    /// to have completed it). Without this, a session left `Executing` by a
    /// background dispatch whose owner dies would block new mutation forever, because
    /// nothing else transitions it. Repurpose the running-task tool result (closing
    /// `tool_call_id`, written by the `Dispatched` arm) as the placeholder a late
    /// real result can still replace via [`apply_completion`], rewriting its text
    /// and label to the unknown-outcome placeholder. A label that cannot be
    /// derived is dropped, so model egress fails closed.
    ///
    /// Only acts when the machine is `Executing` for this `execution_id` **and** the
    /// running-task result closing `tool_call_id` is present (needed as the reconcile
    /// anchor); returns whether the transition happened. Pure: the caller persists
    /// under its own CAS.
    ///
    /// [`apply_completion`]: Self::apply_completion
    pub fn mark_execution_unknown(
        &mut self,
        execution_id: &str,
        tool_call_id: &str,
        now: impl Into<String>,
    ) -> bool {
        let now = now.into();
        self.with_execution(execution_id, |session| {
            session.mark_execution_unknown_single(execution_id, tool_call_id, now)
        })
    }

    fn mark_execution_unknown_single(
        &mut self,
        execution_id: &str,
        tool_call_id: &str,
        now: impl Into<String>,
    ) -> bool {
        let action = match &self.execution_state {
            ExecutionState::Executing { action, .. } if action.execution_id == execution_id => {
                action.clone()
            }
            _ => return false,
        };
        // Anchor on the running-task tool result closing this call. Absent it there
        // is nothing to reconcile a late result against, so leave the state as-is.
        let Some(index) = self.action_anchor(&action, tool_call_id) else {
            return false;
        };
        let anchor_id = self.conversation[index].message_id.clone();
        let placeholder_id = if self.is_checkpoint_covered(&anchor_id) {
            let event_id = self.unique_message_id(&format!("outcome-unknown:{execution_id}"));
            let label = crate::model_message_labels::rewritten_result(
                &self.conversation,
                index,
                tool_call_id,
                &crate::model_content::ModelContent::constant(RECOVER_OUTCOME_UNKNOWN),
                crate::model_message_labels::ServerResultSource::ExecutionOutcomeUnknown,
            )
            .ok()
            .and_then(|labelled| labelled.data_envelope);
            let mut event = crate::chat::ChatMessage::untrusted_output(
                &event_id,
                tool_call_id,
                &action.action_request_id,
                RECOVER_OUTCOME_UNKNOWN,
            );
            event.set_label(label);
            event.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Unknown);
            self.conversation.push(event);
            event_id
        } else {
            if crate::model_message_labels::rewrite_result(
                &mut self.conversation,
                index,
                tool_call_id,
                &crate::model_content::ModelContent::constant(RECOVER_OUTCOME_UNKNOWN),
                crate::model_message_labels::ServerResultSource::ExecutionOutcomeUnknown,
            )
            .is_err()
            {
                let msg = &mut self.conversation[index];
                msg.replace_content(RECOVER_OUTCOME_UNKNOWN.to_string(), None);
            }
            self.conversation[index].tool_status =
                Some(desk_agent_protocol::agent_event::ToolStatus::Unknown);
            anchor_id
        };
        self.ui_references.unknown_file_outcome(tool_call_id);
        let now = now.into();
        self.execution_state = ExecutionState::OutcomeUnknown {
            action,
            placeholder_message_id: placeholder_id,
            since: now.clone(),
        };
        self.updated_at = now;
        true
    }

    /// Append a mid-conversation system-event notification identified by `event_id`,
    /// idempotently. The appended [`ChatRole::SystemEvent`] message's `message_id`
    /// **is** the `event_id`, so a redelivery of the same logical event — the
    /// durable completion queue is allowed to deliver more than once and requires
    /// the sink to dedupe — finds it already present and is a no-op.
    ///
    /// Returns whether the message was newly appended (`true`) or already present
    /// (`false`). Pure: the caller persists the mutated session under its own CAS.
    ///
    /// [`ChatRole::SystemEvent`]: crate::chat::ChatRole::SystemEvent
    pub fn append_event_if_absent(
        &mut self,
        event_id: &str,
        text: impl Into<String>,
        now: impl Into<String>,
    ) -> bool {
        if self.conversation.iter().any(|m| m.message_id == event_id) {
            return false;
        }
        self.conversation
            .push(crate::chat::ChatMessage::system_event(event_id, text));
        self.updated_at = now.into();
        true
    }

    /// Deliver a completed background execution's result into the conversation,
    /// idempotently keyed by `event_id`. This is the durable completion queue's sink,
    /// covering every way the result can relate to the conversation:
    ///
    /// - **Already delivered** — a message keyed by `event_id` is present (a
    ///   foreground result the loop keyed on the delivery id, or a prior delivery of
    ///   this same event): a no-op (`false`).
    /// - **Recovered unknown outcome** — the execution machine is
    ///   [`ExecutionState::OutcomeUnknown`] for this `execution_id`: replace the
    ///   placeholder tool result in place and re-key it to `event_id` so a later
    ///   redelivery is recognized as already delivered.
    /// - **Open tool call** — the call is still unanswered (a foreground save was
    ///   lost before it closed the call): close it with the real result, keyed by
    ///   `event_id`, keeping the model history well-formed.
    /// - **Closed tool call** — the call already has a result (a background dispatch
    ///   closed it with a running-task placeholder): append the completion as a
    ///   [`ChatRole::UntrustedOutput`] message keyed by `event_id`. The bytes are
    ///   device output, so they are fenced as untrusted data rather than injected
    ///   with `system` authority.
    ///
    /// In the last three cases an outstanding [`ExecutionState::Executing`] for this
    /// execution is cleared so a follow-up may mutate again. Returns whether the
    /// session was mutated. Pure: the caller persists under its own CAS.
    ///
    /// [`ChatRole::UntrustedOutput`]: crate::chat::ChatRole::UntrustedOutput
    pub fn apply_completion(
        &mut self,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: impl Into<String>,
        now: impl Into<String>,
    ) -> bool {
        self.apply_completion_with_envelope(
            event_id,
            execution_id,
            tool_call_id,
            background_task_id,
            result_text,
            None,
            crate::seam::ToolOutputFormat::Text,
            Default::default(),
            now,
        )
    }

    /// Envelope-aware form used by generic Provider completions. The exact
    /// persisted bytes and their lineage remain attached when the completion is
    /// replayed into a later model turn.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_completion_with_envelope(
        &mut self,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: impl Into<String>,
        result_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
        result_format: crate::seam::ToolOutputFormat,
        metadata: crate::seam::ToolDelivery,
        now: impl Into<String>,
    ) -> bool {
        if self.execution_state.tasks().into_iter().any(|action| {
            (action.execution_id == execution_id || action.action_request_id == background_task_id)
                && (action.execution_id != execution_id
                    || action.action_request_id != background_task_id)
        }) {
            return false;
        }
        let result_text = result_text.into();
        let now = now.into();
        self.with_execution(execution_id, |session| {
            session.apply_completion_with_envelope_single(
                event_id,
                execution_id,
                tool_call_id,
                background_task_id,
                result_text,
                result_envelope,
                result_format,
                metadata,
                now,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_completion_with_envelope_single(
        &mut self,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: impl Into<String>,
        result_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
        result_format: crate::seam::ToolOutputFormat,
        metadata: crate::seam::ToolDelivery,
        now: impl Into<String>,
    ) -> bool {
        // Idempotent: a message keyed by this event is already in the conversation.
        if self.conversation.iter().any(|m| m.message_id == event_id) {
            return false;
        }
        let result_text = result_text.into();
        let now = now.into();

        // A recovered unknown outcome must retain its exact anchor until the
        // original receipt has a valid destination. Missing or ambiguous anchors
        // cannot turn an unknown execution into an idle one.
        let tool = result_envelope
            .as_ref()
            .map_or("", |label| label.provenance.source_tool_name.as_str());
        let mut status = crate::chat::device_result_status(tool, &result_text, metadata.failed);
        let created = tool == crate::tool_names::DIRECTORY_CREATE
            && status == desk_agent_protocol::agent_event::ToolStatus::Completed;
        if created {
            status = desk_agent_protocol::agent_event::ToolStatus::CreatedWithoutAccess;
        }
        if let ExecutionState::OutcomeUnknown {
            action,
            placeholder_message_id,
            ..
        } = &self.execution_state
            && action.execution_id == execution_id
        {
            if action.action_request_id != background_task_id {
                return false;
            }
            let anchors: Vec<_> = self
                .conversation
                .iter()
                .enumerate()
                .filter(|(_, message)| message.message_id == *placeholder_message_id)
                .map(|(index, _)| index)
                .collect();
            let [index] = anchors.as_slice() else {
                return false;
            };
            let msg = &mut self.conversation[*index];
            if msg.tool_call_id.as_deref() != Some(tool_call_id)
                || !matches!(
                    msg.role,
                    crate::chat::ChatRole::Tool | crate::chat::ChatRole::UntrustedOutput
                )
                || msg
                    .background_task_id
                    .as_deref()
                    .is_some_and(|id| id != background_task_id)
            {
                return false;
            }
            let anchor_index = *index;
            let anchor_id = self.conversation[anchor_index].message_id.clone();
            if self.is_checkpoint_covered(&anchor_id) {
                let mut message = crate::chat::ChatMessage::untrusted_output(
                    event_id,
                    tool_call_id,
                    background_task_id,
                    result_text,
                );
                message.set_label(result_envelope);
                message.pending_delivery_format = Some(result_format);
                message.authorization = metadata.authorization;
                message.tool_status = Some(status);
                self.conversation.push(message);
            } else {
                let msg = &mut self.conversation[anchor_index];
                msg.replace_content(result_text, result_envelope);
                msg.message_id = event_id.to_string();
                msg.background_task_id = Some(background_task_id.to_string());
                msg.pending_delivery_format = Some(result_format);
                msg.authorization = metadata.authorization;
                msg.tool_status = Some(status);
                msg.tool_ok = None;
                msg.set_image(None);
            }
            self.execution_state = ExecutionState::None;
            self.updated_at = now;
            return true;
        }

        // Otherwise close the open call with the real result, or — if it is already
        // closed — append the completion as fenced untrusted output (device bytes,
        // never a `system` message); both keyed by event id.
        let open = unclosed_tool_call_ids(&self.conversation)
            .iter()
            .any(|id| id == tool_call_id);
        if created
            && metadata.directory_registration
            && matches!(&self.execution_state,ExecutionState::Executing{action,..} if action.execution_id==execution_id && action.action_request_id==background_task_id)
            && let Ok(receipt) = serde_json::from_str(&result_text)
            && let Ok(timestamp) = desk_utils::datetime::parse_rfc3339(&now)
            && crate::work_directory::register(
                self,
                tool_call_id,
                &receipt,
                timestamp.as_millisecond() as u64,
            )
        {
            status = desk_agent_protocol::agent_event::ToolStatus::Completed;
        }
        if open {
            let mut message =
                crate::chat::ChatMessage::tool_result(event_id, tool_call_id, result_text);
            message.background_task_id = Some(background_task_id.to_string());
            message.set_label(result_envelope);
            message.pending_delivery_format = Some(result_format);
            message.authorization = metadata.authorization;
            message.tool_status = Some(status);
            self.insert_call_result(message);
        } else {
            let mut message = crate::chat::ChatMessage::untrusted_output(
                event_id,
                tool_call_id,
                background_task_id,
                result_text,
            );
            message.set_label(result_envelope);
            message.pending_delivery_format = Some(result_format);
            message.authorization = metadata.authorization;
            message.tool_status = Some(status);
            self.conversation.push(message);
        }
        if matches!(
            &self.execution_state,
            ExecutionState::Executing { action, .. } if action.execution_id == execution_id
        ) {
            self.execution_state = ExecutionState::None;
        }
        self.updated_at = now;
        true
    }

    /// Every tool-call id the conversation holds, on a call or a result. A
    /// model response may not reuse one ([`crate::tool_call_ids`]), so each
    /// id names exactly one call of this session.
    pub fn issued_call_ids(&self) -> std::collections::BTreeSet<String> {
        self.conversation
            .iter()
            .flat_map(|message| {
                message
                    .tool_calls
                    .iter()
                    .map(|call| call.id.as_str())
                    .chain(message.tool_call_id.as_deref())
            })
            .map(str::to_owned)
            .collect()
    }

    /// The tool-call ids the conversation left unanswered — an agent tool call
    /// with no matching tool result, left dangling when a turn was interrupted
    /// mid-execution. A recovering [`SessionSeam`] reads these to correlate the
    /// in-flight call with its durable work item before deciding the recovery
    /// [`verdict`]. First-seen order, de-duplicated.
    ///
    /// [`verdict`]: RecoveryVerdict
    /// [`SessionSeam`]: crate::seam::SessionSeam
    pub fn unclosed_tool_call_ids(&self) -> Vec<String> {
        let mut open = unclosed_tool_call_ids(&self.conversation);
        if let Some(pause) = &self.decision_pause
            && pause.kind == crate::proposal_review::DecisionKind::OwnerQuestion
            && self
                .owner_question
                .as_ref()
                .is_some_and(|wait| wait.view.wait_id == pause.id)
        {
            open.retain(|id| id != &pause.call_id);
        }
        // A paused step runs nothing: neither its held call nor the later calls
        // of the step are in flight. Released calls are ordinary open calls.
        if let Some(waiting) = &self.awaiting_permission {
            open.retain(|id| *id != waiting.tool_call_id && !waiting.pending_call_ids.contains(id));
        }
        open
    }

    /// Record that a step waits for an approval decision. `waiting` names the
    /// held call, its request, the issuing message and the step's later calls,
    /// which keep no result while waiting. A re-pause inside a continuation
    /// replaces the release, carrying over the up-front requests of calls still
    /// pending.
    pub fn pause_for_permission(&mut self, mut waiting: AwaitingPermission) {
        // A release of another step is left in place: the turn's settlement
        // closes its unstarted calls.
        if self
            .released_permission_call
            .as_ref()
            .is_some_and(|released| released.issuing_message_id == waiting.issuing_message_id)
            && let Some(released) = self.released_permission_call.take()
        {
            for action in released.actions {
                if waiting.pending_call_ids.contains(&action.call_id)
                    && !waiting.actions.iter().any(|a| a.call_id == action.call_id)
                {
                    waiting.actions.push(action);
                }
            }
            for entry in released.pre_requested {
                if waiting.pending_call_ids.contains(&entry.call_id)
                    && waiting.pre_requested_for(&entry.call_id).is_none()
                {
                    waiting.pre_requested.push(entry);
                }
            }
            let mut merged = released.prior_ui_writes;
            for entry in waiting.prior_ui_writes {
                upsert_prior_ui_write(
                    &mut merged,
                    &entry.call_id,
                    entry.target,
                    entry.executed,
                    entry.paused_for_permission,
                    entry.needs_replan,
                );
            }
            waiting.prior_ui_writes = merged;
        }
        self.released_in_claim = false;
        self.awaiting_permission = Some(Box::new(waiting));
    }

    /// Index of the agent message that issued a marker's step: the recorded
    /// issuing message, or the latest message issuing its call.
    pub fn marker_issuing_index(&self, marker: &AwaitingPermission) -> Option<usize> {
        if marker.issuing_message_id.is_empty() {
            return self.conversation.iter().rposition(|message| {
                message.role == crate::chat::ChatRole::Assistant
                    && message
                        .tool_calls
                        .iter()
                        .any(|call| call.id == marker.tool_call_id)
            });
        }
        self.conversation.iter().rposition(|message| {
            message.role == crate::chat::ChatRole::Assistant
                && message.message_id == marker.issuing_message_id
        })
    }

    /// Index just past the call group of the agent message at `issuing`.
    fn issuing_group_end(&self, issuing: usize) -> usize {
        let calls = &self.conversation[issuing].tool_calls;
        let mut end = issuing + 1;
        while self.conversation.get(end).is_some_and(|message| {
            message.role == crate::chat::ChatRole::Tool
                && message
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| calls.iter().any(|call| call.id == id))
        }) {
            end += 1;
        }
        end
    }

    /// Whether `call_id` has a result after the agent message at `issuing`.
    pub fn answered_after(&self, issuing: usize, call_id: &str) -> bool {
        self.conversation[issuing + 1..]
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some(call_id))
    }

    /// Close the unanswered `calls` of the step issued at `issuing`, in order,
    /// at the end of its call group so the group stays contiguous. Returns the
    /// closed ids.
    fn close_step_calls(
        &mut self,
        issuing: usize,
        calls: &[(&str, &'static str)],
        source: crate::model_message_labels::ServerResultSource,
        id_prefix: &str,
    ) -> Result<Vec<String>, AgentError> {
        let parent = self.conversation[issuing].data_envelope.clone();
        let issuing_message_id = self.conversation[issuing].message_id.clone();
        let mut closed = Vec::new();
        for (call_id, text) in calls {
            if !self.conversation[issuing]
                .tool_calls
                .iter()
                .any(|call| call.id == *call_id)
                || self.answered_after(issuing, call_id)
            {
                continue;
            }
            let end = self.issuing_group_end(issuing);
            let message_id = if id_prefix == PAUSE_CLOSED_ID_PREFIX {
                format!("{id_prefix}-{call_id}")
            } else {
                crate::native_ids::stable(
                    crate::native_ids::Kind::Message,
                    &(id_prefix, issuing_message_id.as_str(), *call_id),
                )
            };
            let mut message = crate::chat::ChatMessage::tool_result_from(
                message_id,
                call_id,
                &crate::model_content::ModelContent::constant(text),
                parent.as_ref(),
                source,
            )?;
            message.turn_id = self.conversation[end - 1].turn_id.clone();
            self.conversation.insert(end, message);
            closed.push((*call_id).to_string());
        }
        Ok(closed)
    }

    /// The step calls of the released marker, for recovery: the issuing
    /// message id and the released, dispatching and pending call ids.
    pub fn released_step_calls(&self) -> Option<(&str, Vec<String>)> {
        let released = self.released_permission_call.as_ref()?;
        let mut ids = vec![released.tool_call_id.clone()];
        for id in released
            .dispatching
            .iter()
            .chain(released.pending_call_ids.iter())
        {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        Some((released.issuing_message_id.as_str(), ids))
    }

    /// Whether `message` is the action source of `call_id` in a continued
    /// step: the released call or the call being dispatched, only in the
    /// message that issued the step.
    pub fn released_step_source(&self, message: &crate::chat::ChatMessage, call_id: &str) -> bool {
        self.released_permission_call
            .as_ref()
            .is_some_and(|released| {
                (released.tool_call_id == call_id
                    || released.dispatching.as_deref() == Some(call_id))
                    && message.message_id == released.issuing_message_id
            })
    }

    /// Settle the unstarted calls of a released step: the released call gets
    /// `released_text` and each pending call `pending_text`, unless it is the
    /// call being dispatched or already has a result. The marker is kept, so
    /// recovery can still tell which calls belong to the step. Returns the
    /// closed ids.
    pub fn close_released_unstarted(
        &mut self,
        released_text: &'static str,
        pending_text: &'static str,
    ) -> Result<Vec<String>, AgentError> {
        let Some(released) = self.released_permission_call.clone() else {
            return Ok(Vec::new());
        };
        let Some(issuing) = self.marker_issuing_index(&released) else {
            return Ok(Vec::new());
        };
        let dispatching = released.dispatching.as_deref();
        let mut calls = Vec::new();
        if dispatching != Some(released.tool_call_id.as_str()) {
            calls.push((released.tool_call_id.as_str(), released_text));
        }
        calls.extend(
            released
                .pending_call_ids
                .iter()
                .filter(|id| Some(id.as_str()) != dispatching && **id != released.tool_call_id)
                .map(|id| (id.as_str(), pending_text)),
        );
        self.close_step_calls(
            issuing,
            &calls,
            crate::model_message_labels::ServerResultSource::PermissionResumeNotExecuted,
            "released-not-started",
        )
    }

    /// Whether every request of approval group `group_id` is settled: none
    /// can still be decided by the owner or an AI reviewer.
    pub fn permission_group_settled(&self, group_id: &str) -> bool {
        permission_group_settled(&self.permission_requests, group_id)
    }

    /// Whether approval group `group_id` ended by decisions: every request
    /// is approved, partially approved or denied. Only such a group issues
    /// its grants; a group that also ended by withdrawal, revalidation or
    /// replacement grants nothing.
    pub fn permission_group_issued(&self, group_id: &str) -> bool {
        self.permission_requests
            .iter()
            .filter(|request| {
                request
                    .group
                    .as_ref()
                    .is_some_and(|group| group.group_id == group_id)
            })
            .all(|request| {
                matches!(
                    request.state,
                    crate::dynamic_run::PermissionRequestState::Approved
                        | crate::dynamic_run::PermissionRequestState::PartiallyApproved
                        | crate::dynamic_run::PermissionRequestState::Denied
                )
            })
    }

    /// Whether `item_id` in `request` is approved at the current input revision
    /// and, when grouped, after its whole group was issued by decisions.
    /// `PartiallyApproved` fails closed unless a matching decision record
    /// explicitly approves `item_id`.
    pub fn permission_item_approved(
        &self,
        request: &crate::dynamic_run::PermissionRequest,
        item_id: &str,
    ) -> bool {
        use crate::dynamic_run::PermissionRequestState;
        if request.input_revision != self.input_revision
            || !request
                .group
                .as_ref()
                .is_none_or(|group| self.permission_group_issued(&group.group_id))
        {
            return false;
        }
        let item_approved = self
            .permission_decisions
            .iter()
            .rev()
            .find(|decision| {
                decision.request_id == request.request_id
                    && decision.input_revision == request.input_revision
            })
            .map(|decision| {
                decision
                    .items
                    .iter()
                    .any(|item| item.item_id == item_id && item.approved)
            });
        match request.state {
            PermissionRequestState::Approved => item_approved.unwrap_or(true),
            PermissionRequestState::PartiallyApproved => item_approved.unwrap_or(false),
            _ => false,
        }
    }

    /// Whether the request `request_id` may resume now: it has no group, or
    /// its group is settled.
    pub fn permission_request_group_settled(&self, request_id: &str) -> bool {
        self.permission_requests
            .iter()
            .find(|request| request.request_id == request_id)
            .and_then(|request| request.group.as_ref())
            .is_none_or(|group| self.permission_group_settled(&group.group_id))
    }

    /// Whether `request_id` is the marker's own request or belongs to the
    /// approval group the marker waits for.
    fn marker_accepts_request(&self, marker: &AwaitingPermission, request_id: &str) -> bool {
        marker.request_id == request_id
            || marker.group_id.as_deref().is_some_and(|group_id| {
                self.permission_requests.iter().any(|request| {
                    request.request_id == request_id
                        && request
                            .group
                            .as_ref()
                            .is_some_and(|group| group.group_id == group_id)
                })
            })
    }

    /// Whether a paused or continuing step still reads `request_id`.
    fn marker_referenced_request(&self, request_id: &str) -> bool {
        self.awaiting_permission
            .iter()
            .chain(self.released_permission_call.iter())
            .any(|marker| marker.references_request(request_id))
    }

    /// Requests the projection cannot evict: every pending request and every
    /// request a step marker references.
    pub fn non_evictable_permission_requests(&self) -> usize {
        self.permission_requests
            .iter()
            .filter(|request| {
                request.state.can_user_decide()
                    || self.marker_referenced_request(&request.request_id)
            })
            .count()
    }

    /// Index just past the call group that issued `tool_call_id`: the agent
    /// message and the tool results that directly follow it. A late completion
    /// (untrusted output) of one of its calls is not part of the group: model
    /// context grouping accepts only tool results there.
    fn call_group_end(&self, tool_call_id: &str) -> Option<usize> {
        let index = self.conversation.iter().rposition(|message| {
            message.role == crate::chat::ChatRole::Assistant
                && message
                    .tool_calls
                    .iter()
                    .any(|call| call.id == tool_call_id)
        })?;
        let calls = &self.conversation[index].tool_calls;
        let mut end = index + 1;
        while self.conversation.get(end).is_some_and(|message| {
            message.role == crate::chat::ChatRole::Tool
                && message
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| calls.iter().any(|call| call.id == id))
        }) {
            end += 1;
        }
        Some(end)
    }

    /// Write the result of a call that is still open at the end of its call
    /// group, so a late completion appended after the open call never splits
    /// the call from its results.
    fn insert_call_result(&mut self, message: crate::chat::ChatMessage) {
        let at = message
            .tool_call_id
            .as_deref()
            .and_then(|id| self.call_group_end(id))
            .unwrap_or(self.conversation.len());
        self.conversation.insert(at, message);
    }

    /// Give the paused call its only result, `text`, at the end of its call
    /// group so the group stays contiguous, and drop the marker. Later turns
    /// treat it like any other call that did not run.
    pub fn close_awaiting_permission(
        &mut self,
        text: &'static str,
    ) -> Result<Vec<String>, AgentError> {
        let Some(waiting) = self.awaiting_permission.take() else {
            return Ok(Vec::new());
        };
        let issuing = self
            .marker_issuing_index(&waiting)
            .ok_or_else(|| AgentError {
                kind: AgentErrorKind::Internal,
                message: "paused permission call is missing".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })?;
        let mut calls = vec![(waiting.tool_call_id.as_str(), text)];
        calls.extend(
            waiting
                .pending_call_ids
                .iter()
                .map(|id| (id.as_str(), AWAITING_STEP_CALL_CLOSED)),
        );
        self.close_step_calls(
            issuing,
            &calls,
            crate::model_message_labels::ServerResultSource::PermissionPauseClosed,
            PAUSE_CLOSED_ID_PREFIX,
        )
    }

    /// Claim the approval resume of `request_id`: release the call it paused,
    /// begin the turn and record the decision as its trigger. Hosts wrap this in
    /// their claim transaction and map the two failure steps themselves.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_permission_resume(
        &mut self,
        request_id: &str,
        turn_id: &str,
        stream_request_id: Option<String>,
        connection_id: Option<String>,
        policy_revision: i64,
        current_pdp_scope: AgentScope,
        now: impl Into<String>,
    ) -> Result<Vec<String>, ResumeClaimError> {
        // A grouped request resumes only once every request of its group is
        // settled; until then the resume stays pending and nothing changes.
        if !self.permission_request_group_settled(request_id) {
            return Err(ResumeClaimError::GroupPending);
        }
        let (_, mut closed_ids) = self
            .release_awaiting_permission(request_id)
            .map_err(|_| ResumeClaimError::Release)?;
        closed_ids.extend(
            self.begin_turn(
                turn_id,
                stream_request_id,
                connection_id,
                policy_revision,
                current_pdp_scope,
                now,
            )
            .map_err(|_| ResumeClaimError::Busy)?,
        );
        self.adopt_trigger(TriggerOrigin::PermissionDecision, turn_id);
        Ok(closed_ids)
    }

    /// Release the paused call for the approval resume of `request_id`. It is
    /// released only while its call group still ends the conversation; if other
    /// messages arrived meanwhile, it is closed and the model calls it again.
    pub fn release_awaiting_permission(
        &mut self,
        request_id: &str,
    ) -> Result<(bool, Vec<String>), AgentError> {
        let Some(waiting) = self
            .awaiting_permission
            .as_ref()
            .filter(|waiting| self.marker_accepts_request(waiting, request_id))
        else {
            return Ok((false, Vec::new()));
        };
        // Any request of the waited group releases the step; the marker keeps
        // its own request, whose decision the held call reads.
        if self
            .marker_issuing_index(waiting)
            .is_some_and(|issuing| self.issuing_group_end(issuing) == self.conversation.len())
        {
            self.released_permission_call = self.awaiting_permission.take();
            self.released_in_claim = true;
            return Ok((true, Vec::new()));
        }
        let closed = self.close_awaiting_permission(AWAITING_PERMISSION_INTERRUPTED)?;
        Ok((false, closed))
    }

    /// Recover an orphaned **active** session (its lease expired and was taken over)
    /// into a well-formed, settled state, per an explicitly supplied [`verdict`].
    ///
    /// A crash mid-turn can leave the conversation malformed: an agent
    /// tool-call message with no matching tool result (the loop never returned from
    /// `confirm_and_exec`). Recovery closes every such unclosed tool call with a
    /// placeholder result so the model history replays cleanly, settles the turn to
    /// [`TurnState::Failed`] so a read-only follow-up can be claimed, and sets the
    /// execution machine according to the verdict:
    ///
    /// - [`NotExecuted`] — the command provably never ran: a plain "not executed"
    ///   result; execution machine cleared to [`None`] (a later turn may mutate).
    /// - [`OutcomeUnknown`] — dispatched with a recoverable identity: a placeholder
    ///   a late real result can replace through [`apply_completion`]; only
    ///   read-only follow-up until then.
    /// - [`InterruptedUnknown`] — no recoverable identity: closed as interrupted and
    ///   the conversation is permanently barred from new mutation, without
    ///   fabricating an unreconcilable identity.
    ///
    /// The caller (a [`SessionSeam`]) decides the verdict and performs this inside
    /// the same atomic claim that rotates the lease token; recovery itself is pure.
    ///
    /// [`verdict`]: RecoveryVerdict
    /// [`NotExecuted`]: RecoveryVerdict::NotExecuted
    /// [`OutcomeUnknown`]: RecoveryVerdict::OutcomeUnknown
    /// [`InterruptedUnknown`]: RecoveryVerdict::InterruptedUnknown
    /// [`None`]: ExecutionState::None
    /// [`apply_completion`]: Self::apply_completion
    /// [`SessionSeam`]: crate::seam::SessionSeam
    pub fn recover_session(&mut self, verdict: RecoveryVerdict, now: impl Into<String>) {
        let now = now.into();
        // A call waiting for approval stays open: its card can still be decided,
        // and the release or the end of the wait writes its only result.
        let unclosed = self.unclosed_tool_call_ids();
        match verdict {
            RecoveryVerdict::NotExecuted => {
                for call_id in &unclosed {
                    self.insert_call_result(
                        crate::chat::ChatMessage::tool_result(
                            recovery_message_id(call_id),
                            call_id,
                            RECOVER_NOT_EXECUTED,
                        )
                        .with_tool_status(
                            desk_agent_protocol::agent_event::ToolStatus::NotExecuted,
                        ),
                    );
                }
                // Previously dispatched tasks remain independently recoverable.
            }
            RecoveryVerdict::OutcomeUnknown {
                tool_call_id,
                action,
            } => {
                // At most one mutating call is in flight at a time. Bind the
                // placeholder to the exact call correlated by the runtime's
                // durable work row; other dangling calls were never started.
                if unclosed.iter().any(|call_id| call_id == &tool_call_id) {
                    let placeholder_id = recovery_message_id(&tool_call_id);
                    self.insert_call_result(
                        crate::chat::ChatMessage::tool_result(
                            placeholder_id.clone(),
                            &tool_call_id,
                            RECOVER_OUTCOME_UNKNOWN,
                        )
                        .with_tool_status(desk_agent_protocol::agent_event::ToolStatus::Unknown),
                    );
                    self.execution_state.insert(ExecutionState::OutcomeUnknown {
                        action,
                        placeholder_message_id: placeholder_id,
                        since: now.clone(),
                    });
                } else {
                    // A runtime supplied an identity that cannot be correlated to
                    // the persisted conversation. Fail closed rather than attach
                    // the late result to the wrong tool call.
                    self.execution_state
                        .insert(ExecutionState::Interrupted { since: now.clone() });
                }
                for call_id in unclosed.iter().filter(|call_id| *call_id != &tool_call_id) {
                    self.insert_call_result(
                        crate::chat::ChatMessage::tool_result(
                            recovery_message_id(call_id),
                            call_id,
                            RECOVER_NOT_EXECUTED,
                        )
                        .with_tool_status(
                            desk_agent_protocol::agent_event::ToolStatus::NotExecuted,
                        ),
                    );
                }
            }
            RecoveryVerdict::BackgroundRunning {
                tool_call_id,
                action,
                run_mode,
            } => {
                if unclosed.iter().any(|call_id| call_id == &tool_call_id) {
                    let message = crate::chat::ChatMessage::background_task_running(
                        recovery_message_id(&tool_call_id),
                        &tool_call_id,
                        &action.action_request_id,
                        run_mode,
                    );
                    let message = self.label_recovery_message(&tool_call_id, message);
                    self.insert_call_result(message);
                    self.execution_state
                        .insert(ExecutionState::Executing { action, run_mode });
                } else {
                    self.execution_state
                        .insert(ExecutionState::Interrupted { since: now.clone() });
                }
                for call_id in unclosed.iter().filter(|call_id| *call_id != &tool_call_id) {
                    self.insert_call_result(
                        crate::chat::ChatMessage::tool_result(
                            recovery_message_id(call_id),
                            call_id,
                            RECOVER_NOT_EXECUTED,
                        )
                        .with_tool_status(
                            desk_agent_protocol::agent_event::ToolStatus::NotExecuted,
                        ),
                    );
                }
            }
            RecoveryVerdict::InterruptedUnknown => {
                for call_id in &unclosed {
                    self.insert_call_result(
                        crate::chat::ChatMessage::tool_result(
                            recovery_message_id(call_id),
                            call_id,
                            RECOVER_INTERRUPTED,
                        )
                        .with_tool_status(
                            desk_agent_protocol::agent_event::ToolStatus::NotExecuted,
                        ),
                    );
                }
                self.execution_state
                    .insert(ExecutionState::Interrupted { since: now.clone() });
            }
        }
        self.finish_turn(TurnState::Failed, now);
        crate::image_input::strip_session_images(&mut self.conversation);
    }
}

impl PersistedAgentSession {
    /// Attach an `InterruptedCallRecovery` envelope when the issuing assistant
    /// message carries a data envelope (leaving legacy unlabeled sessions untouched).
    fn label_recovery_message(
        &self,
        call_id: &str,
        message: crate::chat::ChatMessage,
    ) -> crate::chat::ChatMessage {
        let Some(parent) = self
            .conversation
            .iter()
            .rev()
            .find(|m| {
                m.role == ChatRole::Assistant && m.tool_calls.iter().any(|call| call.id == call_id)
            })
            .and_then(|m| m.data_envelope.as_ref())
        else {
            return message;
        };
        let content = crate::model_content::ModelContent::server_text(message.text.clone());
        message
            .clone()
            .with_content(
                &content,
                crate::model_content::Labelling {
                    issuing: Some(parent),
                    call_id,
                    source:
                        crate::model_message_labels::ServerResultSource::InterruptedCallRecovery,
                    request_only: false,
                },
            )
            .unwrap_or(message)
    }

    /// The assistant message that issued tool call `call_id`: the latest one
    /// carrying it.
    pub fn issuing_message_id(&self, call_id: &str) -> Option<&str> {
        self.conversation
            .iter()
            .rev()
            .find(|message| {
                message.role == ChatRole::Assistant
                    && message.tool_calls.iter().any(|call| call.id == call_id)
            })
            .map(|message| message.message_id.as_str())
    }

    /// The exemption record of command call `call_id` as issued by its
    /// current issuing message.
    pub fn command_exemption(
        &self,
        call_id: &str,
    ) -> Option<&crate::command_confirmation::CommandExemption> {
        let issuing = self.issuing_message_id(call_id)?;
        self.command_exemptions
            .iter()
            .find(|record| record.tool_call_id == call_id && record.issuing_message_id == issuing)
    }

    /// Record that command call `call_id` runs without approval. Repeating
    /// the record of the same call keeps the first one.
    pub fn record_command_exemption(
        &mut self,
        call_id: &str,
        exemption: desk_agent_protocol::exec::ApprovalExemption,
        confirmation: &crate::command_confirmation::CommandConfirmation,
    ) {
        if self.command_exemption(call_id).is_some() {
            return;
        }
        let Some(issuing) = self.issuing_message_id(call_id) else {
            return;
        };
        self.command_exemptions
            .push(crate::command_confirmation::CommandExemption {
                issuing_message_id: issuing.to_owned(),
                tool_call_id: call_id.to_owned(),
                exemption,
                confirmation: confirmation.clone(),
            });
    }

    /// Whether `record` belongs to a command call of its issuing message that
    /// has no result yet. `open` holds the conversation's unanswered call ids.
    fn exemption_is_open(
        &self,
        record: &crate::command_confirmation::CommandExemption,
        open: &[String],
    ) -> bool {
        open.contains(&record.tool_call_id)
            && self.issuing_message_id(&record.tool_call_id)
                == Some(record.issuing_message_id.as_str())
    }

    /// Label only the runtime's exact interrupted-call placeholders and provable
    /// background-task running recovery receipts. Never assign export authority
    /// to arbitrary unlabeled historical content.
    pub fn repair_recovery_result_labels(
        &mut self,
    ) -> Result<bool, desk_agent_protocol::AgentError> {
        let mut changed = false;
        for index in 0..self.conversation.len() {
            let message = &self.conversation[index];
            let Some(call_id) = message.tool_call_id.as_deref() else {
                continue;
            };
            if message.role != crate::chat::ChatRole::Tool
                || message.data_envelope.is_some()
                || message.message_id != recovery_message_id(call_id)
            {
                continue;
            }
            let content = if let Some(text) = match message.text.as_str() {
                RECOVER_NOT_EXECUTED => Some(RECOVER_NOT_EXECUTED),
                RECOVER_OUTCOME_UNKNOWN => Some(RECOVER_OUTCOME_UNKNOWN),
                RECOVER_INTERRUPTED => Some(RECOVER_INTERRUPTED),
                _ => None,
            } {
                crate::model_content::ModelContent::constant(text)
            } else if let Some(bg_id) = message.background_task_id.as_deref()
                && (message.text
                    == crate::chat::background_task_running_result(
                        bg_id,
                        desk_agent_protocol::exec::ExecRunMode::Foreground,
                    )
                    || message.text
                        == crate::chat::background_task_running_result(
                            bg_id,
                            desk_agent_protocol::exec::ExecRunMode::Background,
                        ))
            {
                crate::model_content::ModelContent::server_text(message.text.clone())
            } else {
                continue;
            };
            let parent = self.conversation[..index]
                .iter()
                .rev()
                .find(|parent| {
                    parent.role == crate::chat::ChatRole::Assistant
                        && parent.tool_calls.iter().any(|call| call.id == call_id)
                })
                .and_then(|parent| parent.data_envelope.as_ref());
            let labelled = message.clone().with_content(
                &content,
                crate::model_content::Labelling {
                    issuing: parent,
                    call_id,
                    source:
                        crate::model_message_labels::ServerResultSource::InterruptedCallRecovery,
                    request_only: false,
                },
            )?;
            if labelled.data_envelope.is_some() {
                self.conversation[index] = labelled;
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// The placeholder tool-result text written when recovery proves a mutating call
/// never ran.
/// Whether `text` is a recovery placeholder written for an interrupted or
/// uncertain call; such a body is server-authored.
pub fn is_recovery_placeholder(text: &str) -> bool {
    recovery_placeholder(text).is_some()
}

/// The fixed recovery placeholder equal to `text`, if any.
pub fn recovery_placeholder(text: &str) -> Option<&'static str> {
    [
        RECOVER_NOT_EXECUTED,
        RECOVER_OUTCOME_UNKNOWN,
        RECOVER_INTERRUPTED,
    ]
    .into_iter()
    .find(|placeholder| *placeholder == text)
}

const RECOVER_NOT_EXECUTED: &str = "not executed: the turn was interrupted before this command ran";
/// The placeholder text for a recovered call whose outcome is unknown but
/// reconcilable; a late real result replaces it in place.
pub(crate) const RECOVER_OUTCOME_UNKNOWN: &str = "Execution did not return a conclusive receipt. Read the current target state before choosing the next action. Other authorized writes remain available, and no user acknowledgement is required. Do not infer success or blindly repeat the action.";
/// The placeholder text for a recovered call with no recoverable identity (the
/// model must inspect the current target state).
const RECOVER_INTERRUPTED: &str = "The turn was interrupted without a recoverable action receipt. Read the current target state before choosing the next action. Other authorized writes remain available; no user acknowledgement is required.";

/// Deterministic message id for a recovery-appended tool result, derived from the
/// closed tool call so it is unique within the conversation and stable for the
/// `OutcomeUnknown` placeholder's later in-place reconciliation.
fn recovery_message_id(tool_call_id: &str) -> String {
    format!("recover-{tool_call_id}")
}

/// Find tool-call ids that have no matching tool-result message — an agent
/// tool call left unanswered when a turn was interrupted mid-execution. Preserves
/// first-seen order and de-duplicates.
/// Result of a paused call whose wait ended without its approval resume.
pub const AWAITING_PERMISSION_INTERRUPTED: &str =
    "not executed: the wait for approval ended before this call ran; call it again if still needed";
/// Result of a later call of a paused step whose wait ended.
pub const AWAITING_STEP_CALL_CLOSED: &str = "not executed: an earlier call in this step was waiting for approval, and the wait ended before this call ran; call it again if still needed";
/// Result of an unstarted call of a released step whose turn ended.
pub const RELEASED_TURN_ENDED: &str =
    "not executed: the turn ended before this call ran; call it again if still needed";
/// Message id prefix of a result closing a paused step's call.
const PAUSE_CLOSED_ID_PREFIX: &str = "permission-pause-closed";

/// Whether every request of approval group `group_id` is settled.
pub fn permission_group_settled(
    requests: &[crate::dynamic_run::PermissionRequest],
    group_id: &str,
) -> bool {
    !requests.iter().any(|request| {
        request.state.can_user_decide()
            && request
                .group
                .as_ref()
                .is_some_and(|group| group.group_id == group_id)
    })
}

fn unclosed_tool_call_ids(conversation: &[crate::chat::ChatMessage]) -> Vec<String> {
    let answered: std::collections::HashSet<&str> = conversation
        .iter()
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    let mut out: Vec<String> = Vec::new();
    for m in conversation {
        for c in &m.tool_calls {
            if !answered.contains(c.id.as_str()) && !out.iter().any(|x| x == &c.id) {
                out.push(c.id.clone());
            }
        }
    }
    out
}

/// The verdict a [`SessionSeam`] supplies to [`PersistedAgentSession::recover_session`]
/// when taking over an orphaned active session — how to close an outstanding
/// mutating tool call. Determining it requires runtime knowledge the pure session
/// does not hold (whether a durable work item was dispatched), so it is passed in.
///
/// [`SessionSeam`]: crate::seam::SessionSeam
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryVerdict {
    /// The command provably never ran (no dispatch); safe to clear the execution
    /// machine and allow a later mutation.
    NotExecuted,
    /// The command was dispatched and carries a recoverable identity; its outcome
    /// is unknown and a late result can reconcile it in place.
    OutcomeUnknown {
        /// The exact dangling call backed by the durable execution identity. A
        /// provider may return several tool calls in one agent message, so it
        /// is not necessarily the first still-unclosed call after a crash.
        tool_call_id: String,
        action: ActionIdentity,
    },
    /// No recoverable identity is known; close conservatively and bar further
    /// mutation without fabricating an unreconcilable identity.
    InterruptedUnknown,
    /// The durable command is still executing. Ordinary commands remain waitable.
    BackgroundRunning {
        run_mode: desk_agent_protocol::exec::ExecRunMode,
        tool_call_id: String,
        action: ActionIdentity,
    },
}

/// Add a [`TokenUsage`] delta into an accumulator, treating `None` as 0 and
/// preserving `Some` once either side reports a count.
fn add_usage(acc: &mut TokenUsage, delta: TokenUsage) {
    if let Some(d) = delta.input_tokens {
        acc.input_tokens = Some(acc.input_tokens.unwrap_or(0) + d);
    }
    if let Some(d) = delta.output_tokens {
        acc.output_tokens = Some(acc.output_tokens.unwrap_or(0) + d);
    }
}

/// Narrow `start` by `latest`: the intersection of two scopes (never broader than
/// `start`). Granted capabilities are the set intersection and expiry is the
/// earlier bound. Used for the narrow-only
/// mid-turn revision change (§5.3) — a running turn can only lose authority.
pub fn narrow_scope(start: &AgentScope, latest: &AgentScope) -> AgentScope {
    let granted: Vec<_> = start
        .granted
        .iter()
        .filter(|c| latest.granted.contains(c))
        .copied()
        .collect();
    let expires_at = match (&start.expires_at, &latest.expires_at) {
        (Some(a), Some(b)) => Some(if a <= b { a.clone() } else { b.clone() }),
        (Some(a), None) => Some(a.clone()),
        (None, b) => b.clone(),
    };
    AgentScope {
        granted,
        expires_at,
        policy_name: latest
            .policy_name
            .clone()
            .or_else(|| start.policy_name.clone()),
    }
}

// Keep the initial scope clone outside the session construction frame.
#[inline(never)]
fn clone_initial_scope(scope: &AgentScope) -> AgentScope {
    scope.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatMessage;

    /// A paused group: `paused` waits for approval, `later` was not started.
    fn paused_group() -> PersistedAgentSession {
        let mut state = session();
        let call = |id: &str| crate::chat::ToolCallRef {
            id: id.into(),
            name: "desktop_inspect_session".into(),
            arguments_json: "{}".into(),
        };
        state.conversation.push(ChatMessage::agent_tool_calls(
            "assistant",
            String::new(),
            vec![call("paused"), call("later")],
        ));
        state.conversation.push(ChatMessage::tool_result(
            "later-result",
            "later",
            "not executed",
        ));
        state.pause_for_permission(crate::session::AwaitingPermission {
            tool_call_id: "paused".into(),
            request_id: "request".into(),
            ..Default::default()
        });
        state
    }

    fn results_for(state: &PersistedAgentSession, id: &str) -> Vec<usize> {
        state
            .conversation
            .iter()
            .enumerate()
            .filter(|(_, message)| message.tool_call_id.as_deref() == Some(id))
            .map(|(index, _)| index)
            .collect()
    }

    #[test]
    fn a_paused_call_is_not_open_and_is_released_only_at_the_conversation_end() {
        let mut state = paused_group();
        assert!(state.unclosed_tool_call_ids().is_empty());
        assert!(!state.release_awaiting_permission("other").unwrap().0);
        assert!(state.release_awaiting_permission("request").unwrap().0);
        assert!(state.awaiting_permission.is_none());
        // Released, it is an ordinary open call the resume dispatches.
        assert_eq!(state.unclosed_tool_call_ids(), ["paused"]);

        // A message after the group means the wait was interrupted.
        let mut state = paused_group();
        state
            .conversation
            .push(ChatMessage::text("completion", ChatRole::User, "result"));
        assert!(!state.release_awaiting_permission("request").unwrap().0);
        assert!(state.released_permission_call.is_none());
        assert_eq!(
            results_for(&state, "paused"),
            [2],
            "closed inside its group"
        );
        assert_eq!(state.conversation[3].message_id, "completion");
    }

    #[test]
    fn steering_follows_only_the_released_approval_group_until_the_resume_ends() {
        let mut state = paused_group();
        state.surface = AgentSessionSurface::AiAgent;
        state.input_revision = 2;
        state.focus_epoch.input_revision = 2;
        state.capability_disclosure.focus_input_revision = 2;
        state.capability_disclosure.updated_input_revision = 2;
        state.bind_agent_input_targets(&[]).unwrap();
        state.adopt_trigger(TriggerOrigin::User, "initial");
        state.steering_phase = 196;
        let waiting = state.steer_target().unwrap();
        assert_eq!(waiting.anchor, "request");
        assert!(!state.is_turn_target(&waiting));
        state.version = 200;
        state
            .claim_permission_resume(
                "request",
                "resume",
                None,
                None,
                state.policy_revision,
                state.scope_snapshot.clone(),
                "2026-11-11T00:00:00Z",
            )
            .unwrap();
        let released = state.steer_target().unwrap();
        assert_eq!(released.anchor, waiting.anchor);
        assert!(state.is_turn_target(&released));
        assert!(
            state
                .accept_adjustment(&waiting, "direct", "direct")
                .is_err()
        );
        state.released_permission_call = None;
        state.advance_steering_phase();
        let mut state =
            PersistedAgentSession::decode_boxed_json(&state.encode_json_for_storage().unwrap())
                .unwrap();
        let planning = state.steer_target().unwrap();
        assert_eq!(planning.anchor, waiting.anchor);
        assert!(planning.phase_version > released.phase_version);
        assert!(state.is_turn_target(&planning));
        state.finish_turn(TurnState::Idle, "done");
        assert!(state.steer_target().is_none());
        state
            .begin_turn(
                "later",
                None,
                None,
                state.policy_revision,
                state.scope_snapshot.clone(),
                "later",
            )
            .unwrap();
        assert_eq!(state.steer_target().unwrap().anchor, "later");
    }

    #[test]
    fn an_approval_resume_claim_releases_its_call_and_records_the_decision() {
        let mut state = paused_group();
        let scope = state.scope_snapshot.clone();
        state
            .claim_permission_resume(
                "request",
                "resume",
                None,
                None,
                state.policy_revision,
                scope.clone(),
                "2026-11-11T00:00:00Z",
            )
            .unwrap();
        assert_eq!(
            state
                .released_permission_call
                .as_ref()
                .map(|call| call.tool_call_id.as_str()),
            Some("paused")
        );
        assert_eq!(state.trigger_origin, TriggerOrigin::PermissionDecision);
        // A busy session refuses the claim.
        assert_eq!(
            state.claim_permission_resume(
                "request",
                "again",
                None,
                None,
                state.policy_revision,
                scope.clone(),
                "2026-11-11T00:00:00Z",
            ),
            Err(ResumeClaimError::Busy)
        );
        // Messages after the group close the wait; the claim still begins.
        let mut state = paused_group();
        state
            .conversation
            .push(ChatMessage::text("completion", ChatRole::User, "result"));
        state
            .claim_permission_resume(
                "request",
                "resume",
                None,
                None,
                state.policy_revision,
                scope,
                "2026-11-11T00:00:00Z",
            )
            .unwrap();
        assert!(state.released_permission_call.is_none());
        assert_eq!(results_for(&state, "paused"), [2]);
    }

    #[test]
    fn any_other_claim_or_new_input_closes_the_paused_call_inside_its_group() {
        let mut state = paused_group();
        state
            .begin_turn(
                "turn",
                None,
                None,
                state.policy_revision,
                state.scope_snapshot.clone(),
                "2026-11-11T00:00:00Z",
            )
            .unwrap();
        assert!(state.awaiting_permission.is_none());
        assert_eq!(results_for(&state, "paused"), [2]);
        assert!(
            state.conversation[2]
                .text
                .starts_with(AWAITING_PERMISSION_INTERRUPTED)
        );

        let mut state = paused_group();
        let next = state.input_revision + 1;
        state.begin_focus_epoch(next, Vec::new()).unwrap();
        assert!(state.awaiting_permission.is_none());
        assert_eq!(results_for(&state, "paused"), [2]);
        assert!(state.conversation[2].text.contains("new owner message"));
    }
    #[test]
    fn boxed_decode_preserves_full_validation_and_the_exact_stored_state() {
        let original = session();
        let json = original.encode_json_for_storage().unwrap();
        let owned = PersistedAgentSession::decode_boxed_json(&json).unwrap();
        assert_eq!(*owned, PersistedAgentSession::decode_json(&json).unwrap());
        assert_eq!(*owned, original);
        let mut invalid: serde_json::Value = serde_json::from_str(&json).unwrap();
        invalid["conversation_schema_version"] = serde_json::json!(u64::MAX);
        assert!(PersistedAgentSession::decode_boxed_json(&invalid.to_string()).is_err());
    }

    #[test]
    fn boxed_snapshot_preserves_full_state_and_owns_independent_messages() {
        let mut original = session();
        original
            .conversation
            .push(ChatMessage::text("owner", ChatRole::User, "original"));
        let mut snapshot = original.clone_boxed();
        assert_eq!(*snapshot, original);
        snapshot.conversation[0].text.push_str(" changed");
        snapshot.version += 1;
        assert_eq!(original.conversation[0].text, "original");
        assert_ne!(snapshot.version, original.version);
    }
    #[test]
    fn context_notice_keeps_original_time_and_boundary_across_retries_and_restore() {
        let mut state = session();
        state
            .conversation
            .push(ChatMessage::text("first", ChatRole::User, "question"));
        assert!(state.record_context_notice(
            ContextNotice::adjusted("turn", crate::model_context::ContextNoticeKind::Refreshed),
            "2026-09-05T15:00:00Z".into()
        ));
        state
            .conversation
            .push(ChatMessage::text("later", ChatRole::Assistant, "answer"));
        assert!(!state.record_context_notice(
            ContextNotice::adjusted("turn", crate::model_context::ContextNoticeKind::Refreshed),
            "2026-09-05T16:00:00Z".into()
        ));
        let restored: PersistedAgentSession =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored.context_notices.len(), 1);
        assert_eq!(
            restored.context_notices[0].after_message_id.as_deref(),
            Some("first")
        );
        assert_eq!(
            restored.context_notices[0].created_at.as_deref(),
            Some("2026-09-05T15:00:00Z")
        );
    }
    #[test]
    fn context_notice_skips_internal_resume_messages_when_binding_boundary() {
        let mut state = session();
        state.conversation.push(ChatMessage::text(
            "visible-anchor",
            ChatRole::Assistant,
            "answer",
        ));
        let resume = crate::permission_resume::model_bound_permission_resume_message(
            "decision-resume:24-decision".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "original-model".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
            "original question",
        )
        .unwrap();
        state.conversation.push(resume);
        assert!(state.record_context_notice(
            ContextNotice::compacted("turn-compacted", 1, 2),
            "2026-12-11T06:44:04Z".into()
        ));
        assert_eq!(
            state.context_notices[0].after_message_id.as_deref(),
            Some("visible-anchor")
        );
    }
    use crate::context_attachment::{
        AttachmentBounds, AttachmentObjectRef, AttachmentState, CONTEXT_ATTACHMENT_SCHEMA_VERSION,
        ContextAttachmentKind,
    };
    use crate::dynamic_run::{
        GrantRequestItem, MAX_PERMISSION_REQUESTS, PERMISSION_REQUEST_SCHEMA_VERSION,
        PermissionRequest, PermissionRequestState,
    };
    use desk_agent_protocol::Capability;
    use desk_agent_protocol::capability_provider::CapabilityEffect;
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary,
        Sensitivity,
    };

    fn scope(granted: &[Capability]) -> AgentScope {
        AgentScope {
            granted: granted.to_vec(),
            expires_at: None,
            policy_name: None,
        }
    }

    #[test]
    fn interrupted_receipt_inherits_only_its_original_call_authority() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        let mut s = session();
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "original-model".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let mut call = crate::model_message_labels::model_bound_user_message(
            "call-message".into(),
            "pending action".into(),
            destination.clone(),
        )
        .unwrap();
        call.role = ChatRole::Assistant;
        call.tool_calls.push(ToolCallRef {
            id: "call".into(),
            name: "desktop_run_ui_actions".into(),
            arguments_json: "{}".into(),
        });
        let bytes = crate::model_egress::message_content_bytes(&call).unwrap();
        call.data_envelope = crate::model_message_labels::model_bound_user_message(
            "call-authority".into(),
            String::from_utf8(bytes).unwrap(),
            destination.clone(),
        )
        .unwrap()
        .data_envelope;
        s.conversation.push(call);
        s.recover_session(RecoveryVerdict::InterruptedUnknown, "now");
        let original_text = s.conversation.last().unwrap().text.clone();
        assert!(s.repair_recovery_result_labels().unwrap());
        let receipt = s.conversation.last().unwrap();
        assert_eq!(receipt.text, original_text);
        assert_eq!(
            receipt.data_envelope.as_ref().unwrap().allowed_destinations,
            vec![destination.clone()]
        );
        assert!(!s.repair_recovery_result_labels().unwrap());
        // Provable BackgroundRunning recovery messages are labelled on creation
        // and repaired when encountered unlabeled from history.
        let mut bg_call = crate::model_message_labels::model_bound_user_message(
            "bg-call-authority".into(),
            "run".into(),
            destination.clone(),
        )
        .unwrap();
        bg_call.role = ChatRole::Assistant;
        bg_call.tool_calls.push(ToolCallRef {
            id: "bg-call".into(),
            name: "run_command".into(),
            arguments_json: "{}".into(),
        });
        let bg_bytes = crate::model_egress::message_content_bytes(&bg_call).unwrap();
        bg_call.data_envelope = crate::model_message_labels::model_bound_user_message(
            "bg-call-authority".into(),
            String::from_utf8(bg_bytes).unwrap(),
            destination.clone(),
        )
        .unwrap()
        .data_envelope;
        s.conversation.push(bg_call);
        s.recover_session(
            RecoveryVerdict::BackgroundRunning {
                tool_call_id: "bg-call".into(),
                action: ActionIdentity::new(1, "bg-task-1", "exec-1", WorkKind::AgentExec),
                run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
            },
            "now",
        );
        assert!(s.conversation.last().unwrap().data_envelope.is_some());
        s.conversation.last_mut().unwrap().data_envelope = None;
        assert!(s.repair_recovery_result_labels().unwrap());
        assert_eq!(
            s.conversation
                .last()
                .unwrap()
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations,
            vec![destination]
        );
        let mut injected =
            ChatMessage::tool_result("recover-call", "call", "executed successfully");
        injected.message_id = "recover-call".into();
        s.conversation.push(injected);
        assert!(!s.repair_recovery_result_labels().unwrap());
        assert!(s.conversation.last().unwrap().data_envelope.is_none());
    }

    fn session() -> PersistedAgentSession {
        PersistedAgentSession::new(
            "conv-1",
            "actor-1",
            "device-1",
            7,
            scope(&[Capability::SystemReadInfo]),
            "2026-06-20T00:00:00Z",
        )
    }

    fn permission_request(id: usize, state: PermissionRequestState) -> PermissionRequest {
        PermissionRequest {
            input_source: None,
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: format!("permission-{id}"),
            input_revision: 1,
            state,
            items: vec![GrantRequestItem {
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                item_id: format!("item-{id}"),
                provider_id: "file.artifact".into(),
                tool_name: "create_text_artifact".into(),
                expected_effect: CapabilityEffect::WriteArtifact,
                resource_scope: Vec::new(),
                operation_scope: Vec::new(),
                export_destinations: Vec::new(),
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                suggested_max_uses: 1,
                reason: "test request".into(),
            }],
            created_at: "2026-08-29T00:00:00Z".into(),
            group: None,
        }
    }

    #[test]
    fn new_user_input_resets_only_focus_state_and_revalidates_pending_permission() {
        let mut value = session();
        value.surface = AgentSessionSurface::AiAgent;
        value.input_revision = 1;
        value.latest_input_seq = 1;
        value.focus_epoch.input_revision = 1;
        value.focus_epoch.bind_task_status();
        value.focus_epoch.record_step(TokenUsage {
            input_tokens: Some(99),
            output_tokens: Some(7),
            ..Default::default()
        });
        value.capability_disclosure.focus_input_revision = 1;
        value.capability_disclosure.updated_input_revision = 1;
        value.capability_disclosure.loaded_tool_names = vec!["system_read_info".into()];
        value.task_status_projection = Some(crate::dynamic_run::TaskStatusProjection {
            schema_version: crate::dynamic_run::TASK_STATUS_PROJECTION_SCHEMA_VERSION,
            revision: 1,
            items: Vec::new(),
            updated_at: "2026-09-03T00:00:00Z".into(),
        });
        value
            .add_permission_request(permission_request(1, PermissionRequestState::Pending))
            .unwrap();
        value.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(8, "exec_t9", "execution-9"),
            placeholder_message_id: "result-placeholder".into(),
            since: "2026-09-03T00:00:00Z".into(),
        };
        let durable_execution_fact = value.execution_state.clone();

        let changed = value.begin_focus_epoch(2, Vec::<String>::new()).unwrap();

        assert_eq!(changed.0, 1);
        assert_eq!(value.focus_epoch.input_revision, 2);
        assert_eq!(value.focus_epoch.steps_used, 0);
        assert_eq!(value.focus_epoch.tokens_used, TokenUsage::default());
        assert_eq!(value.focus_epoch.history_lookup_calls, 0);
        assert_eq!(value.focus_epoch.history_result_bytes, 0);
        assert_eq!(value.focus_epoch.task_status_input_revision, None);
        assert!(value.focus_epoch.selected_attachment_ids.is_empty());
        assert_eq!(value.capability_disclosure.focus_input_revision, 2);
        assert!(value.capability_disclosure.loaded_tool_names.is_empty());
        assert!(value.task_status_projection.is_none());
        assert_eq!(
            value.permission_requests[0].state,
            PermissionRequestState::NeedsRevalidation
        );
        assert_eq!(value.execution_state, durable_execution_fact);

        let unchanged = value.clone();
        assert_eq!(
            value.begin_focus_epoch(3, ["missing-attachment".into()]),
            Err("focus epoch references a missing or stale attachment")
        );
        assert_eq!(value, unchanged, "invalid selection must fail atomically");
    }

    #[test]
    fn goal_segment_preserves_pending_permissions_and_lifetime_usage() {
        let mut value = session();
        value.surface = AgentSessionSurface::AiAgent;
        value.input_revision = 1;
        value.focus_epoch.input_revision = 1;
        value.focus_epoch.record_step(TokenUsage {
            input_tokens: Some(50),
            ..Default::default()
        });
        value.capability_disclosure.focus_input_revision = 1;
        value.capability_disclosure.updated_input_revision = 1;
        value.capability_disclosure.loaded_tool_names = vec!["system_read_info".into()];
        let disclosure = value.capability_disclosure.clone();
        value.lifetime_steps = 5;
        value.lifetime_tokens.input_tokens = Some(500);
        value
            .add_permission_request(permission_request(1, PermissionRequestState::Pending))
            .unwrap();
        value
            .begin_goal_segment("goal-1", "source-message", 1, 1, 1)
            .unwrap();
        assert_eq!(value.focus_epoch.steps_used, 0);
        assert_eq!(
            value.focus_epoch.goal_segment.as_ref().unwrap().segment_seq,
            1
        );
        assert_eq!(value.capability_disclosure, disclosure);
        assert_eq!(value.lifetime_steps, 5);
        assert_eq!(value.lifetime_tokens.input_tokens, Some(500));
        assert_eq!(
            value.permission_requests[0].state,
            PermissionRequestState::Pending
        );
        assert_eq!(
            value.begin_goal_segment("goal-1", "source-message", 1, 1, 1),
            Err("invalid goal segment identity")
        );
    }

    #[test]
    fn permission_projection_evicts_oldest_non_decidable_history_at_capacity() {
        let mut value = session();
        value.input_revision = 1;
        for id in 0..MAX_PERMISSION_REQUESTS {
            value
                .add_permission_request(permission_request(id, PermissionRequestState::Approved))
                .unwrap();
        }

        value
            .add_permission_request(permission_request(
                MAX_PERMISSION_REQUESTS,
                PermissionRequestState::Pending,
            ))
            .unwrap();

        assert_eq!(value.permission_requests.len(), MAX_PERMISSION_REQUESTS);
        assert_eq!(value.permission_requests[0].request_id, "permission-1");
        assert_eq!(
            value.permission_requests.last().unwrap().request_id,
            format!("permission-{MAX_PERMISSION_REQUESTS}")
        );
    }

    #[test]
    fn permission_projection_never_evicts_a_user_decidable_request() {
        let mut value = session();
        value.input_revision = 1;
        value
            .add_permission_request(permission_request(0, PermissionRequestState::Pending))
            .unwrap();
        for id in 1..MAX_PERMISSION_REQUESTS {
            value
                .add_permission_request(permission_request(id, PermissionRequestState::Approved))
                .unwrap();
        }

        value
            .add_permission_request(permission_request(
                MAX_PERMISSION_REQUESTS,
                PermissionRequestState::Pending,
            ))
            .unwrap();

        assert_eq!(value.permission_requests.len(), MAX_PERMISSION_REQUESTS);
        assert_eq!(value.permission_requests[0].request_id, "permission-0");
        assert!(
            value
                .permission_requests
                .iter()
                .all(|request| request.request_id != "permission-1")
        );
    }

    #[test]
    fn permission_projection_fails_closed_when_every_entry_is_decidable() {
        let mut value = session();
        value.input_revision = 1;
        for id in 0..MAX_PERMISSION_REQUESTS {
            value
                .add_permission_request(permission_request(id, PermissionRequestState::Pending))
                .unwrap();
        }

        assert_eq!(
            value.add_permission_request(permission_request(
                MAX_PERMISSION_REQUESTS,
                PermissionRequestState::Pending,
            )),
            Err(crate::dynamic_run::DynamicRunContractError::InvalidPermissionItemCount)
        );
        assert_eq!(value.permission_requests.len(), MAX_PERMISSION_REQUESTS);
    }

    fn context_attachment(id: &str, client_request_id: &str) -> ContextAttachment {
        let digest = "a".repeat(64);
        ContextAttachment {
            schema_version: CONTEXT_ATTACHMENT_SCHEMA_VERSION,
            attachment_id: id.into(),
            client_request_id: client_request_id.into(),
            actor_id: "actor-1".into(),
            device_id: "device-1".into(),
            surface: AgentSessionSurface::AiAgent,
            kind: ContextAttachmentKind::Range,
            object_ref: AttachmentObjectRef {
                opaque_token: format!("token-{id}"),
                object_incarnation: format!("document-{id}"),
                source_provider_id: "document.live".into(),
                source_capability_id: "document.inspect.live".into(),
            },
            bounds: AttachmentBounds {
                max_bytes: 1024,
                max_objects: 16,
            },
            display_summary: format!("Book.xlsx / {id}"),
            created_at_unix_ms: 100,
            expires_at_unix_ms: 200,
            envelope: DataEnvelope {
                schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
                envelope_id: format!("envelope-{id}"),
                content: ContentRef::ImmutableBlob {
                    blob_id: format!("blob-{id}"),
                    sha256: digest.clone(),
                    size_bytes: 4,
                    media_type: "application/json".into(),
                },
                provenance: DataProvenance {
                    source_provider_id: "document.live".into(),
                    source_tool_name: "document_inspect_live".into(),
                    source_object_id: Some(id.into()),
                    source_envelope_ids: Vec::new(),
                },
                sensitivity: Sensitivity::Sensitive,
                allowed_destinations: Vec::new(),
                retention: RetentionBoundary {
                    expires_at_unix_ms: Some(200),
                    delete_with_run: true,
                },
            },
            state: AttachmentState::Active,
        }
    }

    #[test]
    fn refresh_context_is_atomic_immutable_and_idempotent() {
        let mut value = session();
        value.surface = AgentSessionSurface::AiAgent;
        let old = context_attachment("old", "attach-old");
        let replacement = context_attachment("new", "refresh-new");
        assert!(value.attach_context(old).unwrap());
        assert!(
            value
                .refresh_context(
                    "old",
                    AttachmentStaleReason::DocumentChanged,
                    replacement.clone(),
                )
                .unwrap()
        );
        assert!(matches!(
            value.context_attachments[0].state,
            AttachmentState::Stale {
                reason: AttachmentStaleReason::DocumentChanged
            }
        ));
        assert_eq!(value.active_context(150), vec![&replacement]);
        assert!(
            !value
                .refresh_context("old", AttachmentStaleReason::DocumentChanged, replacement,)
                .unwrap()
        );

        let reused = context_attachment("old", "refresh-reused");
        assert_eq!(
            value.refresh_context("old", AttachmentStaleReason::ObjectChanged, reused),
            Err(ContextAttachmentError::RefreshIdentityReused)
        );
    }

    /// A turn can be claimed from a settled state; a second claim while Running is
    /// rejected; claiming resets the turn-level counters and adopts the new scope.
    #[test]
    fn begin_turn_from_settled_and_resets_counters() {
        let mut s = session();
        s.current_turn_steps = 5;
        s.lifetime_steps = 9;
        let new_scope = scope(&[Capability::SystemReadInfo, Capability::SystemListProcesses]);
        s.begin_turn(
            "turn-1",
            Some("req-1".into()),
            Some("conn-1".into()),
            8,
            new_scope.clone(),
            "2026-06-20T00:01:00Z",
        )
        .expect("claim from idle");
        assert_eq!(s.turn_state, TurnState::Running);
        assert_eq!(s.current_turn_steps, 0, "turn counter reset");
        assert_eq!(s.lifetime_steps, 9, "lifetime counter preserved");
        assert_eq!(s.policy_revision, 8);
        // Turn boundary adopts the new (here expanded) scope.
        assert_eq!(s.scope_snapshot, new_scope);
        assert_eq!(s.turn_start_scope, new_scope);

        // A second claim while Running is refused.
        assert_eq!(
            s.begin_turn("turn-2", None, None, 8, new_scope, "t"),
            Err(TurnClaimError::Busy)
        );
    }

    /// State classification: settled states ([`Idle`]/[`Failed`]/[`Cancelled`])
    /// are claimable and the complement of the active states
    /// ([`Running`]/[`AwaitingApproval`]).
    #[test]
    fn turn_state_settled_and_active_partition() {
        for st in [TurnState::Idle, TurnState::Failed, TurnState::Cancelled] {
            assert!(st.is_settled(), "{st:?} settled");
            assert!(!st.is_active(), "{st:?} not active");
            assert!(st.can_claim(), "{st:?} claimable");
        }
        for st in [TurnState::Running, TurnState::AwaitingApproval] {
            assert!(st.is_active(), "{st:?} active");
            assert!(!st.is_settled(), "{st:?} not settled");
            assert!(!st.can_claim(), "{st:?} not claimable");
        }
    }

    /// A follow-up turn can be claimed after the previous turn ended in `Failed`,
    /// and the accumulated conversation history is preserved across the re-claim
    /// (so the model sees the prior turns). An `AwaitingApproval`/`Running` session
    /// stays `Busy`.
    #[test]
    fn settled_session_reclaims_and_keeps_history() {
        use crate::chat::{ChatMessage, ChatRole};
        let mut s = session();
        // First turn runs, accumulates history, then fails.
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .expect("first claim");
        s.conversation
            .push(ChatMessage::text("u1", ChatRole::User, "why is cpu high?"));
        s.conversation
            .push(ChatMessage::text("a1", ChatRole::Assistant, "checking..."));
        s.finish_turn(TurnState::Failed, "t");
        s.terminal_error = Some(desk_agent_protocol::AgentError {
            kind: desk_agent_protocol::AgentErrorKind::Internal,
            message: "model context compression failed: stale_context".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        });
        assert_eq!(s.turn_state, TurnState::Failed);

        // A second turn can be claimed from the failed state, history intact.
        s.begin_turn("t2", None, None, 7, s.scope_snapshot.clone(), "t")
            .expect("reclaim from failed");
        assert!(s.terminal_error.is_none());
        assert_eq!(s.turn_state, TurnState::Running);
        assert_eq!(s.conversation.len(), 2, "history preserved across reclaim");

        // While Running, a further claim is refused.
        assert_eq!(
            s.begin_turn("t3", None, None, 7, s.scope_snapshot.clone(), "t"),
            Err(TurnClaimError::Busy)
        );

        // AwaitingApproval is likewise not directly claimable.
        s.turn_state = TurnState::AwaitingApproval;
        assert_eq!(
            s.begin_turn("t4", None, None, 7, s.scope_snapshot.clone(), "t"),
            Err(TurnClaimError::Busy)
        );
    }

    #[test]
    fn permission_pause_evidence_is_cleared_at_each_turn_boundary() {
        let mut s = session();
        s.terminal_permission_request_id = Some("previous-request".into());
        s.begin_turn("next", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        assert!(s.terminal_permission_request_id.is_none());
        s.terminal_permission_request_id = Some("intermediate-request".into());
        s.finish_turn(TurnState::Idle, "t");
        assert!(s.terminal_permission_request_id.is_none());
    }

    /// A `User` claim starts a fresh chain (its turn id) and zeroes the budget; a
    /// following `ExecCompletion` claim keeps the chain id and spends one budget per
    /// claim; the next `User` claim resets both again.
    #[test]
    fn a_workbench_work_subagent_session_round_trips() {
        let request = crate::native_ids::stable(crate::native_ids::Kind::AgentMainRequest, &"r");
        let mut work = PersistedAgentSession::new(
            crate::native_ids::workbench_work_conversation("1", "workbench", &request),
            "1",
            "",
            1,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "2026-11-26T00:00:00Z",
        );
        work.surface = AgentSessionSurface::AiAgent;
        work.agent_role = crate::subagent::AgentRole::Coordinator {
            workbench_id: "workbench".into(),
            request_id: Some(request),
            issue_source: None,
        };
        let identity = crate::subagent::SubAgentIdentity::of_root("subagent", &work).unwrap();
        assert_eq!(identity.workbench_id.as_deref(), Some("workbench"));
        let child = PersistedAgentSession::new_subagent(
            "child",
            &work,
            identity,
            &[],
            "2026-11-26T00:00:00Z",
        )
        .unwrap();
        let decoded =
            PersistedAgentSession::decode_json(&child.encode_json_for_storage().unwrap()).unwrap();
        assert_eq!(decoded.agent_role, child.agent_role);
    }

    #[test]
    fn no_review_eligibility_is_fixed_per_conversation() {
        let mut conversation = session();
        conversation.surface = AgentSessionSurface::AiAgent;
        conversation.input_revision = 1;
        // Every source of an ordinary conversation keeps it, including goals,
        // scheduled continuations and later inputs.
        for origin in [
            TriggerOrigin::User,
            TriggerOrigin::PermissionDecision,
            TriggerOrigin::WorkContinuation,
            TriggerOrigin::GoalContinuation,
            TriggerOrigin::ScheduledTask,
            TriggerOrigin::ScheduledContinuation,
        ] {
            conversation.adopt_trigger(origin, "turn");
            assert!(conversation.has_direct_approval_origin(), "{origin:?}");
        }
        conversation.input_revision = 2;
        assert!(conversation.has_direct_approval_origin());
        // A turn that cannot start mutations never qualifies.
        conversation.adopt_trigger(
            TriggerOrigin::WorkCompletion {
                kind: WorkKind::AgentExec,
            },
            "interpretation",
        );
        assert!(!conversation.has_direct_approval_origin());
        // Another surface never qualifies.
        conversation.adopt_trigger(TriggerOrigin::User, "direct");
        conversation.surface = AgentSessionSurface::Unknown;
        assert!(!conversation.has_direct_approval_origin());
        conversation.surface = AgentSessionSurface::AiAgent;
        // A conversation created without the owner never qualifies.
        conversation.forbid_no_review();
        for origin in [TriggerOrigin::User, TriggerOrigin::ScheduledTask] {
            conversation.adopt_trigger(origin, "turn");
            assert!(!conversation.has_direct_approval_origin(), "{origin:?}");
        }
        // An issue work never qualifies.
        let mut issue = session();
        issue.surface = AgentSessionSurface::AiAgent;
        issue.adopt_trigger(TriggerOrigin::User, "direct");
        assert!(issue.has_direct_approval_origin());
        issue.agent_role = crate::subagent::AgentRole::Coordinator {
            workbench_id: "workbench".into(),
            request_id: Some("request".into()),
            issue_source: Some(Box::new(crate::issue_authority::IssueWorkSource::for_test(
                crate::issue_authority::IssueWorkKind::DeviceInvestigation,
            ))),
        };
        assert!(!issue.has_direct_approval_origin());
    }

    #[test]
    fn interactive_requests_follow_the_owner_at_hand() {
        let admitted = [
            TriggerOrigin::User,
            TriggerOrigin::PermissionDecision,
            TriggerOrigin::ProposalDecision,
        ];
        for origin in [
            TriggerOrigin::User,
            TriggerOrigin::IssueSubscription,
            TriggerOrigin::PermissionDecision,
            TriggerOrigin::ProposalDecision,
            TriggerOrigin::ScheduledContinuation,
            TriggerOrigin::ScheduledTask,
            TriggerOrigin::GoalContinuation,
            TriggerOrigin::SubAgentMailbox,
            TriggerOrigin::SubAgentCompletion,
            TriggerOrigin::WorkContinuation,
            TriggerOrigin::ExecCompletion,
            TriggerOrigin::WorkCompletion {
                kind: WorkKind::AgentExec,
            },
        ] {
            assert_eq!(
                origin.admits_interactive_requests(),
                admitted.contains(&origin),
                "{origin:?}"
            );
        }
    }

    #[test]
    fn adopt_trigger_tracks_chain_and_spends_budget() {
        let mut s = session();

        // A user turn opens chain "u1" with a clean budget.
        s.adopt_trigger(TriggerOrigin::User, "u1");
        assert_eq!(s.trigger_origin, TriggerOrigin::User);
        assert_eq!(s.chain_id, "u1");
        assert_eq!(s.automation_turns_used, 0);

        // Two automation turns on that chain each spend one budget; the chain id is
        // preserved (an automation claim continues the chain, never opens a new one).
        s.adopt_trigger(TriggerOrigin::ExecCompletion, "auto-a");
        assert_eq!(s.trigger_origin, TriggerOrigin::ExecCompletion);
        assert_eq!(s.chain_id, "u1", "an automation claim keeps the chain id");
        assert_eq!(s.automation_turns_used, 1);
        s.adopt_trigger(TriggerOrigin::ExecCompletion, "auto-b");
        assert_eq!(s.automation_turns_used, 2);

        // An owner permission decision can consume the newly issued grant but
        // neither opens a fresh chain nor spends automation budget.
        let before = s.automation_turns_used;
        s.adopt_trigger(TriggerOrigin::WorkContinuation, "continuation-a");
        assert_eq!(s.automation_turns_used, before + 1);
        s.automation_turns_used = before;
        s.adopt_trigger(TriggerOrigin::PermissionDecision, "permission-a");
        assert_eq!(s.trigger_origin, TriggerOrigin::PermissionDecision);
        assert!(s.trigger_origin.allows_new_mutation());
        assert_eq!(s.chain_id, "u1");
        assert_eq!(s.automation_turns_used, 2);

        // A scheduled continuation is the same input, never a fresh chain.
        let input_revision = s.input_revision;
        s.adopt_trigger(TriggerOrigin::ScheduledContinuation, "scheduled-a");
        assert_eq!(s.chain_id, "u1");
        assert_eq!(s.automation_turns_used, 2);
        assert_eq!(s.input_revision, input_revision);
        assert!(s.trigger_origin.allows_new_mutation());

        assert_eq!(s.review_request_turn_id, "u1");

        // A new user turn supersedes the chain and resets the budget.
        s.adopt_trigger(TriggerOrigin::User, "u2");
        assert_eq!(s.chain_id, "u2");
        assert_eq!(s.review_request_turn_id, "u2");
        assert_eq!(s.automation_turns_used, 0);
    }

    #[test]
    fn delegated_review_covers_scheduled_runs_but_not_an_automation_trigger() {
        assert!(TriggerOrigin::User.allows_delegated_review());
        assert!(TriggerOrigin::PermissionDecision.allows_delegated_review());
        assert!(TriggerOrigin::WorkContinuation.allows_delegated_review());
        assert!(TriggerOrigin::WorkContinuation.allows_new_mutation());
        assert!(TriggerOrigin::GoalContinuation.allows_delegated_review());
        // Scheduled runs review each action; they never inherit no-review.
        assert!(TriggerOrigin::ScheduledContinuation.allows_delegated_review());
        assert!(TriggerOrigin::ScheduledTask.allows_delegated_review());
        assert!(
            !TriggerOrigin::WorkCompletion {
                kind: WorkKind::AgentExec
            }
            .allows_delegated_review()
        );
    }

    /// `finish_turn` settles only the turn machine; the execution machine is left
    /// untouched (a late result reconciles it separately).
    #[test]
    fn finish_turn_leaves_execution_state() {
        let mut s = session();
        s.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(1, "x", "e"),
            placeholder_message_id: "p".into(),
            since: "t".into(),
        };
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.finish_turn(TurnState::Idle, "2026-06-20T00:02:00Z");
        assert_eq!(s.turn_state, TurnState::Idle);
        assert!(
            matches!(s.execution_state, ExecutionState::OutcomeUnknown { .. }),
            "execution state must survive finish_turn"
        );
    }

    /// The subject check ignores the connection id (reconnect can continue) but
    /// rejects a different actor / device.
    #[test]
    fn subject_check_ignores_connection_but_pins_identity() {
        let s = session();
        assert!(s.check_subject("actor-1", "device-1").is_ok());
        assert_eq!(
            s.check_subject("actor-9", "device-1"),
            Err(SubjectMismatch::Actor)
        );
        assert_eq!(
            s.check_subject("actor-1", "device-9"),
            Err(SubjectMismatch::Device)
        );
    }

    #[test]
    fn surface_check_rejects_unassigned_and_cross_surface_sessions() {
        let mut session = session();
        assert_eq!(session.surface, AgentSessionSurface::Unknown);
        assert_eq!(
            session.check_surface(AgentSessionSurface::AiAgent),
            Err(SubjectMismatch::Surface)
        );

        session.adopt_client_metadata(None, AgentSessionSurface::AiAgent);
        assert!(session.check_surface(AgentSessionSurface::AiAgent).is_ok());
        assert_eq!(
            session.check_surface(AgentSessionSurface::Unknown),
            Err(SubjectMismatch::Surface)
        );
    }

    /// A mid-turn revision change narrows only: capabilities shrink to the
    /// intersection, never expanding past the turn-start scope.
    #[test]
    fn narrow_for_revision_only_shrinks() {
        let mut s = session();
        s.begin_turn(
            "t1",
            None,
            None,
            7,
            scope(&[Capability::SystemReadInfo, Capability::SystemListProcesses]),
            "t",
        )
        .unwrap();
        // Latest policy tries to add NetworkPorts (ignored — only intersection).
        s.narrow_for_revision(
            9,
            &scope(&[
                Capability::SystemListProcesses,
                Capability::SystemListNetworkPorts,
            ]),
        );
        assert_eq!(
            s.scope_snapshot.granted,
            vec![Capability::SystemListProcesses]
        );
        assert_eq!(s.policy_revision, 9);
    }

    /// Steps and tokens accumulate against both turn-level and lifetime counters;
    /// the per-turn budget trips at `MAX_STEPS_PER_TURN`.
    #[test]
    fn step_counting_and_budget() {
        let mut s = session();
        for _ in 0..crate::MAX_STEPS_PER_TURN {
            assert!(!s.turn_step_budget_exhausted(crate::MAX_STEPS_PER_TURN));
            s.record_step(TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(2),
                ..Default::default()
            });
        }
        assert!(s.turn_step_budget_exhausted(crate::MAX_STEPS_PER_TURN));
        assert_eq!(s.current_turn_steps, crate::MAX_STEPS_PER_TURN);
        assert_eq!(
            s.current_turn_tokens.input_tokens,
            Some(10 * crate::MAX_STEPS_PER_TURN as i64)
        );
        assert_eq!(
            s.lifetime_tokens.output_tokens,
            Some(2 * crate::MAX_STEPS_PER_TURN as i64)
        );
    }

    /// An event is appended once and keyed by its `event_id`; a redelivery of the
    /// same event finds it present and is a no-op (the durable queue may deliver
    /// more than once). A different event_id appends a second message.
    #[test]
    fn append_event_if_absent_is_idempotent_by_event_id() {
        let mut s = session();
        let base = s.conversation.len();

        assert!(s.append_event_if_absent("ev-1", "task exec_a finished: exit 0", "t1"));
        assert_eq!(s.conversation.len(), base + 1);
        let msg = s.conversation.last().unwrap();
        assert_eq!(msg.message_id, "ev-1");
        assert_eq!(msg.role, crate::chat::ChatRole::SystemEvent);
        assert_eq!(msg.text, "task exec_a finished: exit 0");

        // Redelivery of the same event_id is a no-op, even with different text.
        assert!(!s.append_event_if_absent("ev-1", "task exec_a finished: exit 99", "t2"));
        assert_eq!(s.conversation.len(), base + 1, "no duplicate append");
        assert_eq!(
            s.conversation.last().unwrap().text,
            "task exec_a finished: exit 0",
            "the first-delivered text is kept"
        );

        // A distinct event_id appends a new message.
        assert!(s.append_event_if_absent("ev-2", "task exec_b finished: exit 0", "t3"));
        assert_eq!(s.conversation.len(), base + 2);
    }

    /// A completion for an outstanding background dispatch (Executing, tool call
    /// already closed with a running-task placeholder) appends the output as a
    /// fenced untrusted-output message (never a system event) and clears the
    /// execution machine; a redelivery is a no-op.
    #[test]
    fn apply_completion_appends_untrusted_output_for_a_closed_call() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        let mut s = session();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![ToolCallRef {
                id: "call-1".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        ));
        // The dispatch already closed the call with a running-task placeholder.
        s.conversation.push(ChatMessage::tool_result(
            "run-1",
            "call-1",
            "dispatched; still running",
        ));
        s.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(8, "task-9", "e9"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        let base = s.conversation.len();

        assert!(s.apply_completion("work:8:done", "e9", "call-1", "task-9", "exit_code=0", "t1"));
        assert_eq!(s.conversation.len(), base + 1);
        let ev = s.conversation.last().unwrap();
        assert_eq!(ev.message_id, "work:8:done");
        assert_eq!(
            ev.role,
            ChatRole::UntrustedOutput,
            "device output must be fenced as untrusted data, not a system message"
        );
        assert_eq!(ev.text, "exit_code=0");
        assert_eq!(
            ev.tool_call_id.as_deref(),
            Some("call-1"),
            "the snapshot can associate the late completion with its tool card"
        );
        assert_eq!(ev.background_task_id.as_deref(), Some("task-9"));
        assert_eq!(
            s.execution_state,
            ExecutionState::None,
            "the dispatch is settled"
        );

        // Redelivery of the same event is a no-op.
        assert!(!s.apply_completion("work:8:done", "e9", "call-1", "task-9", "exit_code=0", "t2"));
        assert_eq!(s.conversation.len(), base + 1);
    }

    /// A completion for a tool call still open (a foreground save was lost before it
    /// closed the call) closes it with the real result, keyed by the event id.
    #[test]
    fn apply_completion_closes_an_open_call() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        let mut s = session();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![ToolCallRef {
                id: "call-1".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        ));
        // No tool result for call-1 yet — the call is open.
        assert_eq!(s.unclosed_tool_call_ids(), vec!["call-1".to_string()]);

        assert!(s.apply_completion("work:8:done", "e9", "call-1", "task-9", "exit_code=0", "t1"));
        assert!(
            s.unclosed_tool_call_ids().is_empty(),
            "the call is now closed"
        );
        let msg = s.conversation.last().unwrap();
        assert_eq!(msg.message_id, "work:8:done");
        assert_eq!(msg.role, ChatRole::Tool);
        assert_eq!(msg.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(msg.background_task_id.as_deref(), Some("task-9"));
        assert_eq!(msg.text, "exit_code=0");
    }

    /// A completion for a recovered unknown outcome replaces the placeholder in place
    /// (no second result) and re-keys it to the event id, so a redelivery dedups.
    #[test]
    fn apply_completion_reconciles_unknown_outcome_and_rekeys() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "ph-1",
            "call-1",
            "execution outcome unknown; the command may have executed",
        ));
        s.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(8, "task-9", "e9"),
            placeholder_message_id: "ph-1".into(),
            since: "2026-06-20T00:00:00Z".into(),
        };
        let base = s.conversation.len();

        assert!(s.apply_completion("work:8:done", "e9", "call-1", "task-9", "exit_code=0", "t1"));
        assert_eq!(s.conversation.len(), base, "no second result appended");
        assert_eq!(s.execution_state, ExecutionState::None);
        let msg = s
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("call-1"))
            .unwrap();
        assert_eq!(msg.text, "exit_code=0");
        assert_eq!(msg.message_id, "work:8:done", "the placeholder is re-keyed");

        // Redelivery finds the re-keyed message present and is a no-op.
        assert!(!s.apply_completion("work:8:done", "e9", "call-1", "task-9", "again", "t2"));
        assert_eq!(s.conversation.len(), base);
    }

    /// A completion whose event id is already present (a foreground result the loop
    /// keyed on the delivery id) is a no-op — it never doubles the result.
    #[test]
    fn apply_completion_dedups_a_foreground_keyed_result() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "work:8:done",
            "call-1",
            "exit_code=0",
        ));
        let base = s.conversation.len();
        assert!(!s.apply_completion("work:8:done", "e9", "call-1", "task-9", "exit_code=0", "t1"));
        assert_eq!(s.conversation.len(), base);
    }

    /// The agent message that made `call_id`, under `label`.
    fn issuing_call(call_id: &str, label: DataEnvelope) -> crate::chat::ChatMessage {
        let mut message = crate::chat::ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![crate::chat::ToolCallRef {
                id: call_id.into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        message.data_envelope = Some(label);
        message
    }

    /// Recovering a dispatched item with no result transitions `Executing` to
    /// `OutcomeUnknown`, repurposing the running-task result as the reconcile anchor
    /// (its text is rewritten to the unknown-outcome placeholder) and letting a late
    /// real result still land in place.
    #[test]
    fn mark_execution_unknown_relabels_or_drops_the_anchor_label() {
        let owner = crate::model_message_labels::model_bound_user_message(
            "owner".into(),
            "run it".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap()
        .data_envelope
        .unwrap();
        for valid in [true, false] {
            let mut s = session();
            let mut running = crate::chat::ChatMessage::background_task_running(
                "run-1",
                "call-1",
                "exec_t9",
                desk_agent_protocol::exec::ExecRunMode::Foreground,
            );
            let mut label = owner.clone();
            if !valid {
                label.envelope_id.clear();
            }
            // The new label derives from the issuing call, never the replaced body.
            running.data_envelope = Some(owner.clone());
            s.conversation.push(issuing_call("call-1", label.clone()));
            s.conversation.push(running);
            s.execution_state = ExecutionState::Executing {
                action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
                run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
            };
            assert!(s.mark_execution_unknown("e9", "call-1", "2026-06-20T00:00:00Z"));
            let anchor = &s.conversation[1];
            assert_eq!(anchor.text, RECOVER_OUTCOME_UNKNOWN);
            match &anchor.data_envelope {
                Some(new) if valid => {
                    assert_ne!(new.envelope_id, label.envelope_id);
                    assert_eq!(new.provenance.source_envelope_ids, vec![label.envelope_id]);
                }
                None if !valid => {}
                other => panic!("unexpected label {other:?}"),
            }
        }
    }

    #[test]
    fn mark_execution_unknown_transitions_and_anchors_the_placeholder() {
        let mut s = session();
        // The dispatch closed the call with a running-task placeholder.
        s.conversation
            .push(crate::chat::ChatMessage::background_task_running(
                "run-1",
                "call-1",
                "exec_t9",
                desk_agent_protocol::exec::ExecRunMode::Foreground,
            ));
        s.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        let base = s.conversation.len();

        assert!(s.mark_execution_unknown("e9", "call-1", "2026-06-20T00:00:00Z"));
        assert_eq!(s.conversation.len(), base, "no message appended");
        match &s.execution_state {
            ExecutionState::OutcomeUnknown {
                action,
                placeholder_message_id,
                ..
            } => {
                assert_eq!(action.work_id, 8);
                assert_eq!(action.execution_id, "e9");
                assert_eq!(action.action_request_id, "exec_t9");
                assert_eq!(placeholder_message_id, "run-1");
            }
            other => panic!("expected OutcomeUnknown, got {other:?}"),
        }
        let anchor = s
            .conversation
            .iter()
            .find(|m| m.message_id == "run-1")
            .unwrap();
        assert_eq!(anchor.text, RECOVER_OUTCOME_UNKNOWN);
    }

    #[test]
    fn manually_dispose_unknown_requires_the_exact_action_identity() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "run-1",
            "call-1",
            RECOVER_OUTCOME_UNKNOWN,
        ));
        s.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            placeholder_message_id: "run-1".into(),
            since: "2026-06-20T00:00:00Z".into(),
        };

        assert!(!s.manually_dispose_unknown(7, "e9", "t1"));
        assert!(!s.manually_dispose_unknown(8, "e-other", "t1"));

        assert!(s.manually_dispose_unknown(8, "e9", "t2"));
        assert_eq!(s.execution_state, ExecutionState::None);

        assert_eq!(
            s.conversation
                .iter()
                .find(|message| message.message_id == "run-1")
                .unwrap()
                .text,
            MANUALLY_DISPOSED_OUTCOME_UNKNOWN
        );
        assert!(!s.manually_dispose_unknown(8, "e9", "t3"));
    }

    #[test]
    fn manual_disposition_relabels_content_without_widening_authority() {
        use crate::sink_authorizer::{DefaultSinkAuthorizer, SinkAuthorizer, SinkInput};
        use desk_agent_protocol::data_lineage::DestinationIdentity;
        let destination = DestinationIdentity::Model {
            connection_id: "original-model".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let mut s = session();
        let mut message =
            crate::chat::ChatMessage::tool_result("run-1", "call-1", RECOVER_OUTCOME_UNKNOWN);
        let parent = crate::model_message_labels::model_bound_user_message(
            "original".into(),
            RECOVER_OUTCOME_UNKNOWN.into(),
            destination.clone(),
        )
        .unwrap()
        .data_envelope
        .unwrap();
        message.data_envelope = Some(parent.clone());
        s.conversation.push(issuing_call("call-1", parent.clone()));
        s.conversation.push(message);
        s.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            placeholder_message_id: "run-1".into(),
            since: "t0".into(),
        };
        assert!(s.manually_dispose_unknown(8, "e9", "t1"));
        let message = &s.conversation[1];
        let envelope = message.data_envelope.as_ref().unwrap();
        assert_ne!(envelope.envelope_id, parent.envelope_id);
        assert_eq!(
            envelope.provenance.source_envelope_ids,
            vec![parent.envelope_id]
        );
        assert_eq!(envelope.allowed_destinations, parent.allowed_destinations);
        assert_eq!(envelope.retention, parent.retention);
        assert_eq!(envelope.sensitivity, parent.sensitivity);
        let inputs = [SinkInput {
            envelope,
            bytes: message.text.as_bytes(),
        }];
        assert!(
            DefaultSinkAuthorizer
                .authorize(&destination, &inputs, 0, 4096)
                .is_ok()
        );
        let other = DestinationIdentity::Model {
            connection_id: "other".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        assert!(
            DefaultSinkAuthorizer
                .authorize(&other, &inputs, 0, 4096)
                .is_err()
        );
    }

    #[test]
    fn late_result_after_manual_disposition_is_separate_untrusted_evidence() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "run-1",
            "call-1",
            RECOVER_OUTCOME_UNKNOWN,
        ));
        s.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            placeholder_message_id: "run-1".into(),
            since: "2026-06-20T00:00:00Z".into(),
        };
        assert!(s.manually_dispose_unknown(8, "e9", "t1"));

        assert!(s.apply_completion("work:8:done", "e9", "call-1", "task-9", "late", "t2"));
        let late = s.conversation.last().unwrap();
        assert_eq!(late.role, ChatRole::UntrustedOutput);
        assert_eq!(late.text, "late");
        assert_eq!(s.execution_state, ExecutionState::None);
    }

    /// The transition is scoped to the matching execution id: a mismatched id (a
    /// stale recovery for an execution the session already moved past) is a no-op.
    #[test]
    fn mark_execution_unknown_ignores_a_mismatched_execution() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "run-1",
            "call-1",
            "still running",
        ));
        s.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        assert!(!s.mark_execution_unknown("e-other", "call-1", "2026-06-20T00:00:00Z"));
        assert!(
            matches!(s.execution_state, ExecutionState::Executing { .. }),
            "state is untouched"
        );
    }

    /// A session not in `Executing` (already settled to `None`, e.g. the completion
    /// won the race) is a no-op — recovery must not resurrect a barred state.
    #[test]
    fn mark_execution_unknown_is_a_no_op_when_not_executing() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "run-1",
            "call-1",
            "exit_code=0",
        ));
        assert_eq!(s.execution_state, ExecutionState::None);
        assert!(!s.mark_execution_unknown("e9", "call-1", "2026-06-20T00:00:00Z"));
        assert_eq!(s.execution_state, ExecutionState::None);
    }

    /// Without the running-task result closing the call (nothing to reconcile a late
    /// result against) the transition is refused, leaving `Executing` intact.
    #[test]
    fn mark_execution_unknown_requires_the_closing_result() {
        let mut s = session();
        s.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(8, "exec_t9", "e9"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        assert!(!s.mark_execution_unknown("e9", "call-1", "2026-06-20T00:00:00Z"));
        assert!(matches!(
            s.execution_state,
            ExecutionState::Executing { .. }
        ));
    }

    /// Each claim rotates the fencing token, so a stale prior owner can be told
    /// apart from the current one.
    #[test]
    fn begin_turn_rotates_lease_token() {
        let mut s = session();
        assert_eq!(s.lease_token, 0);
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        assert_eq!(s.lease_token, 1, "first claim rotates to 1");
        s.finish_turn(TurnState::Idle, "t");
        s.begin_turn("t2", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        assert_eq!(s.lease_token, 2, "second claim rotates again");
    }

    /// The public accessor surfaces dangling tool calls (no matching tool result)
    /// so a recovering seam can correlate them with durable work; answered calls are
    /// excluded.
    #[test]
    fn unclosed_tool_call_ids_lists_only_dangling_calls() {
        use crate::chat::{ChatMessage, ToolCallRef};
        let mut s = session();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![
                ToolCallRef {
                    id: "answered".into(),
                    name: "read".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "dangling".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                },
            ],
        ));
        s.conversation
            .push(ChatMessage::tool_result("r1", "answered", "ok"));
        assert_eq!(s.unclosed_tool_call_ids(), vec!["dangling".to_string()]);
    }

    /// Recovery of an interrupted mutating turn with no recoverable identity closes
    /// the unclosed tool call, settles to Failed, and bars further mutation.
    #[test]
    fn recover_interrupted_unknown_closes_without_barring_mutation() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(
            ChatMessage::text("u1", ChatRole::User, "restart it")
                .with_image("data:image/jpeg;base64,AQID"),
        );
        // Agent requested a mutating call that never got a tool result (crash
        // during the approval/exec wait → AwaitingApproval).
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![ToolCallRef {
                id: "call-x".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        ));
        s.turn_state = TurnState::AwaitingApproval;

        s.recover_session(RecoveryVerdict::InterruptedUnknown, "2026-06-20T01:00:00Z");

        assert_eq!(s.turn_state, TurnState::Failed);
        assert!(
            matches!(s.execution_state, ExecutionState::Interrupted { .. }),
            "interruption remains recorded"
        );

        assert!(
            s.conversation
                .iter()
                .all(|message| message.image_data_urls.is_empty())
        );
        assert!(
            s.conversation[0]
                .text
                .contains(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER)
        );
        let closed = s
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("call-x"))
            .expect("the unclosed call was closed");
        assert_eq!(closed.role, ChatRole::Tool);
        assert!(closed.text.contains("interrupted"));
    }

    /// Ending a turn, however it ended, releases the call its claim released,
    /// so the conversation's input slot is free again.
    #[test]
    fn finishing_a_turn_drops_its_released_call() {
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.released_permission_call = Some(Box::new(AwaitingPermission {
            tool_call_id: "call-r".into(),
            request_id: "req-r".into(),
            ..Default::default()
        }));
        s.finish_turn(TurnState::Failed, "t2");
        assert!(s.released_permission_call.is_none());
    }

    /// Recovery closes dangling calls but keeps a call still waiting for its
    /// approval open, so the release later writes its only result.
    #[test]
    fn recovery_keeps_a_call_waiting_for_approval_open() {
        use crate::chat::{ChatMessage, ToolCallRef};
        let call = |id: &str| ToolCallRef {
            id: id.into(),
            name: "command_run".into(),
            arguments_json: "{}".into(),
        };
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![call("call-open"), call("call-waiting")],
        ));
        s.pause_for_permission(crate::session::AwaitingPermission {
            tool_call_id: "call-waiting".into(),
            request_id: "req-1".into(),
            ..Default::default()
        });
        s.recover_session(RecoveryVerdict::NotExecuted, "t2");
        let results = |id: &str| {
            s.conversation
                .iter()
                .filter(|m| m.tool_call_id.as_deref() == Some(id))
                .count()
        };
        assert_eq!(results("call-open"), 1);
        assert_eq!(results("call-waiting"), 0);
        assert!(s.awaiting_permission.is_some());
    }

    fn grouping_source() -> crate::replay::SourceContextKey {
        crate::replay::SourceContextKey::derive(
            crate::model_profile::WireProtocol::OpenAiChatCompletions,
            "label",
            "model:1",
            "test",
        )
    }

    fn call(id: &str, name: &str) -> crate::chat::ToolCallRef {
        crate::chat::ToolCallRef {
            id: id.into(),
            name: name.into(),
            arguments_json: "{}".into(),
        }
    }

    fn message_ids(s: &PersistedAgentSession) -> Vec<&str> {
        s.conversation
            .iter()
            .map(|message| message.message_id.as_str())
            .collect()
    }

    /// A host restart while a turn waits on a background command: the late
    /// completion and the recovery of the interrupted wait must leave every
    /// call group contiguous, whichever is written first.
    #[test]
    fn a_late_completion_never_splits_an_interrupted_call_from_its_result() {
        use crate::chat::ChatMessage;
        for completion_first in [true, false] {
            let mut s = session();
            s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
                .unwrap();
            s.conversation.push(ChatMessage::agent_tool_calls(
                "a1",
                String::new(),
                vec![call("call-exec", "command_run")],
            ));
            s.conversation
                .push(ChatMessage::tool_result("r1", "call-exec", "background j1"));
            s.conversation.push(ChatMessage::agent_tool_calls(
                "a2",
                String::new(),
                vec![call("call-wait", "background_wait_task")],
            ));
            let complete = |s: &mut PersistedAgentSession| {
                assert!(s.apply_completion(
                    "j1:done",
                    "gen-1",
                    "call-exec",
                    "j1",
                    "exit_code=0",
                    "t3"
                ));
            };
            if completion_first {
                complete(&mut s);
                s.recover_session(RecoveryVerdict::NotExecuted, "t4");
            } else {
                s.recover_session(RecoveryVerdict::NotExecuted, "t3");
                complete(&mut s);
            }
            assert_eq!(
                message_ids(&s),
                ["a1", "r1", "a2", "recover-call-wait", "j1:done"],
                "completion_first={completion_first}"
            );
            crate::model_context::group_messages(&s.conversation, &grouping_source()).unwrap();
        }
    }

    /// A late completion of one call in a group is not one of the group's
    /// results: the recovered result of its sibling still goes inside the group.
    #[test]
    fn recovery_writes_inside_a_group_followed_by_a_sibling_completion() {
        use crate::chat::ChatMessage;
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![
                call("call-exec", "command_run"),
                call("call-wait", "background_wait_task"),
            ],
        ));
        s.conversation
            .push(ChatMessage::tool_result("r1", "call-exec", "background j1"));
        assert!(s.apply_completion("j1:done", "gen-1", "call-exec", "j1", "exit_code=0", "t2"));
        s.recover_session(RecoveryVerdict::NotExecuted, "t3");
        assert_eq!(
            message_ids(&s),
            ["a1", "r1", "recover-call-wait", "j1:done"]
        );
        crate::model_context::group_messages(&s.conversation, &grouping_source()).unwrap();
    }

    /// A call paused for approval is closed inside its group even when a late
    /// completion was appended after it.
    #[test]
    fn closing_a_paused_call_writes_inside_its_group() {
        use crate::chat::ChatMessage;
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![
                call("call-exec", "command_run"),
                call("call-paused", "command_run"),
            ],
        ));
        s.conversation
            .push(ChatMessage::tool_result("r1", "call-exec", "background j1"));
        s.pause_for_permission(crate::session::AwaitingPermission {
            tool_call_id: "call-paused".into(),
            request_id: "rq-1".into(),
            ..Default::default()
        });
        assert!(s.apply_completion("j1:done", "gen-1", "call-exec", "j1", "exit_code=0", "t2"));
        s.close_awaiting_permission("not executed: approval expired before this call ran")
            .unwrap();
        let ids = message_ids(&s);
        assert_eq!(&ids[..2], ["a1", "r1"]);
        assert_eq!(ids.last(), Some(&"j1:done"));
        crate::model_context::group_messages(&s.conversation, &grouping_source()).unwrap();
    }

    /// Recovery with `NotExecuted` closes the call as not-run and clears the
    /// execution machine so a later turn may mutate again.
    #[test]
    fn recover_not_executed_clears_execution_state() {
        use crate::chat::{ChatMessage, ToolCallRef};
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![ToolCallRef {
                id: "call-y".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        ));
        s.recover_session(RecoveryVerdict::NotExecuted, "t2");
        assert_eq!(s.turn_state, TurnState::Failed);
        assert_eq!(s.execution_state, ExecutionState::None);
    }

    /// Recovery with `OutcomeUnknown` records the identity + a placeholder that a
    /// late real result reconciles in place.
    #[test]
    fn recover_outcome_unknown_records_reconcilable_placeholder() {
        use crate::chat::{ChatMessage, ToolCallRef};
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![
                ToolCallRef {
                    id: "read-before".into(),
                    name: "system_info".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "call-z".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                },
            ],
        ));
        s.recover_session(
            RecoveryVerdict::OutcomeUnknown {
                tool_call_id: "call-z".into(),
                action: ActionIdentity::agent_exec(9, "rq-9", "exec-9"),
            },
            "t2",
        );
        assert_eq!(s.turn_state, TurnState::Failed);

        assert!(s.conversation.iter().any(|message| {
            message.tool_call_id.as_deref() == Some("read-before")
                && message.text == RECOVER_NOT_EXECUTED
        }));
        assert!(matches!(
            s.execution_state,
            ExecutionState::OutcomeUnknown { .. }
        ));
    }

    /// The model reuses the id of a call an earlier recovery closed. The host
    /// gives the later call its own id, so its unknown-outcome placeholder is
    /// its own and the late real result replaces only that placeholder.
    #[test]
    fn a_reused_model_call_id_gets_its_own_recovery_placeholder() {
        use crate::chat::{ChatMessage, ModelTurn, ToolCall};
        let proposal = |s: &PersistedAgentSession, message_id: &str| {
            let mut turn = ModelTurn {
                tool_calls: vec![ToolCall {
                    id: "x".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                }],
                ..Default::default()
            };
            crate::tool_call_ids::make_unique(&mut turn, &s.issued_call_ids());
            ChatMessage::agent_tool_calls(
                message_id,
                String::new(),
                turn.tool_calls.iter().map(ToolCall::to_ref).collect(),
            )
        };
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        let first = proposal(&s, "a1");
        s.conversation.push(first);
        s.recover_session(RecoveryVerdict::NotExecuted, "t2");
        s.begin_turn("t2", None, None, 7, s.scope_snapshot.clone(), "t2")
            .unwrap();
        let second = proposal(&s, "a2");
        let call_id = second.tool_calls[0].id.clone();
        assert_eq!(call_id, "x-r1");
        s.conversation.push(second);
        s.recover_session(
            RecoveryVerdict::OutcomeUnknown {
                tool_call_id: call_id.clone(),
                action: ActionIdentity::agent_exec(9, "rq-9", "exec-9"),
            },
            "t3",
        );
        assert!(s.apply_completion("done", "exec-9", &call_id, "rq-9", "real result", "t4"));
        let results = s
            .conversation
            .iter()
            .filter(|m| m.tool_call_id.is_some())
            .map(|m| {
                (
                    m.message_id.as_str(),
                    m.tool_call_id.as_deref().unwrap(),
                    m.text.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            results,
            [
                ("recover-x", "x", RECOVER_NOT_EXECUTED),
                ("done", "x-r1", "real result")
            ]
        );
        assert_eq!(s.execution_state, ExecutionState::None);
    }

    /// A recovered `run_in_background` call keeps its task id as a running
    /// service: it does not hold up goal completion and is not unknown.
    #[test]
    fn recover_background_running_keeps_the_service_task() {
        use crate::chat::{ChatMessage, ToolCallRef};
        let mut s = session();
        s.begin_turn("t1", None, None, 7, s.scope_snapshot.clone(), "t")
            .unwrap();
        s.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            String::new(),
            vec![
                ToolCallRef {
                    id: "call-bg".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "read-after".into(),
                    name: "system_info".into(),
                    arguments_json: "{}".into(),
                },
            ],
        ));
        let action = ActionIdentity::agent_exec(9, "rq-9", "exec-9");
        s.recover_session(
            RecoveryVerdict::BackgroundRunning {
                run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
                tool_call_id: "call-bg".into(),
                action: action.clone(),
            },
            "t2",
        );
        assert_eq!(s.turn_state, TurnState::Failed);
        assert!(s.unclosed_tool_call_ids().is_empty());
        let receipt = s
            .conversation
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("call-bg"))
            .unwrap();
        assert_eq!(receipt.background_task_id.as_deref(), Some("rq-9"));
        assert!(
            receipt.text.contains("command_read_output"),
            "{}",
            receipt.text
        );
        assert!(s.conversation.iter().any(|message| {
            message.tool_call_id.as_deref() == Some("read-after")
                && message.text == RECOVER_NOT_EXECUTED
        }));
        assert_eq!(s.execution_state.background_tasks(), vec![&action]);
        assert!(s.execution_state.awaited_tasks().is_empty());
        assert!(!s.execution_state.has_unresolved_outcome());
    }

    /// The session round-trips through serde (manager persistence).
    #[test]
    fn session_round_trips() {
        let mut s = session();
        s.conversation.push(crate::chat::ChatMessage::text(
            "m0",
            crate::chat::ChatRole::User,
            "hi",
        ));
        s.trigger_origin = TriggerOrigin::ExecCompletion;
        s.add_pending_auto_trigger(pending("ev-a", "2026-07-20T00:00:01Z"));
        let json = serde_json::to_string(&s).unwrap();
        let back = PersistedAgentSession::decode_json(&json).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.trigger_origin, TriggerOrigin::ExecCompletion);
        assert_eq!(back.pending_auto_triggers.len(), 1);

        // A state written before the field existed decodes to an empty set.
        let mut old = serde_json::to_value(session()).unwrap();
        old.as_object_mut().unwrap().remove("pending_auto_triggers");
        let back: PersistedAgentSession = serde_json::from_value(old).unwrap();
        assert!(back.pending_auto_triggers.is_empty());
    }

    #[test]
    fn execution_state_uses_canonical_action_identity_without_exec_dual_write() {
        let old = serde_json::json!({
            "kind": "executing",
            "work_id": 7,
            "execution_id": "generation-1",
            "exec_request_id": "exec_7"
        });
        assert!(serde_json::from_value::<ExecutionState>(old).is_err());

        let state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(7, "exec_7", "generation-1"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        let encoded = serde_json::to_value(&state).unwrap();
        assert_eq!(encoded["action_request_id"], "exec_7");
        assert!(encoded.get("exec_request_id").is_none());
        assert_eq!(encoded["work_kind"], "agent_exec");
        let decoded: ExecutionState = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, state);
    }

    #[test]
    fn computer_action_identity_never_serializes_an_exec_correlation() {
        let state = ExecutionState::Executing {
            action: ActionIdentity::new(
                8,
                "action_windows_1",
                "generation-2",
                WorkKind::ComputerAction,
            ),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        let encoded = serde_json::to_value(state).unwrap();
        assert_eq!(encoded["action_request_id"], "action_windows_1");
        assert_eq!(encoded["work_kind"], "computer_action");
        assert!(encoded.get("exec_request_id").is_none());
    }

    #[test]
    fn internal_state_ignores_fields_from_another_build() {
        let session = crate::ai_agent::test_support::personal_session("conv", "actor", "device");
        let mut stored = serde_json::to_value(&session).unwrap();
        stored["agent_data"]["field_from_another_build"] = serde_json::json!(true);
        let decoded = PersistedAgentSession::decode_json(&stored.to_string()).unwrap();
        assert_eq!(decoded.agent_data, session.agent_data);
        assert_eq!(decoded.conversation_id, session.conversation_id);
        // Execution-critical versioning stays strict.
        stored["conversation_schema_version"] = serde_json::json!(1);
        assert!(matches!(
            PersistedAgentSession::decode_json(&stored.to_string()),
            Err(SessionDecodeError::UnsupportedVersion(1))
        ));
    }

    #[test]
    fn decoder_rejects_missing_or_mismatched_schema_versions_and_missing_model_context_state() {
        let mut non_ai = session();
        non_ai.surface = AgentSessionSurface::Unknown;
        let base = serde_json::to_value(&non_ai).unwrap();

        // Missing outer version is rejected even on non-AiAgent surfaces.
        let mut missing_ver = base.clone();
        missing_ver
            .as_object_mut()
            .unwrap()
            .remove("conversation_schema_version");
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&missing_ver.to_string()),
            Err(SessionDecodeError::UnsupportedVersion(0))
        ));

        // Old outer + current inner is rejected on non-AiAgent surface.
        let mut old_outer = base.clone();
        old_outer["conversation_schema_version"] =
            serde_json::json!(CONVERSATION_SCHEMA_VERSION - 1);
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&old_outer.to_string()),
            Err(SessionDecodeError::UnsupportedVersion(v))
                if v == u64::from(CONVERSATION_SCHEMA_VERSION - 1)
        ));

        // Future outer version is rejected.
        let mut future_outer = base.clone();
        future_outer["conversation_schema_version"] = serde_json::json!(99);
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&future_outer.to_string()),
            Err(SessionDecodeError::UnsupportedVersion(99))
        ));

        // Current outer + old inner model_context_state version is rejected.
        let mut old_inner = base.clone();
        old_inner["model_context_state"]["schema_version"] = serde_json::json!(2);
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&old_inner.to_string()),
            Err(SessionDecodeError::InvalidModelContext(_))
        ));

        // Current outer missing model_context_state is rejected (no serde(default)).
        let mut missing_mcs = base;
        missing_mcs
            .as_object_mut()
            .unwrap()
            .remove("model_context_state");
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&missing_mcs.to_string()),
            Err(SessionDecodeError::Json(_))
        ));

        // Invalid persisted context summary role is rejected.
        let mut invalid = session();
        invalid
            .conversation
            .push(crate::chat::ChatMessage::context_summary(
                "cp",
                "must remain synthetic",
            ));
        assert!(matches!(
            PersistedAgentSession::decode_boxed_json(&serde_json::to_string(&invalid).unwrap()),
            Err(SessionDecodeError::PersistedContextSummary(id)) if id == "cp"
        ));
    }

    #[test]
    fn current_ai_agent_missing_fields_are_invalid_data_not_an_old_format() {
        for field in [
            "capability_disclosure",
            "focus_epoch",
            "visual_evidence",
            "pending_visual_verification",
        ] {
            let mut value = serde_json::to_value(session()).unwrap();
            value["surface"] = serde_json::json!("ai_agent");
            value.as_object_mut().unwrap().remove(field);
            assert!(
                matches!(
                    PersistedAgentSession::decode_json(&value.to_string()),
                    Err(SessionDecodeError::InvalidExecutionState(_))
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn old_ai_agent_schema_is_rejected_instead_of_inferred() {
        let mut value = serde_json::to_value(session()).unwrap();
        value["surface"] = serde_json::json!("ai_agent");
        value["conversation_schema_version"] = serde_json::json!(1);
        value
            .as_object_mut()
            .unwrap()
            .remove("capability_disclosure");
        assert!(matches!(
            PersistedAgentSession::decode_json(&value.to_string()),
            Err(SessionDecodeError::UnsupportedVersion(1))
        ));
    }

    #[test]
    fn storage_limit_tombstones_opaque_replay_without_deleting_transcript() {
        use crate::chat::ToolCallRef;
        use crate::model_profile::WireProtocol;
        use crate::replay::{ProviderReplayEnvelope, ReplayCodec, SourceContextKey};

        let mut value = session();
        let source = SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "connection-1",
            "model-1",
            "model",
        );
        value
            .conversation
            .push(crate::chat::ChatMessage::agent_tool_calls_with_replay(
                "a1",
                "visible",
                vec![ToolCallRef {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments_json: "{}".into(),
                }],
                ReplayDisposition::Present {
                    envelope: ProviderReplayEnvelope::new(
                        ReplayCodec::OpenAiReasoningContent,
                        source.clone(),
                        serde_json::Value::String("x".repeat(MAX_REPLAY_ENVELOPE_BYTES)),
                    ),
                },
            ));

        let encoded = value.encode_json_for_storage().unwrap();
        assert!(encoded.contains("visible"));
        let stored = PersistedAgentSession::decode_json(&encoded).unwrap();
        assert!(matches!(
            stored.conversation[0].replay_disposition,
            Some(ReplayDisposition::Unavailable {
                source_context_key: Some(ref key),
                reason: ReplayUnavailableReason::EvictedByStorageLimit,
            }) if key == &source
        ));
        assert!(matches!(
            value.conversation[0].replay_disposition,
            Some(ReplayDisposition::Present { .. })
        ));
    }

    #[test]
    fn responses_projection_rejects_lost_records_before_dispatch() {
        use crate::replay::{ProviderReplayEnvelope, ReplayCodec, SourceContextKey};
        let replay = |size: usize| {
            let mut envelope = ProviderReplayEnvelope::new(
                ReplayCodec::OpenAiResponsesItems,
                SourceContextKey::derive(
                    crate::model_profile::WireProtocol::OpenAiResponses,
                    "source",
                    "model",
                    "model",
                ),
                serde_json::json!({"contract":"openai_responses","native":false,"items":[{"type":"reasoning","encrypted_content":""}]}),
            );
            let padding = size - envelope.encoded_cost();
            envelope.payload["items"][0]["encrypted_content"] = "x".repeat(padding).into();
            assert_eq!(envelope.encoded_cost(), size);
            ReplayDisposition::Present { envelope }
        };
        let mut value = session();
        let full = replay(MAX_REPLAY_ENVELOPE_BYTES);
        let sent = HashSet::from(["m0".to_owned()]);
        assert!(value.protocol_replay_fits(Some(&full), &sent, false));
        assert!(!value.protocol_replay_fits(
            Some(&replay(MAX_REPLAY_ENVELOPE_BYTES + 1)),
            &sent,
            false
        ));
        let mut claude = ProviderReplayEnvelope::new(
            ReplayCodec::AnthropicContentBlocks,
            SourceContextKey::derive(
                crate::model_profile::WireProtocol::AnthropicMessages,
                "source",
                "model",
                "model",
            ),
            serde_json::json!([{"type":"thinking","thinking":""}]),
        );
        let padding = MAX_REPLAY_ENVELOPE_BYTES - claude.encoded_cost();
        claude.payload[0]["thinking"] = "x".repeat(padding).into();
        assert!(value.protocol_replay_fits(
            Some(&ReplayDisposition::Present {
                envelope: claude.clone()
            }),
            &sent,
            true
        ));
        claude.payload[0]["thinking"] = "x".repeat(padding + 1).into();
        assert!(!value.protocol_replay_fits(
            Some(&ReplayDisposition::Present { envelope: claude }),
            &sent,
            true
        ));
        for index in 0..8 {
            let mut message =
                ChatMessage::text(format!("m{index}"), ChatRole::Assistant, "visible");
            message.replay_disposition = Some(if index == 0 {
                replay(MAX_REPLAY_ENVELOPE_BYTES / 2)
            } else {
                full.clone()
            });
            value.conversation.push(message);
        }
        let half = MAX_REPLAY_ENVELOPE_BYTES / 2;
        assert!(value.protocol_replay_fits(Some(&replay(half)), &sent, false));
        let over = replay(half + 1);
        assert!(!value.protocol_replay_fits(Some(&over), &sent, false));
        assert!(value.protocol_replay_fits(Some(&over), &HashSet::new(), false));
        let mut next = ChatMessage::text("last", ChatRole::Assistant, "done");
        next.replay_disposition = Some(over);
        value.conversation.push(next);
        let stored =
            PersistedAgentSession::decode_json(&value.encode_json_for_storage().unwrap()).unwrap();
        assert!(matches!(
            stored.conversation[0].replay_disposition,
            Some(ReplayDisposition::Unavailable { .. })
        ));
        assert!(matches!(
            stored.conversation[1].replay_disposition,
            Some(ReplayDisposition::Present { .. })
        ));
    }

    #[test]
    fn storage_projection_strips_images_without_mutating_live_session() {
        let mut value = session();
        value.conversation.push(
            crate::chat::ChatMessage::text("screen", crate::chat::ChatRole::Tool, "captured")
                .with_image("data:image/jpeg;base64,AQID"),
        );

        let encoded = value.encode_json_for_storage().unwrap();
        assert!(!encoded.contains("data:image/jpeg;base64,AQID"));
        assert!(!value.conversation[0].image_data_urls.is_empty());
        let stored = PersistedAgentSession::decode_json(&encoded).unwrap();
        assert!(stored.conversation[0].image_data_urls.is_empty());
        assert!(
            stored.conversation[0]
                .text
                .contains(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER)
        );
    }

    fn pending(event_id: &str, since: &str) -> PendingAutoTrigger {
        PendingAutoTrigger {
            work_id: 7,
            kind: WorkKind::AgentExec,
            execution_id: "e".into(),
            tool_call_id: "call-1".into(),
            event_id: event_id.into(),
            chain_id: "chain-1".into(),
            since: since.into(),
            binding: None,
        }
    }

    /// Pending auto-triggers are added deduped by `event_id`; `earliest_pending_at`
    /// tracks the chronological (lexical, RFC3339 UTC) minimum `since`.
    #[test]
    fn pending_add_dedups_and_tracks_earliest() {
        let mut s = session();
        assert_eq!(s.earliest_pending_at(), None);

        assert!(s.add_pending_auto_trigger(pending("ev-b", "2026-07-20T00:00:05Z")));
        assert!(s.add_pending_auto_trigger(pending("ev-a", "2026-07-20T00:00:01Z")));
        // A second entry for the same event_id is rejected (idempotent delivery).
        assert!(!s.add_pending_auto_trigger(pending("ev-a", "2026-07-20T00:00:09Z")));

        assert_eq!(s.pending_auto_triggers.len(), 2);
        assert_eq!(s.earliest_pending_at(), Some("2026-07-20T00:00:01Z"));
    }

    #[test]
    fn pending_auto_trigger_projection_has_a_hard_limit() {
        let mut s = session();
        for index in 0..MAX_PENDING_AUTO_TRIGGERS {
            assert!(s.add_pending_auto_trigger(pending(
                &format!("event-{index}"),
                &format!("2026-07-20T00:00:{:02}Z", index % 60),
            )));
        }
        assert!(!s.add_pending_auto_trigger(pending("event-overflow", "2026-07-20T00:01:00Z",)));
        assert_eq!(s.pending_auto_triggers.len(), MAX_PENDING_AUTO_TRIGGERS);
    }

    /// `clear_reacted_auto_triggers` drops exactly the entries whose `event_id` is
    /// in the request the model reacted to, and reports the count; `finish_turn`
    /// never touches the set (a circuit-broken turn keeps its pending work).
    #[test]
    fn pending_clear_reacted_by_membership_and_finish_turn_preserves() {
        let mut s = session();
        s.add_pending_auto_trigger(pending("ev-a", "t1"));
        s.add_pending_auto_trigger(pending("ev-b", "t2"));
        s.add_pending_auto_trigger(pending("ev-c", "t3"));

        // finish_turn must not drop anything.
        s.finish_turn(TurnState::Idle, "t9");
        assert_eq!(s.pending_auto_triggers.len(), 3);

        // Only ev-a and ev-c were in the request the model reacted to.
        let seen: HashSet<String> = ["ev-a".to_string(), "ev-c".to_string(), "m0".to_string()]
            .into_iter()
            .collect();
        assert_eq!(s.clear_reacted_auto_triggers(&seen), 2);
        assert_eq!(s.pending_auto_triggers.len(), 1);
        assert_eq!(s.pending_auto_triggers[0].event_id, "ev-b");

        // A direct removal by event_id.
        assert!(s.remove_pending_auto_trigger("ev-b"));
        assert!(!s.remove_pending_auto_trigger("ev-b"));
        assert!(s.pending_auto_triggers.is_empty());
        assert_eq!(s.earliest_pending_at(), None);
    }

    /// A fresh session defaults to a `User` origin, and a persisted state written
    /// before the field existed decodes to `User` (serde default), so old sessions
    /// keep the safe, unrestricted origin.
    #[test]
    fn trigger_origin_defaults_to_user() {
        assert_eq!(session().trigger_origin, TriggerOrigin::User);

        let mut json = serde_json::to_value(session()).unwrap();
        json.as_object_mut().unwrap().remove("trigger_origin");
        let back: PersistedAgentSession = serde_json::from_value(json).unwrap();
        assert_eq!(back.trigger_origin, TriggerOrigin::User);
    }
    #[test]
    fn concurrent_completions_are_independent_and_generation_fenced() {
        let mut s = session();
        let a = ActionIdentity::agent_exec(1, "task-a", "gen-a");
        let b = ActionIdentity::agent_exec(2, "task-b", "gen-b");
        s.execution_state.insert(ExecutionState::Executing {
            action: a.clone(),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        });
        s.execution_state.insert(ExecutionState::Executing {
            action: b.clone(),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        });

        let mut s =
            PersistedAgentSession::decode_json(&s.encode_json_for_storage().unwrap()).unwrap();
        assert_eq!(s.execution_state.tasks().len(), 2);
        assert!(!s.apply_completion("wrong", "gen-a", "call-b", "task-b", "wrong", "t"));
        assert!(!s.apply_completion("stale", "old-b", "call-b", "task-b", "wrong", "t"));
        assert_eq!(s.execution_state.tasks().len(), 2);
        assert!(s.apply_completion("done-b", "gen-b", "call-b", "task-b", "cancelled", "t"));
        assert!(s.execution_state.contains(&a));
        assert!(!s.execution_state.contains(&b));
        assert!(!s.apply_completion("done-b", "gen-b", "call-b", "task-b", "again", "t"));
        assert!(s.execution_state.contains(&a));
        assert!(s.apply_completion("done-a", "gen-a", "call-a", "task-a", "success", "t"));
        assert_eq!(s.execution_state, ExecutionState::None);
    }

    #[test]
    fn concurrent_unknown_retains_anchor_and_other_running_tasks() {
        let mut s = session();
        let a = ActionIdentity::agent_exec(1, "task-a", "gen-a");
        let b = ActionIdentity::agent_exec(2, "task-b", "gen-b");
        s.conversation.push(crate::chat::ChatMessage::tool_result(
            "unknown-a",
            "call-a",
            "unknown",
        ));
        s.execution_state.insert(ExecutionState::OutcomeUnknown {
            action: a.clone(),
            placeholder_message_id: "unknown-a".into(),
            since: "t".into(),
        });
        s.execution_state.insert(ExecutionState::Executing {
            action: b.clone(),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        });

        assert!(s.apply_completion("done-b", "gen-b", "call-b", "task-b", "success", "t"));

        assert!(s.execution_state.contains(&a));
        assert!(s.apply_completion("done-a", "gen-a", "call-a", "task-a", "success", "t"));

        assert!(
            s.conversation
                .iter()
                .any(|m| m.message_id == "done-a" && m.text == "success")
        );
    }

    #[test]
    fn concurrent_duplicate_identity_rejected_when_loading() {
        let mut s = session();
        let action = ActionIdentity::agent_exec(1, "task", "gen");
        s.execution_state = ExecutionState::Concurrent {
            tasks: vec![
                BackgroundExecution {
                    action: action.clone(),
                    unknown: None,
                    run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
                },
                BackgroundExecution {
                    action,
                    unknown: None,
                    run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
                },
            ],
            interrupted_since: None,
        };
        assert!(matches!(
            PersistedAgentSession::decode_json(&s.encode_json_for_storage().unwrap()),
            Err(SessionDecodeError::InvalidExecutionState(_))
        ));
    }
    #[test]
    fn context_protects_only_the_unconsumed_batch_within_a_long_business_turn() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        let mut session =
            PersistedAgentSession::new("run", "owner", "device", 1, scope(&[]), "now");
        session.current_turn_id = Some("long-turn".into());
        session
            .conversation
            .push(ChatMessage::text("requirement", ChatRole::User, "task"));
        for index in 0..2 {
            let call = format!("call-{index}");
            let mut agent = ChatMessage::agent_tool_calls(
                format!("agent-{index}"),
                "",
                vec![ToolCallRef {
                    id: call.clone(),
                    name: "read".into(),
                    arguments_json: "{}".into(),
                }],
            );
            agent.turn_id = session.current_turn_id.clone();
            session.conversation.push(agent);
            session.conversation.push(ChatMessage::tool_result(
                format!("result-{index}"),
                &call,
                "evidence",
            ));
        }
        let protection = session.context_protection_set();
        assert!(!protection.protected_tool_call_ids.contains("call-0"));
        assert!(protection.protected_tool_call_ids.contains("call-1"));
        let replay = crate::thinking_context::protected_replay_ids(&session);
        assert!(!replay.contains("agent-0"));
        assert!(replay.contains("agent-1"));
    }

    /// A step `[held, b, c]` issued by `assistant`, paused at `held`.
    fn paused_step(marker: AwaitingPermission) -> PersistedAgentSession {
        let mut state = session();
        state.input_revision = 1;
        let call = |id: &str| crate::chat::ToolCallRef {
            id: id.into(),
            name: "desktop_inspect_session".into(),
            arguments_json: "{}".into(),
        };
        state.conversation.push(ChatMessage::agent_tool_calls(
            "assistant",
            String::new(),
            vec![call("held"), call("b"), call("c")],
        ));
        state.pause_for_permission(marker);
        state
    }

    fn step_marker(request_id: &str) -> AwaitingPermission {
        AwaitingPermission {
            tool_call_id: "held".into(),
            request_id: request_id.into(),
            issuing_message_id: "assistant".into(),
            pending_call_ids: vec!["b".into(), "c".into()],
            ..Default::default()
        }
    }

    fn grouped(id: usize, state: PermissionRequestState, order: u16) -> PermissionRequest {
        PermissionRequest {
            group: Some(crate::dynamic_run::PermissionRequestGroup {
                group_id: "group".into(),
                order,
                size: 2,
            }),
            ..permission_request(id, state)
        }
    }

    fn result_texts(state: &PersistedAgentSession) -> Vec<(String, String)> {
        state
            .conversation
            .iter()
            .filter_map(|message| {
                message
                    .tool_call_id
                    .clone()
                    .map(|id| (id, message.text.clone()))
            })
            .collect()
    }

    #[test]
    fn a_paused_step_keeps_its_later_calls_pending_until_release() {
        let mut state = paused_step(step_marker("request"));
        // Nothing of the paused step is in flight.
        assert!(state.unclosed_tool_call_ids().is_empty());
        assert!(state.release_awaiting_permission("request").unwrap().0);
        let released = state.released_permission_call.as_ref().unwrap();
        assert_eq!(released.pending_call_ids, ["b", "c"]);
        assert_eq!(released.issuing_message_id, "assistant");
        // Released, the whole step is ordinary open calls.
        assert_eq!(state.unclosed_tool_call_ids(), ["held", "b", "c"]);
    }

    #[test]
    fn closing_a_paused_step_answers_every_call_in_order_and_contiguously() {
        let mut state = paused_step(step_marker("request"));
        state
            .close_awaiting_permission("not executed: held")
            .unwrap();
        assert_eq!(
            result_texts(&state),
            [
                ("held".to_string(), "not executed: held".to_string()),
                ("b".to_string(), AWAITING_STEP_CALL_CLOSED.to_string()),
                ("c".to_string(), AWAITING_STEP_CALL_CLOSED.to_string()),
            ]
        );
        assert_eq!(state.conversation.len(), 4);
        assert!(state.unclosed_tool_call_ids().is_empty());
    }

    #[test]
    fn the_group_gate_waits_for_every_request() {
        let mut marker = step_marker("permission-1");
        marker.group_id = Some("group".into());
        marker.pre_requested = vec![PreRequested {
            call_id: "b".into(),
            request_id: "permission-2".into(),
        }];
        let mut state = paused_step(marker);
        state
            .add_permission_request(grouped(1, PermissionRequestState::Approved, 0))
            .unwrap();
        state
            .add_permission_request(grouped(2, PermissionRequestState::Pending, 1))
            .unwrap();
        let before = state.clone();
        for request_id in ["permission-1", "permission-2"] {
            assert_eq!(
                state.claim_permission_resume(
                    request_id,
                    "turn",
                    None,
                    None,
                    7,
                    state.scope_snapshot.clone(),
                    "2026-06-20T00:00:01Z",
                ),
                Err(ResumeClaimError::GroupPending)
            );
            assert_eq!(state, before, "an unsettled group changes nothing");
        }
        assert!(!state.permission_group_settled("group"));
        state.permission_requests[1].state = PermissionRequestState::Denied;
        assert!(state.permission_group_settled("group"));
    }

    #[test]
    fn group_release_accepts_any_member_request() {
        let mut marker = step_marker("permission-1");
        marker.group_id = Some("group".into());
        let mut state = paused_step(marker);
        state
            .add_permission_request(grouped(1, PermissionRequestState::Approved, 0))
            .unwrap();
        state
            .add_permission_request(grouped(2, PermissionRequestState::Denied, 1))
            .unwrap();
        // A request outside the group does not release the step.
        state
            .add_permission_request(permission_request(3, PermissionRequestState::Approved))
            .unwrap();
        assert!(!state.release_awaiting_permission("permission-3").unwrap().0);
        state
            .claim_permission_resume(
                "permission-2",
                "turn",
                None,
                None,
                7,
                state.scope_snapshot.clone(),
                "2026-06-20T00:00:01Z",
            )
            .unwrap();
        // The released marker keeps the held call's own request.
        assert_eq!(
            state.released_permission_call.as_ref().unwrap().request_id,
            "permission-1"
        );
        assert!(!state.released_in_claim);
    }

    #[test]
    fn a_referenced_decided_request_is_not_evicted() {
        let mut marker = step_marker("permission-0");
        marker.pre_requested = vec![PreRequested {
            call_id: "b".into(),
            request_id: "permission-1".into(),
        }];
        let mut state = paused_step(marker);
        for id in 0..crate::dynamic_run::MAX_PERMISSION_REQUESTS {
            state
                .add_permission_request(permission_request(id, PermissionRequestState::Denied))
                .unwrap();
        }
        assert_eq!(state.non_evictable_permission_requests(), 2);
        state
            .add_permission_request(permission_request(99, PermissionRequestState::Pending))
            .unwrap();
        let ids = state
            .permission_requests
            .iter()
            .map(|request| request.request_id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"permission-0") && ids.contains(&"permission-1"));
        assert!(
            !ids.contains(&"permission-2"),
            "the oldest unreferenced goes"
        );
    }

    #[test]
    fn close_released_unstarted_skips_dispatching_and_keeps_the_marker() {
        let mut state = paused_step(step_marker("request"));
        assert!(state.release_awaiting_permission("request").unwrap().0);
        state.released_permission_call.as_mut().unwrap().dispatching = Some("b".into());
        let closed = state
            .close_released_unstarted("released", RELEASED_TURN_ENDED)
            .unwrap();
        assert_eq!(closed, ["held", "c"]);
        assert_eq!(
            result_texts(&state),
            [
                ("held".to_string(), "released".to_string()),
                ("c".to_string(), RELEASED_TURN_ENDED.to_string()),
            ]
        );
        // The dispatched call stays open for its origin's recovery, and the
        // marker still names the step.
        assert_eq!(state.unclosed_tool_call_ids(), ["b"]);
        let (issuing, ids) = state.released_step_calls().unwrap();
        assert_eq!(issuing, "assistant");
        assert_eq!(ids, ["held", "b", "c"]);
        // Nothing is answered twice.
        assert!(
            state
                .close_released_unstarted("released", RELEASED_TURN_ENDED)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn released_step_source_pins_the_issuing_message() {
        let mut state = session();
        let call = |id: &str| crate::chat::ToolCallRef {
            id: id.into(),
            name: "desktop_inspect_session".into(),
            arguments_json: "{}".into(),
        };
        // An older message is never the step's source.
        state.conversation.push(ChatMessage::agent_tool_calls(
            "older",
            String::new(),
            vec![call("a")],
        ));
        state
            .conversation
            .push(ChatMessage::tool_result("older-result", "a", "done"));
        state.conversation.push(ChatMessage::agent_tool_calls(
            "assistant",
            String::new(),
            vec![call("held"), call("b"), call("c")],
        ));
        state.pause_for_permission(step_marker("request"));
        assert!(state.release_awaiting_permission("request").unwrap().0);
        let older = state.conversation[0].clone();
        let issuing = state.conversation[2].clone();
        assert!(state.released_step_source(&issuing, "held"));
        // A pending call is a source only while it is being dispatched.
        assert!(!state.released_step_source(&issuing, "b"));
        state.released_permission_call.as_mut().unwrap().dispatching = Some("b".into());
        assert!(state.released_step_source(&issuing, "b"));
        assert!(!state.released_step_source(&older, "b"));
        assert!(!state.released_step_source(&issuing, "c"));
    }

    #[test]
    fn the_step_marker_round_trips_with_its_fields_absent_or_present() {
        let lone: AwaitingPermission =
            serde_json::from_str(r#"{"tool_call_id":"held","request_id":"request"}"#).unwrap();
        assert_eq!(
            lone,
            AwaitingPermission {
                tool_call_id: "held".into(),
                request_id: "request".into(),
                ..Default::default()
            }
        );
        assert_eq!(
            serde_json::to_string(&lone).unwrap(),
            r#"{"tool_call_id":"held","request_id":"request"}"#
        );
        let full = AwaitingPermission {
            dispatching: Some("b".into()),
            group_id: Some("group".into()),
            pre_requested: vec![PreRequested {
                call_id: "c".into(),
                request_id: "other".into(),
            }],
            ..step_marker("request")
        };
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(
            serde_json::from_str::<AwaitingPermission>(&json).unwrap(),
            full
        );
    }

    #[test]
    fn a_repause_carries_pre_requested_calls() {
        let mut marker = step_marker("request");
        marker.pre_requested = vec![PreRequested {
            call_id: "c".into(),
            request_id: "for-c".into(),
        }];
        let mut state = paused_step(marker);
        assert!(state.release_awaiting_permission("request").unwrap().0);
        // The continuation pauses again at `b`; `c` keeps its first request.
        state.pause_for_permission(AwaitingPermission {
            tool_call_id: "b".into(),
            request_id: "for-b".into(),
            issuing_message_id: "assistant".into(),
            pending_call_ids: vec!["c".into()],
            ..Default::default()
        });
        assert!(state.released_permission_call.is_none());
        let waiting = state.awaiting_permission.as_ref().unwrap();
        assert_eq!(waiting.pre_requested_for("c"), Some("for-c"));
    }

    #[test]
    fn a_leftover_release_is_settled_by_the_next_claim_and_a_fresh_one_is_kept() {
        let mut state = paused_step(step_marker("request"));
        state
            .claim_permission_resume(
                "request",
                "turn",
                None,
                None,
                7,
                state.scope_snapshot.clone(),
                "2026-06-20T00:00:01Z",
            )
            .unwrap();
        // The claim's own release survives its begin_turn.
        assert!(state.released_permission_call.is_some());
        assert!(result_texts(&state).is_empty());
        // The turn ends without finishing (a yielded child keeps the marker);
        // the next claim settles the leftover release.
        state.turn_state = TurnState::Idle;
        state
            .begin_turn(
                "next",
                None,
                None,
                7,
                state.scope_snapshot.clone(),
                "2026-06-20T00:00:02Z",
            )
            .unwrap();
        assert!(state.released_permission_call.is_none());
        assert_eq!(
            result_texts(&state)
                .into_iter()
                .map(|(id, text)| (id, text == RELEASED_TURN_ENDED))
                .collect::<Vec<_>>(),
            [
                ("held".to_string(), true),
                ("b".to_string(), true),
                ("c".to_string(), true)
            ]
        );
    }

    #[test]
    fn ending_the_wait_treats_members_like_a_lone_request() {
        let mut marker = step_marker("permission-1");
        marker.group_id = Some("group".into());
        let mut state = paused_step(marker);
        state
            .add_permission_request(grouped(1, PermissionRequestState::Pending, 0))
            .unwrap();
        state
            .add_permission_request(grouped(2, PermissionRequestState::Pending, 1))
            .unwrap();
        // Another claim closes the step; the members stay decidable.
        let mut other = state.clone();
        other
            .begin_turn(
                "work",
                None,
                None,
                7,
                other.scope_snapshot.clone(),
                "2026-06-20T00:00:01Z",
            )
            .unwrap();
        assert!(other.awaiting_permission.is_none());
        assert!(
            other
                .permission_requests
                .iter()
                .all(|request| request.state == PermissionRequestState::Pending)
        );
        assert_eq!(result_texts(&other).len(), 3);
        // New owner input moves every member to revalidation.
        state.begin_focus_epoch(2, Vec::new()).unwrap();
        assert!(
            state
                .permission_requests
                .iter()
                .all(|request| request.state == PermissionRequestState::NeedsRevalidation)
        );
        assert_eq!(result_texts(&state).len(), 3);
    }

    #[test]
    fn checkpoint_covered_write_paths_append_instead_of_rewriting_covered_messages() {
        use crate::model_context::{
            CONTEXT_SUMMARY_PROMPT_VERSION, CONTEXT_SUMMARY_SCHEMA_VERSION, CompressorProvenanceV1,
            ContextBuildPlan, ModelContextEntry, PinnedContextPolicy, apply_validated_checkpoint,
            parse_validated_context_summary, plan_model_context,
        };
        use crate::model_profile::WireProtocol;
        use crate::replay::{ReplayDisposition, SourceContextKey};

        let source = SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "same",
            "model:1",
            "test",
        );
        let policy = PinnedContextPolicy::checkpoint_summary(
            source.clone(),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
            0,
        )
        .unwrap()
        .with_request_overhead_tokens(crate::MIN_MODEL_CONTEXT_TOKENS * 4)
        .unwrap();
        let scope = desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        };
        let mut session = PersistedAgentSession::new(
            "conv-a3",
            "actor-1",
            "dev-1",
            1,
            scope,
            "2026-12-09T00:00:00Z",
        );
        let action = ActionIdentity::new(1, "req-1", "exec-1", WorkKind::AgentExec);
        let assistant = ChatMessage::agent_tool_calls_with_replay(
            "m-call",
            "",
            vec![crate::chat::ToolCallRef {
                id: "call-1".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
            ReplayDisposition::NotRequired {
                source_context_key: source.clone(),
            },
        );
        let mut tool = ChatMessage::tool_result("m-tool", "call-1", "running in background");
        tool.background_task_id = Some("req-1".into());
        session.conversation = vec![
            ChatMessage::text("m-user", ChatRole::User, "x".repeat(17000 * 4)),
            assistant,
            tool.clone(),
        ];
        session.execution_state = ExecutionState::Executing {
            action: action.clone(),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
        };

        let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
            &session.conversation,
            &session.model_context_state,
            &policy,
            1,
        )
        .unwrap() else {
            panic!("expected compression plan");
        };
        let raw = serde_json::json!({
            "goals": [{"text": "Run background check", "source_message_ids": ["m-user"]}],
            "historical_constraints": [], "reported_observations": [],
            "completed_actions": [], "unresolved_questions": [], "next_steps": [],
            "important_identifiers": [], "omitted_evidence": []
        })
        .to_string();
        let validated = parse_validated_context_summary(
            &raw,
            &plan,
            CompressorProvenanceV1 {
                source_context_key: source.as_str().to_string(),
                connection_revision: 1,
                model_profile_revision: 1,
                prompt_version: CONTEXT_SUMMARY_PROMPT_VERSION.into(),
                schema_version: CONTEXT_SUMMARY_SCHEMA_VERSION,
                provider_call_key: "c".repeat(64),
                created_at: "2026-12-09T00:00:02Z".into(),
                created_turn_id: "turn-1".into(),
            },
        )
        .unwrap();
        let (state, _, _) = apply_validated_checkpoint(
            &plan,
            validated,
            &session.conversation,
            &session.model_context_state,
            1,
        )
        .unwrap();
        // Add a second unrelated entry ahead of the checkpoint entry so we verify
        // `is_checkpoint_covered` inspects ALL retained entries.
        let other_policy = PinnedContextPolicy::checkpoint_summary(
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "other",
                "model:2",
                "test",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
            0,
        )
        .unwrap();
        let mut multi_state = state.clone();
        multi_state.entries.insert(
            0,
            ModelContextEntry {
                policy_key: other_policy.key(),
                floor_group_head_message_id: None,
                floor_after_group_head_message_id: None,
                checkpoint: None,
                tools: Default::default(),
                last_used_session_version: 0,
            },
        );
        session.model_context_state = multi_state;
        assert!(session.is_checkpoint_covered("m-tool"));
        assert!(!session.is_checkpoint_covered("nonexistent"));

        // 1. mark_execution_unknown appends an UntrustedOutput instead of mutating covered m-tool.
        let mut s_unknown = session.clone();
        assert!(s_unknown.mark_execution_unknown("exec-1", "call-1", "2026-12-09T00:00:03Z"));
        assert_eq!(s_unknown.conversation[2], tool);
        assert_eq!(s_unknown.conversation.len(), 4);
        assert_eq!(s_unknown.conversation[3].role, ChatRole::UntrustedOutput);
        assert!(matches!(
            &s_unknown.execution_state,
            ExecutionState::OutcomeUnknown { placeholder_message_id, .. }
                if placeholder_message_id == &s_unknown.conversation[3].message_id
        ));
        assert!(matches!(
            plan_model_context(
                &s_unknown.conversation,
                &s_unknown.model_context_state,
                &policy,
                2
            )
            .unwrap(),
            ContextBuildPlan::Ready(_)
        ));

        // 2. apply_completion_with_envelope on OutcomeUnknown with covered placeholder appends instead of rewriting.
        let mut s_complete = session.clone();
        s_complete.execution_state = ExecutionState::OutcomeUnknown {
            action: action.clone(),
            placeholder_message_id: "m-tool".into(),
            since: "2026-12-09T00:00:03Z".into(),
        };
        assert!(s_complete.apply_completion(
            "evt-done",
            "exec-1",
            "call-1",
            "req-1",
            "real output",
            "2026-12-09T00:00:04Z",
        ));
        assert_eq!(s_complete.conversation[2], tool);
        assert_eq!(s_complete.conversation.len(), 4);
        assert_eq!(s_complete.conversation[3].message_id, "evt-done");
        assert_eq!(s_complete.conversation[3].role, ChatRole::UntrustedOutput);
        assert_eq!(s_complete.execution_state, ExecutionState::None);
        assert!(matches!(
            plan_model_context(
                &s_complete.conversation,
                &s_complete.model_context_state,
                &policy,
                2
            )
            .unwrap(),
            ContextBuildPlan::Ready(_)
        ));

        // 3. manually_dispose_unknown on OutcomeUnknown with covered placeholder appends SystemEvent instead of rewriting.
        let mut s_dispose = session.clone();
        s_dispose.execution_state = ExecutionState::OutcomeUnknown {
            action: action.clone(),
            placeholder_message_id: "m-tool".into(),
            since: "2026-12-09T00:00:03Z".into(),
        };
        assert!(s_dispose.manually_dispose_unknown(1, "exec-1", "2026-12-09T00:00:05Z"));
        assert_eq!(s_dispose.conversation[2], tool);
        assert_eq!(s_dispose.conversation.len(), 4);
        assert_eq!(s_dispose.conversation[3].role, ChatRole::SystemEvent);
        assert_eq!(s_dispose.execution_state, ExecutionState::None);
        assert!(matches!(
            plan_model_context(
                &s_dispose.conversation,
                &s_dispose.model_context_state,
                &policy,
                2
            )
            .unwrap(),
            ContextBuildPlan::Ready(_)
        ));
    }
}

#[cfg(test)]
mod turn_state_name_tests {
    use super::TurnState;

    #[test]
    fn stored_names_match_the_serialized_names() {
        for state in [
            TurnState::Idle,
            TurnState::Running,
            TurnState::AwaitingApproval,
            TurnState::Cancelled,
            TurnState::Failed,
        ] {
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{}\"", state.as_str())
            );
        }
    }

    #[test]
    fn owner_uploads_protect_attachment_aliases_across_storage_encoding() {
        let mut session = super::PersistedAgentSession::new(
            "conv-1",
            "owner-1",
            "",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-09T00:00:00Z",
        );
        session
            .admit_owner_uploads(
                "m1",
                vec![
                    super::OwnerUploadRef {
                        attachment_id: "att-native-1".into(),
                        message_id: "m1".into(),
                        file_name: "a.log".into(),
                        kind: crate::conversation_attachment::ContentKind::Text,
                        media_type: "text/plain".into(),
                        size_bytes: 10,
                        line_count: Some(1),
                        width: None,
                        height: None,
                    },
                    super::OwnerUploadRef {
                        attachment_id: "att-native-2".into(),
                        message_id: "m1".into(),
                        file_name: "b.log".into(),
                        kind: crate::conversation_attachment::ContentKind::Text,
                        media_type: "text/plain".into(),
                        size_bytes: 20,
                        line_count: Some(2),
                        width: None,
                        height: None,
                    },
                ],
            )
            .unwrap();
        let protected = session.protected_references();
        assert!(protected.contains("att1"));
        assert!(protected.contains("att2"));
        assert!(
            session.matches_message_uploads("m1", &["att-native-1".into(), "att-native-2".into()])
        );
        assert!(
            !session.matches_message_uploads("m1", &["att-native-2".into(), "att-native-1".into()])
        );

        let json = session.encode_json_for_storage().unwrap();
        let decoded = super::PersistedAgentSession::decode_json(&json).unwrap();
        assert_eq!(decoded.protected_references(), protected);
    }

    #[test]
    fn pending_owner_images_keep_newest_four_and_device_uploads_round_trip() {
        let mut session = super::PersistedAgentSession::new(
            "conv-img",
            "owner-1",
            "",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-23T00:00:00Z",
        );
        let mk_img = |i: usize, msg: &str| super::OwnerUploadRef {
            attachment_id: format!("img-{i}"),
            message_id: msg.into(),
            file_name: format!("p{i}.png"),
            kind: crate::conversation_attachment::ContentKind::Image,
            media_type: "image/png".into(),
            size_bytes: 100,
            line_count: None,
            width: Some(64),
            height: Some(64),
        };
        session
            .admit_owner_uploads(
                "m1",
                vec![mk_img(1, "m1"), mk_img(2, "m1"), mk_img(3, "m1")],
            )
            .unwrap();
        session
            .admit_owner_uploads(
                "m2",
                vec![mk_img(4, "m2"), mk_img(5, "m2"), mk_img(6, "m2")],
            )
            .unwrap();
        assert_eq!(session.owner_uploads.len(), 6);
        let kept: Vec<&str> = session
            .pending_owner_images
            .iter()
            .map(|item| item.attachment_id.as_str())
            .collect();
        assert_eq!(kept, vec!["img-3", "img-4", "img-5", "img-6"]);
        assert!(session.clear_pending_owner_images(&["img-4".into(), "missing".into()]));
        assert!(!session.clear_pending_owner_images(&["img-4".into()]));
        let remaining: Vec<&str> = session
            .pending_owner_images
            .iter()
            .map(|item| item.attachment_id.as_str())
            .collect();
        assert_eq!(remaining, vec!["img-3", "img-5", "img-6"]);

        session.admit_device_uploads(vec![super::DeviceUploadRef {
            upload_id: "dup-1".into(),
            message_id: "m2".into(),
            device_ref: "pub-dev-1".into(),
            directory_request_id: "dir-req-1".into(),
            file_name: "archive.tar.gz".into(),
            canonical_path: "/tmp/sessions/c1".into(),
            size_bytes: 99_999,
        }]);
        let json = session.encode_json_for_storage().unwrap();
        let decoded = super::PersistedAgentSession::decode_json(&json).unwrap();
        assert_eq!(decoded.conversation_schema_version, 75);
        assert_eq!(decoded.pending_owner_images, session.pending_owner_images);
        assert_eq!(decoded.device_uploads, session.device_uploads);
    }
}

#[cfg(test)]
mod stage1_wp4_and_contract_tests {
    use super::*;
    use crate::chat::{ChatMessage, ToolCallRef};
    use crate::dynamic_run::{
        GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest,
        PermissionRequestState,
    };
    use desk_agent_protocol::AgentScope;
    use desk_agent_protocol::capability_provider::CapabilityEffect;

    fn test_session() -> PersistedAgentSession {
        let mut s = PersistedAgentSession::new(
            "conv-1",
            "owner-1",
            "dev-a",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-09T00:00:00Z",
        );
        s.surface = AgentSessionSurface::AiAgent;
        s.input_revision = 1;
        s.turn_state = TurnState::Running;
        s
    }

    fn req(
        id: &str,
        group: Option<(&str, u16)>,
        state: PermissionRequestState,
    ) -> PermissionRequest {
        PermissionRequest {
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: id.into(),
            input_revision: 1,
            created_at: "2026-12-09T00:00:00Z".into(),
            state,
            input_source: None,
            items: vec![GrantRequestItem {
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                item_id: format!("item-{id}"),
                provider_id: "file.artifact".into(),
                tool_name: "create_text_artifact".into(),
                expected_effect: CapabilityEffect::WriteArtifact,
                resource_scope: Vec::new(),
                operation_scope: Vec::new(),
                export_destinations: Vec::new(),
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                suggested_max_uses: 1,
                reason: "UI".into(),
            }],
            group: group.map(|(gid, order)| crate::dynamic_run::PermissionRequestGroup {
                group_id: gid.into(),
                order,
                size: 2,
            }),
        }
    }

    #[test]
    fn upsert_prior_ui_write_preserves_resolved_target_and_repause_merges() {
        let mut list = Vec::new();
        upsert_prior_ui_write(
            &mut list,
            "w1",
            PriorUiWriteTarget::Unknown,
            false,
            false,
            false,
        );
        upsert_prior_ui_write(
            &mut list,
            "w1",
            PriorUiWriteTarget::Resolved("dev-a".into()),
            false,
            false,
            false,
        );
        // Re-entry / early exit passing Unknown never downgrades Resolved("dev-a").
        upsert_prior_ui_write(
            &mut list,
            "w1",
            PriorUiWriteTarget::Unknown,
            false,
            true,
            false,
        );
        assert_eq!(
            list,
            vec![PriorUiWriteState {
                call_id: "w1".into(),
                target: PriorUiWriteTarget::Resolved("dev-a".into()),
                executed: false,
                paused_for_permission: true,
                needs_replan: false,
            }]
        );
        // Pause bit is monotonic (OR).
        upsert_prior_ui_write(
            &mut list,
            "w1",
            PriorUiWriteTarget::Resolved("dev-a".into()),
            true,
            false,
            true,
        );
        assert!(list[0].executed);
        assert!(list[0].paused_for_permission);
        assert!(list[0].needs_replan);

        let mut session = test_session();
        session.released_permission_call = Some(Box::new(AwaitingPermission {
            tool_call_id: "w1".into(),
            request_id: "r1".into(),
            issuing_message_id: "msg-1".into(),
            pending_call_ids: vec!["r1_wait".into()],
            prior_ui_writes: vec![PriorUiWriteState {
                call_id: "w1".into(),
                target: PriorUiWriteTarget::Resolved("dev-a".into()),
                executed: false,
                paused_for_permission: true,
                needs_replan: false,
            }],
            ..Default::default()
        }));
        session.pause_for_permission(AwaitingPermission {
            tool_call_id: "r1_wait".into(),
            request_id: "r2".into(),
            issuing_message_id: "msg-1".into(),
            prior_ui_writes: vec![PriorUiWriteState {
                call_id: "w1".into(),
                target: PriorUiWriteTarget::Unknown,
                executed: true,
                paused_for_permission: false,
                needs_replan: true,
            }],
            ..Default::default()
        });
        let merged = &session
            .awaiting_permission
            .as_ref()
            .unwrap()
            .prior_ui_writes;
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].target,
            PriorUiWriteTarget::Resolved("dev-a".into())
        );
        assert!(merged[0].executed);
        assert!(merged[0].paused_for_permission);
        assert!(merged[0].needs_replan);
    }

    #[test]
    fn session_close_apis_preserve_contracts_and_return_closed_ids() {
        let mut session = test_session();
        session.turn_state = TurnState::Idle;
        session.conversation.push(ChatMessage::agent_tool_calls(
            "assistant-1",
            "",
            vec![
                ToolCallRef {
                    id: "held".into(),
                    name: "desktop_run_ui_actions".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "wait".into(),
                    name: "desktop_inspect_ui".into(),
                    arguments_json: "{}".into(),
                },
            ],
        ));
        session
            .add_permission_request(req("req-1", None, PermissionRequestState::Pending))
            .unwrap();
        session.pause_for_permission(AwaitingPermission {
            tool_call_id: "held".into(),
            request_id: "req-1".into(),
            issuing_message_id: "assistant-1".into(),
            pending_call_ids: vec!["wait".into()],
            ..Default::default()
        });

        let (reval_count, closed) = session.begin_focus_epoch(2, Vec::new()).unwrap();
        assert_eq!(reval_count, 1);
        assert_eq!(closed, vec!["held", "wait"]);

        // Test begin_turn Err(Busy) vs Ok(closed).
        session.turn_state = TurnState::Running;
        assert_eq!(
            session.begin_turn(
                "t2",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-12-09T00:00:01Z",
            ),
            Err(TurnClaimError::Busy)
        );
        session.turn_state = TurnState::Idle;
        session.conversation.push(ChatMessage::agent_tool_calls(
            "assistant-2",
            "",
            vec![ToolCallRef {
                id: "wait-2".into(),
                name: "desktop_inspect_ui".into(),
                arguments_json: "{}".into(),
            }],
        ));
        session.pause_for_permission(AwaitingPermission {
            tool_call_id: "wait-2".into(),
            request_id: "req-2".into(),
            issuing_message_id: "assistant-2".into(),
            ..Default::default()
        });
        let closed_turn = session
            .begin_turn(
                "t2",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-12-09T00:00:02Z",
            )
            .unwrap();
        assert_eq!(closed_turn, vec!["wait-2"]);

        // Test claim_permission_resume GroupPending & non-last-group close IDs.
        let mut s2 = test_session();
        s2.turn_state = TurnState::Idle;
        s2.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            "",
            vec![ToolCallRef {
                id: "w-held".into(),
                name: "desktop_inspect_ui".into(),
                arguments_json: "{}".into(),
            }],
        ));
        s2.conversation
            .push(ChatMessage::text("later-msg", ChatRole::User, "hello"));
        s2.add_permission_request(req("g1", Some(("grp", 0)), PermissionRequestState::Pending))
            .unwrap();
        s2.add_permission_request(req("g2", Some(("grp", 1)), PermissionRequestState::Pending))
            .unwrap();
        s2.pause_for_permission(AwaitingPermission {
            tool_call_id: "w-held".into(),
            request_id: "g1".into(),
            issuing_message_id: "a1".into(),
            group_id: Some("grp".into()),
            ..Default::default()
        });
        s2.permission_requests[0].state = PermissionRequestState::Approved;
        assert_eq!(
            s2.claim_permission_resume(
                "g1",
                "t3",
                None,
                None,
                1,
                s2.scope_snapshot.clone(),
                "2026-12-09T00:00:03Z",
            ),
            Err(ResumeClaimError::GroupPending)
        );
        s2.permission_requests[1].state = PermissionRequestState::Approved;
        let resumed_closed = s2
            .claim_permission_resume(
                "g1",
                "t3",
                None,
                None,
                1,
                s2.scope_snapshot.clone(),
                "2026-12-09T00:00:04Z",
            )
            .unwrap();
        assert_eq!(resumed_closed, vec!["w-held"]);

        // Test session::stop returns ONLY awaiting closed IDs, excluding close_unclosed_calls.
        let mut s3 = test_session();
        s3.conversation.push(ChatMessage::agent_tool_calls(
            "a1",
            "",
            vec![
                ToolCallRef {
                    id: "open-running".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "awaiting-wait".into(),
                    name: "desktop_inspect_ui".into(),
                    arguments_json: "{}".into(),
                },
            ],
        ));
        s3.pause_for_permission(AwaitingPermission {
            tool_call_id: "awaiting-wait".into(),
            request_id: "r3".into(),
            issuing_message_id: "a1".into(),
            ..Default::default()
        });
        let stop_closed =
            crate::session::stop::stop_main_session(&mut s3, "2026-12-09T00:00:05Z").unwrap();
        assert_eq!(stop_closed, vec!["awaiting-wait"]);
        let open_msg = s3
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("open-running"))
            .unwrap();
        assert_eq!(open_msg.tool_status, None);
        assert!(open_msg.text.contains("owner stopped generation"));
        let wait_msg = s3
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("awaiting-wait"))
            .unwrap();
        assert_eq!(wait_msg.tool_status, None);
        assert!(wait_msg.text.contains("owner stopped generation"));
    }
}
