//! Owner-confirmed agentic execution for the single-node OSS signal brain.

use crate::config::connection::DatabaseConnection;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use desk_agent_protocol::authz::{
    AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
    AuthzDevice, ExecAdmissionPolicy,
};
use desk_agent_protocol::edge_exec::{
    EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
};
use desk_agent_protocol::evidence::EvidenceSnapshot;
use desk_agent_protocol::exec::{
    ApprovalDecision, ApprovalId, ExecDecision, ExecExecutionBasis, ExecPlan, ExecPreview,
    ExecRequestId, ResolveExecData,
};
use desk_agent_protocol::exec_lifecycle::{
    ExecControlAction, ExecControlPayload, ExecState, ExecStateReplyPayload,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, AgentOutcome, AgentScope, ExecInput, OperationInput, RiskLevel,
};
use desk_diagnose_core::chat::ToolCall;
use desk_diagnose_core::exec_classify::classify_command_with_policy;
use desk_diagnose_core::exec_tools::{
    build_exec_input, canonical_exec_shell, exec_shell_is_available,
    sanitize_available_exec_shells, unsupported_exec_shell_error,
};
use desk_diagnose_core::read_tools::build_read_operation;
use desk_diagnose_core::seam::{ExecContext, ExecOutcome, ToolRunOutput, ToolSeam, WaitOutcome};
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{SignalingModel, SignalingType};
use desk_signal_facade::service::{EdgeExecObserver, ExecStateReplyObserver};

use tokio::sync::oneshot;

const RESULT_SLACK: Duration = Duration::from_secs(30);

/// The conversation's backup namespace on the target device, which a command
/// with snapshot roots stores its snapshot in.
pub(crate) struct ExecFileRecovery {
    pub conversation_id: String,
    pub registration: Option<desk_agent_protocol::authz::FileRecoveryRegistration>,
    pub input: desk_agent_protocol::authz::SnapshotInput,
}

/// How long a command may take to report, excluding transport slack: its own
/// timeout plus the time the device may spend snapshotting files around it.
pub(crate) fn result_wait_ms(timeout_ms: u32) -> i64 {
    i64::from(timeout_ms) + i64::from(desk_agent_protocol::exec::EXEC_SNAPSHOT_TIME_BUDGET_MS)
}
const FOREGROUND_THRESHOLD: Duration = Duration::from_secs(8);
const WAIT_FOR_TASK_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_FOR_TASK_POLL: Duration = Duration::from_millis(250);

mod cancel;
mod host_reconcile;
pub use cancel::SignalCommandCancelDispatcher;
pub(crate) use host_reconcile::reconcile_background;
pub use host_reconcile::run_reconnected_host_reconciler;

struct ApprovalPending {
    browser_connection_id: String,
    target_connection_id: String,
    requires_live_carrier: bool,
    tx: oneshot::Sender<ResolveExecData>,
}

struct ResultPending {
    target_connection_id: String,
    tx: oneshot::Sender<EdgeExecDisposition>,
}

/// One control call waiting for its `ExecutionStateReported`. Every call has
/// its own request id, so concurrent calls about one generation never take
/// each other's answer.
struct StateQueryPending {
    target_connection_id: String,
    execution_generation: String,
    tx: oneshot::Sender<ExecStateReplyPayload>,
}

#[derive(Default)]
pub struct SignalAgentExecPending {
    approvals: Mutex<HashMap<String, ApprovalPending>>,
    results: Mutex<HashMap<String, ResultPending>>,
    state_queries: Mutex<HashMap<String, StateQueryPending>>,
}

impl SignalAgentExecPending {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register_approval(
        &self,
        request_id: String,
        browser_connection_id: String,
        target_connection_id: String,
        requires_live_carrier: bool,
    ) -> Option<oneshot::Receiver<ResolveExecData>> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.approvals.lock().expect("approval pending lock");
        if pending.contains_key(&request_id) {
            return None;
        }
        pending.insert(
            request_id,
            ApprovalPending {
                browser_connection_id,
                target_connection_id,
                requires_live_carrier,
                tx,
            },
        );
        Some(rx)
    }

    pub fn resolve(&self, browser_connection_id: &str, data: &ResolveExecData) -> bool {
        let mut pending = self.approvals.lock().expect("approval pending lock");
        let Some(entry) = pending.get(&data.exec_request_id.0) else {
            return false;
        };
        if entry.browser_connection_id != browser_connection_id {
            return false;
        }
        if data.decision == ApprovalDecision::Approve {
            if entry.requires_live_carrier {
                let Some(carrier_id) = data.carrier_id.as_deref() else {
                    return false;
                };
                if !crate::exec_pty_carrier::global_exec_pty_carriers().consume_for_approval(
                    carrier_id,
                    Some(browser_connection_id),
                    &entry.target_connection_id,
                    &data.exec_request_id.0,
                ) {
                    return false;
                }
            } else if data.carrier_id.is_some() {
                return false;
            }
        }
        let entry = pending
            .remove(&data.exec_request_id.0)
            .expect("entry checked above");
        if entry.tx.send(data.clone()).is_err() {
            if let Some(carrier_id) = data.carrier_id.as_deref() {
                crate::exec_pty_carrier::global_exec_pty_carriers()
                    .release_failed_approval(carrier_id, &data.exec_request_id.0);
            }
            return false;
        }
        true
    }

    pub(crate) fn can_prepare_carrier(
        &self,
        browser_connection_id: &str,
        target_connection_id: &str,
        exec_request_id: &str,
    ) -> bool {
        self.approvals
            .lock()
            .expect("approval pending lock")
            .get(exec_request_id)
            .is_some_and(|entry| {
                entry.requires_live_carrier
                    && entry.browser_connection_id == browser_connection_id
                    && entry.target_connection_id == target_connection_id
            })
    }

    pub(crate) fn cancel_approval(&self, request_id: &str) {
        self.approvals
            .lock()
            .expect("approval pending lock")
            .remove(request_id);
    }

    /// Cancel every approval currently waiting on this browser. Dropping the
    /// senders wakes the parked tool calls, which settle as cancelled and never
    /// reach dispatch.
    pub fn cancel_approvals_for_browser(&self, browser_connection_id: &str) -> usize {
        let mut pending = self.approvals.lock().expect("approval pending lock");
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| entry.browser_connection_id == browser_connection_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            pending.remove(id);
        }
        ids.len()
    }

    fn register_result(
        &self,
        request_id: String,
        target_connection_id: String,
    ) -> Option<oneshot::Receiver<EdgeExecDisposition>> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.results.lock().expect("result pending lock");
        if pending.contains_key(&request_id) {
            return None;
        }
        pending.insert(
            request_id,
            ResultPending {
                target_connection_id,
                tx,
            },
        );
        Some(rx)
    }

    fn deliver_result(&self, source_connection_id: &str, payload: EdgeExecResultPayload) -> bool {
        let mut pending = self.results.lock().expect("result pending lock");
        let Some(entry) = pending.get(&payload.request_id) else {
            return false;
        };
        if entry.target_connection_id != source_connection_id {
            return false;
        }
        let entry = pending
            .remove(&payload.request_id)
            .expect("entry checked above");
        let _ = entry.tx.send(payload.disposition);
        true
    }

    fn cancel_result(&self, request_id: &str) {
        self.results
            .lock()
            .expect("result pending lock")
            .remove(request_id);
    }

    /// Register a waiter for one control call about `execution_generation`
    /// on `target_connection_id`, under a fresh request id the call's frame
    /// carries.
    fn register_state_query(
        &self,
        execution_generation: &str,
        target_connection_id: &str,
    ) -> (String, oneshot::Receiver<ExecStateReplyPayload>) {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.state_queries
            .lock()
            .expect("state query pending lock")
            .insert(
                request_id.clone(),
                StateQueryPending {
                    target_connection_id: target_connection_id.to_string(),
                    execution_generation: execution_generation.to_string(),
                    tx,
                },
            );
        (request_id, rx)
    }

    /// Complete the call that sent `request_id`, when the answer comes from
    /// the connection it was sent to and is about its generation.
    fn deliver_state_reply(
        &self,
        source_connection_id: &str,
        request_id: &str,
        payload: ExecStateReplyPayload,
    ) -> bool {
        let mut pending = self.state_queries.lock().expect("state query pending lock");
        let Some(entry) = pending.get(request_id) else {
            return false;
        };
        if entry.target_connection_id != source_connection_id
            || entry.execution_generation != payload.execution_generation
        {
            return false;
        }
        let entry = pending.remove(request_id).expect("entry checked above");
        let _ = entry.tx.send(payload);
        true
    }

    fn cancel_state_query(&self, request_id: &str) {
        self.state_queries
            .lock()
            .expect("state query pending lock")
            .remove(request_id);
    }

    /// Answer the one pending call about `payload`'s generation on
    /// `connection_id`, whatever its request id.
    #[cfg(test)]
    pub(crate) fn answer_pending(
        &self,
        connection_id: &str,
        payload: ExecStateReplyPayload,
    ) -> bool {
        let request_id = self
            .state_queries
            .lock()
            .expect("state query pending lock")
            .iter()
            .find(|(_, entry)| {
                entry.target_connection_id == connection_id
                    && entry.execution_generation == payload.execution_generation
            })
            .map(|(id, _)| id.clone());
        request_id.is_some_and(|id| self.deliver_state_reply(connection_id, &id, payload))
    }

    /// Wake every waiter bound to a signaling connection that just closed.
    pub fn drain_for_connection(&self, connection_id: &str) {
        self.cancel_approvals_for_browser(connection_id);
        let mut results = self.results.lock().expect("result pending lock");
        let ids: Vec<String> = results
            .iter()
            .filter(|(_, entry)| entry.target_connection_id == connection_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            results.remove(&id);
        }
        let mut queries = self.state_queries.lock().expect("state query pending lock");
        let ids: Vec<String> = queries
            .iter()
            .filter(|(_, entry)| entry.target_connection_id == connection_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            queries.remove(&id);
        }
    }
}

