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
    BROWSER_CONTROL_SCHEMA_VERSION, BrowserAction, BrowserActionRequest, BrowserActionResult,
    BrowserElementRef, BrowserFormFieldReadback, BrowserFormReadbackKind, BrowserMutationClass,
    BrowserPageRef,
};
use desk_agent_protocol::capability_grant::{
    CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer, CapabilityGrantLimits,
    CapabilityGrantUsePolicy, CapabilityRiskTier,
};
use desk_agent_protocol::capability_provider::{
    AuthorizationResourceKind, ExecutionLocality, ExecutionPolicy, ProductSurface,
};
use desk_agent_protocol::communication::{
    CommunicationPrepareVerification, CommunicationSendAuthority, GmailWebDraftHandoffInput,
    SlackWebDraftHandoffInput,
};
use desk_agent_protocol::computer_use::{
    BatchDocumentOutput, COMPUTER_USE_SCHEMA_VERSION, ComputerActionCompleted, ComputerActionKind,
    ComputerActionOutput, ComputerActionResultClass, ComputerActionStarted,
    ComputerActionStateReport, ComputerActionStep, ComputerUseAdapterKind, ComputerUseAdapterRef,
    DocumentLiveBatchPatchAction, DocumentLivePatchAction, FileContentReadParams,
    FileMetadataInspectParams, FilePatchAction, LiveDocumentInspectParams, ObjectKind, ObjectRef,
    OfficeInspectParams, PresentationLiveBatchPatchAction, PresentationLivePatchAction,
    SealedComputerActionPlan, SpreadsheetFileInspectParams, SpreadsheetLiveBatchPatchAction,
    SpreadsheetLivePatchAction, SpreadsheetMergePreviewParams, TerminalOutputInspectParams,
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
use desk_agent_protocol::{
    ActorRef, ActorType, AgentEnvelope, AgentError, AgentErrorKind, AgentOperation, AgentOutcome,
    AgentScope, AuditMeta, CallerRef, CallerType, ContextKind, OperationInput, ProtocolVersion,
    ReadContextInput, RequestId, TargetRef,
};
use desk_diagnose_core::ai_agent::{
    EXECUTE_BACKGROUND_INPUT_TOOL, EXECUTE_CONFIRMED_RAW_INPUT_TOOL,
    EXECUTE_CONFIRMED_UI_ACTION_TOOL, PREVIEW_COMPUTER_ACTION_TOOL, validate_preview_call,
};
use desk_diagnose_core::capability_grant::{
    CapabilityGrantCall, canonical_compiled_scope, fresh_object_resource_scope,
};
use desk_diagnose_core::chat::ToolCall;
use desk_diagnose_core::chunk::ByteReassembler;
use desk_diagnose_core::permission_tools::canonical_tool_permission_input_json;
use desk_diagnose_core::provider_preflight::text_file::COMMAND_RESTORE_TOOL;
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
    WEB_FETCH_TOOL_NAME, WEB_SEARCH_TOOL_NAME, fetch_public_web_page, search_public_web,
    validate_fetch_arguments, validate_search_call,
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

fn browser_policy_auto_authorized(risk_tier: CapabilityRiskTier) -> bool {
    matches!(risk_tier, CapabilityRiskTier::R0 | CapabilityRiskTier::R1)
}

#[cfg(test)]
fn exact_field_readback<'a>(
    result: &'a BrowserActionResult,
    expected: &BrowserElementRef,
    value: &str,
) -> Option<&'a BrowserFormFieldReadback> {
    let mut matching = result.form_readback.iter().filter(|readback| {
        readback.request_element_id == expected.element_id
            && readback.request_role == expected.role
            && readback.request_accessible_name == expected.accessible_name
            && readback.value == value
    });
    let matched = matching.next()?;
    matching.next().is_none().then_some(matched)
}

#[cfg(test)]
fn gmail_exact_form_readback(
    result: &BrowserActionResult,
    gmail: &GmailWebDraftHandoffInput,
) -> bool {
    if result.form_readback.len() != 3 {
        return false;
    }
    let Some(to) = exact_field_readback(
        result,
        &gmail.to_field,
        gmail.draft.recipients[0].address.as_str(),
    ) else {
        return false;
    };
    let Some(subject) =
        exact_field_readback(result, &gmail.subject_field, gmail.draft.subject.as_str())
    else {
        return false;
    };
    let Some(body) = exact_field_readback(
        result,
        &gmail.body_field,
        gmail.draft.body_plain_text.as_str(),
    ) else {
        return false;
    };
    if subject.kind != BrowserFormReadbackKind::ControlValue
        || body.kind != BrowserFormReadbackKind::ControlValue
    {
        return false;
    }
    let Some(container) = to.container_element_id.as_deref() else {
        return false;
    };
    if subject.container_element_id.as_deref() != Some(container)
        || body.container_element_id.as_deref() != Some(container)
    {
        return false;
    }
    matches!(
        to.kind,
        BrowserFormReadbackKind::ControlValue | BrowserFormReadbackKind::CommittedText
    )
}

#[cfg(test)]
fn gmail_exact_attachment_readback(
    result: &BrowserActionResult,
    gmail: &GmailWebDraftHandoffInput,
) -> bool {
    let Some(attachment) = &gmail.attachment else {
        return result.outcome
            == desk_agent_protocol::browser_control::BrowserActionOutcome::FormFilled;
    };
    result.outcome == desk_agent_protocol::browser_control::BrowserActionOutcome::FormFilledWithFile
        && result.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.elements.iter().any(|element| {
                element.accessible_name == attachment.artifact.file_name
                    || element.value.as_deref() == Some(attachment.artifact.file_name.as_str())
            })
        })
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

type RemoteToolCompletion = oneshot::Sender<Result<RemoteToolOutput, RemoteToolFailure>>;

struct PendingRemoteTool {
    source_connection_id: String,
    reassembler: ByteReassembler,
    completion: RemoteToolCompletion,
}

pub enum AcceptOutcome {
    NeedMore,
    Delivered,
    Rejected(&'static str),
}

#[derive(Default)]
pub struct SignalRemoteToolPendingStore {
    inner: Mutex<HashMap<String, PendingRemoteTool>>,
}

impl SignalRemoteToolPendingStore {
    pub fn register(
        &self,
        request_id: String,
        source_connection_id: String,
        completion: RemoteToolCompletion,
    ) -> bool {
        let mut pending = self.inner.lock().expect("remote tool pending lock");
        if pending.contains_key(&request_id) {
            return false;
        }
        pending.insert(
            request_id,
            PendingRemoteTool {
                source_connection_id,
                reassembler: ByteReassembler::new(MAX_REMOTE_TOOL_RESULT_BYTES),
                completion,
            },
        );
        true
    }

    pub fn accept_chunk(
        &self,
        source_connection_id: &str,
        chunk: &RemoteToolResponseChunk,
    ) -> AcceptOutcome {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let push = {
            let Some(pending) = map.get_mut(&chunk.request_id) else {
                return AcceptOutcome::Rejected("no pending request");
            };
            if pending.source_connection_id != source_connection_id {
                return AcceptOutcome::Rejected("response source does not match target");
            }
            pending.reassembler.push(chunk)
        };
        if let Err(e) = push {
            if let Some(pending) = map.remove(&chunk.request_id) {
                let _ = pending.completion.send(Err(RemoteToolFailure::Local(error(
                    AgentErrorKind::TransportError,
                    format!("remote tool chunk rejected: {e}"),
                    false,
                    true,
                ))));
            }
            return AcceptOutcome::Delivered;
        }
        if !chunk.last {
            return AcceptOutcome::NeedMore;
        }
        let Some(pending) = map.remove(&chunk.request_id) else {
            return AcceptOutcome::Rejected("pending request vanished");
        };
        let result = pending
            .reassembler
            .finish()
            .map_err(|e| {
                error(
                    AgentErrorKind::TransportError,
                    format!("remote tool reassembly failed: {e}"),
                    false,
                    true,
                )
            })
            .and_then(|bytes| decode_output(&bytes))
            .map_err(RemoteToolFailure::Local);
        let _ = pending.completion.send(result);
        AcceptOutcome::Delivered
    }

    pub fn fail(
        &self,
        source_connection_id: &str,
        request_id: &str,
        remote_error: AgentError,
    ) -> AcceptOutcome {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let Some(pending) = map.get(request_id) else {
            return AcceptOutcome::Rejected("no pending request");
        };
        if pending.source_connection_id != source_connection_id {
            return AcceptOutcome::Rejected("error source does not match target");
        }
        let pending = map.remove(request_id).expect("pending checked above");
        let _ = pending
            .completion
            .send(Err(RemoteToolFailure::Device(remote_error)));
        AcceptOutcome::Delivered
    }

    pub fn cancel(&self, request_id: &str) {
        self.inner
            .lock()
            .expect("remote tool pending lock")
            .remove(request_id);
    }

    pub fn drain_for_connection(&self, connection_id: &str) -> usize {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let ids: Vec<_> = map
            .iter()
            .filter(|(_, pending)| pending.source_connection_id == connection_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            if let Some(pending) = map.remove(id) {
                let _ = pending.completion.send(Err(RemoteToolFailure::Local(error(
                    AgentErrorKind::TargetOffline,
                    "the host disconnected during a AI Agent observation",
                    true,
                    true,
                ))));
            }
        }
        ids.len()
    }
}

pub fn global_remote_tool_pending() -> Arc<SignalRemoteToolPendingStore> {
    static STORE: OnceLock<Arc<SignalRemoteToolPendingStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SignalRemoteToolPendingStore::default()))
        .clone()
}

struct PendingComputerAction {
    source_connection_id: String,
    completion: oneshot::Sender<Result<ComputerActionCompleted, AgentError>>,
}

#[derive(Default)]
pub struct SignalComputerActionPendingStore {
    inner: Mutex<HashMap<String, PendingComputerAction>>,
}

impl SignalComputerActionPendingStore {
    pub fn register(
        &self,
        generation: String,
        source_connection_id: String,
        completion: oneshot::Sender<Result<ComputerActionCompleted, AgentError>>,
    ) -> bool {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .insert(
                generation,
                PendingComputerAction {
                    source_connection_id,
                    completion,
                },
            )
            .is_none()
    }

    pub fn note_started(
        &self,
        source_connection_id: &str,
        started: &ComputerActionStarted,
    ) -> bool {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .get(&started.execution_generation)
            .is_some_and(|pending| pending.source_connection_id == source_connection_id)
    }

    pub fn complete(&self, source_connection_id: &str, completed: ComputerActionCompleted) -> bool {
        let mut pending = self.inner.lock().expect("computer action pending lock");
        let Some(entry) = pending.get(&completed.execution_generation) else {
            return false;
        };
        if entry.source_connection_id != source_connection_id {
            return false;
        }
        let entry = pending
            .remove(&completed.execution_generation)
            .expect("pending action checked above");
        let _ = entry.completion.send(Ok(completed));
        true
    }

    pub fn cancel(&self, generation: &str) {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .remove(generation);
    }

    pub fn drain_for_connection(&self, connection_id: &str) -> usize {
        let mut pending = self.inner.lock().expect("computer action pending lock");
        let generations = pending
            .iter()
            .filter(|(_, entry)| entry.source_connection_id == connection_id)
            .map(|(generation, _)| generation.clone())
            .collect::<Vec<_>>();
        for generation in &generations {
            if let Some(entry) = pending.remove(generation) {
                let _ = entry.completion.send(Err(error(
                    AgentErrorKind::TargetOffline,
                    "the host disconnected during a Computer Action",
                    false,
                    true,
                )));
            }
        }
        generations.len()
    }
}

pub fn global_computer_action_pending() -> Arc<SignalComputerActionPendingStore> {
    static STORE: OnceLock<Arc<SignalComputerActionPendingStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SignalComputerActionPendingStore::default()))
        .clone()
}

pub struct SignalComputerActionObserver {
    pending: Arc<SignalComputerActionPendingStore>,
    store: SignalCapabilityGrantStore,
}

impl SignalComputerActionObserver {
    pub fn new(pending: Arc<SignalComputerActionPendingStore>, db: DatabaseConnection) -> Self {
        Self {
            pending,
            store: SignalCapabilityGrantStore::new(db),
        }
    }
}

impl ComputerActionObserver for SignalComputerActionObserver {
    fn on_computer_action_lifecycle<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if source.auth_context.auth_kind
                != desk_signal_facade::model::auth_context::AuthKind::TokenAuth
                || source.auth_context.remote_desk_type
                    != desk_signal_facade::model::signal::RemoteDeskTypeEnum::Server
                || model.to_connection_id.is_some()
            {
                return;
            }
            let source_id = source.model.connection_id.as_str();
            match model.signaling_type {
                SignalingType::QueryComputerActionTurn => {
                    if let (Some(query), Some(device)) = (
                        desk_signal_facade::service::computer_turn::query_from_host(source, model),
                        source.client_id.as_deref(),
                    ) {
                        let state = desk_diagnose_core::future::boxed(|| async { self.store.computer_turn_state(device, &query).await }).await
                            .unwrap_or(desk_agent_protocol::computer_turn::ComputerActionTurnState::Unavailable);
                        desk_diagnose_core::future::boxed(|| async {
                            desk_signal_facade::service::computer_turn::reply(
                                source,
                                &model.request_id,
                                query,
                                state,
                            )
                            .await
                        })
                        .await;
                    }
                }
                SignalingType::ComputerActionStateReported => {
                    if !model
                        .response_state
                        .as_ref()
                        .is_some_and(|state| state.is_success())
                    {
                        return;
                    }
                    if let (Some(audience), Ok(state)) = (
                        source.client_id.as_deref(),
                        model.get_data::<ComputerActionStateReport>(),
                    ) && desk_diagnose_core::future::boxed(|| async {
                        self.store
                            .accept_computer_cancel_state(
                                source_id,
                                audience,
                                &model.request_id,
                                &state,
                            )
                            .await
                    })
                    .await
                    .is_err()
                    {
                        log::warn!("[computer-action] rejected inconsistent stop observation");
                    }
                }
                SignalingType::ComputerActionStarted => {
                    if let Ok(started) = model.get_data::<ComputerActionStarted>() {
                        let Some(audience) = source.client_id.as_deref() else {
                            return;
                        };
                        if desk_diagnose_core::future::boxed(|| async {
                            self.store
                                .accept_computer_started(
                                    source_id,
                                    audience,
                                    &model.request_id,
                                    &started,
                                )
                                .await
                        })
                        .await
                        .is_err()
                        {
                            log::warn!(
                                "[computer-action] rejected inconsistent executor acceptance"
                            );
                            return;
                        }
                        let _ = self.pending.note_started(source_id, &started);
                    }
                }
                SignalingType::ComputerActionCompleted => {
                    if let Ok(completed) = model.get_data::<ComputerActionCompleted>() {
                        let Some(audience) = source.client_id.as_deref() else {
                            return;
                        };
                        use crate::capability_grant_store::computer_completion::CompletionObservation;
                        match desk_diagnose_core::future::boxed(|| async {
                            self.store
                                .accept_computer_completion(
                                    source_id,
                                    audience,
                                    &model.request_id,
                                    &completed,
                                )
                                .await
                        })
                        .await
                        {
                            Ok(
                                CompletionObservation::Stored
                                | CompletionObservation::Unknown
                                | CompletionObservation::Duplicate
                                | CompletionObservation::InlineOrLegacy,
                            ) => {
                                let _ = self.pending.complete(source_id, completed);
                            }
                            Ok(CompletionObservation::Stale) => {}
                            Err(_) => {
                                log::warn!("[computer-action] rejected inconsistent completion")
                            }
                        }
                    }
                }
                _ => {}
            }
        })
    }
}

pub struct SignalRemoteToolObserver {
    pending: Arc<SignalRemoteToolPendingStore>,
}

impl SignalRemoteToolObserver {
    pub fn new(pending: Arc<SignalRemoteToolPendingStore>) -> Self {
        Self { pending }
    }
}

impl RemoteToolObserver for SignalRemoteToolObserver {
    fn on_remote_tool_response<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let response = match model.get_data::<RemoteToolResponse>() {
                Ok(response) => response,
                Err(e) => {
                    log::warn!("[ai-agent] malformed remote tool response: {e}");
                    return;
                }
            };
            let source_id = source.model.connection_id.as_str();
            let outcome = match response {
                RemoteToolResponse::Chunk(chunk) => self.pending.accept_chunk(source_id, &chunk),
                RemoteToolResponse::Error(remote_error) => {
                    self.pending
                        .fail(source_id, &remote_error.request_id, remote_error.error)
                }
            };
            if let AcceptOutcome::Rejected(reason) = outcome {
                log::warn!("[ai-agent] dropped remote tool response from {source_id}: {reason}");
            }
        })
    }
}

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
    selected_office_document: Option<ObjectRef>,
    selected_live_spreadsheet: Option<ObjectRef>,
    selected_live_document: Option<ObjectRef>,
    selected_live_presentation: Option<ObjectRef>,
    selected_file_roots: Vec<ObjectRef>,
    selected_spreadsheet_roots: Vec<ObjectRef>,
    selected_terminal_roots: Vec<ObjectRef>,
    selected_browser_surface: Option<ObjectRef>,
    selected_outlook_surface: Option<ObjectRef>,
    current_user_message: String,
    run_id: String,
    turn_id: String,
    policy_revision: i64,
    readiness_revision: u64,
    exec_tools: crate::agent_exec::SignalAgentTools,
    model_egress_policy: Option<desk_diagnose_core::model_egress::ModelEgressPolicy>,
    original_input: OnceLock<object_read::OriginalInput>,
    verified_read_labels: Mutex<HashMap<String, VerifiedReadLabel>>,
    observation: desk_diagnose_core::model_observability::tool::ToolObservationSlot,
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

fn exact_selected_batch_file(roots: &[ObjectRef]) -> Result<ObjectRef, AgentError> {
    let mut files = roots
        .iter()
        .filter(|object_ref| object_ref.object_kind == ObjectKind::File);
    let file = files.next().cloned().ok_or_else(|| {
        error(
            AgentErrorKind::PermissionDenied,
            "select exactly one native iWork file before BatchDocument inspection",
            false,
            true,
        )
    })?;
    if files.next().is_some() {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "select exactly one native iWork file before BatchDocument inspection",
            false,
            true,
        ));
    }
    Ok(file)
}

#[cfg(test)]
fn validate_selected_batch_destination(
    roots: &[ObjectRef],
    destination: &ObjectRef,
) -> Result<(), AgentError> {
    if destination.object_kind != ObjectKind::Directory {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "BatchDocument output requires an exact directory reference",
            false,
            true,
        ));
    }
    if !roots.contains(destination) {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "BatchDocument output directory was not selected by the owner for this turn",
            false,
            true,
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
            FilePatchAction::RestoreText { .. } | FilePatchAction::RestoreCommandChanges { .. },
        ) => Some(ObjectKind::Directory),
        ComputerActionKind::UiInApplication { .. } => Some(ObjectKind::UiElement),
        ComputerActionKind::BackgroundInput { .. } => Some(ObjectKind::Window),
        ComputerActionKind::RawInput(_) => Some(ObjectKind::Application),
        ComputerActionKind::WaylandOutputInput(_) => Some(ObjectKind::DesktopOutput),
        ComputerActionKind::LaunchApplication(_) => Some(ObjectKind::ApplicationLaunchTarget),
        ComputerActionKind::SpreadsheetLive(_) => Some(ObjectKind::Range),
        ComputerActionKind::DocumentLive(_) => Some(ObjectKind::Document),
        ComputerActionKind::PresentationLive(_) | ComputerActionKind::PresentationLiveBatch(_) => {
            Some(ObjectKind::Slide)
        }
        ComputerActionKind::SpreadsheetLiveBatch(_) | ComputerActionKind::DocumentLiveBatch(_) => {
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
    ui: Option<Box<desk_diagnose_core::provider_preflight::UiCallPreflight>>,
    background: Option<Box<desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight>>,
    output: Option<Box<desk_diagnose_core::provider_preflight::WaylandOutputInputPreflight>>,
    raw_input: Option<Box<desk_diagnose_core::provider_preflight::RawInputCallPreflight>>,
}

type PreparedAction<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>;

