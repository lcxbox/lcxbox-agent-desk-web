//! Single-node OSS Signal remote Provider transport.
//!
//! The AI Agent loop runs in Signal while the host worker performs
//! local reads and confirmed mutations. Reads use server-stamped remote-tool
//! frames; writes use exact durable grants and sealed Computer Action plans.

use crate::config::connection::DatabaseConnection;
mod application;
mod background_tasks;
pub(crate) mod directory;
pub(crate) mod document_preview;
mod issue_tools;
mod object_read;
mod request_devices;
pub(crate) use request_devices::request_device_catalogue;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use desk_agent_protocol::authz::{
    AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
    AuthzDevice, ExecAdmissionPolicy,
};
#[cfg(test)]
use desk_agent_protocol::browser_control::{
    BROWSER_CONTROL_SCHEMA_VERSION, BrowserAction, BrowserActionRequest, BrowserElementRef,
    BrowserPageRef,
};
use desk_agent_protocol::capability_grant::{
    CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer, CapabilityGrantLimits,
    CapabilityGrantUsePolicy, CapabilityRiskTier,
};
use desk_agent_protocol::capability_provider::{
    AuthorizationResourceKind, ExecutionLocality, ExecutionPolicy, ProductSurface,
};
use desk_agent_protocol::computer_use::{
    BatchDocumentOutput, COMPUTER_USE_SCHEMA_VERSION, ComputerActionCompleted, ComputerActionKind,
    ComputerActionOutput, ComputerActionResultClass, ComputerActionStarted,
    ComputerActionStateReport, ComputerActionStep, ComputerUseAdapterKind, ComputerUseAdapterRef,
    DocumentCopyPatchAction, DocumentLivePatchAction, FilePatchAction, LiveDocumentInspectParams,
    ObjectKind, ObjectRef, PresentationCopyPatchAction, PresentationLivePatchAction,
    SealedComputerActionPlan, SpreadsheetCopyPatchAction, SpreadsheetLivePatchAction,
    UiSemanticAction,
};
use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary,
    Sensitivity,
};
use desk_agent_protocol::exec::{ApprovalId, ExecRequestId};
use desk_agent_protocol::remote_tool::{
    MAX_REMOTE_TOOL_RESULT_BYTES, REMOTE_TOOL_TIMEOUT_SECS, RemoteToolOutput, RemoteToolRequest,
    RemoteToolResponse, RemoteToolResponseChunk,
};
use desk_agent_protocol::tool_names::{
    DESKTOP_PREVIEW_ACTION, DESKTOP_RUN_UI_ACTIONS, DESKTOP_SEND_BACKGROUND_INPUT,
    DESKTOP_SEND_RAW_INPUT, FILE_RESTORE_CHANGES,
};
use desk_agent_protocol::{
    ActorRef, ActorType, AgentEnvelope, AgentError, AgentErrorKind, AgentOperation, AgentOutcome,
    AgentScope, AuditMeta, CallerRef, CallerType, ContextKind, OperationInput, ProtocolVersion,
    ReadContextInput, RequestId, TargetRef,
};
use desk_diagnose_core::ai_agent::validate_preview_call;
use desk_diagnose_core::capability_grant::{
    CapabilityGrantCall, canonical_compiled_scope, fresh_object_resource_scope,
};
use desk_diagnose_core::chat::ToolCall;
use desk_diagnose_core::chunk::ByteReassembler;
use desk_diagnose_core::permission_tools::canonical_tool_permission_input_json;
use desk_diagnose_core::provider_registry::ProviderRegistry;
use desk_diagnose_core::read_tools::build_read_operation;
use desk_diagnose_core::seam::{
    ExecContext, ExecOutcome, ReadCompletion, ReadOutcome, ToolRunOutput, ToolSeam, WaitOutcome,
};
use desk_diagnose_core::sink_authorizer::{
    DefaultSinkAuthorizer, ExportDataAuthorization, SinkAuthorizer, SinkInput, authorize_export,
};
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{SignalingModel, SignalingType};
use desk_signal_facade::service::{ComputerActionObserver, RemoteToolObserver};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::capability_grant_store::{
    CapabilityDispatchCompletion, CapabilityDispatchOutcome, DispatchClaimResult,
    DispatchIntentResult, PrepareCapabilityCall, SignalCapabilityGrantStore,
};
use crate::entity::agent_session;
use crate::web_research::{
    WEB_FETCH_PAGE, WEB_SEARCH, fetch_public_web_page, search_public_web, validate_fetch_arguments,
    validate_search_arguments,
};

pub(crate) mod completion;

fn browser_read_outcome(outcome: ExecOutcome) -> Result<ReadOutcome, AgentError> {
    match outcome {
        ExecOutcome::Executed {
            output,
            event_id,
            data_envelope,
        } => Ok(ReadOutcome::Completed {
            output,
            ok: true,
            event_id,
            data_envelope,
            background_task: None,
        }),
        ExecOutcome::Failed {
            output,
            event_id,
            data_envelope,
        } => Ok(ReadOutcome::Completed {
            output,
            ok: false,
            event_id,
            data_envelope,
            background_task: None,
        }),
        ExecOutcome::Dispatched(action) => Ok(ReadOutcome::Completed {
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                content: desk_diagnose_core::chat::background_task_running_result(
                    &action.action_request_id,
                    desk_agent_protocol::exec::ExecRunMode::Foreground,
                ),
                image_data_url: None,
                document_preview: None,
            },
            ok: true,
            event_id: None,
            data_envelope: None,
            background_task: Some(action),
        }),
        ExecOutcome::PermissionRequired { request } => {
            Ok(ReadOutcome::PermissionRequired { request })
        }
        ExecOutcome::GrantRequired { input_mismatch } => {
            Ok(ReadOutcome::GrantRequired { input_mismatch })
        }
        ExecOutcome::Rejected { reason } => Err(error(
            AgentErrorKind::PermissionDenied,
            reason
                .map(String::from)
                .unwrap_or_else(|| "browser observation was rejected".into()),
            false,
            true,
        )),
        ExecOutcome::ReviewDenied { reason } => Ok(ReadOutcome::ReviewDenied { reason }),
        ExecOutcome::NotExecuted { reason } => Err(error(
            AgentErrorKind::SessionUnavailable,
            String::from(reason),
            true,
            true,
        )),
        ExecOutcome::Cancelled { reason } => Err(error(
            AgentErrorKind::Cancelled,
            reason
                .map(String::from)
                .unwrap_or_else(|| "browser observation was cancelled".into()),
            false,
            true,
        )),
        ExecOutcome::ApprovalTimeout => Err(error(
            AgentErrorKind::Timeout,
            "browser observation permission expired",
            false,
            true,
        )),
        ExecOutcome::Unknown(_) => Err(error(
            AgentErrorKind::SessionUnavailable,
            "browser observation outcome is not available yet",
            false,
            true,
        )),
    }
}

fn error(
    kind: AgentErrorKind,
    message: impl Into<String>,
    retryable: bool,
    safe_for_model: bool,
) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model,
        error_code: None,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TargetVersionGate {
    RemoteTool,
    ComputerUse,
    EdgeExec,
}

pub(crate) fn target_api_version(target: &ConnectionState) -> i32 {
    target
        .model
        .version_info
        .as_ref()
        .map_or(desk_server_version::SERVER_API_VERSION, |v| v.api_version)
}