/// Ask one host connection for its view of an execution. `None` when the
/// host does not answer in time.
async fn query_state_on(
    pending: &SignalAgentExecPending,
    target: &ConnectionState,
    execution_generation: &str,
) -> Result<Option<ExecStateReplyPayload>, AgentError> {
    control_on(
        pending,
        target,
        execution_generation,
        ExecControlAction::QueryState,
    )
    .await
}

/// Ask one host connection for the state and redacted recent output of a
/// running execution. The host answers on this connection only and never
/// with the stored result. `None` when it does not answer in time.
pub(crate) async fn read_output_on(
    pending: &SignalAgentExecPending,
    target: &ConnectionState,
    execution_generation: &str,
    max_bytes: u32,
) -> Result<Option<ExecStateReplyPayload>, AgentError> {
    control_on(
        pending,
        target,
        execution_generation,
        ExecControlAction::ReadOutput { max_bytes },
    )
    .await
}

/// Send one control call under its own request id and wait for its answer.
async fn control_on(
    pending: &SignalAgentExecPending,
    target: &ConnectionState,
    execution_generation: &str,
    action: ExecControlAction,
) -> Result<Option<ExecStateReplyPayload>, AgentError> {
    crate::remote_tool_edge::check_target_version(
        target,
        crate::remote_tool_edge::TargetVersionGate::EdgeExec,
    )?;
    let connection_id = target.model.connection_id.clone();
    let (request_id, rx) = pending.register_state_query(execution_generation, &connection_id);
    let payload = ExecControlPayload {
        execution_generation: execution_generation.to_string(),
        action,
    };
    let frame = SignalingModel::new(
        &request_id,
        SignalingType::ControlExecution,
        None,
        Some(connection_id),
        serde_json::to_value(payload).ok(),
        None,
    );
    if let Err(error) = send_frame(target, &frame).await {
        pending.cancel_state_query(&request_id);
        return Err(error);
    }
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(reply)) => Ok(Some(reply)),
        _ => {
            pending.cancel_state_query(&request_id);
            Ok(None)
        }
    }
}

pub fn global_agent_exec_pending() -> Arc<SignalAgentExecPending> {
    static STORE: OnceLock<Arc<SignalAgentExecPending>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SignalAgentExecPending::new()))
        .clone()
}

fn safe(kind: AgentErrorKind, message: impl Into<String>) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn outside_request() -> AgentError {
    safe(
        AgentErrorKind::PermissionDenied,
        "this task runs on a device outside the current request's devices",
    )
}

/// The current request still admits the task's device: its held input and
/// the device's current membership, which a removal and re-adding of the
/// device changes without changing the held input.
pub(crate) async fn admit_task_device(
    db: &DatabaseConnection,
    session: &desk_diagnose_core::session::PersistedAgentSession,
    device_id: &str,
) -> Result<(), AgentError> {
    if !session.admits_agent_device(device_id)
        || !desk_agent_data_store::device_roster::permits_current_target(db, session, device_id)
            .await
            .map_err(|_| internal("task device membership is unavailable"))?
    {
        return Err(outside_request());
    }
    Ok(())
}