impl SignalAiAgentTools {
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
        selected_office_document: Option<ObjectRef>,
        selected_live_spreadsheet: Option<ObjectRef>,
        selected_live_document: Option<ObjectRef>,
        selected_live_presentation: Option<ObjectRef>,
        selected_file_roots: Vec<ObjectRef>,
        selected_spreadsheet_roots: Vec<ObjectRef>,
        selected_terminal_roots: Vec<ObjectRef>,
        selected_browser_surface: Option<ObjectRef>,
        selected_outlook_surface: Option<ObjectRef>,
        current_user_message: String,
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
            selected_office_document,
            selected_live_spreadsheet,
            selected_live_document,
            selected_live_presentation,
            selected_file_roots,
            selected_spreadsheet_roots,
            selected_terminal_roots,
            selected_browser_surface,
            selected_outlook_surface,
            current_user_message,
            run_id,
            turn_id,
            policy_revision,
            readiness_revision,
            exec_tools,
            model_egress_policy: None,
            original_input: OnceLock::new(),
            verified_read_labels: Mutex::new(HashMap::new()),
            observation: Default::default(),
        }))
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
        self.observe_ready_as(
            call,
            session,
            work_id,
            desk_diagnose_core::model_observability::PermissionOutcome::Approved,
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
        use desk_diagnose_core::model_observability::{
            InputIssue, ObservationAlias, ObservationEvent, ObservationPhase, Stage, StageOutcome,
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
                crate::model_metrics::runtime::submit(ObservationEvent::deferred_tool(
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
                ));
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
        if call.name == PREVIEW_COMPUTER_ACTION_TOOL {
            validate_preview_call(call)?;
            return Ok(());
        }
        if capability == desk_agent_protocol::Capability::WebResearchFetch {
            validate_fetch_arguments(call)?;
            return Ok(());
        }
        if capability == desk_agent_protocol::Capability::WebResearchSearch {
            validate_search_call(call, &self.current_user_message)?;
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
        if desk_diagnose_core::input_read_context::object_read::is_batch_document_read(&call.name) {
            exact_selected_batch_file(&self.selected_file_roots)?;
            return Ok(());
        }
        match capability {
            desk_agent_protocol::Capability::OfficeDocumentInspect
                if self.selected_office_document.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no exact paired Excel document was selected for this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::SpreadsheetLiveInspect
                if call.name != "inspect_numbers_file"
                    && self.selected_live_spreadsheet.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Numbers selection was paired with this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::DocumentLiveInspect
                if call.name != "inspect_pages_file" && self.selected_live_document.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Pages document was paired with this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::PresentationLiveInspect
                if call.name != "inspect_keynote_file"
                    && self.selected_live_presentation.is_none() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no fresh Keynote slide was paired with this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::FileMetadataRead
                if self.selected_device_fence.is_none() && self.selected_file_roots.is_empty() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no active file attachment was selected for this turn",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::FileContentRead
                if self.selected_device_fence.is_none()
                    && self
                        .selected_file_roots
                        .iter()
                        .filter(|object_ref| object_ref.object_kind == ObjectKind::File)
                        .count()
                        != 1 =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "select exactly one regular file before reading its text",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::SpreadsheetFileInspect
            | desk_agent_protocol::Capability::SpreadsheetMergePreview
                if self.selected_spreadsheet_roots.is_empty() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "select at least one spreadsheet file or directory before inspecting it",
                    false,
                    true,
                ))
            }
            desk_agent_protocol::Capability::TerminalOutputRead
                if self.selected_device_fence.is_none()
                    && self.selected_terminal_roots.is_empty() =>
            {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no active terminal output attachment was selected for this turn",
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
            if capability.wire.tool_name == WEB_SEARCH_TOOL_NAME {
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

    // Keep read polling outside the composition stack while sharing exact turn state.
    // The owned task is aborted if its caller is cancelled.
    #[inline(never)]
    pub(crate) fn read_outcome(
        &self,
        call: &ToolCall,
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

    async fn read_outcome_inner(&self, call: &ToolCall) -> Result<ReadOutcome, AgentError> {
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
        let browser_read = matches!(
            call.name.as_str(),
            "browser_take_snapshot" | "browser_wait_for"
        );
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

    // Construct the large child future outside the caller's poll frame.
    // The returned future remains owned and cancelled by the original caller.
    #[inline(never)]
    fn authorize_and_invoke<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ReadOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_invoke_inner(call))
    }

    async fn authorize_and_invoke_inner(&self, call: &ToolCall) -> Result<ReadOutcome, AgentError> {
        let targetless = self.target_device_id.is_empty();
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Provider tool is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered capability has a Provider");
        self.preflight_selected_context(call, capability.required_capability)?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;

        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input_for(call, self.selected_device_fence.is_some())?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let compiled_scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        );
        let read_preflight = if targetless {
            desk_diagnose_core::future::boxed(|| self.validate_original_objects()).await?;
            let original_requirement = session.authorization_requirement().ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "Original web read input is missing",
                    false,
                    true,
                )
            })?;
            Some(
                desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_central_web(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &self.object_binding()?,
                    &original_requirement.text,
                )?,
            )
        } else if self.selected_device_fence.is_some()
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            desk_diagnose_core::future::boxed(|| self.validate_original_objects()).await?;
            Some(desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_selected_device(
                &self.provider_registry, ProductSurface::OssPersonalOwner, call, &self.object_binding()?,
            )?)
        } else if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)? {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await?;
            Some(
                desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_file_result(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &self.object_binding()?,
                    &session,
                )
                .inspect_err(|error| {
                    self.observed(call).input_error(error);
                })?,
            )
        } else if capability.wire.execution_locality == ExecutionLocality::Edge {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await?;
            Some(
                desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &self.object_binding()?,
                )
                .inspect_err(|error| {
                    self.observed(call).input_error(error);
                })?,
            )
        } else {
            None
        };
        let mut resource_scope = compiled_scope.as_ref().map_or_else(
            || vec!["target:current_device".to_string()],
            |scope| scope.resources.clone(),
        );
        if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalWebHost]
        {
            resource_scope = validate_fetch_arguments(call)?.resource_scope();
        }
        if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalQuery]
        {
            resource_scope = self
                .provider_registry
                .web_search_binding()
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        "Web Search configuration is unavailable",
                        false,
                        true,
                    )
                })?
                .resource_scope(&canonical_input_digest_sha256);
        }
        if let Some(preflight) = &read_preflight {
            resource_scope = preflight.resource_scope().to_vec();
        }
        let operation_scope =
            compiled_scope.map_or_else(|| vec!["observe".to_string()], |scope| scope.operations);
        let risk_tier = Self::capability_risk(capability, call)?;
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let export_destinations = if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalQuery]
        {
            vec![
                self.provider_registry
                    .web_search_binding()
                    .ok_or_else(|| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "Web Search configuration is unavailable",
                            false,
                            true,
                        )
                    })?
                    .destination()?,
            ]
        } else {
            Vec::new()
        };
        let call_authority = CapabilityGrantCall {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: &self.target_device_id,
            target_session_id: None,
            provider_id: &provider.wire.provider_id,
            capability_id: &capability.wire.capability_id,
            tool_name: &call.name,
            tool_schema_version: capability.wire.input_schema_version,
            effect: capability.wire.effect,
            risk_tier,
            resource_scope: &resource_scope,
            operation_scope: &operation_scope,
            export_destinations: &export_destinations,
            envelope_ids: &[],
            canonical_input_digest_sha256: &canonical_input_digest_sha256,
            byte_count: 0,
            item_count: read_preflight
                .as_ref()
                .map_or(1, |preflight| preflight.root_count()),
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let available_grants = desk_diagnose_core::future::boxed(|| async {
            store
                .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load Provider grants: {db_error}"),
                false,
                false,
            )
        })?;
        desk_diagnose_core::future::phase(|| async {
            let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_grant_id(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared Provider authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                existing
            } else if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
            } else if let Some(grant) = desk_diagnose_core::future::boxed(|| async {
                store
                    .find_candidate(&available_grants, &call_authority)
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load Provider grant uses: {db_error}"),
                    false,
                    false,
                )
            })? {
                grant.grant_id.clone()
            } else if risk_tier == CapabilityRiskTier::R0 {
                let grant_id = format!(
                    "policy-auto-{:x}",
                    Sha256::digest(server_call_id.as_bytes())
                );
                let grant = CapabilityGrant {
                    schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
                    grant_id: grant_id.clone(),
                    actor_id: self.actor_id.clone(),
                    run_id: self.run_id.clone(),
                    input_revision: session.input_revision,
                    surface: ProductSurface::OssPersonalOwner,
                    target_device_id: self.target_device_id.clone(),
                    target_session_id: None,
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: call.name.clone(),
                    tool_schema_version: capability.wire.input_schema_version,
                    effect: capability.wire.effect,
                    risk_tier,
                    resource_scope: resource_scope.clone(),
                    operation_scope: operation_scope.clone(),
                    export_destinations: Vec::new(),
                    allowed_envelope_ids: Vec::new(),
                    use_policy: CapabilityGrantUsePolicy::Reusable,
                    canonical_input_digest_sha256: Some(canonical_input_digest_sha256.clone()),
                    issued_by: CapabilityGrantIssuer::PolicyAuto,
                    issued_at_unix_ms: now_unix_ms,
                    expires_at_unix_ms: now_unix_ms.saturating_add(120_000).min(
                        read_preflight
                            .as_ref()
                            .map_or(u64::MAX, |preflight| preflight.valid_until_unix_ms()),
                    ),
                    remaining_uses: 1,
                    limits: CapabilityGrantLimits {
                        max_bytes_per_call: capability.wire.limits.max_output_bytes,
                        max_items_per_call: capability.wire.limits.max_objects,
                        max_calls: 1,
                    },
                    policy_revision: self.policy_revision,
                    readiness_revision: self.readiness_revision,
                    revoked_at_unix_ms: None,
                    revoked_reason: None,
                };
                desk_diagnose_core::future::boxed(|| async { store.issue(&grant).await })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to issue policy-auto Provider grant: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                grant_id
            } else if let desk_diagnose_core::capability_grant::NoGrant::Required {
                input_mismatch,
            } = desk_diagnose_core::capability_grant::on_no_grant(
                session.trigger_origin,
                desk_diagnose_core::capability_grant::differs_only_in_input(
                    &available_grants,
                    &call_authority,
                ),
            ) {
                return Ok(ReadOutcome::GrantRequired { input_mismatch });
            } else {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    desk_diagnose_core::capability_grant::unavailable_grant_message(
                        &available_grants,
                        &call_authority,
                    ),
                    false,
                    true,
                ));
            };

            desk_diagnose_core::future::phase(|| async {
        let prepare = |now_unix_ms| {
            let mut current = call_authority.clone();
            current.now_unix_ms = now_unix_ms;
            PrepareCapabilityCall {
                grant_id: &grant_id,
                call_id: &server_call_id,
                turn_id: &self.turn_id,
                input_revision: session.input_revision,
                input_watermark: session.latest_input_seq,
                generation: 1,
                canonical_input_json: &canonical_input_json,
                call: current,
                exemption: None,
            }
        };
        let preparation = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(now_unix_ms), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Provider call authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        match preparation {
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
                self.observed(call).stage(
                    desk_diagnose_core::model_observability::Stage::Preflight,
                    desk_diagnose_core::model_observability::StageOutcome::Passed,
                );
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                );
                return Ok(ReadOutcome::PermissionRequired { request });
            }
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready(call, &session, work.work_id)
            }
        }
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store.record_dispatch_intent_for_target(prepare(now_unix_ms), self.selected_device_fence.as_ref()).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Provider dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        match desk_diagnose_core::future::boxed(|| async {
            store.claim_dispatch(&dispatch_id, now_unix_ms).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim Provider dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(_) => {}
            DispatchClaimResult::OutcomeUnknown { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider dispatch outcome is unknown and cannot be retried automatically",
                    false,
                    true,
                ));
            }
        }

        let current_time = || {
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "system clock predates the Unix epoch",
                    false,
                    false,
                )
            })
        };
        let grant = desk_diagnose_core::future::boxed(|| async {
            store
                .validate_claimed_dispatch_for_target(&dispatch_id, prepare(current_time()?), self.selected_device_fence.as_ref())
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("Provider dispatch authority is unavailable: {db_error}"),
                        false,
                        true,
                    )
                })
        })
        .await?;
        let authority_expiry = grant.expires_at_unix_ms.min(
            read_preflight
                .as_ref()
                .map_or(u64::MAX, |preflight| preflight.valid_until_unix_ms()),
        );

        desk_diagnose_core::future::phase(|| async {
        let result: Result<ToolRunOutput, ProviderInvokeError> =
            if call.name == PREVIEW_COMPUTER_ACTION_TOOL {
                validate_preview_call(call)
                    .map(|content| ToolRunOutput {
                        format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                        content,
                        image_data_url: None,
                        document_preview: None,
                    })
                    .map_err(Into::into)
            } else {
                desk_diagnose_core::future::boxed(|| async {
                    self.invoke(call, &grant, authority_expiry).await
                })
                .await
            };
        match result {
            Ok(output) => {
                let post_now = current_time()?;
                let post_authority = async {
                    let post_grant = desk_diagnose_core::future::boxed(|| async {
                        store
                            .validate_claimed_dispatch_for_target(&dispatch_id, prepare(post_now), self.selected_device_fence.as_ref())
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            format!("Provider result authority is unavailable: {db_error}"),
                            false,
                            true,
                        )
                    })?;
                    if capability.wire.execution_locality == ExecutionLocality::Edge {
                        desk_diagnose_core::future::boxed(|| async {
                            self.verify_current_readiness(capability).await
                        })
                        .await?;
                    }
                    if targetless || capability.wire.execution_locality == ExecutionLocality::Edge {
                        desk_diagnose_core::future::boxed(|| async {
                            self.validate_original_objects().await
                        })
                        .await?;
                    }
                    desk_diagnose_core::provider_preflight::read::limits::validate_output(
                        &self.provider_registry,
                        call,
                        &output,
                        &grant.limits,
                    )?;
                    if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(
                        call,
                    )? {
                        let binding = self.object_binding()?;
                        desk_diagnose_core::provider_preflight::text_file::ResultFileRead::build_for_device(
                            &desk_diagnose_core::future::boxed(|| async {
                                self.authoritative_session().await
                            })
                            .await?,
                            binding.device_id,
                            call,
                            binding.destination,
                            post_now,
                        )?
                        .validate_output(&output)?;
                    }
                    Ok::<_, AgentError>(post_grant)
                }
                .await;
                let (_, result_digest_sha256) = tool_output_fingerprint(&output)?;
                let completion = CapabilityDispatchCompletion {
                    dispatch_id: dispatch_id.clone(),
                    call_id: server_call_id.clone(),
                    generation: 1,
                    outcome: CapabilityDispatchOutcome::Succeeded,
                    result_digest_sha256,
                };
                if let Err(db_error) = store
                    .record_dispatch_completion(&completion, current_time()?)
                    .await
                {
                    let _ = store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            current_time()?,
                        )
                        .await;
                    return Err(error(
                        AgentErrorKind::Internal,
                        format!("Provider result could not be persisted safely: {db_error}"),
                        false,
                        false,
                    ));
                }
                let post_grant = post_authority?;
                if post_grant != grant || current_time()? >= authority_expiry {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "Provider result authority changed or expired",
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
                    .insert(
                        call.id.clone(),
                        VerifiedReadLabel {
                            digest_sha256: completion.result_digest_sha256,
                            expires_at_unix_ms: authority_expiry,
                            failed: false,
                        },
                    );
                Ok(ReadOutcome::Completed {
                    output,
                    ok: true,
                    event_id: None,
                    data_envelope: None,
                    background_task: None,
                })
            }
            Err(provider_error) => {
                if let Some((outcome, result_digest_sha256)) = provider_error.known_completion {
                    let completion = CapabilityDispatchCompletion {
                        dispatch_id: dispatch_id.clone(),
                        call_id: server_call_id.clone(),
                        generation: 1,
                        outcome,
                        result_digest_sha256,
                    };
                    if let Err(db_error) = store
                        .record_dispatch_completion(&completion, current_time()?)
                        .await
                    {
                        let _ = store
                            .mark_dispatch_outcome_unknown(
                                &dispatch_id,
                                &server_call_id,
                                1,
                                current_time()?,
                            )
                            .await;
                        return Err(error(
                            AgentErrorKind::Internal,
                            format!("Provider result could not be persisted safely: {db_error}"),
                            false,
                            false,
                        ));
                    }
                    return Err(provider_error.error);
                }
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            current_time()?,
                        )
                        .await
                        .map_err(|db_error| {
                            error(
                                AgentErrorKind::Internal,
                                format!(
                                    "Provider unknown outcome could not be persisted: {db_error}"
                                ),
                                false,
                                false,
                            )
                        })
                })
                .await?;
                Err(provider_error.error)
            }
        }
            }).await
        }).await
        })
        .await
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    fn authorize_and_execute_command<'a>(
        &'a self,
        call: &'a ToolCall,
        ctx: &'a ExecContext,
        authority: Option<&'a desk_diagnose_core::command_confirmation::CommandAuthority>,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_command_inner(call, ctx, authority))
    }

    /// Execute a command call under `authority`, the approval or exemption
    /// the selected-device loop resolved; without one, the call needs an
    /// approved request for its exact input.
    async fn authorize_and_execute_command_inner(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        authority: Option<&desk_diagnose_core::command_confirmation::CommandAuthority>,
    ) -> Result<ExecOutcome, AgentError> {
        use desk_diagnose_core::command_confirmation::CommandAuthority;
        if call.name != desk_diagnose_core::exec_tools::EXEC_TOOL_NAME {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "command Provider is not registered",
                false,
                true,
            ));
        }
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        if session.input_revision == 0 || session.latest_input_seq == 0 {
            return Err(error(
                AgentErrorKind::Internal,
                "command execution requires an accepted run input",
                false,
                false,
            ));
        }
        let (_, canonical_input_json) = desk_diagnose_core::request_devices::command_input(
            call,
            self.selected_device_fence.is_some(),
        )?;
        let canonical_input_digest_sha256 =
            format!("{:x}", Sha256::digest(canonical_input_json.as_bytes()));
        let authority = match authority {
            Some(authority) => authority.clone(),
            None => {
                let (request_id, confirmation) =
                    desk_diagnose_core::command_confirmation::CommandConfirmation::approved_request_for_call(
                        &session,
                        &self.target_device_id,
                        &canonical_input_json,
                    )?;
                CommandAuthority::Approved {
                    request_id: request_id.into(),
                    confirmation: Box::new(confirmation.clone()),
                }
            }
        };
        let confirmation = authority.confirmation().clone();
        let exemption = authority.exemption();
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let policy = desk_diagnose_core::future::boxed(|| async {
            crate::command_policy::current(
                &self.db,
                self.connections.as_ref(),
                &self.target_connection_id,
                &self.actor_id,
                &session,
                now_unix_ms,
            )
            .await
        })
        .await?;
        policy.revalidate(&confirmation, &canonical_input_json, session.input_revision)?;
        let validation_input = confirmation.validation_input.clone();

        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .filter(|capability| {
                capability.required_capability
                    == desk_agent_protocol::Capability::ShellExecConfirmed
            })
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "command Provider is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered command capability has a Provider");
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        let resource_scope = confirmation.resource_scope()?;
        let operation_scope = vec![desk_diagnose_core::exec_tools::EXEC_TOOL_NAME.into()];
        // An interactive command runs under the id its approved permission
        // derived: the owner's carrier was prepared and consumed for that id.
        // An exempt command is never interactive.
        let server_call_id = match &authority {
            CommandAuthority::Approved { request_id, .. } => {
                confirmation.interactive_request_id(&session.conversation_id, request_id)
            }
            CommandAuthority::Exempt { .. } => None,
        }
        .unwrap_or_else(|| {
            desk_diagnose_core::native_ids::background_action(&self.run_id, &self.turn_id, &call.id)
        });
        let call_authority = CapabilityGrantCall {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: &self.target_device_id,
            target_session_id: None,
            provider_id: &provider.wire.provider_id,
            capability_id: &capability.wire.capability_id,
            tool_name: &call.name,
            tool_schema_version: capability.wire.input_schema_version,
            effect: capability.wire.effect,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: &resource_scope,
            operation_scope: &operation_scope,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: &canonical_input_digest_sha256,
            byte_count: canonical_input_json.len() as u64,
            item_count: 1,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let prepared_grant_id = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared command authority: {db_error}"),
                false,
                false,
            )
        })?;
        // A first execution freezes the result origin and export context
        // before anything is reserved, so a failed capture leaves no use
        // consumed and no dispatch intent.
        let capture_origin = || {
            let origin =
                desk_diagnose_core::action_result::ActionResultOrigin::capture_confirmed_command(
                    &self.provider_registry,
                    &session,
                    &confirmation,
                    call,
                    now_unix_ms,
                )?;
            let completion_context = origin
                .command_completion
                .as_ref()
                .ok_or_else(completion::invalid)?;
            let model_export = self
                .model_egress_policy
                .as_ref()
                .map(|policy| {
                    crate::capability_grant_store::computer_export::ComputerExportContext::capture_command(
                        policy,
                        &session,
                        completion_context,
                    )
                })
                .transpose()
                .map_err(|_| completion::invalid())?;
            Ok::<_, AgentError>((origin, model_export))
        };
        let captured = if prepared_grant_id.is_none() {
            Some(capture_origin()?)
        } else {
            None
        };
        let exemption_grant_id =
            crate::capability_grant_store::exemption_grant::identity(&self.run_id, &server_call_id);
        let grant_id = if let Some(existing) = prepared_grant_id {
            existing
        } else if exemption.is_some() {
            exemption_grant_id.clone()
        } else if session.trigger_origin
            == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
        {
            crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
        } else {
            {
                let grants = desk_diagnose_core::future::boxed(|| async {
                    store
                        .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to load command grants: {db_error}"),
                        false,
                        false,
                    )
                })?;
                match desk_diagnose_core::capability_grant::select_grant(
                    &grants,
                    &call_authority,
                    session.trigger_origin,
                ) {
                    desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                        grant.grant_id.clone()
                    }
                    desk_diagnose_core::capability_grant::GrantSelection::Required {
                        input_mismatch,
                    } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                    desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "command execution requires an active one-shot exact grant",
                            false,
                            true,
                        ));
                    }
                }
            }
        };
        let prepare = || PrepareCapabilityCall {
            grant_id: &grant_id,
            call_id: &server_call_id,
            turn_id: &self.turn_id,
            input_revision: session.input_revision,
            input_watermark: session.latest_input_seq,
            generation: 1,
            canonical_input_json: &canonical_input_json,
            call: call_authority.clone(),
            exemption,
        };
        // The consumed grant names the call's authority source.
        let permission = if grant_id == exemption_grant_id {
            desk_diagnose_core::model_observability::PermissionOutcome::Exempt
        } else {
            desk_diagnose_core::model_observability::PermissionOutcome::Approved
        };
        let _prepared = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("command call authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        let _prepared = match _prepared {
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready_as(call, &session, work.work_id, permission);
                work
            }
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
                self.observed(call).stage(
                    desk_diagnose_core::model_observability::Stage::Preflight,
                    desk_diagnose_core::model_observability::StageOutcome::Passed,
                );
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                );
                return Ok(ExecOutcome::PermissionRequired { request });
            }
        };
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store
                .record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref())
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("command dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "command call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "command grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        let (origin, model_export) = match captured {
            Some(captured) => captured,
            None => capture_origin()?,
        };
        match desk_diagnose_core::future::boxed(|| async {
            store
                .claim_command_dispatch(
                    &dispatch_id,
                    now_unix_ms,
                    &self.target_connection_id,
                    &ctx.conversation_id,
                    &ctx.tool_call_id,
                    (confirmation.plan.timeout_ms, confirmation.plan.run_mode),
                    &confirmation.plan.snapshot_roots,
                    &origin,
                    model_export.as_ref(),
                )
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim command dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(_) => {}
            DispatchClaimResult::OutcomeUnknown { .. } => {
                let task = desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .find(&server_call_id, &dispatch_id)
                        .await
                })
                .await?
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::Internal,
                        "command recovery task is missing",
                        false,
                        false,
                    )
                })?;
                // A background command answers a re-entered call from its
                // task: the original task id while it is in flight, its result
                // once it settled. Only an expired dispatch is unknown.
                if crate::agent_exec_store::run_mode(&task).is_background() {
                    return desk_diagnose_core::future::boxed(|| self.background_reentry(task))
                        .await;
                }
                return Ok(ExecOutcome::Unknown(
                    desk_diagnose_core::session::ActionIdentity::new(
                        task.id,
                        server_call_id,
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::AgentExec,
                    ),
                ));
            }
        }

        let checked = desk_diagnose_core::future::boxed(|| async {
            store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                )
                .await
        })
        .await
        .map_err(|_| {
            error(
                AgentErrorKind::PermissionDenied,
                "command authority changed before send",
                false,
                true,
            )
        });
        let result = match checked {
            Err(error) => Err(error),
            Ok(grant) => {
                // Snapshots are best effort: without a backup namespace the
                // device runs the command and reports the snapshot skipped.
                let file_recovery = if confirmation.plan.snapshot_roots.is_empty() {
                    None
                } else {
                    desk_diagnose_core::future::boxed(|| self.file_recovery_registration())
                        .await
                        .inspect_err(|error| {
                            log::warn!(
                                "[agent-exec] command snapshot has no backup namespace: {}",
                                error.message
                            );
                        })
                        .ok()
                        .map(|registration| crate::agent_exec::ExecFileRecovery {
                            conversation_id: self.run_id.clone(),
                            registration,
                        })
                };
                desk_diagnose_core::future::boxed(|| async {
                    self.exec_tools
                        .execute_preapproved(
                            &session,
                            file_recovery,
                            validation_input,
                            &confirmation,
                            &canonical_input_json,
                            ctx,
                            ExecRequestId(server_call_id.clone()),
                            dispatch_id.clone(),
                            ApprovalId(grant_id),
                            grant.issued_by.clone().into(),
                            secret_release(&session, &grant.issued_by),
                        )
                        .await
                })
                .await
            }
        };
        match result {
            Ok(ExecOutcome::Executed {
                output,
                event_id,
                data_envelope: _,
            }) => {
                let exec_store =
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
                let task = desk_diagnose_core::future::boxed(|| async {
                    exec_store.find(&server_call_id, &dispatch_id).await
                })
                .await?
                .ok_or_else(completion::invalid)?;
                let (durable_output, receipt) = desk_diagnose_core::future::boxed(|| async {
                    exec_store.command_result(&task).await
                })
                .await?
                .ok_or_else(completion::invalid)?;
                if durable_output.content != output.content
                    || durable_output.image_data_url != output.image_data_url
                {
                    return Err(completion::invalid());
                }
                let data_envelope = Some(receipt.envelope);
                let (_, result_digest_sha256) = tool_output_fingerprint(&output)?;
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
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
                        format!("failed to persist command completion: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Ok(ExecOutcome::Executed {
                    output,
                    event_id,
                    data_envelope,
                })
            }
            Ok(ExecOutcome::Rejected { reason }) => {
                desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .mark_unsent(&dispatch_id)
                        .await
                })
                .await?;
                let digest = format!(
                    "{:x}",
                    Sha256::digest(
                        reason
                            .as_ref()
                            .map_or("command rejected", |reason| reason.as_str())
                            .as_bytes(),
                    )
                );
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Failed,
                                result_digest_sha256: digest,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command rejection: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Ok(ExecOutcome::Rejected { reason })
            }
            Ok(ExecOutcome::Unknown(identity)) => {
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command unknown outcome: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Ok(ExecOutcome::Unknown(identity))
            }
            Ok(other @ ExecOutcome::Dispatched(_)) => Ok(other),
            Ok(other) => Ok(other),
            Err(exec_error) => {
                desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .mark_unsent(&dispatch_id)
                        .await
                })
                .await?;
                let digest = format!("{:x}", Sha256::digest(exec_error.message.as_bytes()));
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Failed,
                                result_digest_sha256: digest,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command failure: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Err(exec_error)
            }
        }
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    fn authorize_and_execute_semantic_action<'a>(
        &'a self,
        call: &'a ToolCall,
        ctx: &'a ExecContext,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_semantic_action_inner(call, ctx))
    }

    /// Both semantic text mutations and artifact dispatch must freeze the same
    /// trusted backup namespace before sending any native file mutation.
    async fn prepare_file_recovery_registration(
        &self,
        plan: &SealedComputerActionPlan,
    ) -> Result<Option<desk_agent_protocol::authz::FileRecoveryRegistration>, AgentError> {
        if !plan.actions.iter().any(|step| {
            desk_diagnose_core::provider_preflight::text_file::is_text_mutation(&step.action)
                || matches!(
                    step.action,
                    ComputerActionKind::File(FilePatchAction::RestoreCommandChanges { .. })
                )
        }) {
            return Ok(None);
        }
        self.file_recovery_registration().await.map(Some)
    }

    /// Register this conversation's backup namespace on the target device for
    /// the owner who acts here.
    async fn file_recovery_registration(
        &self,
    ) -> Result<desk_agent_protocol::authz::FileRecoveryRegistration, AgentError> {
        let actor = self.actor_id.parse::<i32>().map_err(|_| {
            error(
                AgentErrorKind::PermissionDenied,
                "Invalid backup owner",
                false,
                true,
            )
        })?;
        crate::file_recovery_scope_store::FileRecoveryScopeStore::new(self.db.clone())
            .prepare_dispatch(
                &self.connections,
                &self.target_connection_id,
                actor,
                None,
                &self.target_device_id,
                &self.run_id,
            )
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Backup namespace registration failed; file was not changed",
                    false,
                    true,
                )
            })
    }

    async fn authorize_and_execute_semantic_action_inner(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        #[cfg(test)]
        crate::stack_probe::observe(&self.run_id, "tool_execute");
        // A launch is approved through its own exact request. Without one, a
        // call-time approval session proposes it instead of failing the call.
        if call.name == desk_diagnose_core::application_launch::TOOL_NAME {
            let session =
                desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                    .await?;
            if desk_diagnose_core::capability_grant::on_no_grant(session.trigger_origin, false)
                != desk_diagnose_core::capability_grant::NoGrant::Unavailable
                && desk_diagnose_core::application_launch::find_approved_binding(
                    &session,
                    &self.target_device_id,
                    call,
                    self.readiness_revision,
                )?
                .is_none()
            {
                return Ok(ExecOutcome::GrantRequired {
                    input_mismatch: false,
                });
            }
        }
        let execution =
            desk_diagnose_core::future::boxed(|| self.prepare_semantic_action(call, ctx)).await?;
        execution.await
    }

    async fn prepare_semantic_bindings(
        &self,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Box<SemanticBindings>, AgentError> {
        let shared_launch = desk_diagnose_core::future::phase(|| async {
            let shared_launch = if call.name == desk_diagnose_core::application_launch::TOOL_NAME {
                Some(
                    desk_diagnose_core::application_launch::approved_binding_on_device(
                        &desk_diagnose_core::future::boxed(|| async {
                            self.authoritative_session().await
                        })
                        .await?,
                        &self.target_device_id,
                        call,
                        self.readiness_revision,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_launch.map(Box::new))
        })
        .await?;
        let shared_iwork = desk_diagnose_core::future::phase(|| async {
            let shared_iwork =
                if desk_diagnose_core::provider_preflight::IworkCallPreflight::supports(&call.name)
                {
                    desk_diagnose_core::future::boxed(|| async {
                        self.validate_original_objects().await
                    })
                    .await?;
                    let current =
                        crate::computer_use_readiness::global_computer_use_readiness_cache()
                            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                            .filter(|record| record.readiness.revision == self.readiness_revision)
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                    Some(
                        desk_diagnose_core::provider_preflight::IworkCallPreflight::from_device_session(
                            &self.provider_registry,
                            ProductSurface::OssPersonalOwner,
                            call,
                            self.object_binding()?.original,
                            &desk_diagnose_core::future::boxed(|| async {
                                self.authoritative_session().await
                            })
                            .await?,
                            &self.target_device_id,
                            &current.readiness.interactive_session_incarnation,
                            now_unix_ms,
                        )
                        .inspect_err(|error| {
                            self.observed(call).input_error(error);
                        })?,
                    )
                } else {
                    None
                };
            Ok::<_, AgentError>(shared_iwork.map(Box::new))
        })
        .await?;
        let shared_text = desk_diagnose_core::future::phase(|| async {
        let shared_text =
            if desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::supports(
                &call.name,
            ) {
                Some(desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::from_device_session(&desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await }).await?, &self.target_device_id, ProductSurface::OssPersonalOwner, call, now_unix_ms).inspect_err(|error| { self.observed(call).input_error(error); })?)
            } else if call.name == COMMAND_RESTORE_TOOL {
                Some(
                    desk_diagnose_core::future::boxed(|| self.command_restore_preflight(call, now_unix_ms))
                        .await
                        .inspect_err(|error| {
                            self.observed(call).input_error(error);
                        })?,
                )
            } else {
                None
            };
        Ok::<_, AgentError>(shared_text.map(Box::new))
        }).await?;
        let shared_ui = desk_diagnose_core::future::phase(|| async {
            let shared_ui = if call.name == EXECUTE_CONFIRMED_UI_ACTION_TOOL {
                Some(
                    desk_diagnose_core::provider_preflight::UiCallPreflight::build(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_ui.map(Box::new))
        })
        .await?;
        let shared_background = desk_diagnose_core::future::phase(|| async {
            let shared_background = if call.name == EXECUTE_BACKGROUND_INPUT_TOOL {
                Some(
                    desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight::build(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_background.map(Box::new))
        })
        .await?;
        let shared_output = desk_diagnose_core::future::phase(|| async {
            let shared_output = if call.name == desk_diagnose_core::ai_agent::linux::OUTPUT_TOOL {
                Some(
                desk_diagnose_core::provider_preflight::WaylandOutputInputPreflight::from_history(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &desk_diagnose_core::future::boxed(|| async {
                        self.authoritative_session().await
                    })
                    .await?
                    .conversation,
                    now_unix_ms,
                )
                .inspect_err(|error| {
                    self.observed(call).input_error(error);
                })?,
            )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_output.map(Box::new))
        })
        .await?;
        let shared_raw_input = desk_diagnose_core::future::phase(|| async {
            let shared_raw_input = if call.name == EXECUTE_CONFIRMED_RAW_INPUT_TOOL {
                Some(
                    desk_diagnose_core::provider_preflight::RawInputCallPreflight::build(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_raw_input.map(Box::new))
        })
        .await?;
        Ok(Box::new(SemanticBindings {
            launch: shared_launch,
            iwork: shared_iwork,
            text: shared_text,
            ui: shared_ui,
            background: shared_background,
            output: shared_output,
            raw_input: shared_raw_input,
        }))
    }

    /// `restore_command_changes` against the authoritative session and the
    /// target device's current command policy (a policy that is unavailable or
    /// disallows commands leaves working-directory roots unrestorable).
    async fn command_restore_preflight(
        &self,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight, AgentError>
    {
        let session = Box::new(
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?,
        );
        let commands_enabled = desk_diagnose_core::future::boxed(|| async {
            crate::command_policy::current(
                &self.db,
                self.connections.as_ref(),
                &self.target_connection_id,
                &self.actor_id,
                &session,
                now_unix_ms,
            )
            .await
        })
        .await
        .is_ok_and(|policy| policy.commands_enabled);
        desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::command_restore(
            &session,
            &self.target_device_id,
            ProductSurface::OssPersonalOwner,
            call,
            commands_enabled,
            now_unix_ms,
        )
    }

    async fn prepare_semantic_action<'a>(
        &'a self,
        call: &'a ToolCall,
        ctx: &'a ExecContext,
    ) -> Result<PreparedAction<'a>, AgentError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetActionArgs {
            target: ObjectRef,
            action: SpreadsheetLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentActionArgs {
            target: ObjectRef,
            text: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PresentationActionArgs {
            target: ObjectRef,
            action: PresentationLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            action: SpreadsheetLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            text: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PresentationBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            action: PresentationLivePatchAction,
        }

        let decode = |decode_error| {
            error(
                AgentErrorKind::InvalidInput,
                format!("invalid bounded semantic action input: {decode_error}"),
                false,
                true,
            )
        };
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let shared =
            desk_diagnose_core::future::phase(|| self.prepare_semantic_bindings(call, now_unix_ms))
                .await?;
        let shared_launch = &shared.launch;
        let shared_iwork = &shared.iwork;
        let shared_text = &shared.text;
        let shared_ui = &shared.ui;
        let shared_background = &shared.background;
        let shared_output = &shared.output;
        let shared_raw_input = &shared.raw_input;
        let (
            target_ref,
            authority_refs,
            computer_action,
            required_capability,
            adapter_kind,
            action_name,
        ) = *match call.name.as_str() {
            "launch_application" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let binding = shared_launch.as_ref().expect("launch preflight");
                        let target = binding.target().expect("approved launch target").clone();
                        (
                            target.clone(),
                            vec![target],
                            ComputerActionKind::LaunchApplication((**binding).clone()),
                            desk_agent_protocol::Capability::ApplicationLaunchConfirmed,
                            ComputerUseAdapterKind::NativeApplication,
                            "application launch",
                        )
                    }))
                })
                .await?
            }
            desk_diagnose_core::provider_preflight::text_file::UPDATE_TEXT_TOOL
            | desk_diagnose_core::provider_preflight::text_file::DELETE_TEXT_TOOL
            | desk_diagnose_core::provider_preflight::text_file::RESTORE_TEXT_TOOL
            | COMMAND_RESTORE_TOOL => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_text.as_ref().expect("text mutation preflight");
                        // A restore targets its directory; the file names are
                        // part of the frozen action.
                        let (resources, action_name) = match input.action() {
                            FilePatchAction::UpdateText { directory, .. }
                            | FilePatchAction::DeleteText { directory, .. } => (
                                vec![directory.clone(), input.target().clone()],
                                "recoverable text file change",
                            ),
                            FilePatchAction::RestoreText { directory, .. } => {
                                (vec![directory.clone()], "recoverable text file change")
                            }
                            FilePatchAction::RestoreCommandChanges { .. } => (
                                vec![input.target().clone()],
                                "recoverable command change restore",
                            ),
                            _ => unreachable!(),
                        };
                        (
                            input.target().clone(),
                            resources,
                            ComputerActionKind::File(input.action().clone()),
                            input.required_capability(),
                            ComputerUseAdapterKind::FileSystem,
                            action_name,
                        )
                    }))
                })
                .await?
            }
            EXECUTE_CONFIRMED_UI_ACTION_TOOL => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let (target, action) =
                            desk_diagnose_core::provider_preflight::ui_action_from_call(call)?;
                        let action_name = match &action {
                            UiSemanticAction::Invoke => "invoke",
                            UiSemanticAction::Select => "select",
                            UiSemanticAction::Focus => "focus",
                            UiSemanticAction::SetValue { .. } => "set value",
                            UiSemanticAction::Toggle { .. } => "toggle",
                            UiSemanticAction::Scroll { .. } => "scroll",
                        };
                        let current =
                            crate::computer_use_readiness::global_computer_use_readiness_cache()
                                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                                .filter(|record| {
                                    record.readiness.revision == self.readiness_revision
                                })
                                .ok_or_else(|| {
                                    desk_diagnose_core::directory_tools::unavailable()
                                })?;
                        let ui_adapter = current
                            .readiness
                            .capabilities
                            .iter()
                            .find(|entry| {
                                entry.capability
                                    == desk_agent_protocol::Capability::DesktopUiActionConfirmed
                                    && entry.supported
                                    && entry.ready
                            })
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                        if !desk_diagnose_core::ai_agent::valid_ui_adapter(&ui_adapter.adapter) {
                            return Err(desk_diagnose_core::directory_tools::unavailable());
                        }
                        let ui_adapter_kind = ui_adapter.adapter.kind;
                        (
                            target.clone(),
                            vec![target],
                            shared_ui.as_ref().expect("UI preflight").computer_action(),
                            desk_agent_protocol::Capability::DesktopUiActionConfirmed,
                            ui_adapter_kind,
                            action_name,
                        )
                    }))
                })
                .await?
            }
            EXECUTE_BACKGROUND_INPUT_TOOL => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_background
                            .as_ref()
                            .expect("background input preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            input.computer_action(),
                            input.required_capability(),
                            ComputerUseAdapterKind::MacosBackgroundInput,
                            "background input dispatch",
                        )
                    }))
                })
                .await?
            }
            desk_diagnose_core::ai_agent::linux::OUTPUT_TOOL => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_output.as_ref().expect("output input preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            ComputerActionKind::WaylandOutputInput(input.action().clone()),
                            input.required_capability(),
                            ComputerUseAdapterKind::LinuxWaylandOutput,
                            "whole-output input",
                        )
                    }))
                })
                .await?
            }
            EXECUTE_CONFIRMED_RAW_INPUT_TOOL => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_raw_input.as_ref().expect("raw-input preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            ComputerActionKind::RawInput(input.action().clone()),
                            input.required_capability(),
                            ComputerUseAdapterKind::WindowsRawInput,
                            "single raw-input fallback",
                        )
                    }))
                })
                .await?
            }
            "patch_live_spreadsheet_cell" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: SpreadsheetActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "spreadsheet patch requires the exact current Numbers cell reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::SpreadsheetLive(args.action),
                        desk_agent_protocol::Capability::SpreadsheetLivePatchConfirmed,
                        ComputerUseAdapterKind::IworkNumbers,
                        "spreadsheet cell patch",
                    )
                }))
            })
            .await?,
            "replace_live_document_body" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: DocumentActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "document patch requires the exact current Pages document reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::DocumentLive(
                            DocumentLivePatchAction::ReplaceBodyText { text: args.text },
                        ),
                        desk_agent_protocol::Capability::DocumentLivePatchConfirmed,
                        ComputerUseAdapterKind::IworkPages,
                        "document body replacement",
                    )
                }))
            })
            .await?,
            "patch_live_presentation_slide" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: PresentationActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "presentation patch requires the exact current Keynote slide reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::PresentationLive(args.action),
                        desk_agent_protocol::Capability::PresentationLivePatchConfirmed,
                        ComputerUseAdapterKind::IworkKeynote,
                        "presentation slide patch",
                    )
                }))
            })
            .await?,
            "patch_numbers_copy" | "patch_excel_copy" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: SpreadsheetBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::SpreadsheetLiveBatch(
                                SpreadsheetLiveBatchPatchAction {
                                    output: args.output,
                                    action: args.action,
                                },
                            ),
                            desk_agent_protocol::Capability::SpreadsheetLivePatchConfirmed,
                            if call.name == "patch_excel_copy" {
                                ComputerUseAdapterKind::OfficeExcel
                            } else {
                                ComputerUseAdapterKind::IworkNumbers
                            },
                            "selected spreadsheet copy patch",
                        )
                    }))
                })
                .await?
            }
            "replace_pages_copy_body" | "replace_word_copy_body" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: DocumentBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::DocumentLiveBatch(DocumentLiveBatchPatchAction {
                                output: args.output,
                                action: DocumentLivePatchAction::ReplaceBodyText {
                                    text: args.text,
                                },
                            }),
                            desk_agent_protocol::Capability::DocumentLivePatchConfirmed,
                            if call.name == "replace_word_copy_body" {
                                ComputerUseAdapterKind::OfficeWord
                            } else {
                                ComputerUseAdapterKind::IworkPages
                            },
                            "selected document copy body replacement",
                        )
                    }))
                })
                .await?
            }
            "patch_keynote_copy" | "patch_powerpoint_copy" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: PresentationBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::PresentationLiveBatch(
                                PresentationLiveBatchPatchAction {
                                    output: args.output,
                                    action: args.action,
                                },
                            ),
                            desk_agent_protocol::Capability::PresentationLivePatchConfirmed,
                            if call.name == "patch_powerpoint_copy" {
                                ComputerUseAdapterKind::OfficePowerPoint
                            } else {
                                ComputerUseAdapterKind::IworkKeynote
                            },
                            "selected presentation copy patch",
                        )
                    }))
                })
                .await?
            }
            _ => {
                return Err(error(
                    AgentErrorKind::UnsupportedCapability,
                    "bounded semantic action Provider is not registered",
                    false,
                    true,
                ));
            }
        };
        let target_kind = if adapter_kind == ComputerUseAdapterKind::OfficeWord {
            Some(ObjectKind::Document)
        } else if adapter_kind == ComputerUseAdapterKind::OfficeExcel {
            Some(ObjectKind::Range)
        } else {
            semantic_action_target_kind(&computer_action)
        };
        if target_kind != Some(target_ref.object_kind) {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "semantic action target kind does not match the selected Provider",
                false,
                true,
            ));
        }
        if shared_iwork.as_ref().is_some_and(|preflight| {
            preflight.target() != &target_ref
                || preflight.action() != &computer_action
                || preflight.required_capability() != required_capability
                || preflight.adapter_kind() != adapter_kind
        }) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "iWork action no longer matches the original selected object",
                false,
                true,
            ));
        }

        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .filter(|capability| capability.required_capability == required_capability)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "bounded semantic action Provider is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered semantic UI action capability has a Provider");
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        Ok(Box::pin(async move {
            let shared_launch = &shared.launch;
            let shared_iwork = &shared.iwork;
            let shared_text = &shared.text;
            let shared_ui = &shared.ui;
            let shared_background = &shared.background;
            let shared_output = &shared.output;

            let session = Box::new(
                desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                    .await?,
            );
            let turn_scope = desk_diagnose_core::action_turn_fence::AgentTurnFence::computer_action_scope_for_session(
            ctx.agent_turn_fence.as_ref(), &session,
        )?;
            let (canonical_input_json, canonical_input_digest_sha256) =
                Self::canonical_call_input(call)?;
            let resource_scope = shared_launch.as_ref().map_or_else(
                || {
                    shared_iwork.as_ref().map_or_else(
                        || fresh_object_resource_scope(&authority_refs),
                        |preflight| preflight.resource_scope().to_vec(),
                    )
                },
                |binding| binding.resource_scope(),
            );
            let operation_scope = vec![
                if shared_launch.is_some() {
                    "launch_application"
                } else {
                    "use_selected_object"
                }
                .to_string(),
            ];
            let risk_tier = Self::capability_risk(capability, call)?;
            let server_call_id = desk_diagnose_core::native_ids::background_action(
                &self.run_id,
                &self.turn_id,
                &call.id,
            );
            let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
                actor_id: &self.actor_id,
                run_id: &self.run_id,
                input_revision: session.input_revision,
                target_device_id: &self.target_device_id,
                policy_revision: self.policy_revision,
                readiness_revision: self.readiness_revision,
                now_unix_ms,
            };
            let call_authority = if let Some(preflight) = &shared_ui {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_background {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_output {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_text {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_iwork {
                preflight.grant_call(&subject)?
            } else {
                CapabilityGrantCall {
                    actor_id: &self.actor_id,
                    run_id: &self.run_id,
                    input_revision: session.input_revision,
                    surface: ProductSurface::OssPersonalOwner,
                    target_device_id: &self.target_device_id,
                    target_session_id: None,
                    provider_id: &provider.wire.provider_id,
                    capability_id: &capability.wire.capability_id,
                    tool_name: &call.name,
                    tool_schema_version: capability.wire.input_schema_version,
                    effect: capability.wire.effect,
                    risk_tier,
                    resource_scope: &resource_scope,
                    operation_scope: &operation_scope,
                    export_destinations: &[],
                    envelope_ids: &[],
                    canonical_input_digest_sha256: &canonical_input_digest_sha256,
                    byte_count: canonical_input_json.len() as u64,
                    item_count: 1,
                    policy_revision: self.policy_revision,
                    readiness_revision: self.readiness_revision,
                    now_unix_ms,
                }
            };
            let store = SignalCapabilityGrantStore::new(self.db.clone());
            let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_grant_id(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared semantic UI authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                existing
            } else if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
            } else {
                {
                    let grants = desk_diagnose_core::future::boxed(|| async {
                        store
                            .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to load semantic UI grants: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                    match desk_diagnose_core::capability_grant::select_grant(
                        &grants,
                        &call_authority,
                        session.trigger_origin,
                    ) {
                        desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                            grant.grant_id.clone()
                        }
                        desk_diagnose_core::capability_grant::GrantSelection::Required {
                            input_mismatch,
                        } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                        desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                            return Err(error(
                                AgentErrorKind::PermissionDenied,
                                "semantic UI action requires an active approved application scope matching the target and action",
                                false,
                                true,
                            ));
                        }
                    }
                }
            };
            let prepare = || PrepareCapabilityCall {
                grant_id: &grant_id,
                call_id: &server_call_id,
                turn_id: &self.turn_id,
                input_revision: session.input_revision,
                input_watermark: session.latest_input_seq,
                generation: 1,
                canonical_input_json: &canonical_input_json,
                call: call_authority.clone(),
                exemption: None,
            };
            let prepared = desk_diagnose_core::future::boxed(|| async {
                store
                    .prepare_outcome(prepare(), &self.provider_registry)
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::PermissionDenied,
                    format!("semantic UI call authorization failed: {db_error}"),
                    false,
                    true,
                )
            })?;
            let prepared = match prepared {
                crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                    self.observe_ready(call, &session, work.work_id);
                    work
                }
                crate::capability_grant_store::CapabilityPreparation::PermissionRequired(
                    request,
                ) => {
                    self.observed(call).stage(
                        desk_diagnose_core::model_observability::Stage::Preflight,
                        desk_diagnose_core::model_observability::StageOutcome::Passed,
                    );
                    self.observed(call).permission(
                        desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                    );
                    return Ok(ExecOutcome::PermissionRequired { request });
                }
            };
            if matches!(
                call.name.as_str(),
                EXECUTE_CONFIRMED_UI_ACTION_TOOL | EXECUTE_BACKGROUND_INPUT_TOOL
            ) && !desk_diagnose_core::future::boxed(|| async {
                store
                    .prepared_has_dispatch_intent(&server_call_id, prepared.work_id)
                    .await
            })
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::SessionUnavailable,
                    "unable to determine the original UI dispatch state",
                    false,
                    false,
                )
            })? {
                let review = desk_diagnose_core::future::boxed(|| async {
                    crate::agent_approval_concrete::review_prepared_call(
                        &self.db,
                        &self.provider_registry,
                        &crate::agent_approval_concrete::ConcreteSubject {
                            work_id: prepared.work_id,
                            server_call_id: &server_call_id,
                            turn_id: &self.turn_id,
                            conversation_id: &self.run_id,
                            actor_id: &self.actor_id,
                            device_id: &self.target_device_id,
                            canonical_input_json: &canonical_input_json,
                            call,
                        },
                    )
                    .await
                })
                .await
                .unwrap_or_else(|error| {
                    log::warn!(
                        "[approval] concrete UI review preparation failed for work {}: {error}",
                        prepared.work_id,
                    );
                    crate::agent_approval_concrete::ConcreteReviewResult::Unavailable
                });
                let closure = match &review {
                    crate::agent_approval_concrete::ConcreteReviewResult::NotRequired
                    | crate::agent_approval_concrete::ConcreteReviewResult::Approved => None,
                    crate::agent_approval_concrete::ConcreteReviewResult::Denied(_) => {
                        Some("ai_review_denied")
                    }
                    crate::agent_approval_concrete::ConcreteReviewResult::Unavailable => {
                        Some("ai_review_unavailable")
                    }
                };
                if let Some(resolution) = closure {
                    let review_now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
                        .map_err(|_| {
                            error(
                                AgentErrorKind::SessionUnavailable,
                                "unable to date the completed UI review",
                                false,
                                false,
                            )
                        })?;
                    desk_diagnose_core::future::boxed(|| async {
                        store
                            .close_prepared_after_review(
                                &server_call_id,
                                prepared.work_id,
                                review_now_unix_ms,
                                resolution,
                            )
                            .await
                    })
                    .await
                    .map_err(|_| {
                        error(
                            AgentErrorKind::SessionUnavailable,
                            "concrete UI review could not prove the action was unstarted",
                            false,
                            false,
                        )
                    })?;
                    return Ok(match review {
                        crate::agent_approval_concrete::ConcreteReviewResult::Denied(reason) => {
                            ExecOutcome::ReviewDenied { reason }
                        }
                        crate::agent_approval_concrete::ConcreteReviewResult::Unavailable => {
                            ExecOutcome::Rejected {
                                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                                    "independent AI review was unavailable; this UI action was not executed. Retry later or ask the owner for another safe approach",
                                )),
                            }
                        }
                        _ => unreachable!(
                            "only denied or unavailable review closes prepared UI work"
                        ),
                    });
                }
            }
            let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
                store
                    .record_dispatch_intent_for_target(
                        prepare(),
                        self.selected_device_fence.as_ref(),
                    )
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::PermissionDenied,
                    format!("semantic UI dispatch authorization failed: {db_error}"),
                    false,
                    true,
                )
            })? {
                DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
                DispatchIntentResult::SupersededBeforeIntent { .. } => {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "semantic UI action was superseded by newer user input",
                        false,
                        true,
                    ));
                }
                DispatchIntentResult::RevokedBeforeIntent { .. } => {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "semantic UI grant was revoked before dispatch",
                        false,
                        true,
                    ));
                }
            };
            let claimed = match desk_diagnose_core::future::boxed(|| async {
                store.claim_dispatch(&dispatch_id, now_unix_ms).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to claim semantic UI dispatch: {db_error}"),
                    false,
                    false,
                )
            })? {
                DispatchClaimResult::Claimed(payload) => payload,
                DispatchClaimResult::OutcomeUnknown { .. } => {
                    return Ok(ExecOutcome::Unknown(
                        desk_diagnose_core::session::ActionIdentity::new(
                            prepared.work_id,
                            server_call_id,
                            dispatch_id,
                            desk_diagnose_core::session::WorkKind::ComputerAction,
                        ),
                    ));
                }
            };

            let dispatch_material = async {
        let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
            .ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "semantic UI readiness expired before dispatch",
                    false,
                    true,
                )
            })?;
        let adapter = readiness
            .readiness
            .capabilities
            .iter()
            .find(|item| item.capability == required_capability && item.supported && item.ready)
            .map(|item| item.adapter.clone())
            .ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "semantic UI adapter is no longer ready",
                    false,
                    true,
                )
            })?;
        if adapter.kind != adapter_kind
            || (shared_ui.is_some() && !desk_diagnose_core::ai_agent::valid_ui_adapter(&adapter))
            || (shared_output.is_some() && adapter.version != desk_diagnose_core::ai_agent::linux::OUTPUT_ADAPTER_VERSION)
        {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "the ready adapter does not match the selected semantic Provider",
                false,
                true,
            ));
        }
        let generation = dispatch_id.clone();
        let background_input = required_capability == desk_agent_protocol::Capability::DesktopBackgroundInputConfirmed;
        let raw_input = required_capability
            == desk_agent_protocol::Capability::DesktopInputFallbackConfirmed;
        let mut plan = SealedComputerActionPlan {
            turn_scope,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness
                .readiness
                .interactive_session_incarnation,
            adapter,
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
            timeout_ms: 30_000,
            actions: vec![ComputerActionStep {
                target: target_ref,
                action: computer_action,
                before_summary: "fresh exact object resolved from the inspected snapshot"
                    .into(),
                after_intent: if raw_input {
                    format!("perform one bounded {action_name} action")
                } else {
                    format!("perform one bounded semantic {action_name} action")
                },
                verification: if shared_output.is_some() {
                    "Verify original output, frame freshness, input ownership and sensitive-target gates before dispatch; Portal completion is not UI-effect verification".into()
                } else if background_input {
                    "Report event dispatch only; the agent must read the target UI or screenshot to verify application state".into()
                } else if raw_input {
                    "re-observe foreground application and display/DPI, then require a later semantic or screen observation before completion"
                        .into()
                } else {
                    "re-locate the exact object and independently read back semantic state"
                        .into()
                },
            }],
        };
        if let Some(binding) = shared_launch.as_ref() {
            plan.interactive_session_incarnation = binding.subject().session_id.clone();
            plan.actions[0].before_summary = "exact application identity resolved before owner approval".into();
            plan.actions[0].after_intent = "launch the application independently of this task".into();
            plan.actions[0].verification = "report native submission only; observe application readiness separately".into();
        }
        if let Some(input) = shared_ui.as_ref() { plan.actions = input.steps().to_vec(); }
        if let Some(input) = shared_background.as_ref() { plan.actions = input.steps().to_vec(); }
        if desk_diagnose_core::application_batch::supports(&call.name) {
            let grant = desk_diagnose_core::future::boxed(|| async { store.list_for_subject(&self.run_id,&self.actor_id,&self.target_device_id).await }).await
                .map_err(|_|error(AgentErrorKind::Internal,"failed to read batch grant expiry",false,false))?
                .into_iter().find(|grant|grant.grant_id==grant_id)
                .ok_or_else(||error(AgentErrorKind::PermissionDenied,"batch application grant is unavailable",false,true))?;
            let now = jiff::Timestamp::now().as_millisecond();
            let expiry = grant.expires_at_unix_ms.min((now+30_000) as u64);
            if expiry <= now as u64 { return Err(error(AgentErrorKind::PermissionDenied,"batch application grant has expired; no steps executed",false,true)); }
            plan.expires_at=sea_orm::prelude::DateTimeUtc::from_timestamp_millis(expiry as i64).expect("bounded expiry").to_rfc3339();
        }

        plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal semantic UI plan: {validation_error}"),
                false,
                false,
            )
        })?;
        let target = {
            let map = desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
            map.get(&self.target_connection_id).cloned()
        }
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                false,
                true,
            )
        })?;
        let audience = target.client_id.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "target host has no bound client id",
                false,
                false,
            )
        })?;
        if audience != self.target_device_id {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "target device binding changed before semantic UI dispatch",
                false,
                false,
            ));
        }
        let authz = AuthorizationBlock {
            file_recovery_registration: desk_diagnose_core::future::boxed(|| async { self.prepare_file_recovery_registration(&plan).await }).await?,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-semantic-action".into()),
            },
            orchestrator_grants: vec![capability.wire.capability_id.clone()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(plan.expires_at.clone()),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode semantic UI plan: {encode_error}"),
                    false,
                    false,
                )
            })?,
            authz,
        };
        let mut frame = SignalingModel::new_request(
            SignalingType::DispatchComputerAction,
            None,
            Some(&wrapper),
        )
        .map_err(|frame_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to build semantic UI frame: {frame_error}"),
                false,
                false,
            )
        })?;
        frame.request_id = generation.clone();
        let text = serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode semantic UI frame: {encode_error}"),
                false,
                false,
            )
        })?;
        desk_diagnose_core::future::boxed(|| async { store.bind_computer_transport(&self.target_connection_id, &plan, &session, call, self.model_egress_policy.as_ref())
            .await }).await.map_err(|_| error(AgentErrorKind::Internal,
                "failed to freeze original Computer Action transport", false, false))?;
        Ok::<_, AgentError>((target, generation, text, plan))
    }
    .await;
            let (target, generation, text, plan) = match dispatch_material {
                Ok(material) => material,
                Err(dispatch_error) => {
                    desk_diagnose_core::future::boxed(|| async {
                        record_computer_action_pre_send_failure(
                            &store,
                            &dispatch_id,
                            &server_call_id,
                            now_unix_ms,
                            &dispatch_error,
                        )
                        .await
                    })
                    .await?;
                    return Err(dispatch_error);
                }
            };
            let (completion_tx, completion_rx) = oneshot::channel();
            if !global_computer_action_pending().register(
                generation.clone(),
                self.target_connection_id.clone(),
                completion_tx,
            ) {
                let dispatch_error = error(
                    AgentErrorKind::Internal,
                    "duplicate semantic UI execution generation",
                    false,
                    false,
                );
                desk_diagnose_core::future::boxed(|| async {
                    record_computer_action_pre_send_failure(
                        &store,
                        &dispatch_id,
                        &server_call_id,
                        now_unix_ms,
                        &dispatch_error,
                    )
                    .await
                })
                .await?;
                return Err(dispatch_error);
            }
            if self.selected_device_fence.is_some() {
                store
                    .validate_claimed_dispatch_for_target(
                        &dispatch_id,
                        prepare(),
                        self.selected_device_fence.as_ref(),
                    )
                    .await
                    .map_err(|_| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "Device action authority changed before dispatch",
                            false,
                            true,
                        )
                    })?;
            }
            let sent = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
                .await
                .text(text)
                .await
                .is_ok();
            desk_diagnose_core::future::boxed(|| async {
                self.finish_computer_action(&store, call, &plan, completion_rx, sent, true)
                    .await
            })
            .await
        }))
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    fn authorize_and_execute_artifact<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_artifact_inner(call))
    }

    async fn authorize_and_execute_artifact_inner(
        &self,
        call: &ToolCall,
    ) -> Result<ExecOutcome, AgentError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TextArgs {
            file_name: String,
            content_utf8: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetArgs {
            preview_id: String,
            file_name: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetFormulaArgs {
            preview_id: String,
            file_name: String,
            target_cell: String,
            formula: String,
            locale: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WordArgs {
            preview_id: String,
            file_name: String,
            title: String,
            #[serde(default)]
            web_search_call_id: Option<String>,
            #[serde(default)]
            web_sources: Vec<desk_agent_protocol::computer_use::WordReportWebSource>,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LocalDraftArgs {
            file_name: String,
            draft: desk_agent_protocol::communication::LocalDraftDocument,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentConvertArgs {
            output_name: String,
            conversion: desk_agent_protocol::document_conversion::DocumentConversionOptions,
        }
        enum ArtifactRequest {
            Text(TextArgs),
            Spreadsheet(SpreadsheetArgs),
            SpreadsheetFormula {
                args: SpreadsheetFormulaArgs,
                policy_digest_sha256: String,
            },
            Word(WordArgs),
            LocalDraft(LocalDraftArgs),
            Document(DocumentConvertArgs),
        }

        let source_selector_call = call.clone();
        let action_call = if call.name == desk_diagnose_core::tool_names::CONVERT_DOCUMENT {
            let without_source =
                desk_diagnose_core::provider_preflight::text_file::selection::without_selectors(
                    call,
                )?;
            desk_diagnose_core::provider_preflight::without_directory_selector(&without_source)?
        } else {
            desk_diagnose_core::provider_preflight::without_directory_selector(call)?
        };
        let canonical_call = call;
        let call = &action_call;
        let (args, required_capability, _operation, orchestrator_grant) = *match call.name.as_str() {
            desk_diagnose_core::tool_names::CREATE_TEXT_FILE => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Text(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid text artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::FileArtifactCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::FILE_ARTIFACT_CREATE_CAPABILITY_ID,
            ))) }).await? },
            "create_local_message_draft" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: LocalDraftArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid local communication draft input: {decode_error}"),
                            false,
                            true,
                        )
                    })?;
                args.draft.validate().map_err(|validation_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!("invalid local communication draft: {validation_error}"),
                        false,
                        true,
                    )
                })?;
                (
                ArtifactRequest::LocalDraft(args),
                desk_agent_protocol::Capability::CommunicationLocalDraftCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::LOCAL_COMMUNICATION_DRAFT_CREATE_CAPABILITY_ID,
            )
            })) }).await? }
            "create_workbook" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Spreadsheet(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid spreadsheet artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::SpreadsheetWorkbookCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::SPREADSHEET_WORKBOOK_CREATE_CAPABILITY_ID,
            ))) }).await? },
            "create_formula_workbook" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: SpreadsheetFormulaArgs =
                serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!(
                            "invalid spreadsheet formula artifact Provider input: {decode_error}"
                        ),
                        false,
                        true,
                    )
                })?;
                let validated = desk_diagnose_core::spreadsheet_formula::validate_formula_patch(
                    &args.formula,
                    &args.target_cell,
                    &args.locale,
                    &["Merged".into(), "Statistics".into()],
                )
                .map_err(|validation_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        validation_error.message(),
                        false,
                        true,
                    )
                })?;
                if !matches!(
                    &validated.target,
                    desk_diagnose_core::spreadsheet_formula::FormulaExpr::Cell { reference }
                        if reference.sheet.as_deref() == Some("Merged")
                ) {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "batch formula target must be one explicit cell on the Merged sheet",
                        false,
                        true,
                    ));
                }
                (
                ArtifactRequest::SpreadsheetFormula {
                    args,
                    policy_digest_sha256: validated.ast_digest_sha256,
                },
                desk_agent_protocol::Capability::SpreadsheetFormulaWorkbookCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::SPREADSHEET_FORMULA_WORKBOOK_CREATE_CAPABILITY_ID,
            )
            })) }).await? }
            "create_word_report" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: WordArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid Word report artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    })?;
                if args.web_search_call_id.is_some() == args.web_sources.is_empty()
                    || args.web_sources.len() > 8
                {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "Word report Web sources require one prior Web Search call id and 1 to 8 exact source entries",
                        false,
                        true,
                    ));
                }
                (
                    ArtifactRequest::Word(args),
                    desk_agent_protocol::Capability::WordDocumentCreateConfirmed,
                    "create_new_artifact",
                    desk_diagnose_core::ai_agent::WORD_DOCUMENT_CREATE_CAPABILITY_ID,
                )
            })) }).await? }
            desk_diagnose_core::tool_names::CONVERT_DOCUMENT => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Document(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid document conversion input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::DocumentConvertConfirmed,
                "convert_document_create_new",
                desk_diagnose_core::ai_agent::DOCUMENT_CONVERT_CAPABILITY_ID,
            ))) }).await? },
            _ => { return Err(error(
                    AgentErrorKind::UnsupportedCapability,
                    "artifact Provider is not registered",
                    false,
                    true,
                )); }
        };
        let call = canonical_call;
        let current_session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let now_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| desk_diagnose_core::directory_tools::unavailable())?;
        let selected_directories = vec![
            desk_diagnose_core::file_scope::select_device_directory(
                &current_session,
                &self.target_device_id,
                call,
                now_ms,
            )
            .map_err(|_| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "Select an approved conversation directory before creating a file",
                    false,
                    true,
                )
            })?,
        ];
        if selected_directories.len() != 1 {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "artifact creation requires exactly one active directory selection",
                false,
                true,
            ));
        }
        let artifact_preflight = if canonical_call.name
            == desk_diagnose_core::tool_names::CONVERT_DOCUMENT
        {
            let source =
                desk_diagnose_core::provider_preflight::text_file::document_source_evidence_on_device(
                    &current_session,
                    &self.target_device_id,
                    &source_selector_call,
                    now_ms,
                )?;
            desk_diagnose_core::provider_preflight::ArtifactCallPreflight::build_document(
                &self.provider_registry,
                ProductSurface::OssPersonalOwner,
                canonical_call,
                &source.reference,
                source.sha256,
                &selected_directories[0],
                now_ms,
            )?
        } else {
            desk_diagnose_core::provider_preflight::ArtifactCallPreflight::build(
                &self.provider_registry,
                ProductSurface::OssPersonalOwner,
                canonical_call,
                &selected_directories,
                now_ms,
            )
            .inspect_err(|error| {
                self.observed(call).input_error(error);
            })?
        };
        if artifact_preflight.required_capability() != required_capability
            || artifact_preflight.target() != &selected_directories[0]
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "artifact Provider authority does not match the selected directory",
                false,
                true,
            ));
        }
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .filter(|capability| capability.required_capability == required_capability)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "artifact Provider is not registered",
                    false,
                    true,
                )
            })?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        desk_diagnose_core::future::phase(|| async {
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input(call)?;
        if canonical_input_json != artifact_preflight.canonical_input_json() {
            return Err(error(
                AgentErrorKind::Internal,
                "artifact Provider canonical inputs diverged",
                false,
                false,
            ));
        }
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            target_device_id: &self.target_device_id,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let call_authority = artifact_preflight.grant_call(&subject)?;
        if call_authority.canonical_input_digest_sha256 != canonical_input_digest_sha256 {
            return Err(error(
                AgentErrorKind::Internal,
                "artifact Provider canonical digests diverged",
                false,
                false,
            ));
        }
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        desk_diagnose_core::future::phase(|| async {
        let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared artifact authority: {db_error}"),
                false,
                false,
            )
        })? {
            existing
        } else if session.trigger_origin
            == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
        {
            crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
        } else {
            {
                let grants = desk_diagnose_core::future::boxed(|| async {
                store
                    .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load artifact grants: {db_error}"),
                    false,
                    false,
                )
            })?;
                match desk_diagnose_core::capability_grant::select_grant(
                    &grants,
                    &call_authority,
                    session.trigger_origin,
                ) {
                    desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                        grant.grant_id.clone()
                    }
                    desk_diagnose_core::capability_grant::GrantSelection::Required {
                        input_mismatch,
                    } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                    desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "artifact creation requires an active approved capability grant",
                            false,
                            true,
                        ));
                    }
                }
            }
        };
        desk_diagnose_core::future::phase(|| async {
        let prepare = || PrepareCapabilityCall {
            grant_id: &grant_id,
            call_id: &server_call_id,
            turn_id: &self.turn_id,
            input_revision: session.input_revision,
            input_watermark: session.latest_input_seq,
            generation: 1,
            canonical_input_json: &canonical_input_json,
            call: call_authority.clone(),
            exemption: None,
        };
        let prepared = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("artifact call authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        let prepared = match prepared {
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready(call, &session, work.work_id);
                work
            }
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
                self.observed(call).stage(
                    desk_diagnose_core::model_observability::Stage::Preflight,
                    desk_diagnose_core::model_observability::StageOutcome::Passed,
                );
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                );
                return Ok(ExecOutcome::PermissionRequired { request });
            }
        };
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store.record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref()).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("artifact dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "artifact call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "artifact grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        desk_diagnose_core::future::phase(|| async {
        let claimed = match desk_diagnose_core::future::boxed(|| async {
            store.claim_dispatch(&dispatch_id, now_unix_ms).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim artifact dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(payload) => payload,
            DispatchClaimResult::OutcomeUnknown { .. } => {
                return Ok(ExecOutcome::Unknown(
                    desk_diagnose_core::session::ActionIdentity::new(
                        prepared.work_id,
                        &server_call_id,
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::ComputerAction,
                    ),
                ));
            }
        };

        macro_rules! artifact_pre_send {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(dispatch_error) => {
                        desk_diagnose_core::future::boxed(|| record_computer_action_pre_send_failure(
                            &store,
                            &dispatch_id,
                            &server_call_id,
                            now_unix_ms,
                            &dispatch_error,
                        ))
                        .await?;
                        return Err(dispatch_error);
                    }
                }
            };
        }

        let readiness = artifact_pre_send!(
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "artifact readiness expired before dispatch",
                        false,
                        true,
                    )
                })
        );
        let generation = dispatch_id.clone();
        let (decoded_action, before_summary, after_intent, verification) = match args {
        ArtifactRequest::Text(args) => (
            ComputerActionKind::File(FilePatchAction::CreateTextArtifact {
                file_name: args.file_name,
                content_utf8: args.content_utf8,
            }),
            "new artifact does not exist in the selected directory".into(),
            "create one new UTF-8 artifact without overwrite".into(),
            "reopen through the retained parent handle and verify exact bytes plus SHA-256"
                .into(),
        ),
        ArtifactRequest::Spreadsheet(args) => (
            ComputerActionKind::File(FilePatchAction::CreateSpreadsheetArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
            }),
            "new workbook does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new formula-free XLSX without overwrite".into(),
            "reopen through the retained parent handle and verify the exact generated XLSX bytes plus SHA-256".into(),
        ),
        ArtifactRequest::SpreadsheetFormula {
            args,
            policy_digest_sha256,
        } => (
            ComputerActionKind::File(FilePatchAction::CreateSpreadsheetFormulaArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
                target_cell: args.target_cell,
                formula: args.formula,
                locale: args.locale,
                formula_policy_digest_sha256: policy_digest_sha256,
            }),
            "new formula workbook does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new XLSX copy with one AST-approved formula cell and no overwrite".into(),
            "reopen the generated package, verify the exact formula cell and policy digest, then verify exact artifact bytes plus SHA-256".into(),
        ),
        ArtifactRequest::Word(args) => (
            ComputerActionKind::File(FilePatchAction::CreateWordReportArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
                title: args.title,
                web_sources: args.web_sources,
            }),
            "new Word report does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new deterministic macro-free DOCX without overwrite".into(),
            "reopen through the retained parent handle and verify the exact generated DOCX bytes plus SHA-256".into(),
        ),
        ArtifactRequest::LocalDraft(args) => (
            ComputerActionKind::File(
                FilePatchAction::CreateLocalCommunicationDraftArtifact {
                    file_name: args.file_name,
                    draft: args.draft,
                },
            ),
            "new local communication draft does not exist in the selected directory".into(),
            "create one inert local-only UTF-8 plain-text draft without overwrite or external delivery".into(),
            "re-render with shared trusted logic, reopen through the retained parent handle, and verify exact bytes plus SHA-256".into(),
        ),
        ArtifactRequest::Document(args) => {
            let action = artifact_preflight.action().clone();
            let ComputerActionKind::DocumentConversion(sealed) = &action else {
                return Err(error(
                    AgentErrorKind::Internal,
                    "document conversion preflight returned the wrong action",
                    false,
                    false,
                ));
            };
            if sealed.output_name != args.output_name || sealed.conversion != args.conversion {
                return Err(error(
                    AgentErrorKind::Internal,
                    "document conversion parsers produced different typed input",
                    false,
                    false,
                ));
            }
            (
                action,
                "new converted document does not exist in the selected directory".into(),
                "convert the verified source in process and create one new output without overwrite".into(),
                "verify the source identity and digest, then reopen the new output and verify exact bytes plus SHA-256".into(),
            )
        }
    };
        let action = artifact_preflight.action().clone();
        if action != decoded_action {
            let dispatch_error = error(
                AgentErrorKind::Internal,
                "artifact Provider parsers produced different typed actions",
                false,
                false,
            );
            desk_diagnose_core::future::boxed(|| async {
                record_computer_action_pre_send_failure(
                    &store,
                    &dispatch_id,
                    &server_call_id,
                    now_unix_ms,
                    &dispatch_error,
                )
                .await
            })
            .await?;
            return Err(dispatch_error);
        }
        let plan = SealedComputerActionPlan {
            turn_scope: self.selected_device_fence.as_ref().map(|held| held.computer_action_scope()).transpose()?,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness.readiness.interactive_session_incarnation,
            adapter: ComputerUseAdapterRef {
                kind: if matches!(action, ComputerActionKind::DocumentConversion(_)) {
                    ComputerUseAdapterKind::DocumentConversion
                } else {
                    ComputerUseAdapterKind::FileSystem
                },
                version: artifact_preflight.adapter_version().into(),
            },
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
            timeout_ms: if matches!(action, ComputerActionKind::DocumentConversion(_)) {
                60_000
            } else {
                30_000
            },
            actions: vec![ComputerActionStep {
                target: selected_directories[0].clone(),
                action,
                before_summary,
                after_intent,
                verification,
            }],
        };
        artifact_pre_send!(plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal artifact plan: {validation_error}"),
                false,
                false,
            )
        }));
        let target = artifact_pre_send!({
            let map = self.connections.read().await;
            map.get(&self.target_connection_id).cloned().ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "target host is not connected",
                    false,
                    true,
                )
            })
        });
        let audience =
            artifact_pre_send!(target.client_id.clone().ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "target host has no bound client id",
                    false,
                    false,
                )
            }));
        if audience != self.target_device_id {
            let dispatch_error = error(
                AgentErrorKind::PermissionDenied,
                "target device binding changed before artifact dispatch",
                false,
                false,
            );
            desk_diagnose_core::future::boxed(|| async {
                record_computer_action_pre_send_failure(
                    &store,
                    &dispatch_id,
                    &server_call_id,
                    now_unix_ms,
                    &dispatch_error,
                )
                .await
            })
            .await?;
            return Err(dispatch_error);
        }
        let file_recovery_registration =
            artifact_pre_send!(self.prepare_file_recovery_registration(&plan).await);
        let authz = AuthorizationBlock {
            file_recovery_registration,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-artifact".into()),
            },
            orchestrator_grants: vec![orchestrator_grant.into()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30))),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: artifact_pre_send!(serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode artifact plan: {encode_error}"),
                    false,
                    false,
                )
            })),
            authz,
        };
        let frame = artifact_pre_send!(
            SignalingModel::new_request(
                SignalingType::DispatchComputerAction,
                None,
                Some(&wrapper),
            )
            .map_err(|frame_error| {
                error(
                    AgentErrorKind::TransportError,
                    format!("failed to build artifact frame: {frame_error}"),
                    false,
                    false,
                )
            })
        );
        let mut frame = frame;
        frame.request_id = generation.clone();
        let text = artifact_pre_send!(serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode artifact frame: {encode_error}"),
                false,
                false,
            )
        }));
        artifact_pre_send!(
            store
                .bind_computer_transport(
                    &self.target_connection_id,
                    &plan,
                    &session,
                    call,
                    self.model_egress_policy.as_ref()
                )
                .await
                .map_err(|_| error(
                    AgentErrorKind::Internal,
                    "failed to freeze original Computer Action transport",
                    false,
                    false
                ))
        );
        let (completion_tx, completion_rx) = oneshot::channel();
        if !global_computer_action_pending().register(
            generation.clone(),
            self.target_connection_id.clone(),
            completion_tx,
        ) {
            let dispatch_error = error(
                AgentErrorKind::Internal,
                "duplicate artifact execution generation",
                false,
                false,
            );
            desk_diagnose_core::future::boxed(|| async {
                record_computer_action_pre_send_failure(
                    &store,
                    &dispatch_id,
                    &server_call_id,
                    now_unix_ms,
                    &dispatch_error,
                )
                .await
            })
            .await?;
            return Err(dispatch_error);
        }
        if self.selected_device_fence.is_some() {
            store.validate_claimed_dispatch_for_target(&dispatch_id, prepare(), self.selected_device_fence.as_ref()).await.map_err(|_| error(AgentErrorKind::PermissionDenied, "Device action authority changed before dispatch", false, true))?;
        }
        let sent = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
            .await
            .text(text)
            .await
            .is_ok();
        desk_diagnose_core::future::boxed(|| async {
            self.finish_computer_action(&store, call, &plan, completion_rx, sent, true)
                .await
        })
        .await
            }).await
        }).await
        }).await
        }).await
    }

    #[cfg(test)]
    fn browser_action_from_call(
        call: &ToolCall,
        server_call_id: &str,
    ) -> Result<BrowserActionRequest, AgentError> {
        desk_diagnose_core::provider_preflight::browser_action_from_call(call, server_call_id)
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    fn authorize_and_execute_browser<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_browser_inner(call))
    }

    async fn authorize_and_execute_browser_inner(
        &self,
        call: &ToolCall,
    ) -> Result<ExecOutcome, AgentError> {
        let surface = self.selected_browser_surface.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "no fresh browser surface is available for this turn",
                false,
                true,
            )
        })?;
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "browser Provider is not registered",
                    false,
                    true,
                )
            })?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered browser capability has a Provider");
        let slack_input = if call.name == "prepare_slack_message" {
            let input: SlackWebDraftHandoffInput = serde_json::from_str(&call.arguments_json)
                .map_err(|decode_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!("invalid Slack Web handoff input: {decode_error}"),
                        false,
                        true,
                    )
                })?;
            input.validate().map_err(|validation_error| {
                error(
                    AgentErrorKind::InvalidInput,
                    format!("invalid Slack Web handoff input: {validation_error}"),
                    false,
                    true,
                )
            })?;
            Some(input)
        } else {
            None
        };
        let gmail_input = if call.name == "prepare_gmail_draft" {
            let input: GmailWebDraftHandoffInput = serde_json::from_str(&call.arguments_json)
                .map_err(|decode_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!("invalid Gmail Web handoff input: {decode_error}"),
                        false,
                        true,
                    )
                })?;
            input.validate().map_err(|validation_error| {
                error(
                    AgentErrorKind::InvalidInput,
                    format!("invalid Gmail Web handoff input: {validation_error}"),
                    false,
                    true,
                )
            })?;
            Some(input)
        } else {
            None
        };
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "invalid browser preflight clock",
                false,
                false,
            )
        })?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let evaluated = desk_diagnose_core::provider_preflight::BrowserCallPreflight::build(
            &self.provider_registry,
            ProductSurface::OssPersonalOwner,
            call,
            &server_call_id,
            &surface,
            now_unix_ms,
        )
        .inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        if self.selected_device_fence.is_some() {
            evaluated.require_device_page(&session, &self.target_device_id, now_unix_ms)?;
        }
        let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            target_device_id: &self.target_device_id,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let call_authority = evaluated.grant_call(&subject)?;
        let request = evaluated.request().clone();
        let canonical_input_json = evaluated.canonical_input_json().to_string();
        let canonical_input_digest_sha256 =
            call_authority.canonical_input_digest_sha256.to_string();
        let resource_scope = call_authority.resource_scope.to_vec();
        let operation_scope = call_authority.operation_scope.to_vec();
        let export_destinations = call_authority.export_destinations.to_vec();
        let risk_tier = call_authority.risk_tier;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        desk_diagnose_core::future::phase(|| async {
            let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_grant_id(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared browser authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                existing
            } else if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
            } else if browser_policy_auto_authorized(risk_tier) {
                let grant_id = format!(
                    "policy-auto-browser-{:x}",
                    Sha256::digest(
                        format!("{}:{}:{}", self.run_id, self.turn_id, call.id).as_bytes()
                    )
                );
                let grant = CapabilityGrant {
                    schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
                    grant_id: grant_id.clone(),
                    actor_id: self.actor_id.clone(),
                    run_id: self.run_id.clone(),
                    input_revision: session.input_revision,
                    surface: ProductSurface::OssPersonalOwner,
                    target_device_id: self.target_device_id.clone(),
                    target_session_id: None,
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: call.name.clone(),
                    tool_schema_version: capability.wire.input_schema_version,
                    effect: capability.wire.effect,
                    risk_tier,
                    resource_scope: resource_scope.clone(),
                    operation_scope: operation_scope.clone(),
                    export_destinations: export_destinations.clone(),
                    allowed_envelope_ids: Vec::new(),
                    use_policy: CapabilityGrantUsePolicy::OneShotExact,
                    canonical_input_digest_sha256: Some(canonical_input_digest_sha256.clone()),
                    issued_by: CapabilityGrantIssuer::PolicyAuto,
                    issued_at_unix_ms: now_unix_ms,
                    expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
                    remaining_uses: 1,
                    limits: CapabilityGrantLimits {
                        max_bytes_per_call: capability.wire.limits.max_output_bytes,
                        max_items_per_call: capability.wire.limits.max_objects,
                        max_calls: 1,
                    },
                    policy_revision: self.policy_revision,
                    readiness_revision: self.readiness_revision,
                    revoked_at_unix_ms: None,
                    revoked_reason: None,
                };
                desk_diagnose_core::future::boxed(|| async { store.issue(&grant).await })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to issue browser policy-auto grant: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                grant_id
            } else {
                {
                    let grants = desk_diagnose_core::future::boxed(|| async {
                        store
                            .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to load browser grants: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                    match desk_diagnose_core::capability_grant::select_grant(
                        &grants,
                        &call_authority,
                        session.trigger_origin,
                    ) {
                        desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                            grant.grant_id.clone()
                        }
                        desk_diagnose_core::capability_grant::GrantSelection::Required {
                            input_mismatch,
                        } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                        desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                            return Err(error(
                                AgentErrorKind::PermissionDenied,
                                "browser action requires an active approved capability grant",
                                false,
                                true,
                            ));
                        }
                    }
                }
            };
            if slack_input.is_some() || gmail_input.is_some() {
                let site = if gmail_input.is_some() {
                    "gmail"
                } else {
                    "slack"
                };
                let destination = export_destinations
                    .first()
                    .expect("Web communication handoff has one fixed destination")
                    .clone();
                let source_envelope_id = format!("{site}-source-{server_call_id}");
                let source = DataEnvelope {
                    schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
                    envelope_id: source_envelope_id.clone(),
                    content: ContentRef::ImmutableBlob {
                        blob_id: format!("{site}-input-{server_call_id}"),
                        sha256: canonical_input_digest_sha256.clone(),
                        size_bytes: canonical_input_json.len() as u64,
                        media_type: "application/json".into(),
                    },
                    provenance: DataProvenance {
                        source_provider_id: provider.wire.provider_id.clone(),
                        source_tool_name: call.name.clone(),
                        source_object_id: Some(server_call_id.clone()),
                        source_envelope_ids: Vec::new(),
                    },
                    sensitivity: Sensitivity::Sensitive,
                    allowed_destinations: Vec::new(),
                    retention: RetentionBoundary {
                        expires_at_unix_ms: Some(now_unix_ms.saturating_add(60_000)),
                        delete_with_run: true,
                    },
                };
                let (exported, _) = authorize_export(
                    &source,
                    &format!("{site}-export-{server_call_id}"),
                    &ExportDataAuthorization {
                        authorization_id: grant_id.clone(),
                        source_envelope_ids: vec![source_envelope_id],
                        destination: destination.clone(),
                        max_sensitivity: Sensitivity::Sensitive,
                        expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
                        max_bytes: capability.wire.limits.max_input_bytes,
                    },
                    now_unix_ms,
                )
                .map_err(|authorization_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!(
                            "Web communication sink authorization failed: {authorization_error}"
                        ),
                        false,
                        true,
                    )
                })?;
                DefaultSinkAuthorizer
                .authorize(
                    &destination,
                    &[SinkInput {
                        envelope: &exported,
                        bytes: canonical_input_json.as_bytes(),
                    }],
                    now_unix_ms,
                    capability.wire.limits.max_input_bytes as usize,
                )
                .map_err(|authorization_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!(
                            "Web communication sink projection was rejected: {authorization_error}"
                        ),
                        false,
                        true,
                    )
                })?;
            }
            desk_diagnose_core::future::phase(|| async {
                let prepare = || PrepareCapabilityCall {
                    grant_id: &grant_id,
                    call_id: &server_call_id,
                    turn_id: &self.turn_id,
                    input_revision: session.input_revision,
                    input_watermark: session.latest_input_seq,
                    generation: 1,
                    canonical_input_json: &canonical_input_json,
                    call: call_authority.clone(),
                    exemption: None,
                };
                let prepared = desk_diagnose_core::future::boxed(|| async {
                    store
                        .prepare_outcome(prepare(), &self.provider_registry)
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("browser call authorization failed: {db_error}"),
                        false,
                        true,
                    )
                })?;
                let prepared = match prepared {
                    crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                        self.observe_ready(call, &session, work.work_id);
                        work
                    }
                    crate::capability_grant_store::CapabilityPreparation::PermissionRequired(
                        request,
                    ) => {
                        self.observed(call).stage(
                            desk_diagnose_core::model_observability::Stage::Preflight,
                            desk_diagnose_core::model_observability::StageOutcome::Passed,
                        );
                        self.observed(call).permission(
                            desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                        );
                        return Ok(ExecOutcome::PermissionRequired { request });
                    }
                };
                let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_intent_for_target(
                            prepare(),
                            self.selected_device_fence.as_ref(),
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("browser dispatch authorization failed: {db_error}"),
                        false,
                        true,
                    )
                })? {
                    DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
                    DispatchIntentResult::SupersededBeforeIntent { .. } => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "browser call was superseded by newer user input",
                            false,
                            true,
                        ));
                    }
                    DispatchIntentResult::RevokedBeforeIntent { .. } => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "browser grant was revoked before dispatch",
                            false,
                            true,
                        ));
                    }
                };
                desk_diagnose_core::future::phase(|| async {
                    let claimed = match desk_diagnose_core::future::boxed(|| async {
                        store.claim_dispatch(&dispatch_id, now_unix_ms).await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to claim browser dispatch: {db_error}"),
                            false,
                            false,
                        )
                    })? {
                        DispatchClaimResult::Claimed(payload) => payload,
                        DispatchClaimResult::OutcomeUnknown { .. } => {
                            return Ok(ExecOutcome::Unknown(
                                desk_diagnose_core::session::ActionIdentity::new(
                                    prepared.work_id,
                                    &server_call_id,
                                    &dispatch_id,
                                    desk_diagnose_core::session::WorkKind::ComputerAction,
                                ),
                            ));
                        }
                    };

                    macro_rules! browser_pre_send {
                        ($result:expr) => {
                            match $result {
                                Ok(value) => value,
                                Err(dispatch_error) => {
                                    desk_diagnose_core::future::boxed(|| {
                                        record_computer_action_pre_send_failure(
                                            &store,
                                            &dispatch_id,
                                            &server_call_id,
                                            now_unix_ms,
                                            &dispatch_error,
                                        )
                                    })
                                    .await?;
                                    return Err(dispatch_error);
                                }
                            }
                        };
                    }

                    let readiness = browser_pre_send!(
                        crate::computer_use_readiness::global_computer_use_readiness_cache()
                            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                            .ok_or_else(|| {
                                error(
                                    AgentErrorKind::TargetOffline,
                                    "browser readiness expired before dispatch",
                                    false,
                                    true,
                                )
                            })
                    );
                    let generation = dispatch_id.clone();
                    let plan = SealedComputerActionPlan {
            turn_scope: self.selected_device_fence.as_ref()
                .map(desk_diagnose_core::action_turn_fence::AgentTurnFence::computer_action_scope)
                .transpose()?,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness.readiness.interactive_session_incarnation,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::BrowserExtension,
                version: desk_diagnose_core::ai_agent::BROWSER_EXTENSION_ADAPTER_VERSION.into(),
            },
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
            timeout_ms: 30_000,
            actions: vec![ComputerActionStep {
                target: surface,
                action: ComputerActionKind::Browser(request),
                before_summary:
                    "browser surface is bound to the approved profile and page revision".into(),
                after_intent: if gmail_input.is_some() {
                    "fill one Gmail Web To/Subject/Body set and stop without activating Send".into()
                } else if slack_input.is_some() {
                    "fill one Slack Web composer and stop without activating Send".into()
                } else {
                    "perform one closed semantic browser action".into()
                },
                verification: if gmail_input.is_some() {
                    "read back the exact Gmail To/Subject/Body values and return ManualOnly handoff"
                        .into()
                } else if slack_input.is_some() {
                    "read back the exact Slack composer value and return ManualOnly handoff".into()
                } else {
                    "return only a typed page-bound semantic result".into()
                },
            }],
        };
                    browser_pre_send!(plan.validate().map_err(|validation_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to seal browser plan: {validation_error}"),
                            false,
                            false,
                        )
                    }));
                    let target = browser_pre_send!({
                        let map = self.connections.read().await;
                        let target = if self.selected_device_fence.is_some() {
                            map.current_oss_server(&self.target_device_id)
                                .filter(|state| {
                                    state.model.connection_id == self.target_connection_id
                                        && request_devices::selected_read_connection(state)
                                })
                        } else {
                            map.get(&self.target_connection_id)
                        };
                        target.cloned().ok_or_else(|| {
                            error(
                                AgentErrorKind::TargetOffline,
                                "target host is not connected",
                                false,
                                true,
                            )
                        })
                    });
                    let audience = browser_pre_send!(target.client_id.clone().ok_or_else(|| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "target host has no bound client id",
                            false,
                            false,
                        )
                    }));
                    if audience != self.target_device_id {
                        let dispatch_error = error(
                            AgentErrorKind::PermissionDenied,
                            "target device binding changed before browser dispatch",
                            false,
                            false,
                        );
                        desk_diagnose_core::future::boxed(|| async {
                            record_computer_action_pre_send_failure(
                                &store,
                                &dispatch_id,
                                &server_call_id,
                                now_unix_ms,
                                &dispatch_error,
                            )
                            .await
                        })
                        .await?;
                        return Err(dispatch_error);
                    }
                    let max_risk = match risk_tier {
                        CapabilityRiskTier::R0 | CapabilityRiskTier::R1 => {
                            desk_agent_protocol::RiskLevel::Low
                        }
                        CapabilityRiskTier::R2 => desk_agent_protocol::RiskLevel::Medium,
                        CapabilityRiskTier::R3 => desk_agent_protocol::RiskLevel::High,
                    };
                    let authz = AuthorizationBlock {
                        file_recovery_registration: None,
                        version: AUTHORIZATION_BLOCK_VERSION,
                        exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
                        scope: AgentScope {
                            granted: vec![capability.required_capability],
                            expires_at: None,
                            policy_name: Some("oss-ai-agent-browser".into()),
                        },
                        orchestrator_grants: vec![capability.wire.capability_id.clone()],
                        max_risk,
                        actor: AuthzActor {
                            user_id: self.actor_id.parse().ok(),
                        },
                        device: AuthzDevice { device_id: None },
                        request_id: generation.clone(),
                        session_id: Some(self.run_id.clone()),
                        expires_at: Some(
                            desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
                        ),
                        issuer: "signal".into(),
                        audience,
                        signature: None,
                    };
                    let wrapper = AuthorizedControlPayload {
                        inner: browser_pre_send!(serde_json::to_value(&plan).map_err(
                            |encode_error| {
                                error(
                                    AgentErrorKind::Internal,
                                    format!("failed to encode browser plan: {encode_error}"),
                                    false,
                                    false,
                                )
                            }
                        )),
                        authz,
                    };
                    let mut frame = browser_pre_send!(
                        SignalingModel::new_request(
                            SignalingType::DispatchComputerAction,
                            None,
                            Some(&wrapper),
                        )
                        .map_err(|frame_error| {
                            error(
                                AgentErrorKind::TransportError,
                                format!("failed to build browser frame: {frame_error}"),
                                false,
                                false,
                            )
                        })
                    );
                    frame.request_id = generation.clone();
                    let text =
                        browser_pre_send!(serde_json::to_string(&frame).map_err(|encode_error| {
                            error(
                                AgentErrorKind::TransportError,
                                format!("failed to encode browser frame: {encode_error}"),
                                false,
                                false,
                            )
                        }));
                    let durable = !matches!(
                        capability.wire.execution_policy,
                        ExecutionPolicy::InlineOnly
                    );
                    if durable {
                        browser_pre_send!(
                            store
                                .bind_computer_transport(
                                    &self.target_connection_id,
                                    &plan,
                                    &session,
                                    call,
                                    self.model_egress_policy.as_ref()
                                )
                                .await
                                .map_err(|_| {
                                    error(
                                        AgentErrorKind::Internal,
                                        "failed to freeze original Computer Action transport",
                                        false,
                                        false,
                                    )
                                })
                        );
                    }
                    let (completion_tx, completion_rx) = oneshot::channel();
                    if !global_computer_action_pending().register(
                        generation.clone(),
                        self.target_connection_id.clone(),
                        completion_tx,
                    ) {
                        let dispatch_error = error(
                            AgentErrorKind::Internal,
                            "duplicate browser execution generation",
                            false,
                            false,
                        );
                        desk_diagnose_core::future::boxed(|| async {
                            record_computer_action_pre_send_failure(
                                &store,
                                &dispatch_id,
                                &server_call_id,
                                now_unix_ms,
                                &dispatch_error,
                            )
                            .await
                        })
                        .await?;
                        return Err(dispatch_error);
                    }
                    if self.selected_device_fence.is_some() {
                        browser_pre_send!(
                            store
                                .validate_claimed_dispatch_for_target(
                                    &dispatch_id,
                                    prepare(),
                                    self.selected_device_fence.as_ref(),
                                )
                                .await
                                .map_err(|_| error(
                                    AgentErrorKind::PermissionDenied,
                                    "Selected browser action no longer has authority",
                                    false,
                                    true,
                                ))
                        );
                    }
                    let sent = desk_diagnose_core::future::boxed(|| async {
                        target.session.write().await
                    })
                    .await
                    .text(text)
                    .await
                    .is_ok();
                    desk_diagnose_core::future::boxed(|| async {
                        self.finish_computer_action(
                            &store,
                            call,
                            &plan,
                            completion_rx,
                            sent,
                            durable,
                        )
                        .await
                    })
                    .await
                })
                .await
            })
            .await
        })
        .await
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    fn authorize_and_execute_outlook_handoff<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_outlook_handoff_inner(call))
    }

    async fn authorize_and_execute_outlook_handoff_inner(
        &self,
        call: &ToolCall,
    ) -> Result<ExecOutcome, AgentError> {
        let surface_ref = self.selected_outlook_surface.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "no fresh Outlook (new) application surface is available for this turn",
                false,
                true,
            )
        })?;
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Outlook handoff Provider is not registered",
                    false,
                    true,
                )
            })?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        let initial_readiness =
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "Outlook readiness expired before request sealing",
                        false,
                        true,
                    )
                })?;
        if initial_readiness.readiness.revision != self.readiness_revision {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook readiness changed before request sealing",
                false,
                true,
            ));
        }
        let interactive_session_incarnation = initial_readiness
            .readiness
            .interactive_session_incarnation
            .clone();
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered Outlook capability has a Provider");
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input(call)?;
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let evaluated = desk_diagnose_core::provider_preflight::OutlookCallPreflight::build(
            &self.provider_registry,
            ProductSurface::OssPersonalOwner,
            call,
            &server_call_id,
            &self.run_id,
            &self.target_device_id,
            &interactive_session_incarnation,
            self.readiness_revision,
            &surface_ref,
            now_unix_ms,
        )
        .inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        if evaluated.canonical_input_json() != canonical_input_json {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook canonical input changed during request sealing",
                false,
                false,
            ));
        }
        let request = evaluated.request().clone();
        let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            target_device_id: &self.target_device_id,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let call_authority = evaluated.grant_call(&subject)?;
        if call_authority.canonical_input_digest_sha256 != canonical_input_digest_sha256 {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook canonical input digest changed during request sealing",
                false,
                false,
            ));
        }
        let destination = call_authority
            .export_destinations
            .first()
            .cloned()
            .ok_or_else(|| {
                error(
                    AgentErrorKind::Internal,
                    "Outlook handoff has no fixed account destination",
                    false,
                    false,
                )
            })?;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared Outlook authority: {db_error}"),
                false,
                false,
            )
        })? {
            existing
        } else if session.trigger_origin
            == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
        {
            crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
        } else {
            {
                let grants = desk_diagnose_core::future::boxed(|| async {
                    store
                        .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to load Outlook grants: {db_error}"),
                        false,
                        false,
                    )
                })?;
                match desk_diagnose_core::capability_grant::select_grant(
                    &grants,
                    &call_authority,
                    session.trigger_origin,
                ) {
                    desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                        grant.grant_id.clone()
                    }
                    desk_diagnose_core::capability_grant::GrantSelection::Required {
                        input_mismatch,
                    } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                    desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "Outlook draft handoff requires an active exact WriteExternalDraft grant",
                            false,
                            true,
                        ));
                    }
                }
            }
        };

        // The exact canonical tool bytes cross into an external, potentially
        // cloud-synchronised draft sink. Expand their destination only under
        // the matched grant, then run the unified sink check before dispatch.
        let source_envelope_id = format!("outlook-source-{server_call_id}");
        let source = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: source_envelope_id.clone(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("outlook-input-{server_call_id}"),
                sha256: canonical_input_digest_sha256.clone(),
                size_bytes: canonical_input_json.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: provider.wire.provider_id.clone(),
                source_tool_name: call.name.clone(),
                source_object_id: Some(server_call_id.clone()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(now_unix_ms.saturating_add(60_000)),
                delete_with_run: true,
            },
        };
        let (exported, _) = authorize_export(
            &source,
            &format!("outlook-export-{server_call_id}"),
            &ExportDataAuthorization {
                authorization_id: grant_id.clone(),
                source_envelope_ids: vec![source_envelope_id],
                destination: destination.clone(),
                max_sensitivity: Sensitivity::Sensitive,
                expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
                max_bytes: capability.wire.limits.max_input_bytes,
            },
            now_unix_ms,
        )
        .map_err(|authorization_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Outlook sink authorization failed: {authorization_error}"),
                false,
                true,
            )
        })?;
        DefaultSinkAuthorizer
            .authorize(
                &destination,
                &[SinkInput {
                    envelope: &exported,
                    bytes: canonical_input_json.as_bytes(),
                }],
                now_unix_ms,
                capability.wire.limits.max_input_bytes as usize,
            )
            .map_err(|authorization_error| {
                error(
                    AgentErrorKind::PermissionDenied,
                    format!("Outlook sink projection was rejected: {authorization_error}"),
                    false,
                    true,
                )
            })?;

        // Re-resolve all mutable target/session bindings before creating the
        // durable dispatch intent. After intent, any transport uncertainty is
        // OutcomeUnknown and the one-shot grant is never restored.
        let dispatch_readiness =
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "Outlook readiness expired before dispatch intent",
                        false,
                        true,
                    )
                })?;
        if dispatch_readiness.readiness.revision != self.readiness_revision
            || dispatch_readiness.readiness.interactive_session_incarnation
                != interactive_session_incarnation
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook readiness or interactive session changed before dispatch intent",
                false,
                true,
            ));
        }
        let target = {
            let map =
                desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
            map.get(&self.target_connection_id).cloned()
        }
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                false,
                true,
            )
        })?;
        let audience = target.client_id.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "target host has no bound client id",
                false,
                false,
            )
        })?;
        if audience != self.target_device_id {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "target device binding changed before Outlook dispatch intent",
                false,
                false,
            ));
        }

        let prepare = || PrepareCapabilityCall {
            grant_id: &grant_id,
            call_id: &server_call_id,
            turn_id: &self.turn_id,
            input_revision: session.input_revision,
            input_watermark: session.latest_input_seq,
            generation: 1,
            canonical_input_json: &canonical_input_json,
            call: call_authority.clone(),
            exemption: None,
        };
        let prepared = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Outlook handoff authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        let prepared = match prepared {
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready(call, &session, work.work_id);
                work
            }
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
                self.observed(call).stage(
                    desk_diagnose_core::model_observability::Stage::Preflight,
                    desk_diagnose_core::model_observability::StageOutcome::Passed,
                );
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                );
                return Ok(ExecOutcome::PermissionRequired { request });
            }
        };
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store
                .record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref())
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Outlook dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Outlook handoff was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Outlook grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        let claimed = match desk_diagnose_core::future::boxed(|| async {
            store.claim_dispatch(&dispatch_id, now_unix_ms).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim Outlook dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(payload) => payload,
            DispatchClaimResult::OutcomeUnknown { .. } => {
                return Ok(ExecOutcome::Unknown(
                    desk_diagnose_core::session::ActionIdentity::new(
                        prepared.work_id,
                        server_call_id,
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::ComputerAction,
                    ),
                ));
            }
        };
        let generation = dispatch_id.clone();
        let plan = SealedComputerActionPlan {
        turn_scope: self.selected_device_fence.as_ref().map(|held| held.computer_action_scope()).transpose()?,
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        work_id: claimed.work_id.to_string(),
        action_request_id: server_call_id.clone(),
        execution_generation: generation.clone(),
        device_id: self.target_device_id.clone(),
        interactive_session_incarnation,
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::OutlookNewMailto,
            version:
                desk_diagnose_core::ai_agent::OUTLOOK_NEW_MAILTO_ADAPTER_VERSION
                    .into(),
        },
        approval_id: grant_id.clone(),
        approved_actor_id: self.actor_id.clone(),
        draft_hash: canonical_input_digest_sha256.clone(),
        expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
        timeout_ms: 30_000,
        actions: vec![ComputerActionStep {
            target: surface_ref,
            action: ComputerActionKind::Communication(request),
            before_summary: "the reviewed Outlook (new) mailto handler is ready in the current interactive session".into(),
            after_intent: "open one bounded compose surface and stop before send".into(),
            verification: "return only AssistiveUnverified ManualOnly HandedOffToUser".into(),
        }],
    };
        plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal Outlook handoff plan: {validation_error}"),
                false,
                false,
            )
        })?;
        let authz = AuthorizationBlock {
            file_recovery_registration: None,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![capability.required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-outlook-handoff".into()),
            },
            orchestrator_grants: vec![capability.wire.capability_id.clone()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
            )),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode Outlook handoff plan: {encode_error}"),
                    false,
                    false,
                )
            })?,
            authz,
        };
        let mut frame = SignalingModel::new_request(
            SignalingType::DispatchComputerAction,
            None,
            Some(&wrapper),
        )
        .map_err(|frame_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to build Outlook handoff frame: {frame_error}"),
                false,
                false,
            )
        })?;
        frame.request_id = generation.clone();
        let text = serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode Outlook handoff frame: {encode_error}"),
                false,
                false,
            )
        })?;
        desk_diagnose_core::future::boxed(|| async {
            store
                .bind_computer_transport(
                    &self.target_connection_id,
                    &plan,
                    &session,
                    call,
                    self.model_egress_policy.as_ref(),
                )
                .await
        })
        .await
        .map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "failed to freeze original Computer Action transport",
                false,
                false,
            )
        })?;
        let (completion_tx, completion_rx) = oneshot::channel();
        if !global_computer_action_pending().register(
            generation.clone(),
            self.target_connection_id.clone(),
            completion_tx,
        ) {
            return Err(error(
                AgentErrorKind::Internal,
                "duplicate Outlook execution generation",
                false,
                false,
            ));
        }
        if self.selected_device_fence.is_some() {
            store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                )
                .await
                .map_err(|_| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        "Device action authority changed before dispatch",
                        false,
                        true,
                    )
                })?;
        }
        let sent = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
            .await
            .text(text)
            .await
            .is_ok();
        desk_diagnose_core::future::boxed(|| async {
            self.finish_computer_action(&store, call, &plan, completion_rx, sent, true)
                .await
        })
        .await
    }

    #[inline(never)]
    fn invoke<'a>(
        &'a self,
        call: &'a ToolCall,
        grant: &'a CapabilityGrant,
        authority_expiry: u64,
    ) -> std::pin::Pin<
        Box<impl std::future::Future<Output = Result<ToolRunOutput, ProviderInvokeError>> + 'a>,
    > {
        Box::pin(self.invoke_inner(call, grant, authority_expiry))
    }

    async fn invoke_inner(
        &self,
        call: &ToolCall,
        grant: &CapabilityGrant,
        authority_expiry: u64,
    ) -> Result<ToolRunOutput, ProviderInvokeError> {
        if call.name == WEB_FETCH_TOOL_NAME {
            let validated = validate_fetch_arguments(call)?;
            let max_fetch_bytes = crate::web_research_policy::max_fetch_bytes(&self.db).await;
            return desk_diagnose_core::future::boxed(|| async {
                fetch_public_web_page(validated, max_fetch_bytes).await
            })
            .await
            .map_err(Into::into);
        }
        if call.name == WEB_SEARCH_TOOL_NAME {
            let validated = validate_search_call(call, &self.current_user_message)?;
            let config =
                desk_diagnose_core::future::boxed(|| async { self.current_search_config().await })
                    .await?;
            return desk_diagnose_core::future::boxed(|| async {
                search_public_web(&config, validated, &call.id).await
            })
            .await
            .map_err(Into::into);
        }
        let (capability, mut input) = build_read_operation(call)?;
        if capability == desk_agent_protocol::Capability::OfficeDocumentInspect
            && self.selected_device_fence.is_none()
        {
            let document = self.selected_office_document.clone().ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "no exact paired Excel document was selected for this turn",
                    false,
                    true,
                )
            })?;
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::OfficeDocumentInspect(OfficeInspectParams {
                    document: Some(document),
                    selection_only: true,
                    max_objects: 16,
                    max_bytes: 256 * 1024,
                }),
            });
        }
        let is_iwork_batch_inspect = matches!(
            call.name.as_str(),
            "inspect_numbers_file" | "inspect_pages_file" | "inspect_keynote_file"
        );
        if is_iwork_batch_inspect
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            let file = exact_selected_batch_file(&self.selected_file_roots)?;
            let requested_max_bytes = match &input {
                OperationInput::ReadContext(ReadContextInput {
                    kind:
                        ContextKind::SpreadsheetLiveInspect(params)
                        | ContextKind::DocumentLiveInspect(params)
                        | ContextKind::PresentationLiveInspect(params),
                }) => params.max_bytes,
                _ => {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "BatchDocument inspection received the wrong operation input",
                        false,
                        true,
                    )
                    .into());
                }
            };
            let params = LiveDocumentInspectParams {
                target: None,
                batch_file: Some(file),
                max_bytes: requested_max_bytes,
            };
            input = OperationInput::ReadContext(ReadContextInput {
                kind: match call.name.as_str() {
                    "inspect_numbers_file" => ContextKind::SpreadsheetLiveInspect(params),
                    "inspect_pages_file" => ContextKind::DocumentLiveInspect(params),
                    "inspect_keynote_file" => ContextKind::PresentationLiveInspect(params),
                    _ => unreachable!(),
                },
            });
        }
        let live_target = match capability {
            desk_agent_protocol::Capability::SpreadsheetLiveInspect => {
                self.selected_live_spreadsheet.clone()
            }
            desk_agent_protocol::Capability::DocumentLiveInspect => {
                self.selected_live_document.clone()
            }
            desk_agent_protocol::Capability::PresentationLiveInspect => {
                self.selected_live_presentation.clone()
            }
            _ => None,
        };
        if self.selected_device_fence.is_none()
            && matches!(
                capability,
                desk_agent_protocol::Capability::SpreadsheetLiveInspect
                    | desk_agent_protocol::Capability::DocumentLiveInspect
                    | desk_agent_protocol::Capability::PresentationLiveInspect
            )
            && !desk_diagnose_core::input_read_context::object_read::is_batch_document_read(
                &call.name,
            )
        {
            let target = live_target.ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "the selected iWork object is no longer available; refresh context",
                    false,
                    true,
                )
            })?;
            input = OperationInput::ReadContext(ReadContextInput {
                kind: match capability {
                    desk_agent_protocol::Capability::SpreadsheetLiveInspect => {
                        ContextKind::SpreadsheetLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            batch_file: None,
                            max_bytes: 256 * 1024,
                        })
                    }
                    desk_agent_protocol::Capability::DocumentLiveInspect => {
                        ContextKind::DocumentLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            batch_file: None,
                            max_bytes: 256 * 1024,
                        })
                    }
                    desk_agent_protocol::Capability::PresentationLiveInspect => {
                        ContextKind::PresentationLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            batch_file: None,
                            max_bytes: 256 * 1024,
                        })
                    }
                    _ => unreachable!(),
                },
            });
        }
        if capability == desk_agent_protocol::Capability::FileMetadataRead
            && self.selected_device_fence.is_none()
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            if self.selected_file_roots.is_empty() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no active file attachment was selected for this turn",
                    false,
                    true,
                )
                .into());
            }
            let requested = match &input {
                OperationInput::ReadContext(ReadContextInput {
                    kind: ContextKind::FileMetadataInspect(params),
                }) => params.clone(),
                _ => {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "file metadata capability received the wrong operation input",
                        false,
                        true,
                    )
                    .into());
                }
            };
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::FileMetadataInspect(FileMetadataInspectParams {
                    roots: self.selected_file_roots.clone(),
                    max_entries: requested.max_entries.min(256),
                    max_bytes: requested.max_bytes.min(64 * 1024),
                    enumerate_directories: true,
                    file_extensions: requested.file_extensions,
                    file_name: requested.file_name,
                    paginate: requested.paginate,
                    cursor: requested.cursor,
                    min_file_bytes: requested.min_file_bytes,
                    max_file_bytes: requested.max_file_bytes,
                    modified_after: requested.modified_after,
                    modified_before: requested.modified_before,
                }),
            });
        }
        if capability == desk_agent_protocol::Capability::FileContentRead
            && self.selected_device_fence.is_none()
            && desk_diagnose_core::provider_preflight::text_file::read_result_id(call)?.is_none()
        {
            let files = self
                .selected_file_roots
                .iter()
                .filter(|object_ref| object_ref.object_kind == ObjectKind::File)
                .cloned()
                .collect::<Vec<_>>();
            if files.len() != 1 {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "select exactly one regular file before reading its text",
                    false,
                    true,
                )
                .into());
            }
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::FileContentRead(FileContentReadParams {
                    file: files[0].clone(),
                    max_bytes: desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES,
                    selection:
                        desk_diagnose_core::provider_preflight::text_file::read_window::selection(
                            call,
                        )?,
                }),
            });
        }
        if capability == desk_agent_protocol::Capability::SpreadsheetFileInspect
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            let files = self.selected_spreadsheet_roots.clone();
            if files.is_empty() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "select at least one spreadsheet file or directory before inspecting it",
                    false,
                    true,
                )
                .into());
            }
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SpreadsheetFileInspect(SpreadsheetFileInspectParams {
                    files,
                    max_workbooks: 8,
                    max_sheets: 16,
                    max_rows: 200,
                    max_columns: 64,
                    max_bytes: 256 * 1024,
                }),
            });
        }
        if capability == desk_agent_protocol::Capability::SpreadsheetMergePreview
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            if self.selected_spreadsheet_roots.is_empty() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "select at least one spreadsheet file or directory before previewing a merge",
                    false,
                    true,
                )
                .into());
            }
            let OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SpreadsheetMergePreview(params),
            }) = input
            else {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "spreadsheet merge preview input is not typed",
                    false,
                    true,
                )
                .into());
            };
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SpreadsheetMergePreview(SpreadsheetMergePreviewParams {
                    files: self.selected_spreadsheet_roots.clone(),
                    ..params
                }),
            });
        }
        if capability == desk_agent_protocol::Capability::TerminalOutputRead
            && self.selected_device_fence.is_none()
        {
            if self.selected_terminal_roots.is_empty() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "no active terminal output attachment was selected for this turn",
                    false,
                    true,
                )
                .into());
            }
            input = OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::TerminalOutputInspect(TerminalOutputInspectParams {
                    roots: self.selected_terminal_roots.clone(),
                    max_bytes: 32 * 1024,
                }),
            });
        }
        desk_diagnose_core::observation_policy::require_device_observation(capability)?;
        let uses_selected_objects = self.uses_selected_objects(call)?;
        let object_expiry =
            if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)? {
                desk_diagnose_core::future::boxed(|| async {
                    self.validate_original_objects().await
                })
                .await?;
                let binding = self.object_binding()?;
                let result =
                    desk_diagnose_core::provider_preflight::text_file::ResultFileRead::build_for_device(
                        &desk_diagnose_core::future::boxed(|| async {
                            self.authoritative_session().await
                        })
                        .await?,
                        binding.device_id,
                        call,
                        binding.destination,
                        binding.now_unix_ms,
                    )?;
                let (_, mut bounded) = build_read_operation(call)?;
                result.bind(&mut bounded)?;
                input = bounded;
                Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                        result.valid_until_unix_ms as i64,
                    )
                    .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?
                    .to_rfc3339(),
                )
            } else if uses_selected_objects {
                desk_diagnose_core::future::boxed(|| async {
                    self.validate_original_objects().await
                })
                .await?;
                // Rebind from the model's original bounded request; legacy defaults
                // above cannot widen either the owner's or model's read limit.
                let (_, mut bounded) = build_read_operation(call)?;
                let binding = self.object_binding()?;
                binding.bind(call, &mut bounded)?;
                input = bounded;
                Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                        binding.expiry(call)?.min(authority_expiry) as i64,
                    )
                    .ok_or_else(|| {
                        error(
                            AgentErrorKind::Internal,
                            "invalid object expiry",
                            false,
                            false,
                        )
                    })?
                    .to_rfc3339(),
                )
            } else {
                None
            };
        if let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DocumentPreview(params),
        }) = &mut input
        {
            params.conversation_id = self.run_id.clone();
        }
        desk_diagnose_core::provider_preflight::read::limits::bind(
            &self.provider_registry,
            call,
            &mut input,
            &grant.limits,
        )?;
        let envelope_expiry = object_expiry
            .and_then(|expiry| {
                desk_utils::datetime::parse_rfc3339(&expiry)
                    .map(desk_agent_data_store::datetime::to_database)
                    .ok()
            })
            .and_then(|expiry| u64::try_from(expiry.timestamp_millis()).ok())
            .map_or(authority_expiry, |expiry| expiry.min(authority_expiry));
        let request_id = uuid::Uuid::new_v4().to_string();
        let envelope: desk_agent_protocol::ReadonlyAgentEnvelope = AgentEnvelope {
            protocol_version: ProtocolVersion::default(),
            request_id: RequestId(request_id.clone()),
            parent_task_id: None,
            target: TargetRef {
                device_id: self.target_device_id.clone(),
                session_id: None,
                worker_id: None,
            },
            actor: ActorRef {
                actor_type: ActorType::User,
                actor_id: self.actor_id.clone(),
            },
            caller: CallerRef {
                caller_type: CallerType::AiModel,
                model_provider: self.model_provider.clone(),
                model_name: self.model_name.clone(),
                adapter: Some("ai-agent-read-v1".into()),
            },
            scope: AgentScope {
                granted: vec![capability],
                expires_at: Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(envelope_expiry as i64)
                        .ok_or_else(|| {
                            error(
                                AgentErrorKind::Internal,
                                "invalid read authorization expiry",
                                false,
                                false,
                            )
                        })?
                        .to_rfc3339(),
                ),
                policy_name: Some("oss-ai-agent-read-only".into()),
            },
            operation: AgentOperation {
                risk_hint: None,
                input,
            },
            audit: AuditMeta {
                approval_id: None,
                reason: Some("AI Agent read-only observation".into()),
            },
        }
        .try_into()
        .map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "failed to construct read-only AI Agent envelope",
                false,
                false,
            )
        })?;
        let operation = desk_diagnose_core::device_privacy_prompt::read_operation(
            &envelope.operation.input.kind,
        );
        let request = RemoteToolRequest {
            request_id: request_id.clone(),
            tool_call_id: call.id.clone(),
            envelope,
        };
        let target = {
            let map =
                desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
            if self.selected_device_fence.is_some() {
                map.current_oss_server(&self.target_device_id)
                    .filter(|state| {
                        state.model.connection_id == self.target_connection_id
                            && request_devices::selected_read_connection(state)
                    })
                    .cloned()
            } else {
                map.get(&self.target_connection_id).cloned()
            }
        }
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                true,
                true,
            )
        })?;
        let (tx, rx) = oneshot::channel();
        if !self
            .pending
            .register(request_id.clone(), self.target_connection_id.clone(), tx)
        {
            return Err(error(
                AgentErrorKind::Internal,
                "duplicate remote tool request id",
                false,
                false,
            )
            .into());
        }
        let frame =
            SignalingModel::new_request(SignalingType::InvokeRemoteTool, None, Some(&request))
                .map_err(|e| {
                    error(
                        AgentErrorKind::TransportError,
                        format!("failed to build remote observation request: {e}"),
                        true,
                        true,
                    )
                })?;
        let text = serde_json::to_string(&frame).map_err(|e| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode remote observation request: {e}"),
                true,
                true,
            )
        })?;
        if let Err(e) = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
            .await
            .text(text)
            .await
        {
            self.pending.cancel(&request_id);
            return Err(error(
                AgentErrorKind::TransportError,
                format!("failed to send remote observation request: {e}"),
                true,
                true,
            )
            .into());
        }
        let output = match desk_diagnose_core::future::boxed(|| async {
            tokio::time::timeout(self.timeout, rx).await
        })
        .await
        {
            Ok(Ok(result)) => result?,
            Ok(Err(_)) => {
                self.pending.cancel(&request_id);
                return Err(error(
                    AgentErrorKind::TargetOffline,
                    "remote observation result channel closed",
                    true,
                    true,
                )
                .into());
            }
            Err(_) => {
                self.pending.cancel(&request_id);
                return Err(error(
                    AgentErrorKind::Timeout,
                    desk_diagnose_core::device_privacy_prompt::remote_wait_timeout(
                        desk_diagnose_core::device_privacy_prompt::Waiter::Device,
                        operation,
                        self.timeout,
                    ),
                    true,
                    true,
                )
                .into());
            }
        };
        let descriptor_limit = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Provider tool is no longer registered",
                    false,
                    true,
                )
            })?
            .wire
            .limits
            .max_output_bytes;
        let mut model_output = output.clone();
        model_output.document_preview = None;
        let encoded_output = serde_json::to_vec(&model_output).map_err(|_| {
            ProviderInvokeError::from(error(
                AgentErrorKind::Internal,
                "remote observation result cannot be measured",
                false,
                false,
            ))
        })?;
        let result_digest_sha256 = format!("{:x}", Sha256::digest(&encoded_output));
        let provider_outcome = match &output.outcome {
            AgentOutcome::Ok(_) => CapabilityDispatchOutcome::Succeeded,
            AgentOutcome::Err(_) => CapabilityDispatchOutcome::Failed,
        };
        if encoded_output.len() as u64 > grant.limits.max_bytes_per_call.min(descriptor_limit) {
            return Err(ProviderInvokeError::known(
                error(
                    AgentErrorKind::PermissionDenied,
                    "remote observation exceeded its authorized output limit",
                    false,
                    true,
                ),
                provider_outcome,
                result_digest_sha256,
            ));
        }
        if uses_selected_objects {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await
                .map_err(|error| {
                    ProviderInvokeError::known(
                        error,
                        provider_outcome,
                        result_digest_sha256.clone(),
                    )
                })?;
        }
        match output.outcome {
            AgentOutcome::Ok(value) => {
                let output = ToolRunOutput {
                    format: desk_diagnose_core::seam::ToolOutputFormat::operation(&value),
                    content: serde_json::to_string(&value).unwrap_or_else(|_| "{}".into()),
                    image_data_url: output.image.map(|image| image.data_url),
                    document_preview: output.document_preview,
                };
                desk_diagnose_core::provider_preflight::read::limits::validate_output(
                    &self.provider_registry,
                    call,
                    &output,
                    &grant.limits,
                )
                .map_err(|error| {
                    ProviderInvokeError::known(
                        error,
                        CapabilityDispatchOutcome::Succeeded,
                        result_digest_sha256.clone(),
                    )
                })?;
                Ok(ToolRunOutput {
                    format: desk_diagnose_core::seam::ToolOutputFormat::operation(&value),
                    content: desk_diagnose_core::ui_model_output::serialize(&value).map_err(
                        |_| {
                            ProviderInvokeError::known(
                                error(
                                    AgentErrorKind::Internal,
                                    "UI output serialization failed",
                                    false,
                                    true,
                                ),
                                CapabilityDispatchOutcome::Succeeded,
                                result_digest_sha256,
                            )
                        },
                    )?,
                    ..output
                })
            }
            AgentOutcome::Err(remote_error) => Err(ProviderInvokeError::known(
                remote_error,
                CapabilityDispatchOutcome::Failed,
                result_digest_sha256,
            )),
        }
    }
}

