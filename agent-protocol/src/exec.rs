//! Confirmed-execution wire types (control end ↔ server) and the daemon's
//! authoritative execution plan.
//!
//! These shapes define the controlled suggest → confirm → execute → backfill
//! loop shared by the risk classifier, confirm-flow state machine, worker
//! executor, and signaling layer.
//!
//! Two safety invariants are baked into the types:
//!
//! - **The worker never re-parses a command string.** The daemon classifies the
//!   request, renders a frozen [`ExecPlan`] (program + argv, bound parameters,
//!   no shell metacharacters), and the worker executes that argv verbatim. The
//!   control end's free-form [`crate::ExecInput::command`] is used only for
//!   classification and preview — it is **never** sent to the worker.
//! - **Execution basis is explicit.** Template execution remains the default.
//!   A trusted central may authorize an authenticated device owner to approve
//!   one off-template command, which is marked
//!   [`ExecExecutionBasis::OwnerBlocklistOnly`]. Blocklist hits remain
//!   hard-denied, and every real execution still requires an explicit user
//!   approval that mints an `approval_id` server-side.
//!
//! All wire types derive `serde` (JSON, control-end signaling), `wincode` (the
//! daemon ↔ worker IPC carrying [`ExecPlan`] / [`ExecResultPayload`]), and
//! `utoipa::ToSchema`.

use std::fmt;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

use crate::{AgentOperation, AgentOutcome, RiskLevel};

mod sandbox;
mod snapshot;
pub use sandbox::*;
pub use snapshot::*;

/// Model-facing [`CommandDraft`] shape. Snapshot roots and the resolved
/// sandbox mode are server-derived and never part of the draft; the model's
/// literal `sandbox` choice is.
pub const COMMAND_DRAFT_SCHEMA_VERSION: u16 = 2;
/// Shape of the sealed command identity and its frozen [`ExecPlanDraft`].
pub const COMMAND_PLAN_SCHEMA_VERSION: u16 = 3;
pub const MAX_COMMAND_DRAFT_BYTES: usize = 16 * 1024;
pub const MAX_COMMAND_DRAFT_CWD_BYTES: usize = 4096;
pub const MAX_COMMAND_DRAFT_TIMEOUT_MS: u32 = 7_200_000;

// ============================ Correlation IDs ============================

/// Server-minted primary correlation key for one confirmed-execution attempt.
/// Threads `ExecPreview` → `ResolveExec` → `ExecResult` and lets the UI backfill
/// the result onto the right suggested-command row. Serializes transparently as
/// the inner string.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(transparent)]
pub struct ExecRequestId(pub String);

/// Server-minted anti-forgery approval token. Created **only** when the user
/// approves an execution; a control-end / model-supplied value is ignored.
/// Flows into [`ExecPlan`] and the `ai.approval.granted` audit event.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(transparent)]
pub struct ApprovalId(pub String);

// ============================ Classification ============================

/// What a server-classified command does to the device. Drives the
/// `shell.exec.readonly` vs `shell.exec.confirmed` capability split (see
/// [`crate::OperationInput::required_capability`]). Only meaningful for a
/// template-matched (executable) classification.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecEffect {
    /// Reads state only (e.g. `Get-Service`, `docker logs`).
    ReadOnly,
    /// Changes state (e.g. `Restart-Service`, `Stop-Process`).
    Mutating,
}

/// The server's executability decision for a classified command.
///
/// Only `ConfirmRequired` yields an executable plan. Whether that plan still
/// needs a per-call approval is decided separately from the plan itself.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecDecision {
    /// A template matched, or the admission policy accepts the command as a
    /// free-form shell command. Executable.
    ConfirmRequired,
    /// Not executable through the AI path: the policy admits templates only
    /// and none matched, or the free-form command is invalid. The UI falls
    /// back to suggest-only.
    NotExecutable,
    /// A blocklist rule matched. Hard-denied; never executable.
    Blocked,
}

/// How a confirmed command is attached to standard input/output.
///
/// This is an explicit, sealed part of the execution authority. A caller may
/// not upgrade a non-interactive plan to a PTY after preview or approval.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecIoMode {
    NonInteractive,
    Pty {
        initial_rows: u16,
        initial_cols: u16,
    },
}

impl ExecIoMode {
    pub const DEFAULT_PTY_ROWS: u16 = 24;
    pub const DEFAULT_PTY_COLS: u16 = 80;
    pub const MAX_PTY_ROWS: u16 = 500;
    pub const MAX_PTY_COLS: u16 = 500;

    pub fn validate(self) -> Result<(), &'static str> {
        match self {
            Self::NonInteractive => Ok(()),
            Self::Pty {
                initial_rows,
                initial_cols,
            } if (1..=Self::MAX_PTY_ROWS).contains(&initial_rows)
                && (1..=Self::MAX_PTY_COLS).contains(&initial_cols) =>
            {
                Ok(())
            }
            Self::Pty { .. } => Err("PTY rows and columns must be within 1..=500"),
        }
    }

    pub fn is_pty(self) -> bool {
        matches!(self, Self::Pty { .. })
    }

    pub(crate) fn fingerprint_bytes(self) -> [u8; 5] {
        match self {
            Self::NonInteractive => [0, 0, 0, 0, 0],
            Self::Pty {
                initial_rows,
                initial_cols,
            } => {
                let rows = initial_rows.to_le_bytes();
                let cols = initial_cols.to_le_bytes();
                [1, rows[0], rows[1], cols[0], cols[1]]
            }
        }
    }
}

/// Whether a confirmed command ends with its tool call or keeps running.
///
/// Sealed into the plan and fingerprinted, so an approval for a foreground
/// command can never start a resident one. A background command has no wall
/// time: it runs until it exits, is stopped, or its conversation is deleted.
/// It is always non-interactive.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecRunMode {
    /// Bounded by the plan's `timeout_ms`; the tool call waits for it and it
    /// may continue as a tracked background task after the foreground wait.
    #[default]
    Foreground,
    /// A resident process (a dev server, a watcher) the conversation starts and
    /// later reads or stops. The plan's `timeout_ms` does not bound it.
    Background,
}

impl ExecRunMode {
    pub fn is_foreground(&self) -> bool {
        *self == Self::Foreground
    }

    pub fn is_background(self) -> bool {
        self == Self::Background
    }

    /// The fingerprint item of a background plan. A foreground plan feeds
    /// nothing, so its fingerprint is the one it would have without a mode.
    pub(crate) fn fingerprint_byte(self) -> Option<u8> {
        match self {
            Self::Foreground => None,
            Self::Background => Some(1),
        }
    }
}

