//! Device Capability Protocol — the LCXBOX-internal contract for what an AI
//! caller may do to a remote device.
//!
//! This crate is **pure protocol**: wire types + the [`DeviceAgent`] trait,
//! with no platform implementation. It is consumed by the signaling facade,
//! the IPC layer (daemon ↔ worker), and the server-side orchestrator.
//!
//! Design invariants (frozen — a change here is breaking and must be
//! re-reviewed):
//!
//! - The protocol is **device-facing and client-agnostic**: it describes what
//!   can be done to a device, not which control end (browser / android / iOS /
//!   MCP client) issued the call.
//! - The **server is the source of truth** for every trusted field
//!   (`request_id`, `target`, `actor`, `scope`, `caller`, final `risk`,
//!   `approval_id`). A control end can never self-report them — the
//!   browser-facing request type ([`AgentRequestData`]) does not even expose
//!   those fields.
//! - The permission point of a read is **derived** from its input
//!   ([`OperationInput::capability`]) so the capability, collector dispatch,
//!   and audit can never disagree.
//!
//! All wire types derive `serde` (JSON, for the control-end signaling wire),
//! `wincode` (for the daemon ↔ worker IPC wire), and `utoipa::ToSchema` (for
//! OpenAPI).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

pub mod agent_event;
pub mod ai_agent;
pub mod application_launch;
pub mod audit;
pub mod authz;
pub mod background_input;
pub mod browser_control;
pub mod capability_grant;
pub mod capability_provider;
pub mod command_blocklist;
pub mod command_template;
pub mod communication;
pub mod computer_turn;
pub mod computer_use;
pub mod content_safety;
pub mod data_lineage;
pub mod desktop_assistance;
pub mod desktop_observation;
pub mod diagnose;
pub mod display;
pub mod document_conversion;
pub mod edge_exec;
pub mod evidence;
pub mod exec;
pub mod exec_lifecycle;
pub mod exec_policy;
pub mod exec_pty;
pub mod exec_pty_wire;
pub mod external_tools;
pub mod file_recovery;
pub mod native_diagnostic;
pub mod provenance;
pub mod remote_tool;
pub mod schedule;
pub mod service_status;
pub use service_status::{ServiceEntry, ServiceStatusOutput, ServiceStatusParams};
pub mod speech;
pub mod terminal_complete;
pub mod tool_names;
pub mod visual_evidence;

use crate::exec::{CommandClassification, ExecDecision, ExecEffect, ExecIoMode};

// ============================ Envelope ============================

/// Single envelope for every AI capability call. Structurally identical
/// across the local signaling and manager-relayed paths — only the outer
/// transport wrapper differs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct AgentEnvelope {
    /// Protocol version for consumer-side negotiation. Server-stamped.
    pub protocol_version: ProtocolVersion,
    /// Server-generated / server-validated. A control-end value is ignored.
    pub request_id: RequestId,
    /// Correlates all child calls of one AI task (multi-step diagnose).
    /// Server-owned.
    pub parent_task_id: Option<TaskId>,
    /// Routing target. **Server-resolved** (single machine: from the current
    /// connection/session; manager: from the authorized target device). Never
    /// self-reported by the control end.
    pub target: TargetRef,
    /// **Server-injected** from session/manager auth.
    pub actor: ActorRef,
    /// Caller (model) metadata — audit only, carries no authority, and is
    /// **server-injected** (the server-side orchestrator knows the real
    /// provider/model/adapter; never trusted from the control end).
    pub caller: CallerRef,
    /// **Server-computed** grant. `granted` / `mode` are authoritative from
    /// the policy engine.
    pub scope: AgentScope,
    pub operation: AgentOperation,
    pub audit: AuditMeta,
}

/// Structurally read-only form used by the remote-tool and daemon→worker
/// capability lanes. Unlike [`AgentEnvelope`], it cannot represent
/// [`OperationInput::Exec`] or any sealed Computer Use mutation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ReadonlyAgentEnvelope {
    pub protocol_version: ProtocolVersion,
    pub request_id: RequestId,
    pub parent_task_id: Option<TaskId>,
    pub target: TargetRef,
    pub actor: ActorRef,
    pub caller: CallerRef,
    pub scope: AgentScope,
    pub operation: ReadonlyAgentOperation,
    pub audit: AuditMeta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ReadonlyAgentOperation {
    pub risk_hint: Option<RiskLevel>,
    pub input: ReadContextInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MutationInReadonlyLane;

impl std::fmt::Display for MutationInReadonlyLane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mutation cannot enter the read-only agent capability lane")
    }
}

impl std::error::Error for MutationInReadonlyLane {}

impl TryFrom<AgentEnvelope> for ReadonlyAgentEnvelope {
    type Error = MutationInReadonlyLane;

    fn try_from(envelope: AgentEnvelope) -> Result<Self, Self::Error> {
        let OperationInput::ReadContext(input) = envelope.operation.input else {
            return Err(MutationInReadonlyLane);
        };
        Ok(Self {
            protocol_version: envelope.protocol_version,
            request_id: envelope.request_id,
            parent_task_id: envelope.parent_task_id,
            target: envelope.target,
            actor: envelope.actor,
            caller: envelope.caller,
            scope: envelope.scope,
            operation: ReadonlyAgentOperation {
                risk_hint: envelope.operation.risk_hint,
                input,
            },
            audit: envelope.audit,
        })
    }
}

impl From<ReadonlyAgentEnvelope> for AgentEnvelope {
    fn from(envelope: ReadonlyAgentEnvelope) -> Self {
        Self {
            protocol_version: envelope.protocol_version,
            request_id: envelope.request_id,
            parent_task_id: envelope.parent_task_id,
            target: envelope.target,
            actor: envelope.actor,
            caller: envelope.caller,
            scope: envelope.scope,
            operation: AgentOperation {
                risk_hint: envelope.operation.risk_hint,
                input: OperationInput::ReadContext(envelope.operation.input),
            },
            audit: envelope.audit,
        }
    }
}

/// `"0.2"`-style protocol tag. Newtype so negotiation logic has a type to
/// hang on; serializes transparently as the inner string.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(transparent)]
pub struct ProtocolVersion(pub String);

/// Current protocol version this build speaks.
pub const PROTOCOL_VERSION: &str = "0.2";

impl Default for ProtocolVersion {
    fn default() -> Self {
        Self(PROTOCOL_VERSION.to_string())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(transparent)]
pub struct RequestId(pub String);

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(transparent)]
pub struct TaskId(pub String);