pub(crate) fn check_target_version(
    target: &ConnectionState,
    gate: TargetVersionGate,
) -> Result<(), AgentError> {
    let version = target_api_version(target);
    let supported = match gate {
        TargetVersionGate::RemoteTool => desk_server_version::supports_remote_tool(version),
        TargetVersionGate::ComputerUse => desk_server_version::supports_computer_use(version),
        TargetVersionGate::EdgeExec => desk_server_version::supports_edge_exec(version),
    };
    if supported {
        Ok(())
    } else {
        Err(error(
            AgentErrorKind::UnsupportedCapability,
            format!("target host API version {version} is unsupported for this operation"),
            false,
            true,
        ))
    }
}

pub(crate) async fn ensure_target_version_if_connected(
    connections: &SharedConnectionMap,
    target_connection_id: &str,
    gate: TargetVersionGate,
) -> Result<(), AgentError> {
    let target = connections.read().await.get(target_connection_id).cloned();
    if let Some(target) = target {
        check_target_version(&target, gate)?;
    }
    Ok(())
}

pub(crate) async fn require_connected_target_version(
    connections: &SharedConnectionMap,
    target_connection_id: &str,
    gate: TargetVersionGate,
) -> Result<ConnectionState, AgentError> {
    let target = connections
        .read()
        .await
        .get(target_connection_id)
        .cloned()
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                false,
                true,
            )
        })?;
    check_target_version(&target, gate)?;
    Ok(target)
}

fn browser_policy_auto_authorized(risk_tier: CapabilityRiskTier) -> bool {
    matches!(risk_tier, CapabilityRiskTier::R0 | CapabilityRiskTier::R1)
}

fn decode_output(bytes: &[u8]) -> Result<RemoteToolOutput, AgentError> {
    let output = serde_json::from_slice::<RemoteToolOutput>(bytes).map_err(|e| {
        error(
            AgentErrorKind::TransportError,
            format!("failed to decode remote tool output: {e}"),
            false,
            true,
        )
    })?;
    if let Some(image) = &output.image {
        desk_diagnose_core::image_input::validate_remote_tool_image(image).map_err(|e| {
            error(
                AgentErrorKind::TransportError,
                format!("invalid remote tool image: {e}"),
                false,
                true,
            )
        })?;
    }
    if let Some(preview) = &output.document_preview {
        desk_diagnose_core::image_input::validate_document_preview_frame(preview).map_err(|e| {
            error(
                AgentErrorKind::TransportError,
                format!("invalid remote document preview: {e}"),
                false,
                true,
            )
        })?;
    }
    if let Some(preview) = &output.document_preview_page {
        desk_diagnose_core::image_input::validate_document_preview_page_frame(preview).map_err(
            |e| {
                error(
                    AgentErrorKind::TransportError,
                    format!("invalid remote document preview page: {e}"),
                    false,
                    true,
                )
            },
        )?;
    }
    if output.document_preview.is_some() && output.document_preview_page.is_some() {
        return Err(error(
            AgentErrorKind::TransportError,
            "remote output contains multiple document preview payloads",
            false,
            true,
        ));
    }
    Ok(output)
}

fn tool_output_fingerprint(output: &ToolRunOutput) -> Result<(u64, String), AgentError> {
    let payload = desk_diagnose_core::model_egress::message_payload_bytes(
        &output.content,
        output.image_data_url.as_deref(),
    )
    .map_err(|err| {
        error(
            AgentErrorKind::InvalidInput,
            format!("read result cannot be enveloped: {err}"),
            false,
            true,
        )
    })?;
    let size_bytes = u64::try_from(payload.len()).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "read result is too large to envelope",
            false,
            true,
        )
    })?;
    if size_bytes == 0 {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "read result is empty",
            false,
            true,
        ));
    }
    Ok((size_bytes, format!("{:x}", Sha256::digest(&payload))))
}

/// How a remote read failed. Only an error the device itself replied with
/// proves the read produced no result; a local failure to receive or decode the
/// reply leaves its outcome unknown.
#[derive(Debug)]
pub enum RemoteToolFailure {
    Device(AgentError),
    Local(AgentError),
}

impl From<RemoteToolFailure> for ProviderInvokeError {
    fn from(failure: RemoteToolFailure) -> Self {
        match failure {
            // The device answered: a read has no side effect to reconcile, so
            // this is a known failed completion, identified by its reply.
            RemoteToolFailure::Device(error) => {
                let digest = format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&error).unwrap_or_default())
                );
                ProviderInvokeError::known(error, CapabilityDispatchOutcome::Failed, digest)
            }
            RemoteToolFailure::Local(error) => error.into(),
        }
    }
}

/// Reads that record no dispatch outcome only need the error itself.
impl From<RemoteToolFailure> for AgentError {
    fn from(failure: RemoteToolFailure) -> Self {
        match failure {
            RemoteToolFailure::Device(error) | RemoteToolFailure::Local(error) => error,
        }
    }
}

mod observers;
mod pending;
pub use observers::{SignalComputerActionObserver, SignalRemoteToolObserver};
pub use pending::{
    AcceptOutcome, SignalComputerActionPendingStore, SignalRemoteToolPendingStore,
    global_computer_action_pending, global_remote_tool_pending,
};

/// Per-turn Provider seam for the OSS AI Agent.
#[derive(Clone)]
pub struct SignalAiAgentTools(Arc<SignalAiAgentToolState>);

impl std::ops::Deref for SignalAiAgentTools {
    type Target = SignalAiAgentToolState;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Shared state for one turn; fields remain private to the Provider implementation.
pub struct SignalAiAgentToolState {
    db: DatabaseConnection,
    provider_registry: ProviderRegistry,
    connections: Arc<SharedConnectionMap>,
    pending: Arc<SignalRemoteToolPendingStore>,
    target_connection_id: String,
    target_device_id: String,
    storage_device_id: String,
    selected_device_fence: Option<desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    actor_id: String,
    model_provider: Option<String>,
    model_name: Option<String>,
    timeout: Duration,
    selected_live_spreadsheet: Option<ObjectRef>,
    selected_live_document: Option<ObjectRef>,
    selected_live_presentation: Option<ObjectRef>,
    selected_browser_surface: Option<ObjectRef>,
    selected_outlook_surface: Option<ObjectRef>,
    run_id: String,
    turn_id: String,
    policy_revision: i64,
    readiness_revision: u64,
    exec_tools: crate::agent_exec::SignalAgentTools,
    model_egress_policy: Option<desk_diagnose_core::model_egress::ModelEgressPolicy>,
    skill_assets: crate::agent_skills::assets::SignalSkillAssetPort,
    original_input: OnceLock<object_read::OriginalInput>,
    verified_read_labels: Mutex<HashMap<String, VerifiedReadLabel>>,
    observation: desk_diagnose_core::model_observability::tool::ToolObservationSlot,
    collaboration: Option<Arc<crate::desktop_assistance::CollaborationTurnGuard>>,
}

#[derive(Clone)]
struct VerifiedReadLabel {
    digest_sha256: String,
    expires_at_unix_ms: u64,
    failed: bool,
}

struct ProviderInvokeError {
    error: AgentError,
    known_completion: Option<(CapabilityDispatchOutcome, String)>,
}

impl ProviderInvokeError {
    fn known(
        error: AgentError,
        outcome: CapabilityDispatchOutcome,
        result_digest_sha256: String,
    ) -> Self {
        Self {
            error,
            known_completion: Some((outcome, result_digest_sha256)),
        }
    }
}

impl From<AgentError> for ProviderInvokeError {
    fn from(error: AgentError) -> Self {
        Self {
            error,
            known_completion: None,
        }
    }
}

fn verify_read_label(
    output: &ToolRunOutput,
    verified: &VerifiedReadLabel,
    observed_at_unix_ms: u64,
) -> Result<(), AgentError> {
    let (_, digest_sha256) = tool_output_fingerprint(output)?;
    if digest_sha256 != verified.digest_sha256 || observed_at_unix_ms >= verified.expires_at_unix_ms
    {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "Provider result changed or expired before labeling",
            false,
            false,
        ));
    }
    Ok(())
}