/// The result of classifying a command. Server-internal (produced by the risk
/// classifier, consumed by the confirm flow), but a wire type so it can be
/// recorded / round-tripped consistently.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CommandClassification {
    pub risk: RiskLevel,
    /// Identifier of the matched whitelist template, or `None` for a blocklist
    /// hit / off-template command.
    pub matched_template: Option<String>,
    /// Human-readable description of what executing this would do.
    pub impact: String,
    pub decision: ExecDecision,
    /// `Some` only for a template-matched (executable) classification; `None`
    /// for `Blocked` / `NotExecutable`.
    pub effect: Option<ExecEffect>,
}

// ============================ Confirm-flow DTOs ============================

/// Control end → server (`ConfirmExec`): request a preview/classification of an
/// exec operation. Carries only the non-authoritative parts (mirrors
/// [`crate::AgentRequestData`]); it has **no id field** — the server mints the
/// [`ExecRequestId`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ConfirmExecData {
    /// The exec operation to classify (`operation.input` is
    /// [`crate::OperationInput::Exec`]).
    pub operation: AgentOperation,
    /// Free-text "why" from the control end; flows into the audit event.
    pub reason: Option<String>,
}

/// Server → control end (`ExecPreview`): the classification result the
/// confirmation dialog renders.
///
/// `exec_request_id` is `Some` only when execution can proceed (immediately or
/// after approval); denied commands carry no request id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ExecPreview {
    pub exec_request_id: Option<ExecRequestId>,
    pub shell: String,
    /// The original command string, for operator display only (the worker never
    /// receives it).
    pub command: String,
    pub cwd: Option<String>,
    /// How long this approval remains resolvable. This is independent of
    /// `timeout_ms`, which limits the command after it starts running.
    pub approval_timeout_ms: u64,
    pub timeout_ms: u32,
    pub risk: RiskLevel,
    pub io_mode: ExecIoMode,
    /// A PTY approval is valid only while a dedicated carrier prepared by the
    /// same operator is live. Non-interactive previews set this to false.
    pub requires_live_carrier: bool,
    /// The server-authoritative basis used to classify this preview.
    #[serde(default)]
    pub execution_basis: ExecExecutionBasis,
    pub requires_confirmation: bool,
    /// Whether this command can be executed through the AI path at all.
    pub executable: bool,
    /// The operator-facing reason for a non-executable preview.
    pub blocked_reason: Option<String>,
    /// Best-effort snapshot of the plan's roots; present only when the sealed
    /// plan has snapshot roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ExecSnapshotNotice>,
}

/// The user's decision on a previewed execution.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Reject,
}

/// Control end → server (`ResolveExec`): approve or reject a previewed
/// execution, referenced by its server-minted [`ExecRequestId`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ResolveExecData {
    pub exec_request_id: ExecRequestId,
    pub decision: ApprovalDecision,
    /// Opaque id of the already-ready, actor-bound PTY carrier. Required for an
    /// approved PTY preview and ignored for rejection/non-interactive exec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier_id: Option<String>,
}

/// Server → control end (`ExecResult`) **and** worker → daemon
/// (`WorkerToService::ExecutionCompleted`): the execution result, tagged with its
/// [`ExecRequestId`] so the UI backfills the right suggested-command row.
///
/// Carries [`AgentOutcome`] (`Ok(OperationOutput::Exec(..))` | `Err`) rather
/// than reusing `AgentResponse`, which has no `exec_request_id` and rides the
/// separate raw-read path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ExecResultPayload {
    pub exec_request_id: ExecRequestId,
    pub outcome: AgentOutcome,
}

// ============================ Capability command contract ============================

/// Model-facing proposal for one command. This value is never executable by
/// itself: the server must classify it, render an [`ExecPlanDraft`], bind the
/// current target/policy/input revisions, and issue a one-shot exact grant.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CommandDraft {
    pub schema_version: u16,
    pub shell: String,
    pub command: String,
    pub cwd: Option<String>,
    /// Required for a foreground command and absent for a background one,
    /// which has no wall time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
    /// Whether the command keeps running after its tool call as a resident
    /// background task. Never combined with `pty`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run_in_background: bool,
    /// Whether the command needs an interactive terminal. `pty` commands run
    /// attached to the approving owner's live terminal carrier.
    #[serde(default, skip_serializing_if = "CommandIoMode::is_non_interactive")]
    pub io_mode: CommandIoMode,
    /// The model's literal sandbox choice: omitted, `true` or `false`. The
    /// three forms resolve differently and are never normalized into each
    /// other; `null` is rejected.
    #[serde(
        default,
        deserialize_with = "strict_optional_bool",
        skip_serializing_if = "Option::is_none"
    )]
    pub sandbox: Option<bool>,
}

/// A present field must be a boolean; only omission means "not chosen".
fn strict_optional_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

/// Model-facing terminal mode of a [`CommandDraft`].
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CommandIoMode {
    #[default]
    NonInteractive,
    Pty,
}

impl CommandIoMode {
    pub fn is_non_interactive(&self) -> bool {
        *self == Self::NonInteractive
    }

    /// The sealed execution mode. A PTY starts at the default size; the owner's
    /// terminal resizes it once the stream opens.
    pub fn exec_io_mode(self) -> ExecIoMode {
        match self {
            Self::NonInteractive => ExecIoMode::NonInteractive,
            Self::Pty => ExecIoMode::Pty {
                initial_rows: ExecIoMode::DEFAULT_PTY_ROWS,
                initial_cols: ExecIoMode::DEFAULT_PTY_COLS,
            },
        }
    }
}

impl CommandDraft {
    pub fn validate(&self) -> Result<(), CommandContractError> {
        if self.schema_version != COMMAND_DRAFT_SCHEMA_VERSION {
            return Err(CommandContractError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }
        validate_command_text("shell", &self.shell, 64)?;
        validate_command_text("command", &self.command, MAX_COMMAND_DRAFT_BYTES)?;
        if let Some(cwd) = &self.cwd {
            validate_command_text("cwd", cwd, MAX_COMMAND_DRAFT_CWD_BYTES)?;
        }
        match (self.run_in_background, self.timeout_ms) {
            (true, _) if self.io_mode == CommandIoMode::Pty => {
                return Err(CommandContractError::BackgroundPty);
            }
            (true, Some(_)) => return Err(CommandContractError::BackgroundTimeout),
            (true, None) => {}
            (false, None) => return Err(CommandContractError::MissingTimeout),
            (false, Some(timeout)) => {
                if timeout == 0 || timeout > MAX_COMMAND_DRAFT_TIMEOUT_MS {
                    return Err(CommandContractError::InvalidTimeout);
                }
            }
        }
        Ok(())
    }

    pub fn run_mode(&self) -> ExecRunMode {
        if self.run_in_background {
            ExecRunMode::Background
        } else {
            ExecRunMode::Foreground
        }
    }
}

/// Server-authored identity for the exact command that a capability grant may
/// authorize. The complete rendered plan remains the source of truth; the
/// digest is the stable authority key stored in grant and audit records.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CanonicalCommandIdentity {
    pub schema_version: u16,
    pub target_device_id: String,
    pub policy_revision: i64,
    pub input_revision: u64,
    pub plan: ExecPlanDraft,
    pub canonical_input_digest_sha256: String,
}