fn internal(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

fn outcome_content(outcome: &AgentOutcome) -> String {
    match outcome {
        AgentOutcome::Ok(output) => {
            serde_json::to_string(output).unwrap_or_else(|_| "{}".to_string())
        }
        AgentOutcome::Err(error) if error.safe_for_model => {
            format!("execution failed: {}", error.message)
        }
        AgentOutcome::Err(_) => "execution failed".to_string(),
    }
}

/// Best-effort delivery for commands whose owning conversation was deleted.
pub(crate) async fn cancel_conversation_commands(
    connections: &SharedConnectionMap,
    db: &DatabaseConnection,
    run: &str,
    target_id: &str,
    actor: &str,
) {
    use crate::entity::agent_exec_task as task;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let Ok(tasks) = task::Entity::find()
        .filter(task::Column::ConversationId.eq(run))
        .filter(task::Column::Status.is_in(["dispatching", "running", "unknown"]))
        .all(db)
        .await
    else {
        return;
    };
    let target = { connections.read().await.get(target_id).cloned() };
    let Some(target) = target else {
        return;
    };
    if crate::remote_tool_edge::check_target_version(
        &target,
        crate::remote_tool_edge::TargetVersionGate::EdgeExec,
    )
    .is_err()
    {
        return;
    }
    for task in tasks {
        let payload = ExecControlPayload {
            execution_generation: task.execution_generation.clone(),
            action: ExecControlAction::Cancel {
                requested_by: actor.to_owned(),
            },
        };
        let frame = SignalingModel::new(
            &task.execution_generation,
            SignalingType::ControlExecution,
            None,
            Some(target_id.to_owned()),
            serde_json::to_value(payload).ok(),
            None,
        );
        let _ = send_frame(&target, &frame).await;
    }
}

async fn send_frame(target: &ConnectionState, frame: &SignalingModel) -> Result<(), AgentError> {
    let text = serde_json::to_string(frame).map_err(|e| {
        safe(
            AgentErrorKind::Internal,
            format!("encode signaling frame: {e}"),
        )
    })?;
    // A retired connection is never written to: the check runs under the
    // write lock, so a frame carrying secret values cannot reach a connection
    // replaced after its declaration was checked.
    let mut session = target.session.write().await;
    target.ensure_active().map_err(|_| {
        safe(
            AgentErrorKind::TargetOffline,
            "the target connection changed before the frame was sent",
        )
    })?;
    session.text(text).await.map_err(|e| {
        safe(
            AgentErrorKind::TransportError,
            format!("send signaling frame: {e}"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn build_exec_frame(
    target: &ConnectionState,
    target_connection_id: &str,
    actor_user_id: i32,
    scope: AgentScope,
    admission_policy: ExecAdmissionPolicy,
    max_risk: RiskLevel,
    session_connection_id: Option<String>,
    carrier_id: Option<String>,
    file_recovery: Option<ExecFileRecovery>,
    plan: &ExecPlan,
    validation_input: &ExecInput,
    secrets: desk_agent_protocol::edge_exec::SecretValues,
) -> Result<SignalingModel, AgentError> {
    // Only a plan with snapshot roots stores anything in the backup vault.
    let file_recovery = file_recovery.filter(|_| !plan.snapshot_roots.is_empty());
    let audience = target
        .client_id
        .clone()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            safe(
                AgentErrorKind::PermissionDenied,
                "target device has no trusted client id",
            )
        })?;
    let request_id = plan.execution_generation.clone();
    let (session_id, file_recovery_registration, snapshot_input) = file_recovery
        .map(|recovery| {
            (
                Some(recovery.conversation_id),
                recovery.registration,
                Some(recovery.input),
            )
        })
        .unwrap_or_default();
    let authz = AuthorizationBlock {
        snapshot_input,
        file_recovery_registration,
        version: AUTHORIZATION_BLOCK_VERSION,
        exec_admission_policy: admission_policy,
        scope,
        orchestrator_grants: vec!["shell.plan".to_string()],
        max_risk,
        actor: AuthzActor {
            user_id: Some(actor_user_id),
        },
        device: AuthzDevice { device_id: None },
        request_id: request_id.clone(),
        session_id,
        expires_at: Some(format!(
            "{:.0}",
            jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5)
        )),
        issuer: "signal".to_string(),
        audience,
        signature: None,
    };
    let inner = serde_json::to_value(EdgeExecRequestPayload::Agentic {
        plan: plan.clone(),
        validation_input: validation_input.clone(),
        session_connection_id,
        carrier_id,
        secrets,
    })
    .map_err(|error| {
        safe(
            AgentErrorKind::Internal,
            format!("encode exec request: {error}"),
        )
    })?;
    let wrapper = AuthorizedControlPayload { inner, authz };
    Ok(SignalingModel::new(
        &request_id,
        SignalingType::ExecuteEdgePlan,
        None,
        Some(target_connection_id.to_string()),
        serde_json::to_value(wrapper).ok(),
        None,
    ))
}

/// Tools for one signal-owned agent turn. Reads replay the already-redacted
/// collection snapshot; mutations take the explicit browser approval path.
pub struct SignalAgentTools {
    db: DatabaseConnection,
    connections: Arc<SharedConnectionMap>,
    pending: Arc<SignalAgentExecPending>,
    target_connection_id: String,
    snapshot: EvidenceSnapshot,
    admission_policy: ExecAdmissionPolicy,
    max_risk: RiskLevel,
    available_exec_shells: Vec<String>,
    max_command_runtime_ms: u32,
    observation: desk_diagnose_core::model_observability::tool::ToolObservationSlot,
}

#[allow(clippy::large_enum_variant)]
enum SignalDispatch {
    Settled {
        task: crate::entity::agent_exec_task::Model,
        disposition: EdgeExecDisposition,
    },
    Dispatched(crate::entity::agent_exec_task::Model),
    Unknown(crate::entity::agent_exec_task::Model),
}

impl SignalAgentTools {
    pub(crate) fn for_task_target(&self, connection_id: &str) -> Self {
        Self::new(
            self.db.clone(),
            self.connections.clone(),
            self.pending.clone(),
            connection_id.into(),
            self.snapshot.clone(),
            self.admission_policy,
            self.max_risk,
            self.available_exec_shells.clone(),
            self.max_command_runtime_ms,
        )
    }

    fn observed(
        &self,
        call: &ToolCall,
    ) -> desk_diagnose_core::model_observability::tool::ToolObservation {
        self.observation.get(call)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: DatabaseConnection,
        connections: Arc<SharedConnectionMap>,
        pending: Arc<SignalAgentExecPending>,
        target_connection_id: String,
        snapshot: EvidenceSnapshot,
        admission_policy: ExecAdmissionPolicy,
        max_risk: RiskLevel,
        available_exec_shells: Vec<String>,
        max_command_runtime_ms: u32,
    ) -> Self {
        Self {
            db,
            connections,
            pending,
            target_connection_id,
            snapshot,
            admission_policy,
            max_risk,
            available_exec_shells: sanitize_available_exec_shells(&available_exec_shells),
            max_command_runtime_ms,
            observation: Default::default(),
        }
    }

    async fn connection(&self, id: &str) -> Result<ConnectionState, AgentError> {
        self.connections
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| safe(AgentErrorKind::TargetOffline, "signaling peer disconnected"))
    }

    async fn push_preview(
        &self,
        browser_connection_id: &str,
        preview: &ExecPreview,
    ) -> Result<(), AgentError> {
        let browser = self.connection(browser_connection_id).await?;
        let frame = SignalingModel::new(
            preview
                .exec_request_id
                .as_ref()
                .map(|id| id.0.as_str())
                .unwrap_or_default(),
            SignalingType::ExecutionPreviewGenerated,
            None,
            Some(browser_connection_id.to_string()),
            serde_json::to_value(preview).ok(),
            None,
        );
        send_frame(&browser, &frame).await
    }

    async fn query_state(
        &self,
        execution_generation: &str,
    ) -> Result<Option<ExecStateReplyPayload>, AgentError> {
        let target = self.connection(&self.target_connection_id).await?;
        query_state_on(&self.pending, &target, execution_generation).await
    }

    /// The values of the owner secrets the plan's script references. A plan
    /// without placeholders releases nothing. One with placeholders needs a
    /// release from an AI-reviewed or owner-decided authorization, a
    /// non-interactive plan and a target connection that declared it can
    /// receive secrets; only then are the current values decrypted.
    async fn released_secrets(
        &self,
        target: &ConnectionState,
        plan: &ExecPlan,
        release: Option<&crate::agent_secrets::SecretRelease>,
    ) -> Result<desk_agent_protocol::edge_exec::SecretValues, AgentError> {
        use desk_diagnose_core::redaction::user_secrets::{mentions_secret, secret_refs};
        if !plan.argv.iter().any(|arg| mentions_secret(arg)) {
            return Ok(Default::default());
        }
        let not_allowed = |message: &str| AgentError {
            kind: AgentErrorKind::PermissionDenied,
            message: message.into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(desk_utils::error::DeskErrorCode::AI_SECRET_NOT_ALLOWED.code()),
        };
        let Some(release) = release.filter(|_| !plan.io_mode.is_pty()) else {
            return Err(not_allowed(
                "secret_not_allowed: a command using <secret:REF> placeholders runs only after AI review or the owner's decision, without a PTY. Nothing was executed.",
            ));
        };
        if !target.model.exec_capabilities.receives_secrets {
            return Err(not_allowed(
                "secret_not_allowed: the device's current connection cannot receive secrets; it must connect over wss:// or a local link. Nothing was executed.",
            ));
        }
        let mut refs: Vec<&str> = plan.argv.iter().flat_map(|arg| secret_refs(arg)).collect();
        refs.sort_unstable();
        refs.dedup();
        crate::agent_secrets::release_values(&self.db, release, &refs).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        actor_user_id: i32,
        scope: AgentScope,
        plan: ExecPlan,
        validation_input: ExecInput,
        carrier_id: Option<String>,
        file_recovery: Option<ExecFileRecovery>,
        ctx: &ExecContext,
        preclaimed: bool,
        secret_release: Option<&crate::agent_secrets::SecretRelease>,
    ) -> Result<SignalDispatch, AgentError> {
        let request_id = plan.execution_generation.clone();
        let exec_store = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
        let target = match self.connection(&self.target_connection_id).await {
            Ok(target) => target,
            Err(error) => {
                if preclaimed && let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                    log::warn!(
                        "[agent-exec] could not settle preclaimed task on missing target: {}",
                        store_error.message
                    );
                }
                return Err(error);
            }
        };
        if let Some(binding) = plan.desktop.as_ref()
            && !target.client_id.as_deref().is_some_and(|device| {
                crate::desktop_assistance::global_desktop_assistance().valid_action(device, binding)
            })
        {
            if preclaimed {
                exec_store.mark_unsent(&request_id).await?;
            }
            return Err(safe(
                AgentErrorKind::PermissionDenied,
                "desktop action authorization changed",
            ));
        }
        if let Err(error) = crate::remote_tool_edge::check_target_version(
            &target,
            crate::remote_tool_edge::TargetVersionGate::EdgeExec,
        ) {
            if preclaimed && let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                log::warn!(
                    "[agent-exec] could not settle preclaimed task on incompatible target: {}",
                    store_error.message
                );
            }
            return Err(error);
        }
        let permission =
            desk_diagnose_core::model_observability::permission::authorized(&plan.authorization);
        let deadline = desk_agent_data_store::datetime::utc_now()
            + desk_agent_data_store::datetime::database_interval(
                jiff::SignedDuration::from_millis(result_wait_ms(plan.timeout_ms)),
            )
            + desk_agent_data_store::datetime::database_interval(
                jiff::SignedDuration::try_from(RESULT_SLACK).unwrap_or_default(),
            );
        let task = if preclaimed {
            let task = exec_store
                .find(&plan.exec_request_id.0, &request_id)
                .await?
                .ok_or_else(|| internal("confirmed command has no durable execution task"))?;
            if task.conversation_id != ctx.conversation_id
                || task.tool_call_id != ctx.tool_call_id
                || task.target_connection_id != self.target_connection_id
                || task.status != crate::agent_exec_store::STATUS_DISPATCHING
            {
                return Err(internal(
                    "confirmed command task does not match its send claim",
                ));
            }
            task
        } else {
            exec_store
                .create(
                    &plan.exec_request_id.0,
                    &request_id,
                    &ctx.conversation_id,
                    &ctx.tool_call_id,
                    &self.target_connection_id,
                    ctx.agent_turn_fence
                        .as_ref()
                        .map(|held| held.device_id.as_str())
                        .or(target.client_id.as_deref())
                        .ok_or_else(|| internal("command target identity is unavailable"))?,
                    deadline,
                )
                .await?
        };
        let observation = self.observation.get_by_call_id(&ctx.tool_call_id);
        if let Some(alias) = desk_diagnose_core::model_observability::ObservationAlias::command_work(
            &task.id.to_string(),
        ) {
            observation.bind(alias);
        }
        let Some(rx) = self
            .pending
            .register_result(request_id.clone(), self.target_connection_id.clone())
        else {
            if let Err(error) = exec_store.mark_unsent(&request_id).await {
                log::warn!(
                    "[agent-exec] could not settle a duplicate unsent task: {}",
                    error.message
                );
            }
            return Err(safe(
                AgentErrorKind::Internal,
                "an execution with this id is already pending",
            ));
        };
        let dispatch_carrier_id = carrier_id.clone();
        // Secret values are decrypted only for a released dispatch to a
        // connection that declared it can receive them; anything else is
        // settled as not sent.
        let secrets = match self.released_secrets(&target, &plan, secret_release).await {
            Ok(secrets) => secrets,
            Err(error) => {
                self.pending.cancel_result(&request_id);
                if let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                    log::warn!(
                        "[agent-exec] could not settle a task whose secrets were not released: {}",
                        store_error.message
                    );
                }
                return Err(error);
            }
        };
        let frame = match build_exec_frame(
            &target,
            &self.target_connection_id,
            actor_user_id,
            scope.clone(),
            self.admission_policy,
            self.max_risk,
            ctx.connection_id.clone(),
            carrier_id,
            file_recovery,
            &plan,
            &validation_input,
            secrets,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                self.pending.cancel_result(&request_id);
                if let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                    log::warn!(
                        "[agent-exec] could not settle a task whose frame failed to build: {}",
                        store_error.message
                    );
                }
                return Err(error);
            }
        };
        if let Some(carrier_id) = dispatch_carrier_id.as_deref()
            && !crate::exec_pty_carrier::global_exec_pty_carriers().bind_for_dispatch(
                carrier_id,
                &self.target_connection_id,
                &plan.exec_request_id.0,
                &request_id,
            )
        {
            self.pending.cancel_result(&request_id);
            if let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                log::warn!(
                    "[agent-exec] could not settle an unbound PTY task: {}",
                    store_error.message
                );
            }
            return Err(safe(
                AgentErrorKind::TransportError,
                "the interactive carrier disconnected before dispatch",
            ));
        }
        observation.stage(
            desk_diagnose_core::model_observability::Stage::Dispatch,
            desk_diagnose_core::model_observability::StageOutcome::Attempted,
        );
        let dispatch_started_at = jiff::Timestamp::now().as_millisecond();
        if let Err(error) = send_frame(&target, &frame).await {
            if let Some(carrier_id) = dispatch_carrier_id.as_deref() {
                crate::exec_pty_carrier::global_exec_pty_carriers()
                    .release_dispatch(carrier_id, &request_id);
            }
            self.pending.cancel_result(&request_id);
            if let Err(store_error) = exec_store.mark_unsent(&request_id).await {
                log::warn!(
                    "[agent-exec] could not settle an unsent task: {}",
                    store_error.message
                );
            }
            return Err(error);
        }
        if let Some(alias) = desk_diagnose_core::model_observability::ObservationAlias::command_work(
            &task.id.to_string(),
        ) {
            desk_diagnose_core::model_observability::operations::command_dispatch(
                alias,
                dispatch_started_at,
                permission,
                crate::model_metrics::runtime::submit,
            );
        }
        if let Err(error) = exec_store.mark_running(&request_id).await {
            // The frame may already be executing on the host. Never turn a
            // post-send bookkeeping failure into a claim that nothing ran; keep
            // the durable identity and let a later state query reconcile it.
            log::error!(
                "[agent-exec] execution sent but running state was not persisted: {}",
                error.message
            );
            self.pending.cancel_result(&request_id);
            return Ok(SignalDispatch::Unknown(task));
        }
        let disposition = tokio::select! {
            biased;
            result=tokio::time::timeout(FOREGROUND_THRESHOLD,rx)=>result,
            _=desk_agent_data_store::main_request::steering::wait_for_adjustment()=>return Ok(SignalDispatch::Dispatched(task)),
        };
        match disposition {
            Ok(Ok(disposition)) => Ok(SignalDispatch::Settled { task, disposition }),
            Ok(Err(_)) => {
                self.pending.cancel_result(&request_id);
                let disposition = EdgeExecDisposition::ExecutionStateUnknown {
                    reason: "the host connection closed before returning a result".into(),
                };
                if let Err(error) = exec_store
                    .finalize(&self.target_connection_id, &request_id, &disposition)
                    .await
                {
                    log::error!(
                        "[agent-exec] sent command outcome could not be persisted: {}",
                        error.message
                    );
                }
                Ok(SignalDispatch::Unknown(task))
            }
            Err(_) => Ok(SignalDispatch::Dispatched(task)),
        }
    }

    /// Execute a command whose user confirmation was already represented by a
    /// one-shot exact capability grant. This path deliberately skips the legacy
    /// `ExecPreview`/`ResolveExec` dialog, but keeps every other defense: current
    /// command switch, verified shell availability, owner-policy
    /// classification, immutable plan sealing, daemon re-classification, durable
    /// task tracking and OutcomeUnknown handling.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_preapproved(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        file_recovery: Option<ExecFileRecovery>,
        mut validation_input: ExecInput,
        confirmation: &desk_diagnose_core::command_confirmation::CommandConfirmation,
        canonical_input: &str,
        ctx: &ExecContext,
        exec_request_id: ExecRequestId,
        execution_generation: String,
        approval_id: ApprovalId,
        authorization: desk_agent_protocol::exec::ExecAuthorization,
        secret_release: Option<crate::agent_secrets::SecretRelease>,
    ) -> Result<ExecOutcome, AgentError> {
        desk_diagnose_core::exec_tools::apply_exec_runtime_ceiling(
            &mut validation_input,
            self.max_command_runtime_ms,
        );
        self.observation.get_by_call_id(&ctx.tool_call_id).stage(
            desk_diagnose_core::model_observability::Stage::Preflight,
            desk_diagnose_core::model_observability::StageOutcome::Passed,
        );
        let requested_shell = match &validation_input.target {
            desk_agent_protocol::ExecTarget::Shell { shell } => shell.as_str(),
            _ => "",
        };
        if !exec_shell_is_available(requested_shell, &self.available_exec_shells) {
            return Err(unsupported_exec_shell_error(
                requested_shell,
                &self.available_exec_shells,
            ));
        }
        let classified = classify_command_with_policy(
            &validation_input,
            &[],
            desk_agent_protocol::exec_policy::builtin_blocklist(),
            self.admission_policy,
        );
        let Some(draft) = classified.draft else {
            self.observation
                .get_by_call_id(&ctx.tool_call_id)
                .permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::PolicyRejected,
                );
            return Ok(ExecOutcome::Rejected {
                reason: classified.rejection(),
            });
        };
        if classified.classification.decision != ExecDecision::ConfirmRequired
            || draft.risk > self.max_risk
            || draft != confirmation.plan
        {
            self.observation
                .get_by_call_id(&ctx.tool_call_id)
                .permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::PolicyRejected,
                );
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "the command is not admitted by its approved plan and current policy",
                )),
            });
        }

        let commands_enabled = crate::model_provider::load(&self.db)
            .await
            .map_err(|e| {
                safe(
                    AgentErrorKind::PermissionDenied,
                    format!("execution policy could not be refreshed: {e}"),
                )
            })?
            .exec_enabled
            && scope_allows_commands(&ctx.scope);
        let unattended = matches!(
            authorization,
            desk_agent_protocol::exec::ExecAuthorization::OwnerNoReview(_)
        );
        if !commands_enabled
            || (unattended
                && (draft.io_mode.is_pty()
                    || !crate::computer_use_readiness::global_computer_use_readiness_cache()
                        .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                        .is_some_and(|ready| ready.readiness.unattended_command_execution)))
        {
            self.observation
                .get_by_call_id(&ctx.tool_call_id)
                .permission(desk_diagnose_core::model_observability::PermissionOutcome::Revoked);
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "confirmed command execution is disabled by current policy",
                )),
            });
        }
        let refreshed = classify_command_with_policy(
            &validation_input,
            &[],
            desk_agent_protocol::exec_policy::builtin_blocklist(),
            self.admission_policy,
        );
        if refreshed.draft.as_ref() != Some(&draft) {
            self.observation
                .get_by_call_id(&ctx.tool_call_id)
                .permission(desk_diagnose_core::model_observability::PermissionOutcome::Revoked);
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "execution policy changed; request permission again",
                )),
            });
        }

        crate::command_policy::current(
            &self.db,
            self.connections.as_ref(),
            &self.target_connection_id,
            &ctx.actor_id,
            session,
            u64::try_from(jiff::Timestamp::now().as_millisecond())
                .map_err(|_| internal("system clock predates the Unix epoch"))?,
        )
        .await?
        .revalidate(confirmation, canonical_input, confirmation.input_revision)?;
        // An approved interactive command dispatches with the carrier its
        // owner consumed at approval; without it nothing is sent. Interactive
        // elevation was admitted by the policy revalidation above.
        let carrier_id = if draft.io_mode.is_pty() {
            match crate::exec_pty_carrier::global_exec_pty_carriers()
                .consumed_carrier_for(&self.target_connection_id, &exec_request_id.0)
            {
                Some(carrier_id) => Some(carrier_id),
                None => {
                    return Ok(ExecOutcome::Rejected {
                        reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                            "the owner's interactive terminal is no longer open; the command was not executed",
                        )),
                    });
                }
            }
        } else {
            None
        };
        let mut plan =
            ExecPlan::from_draft(exec_request_id, execution_generation, approval_id, draft);
        plan.authorization = authorization;
        plan.desktop = session
            .desktop
            .as_ref()
            .map(|input| input.binding(&session.conversation_id));
        let background = plan.run_mode.is_background();
        let actor_user_id = ctx.actor_id.parse::<i32>().map_err(|_| {
            safe(
                AgentErrorKind::PermissionDenied,
                "invalid operator identity",
            )
        })?;
        match self
            .dispatch(
                actor_user_id,
                ctx.scope.clone(),
                plan,
                validation_input,
                carrier_id,
                file_recovery,
                ctx,
                true,
                secret_release.as_ref(),
            )
            .await?
        {
            SignalDispatch::Settled {
                task,
                disposition: EdgeExecDisposition::Executed { outcome },
            } => Ok(ExecOutcome::Executed {
                data_envelope: None,
                output: ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: desk_diagnose_core::seam::ToolOutputFormat::outcome(&outcome),
                    content: outcome_content(&outcome),
                    image_data_url: None,
                    document_preview: None,
                },
                event_id: Some(task.event_id),
            }),
            SignalDispatch::Settled {
                task,
                disposition:
                    EdgeExecDisposition::RejectedBeforeDispatch { error }
                    | EdgeExecDisposition::DispatchFailedBeforeWorker { error }
                    | EdgeExecDisposition::HostAtCapacity { error },
            } => {
                // The observer settled the task before waking this wait; the
                // snapshot here predates it.
                crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                    .consume_event(&task.event_id, crate::agent_exec_store::STATUS_DONE)
                    .await?;
                Err(error)
            }
            // The foreground wait of a background command ends with a
            // definitive result or with its task id: once the frame was
            // written, any other end of the wait leaves the task to its
            // durable state and the state reconcile.
            SignalDispatch::Settled {
                task,
                disposition: EdgeExecDisposition::ExecutionStateUnknown { .. },
            }
            | SignalDispatch::Unknown(task)
                if background =>
            {
                Ok(ExecOutcome::Dispatched(
                    desk_diagnose_core::session::ActionIdentity::agent_exec(
                        task.id,
                        task.exec_request_id,
                        task.execution_generation,
                    ),
                ))
            }
            SignalDispatch::Settled {
                task,
                disposition: EdgeExecDisposition::ExecutionStateUnknown { .. },
            }
            | SignalDispatch::Unknown(task) => Ok(ExecOutcome::Unknown(
                desk_diagnose_core::session::ActionIdentity::agent_exec(
                    task.id,
                    task.exec_request_id,
                    task.execution_generation,
                ),
            )),
            SignalDispatch::Dispatched(task) => Ok(ExecOutcome::Dispatched(
                desk_diagnose_core::session::ActionIdentity::agent_exec(
                    task.id,
                    task.exec_request_id,
                    task.execution_generation,
                ),
            )),
        }
    }
}