/// Which device/session/worker this call lands on. `session_id` / `worker_id`
/// are `None` on paths where resolution happens later.
#[derive(
    Debug,
    Clone,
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
pub struct TargetRef {
    pub device_id: String,
    pub session_id: Option<String>,
    pub worker_id: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ActorRef {
    pub actor_type: ActorType,
    pub actor_id: String,
}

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
pub enum ActorType {
    User,
    Service,
    System,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CallerRef {
    pub caller_type: CallerType,
    pub model_provider: Option<String>,
    pub model_name: Option<String>,
    pub adapter: Option<String>,
}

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
pub enum CallerType {
    AiModel,
    Human,
    McpClient,
}

/// Audit metadata that travels with the call. `policy_name` is intentionally
/// **not** here — its single source of truth is [`AgentScope::policy_name`].
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct AuditMeta {
    /// Must originate from the LCXBOX confirmation flow; model-supplied values
    /// are rejected.
    pub approval_id: Option<String>,
    /// Free-text "why" from the control end; flows into the audit event.
    pub reason: Option<String>,
}

// ============================ Scope ============================

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct AgentScope {
    pub granted: Vec<Capability>,
    /// RFC3339 timestamp; kept as `String` so this crate stays free of a
    /// `chrono` dependency.
    pub expires_at: Option<String>,
    pub policy_name: Option<String>,
}

/// Risk ordering is monotone in declaration order (`Low < … < Blocked`), so
/// the policy engine can express "require confirmation at or above threshold"
/// with a plain comparison.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
    Blocked,
}

// ============================ Capability ============================

/// Dotted capability name. A closed enum so scope/audit matching is
/// exhaustive and typo-proof; serde uses the dotted string form on the wire.
///
/// This type only ever crosses the version-locked daemon ↔ worker IPC (inside
/// [`AgentEnvelope`]) and the server-side audit string column — it is not part
/// of the control-end request wire (that carries [`OperationInput`], from
/// which the capability is derived). So the closed-set representation is safe
/// across version skew. `shell.plan` is intentionally absent (it is an
/// orchestrator-layer concern, recorded in audit as a free-form string).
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
pub enum Capability {
    #[serde(rename = "system.read.info")]
    SystemReadInfo,
    #[serde(rename = "system.list.processes")]
    SystemListProcesses,
    #[serde(rename = "system.list.network_ports")]
    SystemListNetworkPorts,
    #[serde(rename = "system.list.services")]
    SystemListServices,
    #[serde(rename = "system.list.containers")]
    SystemListContainers,
    #[serde(rename = "system.inspect.container")]
    SystemInspectContainer,
    #[serde(rename = "system.read.container_logs")]
    SystemReadContainerLogs,
    #[serde(rename = "desktop.capture.screen")]
    DesktopCaptureScreen,
    #[serde(rename = "desktop.inspect.session")]
    DesktopInspectSession,
    #[serde(rename = "desktop.inspect.ui")]
    DesktopInspectUi,
    #[serde(rename = "spreadsheet.inspect.cell")]
    SpreadsheetInspectCell,
    #[serde(rename = "spreadsheet.update.copy.confirmed")]
    SpreadsheetUpdateCopyConfirmed,
    #[serde(rename = "document.inspect.file")]
    DocumentInspectFile,
    #[serde(rename = "document.replace.copy_body.confirmed")]
    DocumentReplaceCopyBodyConfirmed,
    #[serde(rename = "presentation.inspect.file")]
    PresentationInspectFile,
    #[serde(rename = "presentation.update.copy.confirmed")]
    PresentationUpdateCopyConfirmed,
    #[serde(rename = "spreadsheet.inspect.live")]
    SpreadsheetInspectLive,
    #[serde(rename = "document.inspect.live")]
    DocumentInspectLive,
    #[serde(rename = "presentation.inspect.live")]
    PresentationInspectLive,
    #[serde(rename = "file.list")]
    FileList,
    #[serde(rename = "file.read.text")]
    FileReadText,
    #[serde(rename = "spreadsheet.inspect.files")]
    SpreadsheetInspectFiles,
    #[serde(rename = "spreadsheet.preview.merge")]
    SpreadsheetPreviewMerge,
    /// Create a new XLSX copy (plain data or with one formula cell accepted by
    /// the frozen pure-local formula AST policy). This is batch file generation,
    /// not Excel Live mutation.
    #[serde(rename = "spreadsheet.create.file.confirmed")]
    SpreadsheetCreateFileConfirmed,
    #[serde(rename = "document.create.report.confirmed")]
    DocumentCreateReportConfirmed,
    /// Fetch one exact public HTTPS URL supplied verbatim by the owner. The
    /// central provider applies strict connect-time SSRF checks and bounded
    /// content extraction; this capability never reaches the device edge.
    #[serde(rename = "web.fetch.page")]
    WebFetchPage,
    /// Search public Web metadata through one server-owned, bounded connector.
    /// The query is an external data egress and therefore needs an explicit
    /// exact-input ExportData grant before the central provider can run.
    #[serde(rename = "web.search")]
    WebSearch,
    #[serde(rename = "terminal.read.output")]
    TerminalReadOutput,
    /// Central-only validation/display of an inert typed action proposal. This
    /// capability never authorizes a device read or mutation transport.
    #[serde(rename = "desktop.preview.action")]
    DesktopPreviewAction,
    // Execute capabilities are reserved; their wire shape is frozen.
    #[serde(rename = "command.run.readonly")]
    CommandRunReadonly,
    #[serde(rename = "command.run.confirmed")]
    CommandRunConfirmed,
    #[serde(rename = "desktop.run.ui_actions.confirmed")]
    DesktopRunUiActionsConfirmed,
    #[serde(rename = "desktop.send.background_input.confirmed")]
    DesktopSendBackgroundInputConfirmed,
    #[serde(rename = "desktop.send.raw_input.confirmed")]
    DesktopSendRawInputConfirmed,
    #[serde(rename = "spreadsheet.update.live.confirmed")]
    SpreadsheetUpdateLiveConfirmed,
    #[serde(rename = "document.replace.live_body.confirmed")]
    DocumentReplaceLiveBodyConfirmed,
    #[serde(rename = "presentation.update.live.confirmed")]
    PresentationUpdateLiveConfirmed,
    #[serde(rename = "file.update.text.confirmed")]
    FileUpdateTextConfirmed,
    #[serde(rename = "file.copy.confirmed")]
    FileCopyConfirmed,
    #[serde(rename = "file.create.text.confirmed")]
    FileCreateTextConfirmed,
    #[serde(rename = "directory.create.confirmed")]
    DirectoryCreateConfirmed,
    #[serde(rename = "draft.create.local.confirmed")]
    DraftCreateLocalConfirmed,
    /// Open the Windows Outlook (new) compose surface with bounded, plain-text
    /// fields and stop for manual review. This may create a cloud-synchronised
    /// draft, but never carries send authority.
    #[serde(rename = "draft.prepare.email.confirmed")]
    DraftPrepareEmailConfirmed,
    /// Read a bounded semantic projection from one browser page already bound
    /// to the current device, OS session, profile and connection revision.
    #[serde(rename = "browser.observe")]
    BrowserObserve,
    /// Open or navigate one browser page to an exact canonical target.
    #[serde(rename = "browser.navigate.confirmed")]
    BrowserNavigateConfirmed,
    /// Generic browser form input, file upload, or activation.
    #[serde(rename = "browser.input.confirmed")]
    BrowserInputConfirmed,
    #[serde(rename = "file.delete.text.confirmed")]
    FileDeleteTextConfirmed,
    /// Control one complete authorized Wayland output, never an application scope.
    #[serde(rename = "desktop.send.output_input.confirmed")]
    DesktopSendOutputInputConfirmed,
    #[serde(rename = "app.list")]
    AppList,
    #[serde(rename = "app.launch.confirmed")]
    AppLaunchConfirmed,
    #[serde(rename = "document.preview")]
    DocumentPreview,
    #[serde(rename = "document.convert.confirmed")]
    DocumentConvertConfirmed,
    #[serde(rename = "skill.materialize.bundle.confirmed")]
    SkillMaterializeBundleConfirmed,
}

// ============================ Operation ============================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct AgentOperation {
    /// Client-suggested risk; **non-authoritative**. The server re-classifies.
    pub risk_hint: Option<RiskLevel>,
    pub input: OperationInput,
}