impl CanonicalCommandIdentity {
    pub fn validate(&self) -> Result<(), CommandContractError> {
        if self.schema_version != COMMAND_PLAN_SCHEMA_VERSION {
            return Err(CommandContractError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }
        validate_command_text("target_device_id", &self.target_device_id, 256)?;
        if self.policy_revision < 1 || self.input_revision == 0 {
            return Err(CommandContractError::InvalidRevision);
        }
        let valid_basis = match self.plan.execution_basis {
            ExecExecutionBasis::Template => !self.plan.template_id.trim().is_empty(),
            ExecExecutionBasis::OwnerBlocklistOnly => {
                self.plan.template_id.is_empty() && self.plan.risk == RiskLevel::Critical
            }
        };
        if !valid_basis
            || self.plan.program.trim().is_empty()
            || self.plan.program.contains('\0')
            || self.plan.argv.iter().any(|arg| arg.contains('\0'))
            || self
                .plan
                .cwd
                .as_ref()
                .is_some_and(|cwd| cwd.is_empty() || cwd.contains('\0'))
            || self.plan.argv.len() > 256
            || self.plan.timeout_ms == 0
            || self.plan.timeout_ms > MAX_COMMAND_DRAFT_TIMEOUT_MS
            || self.plan.max_stdout_bytes == 0
            || self.plan.max_stdout_bytes > crate::exec_policy::MAX_OUTPUT_BYTES
            || self.plan.max_stderr_bytes == 0
            || self.plan.max_stderr_bytes > crate::exec_policy::MAX_OUTPUT_BYTES
        {
            return Err(CommandContractError::InvalidSealedPlan);
        }
        ExecSnapshotRoot::validate_all(&self.plan.snapshot_roots)?;
        // An interactive elevation runs in the root daemon, which cannot
        // apply a sandbox.
        if self.plan.sandbox_mode == ExecSandboxMode::Sandboxed
            && self.plan.requires_root_pty_containment()
        {
            return Err(CommandContractError::InvalidSealedPlan);
        }
        // A PTY is bound to the owner's live terminal and cannot outlive it.
        if self.plan.run_mode.is_background() && self.plan.io_mode.is_pty() {
            return Err(CommandContractError::InvalidSealedPlan);
        }
        validate_sha256(&self.canonical_input_digest_sha256)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandContractError {
    UnsupportedSchemaVersion(u16),
    InvalidField(&'static str),
    InvalidTimeout,
    MissingTimeout,
    BackgroundTimeout,
    BackgroundPty,
    InvalidRevision,
    InvalidSealedPlan,
    InvalidDigest,
}

impl fmt::Display for CommandContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "unsupported command draft schema {version}")
            }
            Self::InvalidField(field) => write!(formatter, "invalid {field}"),
            Self::InvalidTimeout => formatter.write_str("invalid command timeout"),
            Self::MissingTimeout => formatter.write_str(
                "timeout_ms is required for a foreground command; omit it only with run_in_background true",
            ),
            Self::BackgroundTimeout => formatter.write_str(
                "omit timeout_ms with run_in_background true: a background command has no time limit",
            ),
            Self::BackgroundPty => {
                formatter.write_str("run_in_background cannot be combined with io_mode pty")
            }
            Self::InvalidRevision => formatter.write_str("invalid command binding revision"),
            Self::InvalidSealedPlan => formatter.write_str("invalid sealed command plan"),
            Self::InvalidDigest => formatter.write_str("invalid command sha256 digest"),
        }
    }
}

impl std::error::Error for CommandContractError {}

fn validate_command_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), CommandContractError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || value.len() > max_bytes
        || value.chars().any(|character| character == '\0')
    {
        Err(CommandContractError::InvalidField(field))
    } else {
        Ok(())
    }
}

fn validate_sha256(value: &str) -> Result<(), CommandContractError> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(CommandContractError::InvalidDigest)
    }
}

// ============================ Authoritative plan ============================

/// Shell family a rendered command belongs to. Informational (for audit /
/// preview) — the worker always executes [`ExecPlan::program`] + argv directly,
/// never wrapping in `cmd /c` / `bash -c`. `Native` is a direct executable with
/// no shell interpreter (e.g. `docker`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecShellKind {
    Native,
    Powershell,
    Bash,
    Sh,
}

/// The trust basis under which an execution draft was produced.
///
/// This is classification metadata. It is compared as part of the full draft
/// but deliberately excluded from the worker-field fingerprint.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecExecutionBasis {
    /// The command matched a built-in or operator template.
    #[default]
    Template,
    /// The device owner explicitly approved an off-template command after the
    /// effective blocklist and structural checks passed.
    OwnerBlocklistOnly,
}

/// The OS-level containment tier a template demands. The edge fails closed
/// **before spawn** if it cannot meet the tier — it is never a silent downgrade.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Default,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RequiredEnforcement {
    /// Bounded wall time + process-tree recycle + concurrency cap. Every platform
    /// must satisfy this; it is the safe default.
    #[default]
    Baseline,
    /// Baseline plus aggregate CPU / memory / process-count hard limits (Linux
    /// cgroup v2, Windows Job Object). A device that cannot enforce it rejects the
    /// plan before spawning.
    NativeHard,
}

impl RequiredEnforcement {
    /// A stable discriminant byte for the plan fingerprint. Kept explicit (not a
    /// cast) so reordering the variants can never silently shift a fingerprint.
    pub fn fingerprint_byte(self) -> u8 {
        match self {
            RequiredEnforcement::Baseline => 0,
            RequiredEnforcement::NativeHard => 1,
        }
    }
}