#[async_trait(?Send)]
impl ToolSeam for SignalAgentTools {
    fn observe_tool_input(
        &self,
        call: &ToolCall,
        observation: desk_diagnose_core::model_observability::tool::ToolObservation,
    ) {
        self.observation.set(call, observation);
    }

    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        let (capability, _) = build_read_operation(call).inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        self.observed(call).stage(
            desk_diagnose_core::model_observability::Stage::Preflight,
            desk_diagnose_core::model_observability::StageOutcome::Passed,
        );
        let Some(entry) = self
            .snapshot
            .contexts
            .iter()
            .find(|entry| entry.capability == capability.as_str())
        else {
            return Err(safe(
                AgentErrorKind::UnsupportedCapability,
                format!("{} was not collected for this turn", capability.as_str()),
            ));
        };
        match &entry.outcome {
            AgentOutcome::Ok(output) => Ok(ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: desk_diagnose_core::seam::ToolOutputFormat::operation(output),
                content: serde_json::to_string(output).unwrap_or_else(|_| "{}".to_string()),
                image_data_url: entry.image_data_url.clone(),
                document_preview: None,
            }),
            AgentOutcome::Err(error) => Err(error.clone()),
        }
    }

    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        let (operation, _) = build_exec_input(call).inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        let mut validation_input = match operation {
            OperationInput::Exec(input) => input,
            _ => {
                return Err(safe(
                    AgentErrorKind::Internal,
                    "exec tool mapped to non-exec input",
                ));
            }
        };
        desk_diagnose_core::exec_tools::apply_exec_runtime_ceiling(
            &mut validation_input,
            self.max_command_runtime_ms,
        );
        // This confirmation dialog has no exact authorization record, so it
        // never releases owner secrets.
        if desk_diagnose_core::redaction::user_secrets::mentions_secret(&validation_input.command) {
            return Err(AgentError {
                kind: AgentErrorKind::PermissionDenied,
                message: "secret_not_allowed: this command path cannot use <secret:REF> placeholders. Nothing was executed.".into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(desk_utils::error::DeskErrorCode::AI_SECRET_NOT_ALLOWED.code()),
            });
        }
        self.observed(call).stage(
            desk_diagnose_core::model_observability::Stage::Preflight,
            desk_diagnose_core::model_observability::StageOutcome::Passed,
        );
        let classified = classify_command_with_policy(
            &validation_input,
            &[],
            desk_agent_protocol::exec_policy::builtin_blocklist(),
            self.admission_policy,
        );
        let requested_shell = match &validation_input.target {
            desk_agent_protocol::ExecTarget::Shell { shell } => shell.as_str(),
            _ => "",
        };
        if classified.draft.is_none()
            && (canonical_exec_shell(requested_shell).is_none()
                || !exec_shell_is_available(requested_shell, &self.available_exec_shells))
        {
            return Err(unsupported_exec_shell_error(
                requested_shell,
                &self.available_exec_shells,
            ));
        }
        let Some(draft) = classified.draft else {
            self.observed(call).permission(
                desk_diagnose_core::model_observability::PermissionOutcome::PolicyRejected,
            );
            return Ok(ExecOutcome::Rejected {
                reason: classified.rejection(),
            });
        };
        if draft.execution_basis == ExecExecutionBasis::OwnerBlocklistOnly
            && !exec_shell_is_available(requested_shell, &self.available_exec_shells)
        {
            return Err(unsupported_exec_shell_error(
                requested_shell,
                &self.available_exec_shells,
            ));
        }
        if classified.classification.decision != ExecDecision::ConfirmRequired
            || draft.risk > self.max_risk
        {
            self.observed(call).permission(
                desk_diagnose_core::model_observability::PermissionOutcome::PolicyRejected,
            );
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "the command is not admitted by the current policy",
                )),
            });
        }
        let browser_connection_id = ctx.connection_id.as_deref().ok_or_else(|| {
            safe(
                AgentErrorKind::PermissionDenied,
                "no live operator connection is available for approval",
            )
        })?;
        let approval_timeout_secs = crate::model_provider::load(&self.db)
            .await
            .map_err(|error| {
                log::error!("[agent-exec] failed to load approval timeout: {error}");
                internal("execution approval settings are unavailable")
            })?
            .exec_approval_timeout_secs;
        let approval_timeout = Duration::from_secs(u64::from(approval_timeout_secs));
        let exec_request_id = ExecRequestId(desk_diagnose_core::native_ids::from_bytes(
            desk_diagnose_core::native_ids::Kind::ExecRequest,
            uuid::Uuid::new_v4().as_bytes(),
        ));
        let preview = ExecPreview {
            exec_request_id: Some(exec_request_id.clone()),
            shell: match &validation_input.target {
                desk_agent_protocol::ExecTarget::Shell { shell } => shell.clone(),
                _ => String::new(),
            },
            command: validation_input.command.clone(),
            cwd: validation_input.cwd.clone(),
            approval_timeout_ms: approval_timeout.as_millis() as u64,
            timeout_ms: draft.timeout_ms,
            risk: draft.risk,
            io_mode: draft.io_mode,
            requires_live_carrier: draft.io_mode.is_pty(),
            execution_basis: draft.execution_basis,
            requires_confirmation: true,
            executable: true,
            blocked_reason: None,
            // A model call decoded here never carries snapshot roots; only an
            // approved command policy plan does.
            snapshot: None,
        };
        crate::remote_tool_edge::ensure_target_version_if_connected(
            &self.connections,
            &self.target_connection_id,
            crate::remote_tool_edge::TargetVersionGate::EdgeExec,
        )
        .await?;
        let Some(approval_rx) = self.pending.register_approval(
            exec_request_id.0.clone(),
            browser_connection_id.to_string(),
            self.target_connection_id.clone(),
            draft.io_mode.is_pty(),
        ) else {
            return Err(safe(
                AgentErrorKind::Internal,
                "an approval with this id is already pending",
            ));
        };
        if let Err(error) = self.push_preview(browser_connection_id, &preview).await {
            self.pending.cancel_approval(&exec_request_id.0);
            return Err(error);
        }
        self.observed(call)
            .permission(desk_diagnose_core::model_observability::PermissionOutcome::Waiting);
        let approval = match tokio::time::timeout(approval_timeout, approval_rx).await {
            Ok(Ok(data)) => data,
            Ok(Err(_)) => {
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Cancelled,
                );
                return Ok(ExecOutcome::Cancelled {
                    reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                        "the approval session was cancelled",
                    )),
                });
            }
            Err(_) => {
                self.pending.cancel_approval(&exec_request_id.0);
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Expired,
                );
                return Ok(ExecOutcome::ApprovalTimeout);
            }
        };
        if approval.decision != ApprovalDecision::Approve {
            self.observed(call)
                .permission(desk_diagnose_core::model_observability::PermissionOutcome::Denied);
            return Ok(ExecOutcome::Rejected { reason: None });
        }
        self.observed(call)
            .permission(desk_diagnose_core::model_observability::PermissionOutcome::Approved);
        let carrier_id = if draft.io_mode.is_pty() {
            match approval.carrier_id.filter(|value| !value.is_empty()) {
                Some(value) => Some(value),
                None => {
                    return Ok(ExecOutcome::Cancelled {
                        reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                            "the interactive carrier was not ready at approval",
                        )),
                    });
                }
            }
        } else {
            if approval.carrier_id.is_some() {
                return Ok(ExecOutcome::Rejected {
                    reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                        "a carrier was supplied for a non-interactive command",
                    )),
                });
            }
            None
        };

        // The provider command switch is the OSS signal's central emergency
        // switch. Re-read it after approval so a preview cannot outlive the
        // switch being turned off.
        let commands_enabled = crate::model_provider::load(&self.db)
            .await
            .map_err(|e| {
                safe(
                    AgentErrorKind::PermissionDenied,
                    format!("execution policy could not be refreshed: {e}"),
                )
            })?
            .exec_enabled
            && scope_allows_commands(&ctx.scope);
        if !commands_enabled {
            self.observed(call)
                .permission(desk_diagnose_core::model_observability::PermissionOutcome::Revoked);
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "execution policy changed; preview the command again",
                )),
            });
        }
        let refreshed = classify_command_with_policy(
            &validation_input,
            &[],
            desk_agent_protocol::exec_policy::builtin_blocklist(),
            self.admission_policy,
        );
        if refreshed.draft.as_ref() != Some(&draft) {
            self.observed(call)
                .permission(desk_diagnose_core::model_observability::PermissionOutcome::Revoked);
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "execution policy changed; preview the command again",
                )),
            });
        }

        // A background command needs the durable task of an approved
        // command call; this preview path only runs foreground commands.
        if draft.run_mode.is_background() {
            return Ok(ExecOutcome::Rejected {
                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                    "a background command runs only through an approved command call",
                )),
            });
        }
        let execution_id = uuid::Uuid::new_v4().to_string();
        let mut plan = ExecPlan::from_draft(
            exec_request_id.clone(),
            execution_id.clone(),
            ApprovalId(uuid::Uuid::new_v4().to_string()),
            draft,
        );
        plan.desktop = ctx
            .agent_turn_fence
            .as_ref()
            .and_then(|f| f.desktop.clone());
        let actor_user_id = ctx.actor_id.parse::<i32>().map_err(|_| {
            safe(
                AgentErrorKind::PermissionDenied,
                "invalid operator identity",
            )
        })?;
        match self
            .dispatch(
                actor_user_id,
                ctx.scope.clone(),
                plan,
                validation_input,
                carrier_id,
                None,
                ctx,
                false,
                None,
            )
            .await?
        {
            SignalDispatch::Settled {
                task,
                disposition: EdgeExecDisposition::Executed { outcome },
            } => Ok(ExecOutcome::Executed {
                data_envelope: None,
                output: ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: desk_diagnose_core::seam::ToolOutputFormat::outcome(&outcome),
                    content: outcome_content(&outcome),
                    image_data_url: None,
                    document_preview: None,
                },
                event_id: Some(task.event_id),
            }),
            SignalDispatch::Settled {
                task,
                disposition:
                    EdgeExecDisposition::RejectedBeforeDispatch { error }
                    | EdgeExecDisposition::DispatchFailedBeforeWorker { error }
                    | EdgeExecDisposition::HostAtCapacity { error },
            } => {
                // The observer settled the task before waking this wait; the
                // snapshot here predates it.
                crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                    .consume_event(&task.event_id, crate::agent_exec_store::STATUS_DONE)
                    .await?;
                Err(error)
            }
            SignalDispatch::Settled {
                task,
                disposition: EdgeExecDisposition::ExecutionStateUnknown { .. },
            }
            | SignalDispatch::Unknown(task) => Ok(ExecOutcome::Unknown(
                desk_diagnose_core::session::ActionIdentity::agent_exec(
                    task.id,
                    task.exec_request_id,
                    task.execution_generation,
                ),
            )),
            SignalDispatch::Dispatched(task) => Ok(ExecOutcome::Dispatched(
                desk_diagnose_core::session::ActionIdentity::agent_exec(
                    task.id,
                    task.exec_request_id,
                    task.execution_generation,
                ),
            )),
        }
    }

    async fn ack_delivery(&self, event_id: &str) -> Result<(), AgentError> {
        crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
            .consume_event(event_id, crate::agent_exec_store::STATUS_DONE)
            .await
    }

    async fn background_wait_task(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        exec_request_id: &str,
        execution_id: &str,
    ) -> Result<WaitOutcome, AgentError> {
        let store = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
        let completed = |task: crate::entity::agent_exec_task::Model| WaitOutcome::Completed {
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::agent_exec_store::output_format(&task),
                content: task
                    .result_text
                    .unwrap_or_else(|| "execution completed".to_string()),
                image_data_url: None,
                document_preview: None,
            },
            event_id: Some(task.event_id),
        };
        // An unknown outcome keeps the original call's identity, so its
        // placeholder stays on that call and a later result replaces it.
        let unknown =
            |task: &crate::entity::agent_exec_task::Model| WaitOutcome::UnknownWithIdentity {
                action: desk_diagnose_core::session::ActionIdentity::agent_exec(
                    task.id,
                    &task.exec_request_id,
                    &task.execution_generation,
                ),
                original_call_id: task.tool_call_id.clone(),
            };
        let deadline = tokio::time::Instant::now() + WAIT_FOR_TASK_TIMEOUT;
        'poll: loop {
            if desk_agent_data_store::main_request::steering::superseded().await {
                return Ok(WaitOutcome::Adjusted);
            }
            let Some(task) = store.find(exec_request_id, execution_id).await? else {
                return Err(safe(
                    AgentErrorKind::InvalidInput,
                    "that background task is no longer tracked",
                ));
            };
            // Before any device query or stored result: the conversation's
            // devices may change while this wait polls.
            admit_task_device(&self.db, session, &task.target_device_id).await?;
            let answered = 'device: {
                match task.status.as_str() {
                    crate::agent_exec_store::STATUS_DONE => return Ok(completed(task)),
                    // The dispatch connection concluded unknown; a host that
                    // has since reconnected may still settle it.
                    crate::agent_exec_store::STATUS_UNKNOWN => {
                        let unknown = unknown(&task);
                        break 'device host_reconcile::settle_on_reconnected_host(
                            &self.db,
                            &self.connections,
                            &self.pending,
                            &task,
                        )
                        .await?
                        .map_or(unknown, completed);
                    }
                    _ => {}
                }
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(WAIT_FOR_TASK_POLL).await;
                    continue 'poll;
                }
                // The dispatch connection is gone: its device's current host
                // answers, or the command is still running as far as anyone
                // can tell.
                if self.connection(&task.target_connection_id).await.is_err() {
                    break 'device host_reconcile::settle_on_reconnected_host(
                        &self.db,
                        &self.connections,
                        &self.pending,
                        &task,
                    )
                    .await?
                    .map_or(WaitOutcome::StillRunning, completed);
                }
                let Some(reply) = self.query_state(execution_id).await? else {
                    return Ok(WaitOutcome::StillRunning);
                };
                if matches!(reply.state, ExecState::Reserved | ExecState::Running) {
                    return Ok(WaitOutcome::StillRunning);
                }
                let mut disposition = EdgeExecDisposition::from_reconciled_state(&reply);
                store
                    .admit_file_changes(execution_id, &mut disposition)
                    .await;
                store
                    .finalize(&task.target_connection_id, execution_id, &disposition)
                    .await?;
                let settled = store
                    .find(exec_request_id, execution_id)
                    .await?
                    .ok_or_else(|| {
                        safe(
                            AgentErrorKind::InvalidInput,
                            "that background task is no longer tracked",
                        )
                    })?;
                if settled.status == crate::agent_exec_store::STATUS_UNKNOWN {
                    unknown(&settled)
                } else {
                    completed(settled)
                }
            };
            // The devices may also change while the device answers.
            admit_task_device(&self.db, session, &task.target_device_id).await?;
            return Ok(answered);
        }
    }
}