fn semantic_action_target_kind(action: &ComputerActionKind) -> Option<ObjectKind> {
    match action {
        ComputerActionKind::File(
            FilePatchAction::UpdateText { .. } | FilePatchAction::DeleteText { .. },
        ) => Some(ObjectKind::File),
        ComputerActionKind::File(
            FilePatchAction::RestoreChanges { .. } | FilePatchAction::MaterializeSkillBundle { .. },
        ) => Some(ObjectKind::Directory),
        ComputerActionKind::UiInApplication { .. } => Some(ObjectKind::UiElement),
        ComputerActionKind::BackgroundInput { .. } => Some(ObjectKind::Window),
        ComputerActionKind::RawInput(_) => Some(ObjectKind::Application),
        ComputerActionKind::WaylandOutputInput(_) => Some(ObjectKind::DesktopOutput),
        ComputerActionKind::LaunchApplication(_) => Some(ObjectKind::ApplicationLaunchTarget),
        ComputerActionKind::SpreadsheetLive(_) => Some(ObjectKind::Range),
        ComputerActionKind::DocumentLive(_) => Some(ObjectKind::Document),
        ComputerActionKind::PresentationLive(_) | ComputerActionKind::PresentationCopy(_) => {
            Some(ObjectKind::Slide)
        }
        ComputerActionKind::SpreadsheetCopy(_) | ComputerActionKind::DocumentCopy(_) => {
            Some(ObjectKind::File)
        }
        _ => None,
    }
}

// Own preflight results separately from the borrowed authorization views.
struct SemanticBindings {
    launch: Option<Box<desk_agent_protocol::application_launch::LaunchApprovalBinding>>,
    iwork: Option<Box<desk_diagnose_core::provider_preflight::IworkCallPreflight>>,
    text: Option<Box<desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight>>,
    skill_materialize:
        Option<Box<desk_diagnose_core::skill_materialize::SkillMaterializePreflight>>,
    ui: Option<Box<desk_diagnose_core::provider_preflight::UiCallPreflight>>,
    background: Option<Box<desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight>>,
    output: Option<Box<desk_diagnose_core::provider_preflight::WaylandOutputInputPreflight>>,
    raw_input: Option<Box<desk_diagnose_core::provider_preflight::RawInputCallPreflight>>,
    preflight_ms: u64,
}

type PreparedAction<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>;