/// The immutable containment declaration bound into an approved plan and shown at
/// approval time. It carries the resource / governance envelope; the **wall-time
/// limit is deliberately not here** — that is the plan's [`ExecPlanDraft::timeout_ms`]
/// (the single source read by the worker, the capacity gate, and the manager wait),
/// so it can never diverge between two copies.
///
/// The aggregate hard-limit fields (`max_processes` … `io_max_bytes_per_sec`) are
/// only meaningful under [`RequiredEnforcement::NativeHard`]; a `Baseline` template
/// leaves them `None` so an approval can never display a limit the edge silently
/// ignores. They are declared and fingerprinted now; wiring them to the native
/// backend (cgroup / Job Object) is a follow-on.
#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ExecContainmentSnapshot {
    /// Whether the command may run past the foreground wall-time ceiling. Only a
    /// template on the long-running whitelist sets this; it gates whether the
    /// product background cap (rather than the foreground cap) applies.
    pub allow_background: bool,
    /// OS enforcement tier the template demands.
    pub required_enforcement: RequiredEnforcement,
    /// Aggregate hard caps, all `None` unless the template is `NativeHard`.
    pub max_processes: Option<u32>,
    pub max_memory_bytes: Option<u64>,
    pub cpu_max_percent: Option<u16>,
    pub io_max_bytes_per_sec: Option<u64>,
    /// The named resource profile this snapshot was resolved from, and that
    /// profile's revision, so the approval binding is reproducible.
    pub resource_profile_id: Option<String>,
    pub resource_profile_revision: Option<i64>,
}

/// The daemon's authoritative, renderable-but-not-yet-approved execution plan.
///
/// Built at `ConfirmExec` from the matched template + validated parameters and
/// stored **immutably** in the pending-approval store, keyed by its
/// [`ExecRequestId`] (which is *not* a field here — it is the store key). Holds
/// every field needed to execute **except** `approval_id`, which is minted only
/// when the user approves. Sealing the draft at preview time removes the
/// "previewed ≠ executed" gap: `ResolveExec` does not re-render.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ExecPlanDraft {
    /// Program to execute (the actual executable, e.g. `docker`, `powershell`).
    pub program: String,
    /// Arguments, already bound from validated template slots. Executed
    /// verbatim — never re-parsed or shell-expanded.
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub shell: ExecShellKind,
    pub risk: RiskLevel,
    pub io_mode: ExecIoMode,
    /// The classification basis. This is not part of `fingerprint`; callers
    /// reject drift by comparing the complete draft.
    #[serde(default)]
    pub execution_basis: ExecExecutionBasis,
    /// Identifier of the whitelist template this was rendered from.
    pub template_id: String,
    /// Stable hash over `program + argv + cwd + limits + containment`
    /// (PowerShell templates fold their fixed `-Command` render in). Detects any
    /// tampering between preview and execution.
    pub fingerprint: String,
    pub timeout_ms: u32,
    pub max_stdout_bytes: u32,
    pub max_stderr_bytes: u32,
    /// The resource / governance envelope this plan runs under (wall time excepted;
    /// that is `timeout_ms`). Bound at seal time and fingerprinted.
    #[serde(default)]
    pub containment: ExecContainmentSnapshot,
    /// Directories the device snapshots before running the command. Copied
    /// from the classified [`crate::ExecInput`] and fingerprinted; empty for a
    /// read-only or non-AI command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_roots: Vec<ExecSnapshotRoot>,
    /// How the device runs the command, copied from the classified
    /// [`crate::ExecInput`] and fingerprinted. A sandboxed plan's write roots
    /// are its `snapshot_roots`.
    pub sandbox_mode: ExecSandboxMode,
    /// Copied from the classified [`crate::ExecInput`] and fingerprinted. A
    /// background plan's `timeout_ms` bounds nothing on the device.
    pub run_mode: ExecRunMode,
}

impl ExecPlanDraft {
    /// Whether this sealed argv delegates the exact inner command through an
    /// interactive elevation wrapper. Such a plan requires root-daemon-owned
    /// containment; a session worker process group is not sufficient.
    pub fn requires_root_pty_containment(&self) -> bool {
        self.io_mode.is_pty() && is_interactive_elevation_program(&self.program)
    }
}

/// The sealed, approved execution plan sent to the worker
/// (`ServiceToWorker::ExecPlan`). An [`ExecPlanDraft`] plus the server-minted
/// [`ExecRequestId`] and [`ApprovalId`]. The worker executes `program` + `argv`
/// verbatim and never sees the original command string.
///
/// # Two identity axes
///
/// A plan carries both, and they answer different questions:
///
/// - [`exec_request_id`](Self::exec_request_id) — the **task**: the piece of work
///   an operator asked for. Stable across retries of that work.
/// - [`execution_generation`](Self::execution_generation) — this **one dispatch**
///   of it. A retry is a new generation of the same task.
///
/// The distinction is what lets a host say "I already ran this exact dispatch"
/// while still allowing a genuine retry: deduplicating on the task would block
/// legitimate retries, and deduplicating on nothing would let a redelivered frame
/// run a command twice. Callers must supply both explicitly — never derive one
/// from the other.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecAuthorization {
    #[default]
    PerAction,
    AiReviewed,
    OwnerNoReview(crate::capability_grant::NoReviewGrantProvenance),
    /// The command needs no per-call approval for the stated reason; the
    /// device rechecks that reason on its own re-classified plan.
    ApprovalExemption(ApprovalExemption),
}

impl From<crate::capability_grant::CapabilityGrantIssuer> for ExecAuthorization {
    fn from(issuer: crate::capability_grant::CapabilityGrantIssuer) -> Self {
        use crate::capability_grant::CapabilityGrantIssuer;
        match issuer {
            CapabilityGrantIssuer::PolicyAuto
            | CapabilityGrantIssuer::UserDecision
            | CapabilityGrantIssuer::ScheduledRun { .. }
            | CapabilityGrantIssuer::ScheduledRunException(_)
            | CapabilityGrantIssuer::DirectoryScope(_) => Self::PerAction,
            CapabilityGrantIssuer::AiApproval(_) => Self::AiReviewed,
            CapabilityGrantIssuer::OwnerNoReview(authority) => Self::OwnerNoReview(authority),
            CapabilityGrantIssuer::ApprovalExemption(exemption) => {
                Self::ApprovalExemption(exemption)
            }
        }
    }
}