pub struct SignalExecStateReplyObserver {
    pending: Arc<SignalAgentExecPending>,
}

impl SignalExecStateReplyObserver {
    pub fn new(pending: Arc<SignalAgentExecPending>) -> Self {
        Self { pending }
    }
}

impl ExecStateReplyObserver for SignalExecStateReplyObserver {
    fn on_exec_state_reply<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(payload) = model.get_data::<ExecStateReplyPayload>() else {
                log::warn!("[agent-exec] malformed ExecStateReply was dropped");
                return;
            };
            if !self.pending.deliver_state_reply(
                &source.model.connection_id,
                &model.request_id,
                payload,
            ) {
                log::debug!("[agent-exec] uncorrelated ExecStateReply was dropped");
            }
        })
    }
}

pub struct SignalEdgeExecObserver {
    pending: Arc<SignalAgentExecPending>,
    db: DatabaseConnection,
}

impl SignalEdgeExecObserver {
    pub fn new(pending: Arc<SignalAgentExecPending>, db: DatabaseConnection) -> Self {
        Self { pending, db }
    }
}

impl EdgeExecObserver for SignalEdgeExecObserver {
    fn on_edge_exec_result<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let mut payload = match model.get_data::<EdgeExecResultPayload>() {
                Ok(payload) => payload,
                Err(error) => {
                    log::warn!("[agent-exec] malformed EdgeExecResult: {error}");
                    return;
                }
            };
            let store = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
            store
                .admit_file_changes(&payload.request_id, &mut payload.disposition)
                .await;
            let correlated = match store
                .finalize(
                    &source.model.connection_id,
                    &payload.request_id,
                    &payload.disposition,
                )
                .await
            {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(error) => {
                    log::error!(
                        "[agent-exec] could not persist EdgeExecResult: {}",
                        error.message
                    );
                    false
                }
            };
            if correlated
                || self
                    .pending
                    .deliver_result(&source.model.connection_id, payload.clone())
            {
                if correlated {
                    let _ = self
                        .pending
                        .deliver_result(&source.model.connection_id, payload);
                }
            } else {
                log::warn!("[agent-exec] uncorrelated EdgeExecResult was dropped");
            }
        })
    }
}