/// Tagged union of per-capability inputs. Adding a variant is additive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum OperationInput {
    ReadContext(ReadContextInput),
    /// Rejected by raw agent-request routing; confirmed execution uses its
    /// dedicated preview and approval flow.
    Exec(ExecInput),
}

// Wire enum: variants stay inline so serde, wincode and OpenAPI shapes are unchanged.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub enum OperationOutput {
    ReadContext(ReadContextOutput),
    Exec(ExecOutput),
}

impl OperationInput {
    /// Single source of truth for the permission point of **reads**. The
    /// server matches the returned capability against `scope.granted` and
    /// stamps the audit `capability` — there is no separate client-supplied
    /// field that could drift from the input.
    ///
    /// Returns `Option` because exec's required capability is **not derivable
    /// from the input alone**: the `command.run.readonly` vs
    /// `command.run.confirmed` split is the output of server-side risk
    /// classification, not a wire choice. Hard-coding a value here would break
    /// authz (always returning `CommandRunConfirmed` would reject a user who
    /// only holds `command.run.readonly` before the server could classify the
    /// command). Therefore `Exec` returns `None`; callers must use
    /// `required_capability(classification)` after classification.
    pub fn capability(&self) -> Option<Capability> {
        match self {
            OperationInput::ReadContext(rc) => Some(match &rc.kind {
                ContextKind::SystemInfo(_) => Capability::SystemReadInfo,
                ContextKind::ProcessList(_) => Capability::SystemListProcesses,
                ContextKind::NetworkPorts(_) => Capability::SystemListNetworkPorts,
                ContextKind::ServiceStatus(_) => Capability::SystemListServices,
                ContextKind::ContainerList(_) => Capability::SystemListContainers,
                ContextKind::ContainerInspect(_) => Capability::SystemInspectContainer,
                ContextKind::ContainerLogs(_) => Capability::SystemReadContainerLogs,
                ContextKind::ScreenCaptureCurrent(_) => Capability::DesktopCaptureScreen,
                ContextKind::DesktopSessionInspect(_) => Capability::DesktopInspectSession,
                ContextKind::DesktopUiInspect(_) => Capability::DesktopInspectUi,
                ContextKind::SpreadsheetLiveInspect(_) => Capability::SpreadsheetInspectLive,
                ContextKind::SpreadsheetCopyInspect(_) => Capability::SpreadsheetInspectCell,
                ContextKind::DocumentCopyInspect(_) => Capability::DocumentInspectFile,
                ContextKind::DocumentLiveInspect(_) => Capability::DocumentInspectLive,
                ContextKind::PresentationCopyInspect(_) => Capability::PresentationInspectFile,
                ContextKind::PresentationLiveInspect(_) => Capability::PresentationInspectLive,
                ContextKind::FileMetadataInspect(_) => Capability::FileList,
                ContextKind::FileDirectoryResolve(_) => Capability::FileList,
                ContextKind::FileContentRead(_) => Capability::FileReadText,
                ContextKind::SpreadsheetFileInspect(_) => Capability::SpreadsheetInspectFiles,
                ContextKind::SpreadsheetMergePreview(_) => Capability::SpreadsheetPreviewMerge,
                ContextKind::TerminalOutputInspect(_) | ContextKind::TerminalOutputSelection(_) => {
                    Capability::TerminalReadOutput
                }
                ContextKind::ApplicationList(_) => Capability::AppList,
                ContextKind::ApplicationLaunchResolve(_) => Capability::AppList,
                ContextKind::DocumentPreview(_) | ContextKind::DocumentPreviewPage(_) => {
                    Capability::DocumentPreview
                }
                ContextKind::FileContentSearch(_) => Capability::FileReadText,
            }),
            OperationInput::Exec(_) => None,
        }
    }