/// Why a command runs without a per-call approval. The center and the device
/// derive it from the exact plan with the same shared judgement.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalExemption {
    /// The plan matches a built-in or platform command template.
    CommandTemplate,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ExecPlan {
    /// The task axis: stable across retries, and what a control end correlates a
    /// result to for display.
    pub exec_request_id: ExecRequestId,
    /// The dispatch axis: unique per send, and what the host deduplicates on. It
    /// equals the signalling frame's own `request_id`, which is both the worker's
    /// correlation key and naturally distinct per delivery.
    pub execution_generation: String,
    pub program: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub shell: ExecShellKind,
    pub risk: RiskLevel,
    pub io_mode: ExecIoMode,
    /// Copied verbatim from the approved draft.
    #[serde(default)]
    pub execution_basis: ExecExecutionBasis,
    pub template_id: String,
    /// Durable one-shot approval or authorization ID.
    pub approval_id: ApprovalId,
    #[serde(default)]
    pub authorization: ExecAuthorization,
    pub fingerprint: String,
    pub timeout_ms: u32,
    pub max_stdout_bytes: u32,
    pub max_stderr_bytes: u32,
    /// The resource / governance envelope this plan runs under (wall time excepted;
    /// that is `timeout_ms`). Copied verbatim from the sealed draft.
    #[serde(default)]
    pub containment: ExecContainmentSnapshot,
    /// Copied verbatim from the sealed draft.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_roots: Vec<ExecSnapshotRoot>,
    /// Copied verbatim from the sealed draft. An executor that cannot apply
    /// the sandbox must refuse a [`ExecSandboxMode::Sandboxed`] plan.
    pub sandbox_mode: ExecSandboxMode,
    /// Copied verbatim from the sealed draft.
    pub run_mode: ExecRunMode,
}

impl ExecPlan {
    pub fn requires_root_pty_containment(&self) -> bool {
        self.io_mode.is_pty() && is_interactive_elevation_program(&self.program)
    }

    /// Whether this plan's own render matches a draft a validator
    /// reconstructed. Compares every draft field; the ids, approval token and
    /// authorization are not on the draft.
    pub fn matches_draft(&self, draft: &ExecPlanDraft) -> bool {
        draft.program == self.program
            && draft.argv == self.argv
            && draft.cwd == self.cwd
            && draft.shell == self.shell
            && draft.risk == self.risk
            && draft.io_mode == self.io_mode
            && draft.execution_basis == self.execution_basis
            && draft.template_id == self.template_id
            && draft.fingerprint == self.fingerprint
            && draft.timeout_ms == self.timeout_ms
            && draft.max_stdout_bytes == self.max_stdout_bytes
            && draft.max_stderr_bytes == self.max_stderr_bytes
            && draft.containment == self.containment
            && draft.snapshot_roots == self.snapshot_roots
            && draft.sandbox_mode == self.sandbox_mode
            && draft.run_mode == self.run_mode
    }
}

fn is_interactive_elevation_program(program: &str) -> bool {
    let leaf = program.rsplit(['/', '\\']).next().unwrap_or(program);
    matches!(leaf.to_ascii_lowercase().as_str(), "sudo" | "doas")
}