/// The turn's scope still grants the command capability.
fn scope_allows_commands(scope: &desk_agent_protocol::AgentScope) -> bool {
    scope
        .granted
        .contains(&desk_agent_protocol::Capability::CommandRunConfirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The authorization of one AI command frame for a plan prepared under an
    /// owner policy with one approved directory.
    async fn command_authz(
        shell: &str,
        command: &str,
        file_recovery: Option<ExecFileRecovery>,
    ) -> (ExecPlan, AuthorizationBlock) {
        let mut policy = desk_diagnose_core::command_confirmation::test_policy();
        policy.directory_grants = desk_diagnose_core::file_scope::TrustedDirectoryGrants::for_test(
            "device-1",
            vec![desk_diagnose_core::file_scope::TrustedDirectoryGrant {
                directory_request_id: "approved".into(),
                canonical_path: "/work".into(),
                directory: desk_agent_protocol::computer_use::ObjectRef {
                    token: "directory".into(),
                    snapshot_id: "generation".into(),
                    object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
                },
            }],
        );
        let input = serde_json::json!({"schema_version":2, "shell":shell,
            "command":command, "timeout_ms":1000})
        .to_string();
        let confirmation = policy.prepare(&input, 1).unwrap();
        let plan = ExecPlan::from_draft(
            ExecRequestId("command".into()),
            "generation".to_string(),
            ApprovalId("approval".into()),
            confirmation.plan.clone(),
        );
        let target =
            crate::command_policy::tests::owner_host("host", "device-1", &["bash"], None).await;
        let frame = build_exec_frame(
            &target,
            "host",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            ExecAdmissionPolicy::OwnerInteractive,
            RiskLevel::Critical,
            None,
            None,
            file_recovery,
            &plan,
            &confirmation.validation_input,
            Default::default(),
        )
        .unwrap();
        let wrapper: AuthorizedControlPayload<serde_json::Value> = frame.get_data().unwrap();
        (plan, wrapper.authz)
    }

    /// A plan for `command`, prepared under the owner test policy.
    fn prepared_plan(command: &str) -> (ExecPlan, ExecInput) {
        let policy = desk_diagnose_core::command_confirmation::test_policy();
        let input = serde_json::json!({"schema_version":2, "shell":"bash",
            "command":command, "timeout_ms":1000})
        .to_string();
        let confirmation = policy.prepare(&input, 1).unwrap();
        (
            ExecPlan::from_draft(
                ExecRequestId("secret-command".into()),
                "secret-generation".to_string(),
                ApprovalId("approval".into()),
                confirmation.plan.clone(),
            ),
            confirmation.validation_input,
        )
    }

    /// A host connection whose registration declared `receives_secrets`.
    async fn host(declared: bool) -> ConnectionState {
        let mut host =
            crate::command_policy::tests::owner_host("host", "device-1", &["bash"], None).await;
        let mut model = host.model.as_ref().clone();
        model.exec_capabilities.receives_secrets = declared;
        host.model = model.into();
        host
    }

    /// Two secrets bound to the conversation `conv`; returns their references.
    async fn bound_secrets(db: &DatabaseConnection) -> Vec<String> {
        use desk_agent_data_store::secret_store::{self, SecretBinding, SecretOrigin};
        let key = crate::agent_secrets::key(db).await.unwrap();
        let refs = secret_store::prepare_owner_input(
            db,
            &key,
            "1",
            &SecretOrigin::Ask {
                owner_request_id: "release-test",
            },
            &["<secret:in1> <secret:in2>"],
            &[
                "first-secret-value".to_owned(),
                "second-secret-value".to_owned(),
            ],
            &desk_diagnose_core::redaction::CustomRules::none(),
            |_| true,
            0,
        )
        .await
        .unwrap()
        .entered_refs;
        secret_store::bind_entered(
            db,
            "1",
            &refs,
            &SecretBinding {
                scope_id: "conv",
                container_id: "conv",
                source_conversation_id: "conv",
                source_message_id: "message",
            },
            1,
        )
        .await
        .unwrap();
        refs
    }

    fn release() -> crate::agent_secrets::SecretRelease {
        crate::agent_secrets::SecretRelease {
            owner: "1".into(),
            scope: "conv".into(),
        }
    }

    async fn tools(db: &DatabaseConnection) -> SignalAgentTools {
        SignalAgentTools::new(
            db.clone(),
            Arc::new(SharedConnectionMap::new()),
            Arc::new(SignalAgentExecPending::new()),
            "host".into(),
            EvidenceSnapshot::record("secrets", "", "", Vec::new()),
            ExecAdmissionPolicy::OwnerInteractive,
            RiskLevel::Critical,
            vec!["bash".into()],
            60_000,
        )
    }

    fn error_code(error: &AgentError) -> Option<i32> {
        error.error_code
    }

    #[actix_web::test]
    async fn only_a_released_dispatch_to_a_declared_connection_carries_referenced_values() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let refs = bound_secrets(&db).await;
        let tools = tools(&db).await;
        let (plain, _) = prepared_plan("echo ready");
        let (plan, input) = prepared_plan(&format!(
            "curl -H \"Authorization: Bearer <secret:{}>\" https://api.example.com",
            refs[0]
        ));
        // A plan without placeholders never releases anything.
        assert!(
            tools
                .released_secrets(&host(false).await, &plain, None)
                .await
                .unwrap()
                .is_empty()
        );
        let not_allowed = Some(desk_utils::error::DeskErrorCode::AI_SECRET_NOT_ALLOWED.code());
        // No release (an exemption, scheduled or unattended grant) or an
        // undeclared connection decrypts nothing.
        let refused = tools
            .released_secrets(&host(true).await, &plan, None)
            .await
            .unwrap_err();
        assert_eq!(error_code(&refused), not_allowed);
        let refused = tools
            .released_secrets(&host(false).await, &plan, Some(&release()))
            .await
            .unwrap_err();
        assert_eq!(error_code(&refused), not_allowed);
        // Released: only the referenced secret travels, in this frame only.
        let declared = host(true).await;
        let secrets = tools
            .released_secrets(&declared, &plan, Some(&release()))
            .await
            .unwrap();
        assert_eq!(
            secrets.0.into_iter().collect::<Vec<_>>(),
            [(refs[0].clone(), "first-secret-value".to_owned())]
        );
        let frame = build_exec_frame(
            &declared,
            "host",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            ExecAdmissionPolicy::OwnerInteractive,
            RiskLevel::Critical,
            None,
            None,
            None,
            &plan,
            &input,
            tools
                .released_secrets(&declared, &plan, Some(&release()))
                .await
                .unwrap(),
        )
        .unwrap();
        let wrapper: AuthorizedControlPayload<serde_json::Value> = frame.get_data().unwrap();
        assert_eq!(
            wrapper.inner["secrets"],
            serde_json::json!({refs[0].clone(): "first-secret-value"})
        );
        assert!(!format!("{frame:?}").contains("first-secret-value"));
        // A secret deleted while the action waited is not released.
        desk_agent_data_store::secret_store::delete_secret(&db, "1", "conv", &refs[0])
            .await
            .unwrap();
        let missing = tools
            .released_secrets(&declared, &plan, Some(&release()))
            .await
            .unwrap_err();
        assert_eq!(
            error_code(&missing),
            Some(desk_utils::error::DeskErrorCode::AI_SECRET_NOT_FOUND.code())
        );
    }

    #[actix_web::test]
    async fn a_retired_connection_receives_no_frame() {
        let target = host(true).await;
        let frame = SignalingModel::new(
            "frame",
            SignalingType::ExecuteEdgePlan,
            None,
            Some("host".into()),
            Some(serde_json::json!({})),
            None,
        );
        assert!(send_frame(&target, &frame).await.is_ok());
        target.lifecycle.retire();
        let error = send_frame(&target, &frame).await.unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::TargetOffline);
    }

    #[actix_web::test]
    async fn a_refused_release_sends_nothing_and_leaves_no_result_waiter() {
        use sea_orm::EntityTrait;
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let refs = bound_secrets(&db).await;
        let connections = Arc::new(SharedConnectionMap::new());
        let target = host(false).await;
        connections.write().await.insert("host".into(), target);
        let pending = Arc::new(SignalAgentExecPending::new());
        let tools = SignalAgentTools::new(
            db.clone(),
            connections,
            pending.clone(),
            "host".into(),
            EvidenceSnapshot::record("secrets", "", "", Vec::new()),
            ExecAdmissionPolicy::OwnerInteractive,
            RiskLevel::Critical,
            vec!["bash".into()],
            60_000,
        );
        let (plan, input) = prepared_plan(&format!("printf \"%s\" \"<secret:{}>\"", refs[1]));
        let ctx = ExecContext {
            agent_turn_fence: None,
            conversation_id: "conv".into(),
            turn_id: "turn".into(),
            tool_call_id: "call".into(),
            actor_id: "1".into(),
            policy_revision: 1,
            scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            connection_id: None,
        };
        let generation = plan.execution_generation.clone();
        let error = match tools
            .dispatch(
                1,
                ctx.scope.clone(),
                plan,
                input,
                None,
                None,
                &ctx,
                false,
                Some(&release()),
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an undeclared connection must not receive secrets"),
        };
        assert_eq!(
            error.error_code,
            Some(desk_utils::error::DeskErrorCode::AI_SECRET_NOT_ALLOWED.code())
        );
        // The task settled as not sent and the result waiter is gone.
        let task = crate::entity::agent_exec_task::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.status, crate::agent_exec_store::STATUS_DONE);
        assert!(pending.register_result(generation, "host".into()).is_some());
        // Neither the execution record nor the outbox holds the value.
        assert!(!format!("{task:?}").contains("second-secret-value"));
    }

    fn recovery() -> ExecFileRecovery {
        ExecFileRecovery {
            conversation_id: "conversation".into(),
            input: desk_agent_protocol::authz::SnapshotInput {
                seq: 1,
                operations: vec!["op".into()],
            },
            registration: Some(desk_agent_protocol::authz::FileRecoveryRegistration {
                execution_epoch: 3,
                authority: "a".repeat(64),
                os_user: "owner".into(),
            }),
        }
    }

    #[actix_web::test]
    async fn a_command_with_snapshot_roots_names_its_backup_namespace() {
        let (plan, authz) = command_authz("bash", "touch notes.txt", Some(recovery())).await;
        assert!(!plan.snapshot_roots.is_empty());
        assert_eq!(authz.session_id.as_deref(), Some("conversation"));
        assert_eq!(authz.file_recovery_registration, recovery().registration);
        assert_eq!(authz.actor.user_id, Some(1));
    }

    #[actix_web::test]
    async fn a_command_without_snapshot_roots_carries_no_backup_namespace() {
        for file_recovery in [None, Some(recovery())] {
            let (plan, authz) =
                command_authz("powershell", "Get-Service -Name Spooler", file_recovery).await;
            assert!(plan.snapshot_roots.is_empty());
            assert_eq!(authz.session_id, None);
            assert_eq!(authz.file_recovery_registration, None);
        }
        let (plan, authz) = command_authz("bash", "touch notes.txt", None).await;
        assert!(!plan.snapshot_roots.is_empty());
        assert_eq!(authz.session_id, None);
        assert_eq!(authz.file_recovery_registration, None);
    }

    fn resolve(id: &str, decision: ApprovalDecision) -> ResolveExecData {
        ResolveExecData {
            exec_request_id: ExecRequestId(id.into()),
            decision,
            carrier_id: None,
        }
    }

    #[tokio::test]
    async fn approval_is_bound_to_the_originating_browser_and_one_shot() {
        let pending = SignalAgentExecPending::new();
        let rx = pending
            .register_approval("e1".into(), "browser-a".into(), "target-a".into(), false)
            .unwrap();
        assert!(!pending.resolve("browser-b", &resolve("e1", ApprovalDecision::Approve)));
        assert!(pending.resolve("browser-a", &resolve("e1", ApprovalDecision::Approve)));
        assert_eq!(rx.await.unwrap().decision, ApprovalDecision::Approve);
        assert!(!pending.resolve("browser-a", &resolve("e1", ApprovalDecision::Approve)));
    }

    #[tokio::test]
    async fn browser_disconnect_cancels_only_its_pending_approvals() {
        let pending = SignalAgentExecPending::new();
        let a = pending
            .register_approval("a".into(), "browser-a".into(), "target-a".into(), false)
            .unwrap();
        let b = pending
            .register_approval("b".into(), "browser-b".into(), "target-b".into(), false)
            .unwrap();

        assert_eq!(pending.cancel_approvals_for_browser("browser-a"), 1);
        assert!(a.await.is_err());
        assert!(pending.resolve("browser-b", &resolve("b", ApprovalDecision::Approve),));
        assert_eq!(b.await.unwrap().decision, ApprovalDecision::Approve);
    }

    #[tokio::test]
    async fn target_disconnect_wakes_a_bound_result_waiter() {
        let pending = SignalAgentExecPending::new();
        let rx = pending
            .register_result("r".into(), "edge-a".into())
            .unwrap();
        pending.drain_for_connection("edge-a");
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn edge_result_is_bound_to_the_target_connection_and_one_shot() {
        let pending = SignalAgentExecPending::new();
        let rx = pending
            .register_result("g1".into(), "edge-a".into())
            .unwrap();
        let payload = EdgeExecResultPayload {
            request_id: "g1".into(),
            disposition: EdgeExecDisposition::RejectedBeforeDispatch {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::PermissionDenied,
                    "test",
                    false,
                ),
            },
        };
        assert!(!pending.deliver_result("edge-b", payload.clone()));
        assert!(pending.deliver_result("edge-a", payload));
        assert!(matches!(
            rx.await.unwrap(),
            EdgeExecDisposition::RejectedBeforeDispatch { .. }
        ));
    }

    fn running(generation: &str) -> ExecStateReplyPayload {
        ExecStateReplyPayload {
            execution_generation: generation.into(),
            state: ExecState::Running,
            containment_identity: None,
            running_ms: Some(9_000),
            detail: None,
            result_json: None,
            output_tail: None,
        }
    }

    /// An answer completes only the call that sent its request id, from the
    /// connection it was sent to and about its generation, once.
    #[tokio::test]
    async fn state_reply_is_bound_to_its_call_host_and_generation_and_one_shot() {
        let pending = SignalAgentExecPending::new();
        let (request, rx) = pending.register_state_query("g1", "edge-a");
        assert!(!pending.deliver_state_reply("edge-b", &request, running("g1")));
        assert!(!pending.deliver_state_reply("edge-a", &request, running("g2")));
        assert!(!pending.deliver_state_reply("edge-a", "g1", running("g1")));
        assert!(pending.deliver_state_reply("edge-a", &request, running("g1")));
        assert!(!pending.deliver_state_reply("edge-a", &request, running("g1")));
        assert_eq!(rx.await.unwrap().state, ExecState::Running);
    }

    /// Concurrent `ReadOutput`, `Cancel` and `QueryState` calls about one
    /// generation each get their own answer, whatever order the answers
    /// arrive in, and a late answer to a call that timed out completes none
    /// of the others.
    #[tokio::test]
    async fn concurrent_controls_of_one_generation_complete_only_their_own_waiters() {
        let pending = SignalAgentExecPending::new();
        let (read, read_rx) = pending.register_state_query("generation", "edge");
        let (cancel, cancel_rx) = pending.register_state_query("generation", "edge");
        let (query, query_rx) = pending.register_state_query("generation", "edge");
        let (late, late_rx) = pending.register_state_query("generation", "edge");
        assert_eq!(
            [&read, &cancel, &query, &late]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            4
        );
        // The late call timed out and was removed before its answer came.
        drop(late_rx);
        pending.cancel_state_query(&late);
        assert!(!pending.deliver_state_reply("edge", &late, running("generation")));

        let answer = |state, running_ms| ExecStateReplyPayload {
            state,
            running_ms,
            ..running("generation")
        };
        assert!(pending.deliver_state_reply("edge", &query, answer(ExecState::Running, Some(3))));
        assert!(pending.deliver_state_reply("edge", &cancel, answer(ExecState::Terminal, None)));
        let mut tail = answer(ExecState::Running, Some(1));
        tail.output_tail = Some(desk_agent_protocol::exec_lifecycle::ExecOutputTail {
            stdout: "ready".into(),
            ..Default::default()
        });
        assert!(pending.deliver_state_reply("edge", &read, tail));
        assert_eq!(query_rx.await.unwrap().running_ms, Some(3));
        assert_eq!(cancel_rx.await.unwrap().state, ExecState::Terminal);
        assert_eq!(read_rx.await.unwrap().output_tail.unwrap().stdout, "ready");
    }

    /// A result frame whose envelope id differs from its payload id is dropped at
    /// the shared facade receive branch, so it cannot settle the payload's
    /// pending attempt; the matching frame then completes it.
    #[actix_web::test]
    async fn facade_drops_an_edge_result_whose_frame_and_payload_ids_disagree() {
        use actix_web::{FromRequest, test::TestRequest, web};
        use desk_server_user::model::CurrentUser;
        use desk_signal_facade::model::{
            auth_context::AuthContext, peer::PeerQuery, signal::RemoteDeskTypeEnum,
            version::VersionInfo,
        };
        use desk_signal_facade::service::{CredentialPolicy, SignalingHandler};

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let req = TestRequest::get()
            .insert_header(("upgrade", "websocket"))
            .insert_header(("connection", "upgrade"))
            .insert_header(("sec-websocket-version", "13"))
            .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
            .to_http_request();
        let payload = web::Payload::from_request(&req, &mut actix_web::dev::Payload::None)
            .await
            .unwrap();
        let (_response, session, _) = actix_ws::handle(&req, payload).unwrap();
        let query: PeerQuery = serde_urlencoded::from_str(
            "remote_desk_type=server&client_id=edge-client&available_exec_shells=&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=60000&ai_agent_revision=0&ai_agent_enabled=false",
        )
        .unwrap();
        let peer = query
            .into_peer(
                Some(VersionInfo {
                    api_version: 1,
                    build_number: 1,
                    commit_hash: String::new(),
                    debug_build: false,
                }),
                RemoteDeskTypeEnum::Server,
                None,
            )
            .unwrap();
        let pending = Arc::new(SignalAgentExecPending::new());
        let mut handler = SignalingHandler::init(
            "edge-a".into(),
            peer,
            web::Data::new(SharedConnectionMap::new_oss()),
            session,
            CurrentUser::new_admin("fixture"),
            None,
            None,
            None,
            AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
            CredentialPolicy::Plain,
            1,
            None,
        )
        .await
        .unwrap()
        .with_edge_exec_observer(Arc::new(SignalEdgeExecObserver::new(pending.clone(), db)));

        let mut rx = pending
            .register_result("g1".into(), "edge-a".into())
            .unwrap();
        let result = EdgeExecResultPayload {
            request_id: "g1".into(),
            disposition: EdgeExecDisposition::RejectedBeforeDispatch {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::PermissionDenied,
                    "test",
                    false,
                ),
            },
        };
        let frame = |request_id: &str| {
            serde_json::to_string(&SignalingModel::new(
                request_id,
                SignalingType::EdgeExecutionCompleted,
                None,
                None,
                Some(serde_json::to_value(&result).unwrap()),
                None,
            ))
            .unwrap()
        };

        handler.handle_message(frame("other").into()).await.unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(pending.results.lock().unwrap().contains_key("g1"));

        handler.handle_message(frame("g1").into()).await.unwrap();
        assert!(matches!(
            rx.await.unwrap(),
            EdgeExecDisposition::RejectedBeforeDispatch { .. }
        ));
    }

    #[actix_web::test]
    async fn incompatible_target_blocks_control_on_cancel_and_settles_preclaimed_dispatch() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();

        let mut incompatible = host(false).await;
        let mut model = (*incompatible.model).clone();
        model.version_info.as_mut().unwrap().api_version = 0;
        incompatible.model = Arc::new(model);

        let pending = Arc::new(SignalAgentExecPending::new());
        let control_err = control_on(
            &pending,
            &incompatible,
            "gen-1",
            ExecControlAction::Cancel {
                requested_by: "1".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(control_err.kind, AgentErrorKind::UnsupportedCapability);

        let connections = Arc::new(SharedConnectionMap::new_oss());
        connections
            .write()
            .await
            .insert("host".into(), incompatible);

        // Preclaimed task must converge to terminal unsent failure when target reconnects at api_version=0.
        let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        let (plan, validation_input) = prepared_plan("echo hi");
        let now = desk_agent_data_store::datetime::utc_now();
        store
            .create(
                &plan.exec_request_id.0,
                &plan.execution_generation,
                "conv",
                "call-1",
                "host",
                "device-1",
                now + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_secs(30),
                ),
            )
            .await
            .unwrap();

        let exec = SignalAgentTools::new(
            db.clone(),
            connections.clone(),
            pending.clone(),
            "host".into(),
            EvidenceSnapshot::record("exec", "", "", Vec::new()),
            ExecAdmissionPolicy::OwnerInteractive,
            RiskLevel::High,
            vec!["bash".into()],
            10_000,
        );
        let ctx = ExecContext {
            agent_turn_fence: None,
            conversation_id: "conv".into(),
            turn_id: "turn".into(),
            tool_call_id: "call-1".into(),
            actor_id: "1".into(),
            policy_revision: 1,
            scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            connection_id: None,
        };
        let Err(err) = exec
            .dispatch(
                1,
                ctx.scope.clone(),
                plan.clone(),
                validation_input,
                None,
                None,
                &ctx,
                true,
                None,
            )
            .await
        else {
            panic!("expected UnsupportedCapability rejection");
        };
        assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);

        let row = store
            .find_by_generation(&plan.execution_generation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, crate::agent_exec_store::STATUS_DONE);
        assert_eq!(
            row.result_text.as_deref(),
            Some("execution was not sent to the host")
        );

        // Standalone conversation command cancellation skips incompatible target without registering state query.
        cancel_conversation_commands(&connections, &db, "conv", "host", "1").await;
        assert!(pending.state_queries.lock().unwrap().is_empty());
    }
}