impl SignalAiAgentTools {
    async fn execute_action(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        if call.name == desk_agent_protocol::tool_names::COMMAND_RUN {
            return self.authorize_and_execute_command(call, ctx, None).await;
        }
        if matches!(
            call.name.as_str(),
            DESKTOP_RUN_UI_ACTIONS
                | DESKTOP_SEND_BACKGROUND_INPUT
                | DESKTOP_SEND_RAW_INPUT
                | desk_agent_protocol::tool_names::DESKTOP_SEND_OUTPUT_INPUT
                | "spreadsheet_update_live"
                | "document_replace_live_body"
                | "presentation_update_live"
                | "presentation_update_copy"
                | "document_replace_copy_body"
                | "spreadsheet_update_copy"
                | desk_agent_protocol::tool_names::FILE_UPDATE_TEXT
                | desk_agent_protocol::tool_names::FILE_DELETE_TEXT
                | FILE_RESTORE_CHANGES
                | desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE
                | "app_launch"
        ) {
            return self.authorize_and_execute_semantic_action(call, ctx).await;
        }
        if matches!(
            call.name.as_str(),
            "browser_navigate"
                | "browser_snapshot_page"
                | "browser_wait"
                | "browser_fill_form"
                | "browser_upload_file"
                | "browser_activate_element"
        ) {
            return self.authorize_and_execute_browser(call).await;
        }
        if call.name == "draft_prepare_email" {
            return self.authorize_and_execute_outlook_handoff(call).await;
        }
        if !matches!(
            call.name.as_str(),
            desk_agent_protocol::tool_names::DIRECTORY_CREATE
                | desk_diagnose_core::tool_names::FILE_CREATE_TEXT
                | "spreadsheet_create_file"
                | "document_create_report"
                | "draft_create_local"
                | desk_diagnose_core::tool_names::DOCUMENT_CONVERT
        ) {
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "this AI Agent mutation is not enabled",
                )),
            });
        }
        self.authorize_and_execute_artifact(call).await
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: DatabaseConnection,
        provider_registry: ProviderRegistry,
        connections: Arc<SharedConnectionMap>,
        pending: Arc<SignalRemoteToolPendingStore>,
        target_connection_id: String,
        target_device_id: String,
        actor_id: String,
        model_provider: Option<String>,
        model_name: Option<String>,
        selected_live_spreadsheet: Option<ObjectRef>,
        selected_live_document: Option<ObjectRef>,
        selected_live_presentation: Option<ObjectRef>,
        selected_browser_surface: Option<ObjectRef>,
        selected_outlook_surface: Option<ObjectRef>,
        run_id: String,
        turn_id: String,
        policy_revision: i64,
        readiness_revision: u64,
        available_exec_shells: Vec<String>,
        max_command_runtime_ms: u32,
    ) -> Self {
        let exec_tools = crate::agent_exec::SignalAgentTools::new(
            db.clone(),
            connections.clone(),
            crate::agent_exec::global_agent_exec_pending(),
            target_connection_id.clone(),
            desk_agent_protocol::evidence::EvidenceSnapshot::record(
                "ai-agent-command",
                "owner-approved exact command dispatch",
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                Vec::new(),
            ),
            ExecAdmissionPolicy::OwnerInteractive,
            desk_agent_protocol::RiskLevel::Critical,
            available_exec_shells,
            max_command_runtime_ms,
        );
        Self(Arc::new(SignalAiAgentToolState {
            db,
            provider_registry,
            connections,
            pending,
            target_connection_id,
            storage_device_id: target_device_id.clone(),
            target_device_id,
            selected_device_fence: None,
            actor_id,
            model_provider,
            model_name,
            timeout: Duration::from_secs(REMOTE_TOOL_TIMEOUT_SECS),
            selected_live_spreadsheet,
            selected_live_document,
            selected_live_presentation,
            selected_browser_surface,
            selected_outlook_surface,
            run_id,
            turn_id,
            policy_revision,
            readiness_revision,
            exec_tools,
            model_egress_policy: None,
            skill_assets: Default::default(),
            original_input: OnceLock::new(),
            verified_read_labels: Mutex::new(HashMap::new()),
            observation: Default::default(),
            collaboration: None,
        }))
    }

    pub(crate) fn with_collaboration(
        mut self,
        collaboration: Option<Arc<crate::desktop_assistance::CollaborationTurnGuard>>,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure Provider before sharing")
            .collaboration = collaboration;
        self
    }

    fn check_collaboration_tool_dispatch(
        &self,
        tool_name: &str,
        is_mutating: bool,
    ) -> Result<(), AgentError> {
        let Some(collab) = self.collaboration.as_deref() else {
            return Ok(());
        };
        crate::desktop_assistance::global_desktop_assistance()
            .verify_checkpoint(
                desk_agent_protocol::desktop_assistance::CollaborationBindingCheckpoint::ToolDispatch,
                &collab.binding,
                &collab.ctx.request_id,
                collab.frame_ref.as_ref(),
            )
            .map_err(|err| err.into_agent_error())?;
        if !desk_diagnose_core::collaboration_scope::is_tool_allowed(
            collab.execution_scope,
            tool_name,
            !is_mutating,
        ) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "tool is not allowed in the current collaboration scope",
                false,
                true,
            ));
        }
        Ok(())
    }

    pub(crate) fn with_model_egress_policy(
        mut self,
        policy: Option<desk_diagnose_core::model_egress::ModelEgressPolicy>,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure Provider before sharing")
            .model_egress_policy = policy;
        self
    }

    fn observed(
        &self,
        call: &ToolCall,
    ) -> desk_diagnose_core::model_observability::tool::ToolObservation {
        self.observation.get(call)
    }

    fn observe_ready(
        &self,
        call: &ToolCall,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        work_id: i64,
    ) {
        self.observe_ready_with_preflight(call, session, work_id, None);
    }

    fn observe_ready_with_preflight(
        &self,
        call: &ToolCall,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        work_id: i64,
        preflight_ms: Option<u64>,
    ) {
        self.observe_ready_as_with_preflight(
            call,
            session,
            work_id,
            desk_diagnose_core::model_observability::PermissionOutcome::Approved,
            preflight_ms,
        );
    }

    /// Report a prepared call whose consumed grant authorizes it as
    /// `permission`.
    fn observe_ready_as(
        &self,
        call: &ToolCall,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        work_id: i64,
        permission: desk_diagnose_core::model_observability::PermissionOutcome,
    ) {
        self.observe_ready_as_with_preflight(call, session, work_id, permission, None);
    }

    fn observe_ready_as_with_preflight(
        &self,
        call: &ToolCall,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        work_id: i64,
        permission: desk_diagnose_core::model_observability::PermissionOutcome,
        preflight_ms: Option<u64>,
    ) {
        use desk_diagnose_core::model_observability::{
            InputIssue, ObservationAlias, ObservationEvent, ObservationPhase, Stage, StageOutcome,
            ToolStageTimings,
        };
        let observation = self.observed(call);
        observation.stage(Stage::Preflight, StageOutcome::Passed);
        observation.permission(permission);
        if let Some(alias) = ObservationAlias::provider_work(&work_id.to_string()) {
            observation.bind(alias.clone());
            if let Some(source) =
                desk_diagnose_core::model_observability::relation::original_tool_alias(
                    session, &call.id,
                )
            {
                let now = desk_diagnose_core::model_observability::tool::now_ms();
                crate::model_metrics::runtime::submit(ObservationEvent::link_alias(
                    source,
                    alias.clone(),
                    now,
                ));
                crate::model_metrics::runtime::submit(
                    ObservationEvent::deferred_tool(
                        alias,
                        ObservationPhase::Stage,
                        0,
                        now,
                        std::collections::BTreeMap::from([
                            (Stage::Preflight, StageOutcome::Passed),
                            (Stage::Permission, StageOutcome::Passed),
                        ]),
                        permission,
                        None,
                        InputIssue::None,
                    )
                    .with_tool_extensions(
                        ToolStageTimings {
                            preflight_ms,
                            ..Default::default()
                        },
                        None,
                    ),
                );
            }
        }
    }

    fn canonical_call_input(call: &ToolCall) -> Result<(String, String), AgentError> {
        Self::canonical_call_input_for(call, false)
    }

    fn canonical_call_input_for(
        call: &ToolCall,
        selected_read: bool,
    ) -> Result<(String, String), AgentError> {
        let value = serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
            error(
                AgentErrorKind::InvalidInput,
                format!("invalid Provider tool input: {decode_error}"),
                false,
                true,
            )
        })?;
        let canonical = if selected_read {
            desk_diagnose_core::request_devices::canonical_selected_read_input(&call.name, value)
        } else {
            canonical_tool_permission_input_json(&call.name, value)
        }
        .map_err(|encode_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to canonicalize Provider tool input: {encode_error}"),
                false,
                false,
            )
        })?;
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        Ok((canonical, digest))
    }

    fn preflight_selected_context(
        &self,
        call: &ToolCall,
        capability: desk_agent_protocol::Capability,
    ) -> Result<(), AgentError> {
        if call.name == DESKTOP_PREVIEW_ACTION {
            validate_preview_call(call)?;
            return Ok(());
        }
        if capability == desk_agent_protocol::Capability::WebFetchPage {
            validate_fetch_arguments(call)?;
            return Ok(());
        }
        if capability == desk_agent_protocol::Capability::WebSearch {
            validate_search_arguments(call)?;
            return Ok(());
        }
        build_read_operation(call)?;
        if self.selected_device_fence.is_some()
            && desk_diagnose_core::input_read_context::live_read::target_kind(&call.name).is_some()
        {
            let binding = self.object_binding()?;
            desk_diagnose_core::input_read_context::live_read::target(
                binding.original,
                binding.device_id,
                &call.name,
                binding.now_unix_ms,
            )?;
            return Ok(());
        }
        if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)? {
            return Ok(());
        }
        if desk_diagnose_core::provider_preflight::text_file::is_file_read(&call.name) {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Choose a file or approved directory for this read",
                false,
                true,
            ));
        }
        match capability {
            desk_agent_protocol::Capability::SpreadsheetInspectLive
                if self.selected_live_spreadsheet.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Numbers selection was paired with this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::DocumentInspectLive
                if self.selected_live_document.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Pages document was paired with this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::PresentationInspectLive
                if self.selected_live_presentation.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Keynote slide was paired with this turn",
                    false,
                    true,
                ))
            }
            _ => Ok(()),
        }
    }

    fn session_device_id(&self) -> &str {
        &self.storage_device_id
    }

    async fn authoritative_session(
        &self,
    ) -> Result<desk_diagnose_core::session::PersistedAgentSession, AgentError> {
        desk_diagnose_core::agent_policy::require_current_policy(self.policy_revision)?;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&self.run_id))
            .one(&self.db)
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load Provider authorization session: {db_error}"),
                    false,
                    false,
                )
            })?
            .ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "Provider authorization session no longer exists",
                    false,
                    true,
                )
            })?;
        let mut session =
            desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|decode_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("invalid Provider authorization session: {decode_error}"),
                        false,
                        false,
                    )
                })?;
        if session.actor_id != self.actor_id
            || session.device_id != self.session_device_id()
            || session.policy_revision != self.policy_revision
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Provider authorization subject or policy changed",
                false,
                true,
            ));
        }
        if self.session_device_id().is_empty()
            && (!session.has_admitted_personal_input()
                || session.current_turn_id.as_deref() != Some(self.turn_id.as_str())
                || !session.turn_state.is_active()
                || row.lease_token != session.lease_token as i64
                || row
                    .lease_deadline
                    .is_none_or(|expiry| expiry <= desk_agent_data_store::datetime::utc_now()))
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Personal agent read lease is unavailable",
                false,
                true,
            ));
        }
        if let Some(held) = &self.selected_device_fence
            && desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
                &session,
                &self.target_device_id,
            )?
            .as_ref()
                != Some(held)
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Selected device read input changed",
                false,
                true,
            ));
        }
        crate::agent_attachment_store::restore_results(&self.db, &mut session).await?;
        Ok(session)
    }

    fn capability_risk(
        capability: &desk_diagnose_core::provider_registry::CapabilityDescriptor,
        call: &ToolCall,
    ) -> Result<CapabilityRiskTier, AgentError> {
        desk_diagnose_core::provider_preflight::classify_provider_call(capability, call)
    }

    async fn current_search_config(
        &self,
    ) -> Result<desk_signal_facade::web_search::SearchConfig, AgentError> {
        let config = crate::web_search_config::read(&self.db)
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Web Search configuration is unavailable",
                    false,
                    true,
                )
            })?;
        if config.binding().as_ref() != self.provider_registry.web_search_binding()
            || !config.configured()
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Web Search configuration changed; request fresh authorization",
                false,
                true,
            ));
        }
        Ok(config)
    }

    async fn verify_current_readiness(
        &self,
        capability: &desk_diagnose_core::provider_registry::CapabilityDescriptor,
    ) -> Result<(), AgentError> {
        if capability.wire.execution_locality == ExecutionLocality::Central {
            if capability.wire.tool_name == WEB_SEARCH {
                self.current_search_config().await?;
            }
            return Ok(());
        }
        let current = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
            .ok_or_else(|| {
                log::warn!("[readiness-check] no fresh report: connection={} run={} tool={} expected_revision={}", self.target_connection_id, self.run_id, capability.wire.tool_name, self.readiness_revision);
                error(
                    AgentErrorKind::TargetOffline,
                    "Provider readiness is no longer available",
                    true,
                    true,
                )
            })?;
        let ready = current.readiness.revision == self.readiness_revision
            && current.readiness.capabilities.iter().any(|item| {
                item.capability == capability.required_capability && item.supported && item.ready
            });
        if !ready {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Provider readiness changed; refresh capabilities before retrying",
                false,
                true,
            ));
        }
        Ok(())
    }

    pub(crate) async fn read_outcome(&self, call: &ToolCall) -> Result<ReadOutcome, AgentError> {
        self.resolved_read_outcome(
            &desk_diagnose_core::resolved_call::ResolvedCall::non_action(call)?,
        )
        .await
    }

    // Keep read polling outside the composition stack while sharing exact turn state.
    // The owned task is aborted if its caller is cancelled.
    #[inline(never)]
    fn resolved_read_outcome(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ReadOutcome, AgentError>>>>
    {
        let tools = self.clone();
        let call = call.clone();
        Box::pin(async move {
            crate::owned_task::run(async move { tools.read_outcome_inner(&call).await })
                .await
                .unwrap_or_else(|_| {
                    Err(error(
                        AgentErrorKind::SessionUnavailable,
                        "Provider read task ended without a verified outcome",
                        false,
                        false,
                    ))
                })
        })
    }

    async fn read_outcome_inner(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> Result<ReadOutcome, AgentError> {
        if self.target_device_id.is_empty()
            && !desk_diagnose_core::web_research::is_web_tool(&call.name)
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Tool requires a device target",
                false,
                true,
            ));
        }
        self.verified_read_labels
            .lock()
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Provider result label state is unavailable",
                    false,
                    false,
                )
            })?
            .remove(&call.id);
        let browser_read = matches!(call.name.as_str(), "browser_snapshot_page" | "browser_wait");
        let result = if browser_read {
            browser_read_outcome(self.authorize_and_execute_browser(call).await?)
        } else {
            self.authorize_and_invoke(call).await
        };
        if let Err(provider_error) = &result {
            let output = desk_diagnose_core::model_input::error_output(&call.name, provider_error);
            let (_, digest_sha256) = tool_output_fingerprint(&output)?;
            self.verified_read_labels
                .lock()
                .map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "Provider result label state is unavailable",
                        false,
                        false,
                    )
                })?
                .insert(
                    call.id.clone(),
                    VerifiedReadLabel {
                        digest_sha256,
                        expires_at_unix_ms: jiff::Timestamp::now().as_millisecond().max(0) as u64
                            + 120_000,
                        failed: true,
                    },
                );
        }
        result
    }
}