    /// Exec capability mapping. The `command.run.readonly` vs
    /// `command.run.confirmed` split is **not** derivable from the wire input —
    /// it is the output of server-side risk classification — so it is resolved
    /// here from a [`CommandClassification`] instead.
    ///
    /// This is an **associated function**, not a `self` method: the classified
    /// effect, not the raw `ExecInput`, decides the capability. It is called
    /// **only inside the daemon confirm flow** (never fed back into the raw
    /// read-only [`OperationInput::capability`] gate). Returns `None` when the
    /// command is not executable through the AI path (blocked / off-template),
    /// which carries no executable capability.
    pub fn required_capability(classification: &CommandClassification) -> Option<Capability> {
        match (classification.decision, classification.effect) {
            (ExecDecision::ConfirmRequired, Some(ExecEffect::ReadOnly)) => {
                Some(Capability::CommandRunReadonly)
            }
            (ExecDecision::ConfirmRequired, Some(ExecEffect::Mutating)) => {
                Some(Capability::CommandRunConfirmed)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ReadContextInput {
    pub kind: ContextKind,
}

/// One read kind + its per-kind params. The [`Capability`] enum names the
/// permission point; this enum carries the query shape. Per-kind param/output
/// fields are additive (new optional fields do not break the skeleton).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum ContextKind {
    SystemInfo(SystemInfoParams),
    ProcessList(ProcessListParams),
    NetworkPorts(NetworkPortsParams),
    ServiceStatus(ServiceStatusParams),
    ContainerList(ContainerListParams),
    ContainerInspect(ContainerInspectParams),
    ContainerLogs(ContainerLogsParams),
    ScreenCaptureCurrent(ScreenCaptureParams),
    DesktopSessionInspect(computer_use::DesktopSessionInspectParams),
    DesktopUiInspect(computer_use::UiInspectParams),
    SpreadsheetLiveInspect(computer_use::LiveDocumentInspectParams),
    DocumentLiveInspect(computer_use::LiveDocumentInspectParams),
    DocumentCopyInspect(computer_use::DocumentFileInspectParams),
    PresentationLiveInspect(computer_use::LiveDocumentInspectParams),
    PresentationCopyInspect(computer_use::DocumentFileInspectParams),
    FileMetadataInspect(computer_use::FileMetadataInspectParams),
    FileDirectoryResolve(computer_use::FileDirectoryResolveParams),
    FileContentRead(computer_use::FileContentReadParams),
    SpreadsheetFileInspect(computer_use::SpreadsheetFileInspectParams),
    SpreadsheetMergePreview(computer_use::SpreadsheetMergePreviewParams),
    TerminalOutputInspect(computer_use::TerminalOutputInspectParams),
    // Append only: preserve all previous wincode discriminants.
    SpreadsheetCopyInspect(computer_use::SpreadsheetCopyInspectParams),
    ApplicationList(application_launch::ListApplicationsRequest),
    ApplicationLaunchResolve(application_launch::LaunchApplicationRequest),
    DocumentPreview(document_conversion::DocumentPreviewParams),
    DocumentPreviewPage(document_conversion::DocumentPreviewPageParams),
    FileContentSearch(computer_use::FileContentSearchParams),
    TerminalOutputSelection(computer_use::TerminalOutputSelection),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub enum ReadContextOutput {
    SystemInfo(SystemInfoOutput),
    ProcessList(ProcessListOutput),
    NetworkPorts(NetworkPortsOutput),
    ServiceStatus(ServiceStatusOutput),
    ContainerList(ContainerListOutput),
    ContainerInspect(ContainerInspectOutput),
    ContainerLogs(ContainerLogsOutput),
    ScreenCaptureCurrent(ScreenCaptureOutput),
    DesktopSessionInspect(computer_use::DesktopSessionInspectOutput),
    DesktopUiInspect(computer_use::UiInspectOutput),
    DesktopUiWaitUnmatched(computer_use::UiWaitReport),
    SpreadsheetLiveInspect(computer_use::LiveDocumentInspectOutput),
    DocumentLiveInspect(computer_use::LiveDocumentInspectOutput),
    SpreadsheetCopyInspect(computer_use::LiveDocumentInspectOutput),
    DocumentCopyInspect(computer_use::LiveDocumentInspectOutput),
    PresentationCopyInspect(computer_use::LiveDocumentInspectOutput),
    PresentationLiveInspect(computer_use::LiveDocumentInspectOutput),
    FileMetadataInspect(computer_use::FileMetadataInspectOutput),
    FileDirectoryResolve(computer_use::FileDirectoryResolveOutput),
    FileContentRead(computer_use::FileContentReadOutput),
    SpreadsheetFileInspect(computer_use::SpreadsheetFileInspectOutput),
    SpreadsheetMergePreview(computer_use::SpreadsheetMergePreviewOutput),
    TerminalOutputInspect(computer_use::TerminalOutputInspectOutput),
    ApplicationList(application_launch::ApplicationCatalogPage),
    ApplicationLaunchResolve(application_launch::LaunchPreflightReceipt),
    DocumentPreview(document_conversion::DocumentPreviewOutput),
    DocumentPreviewPage(document_conversion::DocumentPreviewPageOutput),
    FileContentSearch(computer_use::FileContentSearchOutput),
    TerminalOutputSelected(String),
}

// -------- read params (fields are additive) --------

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SystemInfoParams {
    #[serde(default)]
    pub include_hardware: bool,
    #[serde(default)]
    pub include_network_summary: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ProcessListParams {
    /// Explicit opt-in to bounded enumeration when no selection is supplied.
    #[serde(default)]
    pub allow_unfiltered: bool,
    /// Single process-name pattern.
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default = "crate::default_regex")]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub include_details: bool,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub sort: ProcessSort,
    #[serde(default)]
    pub include_command_line: bool,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProcessSort {
    #[default]
    CpuDesc,
    MemoryDesc,
    Pid,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct NetworkPortsParams {
    /// Filter to a single transport; `None` returns both.
    pub protocol: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerListParams {}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerInspectParams {
    pub container_id: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerLogsParams {
    pub container_id: String,
    pub since_minutes: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ScreenCaptureParams {
    /// Opaque ID from desktop inspection; `None` selects only a sole attached display.
    pub display: Option<String>,
    /// Exact edge-issued window reference selected under capture authorization. Model-authored
    /// window handles, titles, process ids and coordinates are never accepted.
    #[serde(default)]
    pub window: Option<computer_use::ObjectRef>,
}

// -------- read outputs (carry the frozen `truncated` / `redactions`) --------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct SystemInfoOutput {
    pub hostname: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub uptime_seconds: u64,
    pub cpu: CpuInfo,
    pub memory: MemoryInfo,
    pub disks: Vec<DiskInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct CpuInfo {
    pub usage_percent: f32,
    pub logical_cores: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub used_bytes: u64,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DiskInfo {
    pub mount: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ProcessListOutput {
    pub processes: Vec<ProcessEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    pub user: Option<String>,
    #[serde(default)]
    pub command_line_redacted: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct NetworkPortsOutput {
    pub ports: Vec<PortEntry>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct PortEntry {
    pub protocol: String,
    pub local_address: String,
    pub local_port: u16,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerListOutput {
    pub containers: Vec<ContainerSummary>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerSummary {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerInspectOutput {
    pub container_id: String,
    /// Raw inspect document as a JSON string. Kept as `String` (not
    /// `serde_json::Value`) so the IPC `wincode` wire stays a plain byte
    /// buffer. May contain secrets, hence `redactions`.
    pub details_json: String,
    #[serde(default)]
    pub redactions: Vec<String>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ContainerLogsOutput {
    pub lines: Vec<String>,
    #[serde(default)]
    pub redactions: Vec<String>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ScreenCaptureOutput {
    /// Explicit observation provenance; receipt age is not source-render age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_observation: Option<ScreenFrameObservation>,
    /// Opaque display reference returned by the edge capture backend.
    /// Raw-input fallback must also match the current owner-selected display.
    pub display: String,
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    /// Physical display DPI observed with this frame. A raw-input action must
    /// present the same values and the edge rechecks them before injection.
    pub dpi_x: u32,
    pub dpi_y: u32,
    /// Present only when the edge captured the exact owner-attached window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<computer_use::ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_geometry: Option<background_input::WindowInputGeometry>,
    /// Encoded image bytes (per `format`). Truncated outputs set `truncated`.
    pub image: Vec<u8>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ScreenFrameObservation {
    /// Device-issued identity of this observation, not a model-selected label.
    pub observation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_reference: Option<computer_use::ObjectRef>,
    pub stream_generation: u64,
    pub received_at_unix_ms: u64,
    pub receipt_age_ms: u64,
    /// Optional producer presentation timestamp; its clock domain is not Unix time.
    /// Presence alone does not prove render time or current pixel freshness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp_ns: Option<u64>,
    pub freshness: ScreenFrameFreshness,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ScreenFrameFreshness {
    Fresh,
    LatestObserved,
    UnchangedVerified,
}

// -------- exec request shape --------

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ExecInput {
    pub target: ExecTarget,
    pub command: String,
    pub cwd: Option<String>,
    pub io_mode: ExecIoMode,
    pub timeout_ms: u32,
    pub max_stdout_bytes: u32,
    pub max_stderr_bytes: u32,
    /// Server-derived snapshot roots of a mutating AI command, copied into the
    /// classified draft. Only the trusted central sets them; every non-AI
    /// execution path keeps this empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_roots: Vec<exec::ExecSnapshotRoot>,
    /// Server-resolved execution mode of an AI command, copied into the
    /// classified draft and fingerprinted. Every non-AI execution path sets
    /// [`exec::ExecSandboxMode::Unrestricted`] explicitly; there is no
    /// default.
    pub sandbox_mode: exec::ExecSandboxMode,
    /// Run mode of an AI command, copied into the classified draft and
    /// fingerprinted. Every non-AI path runs in the foreground, which is also
    /// what an input without the field means.
    #[serde(default)]
    pub run_mode: exec::ExecRunMode,
}

/// Open-ended exec target. `Shell` carries shell commands; `Domain` reserves
/// domain-specific tools without requiring a wire-shape break.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecTarget {
    Shell { shell: String },
    Domain { tool: String, args: Vec<String> },
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ExecOutput {
    pub started: bool,
    pub exit_code: Option<i32>,
    pub termination_signal: Option<i32>,
    pub failure: Option<AgentError>,
    pub diagnostics: Vec<native_diagnostic::NativeDiagnostic>,
    pub streams: ExecOutputStreams,
    pub duration_ms: u32,
    #[serde(default)]
    pub redactions: Vec<String>,
    /// Files the command changed under its snapshot roots. Absent when the
    /// plan has no roots or the command never reached the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_changes: Option<exec::ExecFileChanges>,
}

impl ExecOutput {
    /// Check the change report against the sealed plan's snapshot roots. A
    /// plan without roots must not report changes.
    pub fn validate_file_changes(
        &self,
        plan_roots: &[exec::ExecSnapshotRoot],
    ) -> Result<(), &'static str> {
        match &self.file_changes {
            None => Ok(()),
            Some(_) if plan_roots.is_empty() => {
                Err("a command without snapshot roots reported file changes")
            }
            Some(changes) => changes.validate_for(plan_roots),
        }
    }

    pub fn outcome_unknown(&self) -> bool {
        self.started
            && ((self.exit_code.is_none()
                && self.termination_signal.is_none()
                && !self.diagnostics.iter().any(|d| d.domain == "posix_signal"))
                || self
                    .diagnostics
                    .iter()
                    .any(|d| d.stage == native_diagnostic::DiagnosticStage::ProcessCleanup))
    }
    pub fn succeeded(&self) -> bool {
        self.started
            && self.failure.is_none()
            && self.diagnostics.is_empty()
            && self.exit_code == Some(0)
            && self.termination_signal.is_none()
    }
    /// Content-free status for audit storage.
    pub fn audit_summary(&self) -> String {
        format!(
            "started={} exit={:?} signal={:?} failure={:?}",
            self.started,
            self.exit_code,
            self.termination_signal,
            self.failure.as_ref().map(|error| &error.kind)
        )
    }
    pub fn summary(&self) -> String {
        if let Some(error) = &self.failure {
            error.message.clone()
        } else if let Some(signal) = self.termination_signal {
            format!("Command terminated by signal {signal}")
        } else if let Some(code) = self.exit_code {
            format!("exit {code}")
        } else {
            "Command exit status unavailable".into()
        }
    }
}

/// Output shape follows the sealed I/O mode. A PTY has one combined terminal
/// byte stream; projecting it into stdout with an empty stderr would create a
/// false distinction and is intentionally not supported.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecOutputStreams {
    Split {
        stdout: String,
        stderr: String,
        stdout_truncated: bool,
        stderr_truncated: bool,
        /// Raw bytes the command wrote to each stream over its whole run,
        /// counted before redaction and truncation.
        stdout_total_bytes: u64,
        stderr_total_bytes: u64,
    },
    PtyCombined {
        terminal: String,
        truncated: bool,
    },
}

// ============================ Error ============================

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct AgentError {
    pub kind: AgentErrorKind,
    /// Human-readable. When `safe_for_model = false` the orchestrator must
    /// hand the model a generic message instead of this one, so policy detail
    /// does not leak into the prompt. The control-end UI always receives the
    /// full message (the `safe_for_model` gate is on the server → model edge,
    /// not the server → control-end edge).
    pub message: String,
    pub retryable: bool,
    pub safe_for_model: bool,
    /// Optional machine-readable business code (a `DeskErrorCode` value) so the
    /// control end can localize the error instead of showing the raw English
    /// `message`. `None` for errors without a dedicated code (the UI falls back
    /// to `message`). Optional on the wire so both roles — the manager and the
    /// open-source single-instance signal — interoperate unchanged; an older or
    /// code-less producer simply omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<i32>,
}

impl AgentError {
    /// Attach a machine-readable business code (a `DeskErrorCode` value) so the
    /// control end can localize the error. Chainable on any constructed error.
    pub fn with_error_code(mut self, code: i32) -> Self {
        self.error_code = Some(code);
        self
    }
}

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
pub enum AgentErrorKind {
    PermissionDenied,
    ApprovalRequired,
    RiskBlocked,
    UnsupportedCapability,
    UnsupportedPlatform,
    TargetOffline,
    SessionUnavailable,
    /// The host is already running as many commands as it permits, or (Windows
    /// command sandbox, diagnostic domain `exec_sandbox_preparing`) it is still
    /// preparing a write root in the background. Nothing ran, and the condition
    /// is transient — distinct from a refusal on policy grounds, which will not
    /// become permitted by waiting. Retry the same request later.
    HostAtCapacity,
    Timeout,
    /// The command was stopped on request and its process tree reclaimed. It did
    /// start, so this says nothing about how much of its effect landed before it
    /// was stopped — a mutating command cancelled mid-flight needs review, not a
    /// retry.
    Cancelled,
    OutputLimitExceeded,
    /// A conversation cannot store another attachment without evicting a
    /// currently protected goal dependency. The active goal must pause.
    AttachmentCapacity,
    InvalidInput,
    RedactionFailed,
    TransportError,
    /// A model-provider request failed transiently before a usable response.
    ModelUnavailable,
    /// The model provider rejected the request or its configuration.
    ModelRejected,
    /// A closed content-policy decision rejected the request or model turn.
    /// Waiting cannot make the same content permissible.
    ContentBlocked,
    /// The required content-safety service could not produce a trustworthy
    /// verdict. Protected manager surfaces fail closed and may retry.
    ContentSafetyUnavailable,
    Internal,
    /// The observed identity or content no longer matches the approved text mutation.
    VersionConflict,
}

// ============================ Wire (control end ↔ server) ============================

/// Browser-facing AI request body (control end → server). The control end can
/// only express the non-authoritative parts; the server assembles the full
/// [`AgentEnvelope`] by injecting target/actor/scope/caller/request_id. This
/// type structurally cannot carry a trusted field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AgentRequestData {
    pub operation: AgentOperation,
    /// Free-text "why"; flows into `AgentEnvelope.audit.reason`.
    pub reason: Option<String>,
}

/// Result of one capability call. Reused verbatim by the IPC layer so the
/// daemon ↔ worker reply and the control-end reply share one shape.
// Wire enum: variants stay inline so serde, wincode and OpenAPI shapes are unchanged.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(tag = "status", content = "data")]
pub enum AgentOutcome {
    Ok(OperationOutput),
    Err(AgentError),
}

// ============================ Trait ============================

/// Device-side capability surface. One async dispatch over [`AgentEnvelope`].
/// Implemented by DeskServer / SessionWorker for read context. Confirmed
/// execution uses its dedicated preview and approval flow.
///
/// `#[async_trait]` (boxed future) is used deliberately instead of RPITIT: the
/// server-side orchestrator/router needs `Arc<dyn DeviceAgent>` (a registry of
/// per-target agents, a policy/audit decorator wrapping the inner agent) and
/// tests need a mock impl — all of which require object-safety. RPITIT
/// (`-> impl Future`) is not object-safe. This is a low-frequency
/// control-plane call, so the boxed-future allocation is acceptable.
#[async_trait::async_trait]
pub trait DeviceAgent: Send + Sync {
    async fn invoke(&self, envelope: AgentEnvelope) -> Result<OperationOutput, AgentError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use wincode::config::{Configuration, PREALLOCATION_SIZE_LIMIT_DISABLED};

    fn unbounded_config() -> Configuration<true, PREALLOCATION_SIZE_LIMIT_DISABLED> {
        Configuration::new()
    }

    fn sample_envelope(input: OperationInput) -> AgentEnvelope {
        AgentEnvelope {
            protocol_version: ProtocolVersion::default(),
            request_id: RequestId("req_1".into()),
            parent_task_id: Some(TaskId("task_1".into())),
            target: TargetRef {
                device_id: "dev_1".into(),
                session_id: Some("sess_1".into()),
                worker_id: None,
            },
            actor: ActorRef {
                actor_type: ActorType::User,
                actor_id: "user_1".into(),
            },
            caller: CallerRef {
                caller_type: CallerType::AiModel,
                model_provider: Some("example".into()),
                model_name: Some("example-model".into()),
                adapter: Some("lcxbox-openai-tools".into()),
            },
            scope: AgentScope {
                granted: vec![Capability::SystemListProcesses, Capability::SystemReadInfo],
                expires_at: Some("2026-06-12T18:00:00Z".into()),
                policy_name: Some("policy_default".into()),
            },
            operation: AgentOperation {
                risk_hint: Some(RiskLevel::Low),
                input,
            },
            audit: AuditMeta {
                approval_id: None,
                reason: Some("AI Diagnose requested by user".into()),
            },
        }
    }

    #[test]
    fn envelope_json_round_trips() {
        let env = sample_envelope(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::ProcessList(ProcessListParams {
                allow_unfiltered: false,
                query: None,
                regex: true,
                case_sensitive: false,
                include_details: false,
                limit: 50,
                sort: ProcessSort::CpuDesc,
                include_command_line: false,
            }),
        }));
        let json = serde_json::to_string(&env).expect("encode");
        let back: AgentEnvelope = serde_json::from_str(&json).expect("decode");
        assert_eq!(env, back);
    }

    #[test]
    fn envelope_wincode_round_trips() {
        let config = unbounded_config();
        let env = sample_envelope(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::SystemInfo(SystemInfoParams {
                include_hardware: true,
                include_network_summary: true,
            }),
        }));
        let bytes = wincode::config::serialize(&env, config).expect("encode");
        let back: AgentEnvelope = wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(env, back);
    }

    #[test]
    fn request_data_omits_trusted_fields_and_round_trips() {
        // The control-end request body has no target/actor/scope/caller/
        // request_id field to set — the JSON only carries operation + reason.
        let req = AgentRequestData {
            operation: AgentOperation {
                risk_hint: None,
                input: OperationInput::ReadContext(ReadContextInput {
                    kind: ContextKind::NetworkPorts(NetworkPortsParams { protocol: None }),
                }),
            },
            reason: Some("why".into()),
        };
        let json = serde_json::to_string(&req).expect("encode");
        assert!(!json.contains("\"actor\""));
        assert!(!json.contains("\"scope\""));
        assert!(!json.contains("\"target\""));
        assert!(!json.contains("\"caller\""));
        let back: AgentRequestData = serde_json::from_str(&json).expect("decode");
        assert_eq!(req, back);
    }

    #[test]
    fn outcome_round_trips_both_arms() {
        let config = unbounded_config();
        for outcome in [
            AgentOutcome::Ok(OperationOutput::ReadContext(
                ReadContextOutput::ContainerList(ContainerListOutput {
                    containers: vec![ContainerSummary {
                        id: "abc".into(),
                        name: "web".into(),
                        image: "nginx".into(),
                        state: "running".into(),
                    }],
                    truncated: false,
                }),
            )),
            AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::UnsupportedCapability,
                message: "not supported".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        ] {
            let json = serde_json::to_string(&outcome).expect("json encode");
            let back: AgentOutcome = serde_json::from_str(&json).expect("json decode");
            assert_eq!(outcome, back);

            let bytes = wincode::config::serialize(&outcome, config).expect("wincode encode");
            let back2: AgentOutcome =
                wincode::config::deserialize(&bytes, config).expect("wincode decode");
            assert_eq!(outcome, back2);
        }
    }

    /// `error_code` round-trips through JSON and wincode when set, is omitted from
    /// JSON when `None` (`skip_serializing_if`), and decodes to `None` when absent
    /// (`serde(default)`) — the compatibility contract that lets a code-less or
    /// older producer interoperate with a code-aware consumer.
    #[test]
    fn agent_error_code_round_trips_and_json_defaults() {
        let config = unbounded_config();
        let coded = AgentOutcome::Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "not configured".into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(51),
        });

        // JSON + wincode both preserve the code.
        let json = serde_json::to_string(&coded).expect("json encode");
        assert!(json.contains("\"error_code\":51"));
        let back: AgentOutcome = serde_json::from_str(&json).expect("json decode");
        assert_eq!(coded, back);
        let bytes = wincode::config::serialize(&coded, config).expect("wincode encode");
        let back2: AgentOutcome =
            wincode::config::deserialize(&bytes, config).expect("wincode decode");
        assert_eq!(coded, back2);

        // `None` is omitted from JSON, and an absent field decodes back to `None`.
        let codeless = AgentError {
            kind: AgentErrorKind::UnsupportedCapability,
            message: "x".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        };
        let j = serde_json::to_string(&codeless).expect("encode");
        assert!(!j.contains("error_code"), "None must be omitted: {j}");
        let decoded: AgentError = serde_json::from_str(
            r#"{"kind":"internal","message":"m","retryable":false,"safe_for_model":true}"#,
        )
        .expect("decode without error_code");
        assert_eq!(decoded.error_code, None);
    }

    #[test]
    fn capability_serializes_to_dotted_names() {
        // Pin the dotted wire form so a future rename is caught.
        assert_eq!(
            serde_json::to_string(&Capability::SystemListProcesses).unwrap(),
            "\"system.list.processes\""
        );
        assert_eq!(
            serde_json::to_string(&Capability::DesktopCaptureScreen).unwrap(),
            "\"desktop.capture.screen\""
        );
        assert_eq!(
            serde_json::to_string(&Capability::CommandRunConfirmed).unwrap(),
            "\"command.run.confirmed\""
        );
        assert_eq!(
            serde_json::to_string(&Capability::DirectoryCreateConfirmed).unwrap(),
            "\"directory.create.confirmed\""
        );
    }

    #[test]
    fn capability_wire_names_are_unique_and_match_audit_names() {
        let all = [
            Capability::SystemReadInfo,
            Capability::SystemListProcesses,
            Capability::SystemListNetworkPorts,
            Capability::SystemListServices,
            Capability::SystemListContainers,
            Capability::SystemInspectContainer,
            Capability::SystemReadContainerLogs,
            Capability::DesktopCaptureScreen,
            Capability::DesktopInspectSession,
            Capability::DesktopInspectUi,
            Capability::SpreadsheetInspectCell,
            Capability::SpreadsheetUpdateCopyConfirmed,
            Capability::DocumentInspectFile,
            Capability::DocumentReplaceCopyBodyConfirmed,
            Capability::PresentationInspectFile,
            Capability::PresentationUpdateCopyConfirmed,
            Capability::SpreadsheetInspectLive,
            Capability::DocumentInspectLive,
            Capability::PresentationInspectLive,
            Capability::FileList,
            Capability::FileReadText,
            Capability::SpreadsheetInspectFiles,
            Capability::SpreadsheetPreviewMerge,
            Capability::SpreadsheetCreateFileConfirmed,
            Capability::DocumentCreateReportConfirmed,
            Capability::WebFetchPage,
            Capability::WebSearch,
            Capability::TerminalReadOutput,
            Capability::DesktopPreviewAction,
            Capability::CommandRunReadonly,
            Capability::CommandRunConfirmed,
            Capability::DesktopRunUiActionsConfirmed,
            Capability::DesktopSendBackgroundInputConfirmed,
            Capability::DesktopSendRawInputConfirmed,
            Capability::SpreadsheetUpdateLiveConfirmed,
            Capability::DocumentReplaceLiveBodyConfirmed,
            Capability::PresentationUpdateLiveConfirmed,
            Capability::FileUpdateTextConfirmed,
            Capability::FileCopyConfirmed,
            Capability::FileCreateTextConfirmed,
            Capability::DirectoryCreateConfirmed,
            Capability::DraftCreateLocalConfirmed,
            Capability::DraftPrepareEmailConfirmed,
            Capability::BrowserObserve,
            Capability::BrowserNavigateConfirmed,
            Capability::BrowserInputConfirmed,
            Capability::FileDeleteTextConfirmed,
            Capability::DesktopSendOutputInputConfirmed,
            Capability::AppList,
            Capability::AppLaunchConfirmed,
            Capability::DocumentPreview,
            Capability::DocumentConvertConfirmed,
            Capability::SkillMaterializeBundleConfirmed,
        ];
        assert_eq!(all.len(), 53);
        let mut seen = std::collections::BTreeSet::new();
        for cap in all {
            let wire = serde_json::to_value(cap).unwrap();
            let wire_str = wire.as_str().unwrap();
            assert_eq!(wire_str, cap.as_str(), "mismatch for {cap:?}");
            assert!(
                seen.insert(wire_str.to_owned()),
                "duplicate capability wire name: {wire_str}"
            );
        }
    }

    #[test]
    fn capability_derivation_covers_every_read_kind() {
        let cases = [
            (
                ContextKind::SystemInfo(SystemInfoParams::default()),
                Capability::SystemReadInfo,
            ),
            (
                ContextKind::ProcessList(ProcessListParams::default()),
                Capability::SystemListProcesses,
            ),
            (
                ContextKind::NetworkPorts(NetworkPortsParams::default()),
                Capability::SystemListNetworkPorts,
            ),
            (
                ContextKind::ServiceStatus(ServiceStatusParams::default()),
                Capability::SystemListServices,
            ),
            (
                ContextKind::ContainerList(ContainerListParams::default()),
                Capability::SystemListContainers,
            ),
            (
                ContextKind::ContainerInspect(ContainerInspectParams::default()),
                Capability::SystemInspectContainer,
            ),
            (
                ContextKind::ContainerLogs(ContainerLogsParams::default()),
                Capability::SystemReadContainerLogs,
            ),
            (
                ContextKind::ScreenCaptureCurrent(ScreenCaptureParams::default()),
                Capability::DesktopCaptureScreen,
            ),
            (
                ContextKind::DesktopSessionInspect(computer_use::DesktopSessionInspectParams {
                    include_active_application: true,
                }),
                Capability::DesktopInspectSession,
            ),
            (
                ContextKind::DesktopUiInspect(computer_use::UiInspectParams {
                    retirement_candidates: vec![],
                    wait: None,
                    allow_unfiltered: false,
                    overview: false,
                    query: None,
                    element_only: false,
                    scope: Default::default(),
                    focused_only: false,
                    root: None,
                    max_depth: 8,
                    max_nodes: 256,
                    max_bytes: 65_536,
                }),
                Capability::DesktopInspectUi,
            ),
            (
                ContextKind::FileMetadataInspect(computer_use::FileMetadataInspectParams {
                    roots: vec![],
                    max_entries: 128,
                    max_bytes: 65_536,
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
                }),
                Capability::FileList,
            ),
            (
                ContextKind::FileContentRead(computer_use::FileContentReadParams::for_file(
                    computer_use::ObjectRef {
                        token: "opaque".to_string(),
                        snapshot_id: "snapshot".to_string(),
                        object_kind: computer_use::ObjectKind::File,
                    },
                    65_536,
                    computer_use::TextReadSelection::Whole,
                )),
                Capability::FileReadText,
            ),
            (
                ContextKind::FileContentSearch(computer_use::FileContentSearchParams {
                    directory: computer_use::ObjectRef {
                        token: "dir".to_string(),
                        snapshot_id: "snapshot".to_string(),
                        object_kind: computer_use::ObjectKind::Directory,
                    },
                    relative_path: None,
                    query: "fn".to_string(),
                    regex: false,
                    case_sensitive: true,
                    file_extensions: vec![],
                    max_depth: 8,
                    context_lines: 0,
                    max_matches: 20,
                    max_bytes: 32_768,
                    include_ignored_dirs: false,
                }),
                Capability::FileReadText,
            ),
            (
                ContextKind::TerminalOutputInspect(computer_use::TerminalOutputInspectParams {
                    selection_ids: Vec::new(),
                    roots: vec![],
                    max_bytes: 32_768,
                }),
                Capability::TerminalReadOutput,
            ),
        ];
        for (kind, expected) in cases {
            let input = OperationInput::ReadContext(ReadContextInput { kind });
            assert_eq!(input.capability(), Some(expected));
        }
    }

    #[test]
    fn exec_capability_is_not_derived() {
        let input = OperationInput::Exec(ExecInput {
            target: ExecTarget::Shell {
                shell: "powershell".into(),
            },
            command: "Get-Service".into(),
            cwd: None,
            io_mode: crate::exec::ExecIoMode::NonInteractive,
            timeout_ms: 10_000,
            max_stdout_bytes: 65_536,
            max_stderr_bytes: 65_536,
            snapshot_roots: vec![],
            sandbox_mode: exec::ExecSandboxMode::Unrestricted,
            run_mode: crate::exec::ExecRunMode::Foreground,
        });
        assert_eq!(input.capability(), None);
    }

    #[test]
    fn risk_level_is_ordered() {
        assert!(RiskLevel::Low < RiskLevel::Medium);
        assert!(RiskLevel::High < RiskLevel::Critical);
        assert!(RiskLevel::Critical < RiskLevel::Blocked);
    }

    #[test]
    fn utoipa_schema_is_generated() {
        // `ToSchema` derive compiles and produces a named schema.
        use utoipa::PartialSchema;
        let _ = AgentEnvelope::schema();
        let _ = AgentOutcome::schema();
        let _ = AgentRequestData::schema();
    }
}

/// Bounded literal substring search shared by all native adapters. No regex,
/// shell interpretation, transliteration, or implicit fuzzy spelling guesses.
pub(crate) fn default_regex() -> bool {
    true
}

pub fn validate_device_query(
    query: Option<&str>,
    regex: bool,
    case_sensitive: bool,
) -> Result<(), &'static str> {
    match query {
        Some(s)
            if s.trim().is_empty()
                || s.len() > 2048
                || s.chars().any(|c| c.is_control() && c != '\t') =>
        {
            Err("query must be a single nonblank pattern of at most 2048 UTF-8 bytes")
        }
        None if !regex || case_sensitive => {
            Err("Non-default regex or case_sensitive requires query")
        }
        _ => Ok(()),
    }
}

impl Default for ProcessListParams {
    fn default() -> Self {
        Self {
            query: None,
            regex: true,
            case_sensitive: false,
            allow_unfiltered: false,
            include_details: false,
            limit: 0,
            sort: ProcessSort::default(),
            include_command_line: false,
        }
    }
}

#[cfg(test)]
mod device_query_tests {
    use super::*;
    #[test]
    fn device_query_preserves_source_and_checks_options() {
        for s in ["", " ", "x\ny", &"x".repeat(2049)] {
            assert!(validate_device_query(Some(s), true, false).is_err());
        }
        assert!(validate_device_query(None, false, false).is_err());
        let p: ProcessListParams = serde_json::from_str(r#"{"query":"日历|Calendar"}"#).unwrap();
        assert_eq!(p.query.as_deref(), Some("日历|Calendar"));
        assert!(p.regex && !p.case_sensitive);
    }
}

impl ProcessListParams {
    pub fn validate_selection(&self) -> Result<(), &'static str> {
        validate_device_query(self.query.as_deref(), self.regex, self.case_sensitive)?;
        if self.query.is_none() && !self.allow_unfiltered {
            return Err(
                r#"Search conditions are required. Use {"query":"Calendar|Calculator"}. Only when a broader listing is necessary, explicitly set {"allow_unfiltered":true}; normal result limits still apply. No processes were read."#,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod required_process_search_tests {
    use super::*;
    #[test]
    fn enumeration_requires_explicit_opt_in() {
        let mut params = ProcessListParams::default();
        assert!(
            params
                .validate_selection()
                .unwrap_err()
                .contains("allow_unfiltered")
        );
        params.limit = 1;
        assert!(params.validate_selection().is_err());
        params.allow_unfiltered = true;
        assert!(params.validate_selection().is_ok());
        params.query = Some(" ".into());
        assert!(params.validate_selection().is_err());
        params.allow_unfiltered = false;
        params.query = Some("calendar".into());
        assert!(params.validate_selection().is_ok());
    }
}