#[async_trait(?Send)]
impl ToolSeam for SignalAiAgentTools {
    async fn issue_reply_access(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> Result<Vec<desk_diagnose_core::external_tools::IssueAccess>, AgentError> {
        desk_diagnose_core::future::boxed(|| self.current_reply_access(session)).await
    }
    async fn prepare_issue_reply(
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
        desk_diagnose_core::future::boxed(|| self.read_request_device(session, call)).await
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
        let grants = SignalCapabilityGrantStore::new(self.db.clone())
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
                    vec![desk_agent_protocol::Capability::BrowserPageObserve]
                } else {
                    Vec::new()
                },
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
        path: &str,
    ) -> Result<desk_agent_protocol::computer_use::FileDirectoryResolveOutput, AgentError> {
        directory::resolve_candidate(
            self.connections.as_ref(),
            &self.target_connection_id,
            &self.actor_id,
            &self.target_device_id,
            path,
        )
        .await
    }
    async fn resolve_request_device_directory(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        target_ref: &str,
        path: &str,
    ) -> Result<
        (
            String,
            desk_agent_protocol::computer_use::FileDirectoryResolveOutput,
        ),
        AgentError,
    > {
        self.directory_for_request_device(session, target_ref, path)
            .await
    }
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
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
        call.name == "browser_wait_for"
    }

    async fn run_read_versioned(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        version: Option<&desk_diagnose_core::action_version::ActionVersion>,
    ) -> ReadCompletion {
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
        if call.name != "browser_wait_for" {
            return ReadCompletion {
                outcome: self.read_outcome(call).await,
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
        if self.selected_device_fence.is_none()
            && desk_diagnose_core::request_devices::has_device_selector(call)
            && self
                .provider_registry
                .capability_for_tool(&call.name)
                .is_some_and(desk_diagnose_core::request_devices::selected_action_descriptor)
        {
            return self.execute_selected_action(call, ctx).await;
        }
        if call.name == desk_diagnose_core::exec_tools::EXEC_TOOL_NAME {
            return self.authorize_and_execute_command(call, ctx, None).await;
        }
        if matches!(
            call.name.as_str(),
            EXECUTE_CONFIRMED_UI_ACTION_TOOL
                | EXECUTE_BACKGROUND_INPUT_TOOL
                | EXECUTE_CONFIRMED_RAW_INPUT_TOOL
                | desk_diagnose_core::ai_agent::linux::OUTPUT_TOOL
                | "patch_live_spreadsheet_cell"
                | "replace_live_document_body"
                | "patch_live_presentation_slide"
                | "patch_numbers_copy"
                | "replace_pages_copy_body"
                | "patch_keynote_copy"
                | "patch_powerpoint_copy"
                | "replace_word_copy_body"
                | "patch_excel_copy"
                | desk_diagnose_core::provider_preflight::text_file::UPDATE_TEXT_TOOL
                | desk_diagnose_core::provider_preflight::text_file::DELETE_TEXT_TOOL
                | desk_diagnose_core::provider_preflight::text_file::RESTORE_TEXT_TOOL
                | COMMAND_RESTORE_TOOL
                | "launch_application"
        ) {
            return self.authorize_and_execute_semantic_action(call, ctx).await;
        }
        if matches!(
            call.name.as_str(),
            "browser_open_page"
                | "browser_navigate_page"
                | "browser_take_snapshot"
                | "browser_wait_for"
                | "browser_fill_form"
                | "browser_activate_element"
                | "prepare_gmail_draft"
                | "prepare_slack_message"
                | "send_gmail_message"
                | "send_slack_message"
        ) {
            return self.authorize_and_execute_browser(call).await;
        }
        if call.name == "prepare_outlook_draft" {
            return self.authorize_and_execute_outlook_handoff(call).await;
        }
        if !matches!(
            call.name.as_str(),
            desk_diagnose_core::tool_names::CREATE_TEXT_FILE
                | "create_workbook"
                | "create_formula_workbook"
                | "create_word_report"
                | "create_local_message_draft"
                | desk_diagnose_core::tool_names::CONVERT_DOCUMENT
        ) {
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "this AI Agent mutation is not enabled",
                )),
            });
        }
        self.authorize_and_execute_artifact(call).await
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

    async fn wait_for_task(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        action_request_id: &str,
        execution_id: &str,
    ) -> Result<WaitOutcome, AgentError> {
        if let Some(outcome) = desk_diagnose_core::future::boxed(|| async {
            SignalCapabilityGrantStore::new(self.db.clone())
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
        .map_err(|_| completion::invalid())?
        {
            return Ok(outcome);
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
            <crate::agent_exec::SignalAgentTools as ToolSeam>::wait_for_task(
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
            WaitOutcome::CompletedWithReceipt {
                action: receipt.action,
                original_call_id: task.tool_call_id,
                output,
                event_id: task.event_id,
                data_envelope: receipt.envelope,
            }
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
            | WaitOutcome::CompletedWithReceipt { output, .. } => {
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
            // A receipt-bearing Provider completion already has its own durable
            // lineage. It must not be recorded as a legacy command completion.
            WaitOutcome::StillRunning | WaitOutcome::FailedWithReceipt { .. } => {}
        }
        Ok(outcome)
    }

    async fn read_task_output(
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

    async fn stop_task(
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
        let browser_read = matches!(
            call.name.as_str(),
            "browser_take_snapshot" | "browser_wait_for"
        );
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
        let browser_result = call.name.starts_with("browser_");
        let created_artifact = serde_json::from_str::<ComputerActionCompleted>(&output.content)
            .ok()
            .and_then(|completion| match completion.output {
                Some(ComputerActionOutput::FileArtifact(artifact))
                    if artifact.validate().is_ok() =>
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
mod tests {
    use super::*;

    #[test]
    fn only_ai_reviewed_or_owner_decided_grants_release_secrets() {
        use desk_agent_protocol::capability_grant::CapabilityGrantIssuer;
        let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
            "child",
            "1",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-01T00:00:00Z",
        );
        session.agent_role = desk_diagnose_core::subagent::AgentRole::subagent_for_test("root");
        assert_eq!(
            secret_release(&session, &CapabilityGrantIssuer::UserDecision),
            Some(crate::agent_secrets::SecretRelease {
                owner: "1".into(),
                scope: "root".into(),
            })
        );
        let ai = CapabilityGrantIssuer::AiApproval(
            desk_agent_protocol::capability_grant::AiApprovalGrantProvenance {
                delegation_id: "delegation".into(),
                delegation_revision: 1,
                model_config_revision: 1,
                candidate_id: "candidate".into(),
                decision_event_id: "decision".into(),
                goal_id: None,
                goal_revision: None,
            },
        );
        assert!(secret_release(&session, &ai).is_some());
        for issuer in [
            CapabilityGrantIssuer::PolicyAuto,
            CapabilityGrantIssuer::OwnerNoReview(
                desk_agent_protocol::capability_grant::NoReviewGrantProvenance {
                    root_conversation_id: "root".into(),
                    mode_revision: 2,
                    confirmation_id: "confirmation".into(),
                    decision_event_id: "decision".into(),
                },
            ),
        ] {
            assert_eq!(secret_release(&session, &issuer), None, "{issuer:?}");
        }
    }
    #[test]
    fn file_restores_target_the_directory_they_restore_into() {
        let directory = ObjectRef {
            token: "directory".into(),
            snapshot_id: "generation".into(),
            object_kind: ObjectKind::Directory,
            expires_at: String::new(),
        };
        for action in [
            FilePatchAction::RestoreText {
                directory,
                file_name: "notes.txt".into(),
                recovery_id: "recovery".into(),
                expected_current: desk_agent_protocol::computer_use::RestoreExpectation::Absent,
            },
            FilePatchAction::RestoreCommandChanges {
                recovery_id: "recovery".into(),
                root: desk_agent_protocol::exec::ExecSnapshotRoot::Cwd {
                    path: "/repo".into(),
                },
                entries: vec![],
            },
        ] {
            assert_eq!(
                semantic_action_target_kind(&ComputerActionKind::File(action)),
                Some(ObjectKind::Directory)
            );
        }
    }

    #[test]
    fn browser_read_failure_preserves_result_and_delivery_identity() {
        let outcome = browser_read_outcome(ExecOutcome::Failed {
            output: ToolRunOutput {
                format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                content: "browser_reference_stale: read browser_take_snapshot".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: Some("failed-read-event".into()),
            data_envelope: None,
        })
        .unwrap();
        match outcome {
            ReadOutcome::Completed {
                output,
                ok,
                event_id,
                ..
            } => {
                assert!(!ok);
                assert!(output.content.contains("browser_reference_stale"));
                assert_eq!(event_id.as_deref(), Some("failed-read-event"));
            }
            other => panic!("expected completed failure, got {other:?}"),
        }
    }

    fn object_ref(token: &str, object_kind: ObjectKind) -> ObjectRef {
        ObjectRef {
            token: token.into(),
            snapshot_id: format!("snapshot-{token}"),
            object_kind,
            expires_at: "2099-01-01T00:00:00Z".into(),
        }
    }

    #[tokio::test]
    async fn office_batch_preflight_accepts_original_file_selection_or_result_without_live_selection()
     {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let tools_for = |roots| {
            SignalAiAgentTools::new(
                db.clone(),
                desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
                Arc::new(SharedConnectionMap::default()),
                Arc::new(SignalRemoteToolPendingStore::default()),
                "host".into(),
                "device".into(),
                "owner".into(),
                None,
                None,
                None,
                None,
                None,
                None,
                roots,
                vec![],
                vec![],
                None,
                None,
                "inspect selected file".into(),
                "run".into(),
                "turn".into(),
                1,
                1,
                vec![],
                30_000,
            )
        };
        for (name, arguments) in [
            (
                "inspect_excel_cell",
                r#"{"sheet_name":"Sheet1","address":"B2","max_bytes":4096}"#,
            ),
            ("inspect_word_file", r#"{"max_bytes":4096}"#),
            ("inspect_powerpoint_file", r#"{"max_bytes":4096}"#),
            ("inspect_numbers_file", r#"{"max_bytes":4096}"#),
            ("inspect_pages_file", r#"{"max_bytes":4096}"#),
            ("inspect_keynote_file", r#"{"max_bytes":4096}"#),
        ] {
            let call = ToolCall {
                id: "read".into(),
                name: name.into(),
                arguments_json: arguments.into(),
            };
            let (capability, _) = build_read_operation(&call).unwrap();
            assert!(
                tools_for(vec![object_ref("source", ObjectKind::File)])
                    .preflight_selected_context(&call, capability)
                    .is_ok()
            );
            let mut arguments: serde_json::Value =
                serde_json::from_str(&call.arguments_json).unwrap();
            arguments["file_result_call_id"] = "listing".into();
            arguments["entry_name"] = "source".into();
            let call = ToolCall {
                arguments_json: arguments.to_string(),
                ..call
            };
            // Candidate preflight accepts a result selector without user attachments.
            // Dispatch separately verifies its saved receipt, directory consent and grant.
            tools_for(vec![])
                .preflight_selected_context(&call, capability)
                .unwrap();
        }
        for name in [
            "inspect_live_spreadsheet",
            "inspect_live_document",
            "inspect_live_presentation",
        ] {
            let call = ToolCall {
                id: "live".into(),
                name: name.into(),
                arguments_json: "{}".into(),
            };
            let (capability, _) = build_read_operation(&call).unwrap();
            assert!(
                tools_for(vec![object_ref("source", ObjectKind::File)])
                    .preflight_selected_context(&call, capability)
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn web_fetch_preflight_allows_task_urls_without_message_provenance() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let tools = SignalAiAgentTools::new(
            db,
            desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
            Arc::new(SharedConnectionMap::default()),
            Arc::new(SignalRemoteToolPendingStore::default()),
            "host".into(),
            "device".into(),
            "owner".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            vec![],
            vec![],
            vec![],
            None,
            None,
            "Read official documentation".into(),
            "run".into(),
            "turn".into(),
            1,
            1,
            vec![],
            30_000,
        );
        for (url, valid) in [
            ("http://example.com/docs", true),
            ("https://example.com:8443/docs", true),
            ("ftp://example.com/docs", false),
            ("http://127.0.0.1/", false),
        ] {
            let call = ToolCall {
                id: "fetch".into(),
                name: WEB_FETCH_TOOL_NAME.into(),
                arguments_json: serde_json::json!({"url":url}).to_string(),
            };
            assert_eq!(
                tools
                    .preflight_selected_context(
                        &call,
                        desk_agent_protocol::Capability::WebResearchFetch
                    )
                    .is_ok(),
                valid
            );
        }
    }

    #[test]
    fn background_batch_preflight_targets_pass_signal_semantic_gate() {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        for input in [
            serde_json::json!({"kind":"scroll","position":{"x":300,"y":450},"horizontal_pixels":0,"vertical_pixels":-400}),
            serde_json::json!({"kind":"type_text","text":"hello"}),
            serde_json::json!({"kind":"key_press","key":"ArrowDown","modifiers":[]}),
            serde_json::json!({"kind":"click","position":{"x":300,"y":450}}),
            serde_json::json!({"kind":"double_click","position":{"x":300,"y":450}}),
        ] {
            let call = ToolCall {
                id: "background".into(),
                name: EXECUTE_BACKGROUND_INPUT_TOOL.into(),
                arguments_json: serde_json::json!({
                    "application":object_ref("app",ObjectKind::Application),
                    "target":object_ref("window",ObjectKind::Window),
                    "action":input,
                    "remaining_steps":[]
                })
                .to_string(),
            };
            let preflight =
                desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight::build(
                    &registry,
                    desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                    &call,
                    1_800_000_000_000,
                )
                .unwrap();
            assert_eq!(
                semantic_action_target_kind(&preflight.computer_action()),
                Some(preflight.target().object_kind)
            );
            assert_ne!(
                semantic_action_target_kind(&preflight.computer_action()),
                Some(ObjectKind::UiElement)
            );
        }
    }

    #[test]
    fn verified_read_label_rejects_changed_or_expired_result() {
        let output = ToolRunOutput {
            format: desk_diagnose_core::seam::ToolOutputFormat::Text,
            content: "bounded result".into(),
            image_data_url: None,
            document_preview: None,
        };
        let (_, digest_sha256) = tool_output_fingerprint(&output).unwrap();
        let verified = VerifiedReadLabel {
            digest_sha256,
            expires_at_unix_ms: 200,
            failed: false,
        };
        verify_read_label(&output, &verified, 199).unwrap();
        assert!(verify_read_label(&output, &verified, 200).is_err());
        assert!(
            verify_read_label(
                &ToolRunOutput {
                    format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                    content: "changed result".into(),
                    image_data_url: None,
                    document_preview: None,
                },
                &verified,
                199,
            )
            .is_err()
        );
    }

    #[test]
    fn failed_preview_uses_identical_provider_and_history_bytes_without_bypassing_labels() {
        let problem = error(
            AgentErrorKind::InvalidInput,
            "invalid action preview: missing action",
            false,
            true,
        );
        let frozen =
            desk_diagnose_core::model_input::error_output("preview_computer_action", &problem);
        assert!(frozen.content.contains("Structural example"));
        let (_, digest_sha256) = tool_output_fingerprint(&frozen).unwrap();
        let verified = VerifiedReadLabel {
            digest_sha256,
            expires_at_unix_ms: 200,
            failed: true,
        };
        let mut history =
            desk_diagnose_core::model_input::error_output("preview_computer_action", &problem);
        verify_read_label(&history, &verified, 199).unwrap();
        history.content.push(' ');
        assert!(verify_read_label(&history, &verified, 199).is_err());
        assert!(verify_read_label(&frozen, &verified, 200).is_err());
        let private = error(
            AgentErrorKind::Internal,
            "secret provider detail",
            false,
            false,
        );
        let safe =
            desk_diagnose_core::model_input::error_output("preview_computer_action", &private);
        assert_eq!(safe.content, "tool error: the tool could not complete");
    }

    #[test]
    fn batch_document_selection_is_exact_and_destination_is_owner_selected() {
        let source = object_ref("source", ObjectKind::File);
        let destination = object_ref("destination", ObjectKind::Directory);
        let roots = vec![source.clone(), destination.clone()];
        assert_eq!(exact_selected_batch_file(&roots).unwrap(), source);
        validate_selected_batch_destination(&roots, &destination).unwrap();

        let second_source = object_ref("second-source", ObjectKind::File);
        assert!(exact_selected_batch_file(&[roots.clone(), vec![second_source]].concat()).is_err());
        assert!(
            validate_selected_batch_destination(
                &roots,
                &object_ref("unselected", ObjectKind::Directory)
            )
            .is_err()
        );
        assert!(validate_selected_batch_destination(&roots, &source).is_err());

        let action = ComputerActionKind::DocumentLiveBatch(DocumentLiveBatchPatchAction {
            output: BatchDocumentOutput {
                destination_parent: destination,
                native_file_name: "copy.pages".into(),
            },
            action: DocumentLivePatchAction::ReplaceBodyText {
                text: "replacement".into(),
            },
        });
        assert_eq!(semantic_action_target_kind(&action), Some(ObjectKind::File));
    }

    #[test]
    fn presentation_batch_targets_observed_slide_not_source_file() {
        let action = ComputerActionKind::PresentationLiveBatch(PresentationLiveBatchPatchAction {
            output: desk_agent_protocol::computer_use::BatchDocumentOutput {
                destination_parent: object_ref("destination", ObjectKind::Directory),
                native_file_name: "copy.pptx".into(),
            },
            action:
                desk_agent_protocol::computer_use::PresentationLivePatchAction::ReplaceSlideTitle {
                    text: "reviewed title".into(),
                },
        });
        assert_eq!(
            semantic_action_target_kind(&action),
            Some(ObjectKind::Slide)
        );
    }

    #[test]
    fn capability_input_canonicalization_sorts_nested_objects() {
        let first = ToolCall {
            id: "call-1".into(),
            name: "inspect_desktop_session".into(),
            arguments_json: r#"{"z":{"b":2,"a":1},"a":true}"#.into(),
        };
        let second = ToolCall {
            arguments_json: r#"{"a":true,"z":{"a":1,"b":2}}"#.into(),
            ..first.clone()
        };
        let (first_json, first_digest) = SignalAiAgentTools::canonical_call_input(&first).unwrap();
        let (second_json, second_digest) =
            SignalAiAgentTools::canonical_call_input(&second).unwrap();
        assert_eq!(
            first_json,
            r#"{"a":true,"include_active_application":true,"z":{"a":1,"b":2}}"#
        );
        assert_eq!(first_json, second_json);
        assert_eq!(first_digest, second_digest);
    }

    #[test]
    fn web_search_exact_input_canonicalization_expands_default_result_count() {
        let omitted = ToolCall {
            id: "search-omitted".into(),
            name: WEB_SEARCH_TOOL_NAME.into(),
            arguments_json: r#"{"query":"Rust language"}"#.into(),
        };
        let explicit = ToolCall {
            id: "search-explicit".into(),
            name: WEB_SEARCH_TOOL_NAME.into(),
            arguments_json: r#"{"max_results":5,"query":"Rust language"}"#.into(),
        };
        let (omitted_json, omitted_digest) =
            SignalAiAgentTools::canonical_call_input(&omitted).unwrap();
        let (explicit_json, explicit_digest) =
            SignalAiAgentTools::canonical_call_input(&explicit).unwrap();
        assert_eq!(omitted_json, r#"{"max_results":5,"query":"Rust language"}"#);
        assert_eq!(omitted_json, explicit_json);
        assert_eq!(omitted_digest, explicit_digest);
    }

    #[test]
    fn provider_risk_classifies_bounded_diagnostics_and_sensitive_reads() {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let call = |name: &str, arguments_json: &str| ToolCall {
            id: format!("call-{name}"),
            name: name.into(),
            arguments_json: arguments_json.into(),
        };
        let session = registry
            .capability(desk_diagnose_core::ai_agent::DESKTOP_SESSION_CAPABILITY_ID)
            .unwrap();
        let office = registry
            .capability(desk_diagnose_core::ai_agent::OFFICE_DOCUMENT_CAPABILITY_ID)
            .unwrap();
        let file = registry
            .capability(desk_diagnose_core::ai_agent::FILE_METADATA_CAPABILITY_ID)
            .unwrap();
        let system = registry
            .capability(desk_diagnose_core::ai_agent::SYSTEM_INFO_CAPABILITY_ID)
            .unwrap();
        let process = registry
            .capability(desk_diagnose_core::ai_agent::SYSTEM_PROCESS_CAPABILITY_ID)
            .unwrap();
        let logs = registry
            .capability(desk_diagnose_core::ai_agent::SYSTEM_LOG_CAPABILITY_ID)
            .unwrap();
        let browser_snapshot = registry
            .capability(desk_diagnose_core::ai_agent::BROWSER_SNAPSHOT_CAPABILITY_ID)
            .unwrap();
        let browser_open = registry
            .capability(desk_diagnose_core::ai_agent::BROWSER_OPEN_CAPABILITY_ID)
            .unwrap();
        let browser_fill = registry
            .capability(desk_diagnose_core::ai_agent::BROWSER_FILL_CAPABILITY_ID)
            .unwrap();
        assert_eq!(
            SignalAiAgentTools::capability_risk(session, &call("inspect_desktop_session", "{}"))
                .unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(office, &call("inspect_office_selection", "{}"))
                .unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(file, &call("inspect_files", "{}")).unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(system, &call("read_system_info", "{}")).unwrap(),
            CapabilityRiskTier::R0
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(
                process,
                &call("read_process_list", r#"{"queries":["Calendar"]}"#)
            )
            .unwrap(),
            CapabilityRiskTier::R0
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(
                process,
                &call(
                    "read_process_list",
                    r#"{"queries":["Calendar"],"include_command_line":true}"#
                )
            )
            .unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(logs, &call("read_recent_logs", "{}")).unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(
                browser_snapshot,
                &call("browser_take_snapshot", "{}")
            )
            .unwrap(),
            CapabilityRiskTier::R1
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(browser_open, &call("browser_open_page", "{}"))
                .unwrap(),
            CapabilityRiskTier::R2
        );
        assert_eq!(
            SignalAiAgentTools::capability_risk(browser_fill, &call("browser_fill_form", "{}"))
                .unwrap(),
            CapabilityRiskTier::R3
        );
    }

    #[test]
    fn generic_browser_fill_is_server_pinned_to_input_fallback() {
        use desk_agent_protocol::browser_control::{
            BrowserAdapterRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin,
            BrowserOriginKind,
        };
        let page = BrowserPageRef {
            account_id: None,
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device-1".into(),
                os_session_id: "session-1".into(),
                browser_major_version: 151,
                browser_version: "151.0.7922.174".into(),
                adapter_id: "lcxbox-browser-extension".into(),
                adapter_version: "1.7.0".into(),
                profile_incarnation: "profile-1".into(),
                connection_revision: 7,
            },
            page_id: "page-1".into(),
            page_incarnation: "page-incarnation-1".into(),
            origin: BrowserOrigin {
                kind: BrowserOriginKind::Https,
                host_ascii: "mail.google.com".into(),
                port: 443,
            },
            document_revision: 2,
            url_sha256: "a".repeat(64),
            observed_at_unix_ms: 42,
        };
        let element = BrowserElementRef {
            page_id: page.page_id.clone(),
            page_incarnation: page.page_incarnation.clone(),
            document_revision: page.document_revision,
            element_id: "subject".into(),
            role: BrowserElementRole::Textbox,
            accessible_name: "Subject".into(),
            value: None,
            element_revision: 1,
        };
        let call = ToolCall {
            id: "model-call".into(),
            name: "browser_fill_form".into(),
            arguments_json: serde_json::json!({
                "page": page,
                "fields": [{"element": element, "value": "bounded value"}]
            })
            .to_string(),
        };
        let request = SignalAiAgentTools::browser_action_from_call(&call, "server-call").unwrap();
        assert_eq!(request.call_id, "server-call");
        assert!(matches!(
            request.action,
            BrowserAction::FillForm {
                mutation_class: BrowserMutationClass::InputFallback,
                ..
            }
        ));
    }

    #[test]
    fn slack_web_handoff_is_server_pinned_to_external_draft_without_send() {
        use desk_agent_protocol::browser_control::{
            BrowserAdapterRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin,
            BrowserOriginKind,
        };
        let page = BrowserPageRef {
            account_id: None,
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device-1".into(),
                os_session_id: "session-1".into(),
                browser_major_version: 151,
                browser_version: "151.0.0.0".into(),
                adapter_id: "lcxbox-browser-extension".into(),
                adapter_version: "1.7.0".into(),
                profile_incarnation: "profile-1".into(),
                connection_revision: 7,
            },
            page_id: "page-1".into(),
            page_incarnation: "page-incarnation-1".into(),
            origin: BrowserOrigin {
                kind: BrowserOriginKind::Https,
                host_ascii: "app.slack.com".into(),
                port: 443,
            },
            document_revision: 2,
            url_sha256: "a".repeat(64),
            observed_at_unix_ms: 42,
        };
        let composer = BrowserElementRef {
            page_id: page.page_id.clone(),
            page_incarnation: page.page_incarnation.clone(),
            document_revision: page.document_revision,
            element_id: "composer-1".into(),
            role: BrowserElementRole::Textbox,
            accessible_name: "Message #test".into(),
            value: None,
            element_revision: 1,
        };
        let call = ToolCall {
            id: "model-call".into(),
            name: "prepare_slack_message".into(),
            arguments_json: serde_json::json!({
                "schema_version": desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION,
                "page": page,
                "composer": composer,
                "body_plain_text": "Stage 5 draft verification"
            })
            .to_string(),
        };
        let request = SignalAiAgentTools::browser_action_from_call(&call, "server-call").unwrap();
        assert!(matches!(
            request.action,
            BrowserAction::FillForm {
                fields,
                mutation_class: BrowserMutationClass::WriteExternalDraft,
                ..
            } if fields.len() == 1 && fields[0].value == "Stage 5 draft verification"
        ));
    }

    #[test]
    fn gmail_web_handoff_is_server_pinned_to_three_external_draft_fields_without_send() {
        use desk_agent_protocol::browser_control::{
            BrowserAdapterRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin,
            BrowserOriginKind,
        };
        let page = BrowserPageRef {
            account_id: None,
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device-1".into(),
                os_session_id: "session-1".into(),
                browser_major_version: 151,
                browser_version: "151.0.0.0".into(),
                adapter_id: "lcxbox-browser-extension".into(),
                adapter_version: "1.7.0".into(),
                profile_incarnation: "profile-1".into(),
                connection_revision: 7,
            },
            page_id: "page-1".into(),
            page_incarnation: "page-incarnation-1".into(),
            origin: BrowserOrigin {
                kind: BrowserOriginKind::Https,
                host_ascii: "mail.google.com".into(),
                port: 443,
            },
            document_revision: 2,
            url_sha256: "a".repeat(64),
            observed_at_unix_ms: 42,
        };
        let field = |element_id: &str, accessible_name: &str| BrowserElementRef {
            page_id: page.page_id.clone(),
            page_incarnation: page.page_incarnation.clone(),
            document_revision: page.document_revision,
            element_id: element_id.into(),
            role: BrowserElementRole::Textbox,
            accessible_name: accessible_name.into(),
            value: None,
            element_revision: 1,
        };
        let mut to_field = field("to-1", "To recipients");
        to_field.role = BrowserElementRole::Combobox;
        let call = ToolCall {
            id: "model-call".into(),
            name: "prepare_gmail_draft".into(),
            arguments_json: serde_json::json!({
                "schema_version": desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION,
                "page": page,
                "to_field": to_field,
                "subject_field": field("subject-1", "Subject"),
                "body_field": field("body-1", "Message Body"),
                "attachment": null,
                "draft": {
                    "schema_version": desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION,
                    "recipients": [{"role": "to", "address": "alice@example.com", "display_name": null}],
                    "subject": "Stage 5 Gmail verification",
                    "body_plain_text": "Semantic draft only; do not send.",
                    "attachment_labels": []
                }
            })
            .to_string(),
        };
        let request = SignalAiAgentTools::browser_action_from_call(&call, "server-call").unwrap();
        assert!(matches!(
            request.action,
            BrowserAction::FillForm {
                fields,
                mutation_class: BrowserMutationClass::WriteExternalDraft,
                ..
            } if fields.len() == 3
                && fields[0].element.role == BrowserElementRole::Combobox
                && fields[0].value == "alice@example.com"
                && fields[1].value == "Stage 5 Gmail verification"
                && fields[2].value == "Semantic draft only; do not send."
        ));

        let mut attachment_arguments: serde_json::Value =
            serde_json::from_str(&call.arguments_json).unwrap();
        attachment_arguments["attachment"] = serde_json::json!({
            "element": field("attachment-1", "Attach files"),
            "artifact": {
                "file": {
                    "token": "artifact-token-1",
                    "snapshot_id": "artifact-snapshot-1",
                    "object_kind": "file",
                    "expires_at": "2026-08-29T06:00:00Z"
                },
                "file_name": "report.docx",
                "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "size_bytes": 7,
                "digest_sha256": "a".repeat(64),
                "content": {
                    "kind": "artifact",
                    "artifact_id": "artifact-token-1",
                    "sha256": "a".repeat(64),
                    "size_bytes": 7,
                    "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                }
            }
        });
        attachment_arguments["draft"]["attachment_labels"] = serde_json::json!(["report.docx"]);
        let attachment_call = ToolCall {
            id: "model-call-with-attachment".into(),
            name: "prepare_gmail_draft".into(),
            arguments_json: attachment_arguments.to_string(),
        };
        let attachment_request = SignalAiAgentTools::browser_action_from_call(
            &attachment_call,
            "server-call-with-attachment",
        )
        .unwrap();
        assert!(matches!(
            attachment_request.action,
            BrowserAction::FillFormAndUpload {
                fields,
                file_name,
                size_bytes: 7,
                mutation_class: BrowserMutationClass::WriteExternalDraft,
                ..
            } if fields.len() == 3 && file_name == "report.docx"
        ));

        let input: GmailWebDraftHandoffInput = serde_json::from_str(&call.arguments_json).unwrap();
        let mut result_page = input.page.clone();
        result_page.document_revision += 1;
        let readback =
            |field: &BrowserElementRef,
             value: &str,
             source_element_id: &str,
             container_element_id: Option<&str>,
             kind: BrowserFormReadbackKind| BrowserFormFieldReadback {
                request_element_id: field.element_id.clone(),
                request_role: field.role,
                request_accessible_name: field.accessible_name.clone(),
                source_element_id: source_element_id.into(),
                container_element_id: container_element_id.map(str::to_string),
                kind,
                value: value.into(),
            };
        let result = BrowserActionResult {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "server-call".into(),
            outcome: desk_agent_protocol::browser_control::BrowserActionOutcome::FormFilled,
            page: result_page.clone(),
            snapshot: Some(
                desk_agent_protocol::browser_control::BrowserSemanticSnapshot {
                    schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                    page: result_page,
                    elements: Vec::new(),
                    truncated: false,
                    captured_at_unix_ms: 43,
                },
            ),
            form_readback: vec![
                readback(
                    &input.to_field,
                    input.draft.recipients[0].address.as_str(),
                    "recipient-chip",
                    Some("compose-form"),
                    BrowserFormReadbackKind::CommittedText,
                ),
                readback(
                    &input.subject_field,
                    input.draft.subject.as_str(),
                    input.subject_field.element_id.as_str(),
                    Some("compose-form"),
                    BrowserFormReadbackKind::ControlValue,
                ),
                readback(
                    &input.body_field,
                    input.draft.body_plain_text.as_str(),
                    input.body_field.element_id.as_str(),
                    Some("compose-form"),
                    BrowserFormReadbackKind::ControlValue,
                ),
            ],
            send_receipt: None,
            completed_at_unix_ms: 44,
        };
        result.validate().unwrap();
        assert!(gmail_exact_form_readback(&result, &input));

        let attachment_input: GmailWebDraftHandoffInput =
            serde_json::from_str(&attachment_call.arguments_json).unwrap();
        let mut attachment_result = result.clone();
        attachment_result.outcome =
            desk_agent_protocol::browser_control::BrowserActionOutcome::FormFilledWithFile;
        let snapshot = attachment_result.snapshot.as_mut().unwrap();
        snapshot.elements.push(BrowserElementRef {
            page_id: snapshot.page.page_id.clone(),
            page_incarnation: snapshot.page.page_incarnation.clone(),
            document_revision: snapshot.page.document_revision,
            element_id: "attachment-chip-1".into(),
            role: BrowserElementRole::Generic,
            accessible_name: "report.docx".into(),
            value: None,
            element_revision: 1,
        });
        attachment_result.validate().unwrap();
        assert!(gmail_exact_attachment_readback(
            &attachment_result,
            &attachment_input
        ));
        attachment_result.snapshot.as_mut().unwrap().elements[0].accessible_name =
            "different.docx".into();
        assert!(!gmail_exact_attachment_readback(
            &attachment_result,
            &attachment_input
        ));

        let mut wrong_container = result;
        wrong_container.form_readback[0].container_element_id = Some("other-form".into());
        assert!(!gmail_exact_form_readback(&wrong_container, &input));
        wrong_container.form_readback[0].container_element_id = Some("compose-form".into());
        wrong_container.form_readback[2].container_element_id = Some("other-form".into());
        assert!(!gmail_exact_form_readback(&wrong_container, &input));
    }

    #[test]
    fn browser_grant_and_runtime_share_compiled_operation_scope() {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let capability = registry
            .capability_for_tool("browser_open_page")
            .expect("browser open capability is compiled");
        let scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .expect("browser capability has a compiled grant scope");

        assert_eq!(scope.operations, vec!["use_selected_object"]);
        assert_ne!(scope.operations, vec!["browser_open_page"]);
    }

    #[test]
    fn browser_policy_auto_authorizes_only_low_risk_observation() {
        assert!(browser_policy_auto_authorized(CapabilityRiskTier::R0));
        assert!(browser_policy_auto_authorized(CapabilityRiskTier::R1));
        assert!(!browser_policy_auto_authorized(CapabilityRiskTier::R2));
        assert!(!browser_policy_auto_authorized(CapabilityRiskTier::R3));
    }

    /// Only an error the device replied with is a known failed completion; a
    /// read lost in transit keeps an unknown outcome.
    #[test]
    fn only_a_device_reply_makes_a_failed_read_known() {
        let store = SignalRemoteToolPendingStore::default();
        let (tx, mut rx) = oneshot::channel();
        assert!(store.register("refused".into(), "host".into(), tx));
        let refusal = error(
            AgentErrorKind::PermissionDenied,
            "this read is disabled by the device's local policy",
            false,
            true,
        );
        assert!(matches!(
            store.fail("host", "refused", refusal.clone()),
            AcceptOutcome::Delivered
        ));
        let Ok(Err(failure @ RemoteToolFailure::Device(_))) = rx.try_recv() else {
            panic!("a device reply")
        };
        let known = ProviderInvokeError::from(failure);
        let (outcome, digest) = known.known_completion.expect("known completion");
        assert_eq!(outcome, CapabilityDispatchOutcome::Failed);
        assert_eq!(
            digest,
            format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&refusal).unwrap())
            )
        );
        assert_eq!(known.error, refusal);

        let (tx, mut rx) = oneshot::channel();
        assert!(store.register("lost".into(), "host".into(), tx));
        assert_eq!(store.drain_for_connection("host"), 1);
        let Ok(Err(failure @ RemoteToolFailure::Local(_))) = rx.try_recv() else {
            panic!("a local failure")
        };
        assert!(
            ProviderInvokeError::from(failure)
                .known_completion
                .is_none()
        );
    }

    #[test]
    fn source_binding_rejects_a_different_host() {
        let store = SignalRemoteToolPendingStore::default();
        let (tx, _rx) = oneshot::channel();
        assert!(store.register("r1".into(), "host-a".into(), tx));
        let outcome = store.fail(
            "host-b",
            "r1",
            error(AgentErrorKind::Internal, "no", false, true),
        );
        assert!(matches!(outcome, AcceptOutcome::Rejected(_)));
    }

    #[test]
    fn screen_envelope_fingerprint_binds_the_image_bytes() {
        let text_only = ToolRunOutput {
            format: desk_diagnose_core::seam::ToolOutputFormat::Text,
            content: "screen metadata".into(),
            image_data_url: None,
            document_preview: None,
        };
        let with_image = ToolRunOutput {
            format: desk_diagnose_core::seam::ToolOutputFormat::Text,
            content: text_only.content.clone(),
            image_data_url: Some("data:image/jpeg;base64,AQID".into()),
            document_preview: None,
        };
        let (text_size, text_digest) = tool_output_fingerprint(&text_only).unwrap();
        let (image_size, image_digest) = tool_output_fingerprint(&with_image).unwrap();
        assert!(image_size > text_size);
        assert_ne!(image_digest, text_digest);

        let mut changed = with_image;
        changed.image_data_url = Some("data:image/jpeg;base64,BAUG".into());
        assert_ne!(tool_output_fingerprint(&changed).unwrap().1, image_digest);
    }
}