impl ExecPlan {
    /// Seal a stored [`ExecPlanDraft`] into an approved plan with the
    /// server-minted ids. The single place a draft becomes executable — keeps
    /// the field copy in one spot so the draft can never silently diverge from
    /// the plan.
    ///
    /// Both identity axes are parameters rather than derived, so every call site
    /// has to state which id plays which role. Their meanings have differed
    /// between dispatch paths before; making the compiler ask is the point.
    pub fn from_draft(
        exec_request_id: ExecRequestId,
        execution_generation: impl Into<String>,
        approval_id: ApprovalId,
        draft: ExecPlanDraft,
    ) -> Self {
        ExecPlan {
            exec_request_id,
            execution_generation: execution_generation.into(),
            program: draft.program,
            argv: draft.argv,
            cwd: draft.cwd,
            shell: draft.shell,
            risk: draft.risk,
            io_mode: draft.io_mode,
            execution_basis: draft.execution_basis,
            template_id: draft.template_id,
            approval_id,
            authorization: ExecAuthorization::PerAction,
            fingerprint: draft.fingerprint,
            timeout_ms: draft.timeout_ms,
            max_stdout_bytes: draft.max_stdout_bytes,
            max_stderr_bytes: draft.max_stderr_bytes,
            containment: draft.containment,
            snapshot_roots: draft.snapshot_roots,
            sandbox_mode: draft.sandbox_mode,
            run_mode: draft.run_mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentError, AgentErrorKind, ExecOutput, ExecOutputStreams, OperationInput, OperationOutput,
    };
    use wincode::config::{Configuration, PREALLOCATION_SIZE_LIMIT_DISABLED};

    fn unbounded_config() -> Configuration<true, PREALLOCATION_SIZE_LIMIT_DISABLED> {
        Configuration::new()
    }

    #[test]
    fn approval_exemption_round_trips_and_maps_from_its_grant_issuer() {
        use crate::capability_grant::CapabilityGrantIssuer;
        let exemption = ApprovalExemption::CommandTemplate;
        assert_eq!(
            serde_json::to_string(&exemption).unwrap(),
            "\"command_template\""
        );
        let authorization = ExecAuthorization::ApprovalExemption(exemption);
        let json = serde_json::to_string(&authorization).unwrap();
        assert_eq!(json, r#"{"approval_exemption":"command_template"}"#);
        assert_eq!(
            serde_json::from_str::<ExecAuthorization>(&json).unwrap(),
            authorization
        );
        let cfg = Configuration::default();
        let bytes = wincode::config::serialize(&authorization, cfg).unwrap();
        assert_eq!(
            wincode::config::deserialize::<ExecAuthorization, _>(&bytes, cfg).unwrap(),
            authorization
        );
        assert_eq!(
            ExecAuthorization::from(CapabilityGrantIssuer::ApprovalExemption(exemption)),
            authorization
        );
        for issuer in [
            CapabilityGrantIssuer::PolicyAuto,
            CapabilityGrantIssuer::UserDecision,
        ] {
            assert_eq!(
                ExecAuthorization::from(issuer),
                ExecAuthorization::PerAction
            );
        }
    }

    fn readonly_classification() -> CommandClassification {
        CommandClassification {
            risk: RiskLevel::Low,
            matched_template: Some("get_service".into()),
            impact: "Reads the status of a service".into(),
            decision: ExecDecision::ConfirmRequired,
            effect: Some(ExecEffect::ReadOnly),
        }
    }

    fn mutating_classification() -> CommandClassification {
        CommandClassification {
            risk: RiskLevel::High,
            matched_template: Some("restart_service".into()),
            impact: "Restarts a service".into(),
            decision: ExecDecision::ConfirmRequired,
            effect: Some(ExecEffect::Mutating),
        }
    }

    fn sample_draft() -> ExecPlanDraft {
        ExecPlanDraft {
            program: "powershell".into(),
            argv: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                "Get-Service -Name 'Spooler'".into(),
            ],
            cwd: None,
            shell: ExecShellKind::Powershell,
            risk: RiskLevel::Low,
            io_mode: ExecIoMode::NonInteractive,
            execution_basis: ExecExecutionBasis::Template,
            template_id: "get_service".into(),
            fingerprint: "abc123".into(),
            timeout_ms: 10_000,
            max_stdout_bytes: 65_536,
            max_stderr_bytes: 65_536,
            containment: ExecContainmentSnapshot::default(),
            snapshot_roots: vec![],
            sandbox_mode: ExecSandboxMode::Unrestricted,
            run_mode: crate::exec::ExecRunMode::Foreground,
        }
    }

    #[test]
    fn root_pty_containment_is_explicitly_derived_from_sealed_program_and_mode() {
        let mut draft = sample_draft();
        draft.program = "/usr/bin/sudo".into();
        assert!(!draft.requires_root_pty_containment());
        draft.io_mode = ExecIoMode::Pty {
            initial_rows: 24,
            initial_cols: 80,
        };
        assert!(draft.requires_root_pty_containment());
        draft.program = "doas".into();
        assert!(draft.requires_root_pty_containment());
        draft.program = "printf".into();
        assert!(!draft.requires_root_pty_containment());
    }

    #[test]
    fn command_draft_is_non_authoritative_and_bounded() {
        let mut draft = CommandDraft {
            schema_version: COMMAND_DRAFT_SCHEMA_VERSION,
            shell: "powershell".into(),
            command: "Get-Service -Name Spooler".into(),
            cwd: None,
            timeout_ms: Some(10_000),
            run_in_background: false,
            io_mode: CommandIoMode::NonInteractive,
            sandbox: None,
        };
        draft.validate().unwrap();
        // The default mode is omitted on the wire and restored on decode.
        let encoded = serde_json::to_value(&draft).unwrap();
        assert!(encoded.get("io_mode").is_none());
        assert_eq!(
            serde_json::from_value::<CommandDraft>(encoded).unwrap(),
            draft
        );
        draft.io_mode = CommandIoMode::Pty;
        let encoded = serde_json::to_value(&draft).unwrap();
        assert_eq!(encoded["io_mode"], "pty");
        assert!(draft.io_mode.exec_io_mode().is_pty());

        draft.command = "x".repeat(MAX_COMMAND_DRAFT_BYTES + 1);
        assert_eq!(
            draft.validate(),
            Err(CommandContractError::InvalidField("command"))
        );
    }

    #[test]
    fn command_draft_binds_its_time_limit_to_its_run_mode() {
        let decode = |value: serde_json::Value| {
            let mut draft = serde_json::json!({
                "schema_version": COMMAND_DRAFT_SCHEMA_VERSION,
                "shell": "bash",
                "command": "npm run dev",
            });
            draft
                .as_object_mut()
                .unwrap()
                .extend(value.as_object().unwrap().clone());
            serde_json::from_value::<CommandDraft>(draft).unwrap()
        };
        let foreground = decode(serde_json::json!({"timeout_ms": 1000}));
        foreground.validate().unwrap();
        assert_eq!(foreground.run_mode(), ExecRunMode::Foreground);
        // The default stays off the wire, so an omitted and an explicit false
        // are the same exact input.
        let encoded = serde_json::to_value(&foreground).unwrap();
        assert!(encoded.get("run_in_background").is_none());
        assert_eq!(
            decode(serde_json::json!({"timeout_ms": 1000, "run_in_background": false})),
            foreground
        );

        let background = decode(serde_json::json!({"run_in_background": true}));
        background.validate().unwrap();
        assert_eq!(background.run_mode(), ExecRunMode::Background);
        let encoded = serde_json::to_value(&background).unwrap();
        assert_eq!(encoded["run_in_background"], true);
        assert!(encoded.get("timeout_ms").is_none());

        let rejected = [
            (
                serde_json::json!({}),
                CommandContractError::MissingTimeout,
                "timeout_ms is required",
            ),
            (
                serde_json::json!({"run_in_background": true, "timeout_ms": 1000}),
                CommandContractError::BackgroundTimeout,
                "omit timeout_ms",
            ),
            (
                serde_json::json!({"run_in_background": true, "io_mode": "pty"}),
                CommandContractError::BackgroundPty,
                "cannot be combined with io_mode pty",
            ),
            (
                serde_json::json!({"timeout_ms": 0}),
                CommandContractError::InvalidTimeout,
                "invalid command timeout",
            ),
        ];
        for (input, error, reason) in rejected {
            let draft = decode(input);
            assert_eq!(draft.validate(), Err(error.clone()));
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[test]
    fn run_mode_is_sealed_fingerprinted_and_never_interactive() {
        let foreground = sample_draft();
        let mut background = foreground.clone();
        background.run_mode = ExecRunMode::Background;
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            background.clone(),
        );
        assert_eq!(plan.run_mode, ExecRunMode::Background);
        assert!(plan.matches_draft(&background));
        assert!(!plan.matches_draft(&foreground));
        let encoded = serde_json::to_value(&plan).unwrap();
        assert_eq!(encoded["run_mode"], "background");
        let bytes = wincode::config::serialize(&plan, unbounded_config()).unwrap();
        let back: ExecPlan = wincode::config::deserialize(&bytes, unbounded_config()).unwrap();
        assert_eq!(back, plan);

        let limits = crate::exec_policy::ExecLimits {
            timeout_ms: 10_000,
            max_stdout_bytes: 65_536,
            max_stderr_bytes: 65_536,
        };
        let print = |run_mode| {
            crate::exec_policy::fingerprint_with_io_mode(
                "bash",
                &["-lc".into(), "npm run dev".into()],
                None,
                &limits,
                &ExecContainmentSnapshot::default(),
                ExecIoMode::NonInteractive,
                &[],
                ExecSandboxMode::Unrestricted,
                run_mode,
            )
        };
        assert_ne!(
            print(ExecRunMode::Foreground),
            print(ExecRunMode::Background)
        );
        // A foreground plan keeps the fingerprint it has without a run mode.
        assert_eq!(
            print(ExecRunMode::Foreground),
            crate::exec_policy::fingerprint(
                "bash",
                &["-lc".into(), "npm run dev".into()],
                None,
                &limits,
                &ExecContainmentSnapshot::default(),
            )
        );

        let mut identity = CanonicalCommandIdentity {
            schema_version: COMMAND_PLAN_SCHEMA_VERSION,
            target_device_id: "device-1".into(),
            policy_revision: 1,
            input_revision: 1,
            plan: background,
            canonical_input_digest_sha256: "a".repeat(64),
        };
        identity.validate().unwrap();
        identity.plan.io_mode = ExecIoMode::Pty {
            initial_rows: 24,
            initial_cols: 80,
        };
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidSealedPlan)
        );
        identity.plan.run_mode = ExecRunMode::Foreground;
        identity.validate().unwrap();
    }