mod artifact;
mod browser;
mod command;
mod invoke;
mod outlook;
mod read_dispatch;
mod semantic_action;

#[async_trait(?Send)]
impl ToolSeam for SignalAiAgentTools {
    async fn issue_reply_access(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> Result<Vec<desk_diagnose_core::external_tools::IssueAccess>, AgentError> {
        desk_diagnose_core::future::boxed(|| self.current_reply_access(session)).await
    }
    async fn issue_prepare_reply(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<desk_diagnose_core::issue_reply::ReplyGeneration, AgentError> {
        desk_diagnose_core::future::boxed(|| self.prepare_external_reply(session, call)).await
    }
    async fn freeze_issue_reply(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        publication: desk_diagnose_core::issue_reply::ReplyPublication,
        turn: desk_diagnose_core::chat::ModelTurn,
    ) -> Result<desk_diagnose_core::issue_reply::ReplyToolReceipt, AgentError> {
        desk_diagnose_core::future::boxed(|| self.freeze_external_reply(session, publication, turn))
            .await
    }

    async fn external_issue_access(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> Result<Vec<desk_diagnose_core::external_tools::IssueAccess>, AgentError> {
        desk_diagnose_core::future::boxed(|| self.current_issue_access(session)).await
    }

    async fn run_external_read(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        self.check_collaboration_tool_dispatch(&call.name, false)?;
        desk_diagnose_core::future::boxed(|| self.read_external_issue(session, call)).await
    }

    async fn execute_selected_command(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        _version: Option<&desk_diagnose_core::action_version::ActionVersion>,
        policy: &desk_diagnose_core::command_confirmation::CommandPolicyContext,
        authority: &desk_diagnose_core::command_confirmation::CommandAuthority,
    ) -> desk_diagnose_core::seam::ExecCompletion {
        if let Err(err) = self.check_collaboration_tool_dispatch(&call.name, true) {
            return desk_diagnose_core::seam::ExecCompletion {
                outcome: Err(err),
                version_advance: None,
            };
        }
        desk_diagnose_core::seam::ExecCompletion {
            outcome: desk_diagnose_core::future::boxed(|| {
                self.execute_request_device_command(call, ctx, policy, authority)
            })
            .await,
            version_advance: None,
        }
    }

    async fn request_devices(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> Result<Vec<desk_diagnose_core::request_devices::RequestDevice>, AgentError> {
        desk_diagnose_core::future::boxed(|| self.current_request_devices(session)).await
    }

    async fn selected_command_policy(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        target_ref: &str,
    ) -> Result<desk_diagnose_core::command_confirmation::CommandPolicyContext, AgentError> {
        desk_diagnose_core::future::boxed(|| {
            self.command_policy_for_request_device(session, target_ref)
        })
        .await
    }

    async fn run_request_device_read(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        self.check_collaboration_tool_dispatch(&call.name, false)?;
        desk_diagnose_core::future::boxed(|| self.read_request_device(session, call)).await
    }

    async fn release_terminal_output(&self, selection_id: &str) {
        let _ = directory::terminal_selection(
            &self.connections,
            &self.target_connection_id,
            &self.actor_id,
            &self.target_device_id,
            desk_agent_protocol::computer_use::TerminalOutputSelection::Release {
                selection_id: selection_id.into(),
            },
        )
        .await;
    }

    fn original_read_context(
        &self,
    ) -> Option<&desk_diagnose_core::input_read_context::ReadContextSelection> {
        self.original_input.get().map(|input| &input.selection)
    }
    fn observe_tool_input(
        &self,
        call: &ToolCall,
        observation: desk_diagnose_core::model_observability::tool::ToolObservation,
    ) {
        self.observation.set(call, observation.clone());
        self.exec_tools.observe_tool_input(call, observation);
    }
    async fn current_grant_disclosure(
        &self,
    ) -> Result<Option<desk_diagnose_core::grant_disclosure::GrantDisclosureSnapshot>, AgentError>
    {
        let grant_store = SignalCapabilityGrantStore::new(self.db.clone());
        let now_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0);
        let grants = grant_store
            .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
            .await
            .map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to refresh Provider grants: {e}"),
                    true,
                    false,
                )
            })?;
        let grants = grant_store
            .filter_live_ai_parents(&self.run_id, grants, now_ms)
            .await
            .map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to validate AI approval parents: {e}"),
                    true,
                    false,
                )
            })?;
        let reusable_read_grant_ids = grant_store
            .reusable_read_grant_ids(&self.run_id, &grants)
            .await
            .map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to read reusable read grant ids: {e}"),
                    true,
                    false,
                )
            })?;
        let current = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&self.target_connection_id, jiff::Timestamp::now());
        let revision = if self.target_device_id.is_empty() {
            desk_diagnose_core::web_research::CENTRAL_WEB_READINESS_REVISION
        } else {
            current
                .as_ref()
                .map_or(0, |current| current.readiness.revision)
        };
        let ready_capabilities = current
            .into_iter()
            .flat_map(|current| current.readiness.capabilities)
            .filter(|item| item.supported && item.ready)
            .map(|item| item.capability)
            .collect();
        Ok(Some(
            desk_diagnose_core::grant_disclosure::GrantDisclosureSnapshot {
                grants,
                surface: ProductSurface::OssPersonalOwner,
                readiness_revision: revision,
                ready_capabilities,
                policy_read_capabilities: if self.selected_browser_surface.is_some() {
                    vec![desk_agent_protocol::Capability::BrowserObserve]
                } else {
                    Vec::new()
                },
                reusable_read_grant_ids,
            },
        ))
    }
    async fn resolve_application_candidate(
        &self,
        request: &desk_agent_protocol::application_launch::LaunchApplicationRequest,
    ) -> Result<desk_agent_protocol::application_launch::LaunchPreflightReceipt, AgentError> {
        application::resolve_candidate(
            self.connections.as_ref(),
            &self.target_connection_id,
            &self.actor_id,
            &self.target_device_id,
            request,
        )
        .await
    }
    async fn resolve_request_device_application(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        target_ref: &str,
        request: &desk_agent_protocol::application_launch::LaunchApplicationRequest,
    ) -> Result<desk_agent_protocol::application_launch::LaunchPreflightReceipt, AgentError> {
        let (held, connection) = self.selected_connection(session, target_ref).await?;
        application::resolve_candidate(
            self.connections.as_ref(),
            &connection,
            &self.actor_id,
            &held.device_id,
            request,
        )
        .await
    }
    async fn resolve_directory_candidate(
        &self,
        candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<desk_agent_protocol::computer_use::FileDirectoryResolveOutput, AgentError> {
        directory::resolve_candidate(
            self.connections.as_ref(),
            &self.target_connection_id,
            &self.actor_id,
            &self.target_device_id,
            candidate,
        )
        .await
    }
    async fn resolve_request_device_directory(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        target_ref: &str,
        candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<
        (
            String,
            desk_agent_protocol::computer_use::FileDirectoryResolveOutput,
        ),
        AgentError,
    > {
        self.directory_for_request_device(session, target_ref, candidate)
            .await
    }
    async fn resolve_skill_materialize_candidate(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        request: &desk_diagnose_core::skill_materialize::SkillMaterializePreflightInput,
    ) -> Result<
        desk_diagnose_core::skill_materialize::SkillMaterializeConfirmationBinding,
        AgentError,
    > {
        let scopes = desk_agent_data_store::skill_store::service::visible_scopes(
            &self.actor_id,
            desk_diagnose_core::skills::personal_visible(session),
        );
        let disabled = crate::agent_skills::disabled_bundled(&self.db).await;
        let resolved = desk_diagnose_core::future::boxed(|| async {
            desk_agent_data_store::skill_store::bundle::resolve_materialize_bundle_on(
                &self.db,
                &scopes,
                &disabled,
                &self.skill_assets,
                request,
            )
            .await
        })
        .await
        .map_err(|err| {
            use desk_agent_data_store::skill_store::SkillStoreError;
            match err {
                SkillStoreError::NotFound => {
                    error(AgentErrorKind::InvalidInput, "skill not found", false, true)
                }
                SkillStoreError::InvalidAssetSelection | SkillStoreError::Limit(_) => error(
                    AgentErrorKind::InvalidInput,
                    "invalid skill bundle selection",
                    false,
                    true,
                ),
                _ => error(
                    AgentErrorKind::Internal,
                    "skill bundle resolution unavailable",
                    false,
                    true,
                ),
            }
        })?;
        Ok(
            desk_diagnose_core::skill_materialize::SkillMaterializeConfirmationBinding {
                skill_id: resolved.skill_id,
                confirmation: resolved.confirmation,
            },
        )
    }
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.check_collaboration_tool_dispatch(&call.name, false)?;
        match self.read_outcome(call).await? {
            ReadOutcome::Completed { output, .. } => Ok(output),
            ReadOutcome::PermissionRequired { .. } | ReadOutcome::GrantRequired { .. } => {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "permission decision requires the versioned read loop",
                    false,
                    false,
                ))
            }
            // Without a session the reason cannot be traced; the closed code
            // and its guidance stand in for it.
            ReadOutcome::ReviewDenied { reason } => Err(error(
                AgentErrorKind::PermissionDenied,
                desk_diagnose_core::approval_review::action_denial_content(
                    desk_diagnose_core::approval_review::ApprovalReasonCode::parse(
                        &reason.reason_code,
                    ),
                )
                .text()
                .to_owned(),
                false,
                true,
            )),
        }
    }

    fn read_requires_version(&self, call: &ToolCall) -> bool {
        call.name == "browser_wait"
    }

    async fn run_read_versioned(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &ExecContext,
        version: Option<&desk_diagnose_core::action_version::ActionVersion>,
    ) -> ReadCompletion {
        if let Err(err) = self.check_collaboration_tool_dispatch(&call.name, false) {
            return ReadCompletion {
                outcome: Err(err),
                version_advance: None,
            };
        }
        if self.selected_device_fence.is_none()
            && desk_diagnose_core::request_devices::has_device_selector(call)
            && self
                .provider_registry
                .capability_for_tool(&call.name)
                .is_some_and(desk_diagnose_core::request_devices::selected_action_descriptor)
        {
            return ReadCompletion {
                outcome: self
                    .execute_selected_action(call, ctx)
                    .await
                    .and_then(browser_read_outcome),
                version_advance: None,
            };
        }
        if call.name != "browser_wait" {
            return ReadCompletion {
                outcome: self.resolved_read_outcome(call).await,
                version_advance: None,
            };
        }
        let outcome = match version {
            Some(held)
                if held.tool_call_id == call.id
                    && ctx.agent_turn_fence.as_ref() == Some(&held.turn_fence)
                    && ctx.conversation_id == held.turn_fence.conversation_id
                    && ctx.actor_id == held.turn_fence.actor_id
                    && ctx.turn_id == held.turn_fence.turn_id =>
            {
                self.authorize_and_execute_browser(call).await
            }
            _ => Err(error(
                AgentErrorKind::SessionUnavailable,
                "browser wait action version is unavailable",
                false,
                false,
            )),
        }
        .and_then(browser_read_outcome);
        ReadCompletion {
            outcome,
            version_advance: None,
        }
    }

    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.check_collaboration_tool_dispatch(&call.name, true)?;
        if call.name == desk_agent_protocol::tool_names::COMMAND_RUN {
            return self.authorize_and_execute_command(call, ctx, None).await;
        }
        Err(completion::invalid())
    }

    async fn confirm_and_exec_versioned(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &ExecContext,
        _version: Option<&desk_diagnose_core::action_version::ActionVersion>,
    ) -> desk_diagnose_core::seam::ExecCompletion {
        if let Err(err) = self.check_collaboration_tool_dispatch(&call.name, true) {
            return desk_diagnose_core::seam::ExecCompletion {
                outcome: Err(err),
                version_advance: None,
            };
        }
        let outcome = if self.selected_device_fence.is_none()
            && desk_diagnose_core::request_devices::has_device_selector(call)
            && desk_diagnose_core::resolved_call::requires_proposal(&call.name)
        {
            self.execute_selected_action(call, ctx).await
        } else {
            self.execute_action(call, ctx).await
        };
        desk_diagnose_core::seam::ExecCompletion {
            outcome,
            version_advance: None,
        }
    }

    async fn ack_delivery(&self, event_id: &str) -> Result<(), AgentError> {
        if SignalCapabilityGrantStore::new(self.db.clone())
            .consume_computer_result(
                event_id,
                &self.run_id,
                &self.actor_id,
                &self.target_device_id,
            )
            .await
            .map_err(|_| completion::invalid())?
        {
            return Ok(());
        }
        <crate::agent_exec::SignalAgentTools as ToolSeam>::ack_delivery(&self.exec_tools, event_id)
            .await
    }

    async fn background_wait_task(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        action_request_id: &str,
        execution_id: &str,
    ) -> Result<WaitOutcome, AgentError> {
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        'computer_wait: loop {
            if desk_agent_data_store::main_request::steering::superseded().await {
                return Ok(WaitOutcome::Adjusted);
            }
            struct WaiterGuard<'a> {
                store: Arc<pending::SignalComputerActionPendingStore>,
                generation: &'a str,
                notify: Arc<tokio::sync::Notify>,
            }
            impl Drop for WaiterGuard<'_> {
                fn drop(&mut self) {
                    self.store.release(self.generation, &self.notify);
                }
            }
            let pending_store = global_computer_action_pending();
            let waiter_guard = WaiterGuard {
                notify: pending_store.subscribe(execution_id),
                store: pending_store,
                generation: execution_id,
            };
            let notify = &waiter_guard.notify;
            let outcome = desk_diagnose_core::future::boxed(|| async {
                store
                    .wait_computer_result(
                        action_request_id,
                        execution_id,
                        &self.run_id,
                        &self.actor_id,
                        &self.target_device_id,
                    )
                    .await
            })
            .await
            .map_err(|_| completion::invalid())?;
            match outcome {
                Some(WaitOutcome::StillRunning) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(WaitOutcome::StillRunning);
                    }
                    let _ =
                        desk_diagnose_core::future::boxed(|| self.authoritative_session()).await?;
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let step = Duration::from_millis(250).min(remaining);
                    tokio::select! {
                        _ = notify.notified() => {},
                        _ = desk_agent_data_store::main_request::steering::wait_for_adjustment() => {
                            return Ok(WaitOutcome::Adjusted);
                        }
                        _ = tokio::time::sleep(step) => {},
                    }
                    continue 'computer_wait;
                }
                Some(outcome) => return Ok(outcome),
                None => break 'computer_wait,
            }
        }
        let original = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
            .find(action_request_id, execution_id)
            .await?
            .ok_or_else(completion::invalid)?;
        if original.conversation_id != self.run_id
            || (!self.target_device_id.is_empty()
                && original.target_device_id != self.target_device_id)
        {
            return Err(completion::invalid());
        }
        let original_tools = self
            .exec_tools
            .for_task_target(&original.target_connection_id);
        let outcome = desk_diagnose_core::future::boxed(|| async {
            <crate::agent_exec::SignalAgentTools as ToolSeam>::background_wait_task(
                &original_tools,
                session,
                action_request_id,
                execution_id,
            )
            .await
        })
        .await?;
        let outcome = if matches!(&outcome, WaitOutcome::Completed { .. }) {
            let exec_store = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
            let task = desk_diagnose_core::future::boxed(|| async {
                exec_store.find(action_request_id, execution_id).await
            })
            .await?
            .ok_or_else(completion::invalid)?;
            if task.conversation_id != self.run_id {
                return Err(completion::invalid());
            }
            let (output, receipt) = desk_diagnose_core::future::boxed(|| async {
                exec_store.command_result(&task).await
            })
            .await?
            .ok_or_else(completion::invalid)?;
            let failed = crate::agent_exec_store::command_failed(&task);
            WaitOutcome::command_receipt(task.tool_call_id, task.event_id, output, receipt, failed)
        } else {
            outcome
        };
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        match &outcome {
            WaitOutcome::Completed { output, .. }
            | WaitOutcome::CompletedWithReceipt { output, .. }
            | WaitOutcome::FailedWithReceipt { output, .. } => {
                let (_, result_digest_sha256) = tool_output_fingerprint(output)?;
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id: execution_id.to_string(),
                                call_id: action_request_id.to_string(),
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Succeeded,
                                result_digest_sha256,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist background command completion: {db_error}"),
                        false,
                        false,
                    )
                })?;
            }
            // The command's own unknown outcome keeps its dispatch unknown.
            WaitOutcome::Unknown | WaitOutcome::UnknownWithIdentity { .. } => {
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .mark_dispatch_outcome_unknown(
                            execution_id,
                            action_request_id,
                            1,
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist background command unknown outcome: {db_error}"),
                        false,
                        false,
                    )
                })?;
            }
            WaitOutcome::Adjusted | WaitOutcome::StillRunning => {}
        }
        Ok(outcome)
    }

    async fn command_read_output(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        task_id: &str,
        max_bytes: u32,
    ) -> Result<desk_diagnose_core::seam::TaskOutputRead, AgentError> {
        desk_diagnose_core::future::boxed(|| {
            self.read_command_task_output(session, task_id, max_bytes)
        })
        .await
    }

    async fn command_stop(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        task_id: &str,
    ) -> Result<desk_diagnose_core::seam::StopTaskOutcome, AgentError> {
        desk_diagnose_core::future::boxed(|| self.stop_command_task(session, task_id)).await
    }

    fn read_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<DataEnvelope>, AgentError> {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let capability = registry.capability_for_tool(&call.name).ok_or_else(|| {
            error(
                AgentErrorKind::UnsupportedCapability,
                "read result has no registered Provider capability",
                false,
                true,
            )
        })?;
        let source_object_id = if capability.wire.capability_id
            == desk_diagnose_core::ai_agent::WEB_RESEARCH_FETCH_CAPABILITY_ID
        {
            let (_, digest) = Self::canonical_call_input(call)?;
            Some(format!("external_url_input:sha256:{digest}"))
        } else {
            Some(format!("{}:{}", self.target_device_id, call.id))
        };
        let observed_at_unix_ms =
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "system clock predates the Unix epoch",
                    false,
                    false,
                )
            })?;
        let browser_read = matches!(call.name.as_str(), "browser_snapshot_page" | "browser_wait");
        let verified = if browser_read {
            None
        } else {
            let verified = self
                .verified_read_labels
                .lock()
                .map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "Provider result label state is unavailable",
                        false,
                        false,
                    )
                })?
                .get(&call.id)
                .cloned()
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::Internal,
                        "Provider result was not validated",
                        false,
                        false,
                    )
                })?;
            verify_read_label(output, &verified, observed_at_unix_ms)?;
            Some(verified)
        };
        let envelope = desk_diagnose_core::model_message_labels::read_result_envelope(
            &registry,
            call,
            output,
            desk_diagnose_core::model_message_labels::ReadResultLabel {
                envelope_id: format!("tool-result-{}", uuid::Uuid::new_v4()),
                observation_id: format!("observation-{}", uuid::Uuid::new_v4()),
                source_object_id,
                observed_at_unix_ms,
            },
        )?;
        if verified.as_ref().is_some_and(|verified| verified.failed) {
            Ok(Some(envelope))
        } else if self.uses_selected_objects(call)? {
            let envelope = self.object_binding()?.label(call, output, envelope)?;
            Ok(Some(envelope))
        } else {
            Ok(Some(envelope))
        }
    }

    fn mutating_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<DataEnvelope>, AgentError> {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let capability = registry.capability_for_tool(&call.name).ok_or_else(|| {
            error(
                AgentErrorKind::UnsupportedCapability,
                "mutation result has no registered Provider capability",
                false,
                true,
            )
        })?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered capability has a provider");
        let (size_bytes, digest_sha256) = tool_output_fingerprint(output)?;
        let browser_result = matches!(
            call.name.as_str(),
            desk_agent_protocol::tool_names::BROWSER_NAVIGATE
                | desk_agent_protocol::tool_names::BROWSER_SNAPSHOT_PAGE
                | desk_agent_protocol::tool_names::BROWSER_WAIT
                | desk_agent_protocol::tool_names::BROWSER_FILL_FORM
                | desk_agent_protocol::tool_names::BROWSER_UPLOAD_FILE
                | desk_agent_protocol::tool_names::BROWSER_ACTIVATE_ELEMENT
        );
        let created_artifact = serde_json::from_str::<ComputerActionCompleted>(&output.content)
            .ok()
            .and_then(|completion| match completion.output {
                Some(
                    ComputerActionOutput::FileArtifact(artifact)
                    | ComputerActionOutput::TextCreate(
                        desk_agent_protocol::computer_use::TextCreateOutput {
                            artifact: Some(artifact),
                            ..
                        },
                    ),
                ) if completion.result
                    == desk_agent_protocol::computer_use::ComputerActionResultClass::Verified
                    && artifact.validate().is_ok() =>
                {
                    Some(artifact)
                }
                _ => None,
            });
        let observed_at_unix_ms =
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "system clock predates the Unix epoch",
                    false,
                    false,
                )
            })?;
        let expires_at_unix_ms = observed_at_unix_ms.saturating_add(5 * 60 * 1000);
        let envelope = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("mutation-result-{}", uuid::Uuid::new_v4()),
            // This envelope labels the exact tool-result bytes sent back to the
            // model, not the artifact bytes themselves.  A created artifact is
            // represented inside those result bytes by its typed immutable
            // ContentRef; binding the surrounding message directly to that
            // ContentRef would make the sink compare metadata JSON length and
            // digest with the file length and digest.  Keep the model-facing
            // result as an exact immutable blob and let artifact-consuming
            // mutations resolve lineage from the typed result below.
            content: if browser_result {
                ContentRef::EphemeralObservation {
                    observation_id: format!("browser-result-{}", uuid::Uuid::new_v4()),
                    size_bytes,
                    expires_at_unix_ms,
                }
            } else {
                ContentRef::ImmutableBlob {
                    blob_id: format!("mutation-content-{}", uuid::Uuid::new_v4()),
                    sha256: digest_sha256.clone(),
                    size_bytes,
                    media_type: "text/plain;charset=utf-8".into(),
                }
            },
            provenance: DataProvenance {
                source_provider_id: provider.wire.provider_id.clone(),
                source_tool_name: call.name.clone(),
                source_object_id: Some(format!("{}:{}", self.target_device_id, call.id)),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            // Effect authorization is not ExportData authorization. The model
            // egress projector must authorize the exact resolved destination.
            allowed_destinations: Vec::new(),
            retention: if created_artifact.is_some() {
                RetentionBoundary {
                    expires_at_unix_ms: None,
                    delete_with_run: false,
                }
            } else {
                RetentionBoundary {
                    expires_at_unix_ms: browser_result.then_some(expires_at_unix_ms),
                    delete_with_run: true,
                }
            },
        };
        envelope.validate().map_err(|error_value| {
            error(
                AgentErrorKind::Internal,
                format!("failed to envelope mutation result: {error_value}"),
                false,
                false,
            )
        })?;
        Ok(Some(envelope))
    }
}

async fn record_computer_action_pre_send_failure(
    store: &SignalCapabilityGrantStore,
    dispatch_id: &str,
    call_id: &str,
    now_unix_ms: u64,
    dispatch_error: &AgentError,
) -> Result<(), AgentError> {
    store
        .record_dispatch_completion(
            &CapabilityDispatchCompletion {
                dispatch_id: dispatch_id.to_string(),
                call_id: call_id.to_string(),
                generation: 1,
                outcome: CapabilityDispatchOutcome::Failed,
                result_digest_sha256: format!(
                    "{:x}",
                    Sha256::digest(dispatch_error.message.as_bytes())
                ),
            },
            now_unix_ms,
        )
        .await
        .map(|_| ())
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to persist Computer Action pre-send failure: {db_error}"),
                false,
                false,
            )
        })
}

/// The owner secrets a consumed command grant may release: only an AI-reviewed
/// or owner-decided grant does, for the conversation scope of its session.
/// Exemptions, scheduled runs, unattended and policy grants release nothing.
fn secret_release(
    session: &desk_diagnose_core::session::PersistedAgentSession,
    issued_by: &desk_agent_protocol::capability_grant::CapabilityGrantIssuer,
) -> Option<crate::agent_secrets::SecretRelease> {
    use desk_agent_protocol::capability_grant::CapabilityGrantIssuer;
    matches!(
        issued_by,
        CapabilityGrantIssuer::AiApproval(_) | CapabilityGrantIssuer::UserDecision
    )
    .then(|| crate::agent_secrets::SecretRelease {
        owner: session.actor_id.clone(),
        scope: session
            .agent_role
            .secret_scope(&session.conversation_id)
            .0
            .to_owned(),
    })
}

#[cfg(test)]
mod tests;