    #[test]
    fn command_draft_keeps_the_literal_sandbox_choice_and_rejects_null() {
        let base = serde_json::json!({
            "schema_version": COMMAND_DRAFT_SCHEMA_VERSION,
            "shell": "bash",
            "command": "make fmt",
            "cwd": null,
            "timeout_ms": 1000
        });
        let decode = |sandbox: Option<serde_json::Value>| {
            let mut value = base.clone();
            if let Some(sandbox) = sandbox {
                value["sandbox"] = sandbox;
            }
            serde_json::from_value::<CommandDraft>(value)
        };
        assert_eq!(decode(None).unwrap().sandbox, None);
        assert_eq!(
            decode(Some(serde_json::json!(true))).unwrap().sandbox,
            Some(true)
        );
        assert_eq!(
            decode(Some(serde_json::json!(false))).unwrap().sandbox,
            Some(false)
        );
        assert!(decode(Some(serde_json::Value::Null)).is_err());
        assert!(decode(Some(serde_json::json!("true"))).is_err());
        // Each form round-trips to itself; omission stays omitted.
        for sandbox in [None, Some(true), Some(false)] {
            let draft = decode(sandbox.map(serde_json::Value::Bool)).unwrap();
            let encoded = serde_json::to_value(&draft).unwrap();
            assert_eq!(encoded.get("sandbox").and_then(|v| v.as_bool()), sandbox);
            assert_eq!(
                serde_json::from_value::<CommandDraft>(encoded).unwrap(),
                draft
            );
        }
    }

    #[test]
    fn sandbox_mode_is_sealed_compared_and_refused_for_root_elevation() {
        let mut draft = sample_draft();
        draft.sandbox_mode = ExecSandboxMode::Sandboxed;
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            draft.clone(),
        );
        assert_eq!(plan.sandbox_mode, ExecSandboxMode::Sandboxed);
        assert!(plan.matches_draft(&draft));
        let mut unrestricted = draft.clone();
        unrestricted.sandbox_mode = ExecSandboxMode::Unrestricted;
        assert!(!plan.matches_draft(&unrestricted));
        // The mode is always on the wire and required on decode.
        let mut encoded = serde_json::to_value(&plan).unwrap();
        assert_eq!(encoded["sandbox_mode"], "sandboxed");
        encoded.as_object_mut().unwrap().remove("sandbox_mode");
        assert!(serde_json::from_value::<ExecPlan>(encoded).is_err());
        let bytes = wincode::config::serialize(&plan, unbounded_config()).unwrap();
        let back: ExecPlan = wincode::config::deserialize(&bytes, unbounded_config()).unwrap();
        assert_eq!(back, plan);

        let mut identity = CanonicalCommandIdentity {
            schema_version: COMMAND_PLAN_SCHEMA_VERSION,
            target_device_id: "device-1".into(),
            policy_revision: 1,
            input_revision: 1,
            plan: draft,
            canonical_input_digest_sha256: "a".repeat(64),
        };
        identity.validate().unwrap();
        identity.plan.program = "sudo".into();
        identity.plan.io_mode = ExecIoMode::Pty {
            initial_rows: 24,
            initial_cols: 80,
        };
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidSealedPlan)
        );
        identity.plan.sandbox_mode = ExecSandboxMode::Unrestricted;
        identity.validate().unwrap();
    }

    #[test]
    fn canonical_command_identity_requires_valid_basis_limits_and_exact_digest() {
        let mut identity = CanonicalCommandIdentity {
            schema_version: COMMAND_PLAN_SCHEMA_VERSION,
            target_device_id: "device-1".into(),
            policy_revision: 7,
            input_revision: 3,
            plan: sample_draft(),
            canonical_input_digest_sha256: "a".repeat(64),
        };
        identity.validate().unwrap();

        identity.plan.execution_basis = ExecExecutionBasis::OwnerBlocklistOnly;
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidSealedPlan)
        );
        identity.plan.template_id.clear();
        identity.plan.risk = RiskLevel::Critical;
        identity.validate().unwrap();
        identity.plan.max_stdout_bytes = 0;
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidSealedPlan)
        );
        identity.plan = sample_draft();
        identity.plan.execution_basis = ExecExecutionBasis::Template;
        identity.canonical_input_digest_sha256 = "not-a-digest".into();
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidDigest)
        );
        identity.canonical_input_digest_sha256 = "a".repeat(64);
        identity.plan.snapshot_roots = vec![
            ExecSnapshotRoot::Cwd { path: "/w".into() },
            ExecSnapshotRoot::Cwd { path: "/w".into() },
        ];
        assert_eq!(
            identity.validate(),
            Err(CommandContractError::InvalidField("snapshot_roots"))
        );
        identity.plan.snapshot_roots.pop();
        identity.validate().unwrap();
    }

    #[test]
    fn required_capability_maps_template_effect() {
        assert_eq!(
            OperationInput::required_capability(&readonly_classification()),
            Some(crate::Capability::ShellExecReadonly)
        );
        assert_eq!(
            OperationInput::required_capability(&mutating_classification()),
            Some(crate::Capability::ShellExecConfirmed)
        );
    }

    #[test]
    fn required_capability_is_none_for_non_executable() {
        for decision in [ExecDecision::Blocked, ExecDecision::NotExecutable] {
            let c = CommandClassification {
                risk: RiskLevel::High,
                matched_template: None,
                impact: "n/a".into(),
                decision,
                effect: None,
            };
            assert_eq!(OperationInput::required_capability(&c), None);
        }
        // Defensive: even a stray effect cannot make a non-confirm decision
        // executable.
        let c = CommandClassification {
            risk: RiskLevel::High,
            matched_template: None,
            impact: "n/a".into(),
            decision: ExecDecision::Blocked,
            effect: Some(ExecEffect::ReadOnly),
        };
        assert_eq!(OperationInput::required_capability(&c), None);
    }

    #[test]
    fn exec_decision_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&ExecDecision::ConfirmRequired).unwrap(),
            "\"confirm_required\""
        );
        assert_eq!(
            serde_json::to_string(&ExecDecision::NotExecutable).unwrap(),
            "\"not_executable\""
        );
        assert_eq!(
            serde_json::to_string(&ApprovalDecision::Approve).unwrap(),
            "\"approve\""
        );
    }

    #[test]
    fn from_draft_seals_ids_without_changing_plan_fields() {
        let draft = sample_draft();
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            draft.clone(),
        );
        assert_eq!(plan.exec_request_id, ExecRequestId("exec_1".into()));
        assert_eq!(plan.execution_generation, "gen_1");
        assert_eq!(plan.approval_id, ApprovalId("appr_1".into()));
        assert_eq!(plan.program, draft.program);
        assert_eq!(plan.argv, draft.argv);
        assert_eq!(plan.fingerprint, draft.fingerprint);
        assert_eq!(plan.template_id, draft.template_id);
        assert_eq!(plan.timeout_ms, draft.timeout_ms);
        assert_eq!(plan.execution_basis, draft.execution_basis);
        assert!(plan.matches_draft(&draft));
    }

    #[test]
    fn snapshot_roots_are_sealed_into_the_plan_and_compared() {
        let mut draft = sample_draft();
        draft.snapshot_roots = vec![ExecSnapshotRoot::Cwd {
            path: "/repo".into(),
        }];
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            draft.clone(),
        );
        assert_eq!(plan.snapshot_roots, draft.snapshot_roots);
        assert!(plan.matches_draft(&draft));
        let mut other = draft.clone();
        other.snapshot_roots.clear();
        assert!(!plan.matches_draft(&other));
        let mut other = draft;
        other.io_mode = ExecIoMode::Pty {
            initial_rows: 24,
            initial_cols: 80,
        };
        assert!(!plan.matches_draft(&other));
        // Empty roots stay off the wire so non-AI plans keep their shape.
        assert!(
            serde_json::to_value(sample_draft())
                .unwrap()
                .get("snapshot_roots")
                .is_none()
        );
        let bytes = wincode::config::serialize(&plan, unbounded_config()).unwrap();
        let back: ExecPlan = wincode::config::deserialize(&bytes, unbounded_config()).unwrap();
        assert_eq!(back, plan);
    }

    /// Retrying a task keeps its task id and takes a fresh generation. The two
    /// axes must stay independent — collapsing them would either block retries or
    /// let a redelivered dispatch run twice.
    #[test]
    fn a_retry_keeps_the_task_and_takes_a_new_generation() {
        let draft = sample_draft();
        let first = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            draft.clone(),
        );
        let retry = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_2",
            ApprovalId("appr_1".into()),
            draft,
        );
        assert_eq!(first.exec_request_id, retry.exec_request_id);
        assert_ne!(first.execution_generation, retry.execution_generation);
    }

    #[test]
    fn confirm_flow_dtos_round_trip_json_and_wincode() {
        let config = unbounded_config();

        let preview = ExecPreview {
            exec_request_id: Some(ExecRequestId("exec_1".into())),
            shell: "powershell".into(),
            command: "Get-Service -Name Spooler".into(),
            cwd: None,
            approval_timeout_ms: 120_000,
            timeout_ms: 10_000,
            risk: RiskLevel::Low,
            io_mode: ExecIoMode::NonInteractive,
            requires_live_carrier: false,
            execution_basis: ExecExecutionBasis::Template,
            requires_confirmation: true,
            executable: true,
            blocked_reason: None,
            snapshot: Some(ExecSnapshotNotice::new(vec![ExecSnapshotRootLabel {
                kind: ExecSnapshotRootKind::Cwd,
                path: "/repo".into(),
            }])),
        };
        let resolve = ResolveExecData {
            exec_request_id: ExecRequestId("exec_1".into()),
            decision: ApprovalDecision::Approve,
            carrier_id: None,
        };
        let result_ok = ExecResultPayload {
            exec_request_id: ExecRequestId("exec_1".into()),
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                streams: ExecOutputStreams::Split {
                    stdout: "Running".into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 12,
                redactions: vec![],
                file_changes: None,
            })),
        };
        let result_err = ExecResultPayload {
            exec_request_id: ExecRequestId("exec_2".into()),
            outcome: AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::Timeout,
                message: "timed out".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        };

        // JSON round-trips. The preview carries only fields needed to render and
        // resolve execution; classifier prose is not part of the control protocol.
        let preview_json = serde_json::to_string(&preview).unwrap();
        assert!(!preview_json.contains("\"impact\""));
        assert!(!preview_json.contains("\"policy_note\""));
        for json in [
            preview_json,
            serde_json::to_string(&resolve).unwrap(),
            serde_json::to_string(&result_ok).unwrap(),
            serde_json::to_string(&result_err).unwrap(),
        ] {
            assert!(!json.is_empty());
        }
        assert_eq!(
            serde_json::from_str::<ExecPreview>(&serde_json::to_string(&preview).unwrap()).unwrap(),
            preview
        );
        assert_eq!(
            serde_json::from_str::<ResolveExecData>(&serde_json::to_string(&resolve).unwrap())
                .unwrap(),
            resolve
        );

        // wincode round-trips (these cross the daemon ↔ worker IPC).
        for payload in [result_ok, result_err] {
            let bytes = wincode::config::serialize(&payload, config).expect("encode");
            let back: ExecResultPayload =
                wincode::config::deserialize(&bytes, config).expect("decode");
            assert_eq!(payload, back);
        }
    }

    #[test]
    fn legacy_json_defaults_execution_basis_to_template() {
        let mut draft_value = serde_json::to_value(sample_draft()).expect("encode draft");
        draft_value
            .as_object_mut()
            .expect("draft object")
            .remove("execution_basis");
        let draft: ExecPlanDraft = serde_json::from_value(draft_value).expect("decode draft");
        assert_eq!(draft.execution_basis, ExecExecutionBasis::Template);

        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_legacy".into()),
            "gen_legacy",
            ApprovalId("approval_legacy".into()),
            sample_draft(),
        );
        let mut plan_value = serde_json::to_value(plan).expect("encode plan");
        plan_value
            .as_object_mut()
            .expect("plan object")
            .remove("execution_basis");
        let plan: ExecPlan = serde_json::from_value(plan_value).expect("decode plan");
        assert_eq!(plan.execution_basis, ExecExecutionBasis::Template);
    }

    #[test]
    fn exec_plan_wincode_round_trips() {
        let config = unbounded_config();
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec_1".into()),
            "gen_1",
            ApprovalId("appr_1".into()),
            sample_draft(),
        );
        let bytes = wincode::config::serialize(&plan, config).expect("encode");
        let back: ExecPlan = wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(plan, back);
    }

    #[test]
    fn classification_round_trips() {
        let c = mutating_classification();
        let json = serde_json::to_string(&c).unwrap();
        let back: CommandClassification = serde_json::from_str(&json).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn utoipa_schema_is_generated() {
        use utoipa::PartialSchema;
        let _ = ExecPreview::schema();
        let _ = ResolveExecData::schema();
        let _ = ExecResultPayload::schema();
        let _ = ExecPlan::schema();
        let _ = CommandClassification::schema();
    }
}
